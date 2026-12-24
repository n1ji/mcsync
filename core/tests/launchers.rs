//! Launcher adapter tests against fixture instance folders. Fixtures are
//! copied to a temp dir first so tests never modify the checked-in copies.

use mcsync_core::launcher::curseforge::CurseForge;
use mcsync_core::launcher::modrinth::ModrinthApp;
use mcsync_core::launcher::prism::PrismLauncher;
use mcsync_core::launcher::Launcher;
use mcsync_core::manifest::LoaderKind;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> (tempfile::TempDir, PathBuf) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join(name);
    for e in walkdir::WalkDir::new(&src) {
        let e = e.unwrap();
        let target = dst.join(e.path().strip_prefix(&src).unwrap());
        if e.file_type().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
        } else if e.file_name() != ".gitkeep" {
            std::fs::copy(e.path(), &target).unwrap();
        }
    }
    (tmp, dst)
}

fn make_modrinth_db(dir: &Path) {
    let c = rusqlite::Connection::open(dir.join("app.db")).unwrap();
    c.execute_batch(
        "CREATE TABLE instances (id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE,
            applied_content_set_id TEXT, install_stage TEXT, name TEXT NOT NULL);
         CREATE TABLE instance_content_sets (id TEXT PRIMARY KEY, instance_id TEXT,
            name TEXT, game_version TEXT NOT NULL, loader TEXT NOT NULL, loader_version TEXT);
         INSERT INTO instances VALUES ('legacy:create','create','legacy:create:default','installed','Create Mod');
         INSERT INTO instance_content_sets VALUES
            ('legacy:create:default','legacy:create','Default','1.20.1','fabric','0.18.4');",
    )
    .unwrap();
}

#[test]
fn prism_lists_and_reads_instances() {
    let (_t, dir) = fixture("prism");
    let l = PrismLauncher::open(&dir).unwrap();
    assert_eq!(l.label(), "Prism Launcher");
    let list = l.list_instances().unwrap();
    // _MMC_TEMP (hidden) and NoCfg (no instance.cfg) are skipped.
    assert_eq!(list.len(), 1);
    let i = &list[0];
    assert_eq!(i.name, "Fabric Pack");
    assert_eq!(i.mc_version.as_deref(), Some("1.20.1"));
    assert_eq!(i.loader.kind, LoaderKind::Fabric);
    assert_eq!(i.loader.version.as_deref(), Some("0.15.11"));
    assert!(i.game_dir.ends_with("minecraft"));
    assert_eq!(l.read_instance("Fabric Pack").unwrap(), *i);
    assert!(l.read_instance("../prism").is_err());
}

#[test]
fn pinecone_uses_relocated_instance_dir_and_dot_minecraft() {
    let (_t, dir) = fixture("pinecone");
    let renamed = dir.with_file_name("PineconeMC");
    std::fs::rename(&dir, &renamed).unwrap();
    let l = PrismLauncher::open(&renamed).unwrap();
    assert_eq!(l.label(), "PineconeMC");
    let list = l.list_instances().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].loader.kind, LoaderKind::Forge);
    assert!(list[0].game_dir.ends_with(".minecraft"));
    assert!(list[0].root.starts_with(renamed.join("custom-instances")));
}

#[test]
fn modrinth_reads_db_and_falls_back_to_folders() {
    let (_t, dir) = fixture("modrinth");
    let l = ModrinthApp::open(&dir).unwrap();
    // Without a DB: only folders that look like instances.
    let names: Vec<_> = l.list_instances().unwrap().into_iter().map(|i| i.id).collect();
    assert_eq!(names, vec!["create", "no-db-pack"]);

    make_modrinth_db(&dir);
    let i = l.read_instance("create").unwrap();
    assert_eq!(i.name, "Create Mod");
    assert_eq!(i.mc_version.as_deref(), Some("1.20.1"));
    assert_eq!(i.loader.kind, LoaderKind::Fabric);
    assert_eq!(i.game_dir, dir.join("profiles/create"));
}

#[test]
fn curseforge_reads_instance_and_hints() {
    let (_t, dir) = fixture("curseforge");
    let l = CurseForge::open(&dir.join("Instances")).unwrap();
    let i = l.read_instance("Eternal Lite").unwrap();
    assert_eq!(i.mc_version.as_deref(), Some("1.19.2"));
    assert_eq!(i.loader.kind, LoaderKind::Forge);
    assert_eq!(i.loader.version.as_deref(), Some("43.3.5"));
    let hint = &i.hints[0];
    assert_eq!(hint.murmur2, Some(3675948766));
    let cf = hint.curseforge.as_ref().unwrap();
    assert_eq!((cf.project_id, cf.file_id, cf.distributable), (414401, 4556106, false));
}
