// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Pack folders on disk: walking them, turning one into an import file for
//! a launcher, the lists of synced worlds and maps, and backups of replaced
//! files.
//!
//! Files in launcher instance folders are never deleted: anything a sync
//! removes or overwrites is moved to `<game_dir>/.mcsync-backup/<time>/`.

use crate::error::{Error, IoContext, Result};
use crate::launcher::{Launcher, LauncherKind, NewInstance, WriteOutcome};
use crate::manifest::{Manifest, OVERRIDES_DIR};
use crate::maps::MapItem;
use crate::resolve::Resolver;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

pub const BACKUP_DIR: &str = ".mcsync-backup";

/// Walk a pack folder without following symlinks, including a symlinked
/// root.
pub(crate) fn walk_pack_dir(root: &Path) -> impl Iterator<Item = walkdir::DirEntry> {
    let is_link = std::fs::symlink_metadata(root).map(|m| m.file_type().is_symlink()).unwrap_or(true);
    let walker = if is_link {
        tracing::warn!("ignoring symlinked directory {}", root.display());
        None
    } else {
        Some(WalkDir::new(root).follow_links(false).follow_root_links(false))
    };
    walker.into_iter().flatten().filter_map(|e| e.ok()).filter(|e| e.file_type().is_file())
}

pub(crate) fn copy_into(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).at(parent)?;
    }
    std::fs::copy(src, dst).at(src)?;
    Ok(())
}

pub(crate) fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    for e in walk_pack_dir(src) {
        let rel = e.path().strip_prefix(src).expect("under src");
        copy_into(e.path(), &dst.join(rel))?;
    }
    Ok(())
}

/// Rename, or copy and remove when source and target are on different
/// drives (a symlinked `mods` folder, for example).
pub(crate) fn move_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).at(parent)?;
    }
    match std::fs::rename(src, dst) {
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            let mtime = std::fs::metadata(src).and_then(|m| m.modified()).at(src)?;
            std::fs::copy(src, dst).at(dst)?;
            std::fs::File::options().write(true).open(dst).and_then(|f| f.set_modified(mtime)).at(dst)?;
            std::fs::remove_file(src).at(src)
        }
        r => r.at(src),
    }
}

/// Files moved out of the way during one sync.
pub(crate) struct Backup {
    dir: PathBuf,
    moved: Vec<String>,
}

impl Backup {
    pub fn new(game_dir: &Path) -> Self {
        let root = game_dir.join(BACKUP_DIR);
        let stamp = crate::state::now();
        let mut dir = root.join(stamp.to_string());
        let mut n = 2;
        while dir.exists() {
            dir = root.join(format!("{stamp}-{n}"));
            n += 1;
        }
        Backup { dir, moved: Vec::new() }
    }

    /// Move `rel` into the backup, if it exists.
    pub fn stash(&mut self, game_dir: &Path, rel: &str) -> Result<()> {
        let src = game_dir.join(rel);
        if std::fs::symlink_metadata(&src).is_err() {
            return Ok(());
        }
        move_file(&src, &self.dir.join(rel))?;
        self.moved.push(rel.to_string());
        Ok(())
    }

    /// Put everything back. Best effort: what can't be moved stays in the
    /// backup folder.
    pub fn restore(self, game_dir: &Path) {
        for rel in self.moved.iter().rev() {
            if let Err(e) = move_file(&self.dir.join(rel), &game_dir.join(rel)) {
                tracing::error!("could not restore {rel} from {}: {e}", self.dir.display());
            }
        }
        // Only succeeds if nothing is left in there.
        for e in WalkDir::new(&self.dir).contents_first(true).into_iter().flatten() {
            let _ = std::fs::remove_dir(e.path());
        }
    }

    /// The backup folder, if anything was moved there.
    pub fn dir(&self) -> Option<PathBuf> {
        (!self.moved.is_empty()).then(|| self.dir.clone())
    }
}

/// Turn a pack folder into a file that the Modrinth App or CurseForge can
/// import. Returns the file.
pub async fn write_import_file(
    pack_dir: &Path,
    launcher: &dyn Launcher,
    export_dir: &Path,
    resolver: &Resolver,
) -> Result<PathBuf> {
    let manifest = Manifest::load(pack_dir)?;
    let name = manifest.name.as_str();
    let outcome = if launcher.kind() == LauncherKind::CurseForge {
        // CurseForge fetches files by ID; everything else has to be inside
        // the zip, so stage a copy of the pack and add those files.
        let staging = tempfile::tempdir().at(std::env::temp_dir())?;
        let (from, to) = (pack_dir.join(OVERRIDES_DIR), staging.path().join(OVERRIDES_DIR));
        if from.is_dir() {
            copy_tree(&from, &to)?;
        }
        for f in manifest.files.iter().filter(|f| f.curseforge.is_none()) {
            match f.own_file(pack_dir) {
                Some(own) => copy_into(&own, &to.join(&f.path))?,
                None if f.manual => {}
                None => resolver.download(f, &to.join(&f.path)).await?,
            }
        }
        launcher.write_instance(&NewInstance { name, manifest: &manifest, pack_dir: staging.path(), export_dir })?
    } else {
        launcher.write_instance(&NewInstance { name, manifest: &manifest, pack_dir, export_dir })?
    };
    match outcome {
        WriteOutcome::ImportFile { path } => Ok(path),
        WriteOutcome::Created(_) => Err(Error::Invalid(format!("{} creates instances directly", launcher.label()))),
    }
}

/// `worlds.json` in a pack lists the world folders that are synced through
/// the server, so a fresh device knows what to pull.
pub const WORLDS_FILE: &str = "worlds.json";
/// `maps.json` does the same for maps.
pub const MAPS_FILE: &str = "maps.json";

/// What an instance has on the server besides its pack.
#[derive(Debug, Clone, Default)]
pub struct Lists {
    pub worlds: Vec<String>,
    pub maps: Vec<MapItem>,
}

fn read_list<T: serde::de::DeserializeOwned>(pack_dir: &Path, file: &str) -> Vec<T> {
    std::fs::read_to_string(pack_dir.join(file)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn pack_worlds(pack_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = read_list(pack_dir, WORLDS_FILE);
    names.retain(|n| crate::launcher::is_safe_component(n));
    names
}

pub fn pack_maps(pack_dir: &Path) -> Vec<MapItem> {
    let mut items: Vec<MapItem> = read_list(pack_dir, MAPS_FILE);
    items.retain(MapItem::is_valid);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_moves_and_restores() {
        let tmp = tempfile::tempdir().unwrap();
        let g = tmp.path();
        std::fs::create_dir_all(g.join("mods")).unwrap();
        std::fs::write(g.join("mods/a.jar"), b"a").unwrap();
        let mut b = Backup::new(g);
        b.stash(g, "mods/missing.jar").unwrap();
        assert_eq!(b.dir(), None);
        b.stash(g, "mods/a.jar").unwrap();
        assert!(!g.join("mods/a.jar").exists());
        let dir = b.dir().unwrap();
        assert_eq!(std::fs::read(dir.join("mods/a.jar")).unwrap(), b"a");
        // A second backup in the same second gets its own folder.
        assert_ne!(Backup::new(g).dir, dir);
        b.restore(g);
        assert_eq!(std::fs::read(g.join("mods/a.jar")).unwrap(), b"a");
        assert!(!dir.exists());
    }

    #[test]
    fn worlds_list_drops_unsafe_names() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(pack_worlds(tmp.path()).is_empty());
        std::fs::write(tmp.path().join(WORLDS_FILE), r#"["World", "../evil", "C:x"]"#).unwrap();
        assert_eq!(pack_worlds(tmp.path()), ["World"]);
    }
}
