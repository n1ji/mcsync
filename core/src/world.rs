// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! World snapshots: a world folder <-> `tar.zst` archive.
//!
//! Unpacking never writes outside the target and never replaces a world in
//! place: the new copy is unpacked next to it, the old one is moved to
//! `<saves>/.mcsync-backups/`, then the new one is renamed into place.
//!
//! The far view of Distant Horizons is not part of a snapshot.

use crate::error::{Error, IoContext, Result};
use crate::manifest::slugify;
use sha1::Digest;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub const LOCAL_BACKUPS: &str = ".mcsync-backups";
/// Local backups kept per world.
pub const KEEP_LOCAL_BACKUPS: usize = 5;
const SESSION_LOCK: &str = "session.lock";
/// Distant Horizons keeps what it shows of far away places in the world, in
/// one database per dimension. They can be several times larger than the
/// world itself, and the mod builds them again while playing, so they are
/// not uploaded and every computer keeps its own.
const FAR_VIEW: &str = "DistantHorizons.sqlite";
/// Limits when unpacking a downloaded world.
const MAX_UNPACKED_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_ENTRIES: u64 = 2_000_000;
const MAX_LEVEL_DAT: u64 = 64 * 1024 * 1024;

/// One of those databases, or a file SQLite keeps next to it.
fn is_far_view(name: &str) -> bool {
    name.strip_prefix(FAR_VIEW).is_some_and(|end| matches!(end, "" | "-wal" | "-shm" | "-journal"))
}

/// Files that belong to this computer and not to the world.
fn stays_here(name: &str) -> bool {
    name == SESSION_LOCK || is_far_view(name)
}

/// Server-side world id: `<pack-slug>__<world-slug>-<hash>`. The hash of the
/// exact folder name keeps "New World" and "New_World" apart.
pub fn world_id(pack: &str, world_folder: &str) -> String {
    let h = hex::encode(sha1::Sha1::digest(world_folder.as_bytes()));
    format!("{}__{}-{}", slugify(pack), slugify(world_folder), &h[..8])
}

/// List world folders in a game dir's `saves/`.
pub fn list_worlds(game_dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(game_dir.join("saves"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("level.dat").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

/// Cheap fingerprint of a folder's contents (paths, sizes, mtimes) used to
/// tell whether it changed since the last sync.
pub fn fingerprint(dir: &Path) -> Result<String> {
    fingerprint_without(dir, stays_here)
}

/// Whether a world is still the same as when `known` was recorded.
pub fn is_unchanged(world_dir: &Path, known: &str) -> Result<bool> {
    // Up to version 0.1.2 the far view counted too.
    Ok(fingerprint(world_dir)? == known || fingerprint_without(world_dir, |name| name == SESSION_LOCK)? == known)
}

fn fingerprint_without(dir: &Path, skip: fn(&str) -> bool) -> Result<String> {
    let mut entries = Vec::new();
    for e in walkdir::WalkDir::new(dir).into_iter().filter_map(|e| e.ok()) {
        if !e.file_type().is_file() || skip(&e.file_name().to_string_lossy()) {
            continue;
        }
        let meta = e.metadata().map_err(|err| Error::Invalid(err.to_string()))?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let rel = e.path().strip_prefix(dir).expect("under dir").to_string_lossy().replace('\\', "/");
        entries.push(format!("{rel}\0{}\0{mtime}", meta.len()));
    }
    entries.sort();
    Ok(hex::encode(sha1::Sha1::digest(entries.join("\n").as_bytes())))
}

/// Pack a world folder into `out` (tar.zst). Paths in the archive are
/// relative to the world root.
pub fn pack_world(world_dir: &Path, out: &Path) -> Result<()> {
    if !world_dir.join("level.dat").is_file() {
        return Err(Error::NotFound(format!("no level.dat in {}", world_dir.display())));
    }
    let file = std::fs::File::create(out).at(out)?;
    let enc = zstd::Encoder::new(file, 6).at(out)?.auto_finish();
    let mut tar = tar::Builder::new(enc);
    tar.follow_symlinks(false);
    // Sorted, so the same world always gives the same archive.
    for e in walkdir::WalkDir::new(world_dir).min_depth(1).sort_by_file_name().into_iter().filter_map(|e| e.ok()) {
        let rel = e.path().strip_prefix(world_dir).expect("under world");
        if e.file_type().is_dir() {
            tar.append_dir(rel, e.path()).at(e.path())?;
        } else if e.file_type().is_file() && !stays_here(&e.file_name().to_string_lossy()) {
            tar.append_path_with_name(e.path(), rel).at(e.path())?;
        }
    }
    tar.into_inner().at(out)?;
    Ok(())
}

/// Unpack `archive` into `dest`, checking every entry.
fn unpack_checked(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive).at(archive)?;
    let dec = zstd::Decoder::new(file).at(archive)?;
    let mut tar = tar::Archive::new(dec);
    std::fs::create_dir_all(dest).at(dest)?;
    let mut total: u64 = 0;
    let mut count: u64 = 0;
    for entry in tar.entries().at(archive)? {
        let mut entry = entry.at(archive)?;
        // Guard against decompression bombs filling the disk.
        total = total.saturating_add(entry.size());
        count += 1;
        if total > MAX_UNPACKED_BYTES || count > MAX_ENTRIES {
            return Err(Error::Invalid("world archive is too large".into()));
        }
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) {
            return Err(Error::Invalid("world archive contains links or special files".into()));
        }
        let path = entry.path().at(archive)?.into_owned();
        if !path.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir)) {
            return Err(Error::Invalid(format!("unsafe path in world archive: {}", path.display())));
        }
        // unpack_in also refuses to escape `dest`.
        if !entry.unpack_in(dest).at(dest)? {
            return Err(Error::Invalid(format!("unsafe path in world archive: {}", path.display())));
        }
    }
    if !dest.join("level.dat").is_file() {
        return Err(Error::Invalid("world archive has no level.dat".into()));
    }
    Ok(())
}

/// Replace (or create) `saves/<world>` from an archive. Returns the backup
/// location of the previous copy, if there was one. Its far view moves on
/// to the new copy.
pub fn install_world(archive: &Path, saves_dir: &Path, world: &str) -> Result<Option<PathBuf>> {
    if !crate::launcher::is_safe_component(world) {
        return Err(Error::Invalid(format!("bad world folder name {world:?}")));
    }
    std::fs::create_dir_all(saves_dir).at(saves_dir)?;
    let staging = saves_dir.join(format!(".{world}.mcsync-incoming"));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).at(&staging)?;
    }
    if let Err(e) = unpack_checked(archive, &staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    let target = saves_dir.join(world);
    let backup = if target.exists() { Some(backup_world(saves_dir, world)?) } else { None };
    std::fs::rename(&staging, &target).at(&target)?;
    // Only for the same world: a new one with an old name would otherwise
    // show the old landscape in the distance.
    if let Some(old) = backup.as_ref().filter(|old| seed(old) == seed(&target)) {
        if let Err(e) = move_far_view(old, &target) {
            tracing::warn!("{world}: the far view was not kept: {e}");
        }
    }
    Ok(backup)
}

/// The far view's files, relative to the world folder.
fn far_view(world_dir: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(world_dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && is_far_view(&e.file_name().to_string_lossy()))
        .filter_map(|e| Some(e.path().strip_prefix(world_dir).ok()?.to_path_buf()))
        .collect()
}

fn move_far_view(from: &Path, to: &Path) -> Result<()> {
    let own = far_view(from);
    if own.is_empty() {
        return Ok(());
    }
    // Snapshots from version 0.1.2 or older bring another one. No mix of
    // both: a database is damaged by the journal of a different one.
    for file in far_view(to) {
        std::fs::remove_file(to.join(&file)).at(&file)?;
    }
    for file in own {
        let new = to.join(&file);
        // The new copy may not have this dimension.
        if new.parent().is_some_and(Path::is_dir) {
            std::fs::rename(from.join(&file), &new).at(&new)?;
        }
    }
    Ok(())
}

/// The world's seed, if it can be found.
fn seed(world_dir: &Path) -> Option<i64> {
    // Minecraft 26.1 moved it out of level.dat.
    ["level.dat", "data/minecraft/world_gen_settings.dat"].iter().find_map(|file| {
        let file = std::fs::File::open(world_dir.join(file)).ok()?;
        let mut nbt = Vec::new();
        flate2::read::GzDecoder::new(file).take(MAX_LEVEL_DAT).read_to_end(&mut nbt).ok()?;
        // Type of the value (4 is a 64-bit number), length of its name, its
        // name, and then the value. Before 1.16 the name was RandomSeed.
        [&b"\x04\x00\x04seed"[..], b"\x04\x00\x0aRandomSeed"].iter().find_map(|name| {
            let value = nbt.windows(name.len()).position(|w| w == *name)? + name.len();
            Some(i64::from_be_bytes(nbt.get(value..value + 8)?.try_into().ok()?))
        })
    })
}

/// Move `saves/<world>` into the local backups folder and prune old ones.
pub fn backup_world(saves_dir: &Path, world: &str) -> Result<PathBuf> {
    let root = saves_dir.join(LOCAL_BACKUPS);
    std::fs::create_dir_all(&root).at(&root)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dst = root.join(format!("{world}.{stamp}"));
    let src = saves_dir.join(world);
    std::fs::rename(&src, &dst).at(&src)?;
    prune_backups(&root, world)?;
    Ok(dst)
}

/// Copy an archive into the local backups folder (used for "keep local,
/// back up the server copy").
pub fn stash_archive(saves_dir: &Path, world: &str, archive: &Path, label: &str) -> Result<PathBuf> {
    let root = saves_dir.join(LOCAL_BACKUPS);
    std::fs::create_dir_all(&root).at(&root)?;
    let dst = root.join(format!("{world}.{label}.tar.zst"));
    std::fs::copy(archive, &dst).at(archive)?;
    Ok(dst)
}

fn prune_backups(root: &Path, world: &str) -> Result<()> {
    let prefix = format!("{world}.");
    let mut backups: Vec<(u64, PathBuf)> = std::fs::read_dir(root)
        .at(root)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stamp: u64 = name.strip_prefix(&prefix)?.parse().ok()?;
            Some((stamp, e.path()))
        })
        .collect();
    backups.sort();
    while backups.len() > KEEP_LOCAL_BACKUPS {
        let (_, p) = backups.remove(0);
        std::fs::remove_dir_all(&p).at(&p)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_world(dir: &Path) {
        std::fs::create_dir_all(dir.join("region")).unwrap();
        std::fs::write(dir.join("level.dat"), b"level").unwrap();
        std::fs::write(dir.join("region/r.0.0.mca"), vec![7u8; 4096]).unwrap();
        std::fs::write(dir.join("session.lock"), b"lock").unwrap();
    }

    #[test]
    fn pack_and_install_roundtrip_with_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let saves = tmp.path().join("saves");
        make_world(&saves.join("World"));
        let archive = tmp.path().join("w.tar.zst");
        pack_world(&saves.join("World"), &archive).unwrap();

        std::fs::write(saves.join("World/level.dat"), b"changed").unwrap();
        let backup = install_world(&archive, &saves, "World").unwrap().unwrap();
        assert_eq!(std::fs::read(saves.join("World/level.dat")).unwrap(), b"level");
        assert!(!saves.join("World/session.lock").exists());
        assert_eq!(std::fs::read(backup.join("level.dat")).unwrap(), b"changed");
    }

    #[test]
    fn rejects_traversal_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("evil.tar.zst");
        {
            let f = std::fs::File::create(&archive).unwrap();
            let enc = zstd::Encoder::new(f, 1).unwrap().auto_finish();
            let mut b = tar::Builder::new(enc);
            let data = b"pwned";
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            // Write the raw name to bypass tar-rs's own path checks.
            h.as_old_mut().name[..10].copy_from_slice(b"../evil.tx");
            h.set_cksum();
            b.append(&h, &data[..]).unwrap();
            b.finish().unwrap();
        }
        let saves = tmp.path().join("saves");
        assert!(install_world(&archive, &saves, "World").is_err());
        assert!(!tmp.path().join("evil.tx").exists());
        assert!(install_world(&archive, &saves, "..").is_err());
    }

    #[test]
    fn rejects_folder_names_that_escape_saves() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("w.tar.zst");
        make_world(&tmp.path().join("src"));
        pack_world(&tmp.path().join("src"), &archive).unwrap();
        let saves = tmp.path().join("saves");
        for bad in ["C:", "C:evil", "a:b", "..", "x/y", "x\\y", "NUL", "com1.txt", ""] {
            assert!(install_world(&archive, &saves, bad).is_err(), "{bad:?} accepted");
        }
        assert!(install_world(&archive, &saves, "New World (2)").is_ok());
    }

    #[test]
    fn ids_and_fingerprints() {
        assert_ne!(world_id("Pack", "New World"), world_id("Pack", "New_World"));
        assert!(world_id("My Pack!", "World").starts_with("my-pack__world-"));
        let tmp = tempfile::tempdir().unwrap();
        make_world(tmp.path());
        let a = fingerprint(tmp.path()).unwrap();
        std::fs::write(tmp.path().join("session.lock"), b"other").unwrap();
        assert_eq!(a, fingerprint(tmp.path()).unwrap());
        std::fs::write(tmp.path().join("level.dat"), b"different size").unwrap();
        assert_ne!(a, fingerprint(tmp.path()).unwrap());
    }

    const DATABASE: &str = "data/DistantHorizons.sqlite";

    fn put(world: &Path, file: &str, content: impl AsRef<[u8]>) {
        let p = world.join(file);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn far_view_of(world: &Path) -> Vec<String> {
        let mut files = far_view(world);
        files.sort();
        let show = |f: &PathBuf| {
            format!("{} {}", f.display(), std::fs::read_to_string(world.join(f)).unwrap()).replace('\\', "/")
        };
        files.iter().map(show).collect()
    }

    /// What version 0.1.2 uploaded: also the far view.
    fn pack_everything(world: &Path, out: &Path) {
        let enc = zstd::Encoder::new(std::fs::File::create(out).unwrap(), 1).unwrap().auto_finish();
        let mut tar = tar::Builder::new(enc);
        tar.append_dir_all(".", world).unwrap();
        tar.into_inner().unwrap();
    }

    #[test]
    fn every_computer_keeps_its_own_far_view() {
        let tmp = tempfile::tempdir().unwrap();
        let (pc, mac) = (tmp.path().join("pc"), tmp.path().join("mac"));
        let archive = tmp.path().join("w.tar.zst");
        make_world(&pc.join("World"));
        for file in [DATABASE, "data/DistantHorizons.sqlite-wal", "data/DistantHorizons.sqlite-shm"] {
            put(&pc.join("World"), file, "pc");
        }
        put(&pc.join("World"), "DIM-1/data/DistantHorizons.sqlite", "pc");
        put(&pc.join("World"), "data/DistantHorizons.sqlite.mine", "not from the mod");
        put(&pc.join("World"), "data/map_0.dat", "map");
        pack_world(&pc.join("World"), &archive).unwrap();

        install_world(&archive, &mac, "World").unwrap();
        let world = mac.join("World");
        assert!(far_view_of(&world).is_empty(), "{:?}", far_view_of(&world));
        assert!(world.join("data/map_0.dat").is_file() && world.join("data/DistantHorizons.sqlite.mine").is_file());

        // The mod makes one there too, and the next download leaves it alone.
        put(&world, DATABASE, "mac");
        put(&world, "DIM-1/data/DistantHorizons.sqlite", "mac");
        // A dimension the download doesn't have. It comes first and must not
        // stop the others.
        put(&world, "aether/data/DistantHorizons.sqlite", "mac");
        let backup = install_world(&archive, &mac, "World").unwrap().unwrap();
        assert_eq!(far_view_of(&world), ["DIM-1/data/DistantHorizons.sqlite mac", "data/DistantHorizons.sqlite mac"]);
        assert_eq!(far_view_of(&backup), ["aether/data/DistantHorizons.sqlite mac"]);
        assert!(!world.join("aether").exists());
    }

    #[test]
    fn far_views_in_old_snapshots_are_only_used_without_an_own_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (pc, saves) = (tmp.path().join("pc"), tmp.path().join("saves"));
        let archive = tmp.path().join("w.tar.zst");
        make_world(&pc);
        put(&pc, DATABASE, "pc");
        put(&pc, "data/DistantHorizons.sqlite-wal", "pc");
        pack_everything(&pc, &archive);

        install_world(&archive, &saves, "World").unwrap();
        let world = saves.join("World");
        assert_eq!(far_view_of(&world), ["data/DistantHorizons.sqlite pc", "data/DistantHorizons.sqlite-wal pc"]);
        std::fs::remove_file(world.join("data/DistantHorizons.sqlite-wal")).unwrap();
        put(&world, DATABASE, "own");
        install_world(&archive, &saves, "World").unwrap();
        assert_eq!(far_view_of(&world), ["data/DistantHorizons.sqlite own"], "without the journal of the other one");
    }

    #[test]
    fn a_new_world_with_an_old_name_starts_without_a_far_view() {
        // A gzipped file with one 64-bit number.
        let nbt = |name: &str, value: i64| {
            use std::io::Write;
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gz.write_all(b"\x0a\x00\x00\x04\x00").unwrap();
            gz.write_all(&[name.len() as u8]).unwrap();
            gz.write_all(name.as_bytes()).unwrap();
            gz.write_all(&value.to_be_bytes()).unwrap();
            gz.write_all(b"\x00").unwrap();
            gz.finish().unwrap()
        };
        let own_file = "data/minecraft/world_gen_settings.dat";
        for (file, name) in [("level.dat", "seed"), ("level.dat", "RandomSeed"), (own_file, "seed")] {
            for (new_seed, stays) in [(-4172144997902289642, true), (5, false)] {
                let tmp = tempfile::tempdir().unwrap();
                let (new, saves) = (tmp.path().join("new"), tmp.path().join("saves"));
                let world = saves.join("World");
                for (dir, time, seed) in [(&world, 1, -4172144997902289642), (&new, 2, new_seed)] {
                    put(dir, "level.dat", nbt("Time", time));
                    put(dir, "data/map_0.dat", "map");
                    put(dir, file, nbt(name, seed));
                }
                put(&world, DATABASE, "own");
                assert_eq!(seed(&new), Some(new_seed), "{file} {name}");

                let archive = tmp.path().join("w.tar.zst");
                pack_world(&new, &archive).unwrap();
                let backup = install_world(&archive, &saves, "World").unwrap().unwrap();
                let (has_it, has_not) = if stays { (&world, &backup) } else { (&backup, &world) };
                assert_eq!(far_view_of(has_it), ["data/DistantHorizons.sqlite own"], "{file} {name} {new_seed}");
                assert!(far_view_of(has_not).is_empty(), "{file} {name} {new_seed}");
            }
        }
    }

    #[test]
    fn worlds_are_unchanged_after_the_update_from_0_1_2() {
        let tmp = tempfile::tempdir().unwrap();
        make_world(tmp.path());
        put(tmp.path(), DATABASE, "far");
        for (file, secs) in [("level.dat", 1_700_000_000), (DATABASE, 1_700_000_001), ("region/r.0.0.mca", 1_700_000_002)] {
            let f = std::fs::File::options().write(true).open(tmp.path().join(file)).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)).unwrap();
        }
        let from_0_1_2 = "05a5c6b145edba86e57300154f464f87bddca2f5";
        assert_eq!(fingerprint(tmp.path()).unwrap(), "8b1f18ae76e363347053fac2cc80f62d7fb386ae");
        assert!(is_unchanged(tmp.path(), from_0_1_2).unwrap());

        // From now on only the world itself counts.
        let known = fingerprint(tmp.path()).unwrap();
        put(tmp.path(), DATABASE, "seen more");
        assert!(is_unchanged(tmp.path(), &known).unwrap());
        assert!(!is_unchanged(tmp.path(), from_0_1_2).unwrap());
        put(tmp.path(), "level.dat", "played");
        assert!(!is_unchanged(tmp.path(), &known).unwrap());
    }
}
