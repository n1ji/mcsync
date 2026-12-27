// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Plumbing shared by pack and map sync: cached hashing, safe writes, and
//! content-addressed blobs on their way to and from the server.

use crate::client::{FileEntry, Store, SyncClient, Tree};
use crate::error::{Error, IoContext, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

/// Largest single file that is synced.
pub const MAX_FILE: u64 = 64 * 1024 * 1024;
/// Target size of one blob upload/download batch.
pub const BATCH_BYTES: u64 = 32 * 1024 * 1024;
/// Max blobs in one batch.
pub const BATCH_ENTRIES: usize = 512;

/// A path from a (possibly untrusted) manifest: `/`-separated, relative,
/// every component a file name that is safe and works on Windows and macOS.
pub fn valid_path(rel: &str) -> bool {
    !rel.is_empty()
        && rel.len() <= 512
        && !rel.contains(['\\', '<', '>', '"', '|', '?', '*'])
        && !rel.chars().any(char::is_control)
        && rel.split('/').all(|c| crate::launcher::is_safe_component(c) && !c.ends_with([' ', '.']))
}

pub fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path).at(path)?;
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h).at(path)?;
    Ok(hex::encode(h.finalize()))
}

/// Hashes of local files keyed by path, reused while size and mtime match.
/// One cache holds one kind of hash.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct HashCache {
    files: BTreeMap<String, (u64, i64, String)>,
}

impl HashCache {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }

    /// Cached hash of `rel`, or the result of `compute` (which is cached).
    pub fn hash(
        &mut self,
        rel: &str,
        meta: &std::fs::Metadata,
        compute: impl FnOnce() -> Result<String>,
    ) -> Result<String> {
        let (size, mtime) = (meta.len(), mtime_ms(meta));
        if let Some((s, m, hash)) = self.files.get(rel) {
            if *s == size && *m == mtime {
                return Ok(hash.clone());
            }
        }
        let hash = compute()?;
        self.files.insert(rel.to_string(), (size, mtime, hash.clone()));
        Ok(hash)
    }

    pub fn remember(&mut self, root: &Path, rel: &str, hash: &str) {
        if let Ok(meta) = std::fs::metadata(root.join(rel)) {
            self.files.insert(rel.to_string(), (meta.len(), mtime_ms(&meta), hash.to_string()));
        }
    }

    /// Forget files that are gone.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.files.retain(|k, _| keep(k));
    }
}

/// Write JSON through a temp file, creating the folder.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).at(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(value)?).at(&tmp)?;
    std::fs::rename(&tmp, path).at(path)
}

/// Hash every file under `root` that `keep` accepts (by relative path).
/// Symlinks are not followed.
pub fn scan(root: &Path, cache: &mut HashCache, keep: impl Fn(&str) -> bool) -> Result<Tree> {
    let mut out = Tree::new();
    for e in walkdir::WalkDir::new(root).follow_links(false).into_iter().filter_map(|e| e.ok()) {
        if !e.file_type().is_file() {
            continue;
        }
        let Ok(rel) = e.path().strip_prefix(root) else { continue };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if !valid_path(&rel) || !keep(&rel) {
            continue;
        }
        let meta = e.metadata().map_err(|err| Error::Invalid(err.to_string()))?;
        if meta.len() > MAX_FILE {
            tracing::warn!("skipping {rel}: larger than {MAX_FILE} bytes");
            continue;
        }
        let sha256 = cache.hash(&rel, &meta, || sha256_file(e.path()))?;
        out.insert(rel, FileEntry { sha256, size: meta.len(), mtime: mtime_ms(&meta) });
    }
    cache.retain(|k| out.contains_key(k));
    Ok(out)
}

fn check_no_symlinks(root: &Path, target: &Path) -> Result<()> {
    let rel = target.strip_prefix(root).map_err(|_| Error::Invalid("path escapes its folder".into()))?;
    let mut cur = root.to_path_buf();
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

/// Write a file inside `root` atomically and set its mtime.
pub fn write_into(root: &Path, rel: &str, bytes: &[u8], mtime: i64) -> Result<()> {
    if !valid_path(rel) {
        return Err(Error::Invalid(format!("unsafe path {rel:?}")));
    }
    let target = root.join(rel);
    check_no_symlinks(root, &target)?;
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
        if !entry.header().entry_type().is_file() || entry.size() > MAX_FILE {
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
pub fn batches<T: Clone>(items: &[(T, u64)]) -> Vec<Vec<T>> {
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

/// Upload the content of `new` that the server doesn't have yet, reading it
/// from `root`. Returns the number of blobs sent, or None if a file changed
/// on disk in the meantime (scan again and retry).
pub async fn upload_new(
    client: &SyncClient,
    store: Store,
    id: &str,
    root: &Path,
    new: &Tree,
    remote: &Tree,
) -> Result<Option<usize>> {
    let have: std::collections::BTreeSet<&str> = remote.values().map(|f| f.sha256.as_str()).collect();
    let mut by_sha: BTreeMap<&str, (&str, u64)> = BTreeMap::new();
    for (path, f) in new {
        if !have.contains(f.sha256.as_str()) {
            by_sha.entry(&f.sha256).or_insert((path, f.size));
        }
    }
    let candidates: Vec<String> = by_sha.keys().map(|s| s.to_string()).collect();
    let mut missing = Vec::new();
    for chunk in candidates.chunks(4096) {
        missing.extend(client.missing(store, id, chunk).await?);
    }
    let sized: Vec<(String, u64)> =
        missing.iter().filter_map(|s| by_sha.get(s.as_str()).map(|(_, size)| (s.clone(), *size))).collect();
    let mut sent = 0;
    for batch in batches(&sized) {
        let mut blobs = Vec::with_capacity(batch.len());
        for sha in batch {
            let p = root.join(by_sha[sha.as_str()].0);
            let data = std::fs::read(&p).at(&p)?;
            if sha256_hex(&data) != sha {
                return Ok(None);
            }
            blobs.push((sha, data));
        }
        client.upload(store, id, blob_tar(&blobs)?).await?;
        sent += blobs.len();
    }
    Ok(Some(sent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert!(valid_path("overworld/day/0,0.png"));
        assert!(valid_path("mw$default_1.txt"));
        for bad in ["", "../x", "a/../b", "/abs", "C:/x", "a\\b", "a//b", "con/x", "./x", "a./b", "a /b", "a?", "a\n"] {
            assert!(!valid_path(bad), "{bad:?}");
        }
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
    fn scan_uses_the_cache_until_a_file_changes() {
        let tmp = tempfile::tempdir().unwrap();
        write_into(tmp.path(), "a/x.toml", b"one", 1_000_000).unwrap();
        write_into(tmp.path(), "a/skip.log", b"no", 1_000_000).unwrap();
        let mut cache = HashCache::default();
        let keep = |p: &str| !p.ends_with(".log");
        let t = scan(tmp.path(), &mut cache, keep).unwrap();
        assert_eq!(t.keys().collect::<Vec<_>>(), vec!["a/x.toml"]);
        assert_eq!(t["a/x.toml"].sha256, sha256_hex(b"one"));
        // Same size and mtime: trusted from the cache.
        write_into(tmp.path(), "a/x.toml", b"two", 1_000_000).unwrap();
        assert_eq!(scan(tmp.path(), &mut cache, keep).unwrap(), t);
        write_into(tmp.path(), "a/x.toml", b"two", 2_000_000).unwrap();
        assert_eq!(scan(tmp.path(), &mut cache, keep).unwrap()["a/x.toml"].sha256, sha256_hex(b"two"));
    }
}
