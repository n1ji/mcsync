// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Local sync state: which server version each local world was based on,
//! and which pack each instance is linked to. Kept outside game folders.

use crate::error::{Error, IoContext, Result};
use crate::launcher::Instance;
use crate::manifest::slugify;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldState {
    /// Server version the local copy was pulled from / last pushed as.
    pub base_version: Option<u64>,
    /// Server id and snapshot hash of that version. On a new server, or
    /// after moving to another pack, the same number is another world.
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    /// Content fingerprint at that moment, to detect local changes.
    pub fingerprint: Option<String>,
    pub synced_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapState {
    /// Server revision of the last sync.
    pub revision: u64,
    /// Content fingerprint at that moment, to detect local changes.
    pub fingerprint: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    /// world key (`<game_dir>|<world>`) -> state
    #[serde(default)]
    pub worlds: BTreeMap<String, WorldState>,
    /// instance key -> pack slug
    #[serde(default)]
    pub links: BTreeMap<String, String>,
    /// map key (`<game_dir>|<map id>`) -> state
    #[serde(default)]
    pub map_items: BTreeMap<String, MapState>,
}

pub fn instance_key(inst: &Instance) -> String {
    format!("{}|{}", inst.launcher, inst.root.display())
}

pub fn world_key(game_dir: &Path, world: &str) -> String {
    format!("{}|{world}", game_dir.display())
}

pub fn map_key(game_dir: &Path, map_id: &str) -> String {
    format!("{}|{map_id}", game_dir.display())
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl SyncState {
    pub fn default_path() -> PathBuf {
        crate::config::data_dir().join("state.json")
    }

    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(t) => serde_json::from_str(&t).map_err(Error::from),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).at(path),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).at(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?).at(&tmp)?;
        std::fs::rename(&tmp, path).at(path)
    }

    /// Change the saved state. Reads it again first, so changes by another
    /// mcsync process (app and command line) are kept.
    pub fn update<T>(path: &Path, f: impl FnOnce(&mut SyncState) -> T) -> Result<T> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).at(parent)?;
        }
        let lock_path = path.with_extension("lock");
        let lock = std::fs::File::options().create(true).truncate(false).write(true).open(&lock_path).at(&lock_path)?;
        lock.lock().at(&lock_path)?;
        let mut state = Self::load(path)?;
        let out = f(&mut state);
        state.save(path)?;
        Ok(out)
    }

    pub fn pack_for(&self, inst: &Instance) -> Option<&str> {
        self.links.get(&instance_key(inst)).map(String::as_str)
    }

    /// Pack an instance belongs to: the linked one, or by its name.
    pub fn slug_for(&self, inst: &Instance) -> String {
        self.pack_for(inst).map(str::to_string).unwrap_or_else(|| slugify(&inst.name))
    }

    /// Worlds of an instance that have been on the server.
    pub fn synced_worlds(&self, game_dir: &Path) -> Vec<String> {
        crate::world::list_worlds(game_dir)
            .into_iter()
            .filter(|w| self.worlds.get(&world_key(game_dir, w)).is_some_and(|s| s.base_version.is_some()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_from_several_threads_all_arrive() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("deep/state.json");
        std::thread::scope(|s| {
            for i in 0..8 {
                let path = &path;
                s.spawn(move || SyncState::update(path, |st| st.links.insert(i.to_string(), "p".into())).unwrap());
            }
        });
        assert_eq!(SyncState::load(&path).unwrap().links.len(), 8);
    }

    #[test]
    fn reads_state_from_older_versions() {
        let old = r#"{"worlds":{"k":{"base_version":3,"fingerprint":"f","synced_at":1}},"links":{}}"#;
        let st: SyncState = serde_json::from_str(old).unwrap();
        assert_eq!((st.worlds["k"].base_version, st.worlds["k"].sha256.as_deref()), (Some(3), None));
    }
}
