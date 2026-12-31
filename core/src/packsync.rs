// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Pack sync: the mods, resource packs, shader packs and configs of an
//! instance, merged three ways with the pack on the mcsync server.
//!
//! A pack on the server is a file tree (see [`crate::manifest`]). Each
//! computer keeps a mirror of it in the app data dir and, per instance, what
//! the last sync looked like (the merge base).
//!
//! - Mods, resource packs and shader packs are compared by content, not by
//!   name. What one computer added or removed since its last sync is added
//!   or removed on the others.
//! - Mods that have no download are kept in the pack itself, so the other
//!   computers get them from the server.
//! - If two computers moved the same mod to different versions, the version
//!   that reached the server first stays.
//! - Configs: the changed copy wins; if both changed, the newest one.
//! - Nothing is lost: files a sync removes or replaces move to
//!   `.mcsync-backup/` in the instance, and the server keeps old revisions.
//! - The instance only changes once every download has succeeded, and goes
//!   back to how it was if replacing a file fails half-way.

use crate::blocking;
use crate::client::{FileEntry, SetInfo, Store, SyncClient, Tree};
use crate::error::{Error, IoContext, Result};
use crate::files::{self, mtime_ms, now_ms, sha256_file, sha256_hex, write_into, write_json, HashCache, MAX_FILE};
use crate::hashing::{hash_file, sha1_file};
use crate::launcher::{is_safe_component, Instance, Launcher, LauncherKind, NewInstance, WriteOutcome};
use crate::manifest::{loader_in, slugify, LoaderKind, Manifest, PackFile, FILES_DIR, INDEX_FILE, OVERRIDES_DIR};
use crate::maps::MapItem;
use crate::pack::{self, Backup, Lists, MAPS_FILE, WORLDS_FILE};
use crate::resolve::{mismatch, LocalFile, Resolver};
use crate::scope::{self, HASHED_DIRS, MAX_OVERRIDE_FILE, OVERRIDE_ROOTS};
use crate::state::instance_key;
use futures_util::{FutureExt, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use sha1::Digest as _;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const MAX_ATTEMPTS: usize = 4;
const PARALLEL_DOWNLOADS: usize = 8;
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(600);
/// Ask before syncing when an instance lost more than half of at least this
/// many mods: more likely an accident than a decision.
const MASS_REMOVAL: usize = 5;

type Deps = BTreeMap<String, String>;

/// Whose mods to use when an instance meets a pack with other mods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pick {
    Server,
    Local,
}

/// Question for the user: both sides have mods, and they differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Choice {
    pub pack: String,
    pub only_here: Vec<String>,
    pub only_server: Vec<String>,
    /// Set when the Minecraft version or mod loader differ. The server's
    /// mods can't be used then until the instance is changed.
    pub versions: Option<Versions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Versions {
    pub here: String,
    pub server: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub slug: String,
    /// Server revision after the sync.
    pub revision: u64,
    /// This computer changed mods or settings on the server.
    pub uploaded: bool,
    /// Mods without a download that this computer sent to the server.
    pub stored: Vec<String>,
    /// Mods and packs downloaded to this computer.
    pub added: Vec<String>,
    /// Mods and packs moved to the backup.
    pub removed: Vec<String>,
    /// Settings files changed on this computer.
    pub configs: usize,
    /// Changes made here that lost to a change on the server.
    pub overruled: Vec<String>,
    /// Pack files that can't be downloaded, not even from the server, and
    /// that the user has not agreed to play without.
    pub missing: Vec<String>,
    /// Files that are too large to sync.
    pub skipped: Vec<String>,
    pub note: Option<String>,
    pub backup_dir: Option<PathBuf>,
}

impl Report {
    /// What happened, in plain words. Missing files are not mentioned; they
    /// are a question for the user.
    pub fn notes(&self) -> Vec<String> {
        let list = |paths: &[&String]| -> String {
            let names: Vec<&str> = paths.iter().take(3).map(|p| p.rsplit('/').next().unwrap_or(p)).collect();
            let more = paths.len() - names.len();
            names.join(", ") + &if more > 0 { format!(" and {more} more") } else { String::new() }
        };
        let count = |paths: &[&String]| -> String {
            let word = if paths.iter().all(|p| p.starts_with("mods/")) { "mod" } else { "file" };
            format!("{} {word}{}", paths.len(), if paths.len() == 1 { "" } else { "s" })
        };
        let mut out = Vec::new();
        let mut note = |prefix: &str, paths: &[&String], suffix: &str| {
            if !paths.is_empty() {
                out.push(format!("{prefix} {}{suffix}: {}.", count(paths), list(paths)));
            }
        };
        let (mods, configs): (Vec<&String>, Vec<&String>) = self.overruled.iter().partition(|p| is_hashed_path(p));
        note("Downloaded", &self.added.iter().collect::<Vec<_>>(), "");
        note("Removed", &self.removed.iter().collect::<Vec<_>>(), " that is no longer in the pack");
        note("Another computer updated the same mod first, so its version stays instead of", &mods, "");
        note("Used newer settings from another computer for", &configs, "");
        note("Too large to sync:", &self.skipped.iter().collect::<Vec<_>>(), "");
        note("Stored", &self.stored.iter().collect::<Vec<_>>(), " on your server that can't be downloaded anywhere else");
        if self.configs > 0 {
            out.push(format!("Updated {} settings file{}.", self.configs, if self.configs == 1 { "" } else { "s" }));
        }
        if self.uploaded {
            out.push("Sent your mods and settings to the server.".into());
        }
        if self.backup_dir.is_some() {
            out.push(format!("Replaced files are in {} in the instance folder.", pack::BACKUP_DIR));
        }
        out.extend(self.note.clone());
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outcome {
    Synced(Report),
    NeedsChoice(Choice),
}

/// A pack on the server, for lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackInfo {
    pub slug: String,
    pub name: String,
    pub mc_version: Option<String>,
    pub loader: String,
    pub mods: usize,
    pub updated_at: i64,
    pub updated_by: Option<String>,
}

/// What [`PackSync::install`] produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Installed {
    Instance { instance: Box<Instance>, report: Report },
    /// The launcher has to import this file.
    ImportFile { path: PathBuf, manual: Vec<String> },
}

/// Per-instance memory of the last sync.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Link {
    slug: String,
    sync_id: Option<String>,
    /// 0: never synced with this pack.
    revision: u64,
    /// Version of Minecraft and the loader: of the pack, and of the instance
    /// (they may differ in the loader version).
    pack_deps: Deps,
    instance_deps: Deps,
    /// sha1 of the pack's files.
    files: BTreeSet<String>,
    /// Of those, the ones that were not on this computer.
    absent: BTreeSet<String>,
    /// Absent files the user agreed to play without.
    accepted: BTreeSet<String>,
    /// Config path -> sha256.
    overrides: BTreeMap<String, String>,
    /// Looked-up files on disk by sha1, so each is looked up online once.
    resolved: BTreeMap<String, PackFile>,
    /// sha1 of files on disk that can't be shared.
    unshared: BTreeSet<String>,
    sha1: HashCache,
    sha256: HashCache,
}

impl Link {
    fn path(data_dir: &Path, inst: &Instance) -> PathBuf {
        let h = hex::encode(sha1::Sha1::digest(instance_key(inst).as_bytes()));
        data_dir.join("pack-state").join(format!("{h}.json"))
    }

    /// Unreadable state counts as "never synced"; the first-sync rules never
    /// drop anything without asking.
    fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    /// Forget the merge base but keep the caches.
    fn reset(&mut self, slug: &str) {
        *self = Link {
            slug: slug.to_string(),
            resolved: std::mem::take(&mut self.resolved),
            unshared: std::mem::take(&mut self.unshared),
            sha1: std::mem::take(&mut self.sha1),
            sha256: std::mem::take(&mut self.sha256),
            ..Default::default()
        };
    }
}

/// Contents of a pack, on the server or in an instance.
#[derive(Debug, Clone, Default)]
struct Side {
    deps: Deps,
    /// sha1 -> file.
    files: BTreeMap<String, PackFile>,
    /// Game-dir relative path -> content.
    overrides: Tree,
}

struct Remote {
    revision: u64,
    tree: Tree,
    manifest: Manifest,
    side: Side,
}

/// Syncable files on disk.
struct Disk {
    /// sha1 -> paths of mods, resource packs and shader packs.
    hashed: BTreeMap<String, Vec<String>>,
    configs: Tree,
    skipped: Vec<String>,
}

pub struct PackSync<'a> {
    pub client: &'a SyncClient,
    pub resolver: &'a Resolver,
    /// App data dir: mirrors in `packs/`, per-instance state in `pack-state/`.
    pub data_dir: &'a Path,
    /// Told what is going on, for display.
    pub progress: &'a (dyn Fn(String) + Send + Sync),
}

/// Local copy of a pack as it is on the server.
pub fn mirror_dir(data_dir: &Path, slug: &str) -> PathBuf {
    data_dir.join("packs").join(slug)
}

fn check_slug(slug: &str) -> Result<()> {
    if slugify(slug) == slug {
        Ok(())
    } else {
        Err(Error::Invalid(format!("bad pack id {slug:?}")))
    }
}

impl PackSync<'_> {
    /// One pack sync at a time per data dir, across processes.
    async fn lock(&self) -> Result<std::fs::File> {
        let path = self.data_dir.join("packs.lock");
        std::fs::create_dir_all(self.data_dir).at(self.data_dir)?;
        let f = std::fs::File::options().create(true).truncate(false).write(true).open(&path).at(&path)?;
        let start = std::time::Instant::now();
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(f),
                Err(std::fs::TryLockError::Error(e)) => return Err(e).at(&path),
                Err(std::fs::TryLockError::WouldBlock) if start.elapsed() > LOCK_WAIT => {
                    return Err(Error::Invalid("another mod sync is still running".into()))
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    (self.progress)("Waiting for another mod sync to finish".into());
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
        }
    }

    /// Sync an instance with a pack, creating the pack if the server doesn't
    /// have it. `lists` are worlds and maps to add to the pack's own lists.
    /// The game must not be running.
    pub async fn sync(&self, inst: &Instance, slug: &str, lists: &Lists, pick: Option<Pick>) -> Result<Outcome> {
        check_slug(slug)?;
        let _lock = self.lock().await?;
        let link_path = Link::path(self.data_dir, inst);
        let mut link = Link::load(&link_path);
        if link.slug != slug {
            link.reset(slug);
        }
        for _ in 0..MAX_ATTEMPTS {
            let res = self.attempt(inst, slug, lists, pick, &mut link).await;
            write_json(&link_path, &link)?;
            if let Some(outcome) = res? {
                return Ok(outcome);
            }
        }
        Err(Error::Invalid("the pack kept changing on the server while syncing; try again".into()))
    }

    /// One round. None: something changed meanwhile, start over.
    async fn attempt(
        &self,
        inst: &Instance,
        slug: &str,
        lists: &Lists,
        pick: Option<Pick>,
        link: &mut Link,
    ) -> Result<Option<Outcome>> {
        (self.progress)("Checking mods and settings".into());
        let mirror = mirror_dir(self.data_dir, slug);
        let remote = self.fetch_remote(slug, &mirror).await?;
        if remote.as_ref().is_some_and(|r| r.manifest.sync_id != link.sync_id) {
            link.reset(slug); // the pack was started over
        }
        let disk = self.read_disk(inst, link).await?;
        let mut local = self.identify(inst, &disk, link, remote.as_ref().map(|r| &r.side)).await?;
        local.deps = instance_deps(inst, remote.as_ref().map(|r| &r.side.deps))?;

        let base = match &remote {
            // Restored from an older backup: what the server has now is
            // older than this computer's copy.
            Some(r) if link.revision > r.revision => Base {
                files: r.side.files.keys().cloned().collect(),
                absent: link.absent.clone(),
                overrides: shas(&r.side.overrides),
                deps: Some((r.side.deps.clone(), link.instance_deps.clone())),
            },
            Some(_) if link.revision > 0 => Base {
                files: link.files.clone(),
                absent: link.absent.clone(),
                overrides: link.overrides.clone(),
                deps: Some((link.pack_deps.clone(), link.instance_deps.clone())),
            },
            _ => Base::default(),
        };
        let merged = match &remote {
            None => Merged { side: local.clone(), overruled: Vec::new() },
            Some(r) => match merge(base, &local, &r.side, pick) {
                Ok(m) => m,
                Err(versions) => {
                    return Ok(Some(Outcome::NeedsChoice(choice(&r.manifest.name, &local, &r.side, versions))))
                }
            },
        };
        let target = merged.side;

        // Bring the mirror to the merged state and publish it.
        let empty = Tree::new();
        let remote_tree = remote.as_ref().map(|r| &r.tree).unwrap_or(&empty);
        let new_tree = write_mirror(inst, slug, &mirror, &disk, &target, remote.as_ref(), lists)?;
        let content = |t: &Tree, path: &str| t.get(path).map(|f| f.sha256.clone());
        let is_new = |path: String| content(&new_tree, &path) != content(remote_tree, &path);
        let stored = target.files.values().filter(|f| f.own_path().is_some_and(is_new)).map(|f| f.path.clone()).collect();
        let mut revision = remote.as_ref().map(|r| r.revision).unwrap_or(0);
        let without_lists = |t: &Tree| -> Tree {
            t.iter().filter(|(p, _)| *p != WORLDS_FILE && *p != MAPS_FILE).map(|(p, f)| (p.clone(), f.clone())).collect()
        };
        let uploaded = !same_content(&without_lists(&new_tree), &without_lists(remote_tree));
        if !same_content(&new_tree, remote_tree) {
            (self.progress)("Uploading changes".into());
            if files::upload_new(self.client, Store::Packs, slug, &mirror, &new_tree, remote_tree).await?.is_none() {
                return Ok(None);
            }
            revision = match self.client.commit(Store::Packs, slug, revision, &new_tree).await {
                Ok(r) => r,
                Err(Error::Conflict { .. } | Error::Server { status: 409, .. }) => return Ok(None),
                Err(e) => return Err(e),
            };
        }

        // Then change the instance.
        let mut plan = plan(&disk, &local, &target, &mirror);
        let backup_dir = self.apply(&inst.game_dir, &mirror, &mut plan, &target, link).await?;

        link.sync_id = Manifest::load(&mirror)?.sync_id;
        link.revision = revision;
        link.files = target.files.keys().cloned().collect();
        link.overrides = shas(&target.overrides);
        link.instance_deps = local.deps.clone();
        link.pack_deps = target.deps.clone();
        link.accepted.retain(|sha| plan.absent.contains(sha));
        link.absent = plan.absent.clone();

        let mut skipped = disk.skipped;
        skipped.extend(disk.hashed.iter().filter(|(sha, _)| link.unshared.contains(*sha)).map(|(_, p)| p[0].clone()));

        let is_config = |p: &String| !HASHED_DIRS.iter().any(|d| p.starts_with(&format!("{d}/")));
        Ok(Some(Outcome::Synced(Report {
            slug: slug.to_string(),
            revision,
            uploaded,
            stored,
            added: plan.download.iter().map(|(f, _)| f.path.clone()).collect(),
            removed: plan.remove.iter().filter(|p| !is_config(p)).cloned().collect(),
            configs: plan.write.len() + plan.remove.iter().filter(|p| is_config(p)).count(),
            overruled: merged.overruled,
            missing: missing_files(link, &target.files),
            skipped,
            note: loader_note(inst, &local.deps, &target.deps),
            backup_dir,
        })))
    }

    /// Download a pack and put it into the mirror. None if the server
    /// doesn't have it.
    async fn fetch_remote(&self, slug: &str, mirror: &Path) -> Result<Option<Remote>> {
        let Some(state) = self.client.tree(Store::Packs, slug).await? else { return Ok(None) };
        let tree = state.files;
        for path in tree.keys() {
            let ok = files::valid_path(path) && path.strip_prefix("overrides/").is_none_or(scope::is_override);
            if !ok {
                return Err(Error::Invalid(format!(
                    "the pack on the server contains a file this version of mcsync doesn't accept ({path})"
                )));
            }
        }
        let have = if mirror.is_dir() { files::scan(mirror, &mut HashCache::default(), |_| true)? } else { Tree::new() };
        for extra in have.keys().filter(|p| !tree.contains_key(*p)) {
            let p = mirror.join(extra);
            std::fs::remove_file(&p).at(&p)?;
        }
        let need: Vec<(String, u64)> = tree
            .iter()
            .filter(|(p, f)| have.get(*p).map(|h| &h.sha256) != Some(&f.sha256))
            .map(|(p, f)| (p.clone(), f.size))
            .collect();
        if !need.is_empty() {
            (self.progress)("Downloading from your server".into());
        }
        for batch in files::batches(&need) {
            let wanted: BTreeSet<String> = batch.iter().map(|p| tree[p].sha256.clone()).collect();
            let wanted: Vec<String> = wanted.into_iter().collect();
            let blobs = files::read_blob_tar(&self.client.fetch(Store::Packs, slug, &wanted).await?)?;
            for path in batch {
                let f = &tree[&path];
                let data = blobs
                    .get(&f.sha256)
                    .ok_or_else(|| Error::Invalid(format!("server did not send {path}")))?;
                write_into(mirror, &path, data, f.mtime)?;
            }
        }
        let manifest = Manifest::load(mirror)?;
        let mut side = Side { deps: manifest.dependencies.clone(), ..Default::default() };
        for f in &manifest.files {
            if !is_hashed_path(&f.path) || f.hashes.sha1.len() != 40 || hex::decode(&f.hashes.sha1).is_err() {
                return Err(Error::Invalid(format!("the pack on the server has a bad entry ({})", f.path)));
            }
            side.files.insert(f.hashes.sha1.to_ascii_lowercase(), f.clone());
            // A damaged copy counts as missing, so that a computer that has
            // the file sends it again.
            if let Some(own) = f.own_file(mirror) {
                if let Some(what) = mismatch(f, &std::fs::read(&own).at(&own)?) {
                    tracing::warn!("ignoring the server's copy of {}: {what} mismatch", f.path);
                    std::fs::remove_file(&own).at(&own)?;
                }
            }
        }
        for (path, f) in &tree {
            if let Some(rel) = path.strip_prefix("overrides/") {
                side.overrides.insert(rel.to_string(), f.clone());
            }
        }
        Ok(Some(Remote { revision: state.revision, tree, manifest, side }))
    }

    async fn read_disk(&self, inst: &Instance, link: &mut Link) -> Result<Disk> {
        let game_dir = inst.game_dir.clone();
        let (mut sha1, mut sha256) = (std::mem::take(&mut link.sha1), std::mem::take(&mut link.sha256));
        let (disk, sha1, sha256) = blocking(move || {
            let disk = read_disk(&game_dir, &mut sha1, &mut sha256);
            (disk, sha1, sha256)
        })
        .await?;
        link.sha1 = sha1;
        link.sha256 = sha256;
        disk
    }

    /// Work out what each file on disk is: from the server's pack, from an
    /// earlier look-up, or by asking Modrinth and CurseForge.
    async fn identify(&self, inst: &Instance, disk: &Disk, link: &mut Link, remote: Option<&Side>) -> Result<Side> {
        let mut side = Side { overrides: disk.configs.clone(), ..Default::default() };
        link.resolved.retain(|sha, _| disk.hashed.contains_key(sha));
        link.unshared.retain(|sha| disk.hashed.contains_key(sha));
        let mut unknown = Vec::new();
        let mut must_resolve = false;
        for (sha, paths) in &disk.hashed {
            let rel = &paths[0];
            let known = remote.and_then(|r| r.files.get(sha)).or(link.resolved.get(sha)).cloned();
            if let Some(mut f) = known {
                if !remote.is_some_and(|r| r.files.contains_key(sha)) {
                    f.path = rel.clone();
                }
                // Not found without a CurseForge key earlier: try again with one.
                if f.manual && f.curseforge.is_none() && self.resolver.has_curseforge_key() {
                    unknown.push(rel.clone());
                }
                side.files.insert(sha.clone(), f);
                continue;
            }
            if link.unshared.contains(sha) {
                continue;
            }
            if !rel.starts_with("mods/") {
                let entry = override_entry(&inst.game_dir, rel, &mut link.sha256)?;
                let same = |o: Option<&String>| o == Some(&entry.sha256);
                if same(link.overrides.get(rel)) || same(remote.and_then(|r| r.overrides.get(rel)).map(|f| &f.sha256)) {
                    side.overrides.insert(rel.clone(), entry);
                    continue;
                }
            }
            must_resolve = true;
            unknown.push(rel.clone());
        }
        if unknown.is_empty() {
            return Ok(side);
        }

        (self.progress)(format!("Looking up {} new files", unknown.len()));
        let game_dir = inst.game_dir.clone();
        let locals = blocking(move || {
            unknown
                .into_iter()
                .map(|rel_path| Ok(LocalFile { hashes: hash_file(&game_dir.join(&rel_path))?, rel_path }))
                .collect::<Result<Vec<_>>>()
        })
        .await??;
        let resolved = match self.resolver.resolve(&locals, &inst.hints).await {
            Ok(r) => r,
            Err(e) if must_resolve => return Err(Error::Invalid(format!("could not look up new mods: {e}"))),
            Err(e) => {
                tracing::warn!("could not look up mods again: {e}");
                return Ok(side);
            }
        };
        for mut f in resolved {
            let sha = f.hashes.sha1.clone();
            if f.manual && !f.path.starts_with("mods/") {
                // Nobody hosts this resource or shader pack: ship the file.
                if f.file_size <= MAX_OVERRIDE_FILE && scope::is_override(&f.path) {
                    let entry = override_entry(&inst.game_dir, &f.path, &mut link.sha256)?;
                    side.overrides.insert(f.path, entry);
                } else {
                    link.unshared.insert(sha);
                }
                continue;
            }
            if let Some(known) = side.files.get(&sha) {
                f.path = known.path.clone();
            }
            link.resolved.insert(sha.clone(), f.clone());
            side.files.insert(sha, f);
        }
        Ok(side)
    }

    /// Carry out `plan`. Files that turn out to be gone from their host move
    /// from `plan.download` to `plan.absent`.
    async fn apply(
        &self,
        game_dir: &Path,
        mirror: &Path,
        plan: &mut Plan,
        target: &Side,
        link: &mut Link,
    ) -> Result<Option<PathBuf>> {
        if plan.remove.is_empty() && plan.download.is_empty() && plan.write.is_empty() {
            return Ok(None);
        }
        std::fs::create_dir_all(game_dir).at(game_dir)?;
        // Inside the instance, so the final step is a rename.
        let staging = tempfile::Builder::new().prefix(".mcsync-staging-").tempdir_in(game_dir).at(game_dir)?;

        let total = plan.download.len();
        let done = AtomicUsize::new(0);
        let jobs: Vec<_> = plan.download.iter().map(|(f, _)| (f.clone(), staging.path().join(&f.hashes.sha1))).collect();
        let gone: Vec<Option<String>> = futures_util::stream::iter(jobs.into_iter().map(|(f, dest)| {
            let done = &done;
            async move {
                let got = match f.own_file(mirror) {
                    Some(own) => std::fs::copy(&own, &dest).map(|_| ()).at(&own),
                    None => self.resolver.download(&f, &dest).await,
                };
                let gone = match got {
                    Ok(()) => None,
                    Err(Error::Http(e)) if e.status().is_some_and(|s| matches!(s.as_u16(), 403 | 404 | 410)) => {
                        tracing::warn!("{} is no longer available: {e}", f.path);
                        Some(f.hashes.sha1.clone())
                    }
                    Err(e) => return Err(Error::Invalid(format!("could not download {}: {e}", f.file_name()))),
                };
                (self.progress)(format!("Downloading mods: {} of {total}", done.fetch_add(1, Ordering::Relaxed) + 1));
                Ok(gone)
            }
            .boxed()
        }))
        .buffer_unordered(PARALLEL_DOWNLOADS)
        .try_collect()
        .await?;
        let gone: Vec<String> = gone.into_iter().flatten().collect();
        plan.download.retain(|(f, _)| !gone.contains(&f.hashes.sha1));
        plan.absent.extend(gone);

        let mut place: Vec<(PathBuf, String)> =
            plan.download.iter().map(|(f, dest)| (staging.path().join(&f.hashes.sha1), dest.clone())).collect();
        for (i, rel) in plan.write.iter().enumerate() {
            check_nested_links(game_dir, rel)?;
            let name = format!("config-{i}");
            let data = std::fs::read(mirror.join(OVERRIDES_DIR).join(rel)).at(mirror)?;
            write_into(staging.path(), &name, &data, target.overrides[rel].mtime)?;
            place.push((staging.path().join(name), rel.clone()));
        }

        (self.progress)("Updating the instance".into());
        let backup = swap(game_dir, &plan.remove, &place)?;
        for (f, dest) in &plan.download {
            link.sha1.remember(game_dir, dest, &f.hashes.sha1);
            link.resolved.insert(f.hashes.sha1.clone(), f.clone());
        }
        for rel in &plan.write {
            link.sha256.remember(game_dir, rel, &target.overrides[rel].sha256);
        }
        Ok(backup.dir())
    }

    /// Packs on the server, newest first. Ones that can't be read are left
    /// out.
    pub async fn list(&self) -> Result<Vec<PackInfo>> {
        let mut out: Vec<PackInfo> = futures_util::stream::iter(self.client.list_sets(Store::Packs).await?)
            .map(|set| async move {
                let id = set.id.clone();
                self.info(set).await.inspect_err(|e| tracing::warn!("can't read pack {id}: {e}")).ok()
            })
            .buffer_unordered(4)
            .filter_map(|p| async move { p })
            .collect()
            .await;
        out.sort_by_key(|p| std::cmp::Reverse(p.updated_at));
        Ok(out)
    }

    async fn info(&self, set: SetInfo) -> Result<PackInfo> {
        check_slug(&set.id)?;
        let not_found = || Error::NotFound(format!("index of pack '{}'", set.id));
        let state = self.client.tree(Store::Packs, &set.id).await?.ok_or_else(not_found)?;
        let sha = state.files.get(INDEX_FILE).ok_or_else(not_found)?.sha256.clone();
        let tar = self.client.fetch(Store::Packs, &set.id, std::slice::from_ref(&sha)).await?;
        let m: Manifest = serde_json::from_slice(files::read_blob_tar(&tar)?.get(&sha).ok_or_else(not_found)?)?;
        Ok(PackInfo {
            mc_version: m.mc_version().map(str::to_string),
            loader: m.loader().kind.label().to_string(),
            mods: m.files.iter().filter(|f| f.path.starts_with("mods/")).count(),
            name: m.name,
            slug: set.id,
            updated_at: set.updated_at,
            updated_by: set.updated_by,
        })
    }

    /// Bring the local mirror of a pack up to date and return its folder.
    pub async fn refresh_mirror(&self, slug: &str) -> Result<PathBuf> {
        check_slug(slug)?;
        let _lock = self.lock().await?;
        let mirror = mirror_dir(self.data_dir, slug);
        match self.fetch_remote(slug, &mirror).await? {
            Some(_) => Ok(mirror),
            None => Err(Error::NotFound(format!("pack '{slug}' on the server"))),
        }
    }

    /// Put a pack from the server into a launcher.
    pub async fn install(&self, slug: &str, launcher: &dyn Launcher, export_dir: &Path) -> Result<Installed> {
        (self.progress)("Downloading the pack".into());
        let mirror = self.refresh_mirror(slug).await?;
        let manifest = Manifest::load(&mirror)?;
        if launcher.kind() != LauncherKind::Prism {
            let manual = manifest.missing_files(&mirror);
            let path = pack::write_import_file(&mirror, launcher, export_dir, self.resolver).await?;
            return Ok(Installed::ImportFile { path, manual });
        }
        let new = NewInstance { name: &manifest.name, manifest: &manifest, pack_dir: &mirror, export_dir };
        let WriteOutcome::Created(instance) = launcher.write_instance(&new)? else {
            return Err(Error::Invalid(format!("{} did not create an instance", launcher.label())));
        };
        match self.sync(&instance, slug, &Lists::default(), Some(Pick::Server)).await? {
            Outcome::Synced(report) => Ok(Installed::Instance { instance: Box::new(instance), report }),
            Outcome::NeedsChoice(_) => Err(Error::Invalid("the new instance does not match the pack".into())),
        }
    }

    /// An unused pack id for an instance that should not share the pack of
    /// the same name: `name-2`, `name-3`...
    pub async fn separate_slug(&self, name: &str) -> Result<String> {
        let taken: BTreeSet<String> = self.client.list_sets(Store::Packs).await?.into_iter().map(|s| s.id).collect();
        let base: String = slugify(name).chars().take(56).collect();
        let base = base.trim_end_matches('-');
        Ok((2..).map(|n| format!("{base}-{n}")).find(|s| !taken.contains(s)).expect("endless"))
    }
}

/// What this computer knows about an instance's pack without asking the
/// server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalPack {
    /// Server revision at the last sync. None: never synced with this pack.
    pub revision: Option<u64>,
    /// Mods or settings changed here since then.
    pub changed: bool,
}

pub fn local_pack(data_dir: &Path, inst: &Instance, slug: &str) -> Result<LocalPack> {
    let mut link = Link::load(&Link::path(data_dir, inst));
    if link.slug != slug || link.revision == 0 {
        return Ok(LocalPack { revision: None, changed: true });
    }
    let disk = read_disk(&inst.game_dir, &mut link.sha1, &mut link.sha256)?;
    let mut configs = shas(&disk.configs);
    let mut files = BTreeSet::new();
    for (sha, paths) in disk.hashed {
        // Resource and shader packs nobody hosts are synced like settings.
        if let Some(was) = link.overrides.get(&paths[0]) {
            let now = override_entry(&inst.game_dir, &paths[0], &mut link.sha256)?.sha256;
            if *was == now {
                configs.insert(paths[0].clone(), now);
                continue;
            }
        }
        if !link.unshared.contains(&sha) && !link.absent.contains(&sha) {
            files.insert(sha);
        }
    }
    let had: BTreeSet<String> = link.files.difference(&link.absent).cloned().collect();
    Ok(LocalPack { revision: Some(link.revision), changed: files != had || configs != link.overrides })
}

/// Remember that the user wants to play without the files that are missing
/// now.
pub fn accept_missing(data_dir: &Path, inst: &Instance) -> Result<()> {
    let path = Link::path(data_dir, inst);
    let mut link = Link::load(&path);
    link.accepted = link.absent.clone();
    write_json(&path, &link)
}

// ------------------------------------------------------------- reading disk

/// `mods/x.jar`, `resourcepacks/x.zip`...: directly inside a hashed folder.
fn is_hashed_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    files::valid_path(rel)
        && rel.split_once('/').is_some_and(|(dir, name)| HASHED_DIRS.contains(&dir) && !name.contains('/'))
        && (lower.ends_with(".jar") || lower.ends_with(".zip"))
}

fn override_entry(game_dir: &Path, rel: &str, cache: &mut HashCache) -> Result<FileEntry> {
    let path = game_dir.join(rel);
    let meta = std::fs::metadata(&path).at(&path)?;
    let sha256 = cache.hash(rel, &meta, || sha256_file(&path))?;
    Ok(FileEntry { sha256, size: meta.len(), mtime: mtime_ms(&meta) })
}

/// Errors matter here: a file that can't be read must not look deleted.
fn read_disk(game_dir: &Path, sha1: &mut HashCache, sha256: &mut HashCache) -> Result<Disk> {
    let mut disk = Disk { hashed: BTreeMap::new(), configs: Tree::new(), skipped: Vec::new() };
    let mut seen = BTreeSet::new();
    for dir in HASHED_DIRS {
        let full = game_dir.join(dir);
        let entries = match std::fs::read_dir(&full) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).at(&full),
        };
        for e in entries {
            let e = e.at(&full)?;
            let rel = format!("{dir}/{}", e.file_name().to_string_lossy());
            // Disabled mods (`x.jar.disabled`) and folders are not synced.
            if !is_hashed_path(&rel) || !e.path().is_file() {
                continue;
            }
            let meta = std::fs::metadata(e.path()).at(e.path())?;
            let hash = sha1.hash(&rel, &meta, || sha1_file(&e.path()))?;
            seen.insert(rel.clone());
            disk.hashed.entry(hash).or_default().push(rel);
        }
    }
    for paths in disk.hashed.values_mut() {
        paths.sort();
    }
    sha1.retain(|p| seen.contains(p));
    for root in OVERRIDE_ROOTS {
        let src = game_dir.join(root);
        if !src.exists() {
            continue;
        }
        for e in walkdir::WalkDir::new(&src) {
            let e = e.map_err(|e| Error::Invalid(format!("can't read {}: {e}", src.display())))?;
            if !e.file_type().is_file() && !(e.depth() == 0 && e.path().is_file()) {
                continue;
            }
            let rel = e.path().strip_prefix(game_dir).expect("under game dir").to_string_lossy().replace('\\', "/");
            if !scope::is_override(&rel) {
                continue;
            }
            if std::fs::metadata(e.path()).at(e.path())?.len() > MAX_OVERRIDE_FILE {
                disk.skipped.push(rel);
                continue;
            }
            let entry = override_entry(game_dir, &rel, sha256)?;
            disk.configs.insert(rel, entry);
        }
    }
    sha256.retain(|p| disk.configs.contains_key(p) || seen.contains(p));
    Ok(disk)
}

/// Minecraft and loader versions of an instance.
fn instance_deps(inst: &Instance, remote: Option<&Deps>) -> Result<Deps> {
    let mc = inst.mc_version.as_deref().ok_or_else(|| {
        Error::Invalid(format!("can't tell which Minecraft version '{}' uses; start it once in {}", inst.name, inst.launcher_label))
    })?;
    let mut loader = inst.loader.clone();
    if loader.kind != LoaderKind::Vanilla && loader.version.is_none() {
        loader.version = remote.map(loader_in).filter(|l| l.kind == loader.kind).and_then(|l| l.version);
        if loader.version.is_none() {
            return Err(Error::Invalid(format!(
                "can't tell which {} version '{}' uses; pick a fixed version in {}",
                loader.kind.label(), inst.name, inst.launcher_label
            )));
        }
    }
    Ok(Manifest::new(&inst.name, mc, &loader).dependencies)
}

// ------------------------------------------------------------------ merging

/// The state both sides started from.
#[derive(Debug, Default)]
struct Base {
    files: BTreeSet<String>,
    absent: BTreeSet<String>,
    overrides: BTreeMap<String, String>,
    /// Pack and instance versions at the last sync. None: first sync.
    deps: Option<(Deps, Deps)>,
}

#[derive(Debug)]
struct Merged {
    side: Side,
    overruled: Vec<String>,
}

fn shas(tree: &Tree) -> BTreeMap<String, String> {
    tree.iter().map(|(p, f)| (p.clone(), f.sha256.clone())).collect()
}

/// Merge an instance with the server's pack. Err: the user has to choose
/// (with the versions, if those differ).
fn merge(mut base: Base, local: &Side, remote: &Side, pick: Option<Pick>) -> std::result::Result<Merged, Option<Versions>> {
    let deps = merge_deps(base.deps.as_ref(), &local.deps, &remote.deps, pick)?;
    let first = base.deps.is_none();
    let had = base.files.difference(&base.absent).count();
    let gutted = had >= MASS_REMOVAL && local.files.len() * 2 < had;
    if first || gutted {
        let extra = local.files.keys().any(|sha| !remote.files.contains_key(sha));
        match pick {
            // Nothing here that the server lacks: just use the pack.
            None if first && !extra => base.files = local.files.keys().cloned().collect(),
            None => return Err(None),
            // The base decides who wins: what only the other side has counts
            // as removed.
            Some(Pick::Server) => {
                base.files = local.files.keys().cloned().collect();
                base.absent.clear();
            }
            Some(Pick::Local) => {
                base.files = remote.files.keys().cloned().collect();
                base.absent.clear();
            }
        }
    }

    let mut overruled = Vec::new();
    let mut files = BTreeMap::new();
    for (sha, r) in &remote.files {
        let l = local.files.get(sha);
        if l.is_none() && base.files.contains(sha) && !base.absent.contains(sha) {
            continue; // removed here
        }
        let mut f = r.clone();
        if let Some(l) = l.filter(|l| r.manual && !l.manual) {
            // This computer found a download for it.
            f = PackFile { path: r.path.clone(), ..l.clone() };
        }
        files.insert(sha.clone(), f);
    }
    let new_on_server: Vec<&PackFile> = remote
        .files
        .iter()
        .filter(|(sha, _)| !base.files.contains(*sha) && !local.files.contains_key(*sha))
        .map(|(_, f)| f)
        .collect();
    let mut paths: BTreeSet<String> = files.values().map(|f| f.path.to_lowercase()).collect();
    for (sha, l) in &local.files {
        if remote.files.contains_key(sha) || base.files.contains(sha) {
            continue; // already there, or removed on the server
        }
        if new_on_server.iter().any(|r| same_mod(r, l)) {
            overruled.push(l.path.clone());
            continue;
        }
        let mut f = l.clone();
        if !paths.insert(f.path.to_lowercase()) {
            f.path = other_path(&f.path, sha);
            paths.insert(f.path.to_lowercase());
        }
        files.insert(sha.clone(), f);
    }

    let mut overrides = Tree::new();
    for path in local.overrides.keys().chain(remote.overrides.keys()) {
        if overrides.contains_key(path) {
            continue;
        }
        let (l, r) = (local.overrides.get(path), remote.overrides.get(path));
        let was = base.overrides.get(path);
        let keep = match (l, r) {
            (Some(l), Some(r)) if l.sha256 == r.sha256 => Some(r),
            _ if l.map(|f| &f.sha256) == was => r, // only the server changed it
            _ if r.map(|f| &f.sha256) == was => l, // only this computer did
            (Some(l), Some(r)) => {
                let local_wins = match pick {
                    Some(Pick::Local) => true,
                    Some(Pick::Server) => false,
                    None => (l.mtime, &l.sha256) > (r.mtime, &r.sha256),
                };
                if !local_wins {
                    overruled.push(path.clone());
                }
                Some(if local_wins { l } else { r })
            }
            // Changed on one side, deleted on the other: keep the change.
            _ => l.or(r),
        };
        if let Some(f) = keep {
            overrides.insert(path.clone(), f.clone());
        }
    }
    overruled.sort();
    overruled.dedup();
    Ok(Merged { side: Side { deps, files, overrides }, overruled })
}

/// Two versions of the same mod (or two files that want the same name).
fn same_mod(a: &PackFile, b: &PackFile) -> bool {
    let folder = |f: &PackFile| f.path.split('/').next().map(str::to_string);
    let modrinth = |f: &PackFile| f.modrinth.as_ref().map(|m| m.project_id.clone());
    let curseforge = |f: &PackFile| f.curseforge.as_ref().map(|c| c.project_id);
    folder(a) == folder(b)
        && (a.path.eq_ignore_ascii_case(&b.path)
            || modrinth(a).is_some_and(|p| modrinth(b) == Some(p))
            || curseforge(a).is_some_and(|p| curseforge(b) == Some(p)))
}

/// `mods/a.jar` -> `mods/a-1f2e3d4.jar`
fn other_path(path: &str, sha: &str) -> String {
    match path.rsplit_once('.') {
        Some((stem, ext)) => format!("{stem}-{}.{ext}", &sha[..7]),
        None => format!("{path}-{}", &sha[..7]),
    }
}

fn same_game(a: &Deps, b: &Deps) -> bool {
    a.get("minecraft") == b.get("minecraft") && loader_in(a).kind == loader_in(b).kind
}

/// Version of Minecraft and the loader the pack should have.
fn merge_deps(
    base: Option<&(Deps, Deps)>,
    local: &Deps,
    remote: &Deps,
    pick: Option<Pick>,
) -> std::result::Result<Deps, Option<Versions>> {
    let changed_here = base.is_some_and(|(_, inst)| inst != local);
    let changed_there = base.is_some_and(|(pack, _)| pack != remote);
    if local == remote || pick == Some(Pick::Local) {
        return Ok(local.clone());
    }
    if !same_game(local, remote) {
        if changed_here && !changed_there && pick.is_none() {
            return Ok(local.clone()); // this computer moved the pack to another version
        }
        return Err(Some(Versions { here: version_label(local), server: version_label(remote) }));
    }
    // Same Minecraft, same loader, other loader version.
    let local_wins = match (changed_here, changed_there) {
        (true, false) => true,
        (false, true) => false,
        (false, false) if base.is_some() => false, // known difference
        _ => newer(loader_in(local).version.as_deref(), loader_in(remote).version.as_deref()),
    };
    Ok(if local_wins { local.clone() } else { remote.clone() })
}

/// "1.20.1 with Fabric"
fn version_label(deps: &Deps) -> String {
    let mc = deps.get("minecraft").map(String::as_str).unwrap_or("?");
    match loader_in(deps).kind {
        LoaderKind::Vanilla => format!("{mc} without a mod loader"),
        kind => format!("{mc} with {}", kind.label()),
    }
}

/// Compare versions number by number: 0.16.10 is newer than 0.16.9.
fn newer(a: Option<&str>, b: Option<&str>) -> bool {
    let nums = |v: Option<&str>| -> Vec<u64> {
        v.unwrap_or_default().split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect()
    };
    (nums(a), a) > (nums(b), b)
}

fn loader_note(inst: &Instance, here: &Deps, pack: &Deps) -> Option<String> {
    let (h, p) = (loader_in(here), loader_in(pack));
    (h.kind == p.kind && newer(p.version.as_deref(), h.version.as_deref())).then(|| {
        format!(
            "The pack uses {} {}, this instance {}. If the game complains, update it in {}.",
            p.kind.label(),
            p.version.unwrap_or_default(),
            h.version.unwrap_or_default(),
            inst.launcher_label
        )
    })
}

fn choice(pack: &str, local: &Side, remote: &Side, versions: Option<Versions>) -> Choice {
    let only = |a: &Side, b: &Side| -> Vec<String> {
        a.files.iter().filter(|(sha, _)| !b.files.contains_key(*sha)).map(|(_, f)| f.path.clone()).collect()
    };
    Choice { pack: pack.to_string(), only_here: only(local, remote), only_server: only(remote, local), versions }
}

fn missing_files(link: &Link, files: &BTreeMap<String, PackFile>) -> Vec<String> {
    link.absent
        .iter()
        .filter(|sha| !link.accepted.contains(*sha))
        .filter_map(|sha| files.get(sha).map(|f| f.path.clone()))
        .collect()
}

// ----------------------------------------------------------------- writing

fn same_content(a: &Tree, b: &Tree) -> bool {
    a.len() == b.len() && a.iter().all(|(p, f)| b.get(p).is_some_and(|g| g.sha256 == f.sha256))
}

/// Display name for a new pack. Launchers that import a file name the
/// instance after the pack, so the name has to lead back to the slug.
fn pack_name(inst_name: &str, slug: &str) -> String {
    let own = slugify(inst_name);
    if own == slug {
        return inst_name.to_string();
    }
    match slug.strip_prefix(&format!("{own}-")).filter(|n| n.parse::<u32>().is_ok()) {
        Some(n) => format!("{inst_name} ({n})"),
        None => slug.to_string(),
    }
}

/// Add what is missing to a sorted list. False if there was nothing to add.
fn add_new<'a, T: Clone + Ord + 'a>(
    list: &mut Vec<T>,
    new: impl Iterator<Item = &'a T>,
    same: impl Fn(&T, &T) -> bool,
) -> bool {
    let known = list.len();
    for n in new {
        if !list.iter().any(|l| same(l, n)) {
            list.push(n.clone());
        }
    }
    list.sort();
    list.len() > known
}

/// Write the merged pack into the mirror and return its file tree.
fn write_mirror(
    inst: &Instance,
    slug: &str,
    mirror: &Path,
    disk: &Disk,
    target: &Side,
    remote: Option<&Remote>,
    lists: &Lists,
) -> Result<Tree> {
    let overrides = mirror.join(OVERRIDES_DIR);
    if remote.is_none() && mirror.exists() {
        // Left over from a pack the server no longer has.
        std::fs::remove_dir_all(mirror).at(mirror)?;
    }
    let mut tree = remote.map(|r| r.tree.clone()).unwrap_or_default();
    for rel in remote.iter().flat_map(|r| r.side.overrides.keys()) {
        if !target.overrides.contains_key(rel) {
            let p = overrides.join(rel);
            std::fs::remove_file(&p).at(&p)?;
            tree.remove(&format!("overrides/{rel}"));
        }
    }
    for (rel, f) in &target.overrides {
        if remote.and_then(|r| r.side.overrides.get(rel)).map(|r| &r.sha256) == Some(&f.sha256) {
            continue;
        }
        let src = inst.game_dir.join(rel);
        write_into(&overrides, rel, &std::fs::read(&src).at(&src)?, f.mtime)?;
        tree.insert(format!("overrides/{rel}"), f.clone());
    }
    write_own_files(&inst.game_dir, mirror, disk, target, &mut tree)?;

    let mut put = |name: &str, bytes: Vec<u8>| -> Result<()> {
        let sha256 = sha256_hex(&bytes);
        if tree.get(name).is_none_or(|f| f.sha256 != sha256) {
            let mtime = now_ms();
            write_into(mirror, name, &bytes, mtime)?;
            tree.insert(name.to_string(), FileEntry { sha256, size: bytes.len() as u64, mtime });
        }
        Ok(())
    };
    let mut worlds = pack::pack_worlds(mirror);
    if add_new(&mut worlds, lists.worlds.iter().filter(|w| is_safe_component(w)), |a, b| a == b) {
        put(WORLDS_FILE, (serde_json::to_string_pretty(&worlds)? + "\n").into_bytes())?;
    }
    let mut maps = pack::pack_maps(mirror);
    if add_new(&mut maps, lists.maps.iter().filter(|m| m.is_valid()), MapItem::same_map) {
        put(MAPS_FILE, (serde_json::to_string_pretty(&maps)? + "\n").into_bytes())?;
    }

    let mut files: Vec<PackFile> = target.files.values().cloned().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = match remote.map(|r| &r.manifest) {
        Some(old) => {
            let mut before = old.files.clone();
            before.sort_by(|a, b| a.path.cmp(&b.path));
            if before == files && old.dependencies == target.deps {
                return Ok(tree);
            }
            let n: u64 = old.version_id.parse().unwrap_or(0);
            Manifest { version_id: (n + 1).to_string(), files, dependencies: target.deps.clone(), ..old.clone() }
        }
        None => Manifest {
            files,
            dependencies: target.deps.clone(),
            sync_id: Some(sha256_hex(format!("{}|{slug}|{}", now_ms(), instance_key(inst)).as_bytes())[..16].into()),
            ..Manifest::new(&pack_name(&inst.name, slug), "", &inst.loader)
        },
    };
    put(INDEX_FILE, manifest.to_json()?.into_bytes())?;
    Ok(tree)
}

/// Put the mods that have no download into the pack itself, if they are on
/// this computer, and take out those that are not needed any more.
fn write_own_files(game_dir: &Path, mirror: &Path, disk: &Disk, target: &Side, tree: &mut Tree) -> Result<()> {
    let own: BTreeMap<String, (&String, &PackFile)> =
        target.files.iter().filter_map(|(sha, f)| Some((f.own_path()?, (sha, f)))).collect();
    let unused = |path: &String| path.split_once('/').is_some_and(|(dir, _)| dir == FILES_DIR) && !own.contains_key(path);
    for path in tree.keys().filter(|p| unused(p)).cloned().collect::<Vec<_>>() {
        let p = mirror.join(&path);
        match std::fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).at(&p),
            _ => tree.remove(&path), // a damaged copy is already gone
        };
    }
    for (path, (sha, f)) in own {
        let Some(on_disk) = disk.hashed.get(sha).filter(|_| f.own_file(mirror).is_none()) else { continue };
        let src = game_dir.join(&on_disk[0]);
        let meta = std::fs::metadata(&src).at(&src)?;
        if meta.len() > MAX_FILE {
            continue; // the user has to take it to the other computers
        }
        let bytes = std::fs::read(&src).at(&src)?;
        if mismatch(f, &bytes).is_some() {
            continue; // it just changed; the next sync sends the new one
        }
        let mtime = mtime_ms(&meta);
        write_into(mirror, &path, &bytes, mtime)?;
        tree.insert(path, FileEntry { sha256: sha256_hex(&bytes), size: meta.len(), mtime });
    }
    Ok(())
}

/// Changes to make to an instance.
#[derive(Debug, Default)]
struct Plan {
    /// Paths to move to the backup.
    remove: Vec<String>,
    /// Files to download (or take from the pack) and where to put them.
    download: Vec<(PackFile, String)>,
    /// Config paths to copy from the mirror.
    write: Vec<String>,
    /// sha1 of pack files that can't be downloaded.
    absent: BTreeSet<String>,
}

fn plan(disk: &Disk, local: &Side, target: &Side, mirror: &Path) -> Plan {
    let mut p = Plan::default();
    let mut taken = BTreeSet::new();
    for (sha, paths) in &disk.hashed {
        if local.files.contains_key(sha) && !target.files.contains_key(sha) {
            p.remove.extend(paths.iter().cloned());
        } else {
            taken.extend(paths.iter().map(|p| p.to_lowercase()));
        }
    }
    p.remove.extend(local.overrides.keys().filter(|path| !target.overrides.contains_key(*path)).cloned());
    for (sha, f) in &target.files {
        if disk.hashed.contains_key(sha) {
            continue;
        }
        if f.manual && f.own_file(mirror).is_none() {
            p.absent.insert(sha.clone());
            continue;
        }
        let free = taken.insert(f.path.to_lowercase());
        let dest = if free { f.path.clone() } else { other_path(&f.path, sha) };
        p.download.push((f.clone(), dest));
    }
    for (path, f) in &target.overrides {
        if local.overrides.get(path).map(|l| &l.sha256) != Some(&f.sha256) {
            p.write.push(path.clone());
        }
    }
    p
}

/// A linked `config` or `mods` folder is the user's choice; links deeper
/// inside are not written through.
fn check_nested_links(game_dir: &Path, rel: &str) -> Result<()> {
    let mut cur = game_dir.to_path_buf();
    for (i, part) in rel.split('/').enumerate() {
        cur.push(part);
        let link = i > 0 && std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink());
        if link {
            return Err(Error::Invalid(format!("refusing to write through the link {}", cur.display())));
        }
    }
    Ok(())
}

/// Move `remove` and everything in the way of `place` to a backup, then
/// move the new files in. Undone if any step fails.
fn swap(game_dir: &Path, remove: &[String], place: &[(PathBuf, String)]) -> Result<Backup> {
    let mut backup = Backup::new(game_dir);
    let mut placed = Vec::new();
    let mut run = || -> Result<()> {
        for rel in remove {
            backup.stash(game_dir, rel)?;
        }
        for (src, rel) in place {
            backup.stash(game_dir, rel)?;
            pack::move_file(src, &game_dir.join(rel))?;
            placed.push(rel);
        }
        Ok(())
    };
    match run() {
        Ok(()) => Ok(backup),
        Err(e) => {
            for rel in placed.iter().rev() {
                let _ = std::fs::remove_file(game_dir.join(rel));
            }
            backup.restore(game_dir);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Hashes, Loader, ModrinthRef};

    fn sha(id: &str) -> String {
        hex::encode(sha1::Sha1::digest(id.as_bytes()))
    }

    /// `name` is also the content; `project` groups versions of one mod.
    fn file(name: &str, project: &str) -> PackFile {
        PackFile {
            path: format!("mods/{name}.jar"),
            hashes: Hashes { sha1: sha(name), sha512: String::new() },
            env: None,
            downloads: vec![format!("https://cdn.modrinth.com/{name}.jar")],
            file_size: 1,
            modrinth: Some(ModrinthRef { project_id: project.into(), version_id: name.into() }),
            curseforge: None,
            manual: false,
        }
    }

    fn deps(mc: &str, loader: &str) -> Deps {
        let l = Loader { kind: LoaderKind::Fabric, version: Some(loader.into()) };
        Manifest::new("x", mc, &l).dependencies
    }

    /// Mods named `project` or `project-version`.
    fn side(mods: &[&str]) -> Side {
        let files = mods.iter().map(|m| file(m, m.split('-').next().unwrap())).map(|f| (f.hashes.sha1.clone(), f)).collect();
        Side { deps: deps("1.20.1", "0.15.0"), files, overrides: Tree::new() }
    }

    fn base(mods: &[&str]) -> Base {
        let d = deps("1.20.1", "0.15.0");
        Base { files: mods.iter().map(|m| sha(m)).collect(), deps: Some((d.clone(), d)), ..Default::default() }
    }

    fn names(s: &Side) -> Vec<String> {
        let mut v: Vec<String> =
            s.files.values().map(|f| f.file_name().trim_end_matches(".jar").to_string()).collect();
        v.sort();
        v
    }

    fn merged(b: Base, l: &[&str], r: &[&str]) -> (Vec<String>, Vec<String>) {
        let m = merge(b, &side(l), &side(r), None).unwrap();
        (names(&m.side), m.overruled)
    }

    #[test]
    fn adds_and_removes_travel_both_ways() {
        // Here: b removed, c added. Server: a removed, d added.
        let (got, lost) = merged(base(&["a", "b", "z"]), &["a", "z", "c"], &["b", "z", "d"]);
        assert_eq!(got, ["c", "d", "z"]);
        assert!(lost.is_empty());
    }

    #[test]
    fn one_version_per_mod() {
        // Updated here only.
        assert_eq!(merged(base(&["sodium-1"]), &["sodium-2"], &["sodium-1"]).0, ["sodium-2"]);
        // Updated on both sides to different versions: the server's stays.
        let (got, lost) = merged(base(&["sodium-1"]), &["sodium-2"], &["sodium-3"]);
        assert_eq!(got, ["sodium-3"]);
        assert_eq!(lost, ["mods/sodium-2.jar"]);
        // To the same version: no conflict.
        assert_eq!(merged(base(&["sodium-1"]), &["sodium-2"], &["sodium-2"]), (vec!["sodium-2".into()], vec![]));
        // Updated on one side, removed on the other: keep the update.
        assert_eq!(merged(base(&["sodium-1"]), &["sodium-2"], &[]).0, ["sodium-2"]);
        assert_eq!(merged(base(&["sodium-1"]), &[], &["sodium-2"]).0, ["sodium-2"]);
    }

    #[test]
    fn absent_files_are_not_removals() {
        let mut b = base(&["a", "manual"]);
        b.absent.insert(sha("manual"));
        assert_eq!(merged(b, &["a"], &["a", "manual"]).0, ["a", "manual"]);
    }

    #[test]
    fn mods_without_a_download_go_into_the_pack() {
        let tmp = tempfile::tempdir().unwrap();
        let (game, mirror) = (tmp.path().join("game"), tmp.path().join("pack"));
        std::fs::create_dir_all(game.join("mods")).unwrap();
        let own = |name: &str| PackFile { manual: true, downloads: Vec::new(), file_size: 0, ..file(name, name) };
        let path = |name: &str| format!("files/{}", sha(name));
        let mut target = side(&["sodium-1"]);
        target.files.extend(["private", "changed", "elsewhere"].map(|n| (sha(n), own(n))));
        let mut disk = Disk { hashed: BTreeMap::new(), configs: Tree::new(), skipped: Vec::new() };
        for (name, content) in [("sodium-1", "sodium-1"), ("private", "private"), ("changed", "just now")] {
            std::fs::write(game.join(format!("mods/{name}.jar")), content).unwrap();
            disk.hashed.insert(sha(name), vec![format!("mods/{name}.jar")]);
        }
        // Zeros, one byte more than the server takes.
        let huge = "e86b0f6894957e6491651921c60fe783069885c2";
        std::fs::File::create(game.join("mods/huge.jar")).unwrap().set_len(MAX_FILE + 1).unwrap();
        target.files.insert(huge.into(), PackFile { hashes: Hashes { sha1: huge.into(), sha512: String::new() }, ..own("huge") });
        disk.hashed.insert(huge.into(), vec!["mods/huge.jar".into()]);

        let settings = FileEntry { sha256: "x".into(), size: 1, mtime: 1 };
        let mut tree = Tree::from([("overrides/options.txt".to_string(), settings)]);
        write_own_files(&game, &mirror, &disk, &target, &mut tree).unwrap();
        assert_eq!(tree.keys().collect::<Vec<_>>(), [&path("private"), "overrides/options.txt"]);
        assert_eq!(tree[&path("private")].sha256, sha256_hex(b"private"));
        assert_eq!(std::fs::read(mirror.join(path("private"))).unwrap(), b"private");

        // A computer that has none of these files gets the one from the pack.
        disk.hashed.clear();
        let p = plan(&disk, &side(&[]), &target, &mirror);
        assert_eq!(p.absent, BTreeSet::from([huge.to_string(), sha("changed"), sha("elsewhere")]));
        assert_eq!(p.download.iter().map(|(_, to)| to.as_str()).collect::<BTreeSet<_>>(), ["mods/private.jar", "mods/sodium-1.jar"].into());

        // Somebody found a download, or removed the mod.
        let mut other = tree.clone();
        target.files.insert(sha("private"), file("private", "private"));
        write_own_files(&game, &mirror, &disk, &target, &mut tree).unwrap();
        assert_eq!(tree.keys().collect::<Vec<_>>(), ["overrides/options.txt"]);
        assert!(!mirror.join(path("private")).exists());
        target.files.clear();
        write_own_files(&game, &mirror, &disk, &target, &mut other).unwrap();
        assert_eq!(other, tree);
    }

    #[test]
    fn first_sync_asks_only_when_something_would_be_lost() {
        let first = Base::default;
        // Same mods, or a subset: no question.
        assert_eq!(merged(first(), &["a", "b"], &["a", "b"]).0, ["a", "b"]);
        assert_eq!(merged(first(), &["a"], &["a", "b"]).0, ["a", "b"]);
        assert_eq!(merged(first(), &[], &["a", "b"]).0, ["a", "b"]);
        // Extra mods here: ask, then do as told.
        let (l, r) = (side(&["a", "x"]), side(&["a", "b"]));
        assert!(matches!(merge(first(), &l, &r, None), Err(None)));
        assert_eq!(names(&merge(first(), &l, &r, Some(Pick::Server)).unwrap().side), ["a", "b"]);
        assert_eq!(names(&merge(first(), &l, &r, Some(Pick::Local)).unwrap().side), ["a", "x"]);
        let c = choice("Pack", &l, &r, None);
        assert_eq!((c.only_here, c.only_server), (vec!["mods/x.jar".to_string()], vec!["mods/b.jar".to_string()]));
    }

    #[test]
    fn losing_most_mods_asks_first() {
        let all = ["a", "b", "c", "d", "e", "f"];
        assert!(matches!(merge(base(&all), &side(&["a"]), &side(&all), None), Err(None)));
        assert_eq!(names(&merge(base(&all), &side(&["a"]), &side(&all), Some(Pick::Server)).unwrap().side), all);
        assert_eq!(names(&merge(base(&all), &side(&["a"]), &side(&all), Some(Pick::Local)).unwrap().side), ["a"]);
        // Updating everything at once is not a loss.
        let new = ["a-2", "b-2", "c-2", "d-2", "e-2", "f-2"];
        assert_eq!(merged(base(&all), &new, &all).0, new);
    }

    #[test]
    fn same_file_name_twice_gets_a_new_name() {
        // `x` is on disk as mods/taken.jar, but the pack calls another file that.
        let mut l = side(&["x"]);
        l.files.get_mut(&sha("x")).unwrap().path = "mods/taken.jar".into();
        let mut r = side(&["y"]);
        r.files.get_mut(&sha("y")).unwrap().path = "mods/Taken.jar".into();
        let mut b = base(&["y"]);
        b.absent.insert(sha("y"));
        let m = merge(b, &l, &r, None).unwrap();
        let paths: BTreeSet<String> = m.side.files.values().map(|f| f.path.clone()).collect();
        assert_eq!(paths, BTreeSet::from(["mods/Taken.jar".to_string(), format!("mods/taken-{}.jar", &sha("x")[..7])]));
    }

    fn cfg(entries: &[(&str, &str, i64)]) -> Tree {
        entries.iter().map(|(p, c, t)| (p.to_string(), FileEntry { sha256: c.to_string(), size: 1, mtime: *t })).collect()
    }

    #[test]
    fn configs_merge_per_file() {
        let mut b = base(&[]);
        b.overrides = shas(&cfg(&[("same", "0", 0), ("here", "0", 0), ("there", "0", 0), ("both-l", "0", 0), ("both-r", "0", 0), ("del-l", "0", 0), ("del-r", "0", 0), ("edit-del", "0", 0)]));
        let mut l = side(&[]);
        l.overrides = cfg(&[("same", "0", 1), ("here", "1", 1), ("there", "0", 9), ("both-l", "1", 9), ("both-r", "1", 1), ("del-r", "0", 1), ("edit-del", "1", 1), ("new-l", "1", 1)]);
        let mut r = side(&[]);
        r.overrides = cfg(&[("same", "0", 0), ("here", "0", 9), ("there", "2", 1), ("both-l", "2", 1), ("both-r", "2", 9), ("del-l", "0", 0), ("new-r", "2", 1)]);
        let m = merge(b, &l, &r, None).unwrap();
        let got: Vec<(&str, &str)> = m.side.overrides.iter().map(|(p, f)| (p.as_str(), f.sha256.as_str())).collect();
        assert_eq!(
            got,
            [("both-l", "1"), ("both-r", "2"), ("edit-del", "1"), ("here", "1"), ("new-l", "1"), ("new-r", "2"), ("same", "0"), ("there", "2")]
        );
        assert_eq!(m.overruled, ["both-r"]);
        // On a first sync the choice also decides about differing configs.
        let first = |pick| merge(Base::default(), &l, &r, pick).unwrap().side.overrides["both-l"].sha256.clone();
        assert_eq!(first(None), "1");
        assert_eq!(first(Some(Pick::Server)), "2");
        assert_eq!(first(Some(Pick::Local)), "1");
    }

    #[test]
    fn versions() {
        let (old, new, other_mc) = (deps("1.20.1", "0.15.9"), deps("1.20.1", "0.15.10"), deps("1.21", "0.15.9"));
        let linked = |pack: &Deps, inst: &Deps| Some((pack.clone(), inst.clone()));
        let m = |b: Option<(Deps, Deps)>, l: &Deps, r: &Deps, p| merge_deps(b.as_ref(), l, r, p);
        // Loader version: the changed one, or the higher one on a first sync.
        assert_eq!(m(None, &old, &new, None).unwrap(), new);
        assert_eq!(m(None, &new, &old, None).unwrap(), new);
        assert_eq!(m(linked(&new, &new), &old, &new, None).unwrap(), old);
        assert_eq!(m(linked(&new, &old), &old, &new, None).unwrap(), new, "a known difference stays quiet");
        // Another Minecraft version: moved here, or a question.
        assert_eq!(m(linked(&old, &old), &other_mc, &old, None).unwrap(), other_mc);
        for b in [None, linked(&old, &old)] {
            let v = m(b.clone(), &old, &other_mc, None).unwrap_err().unwrap();
            assert_eq!((v.here.as_str(), v.server.as_str()), ("1.20.1 with Fabric", "1.21 with Fabric"));
            assert!(m(b.clone(), &old, &other_mc, Some(Pick::Server)).is_err());
            assert_eq!(m(b, &old, &other_mc, Some(Pick::Local)).unwrap(), old);
        }
        assert!(newer(Some("21.1.77"), Some("21.1.9")));
        assert!(!newer(Some("1.0"), Some("1.0")));
    }

    #[test]
    fn pack_names_lead_back_to_their_slug() {
        for (inst, slug) in [("Otherworld [D&D]", "otherworld-d-d"), ("Otherworld [D&D]", "otherworld-d-d-2"), ("Other", "renamed-pack")] {
            assert_eq!(slugify(&pack_name(inst, slug)), slug);
        }
        assert_eq!(pack_name("Otherworld", "otherworld-2"), "Otherworld (2)");
    }

    #[test]
    fn failed_swap_puts_everything_back() {
        let tmp = tempfile::tempdir().unwrap();
        let g = tmp.path().join("game");
        std::fs::create_dir_all(g.join("mods")).unwrap();
        std::fs::write(g.join("mods/old.jar"), b"old").unwrap();
        std::fs::write(g.join("options.txt"), b"mine").unwrap();
        let new = tmp.path().join("new");
        std::fs::write(&new, b"theirs").unwrap();
        let place = [(new, "options.txt".to_string()), (tmp.path().join("missing"), "mods/new.jar".to_string())];
        assert!(swap(&g, &["mods/old.jar".into()], &place).is_err());
        assert_eq!(std::fs::read(g.join("mods/old.jar")).unwrap(), b"old");
        assert_eq!(std::fs::read(g.join("options.txt")).unwrap(), b"mine");
        assert!(!g.join("mods/new.jar").exists());
    }

    #[test]
    fn only_files_directly_in_mod_folders_are_hashed() {
        for ok in ["mods/a.jar", "resourcepacks/My Pack.zip", "shaderpacks/x.ZIP"] {
            assert!(is_hashed_path(ok), "{ok}");
        }
        for bad in ["mods/a.jar.disabled", "mods/.index/a.jar", "config/a.jar", "mods/../a.jar", "mods\\a.jar", "a.jar"] {
            assert!(!is_hashed_path(bad), "{bad}");
        }
    }
}
