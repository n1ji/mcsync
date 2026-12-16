//! Map mod data (JourneyMap first, Xaero's minimap/world map too), synced per
//! world or server and independently of world snapshots, so maps also sync
//! for multiplayer servers that have no local save.
//!
//! There is no lock: two machines may explore different areas at once, so
//! the merge is per file.
//! - Map tiles and other data files: the newest copy wins (mtime, then hash
//!   as a deterministic tie-break).
//! - Waypoints: the union of both sides, deduplicated by name + position.
//!   Waypoint files whose format is not recognised fall back to newest-wins,
//!   and the other copy stays in the local backup.
//! - Nothing is deleted on either side: a file removed on one machine comes
//!   back from the other. Deleted waypoints come back the same way.
//!
//! Every local file a merge is about to overwrite is first saved into a
//! `tar.zst` backup under the app data dir.
//!
//! The folder layout differs between mod versions and was not verified on a
//! real install, so the roots are configurable in [`MapSettings`].

use crate::client::{MapFile, MapManifest, SyncClient};
use crate::error::{Error, IoContext, Result};
use crate::manifest::slugify;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::Digest as _;
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// Largest single map file that is synced.
pub const MAX_MAP_FILE: u64 = 64 * 1024 * 1024;
/// Target size of one blob upload/download batch.
pub const BATCH_BYTES: u64 = 32 * 1024 * 1024;
/// Max blobs in one batch.
pub const BATCH_ENTRIES: usize = 512;
/// Local backups kept per map item.
pub const KEEP_MAP_BACKUPS: usize = 10;
const MAX_ATTEMPTS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MapSettings {
    pub enabled: bool,
    /// Relative to the game dir; each holds `sp/<world>` and `mp/<server>`.
    pub journeymap_roots: Vec<String>,
    /// Relative to the game dir; each holds one folder per world/server.
    pub xaero_minimap_roots: Vec<String>,
    pub xaero_worldmap_roots: Vec<String>,
}

impl Default for MapSettings {
    fn default() -> Self {
        MapSettings {
            enabled: true,
            journeymap_roots: vec!["journeymap/data".into()],
            // Newer Xaero versions use `xaero/...`, older ones the top-level folders.
            xaero_minimap_roots: vec!["xaero/minimap".into(), "XaeroWaypoints".into()],
            xaero_worldmap_roots: vec!["xaero/world-map".into(), "XaeroWorldMap".into()],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MapMod {
    JourneyMap,
    XaeroMinimap,
    XaeroWorldMap,
}

impl MapMod {
    fn tag(self) -> &'static str {
        match self {
            MapMod::JourneyMap => "jm",
            MapMod::XaeroMinimap => "xmm",
            MapMod::XaeroWorldMap => "xwm",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MapMod::JourneyMap => "JourneyMap",
            MapMod::XaeroMinimap => "Xaero's Minimap",
            MapMod::XaeroWorldMap => "Xaero's World Map",
        }
    }
}

/// One syncable map: a mod's data folder for one world or server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MapItem {
    pub kind: MapMod,
    /// JourneyMap only: `sp` (singleplayer) or `mp` (multiplayer).
    pub scope: Option<String>,
    /// World or server folder name as the mod wrote it.
    pub name: String,
    pub dir: PathBuf,
}

fn trunc_slug(s: &str, n: usize) -> String {
    let t: String = slugify(s).chars().take(n).collect();
    let t = t.trim_end_matches('-');
    if t.is_empty() { "x".into() } else { t.to_string() }
}

impl MapItem {
    /// Server id: `<pack>__<mod>[-sp|-mp]-<name>-<hash>`, valid as a server
    /// id (`[a-z0-9._-]`, at most 128 chars).
    pub fn id(&self, pack: &str) -> String {
        let key = format!("{}|{}|{}", self.kind.tag(), self.scope.as_deref().unwrap_or(""), self.name);
        let h = hex::encode(sha1::Sha1::digest(key.as_bytes()));
        let scope = self.scope.as_deref().map(|s| format!("-{s}")).unwrap_or_default();
        format!("{}__{}{}-{}-{}", trunc_slug(pack, 40), self.kind.tag(), scope, trunc_slug(&self.name, 48), &h[..8])
    }

    pub fn label(&self) -> String {
        match self.scope.as_deref() {
            Some("mp") => format!("{} (server {})", self.kind.label(), self.name),
            _ => format!("{} ({})", self.kind.label(), self.name),
        }
    }
}

/// A root from settings: relative, no `..`, no drive prefix.
fn safe_root(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.contains(':')
        && Path::new(rel).components().all(|c| matches!(c, Component::Normal(_)))
}

fn subdirs(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        // DirEntry::file_type does not follow symlinks.
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.') && crate::launcher::is_safe_component(n))
        .collect();
    out.sort();
    out
}

/// Map items found in a game dir. When two roots of the same mod hold the
/// same world name, the first root wins.
pub fn list_map_items(game_dir: &Path, cfg: &MapSettings) -> Vec<MapItem> {
    let mut out: Vec<MapItem> = Vec::new();
    if !cfg.enabled {
        return out;
    }
    let mut seen = BTreeSet::new();
    let mut push = |out: &mut Vec<MapItem>, item: MapItem| {
        if seen.insert((item.kind, item.scope.clone(), item.name.clone())) {
            out.push(item);
        }
    };
    for root in cfg.journeymap_roots.iter().filter(|r| safe_root(r)) {
        for scope in ["sp", "mp"] {
            let base = game_dir.join(root).join(scope);
            for name in subdirs(&base) {
                let dir = base.join(&name);
                push(&mut out, MapItem { kind: MapMod::JourneyMap, scope: Some(scope.into()), name, dir });
            }
        }
    }
    for (kind, roots) in [
        (MapMod::XaeroMinimap, &cfg.xaero_minimap_roots),
        (MapMod::XaeroWorldMap, &cfg.xaero_worldmap_roots),
    ] {
        for root in roots.iter().filter(|r| safe_root(r)) {
            let base = game_dir.join(root);
            for name in subdirs(&base) {
                let dir = base.join(&name);
                push(&mut out, MapItem { kind, scope: None, name, dir });
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileClass {
    /// Never synced: caches, temp files, the mods' own backups.
    Skip,
    /// Tiles and other data: newest copy wins.
    NewestWins,
    /// JourneyMap waypoint JSON (one waypoint per file or a collection).
    JsonWaypoints,
    /// Xaero's minimap `waypoint:...` text files.
    XaeroWaypoints,
}

pub fn classify(kind: MapMod, rel: &str) -> FileClass {
    let lower = rel.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('/').collect();
    let name = parts.last().copied().unwrap_or("");
    if parts
        .iter()
        .any(|p| p.starts_with('.') || matches!(*p, "cache" | "caches" | "temp" | "tmp") || p.contains("backup"))
    {
        return FileClass::Skip;
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if matches!(ext, "tmp" | "bak" | "lock" | "log" | "part" | "old") {
        return FileClass::Skip;
    }
    match kind {
        MapMod::JourneyMap if parts.contains(&"waypoints") && matches!(ext, "json" | "dat") => FileClass::JsonWaypoints,
        MapMod::XaeroMinimap if ext == "txt" => FileClass::XaeroWaypoints,
        _ => FileClass::NewestWins,
    }
}

/// A path from a (possibly untrusted) map manifest: `/`-separated, relative,
/// every component a safe file name.
pub fn valid_map_path(rel: &str) -> bool {
    !rel.is_empty()
        && rel.len() <= 512
        && !rel.contains('\\')
        && rel.split('/').all(crate::launcher::is_safe_component)
}

fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path).at(path)?;
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h).at(path)?;
    Ok(hex::encode(h.finalize()))
}

/// Hashes of local files keyed by path, reused while size and mtime match.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct HashCache {
    files: BTreeMap<String, (u64, i64, String)>,
}

impl HashCache {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).at(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?).at(&tmp)?;
        std::fs::rename(&tmp, path).at(path)
    }

    fn remember(&mut self, item_dir: &Path, rel: &str, sha: &str) {
        if let Ok(meta) = std::fs::metadata(item_dir.join(rel)) {
            self.files.insert(rel.to_string(), (meta.len(), mtime_ms(&meta), sha.to_string()));
        }
    }
}

/// Scan a map item into a manifest. Symlinks are not followed.
pub fn scan(item: &MapItem, cache: &mut HashCache) -> Result<MapManifest> {
    let mut out = MapManifest::new();
    let mut fresh = BTreeMap::new();
    for e in walkdir::WalkDir::new(&item.dir).follow_links(false).into_iter().filter_map(|e| e.ok()) {
        if !e.file_type().is_file() {
            continue;
        }
        let Ok(rel) = e.path().strip_prefix(&item.dir) else { continue };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if !valid_map_path(&rel) || classify(item.kind, &rel) == FileClass::Skip {
            continue;
        }
        let meta = e.metadata().map_err(|err| Error::Invalid(err.to_string()))?;
        if meta.len() > MAX_MAP_FILE {
            tracing::warn!("skipping {rel}: larger than {MAX_MAP_FILE} bytes");
            continue;
        }
        let (size, mtime) = (meta.len(), mtime_ms(&meta));
        let sha = match cache.files.get(&rel) {
            Some((s, m, sha)) if *s == size && *m == mtime => sha.clone(),
            _ => sha256_file(e.path())?,
        };
        fresh.insert(rel.clone(), (size, mtime, sha.clone()));
        out.insert(rel, MapFile { sha256: sha, size, mtime });
    }
    cache.files = fresh;
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Same,
    Local,
    Remote,
    Merge,
}

fn local_is_newer(l: &MapFile, r: &MapFile) -> bool {
    l.mtime > r.mtime || (l.mtime == r.mtime && l.sha256 > r.sha256)
}

pub fn decide(class: FileClass, local: Option<&MapFile>, remote: Option<&MapFile>) -> Option<Decision> {
    Some(match (local, remote) {
        (None, None) => return None,
        (Some(_), None) => Decision::Local,
        (None, Some(_)) => Decision::Remote,
        (Some(l), Some(r)) if l.sha256 == r.sha256 => Decision::Same,
        (Some(_), Some(_)) if matches!(class, FileClass::JsonWaypoints | FileClass::XaeroWaypoints) => Decision::Merge,
        (Some(l), Some(r)) => {
            if local_is_newer(l, r) {
                Decision::Local
            } else {
                Decision::Remote
            }
        }
    })
}

// ---------------------------------------------------------------- waypoints

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub bytes: Vec<u8>,
    /// False when the format was not recognised and the newer copy was kept.
    pub merged: bool,
}

/// Merge two versions of a waypoint file.
pub fn merge_waypoints(class: FileClass, newer: &[u8], older: &[u8]) -> Merged {
    let merged = match class {
        FileClass::JsonWaypoints => merge_json(newer, older),
        FileClass::XaeroWaypoints => match (std::str::from_utf8(newer), std::str::from_utf8(older)) {
            (Ok(n), Ok(o)) => Some(merge_xaero(n, o).into_bytes()),
            _ => None,
        },
        _ => None,
    };
    match merged {
        Some(bytes) => Merged { bytes, merged: true },
        None => Merged { bytes: newer.to_vec(), merged: false },
    }
}

fn num_key(v: Option<&Value>) -> Option<String> {
    let v = v?;
    if let Some(i) = v.as_i64() {
        return Some(i.to_string());
    }
    // 12.0 and 12 are the same block.
    v.as_f64().map(|f| format!("{}", f.floor() as i64))
}

/// Name + position of a waypoint object, or None if it doesn't look like one.
fn wp_key(v: &Value) -> Option<String> {
    let o = v.as_object()?;
    let name = o.get("name")?.as_str()?;
    let pos = o.get("pos").and_then(Value::as_object).unwrap_or(o);
    let x = num_key(pos.get("x"))?;
    let z = num_key(pos.get("z"))?;
    let y = num_key(pos.get("y")).unwrap_or_default();
    Some(format!("{name}\u{0}{x}\u{0}{y}\u{0}{z}"))
}

fn merge_json(newer: &[u8], older: &[u8]) -> Option<Vec<u8>> {
    let n: Value = serde_json::from_slice(newer).ok()?;
    let o: Value = serde_json::from_slice(older).ok()?;
    if wp_key(&n).is_some() && wp_key(&o).is_some() {
        // One waypoint per file: the same waypoint edited on both sides.
        return Some(newer.to_vec());
    }
    let merged = merge_collections(n, o)?;
    serde_json::to_vec_pretty(&merged).ok()
}

fn all_waypoints<'a>(mut it: impl Iterator<Item = &'a Value>) -> bool {
    it.all(|v| wp_key(v).is_some())
}

fn merge_collections(n: Value, o: Value) -> Option<Value> {
    match (n, o) {
        (Value::Array(mut a), Value::Array(b)) if all_waypoints(a.iter().chain(b.iter())) => {
            let mut seen: BTreeSet<String> = a.iter().filter_map(wp_key).collect();
            for wp in b {
                if wp_key(&wp).is_some_and(|k| seen.insert(k)) {
                    a.push(wp);
                }
            }
            Some(Value::Array(a))
        }
        (Value::Object(mut a), Value::Object(b)) => {
            let is_wp_map = |m: &serde_json::Map<String, Value>| !m.is_empty() && all_waypoints(m.values());
            if (is_wp_map(&a) || a.is_empty()) && (is_wp_map(&b) || b.is_empty()) && !(a.is_empty() && b.is_empty()) {
                // Waypoints keyed by id: union ids, then dedupe by name + position.
                let mut seen: BTreeSet<String> = a.values().filter_map(wp_key).collect();
                for (id, wp) in b {
                    if a.contains_key(&id) {
                        continue;
                    }
                    if wp_key(&wp).is_some_and(|k| seen.insert(k)) {
                        a.insert(id, wp);
                    }
                }
                return Some(Value::Object(a));
            }
            // A container: merge its `waypoints` entry; for other maps (e.g.
            // groups) add entries only the older side has; scalars: newer wins.
            let wp_field = a.keys().find(|k| k.eq_ignore_ascii_case("waypoints")).cloned()?;
            let mut out = a.clone();
            for (k, ov) in b {
                match (a.remove(&k), ov) {
                    (Some(nv), ov) if k == wp_field => {
                        out.insert(k, merge_collections(nv, ov)?);
                    }
                    (Some(Value::Object(mut nm)), Value::Object(om)) => {
                        for (ik, iv) in om {
                            nm.entry(ik).or_insert(iv);
                        }
                        out.insert(k, Value::Object(nm));
                    }
                    (Some(_), _) => {}
                    (None, ov) => {
                        out.insert(k, ov);
                    }
                }
            }
            Some(Value::Object(out))
        }
        _ => None,
    }
}

/// Xaero's minimap waypoint files: `waypoint:name:initials:x:y:z:...` lines.
/// Non-waypoint lines (headers, sets) come from the newer file.
fn merge_xaero(newer: &str, older: &str) -> String {
    fn key(line: &str) -> Option<String> {
        let f: Vec<&str> = line.trim_end_matches('\r').split(':').collect();
        (f.first() == Some(&"waypoint") && f.len() >= 6).then(|| format!("{}\u{0}{}\u{0}{}\u{0}{}", f[1], f[3], f[4], f[5]))
    }
    let mut out: Vec<&str> = newer.lines().collect();
    let mut seen: BTreeSet<String> = out.iter().filter_map(|l| key(l)).collect();
    for line in older.lines() {
        if key(line).is_some_and(|k| seen.insert(k)) {
            out.push(line);
        }
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

// ------------------------------------------------------------- local files

fn check_no_symlinks(item_dir: &Path, target: &Path) -> Result<()> {
    let rel = target.strip_prefix(item_dir).map_err(|_| Error::Invalid("path escapes map folder".into()))?;
    let mut cur = item_dir.to_path_buf();
    for c in rel.components() {
        cur.push(c);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(Error::Invalid(format!("refusing to write through symlink {}", cur.display())))
            }
            _ => {}
        }
    }
    Ok(())
}

/// Write a file inside the item atomically and set its mtime.
fn write_into(item_dir: &Path, rel: &str, bytes: &[u8], mtime: i64) -> Result<()> {
    if !valid_map_path(rel) {
        return Err(Error::Invalid(format!("unsafe map path {rel:?}")));
    }
    let target = item_dir.join(rel);
    check_no_symlinks(item_dir, &target)?;
    let parent = target.parent().expect("has parent");
    std::fs::create_dir_all(parent).at(parent)?;
    let name = target.file_name().expect("file name").to_string_lossy();
    let tmp = parent.join(format!(".{name}.mcsync-tmp"));
    {
        let mut f = std::fs::File::create(&tmp).at(&tmp)?;
        std::io::Write::write_all(&mut f, bytes).at(&tmp)?;
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_millis(mtime.max(0) as u64);
        f.set_modified(t).at(&tmp)?;
    }
    std::fs::rename(&tmp, &target).at(&target)
}

/// Save the current local copies of `rels` into a new `tar.zst` under
/// `backup_dir`, then prune old backups.
pub fn backup_files(item_dir: &Path, rels: &[String], backup_dir: &Path) -> Result<Option<PathBuf>> {
    let existing: Vec<&String> = rels.iter().filter(|r| item_dir.join(r.as_str()).is_file()).collect();
    if existing.is_empty() {
        return Ok(None);
    }
    std::fs::create_dir_all(backup_dir).at(backup_dir)?;
    let mut out = backup_dir.join(format!("{}.tar.zst", now_ms()));
    while out.exists() {
        out = backup_dir.join(format!("{}.tar.zst", now_ms() + 1));
    }
    {
        let file = std::fs::File::create(&out).at(&out)?;
        let enc = zstd::Encoder::new(file, 3).at(&out)?.auto_finish();
        let mut tar = tar::Builder::new(enc);
        for rel in existing {
            let src = item_dir.join(rel.as_str());
            tar.append_path_with_name(&src, rel.as_str()).at(&src)?;
        }
        tar.into_inner().at(&out)?;
    }
    let mut all: Vec<PathBuf> = std::fs::read_dir(backup_dir)
        .at(backup_dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(".tar.zst"))
        .collect();
    all.sort();
    while all.len() > KEEP_MAP_BACKUPS {
        let p = all.remove(0);
        std::fs::remove_file(&p).at(&p)?;
    }
    Ok(Some(out))
}

// -------------------------------------------------------------- blob tars

/// A plain tar of blobs, each named by its sha256.
pub fn blob_tar(blobs: &[(String, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut b = tar::Builder::new(Vec::new());
    for (sha, data) in blobs {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, sha, data.as_slice()).map_err(|e| Error::Invalid(e.to_string()))?;
    }
    b.into_inner().map_err(|e| Error::Invalid(e.to_string()))
}

/// Read a blob tar, checking every name is a sha256 that matches its data.
pub fn read_blob_tar(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut ar = tar::Archive::new(bytes);
    for entry in ar.entries().map_err(|e| Error::Invalid(e.to_string()))? {
        let mut entry = entry.map_err(|e| Error::Invalid(e.to_string()))?;
        if !entry.header().entry_type().is_file() || entry.size() > MAX_MAP_FILE {
            return Err(Error::Invalid("bad entry in blob batch".into()));
        }
        let name = entry.path().map_err(|e| Error::Invalid(e.to_string()))?.to_string_lossy().into_owned();
        let mut data = Vec::with_capacity(entry.size() as usize);
        std::io::Read::read_to_end(&mut entry, &mut data).map_err(|e| Error::Invalid(e.to_string()))?;
        if sha256_hex(&data) != name {
            return Err(Error::Invalid(format!("blob {name} does not match its hash")));
        }
        out.insert(name, data);
    }
    Ok(out)
}

/// Split items into batches of at most [`BATCH_BYTES`] / [`BATCH_ENTRIES`].
fn batches<T: Clone>(items: &[(T, u64)]) -> Vec<Vec<T>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut size = 0;
    for (it, sz) in items {
        if !cur.is_empty() && (size + sz > BATCH_BYTES || cur.len() >= BATCH_ENTRIES) {
            out.push(std::mem::take(&mut cur));
            size = 0;
        }
        cur.push(it.clone());
        size += sz;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

// -------------------------------------------------------------------- sync

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MapReport {
    pub id: String,
    pub label: String,
    /// Server revision after the sync.
    pub revision: u64,
    pub downloaded: usize,
    pub uploaded: usize,
    pub merged: usize,
    /// Waypoint files whose format was not recognised: the newer copy was
    /// kept and the other one is in the backup.
    pub unmerged: Vec<String>,
    /// Backup of the local files this sync overwrote.
    pub backups: Vec<PathBuf>,
}

/// Where a map item's hash cache and backups live (outside the game dir, so
/// the map mod never sees them).
pub struct MapPaths {
    pub cache: PathBuf,
    pub backups: PathBuf,
}

impl MapPaths {
    pub fn under(data_dir: &Path, id: &str) -> Self {
        MapPaths { cache: data_dir.join("map-cache").join(format!("{id}.json")), backups: data_dir.join("map-backups").join(id) }
    }

    pub fn default_for(id: &str) -> Self {
        Self::under(&crate::config::data_dir(), id)
    }
}

enum Attempt {
    Done,
    Retry,
}

/// Two-way merge of one map item with the server.
pub async fn sync_map(client: &SyncClient, item: &MapItem, id: &str, paths: &MapPaths) -> Result<MapReport> {
    let mut report = MapReport { id: id.to_string(), label: item.label(), ..Default::default() };
    let mut cache = HashCache::load(&paths.cache);
    for _ in 0..MAX_ATTEMPTS {
        let res = sync_attempt(client, item, id, paths, &mut cache, &mut report).await;
        cache.save(&paths.cache)?;
        match res? {
            Attempt::Done => return Ok(report),
            Attempt::Retry => continue,
        }
    }
    Err(Error::Invalid(format!("{} kept changing on the server while syncing; try again", item.label())))
}

async fn sync_attempt(
    client: &SyncClient,
    item: &MapItem,
    id: &str,
    paths: &MapPaths,
    cache: &mut HashCache,
    report: &mut MapReport,
) -> Result<Attempt> {
    let local = scan(item, cache)?;
    let (rev, remote) = match client.map(id).await? {
        Some(m) => (m.revision, m.files),
        None => (0, MapManifest::new()),
    };
    if let Some(bad) = remote.keys().find(|p| !valid_map_path(p)) {
        return Err(Error::Invalid(format!("server sent unsafe map path {bad:?}")));
    }

    let mut decisions: BTreeMap<String, (FileClass, Decision)> = BTreeMap::new();
    for path in local.keys().chain(remote.keys()) {
        let class = classify(item.kind, path);
        if class == FileClass::Skip || decisions.contains_key(path) {
            continue;
        }
        if let Some(d) = decide(class, local.get(path), remote.get(path)) {
            decisions.insert(path.clone(), (class, d));
        }
    }

    // Back up every local file we are about to overwrite.
    let overwrite: Vec<String> = decisions
        .iter()
        .filter(|(p, (_, d))| *d == Decision::Merge || (*d == Decision::Remote && local.contains_key(*p)))
        .map(|(p, _)| p.clone())
        .collect();
    if let Some(b) = backup_files(&item.dir, &overwrite, &paths.backups)? {
        report.backups.push(b);
    }

    // Apply remote changes batch by batch.
    let mut new = MapManifest::new();
    let need: Vec<(String, u64)> = decisions
        .iter()
        .filter(|(_, (_, d))| matches!(d, Decision::Remote | Decision::Merge))
        .map(|(p, _)| (p.clone(), remote[p].size))
        .collect();
    for batch in batches(&need) {
        let shas: Vec<String> =
            batch.iter().map(|p| remote[p].sha256.clone()).collect::<BTreeSet<_>>().into_iter().collect();
        let blobs = read_blob_tar(&client.map_fetch(id, &shas).await?)?;
        for path in batch {
            let r = &remote[&path];
            let data = blobs
                .get(&r.sha256)
                .ok_or_else(|| Error::Invalid(format!("server did not send blob for {path}")))?;
            let (class, d) = decisions[&path];
            if d == Decision::Remote {
                write_into(&item.dir, &path, data, r.mtime)?;
                cache.remember(&item.dir, &path, &r.sha256);
                new.insert(path, r.clone());
                report.downloaded += 1;
                continue;
            }
            let l = &local[&path];
            let local_bytes = std::fs::read(item.dir.join(&path)).at(item.dir.join(&path))?;
            if sha256_hex(&local_bytes) != l.sha256 {
                return Ok(Attempt::Retry); // changed under us
            }
            let (newer, older) = if local_is_newer(l, r) { (&local_bytes, data) } else { (data, &local_bytes) };
            let m = merge_waypoints(class, newer, older);
            if !m.merged {
                report.unmerged.push(path.clone());
            } else {
                report.merged += 1;
            }
            let sha = sha256_hex(&m.bytes);
            if sha == r.sha256 {
                write_into(&item.dir, &path, &m.bytes, r.mtime)?;
                cache.remember(&item.dir, &path, &sha);
                new.insert(path, r.clone());
            } else if sha == l.sha256 {
                new.insert(path, l.clone());
            } else {
                let mtime = now_ms().max(l.mtime).max(r.mtime);
                write_into(&item.dir, &path, &m.bytes, mtime)?;
                cache.remember(&item.dir, &path, &sha);
                new.insert(path, MapFile { sha256: sha, size: m.bytes.len() as u64, mtime });
            }
        }
    }
    for (path, (_, d)) in &decisions {
        match d {
            Decision::Local => {
                new.insert(path.clone(), local[path].clone());
            }
            Decision::Same => {
                new.insert(path.clone(), remote[path].clone());
            }
            _ => {}
        }
    }

    if new == remote {
        report.revision = rev;
        return Ok(Attempt::Done);
    }

    // Upload blobs the server doesn't have yet.
    let remote_shas: BTreeSet<&str> = remote.values().map(|f| f.sha256.as_str()).collect();
    let mut by_sha: BTreeMap<String, (String, u64)> = BTreeMap::new();
    for (path, f) in &new {
        if !remote_shas.contains(f.sha256.as_str()) {
            by_sha.entry(f.sha256.clone()).or_insert((path.clone(), f.size));
        }
    }
    let candidates: Vec<String> = by_sha.keys().cloned().collect();
    let mut missing = Vec::new();
    for chunk in candidates.chunks(4096) {
        missing.extend(client.map_missing(id, chunk).await?);
    }
    let sized: Vec<(String, u64)> =
        missing.iter().filter_map(|s| by_sha.get(s).map(|(_, size)| (s.clone(), *size))).collect();
    for batch in batches(&sized) {
        let mut blobs = Vec::with_capacity(batch.len());
        for sha in batch {
            let (path, _) = &by_sha[&sha];
            let p = item.dir.join(path);
            let data = std::fs::read(&p).at(&p)?;
            if sha256_hex(&data) != sha {
                return Ok(Attempt::Retry); // the game wrote it meanwhile
            }
            blobs.push((sha, data));
        }
        client.map_upload(id, blob_tar(&blobs)?).await?;
        report.uploaded += blobs.len();
    }

    match client.map_commit(id, rev, &new).await {
        Ok(r) => {
            report.revision = r;
            Ok(Attempt::Done)
        }
        Err(Error::Conflict { .. }) => Ok(Attempt::Retry),
        Err(Error::Server { status: 409, .. }) => Ok(Attempt::Retry),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(sha: &str, mtime: i64) -> MapFile {
        MapFile { sha256: sha.into(), size: 1, mtime }
    }

    #[test]
    fn finds_items_and_builds_valid_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let g = tmp.path();
        std::fs::create_dir_all(g.join("journeymap/data/sp/New World/overworld/day")).unwrap();
        std::fs::create_dir_all(g.join("journeymap/data/mp/Hypixel~play.hypixel.net")).unwrap();
        std::fs::create_dir_all(g.join("xaero/minimap/Multiplayer_mc.example.com")).unwrap();
        std::fs::create_dir_all(g.join("XaeroWaypoints/Multiplayer_mc.example.com")).unwrap();
        std::fs::create_dir_all(g.join("xaero/world-map/World")).unwrap();
        std::fs::create_dir_all(g.join("journeymap/data/sp/.hidden")).unwrap();
        let items = list_map_items(g, &MapSettings::default());
        let names: Vec<_> = items.iter().map(|i| (i.kind, i.scope.clone(), i.name.as_str())).collect();
        assert_eq!(
            names,
            vec![
                (MapMod::JourneyMap, Some("sp".into()), "New World"),
                (MapMod::JourneyMap, Some("mp".into()), "Hypixel~play.hypixel.net"),
                (MapMod::XaeroMinimap, None, "Multiplayer_mc.example.com"),
                (MapMod::XaeroWorldMap, None, "World"),
            ]
        );
        assert!(items[2].dir.ends_with("xaero/minimap/Multiplayer_mc.example.com"));
        for it in &items {
            let id = it.id(&"Very Long Pack Name ".repeat(10));
            assert!(id.len() <= 128, "{id}");
            assert!(id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)), "{id}");
        }
        assert_ne!(items[0].id("p"), items[1].id("p"));
        assert!(list_map_items(g, &MapSettings { enabled: false, ..Default::default() }).is_empty());
        let evil = MapSettings { journeymap_roots: vec!["../x".into(), "C:/x".into()], ..Default::default() };
        assert!(list_map_items(g, &evil).iter().all(|i| i.kind != MapMod::JourneyMap));
    }

    #[test]
    fn classification() {
        use FileClass::*;
        assert_eq!(classify(MapMod::JourneyMap, "overworld/day/0,0.png"), NewestWins);
        assert_eq!(classify(MapMod::JourneyMap, "waypoints/WaypointData.dat"), JsonWaypoints);
        assert_eq!(classify(MapMod::JourneyMap, "waypoints/Home_1,64,2.json"), JsonWaypoints);
        assert_eq!(classify(MapMod::JourneyMap, "waypoints/backup/WaypointData.dat"), Skip);
        assert_eq!(classify(MapMod::JourneyMap, "waypoints/WaypointData.dat.bak"), Skip);
        assert_eq!(classify(MapMod::JourneyMap, "overworld/day/.0,0.png.mcsync-tmp"), Skip);
        assert_eq!(classify(MapMod::XaeroMinimap, "mw$default_1.txt"), XaeroWaypoints);
        assert_eq!(classify(MapMod::XaeroWorldMap, "null/mw$default/0_0.zip"), NewestWins);
        assert_eq!(classify(MapMod::XaeroWorldMap, "cache/0_0.xwmc"), Skip);
    }

    #[test]
    fn map_paths() {
        assert!(valid_map_path("overworld/day/0,0.png"));
        assert!(valid_map_path("mw$default_1.txt"));
        for bad in ["", "../x", "a/../b", "/abs", "C:/x", "a\\b", "a//b", "con/x", "./x"] {
            assert!(!valid_map_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn decisions() {
        use Decision::*;
        let t = FileClass::NewestWins;
        assert_eq!(decide(t, Some(&f("a", 1)), None), Some(Local));
        assert_eq!(decide(t, None, Some(&f("a", 1))), Some(Remote));
        assert_eq!(decide(t, Some(&f("a", 1)), Some(&f("a", 9))), Some(Same));
        assert_eq!(decide(t, Some(&f("a", 5)), Some(&f("b", 9))), Some(Remote));
        assert_eq!(decide(t, Some(&f("a", 9)), Some(&f("b", 5))), Some(Local));
        // Same mtime: both machines pick the same winner.
        assert_eq!(decide(t, Some(&f("b", 5)), Some(&f("a", 5))), Some(Local));
        assert_eq!(decide(t, Some(&f("a", 5)), Some(&f("b", 5))), Some(Remote));
        assert_eq!(decide(FileClass::JsonWaypoints, Some(&f("a", 9)), Some(&f("b", 5))), Some(Merge));
    }

    #[test]
    fn merges_waypoint_collections() {
        let newer = br#"{"version":2,"waypoints":{"g1":{"name":"Home","x":1,"y":64,"z":2},"g2":{"name":"Mine","x":100,"y":12,"z":-40}},"groups":{"default":{"name":"Default"}}}"#;
        let older = br#"{"version":1,"waypoints":{"g1":{"name":"Home (old)","x":1,"y":64,"z":2},"g3":{"name":"Mine","x":100.0,"y":12,"z":-40},"g4":{"name":"Village","x":-300,"y":70,"z":900}},"groups":{"default":{"name":"Old"},"trips":{"name":"Trips"}}}"#;
        let m = merge_waypoints(FileClass::JsonWaypoints, newer, older);
        assert!(m.merged);
        let v: Value = serde_json::from_slice(&m.bytes).unwrap();
        let wps = v["waypoints"].as_object().unwrap();
        // g1 kept from newer; g3 duplicates g2 by name + position; g4 added.
        assert_eq!(wps.len(), 3);
        assert_eq!(wps["g1"]["name"], "Home");
        assert_eq!(wps["g4"]["name"], "Village");
        assert_eq!(v["version"], 2);
        assert_eq!(v["groups"]["default"]["name"], "Default");
        assert_eq!(v["groups"]["trips"]["name"], "Trips");

        let a = br#"[{"name":"A","x":1,"z":1},{"name":"B","x":2,"z":2}]"#;
        let b = br#"[{"name":"B","x":2,"z":2},{"name":"C","pos":{"x":3,"y":1,"z":3}}]"#;
        let v: Value = serde_json::from_slice(&merge_waypoints(FileClass::JsonWaypoints, a, b).bytes).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 3);

        // One waypoint per file: newer wins.
        let one_new = br#"{"name":"Home","x":1,"y":64,"z":2,"enable":false}"#;
        let one_old = br#"{"name":"Home","x":1,"y":64,"z":2,"enable":true}"#;
        assert_eq!(merge_waypoints(FileClass::JsonWaypoints, one_new, one_old).bytes, one_new);

        // Unknown format: newer kept, flagged.
        let m = merge_waypoints(FileClass::JsonWaypoints, b"\x00binary", b"\x01other");
        assert_eq!(m, Merged { bytes: b"\x00binary".to_vec(), merged: false });
    }

    #[test]
    fn merges_xaero_waypoints() {
        let newer = "#\n#waypoint:name:initials:x:y:z:color:disabled:type:set:rotate_on_tp:tp_yaw:visibility_type:destination\n#\nwaypoint:Home:H:1:64:2:0:false:0:gui.xaero_default:false:0:0:false\nwaypoint:Base:B:50:70:50:3:false:0:gui.xaero_default:false:0:0:false\n";
        let older = "#old header\nwaypoint:Home:H:1:64:2:5:false:0:gui.xaero_default:false:0:0:false\r\nwaypoint:Nether hub:N:8:70:8:1:false:0:gui.xaero_default:false:0:0:false\n";
        let out = String::from_utf8(merge_waypoints(FileClass::XaeroWaypoints, newer.as_bytes(), older.as_bytes()).bytes).unwrap();
        assert!(out.starts_with("#\n#waypoint:name"));
        assert!(!out.contains("#old header"));
        assert_eq!(out.matches("waypoint:Home:").count(), 1);
        assert!(out.contains("waypoint:Home:H:1:64:2:0:"));
        assert!(out.contains("waypoint:Nether hub:"));
    }

    #[test]
    fn blob_tar_roundtrip_and_tamper_check() {
        let data = b"tile".to_vec();
        let sha = sha256_hex(&data);
        let tar = blob_tar(&[(sha.clone(), data.clone())]).unwrap();
        assert_eq!(read_blob_tar(&tar).unwrap()[&sha], data);
        let bad = blob_tar(&[("0".repeat(64), data)]).unwrap();
        assert!(read_blob_tar(&bad).is_err());
    }

    #[test]
    fn writes_stay_inside_and_set_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        write_into(tmp.path(), "overworld/day/0,0.png", b"px", 1_600_000_000_000).unwrap();
        let meta = std::fs::metadata(tmp.path().join("overworld/day/0,0.png")).unwrap();
        assert_eq!(mtime_ms(&meta), 1_600_000_000_000);
        assert!(write_into(tmp.path(), "../evil.png", b"x", 0).is_err());
        assert!(!tmp.path().parent().unwrap().join("evil.png").exists());
    }

    #[test]
    fn backups_hold_overwritten_files() {
        let tmp = tempfile::tempdir().unwrap();
        let item = tmp.path().join("item");
        write_into(&item, "waypoints/WaypointData.dat", b"{}", 0).unwrap();
        let b = backup_files(&item, &["waypoints/WaypointData.dat".into(), "missing.png".into()], &tmp.path().join("bk"))
            .unwrap()
            .unwrap();
        let dec = zstd::Decoder::new(std::fs::File::open(&b).unwrap()).unwrap();
        let names: Vec<String> = tar::Archive::new(dec)
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["waypoints/WaypointData.dat"]);
        assert_eq!(backup_files(&item, &[], &tmp.path().join("bk")).unwrap(), None);
    }
}
