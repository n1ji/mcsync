// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! World pull/push with conflict detection, and world locks.
//!
//! A local world records the server version it was based on. If the server
//! has moved past that base and the local copy also changed, nothing is
//! overwritten silently: the caller gets `Conflict` and must choose
//! `KeepServer` (local copy is backed up) or `KeepLocal` (server copy is
//! downloaded to local backups, and the server keeps it in history).

use crate::blocking;
use crate::client::{Progress, Snapshot, SyncClient, WorldInfo};
use crate::error::{Error, Result};
use crate::state::{now, world_key, SyncState, WorldState};
use crate::world;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// The server drops a lock after 90 seconds without renewal.
const RENEW_LOCKS: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    KeepServer,
    KeepLocal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outcome {
    UpToDate { version: u64, local_changed: bool },
    Pulled { version: u64, backup: Option<PathBuf> },
    Pushed { version: u64, server_backup: Option<PathBuf> },
    /// Local copy kept; server copy saved locally. Push next.
    KeptLocal { server_version: u64, server_backup: PathBuf },
    NothingOnServer,
    NoLocalWorld,
    Conflict { server_version: u64, base_version: Option<u64> },
}

pub struct WorldRef<'a> {
    pub game_dir: &'a Path,
    /// Folder name under `saves/`.
    pub world: &'a str,
    /// Server id (see [`world::world_id`]).
    pub id: String,
    /// Told how far the transfer is.
    pub progress: Progress<'a>,
}

impl WorldRef<'_> {
    fn validate(&self) -> Result<()> {
        if crate::launcher::is_safe_component(self.world) {
            Ok(())
        } else {
            Err(Error::Invalid(format!("bad world folder name {:?}", self.world)))
        }
    }
    fn saves(&self) -> PathBuf {
        self.game_dir.join("saves")
    }
    fn dir(&self) -> PathBuf {
        self.saves().join(self.world)
    }
    fn key(&self) -> String {
        world_key(self.game_dir, self.world)
    }
    async fn fingerprint(&self) -> Result<String> {
        let dir = self.dir();
        blocking(move || world::fingerprint(&dir)).await?
    }
}

async fn local_changed(w: &WorldRef<'_>, st: Option<&WorldState>) -> Result<bool> {
    if !w.dir().join("level.dat").is_file() {
        return Ok(false);
    }
    let Some(known) = st.and_then(|s| s.fingerprint.clone()) else { return Ok(true) };
    let dir = w.dir();
    Ok(!blocking(move || world::is_unchanged(&dir, &known)).await??)
}

/// Version the local copy is based on, if the server still means the same
/// snapshot by it.
fn base_version(w: &WorldRef<'_>, st: Option<&WorldState>, info: &WorldInfo) -> Option<u64> {
    let st = st?;
    let base = st.base_version?;
    let same_world = st.id.as_ref().is_none_or(|id| *id == w.id);
    let other_snapshot = base == info.version
        && matches!((&st.sha256, &info.sha256), (Some(mine), Some(theirs)) if mine != theirs);
    (same_world && base <= info.version && !other_snapshot).then_some(base)
}

fn record(state: &mut SyncState, w: &WorldRef<'_>, version: u64, sha256: Option<String>, fingerprint: Option<String>) {
    state.worlds.insert(
        w.key(),
        WorldState { base_version: Some(version), id: Some(w.id.clone()), sha256, fingerprint, synced_at: now() },
    );
}

fn temp_file() -> Result<tempfile::NamedTempFile> {
    tempfile::NamedTempFile::new().map_err(|e| Error::Io { path: std::env::temp_dir(), source: e })
}

async fn download_and_install(client: &SyncClient, state: &mut SyncState, w: &WorldRef<'_>) -> Result<Outcome> {
    let tmp = temp_file()?;
    let snapshot = client.pull(&w.id, None, tmp.path(), w.progress).await?;
    let (saves, name) = (w.saves(), w.world.to_string());
    let backup = blocking(move || world::install_world(tmp.path(), &saves, &name)).await??;
    let Snapshot { version, sha256 } = snapshot;
    record(state, w, version, sha256, Some(w.fingerprint().await?));
    Ok(Outcome::Pulled { version, backup })
}

async fn stash_server_copy(client: &SyncClient, w: &WorldRef<'_>, version: u64) -> Result<PathBuf> {
    let tmp = temp_file()?;
    client.pull(&w.id, Some(version), tmp.path(), w.progress).await?;
    let (saves, name) = (w.saves(), w.world.to_string());
    blocking(move || world::stash_archive(&saves, &name, tmp.path(), &format!("server-v{version}"))).await?
}

pub async fn pull_world(
    client: &SyncClient,
    state: &mut SyncState,
    w: &WorldRef<'_>,
    resolution: Option<Resolution>,
) -> Result<Outcome> {
    w.validate()?;
    let Some(info) = client.world(&w.id).await?.filter(|i| i.version > 0) else {
        return Ok(Outcome::NothingOnServer);
    };
    let st = state.worlds.get(&w.key()).cloned();
    let exists = w.dir().join("level.dat").is_file();
    if !exists {
        return download_and_install(client, state, w).await;
    }
    let base = base_version(w, st.as_ref(), &info);
    // Without a common base there is no telling which copy is newer.
    let changed = base.is_none() || local_changed(w, st.as_ref()).await?;
    if base == Some(info.version) {
        return Ok(Outcome::UpToDate { version: info.version, local_changed: changed });
    }
    if !changed {
        return download_and_install(client, state, w).await;
    }
    match resolution {
        None => Ok(Outcome::Conflict { server_version: info.version, base_version: base }),
        Some(Resolution::KeepServer) => download_and_install(client, state, w).await,
        Some(Resolution::KeepLocal) => {
            let server_backup = stash_server_copy(client, w, info.version).await?;
            // Rebase the local copy onto the server version so the next
            // push succeeds. Without a fingerprint it counts as changed.
            record(state, w, info.version, info.sha256, None);
            Ok(Outcome::KeptLocal { server_version: info.version, server_backup })
        }
    }
}

/// Push the local world. The caller must hold the world lock.
pub async fn push_world(
    client: &SyncClient,
    state: &mut SyncState,
    w: &WorldRef<'_>,
    resolution: Option<Resolution>,
) -> Result<Outcome> {
    w.validate()?;
    if !w.dir().join("level.dat").is_file() {
        return Ok(Outcome::NoLocalWorld);
    }
    // A new or reset server has nothing this copy could be based on.
    let info = client.world(&w.id).await?.filter(|i| i.version > 0);
    let server_version = info.as_ref().map(|i| i.version).unwrap_or(0);
    let st = state.worlds.get(&w.key()).cloned();
    let base = info.as_ref().and_then(|i| base_version(w, st.as_ref(), i));

    let mut force = false;
    let mut server_backup = None;
    if server_version > 0 && base != Some(server_version) {
        match resolution {
            None => return Ok(Outcome::Conflict { server_version, base_version: base }),
            Some(Resolution::KeepServer) => return download_and_install(client, state, w).await,
            Some(Resolution::KeepLocal) => {
                server_backup = Some(stash_server_copy(client, w, server_version).await?);
                force = true;
            }
        }
    } else if base.is_some() && !local_changed(w, st.as_ref()).await? {
        return Ok(Outcome::UpToDate { version: server_version, local_changed: false });
    }

    // Taken before packing: anything written later counts as a new change.
    let fingerprint = w.fingerprint().await?;
    let dir = w.dir();
    let tmp = blocking(move || {
        let tmp = temp_file()?;
        world::pack_world(&dir, tmp.path())?;
        Ok::<_, Error>(tmp)
    })
    .await??;
    let Snapshot { version, sha256 } = client.push(&w.id, tmp.path(), Some(server_version), force, w.progress).await?;
    record(state, w, version, sha256, Some(fingerprint));
    Ok(Outcome::Pushed { version, server_backup })
}

/// World locks held by this computer. They are renewed in the background,
/// so they outlast long downloads and uploads, and are taken again after
/// sleep mode unless another computer has them by then.
pub struct Locks {
    client: SyncClient,
    held: Arc<Mutex<BTreeSet<String>>>,
    renewing: tokio::task::JoinHandle<()>,
}

impl Locks {
    pub fn new(client: &SyncClient) -> Self {
        Self::renewing_every(client, RENEW_LOCKS)
    }

    /// For tests: servers with short-lived locks.
    pub fn renewing_every(client: &SyncClient, interval: Duration) -> Self {
        let held: Arc<Mutex<BTreeSet<String>>> = Arc::default();
        let (c, h) = (client.clone(), held.clone());
        let renewing = tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                // Held while renewing, so a lock can't be released and then
                // renewed by a request that was already on its way.
                for id in h.lock().await.iter() {
                    if let Err(e) = c.lock(id).await {
                        tracing::warn!("could not renew the lock on {id}: {e}");
                    }
                }
            }
        });
        Locks { client: client.clone(), held, renewing }
    }

    pub async fn take(&self, id: &str) -> Result<()> {
        self.client.lock(id).await?;
        self.held.lock().await.insert(id.to_string());
        Ok(())
    }

    pub async fn release(&self, id: &str) -> Result<()> {
        let mut held = self.held.lock().await;
        if held.remove(id) {
            self.client.unlock(id).await?;
        }
        Ok(())
    }

    pub async fn release_all(&self) {
        let mut held = self.held.lock().await;
        for id in std::mem::take(&mut *held) {
            if let Err(e) = self.client.unlock(&id).await {
                tracing::warn!("could not release the lock on {id}: {e}");
            }
        }
    }
}

impl Drop for Locks {
    /// Locks that were not released run out on the server.
    fn drop(&mut self) {
        self.renewing.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_number_alone_is_not_a_base() {
        let dir = Path::new("game");
        let w = WorldRef { game_dir: dir, world: "World", id: "pack__world".into(), progress: &|_, _| {} };
        let info = |version, sha: &str| WorldInfo {
            id: w.id.clone(),
            version,
            size: 1,
            sha256: Some(sha.into()),
            updated_at: 0,
            updated_by: None,
            lock: None,
            versions: vec![],
        };
        let st = WorldState {
            base_version: Some(3),
            id: Some(w.id.clone()),
            sha256: Some("a".into()),
            ..Default::default()
        };
        assert_eq!(base_version(&w, Some(&st), &info(3, "a")), Some(3));
        assert_eq!(base_version(&w, Some(&st), &info(5, "b")), Some(3), "the server moved on");
        assert_eq!(base_version(&w, Some(&st), &info(3, "b")), None, "another server's version 3");
        assert_eq!(base_version(&w, Some(&st), &info(2, "a")), None, "the server went back");
        let other = WorldState { id: Some("other__world".into()), ..st.clone() };
        assert_eq!(base_version(&w, Some(&other), &info(3, "a")), None, "the instance changed packs");
        // State written before ids and hashes were recorded.
        let old = WorldState { id: None, sha256: None, ..st };
        assert_eq!(base_version(&w, Some(&old), &info(3, "b")), Some(3));
        assert_eq!(base_version(&w, None, &info(3, "b")), None);
    }
}
