//! Pack sync between two computers through a real server, with a stand-in
//! for Modrinth.

mod common;

use common::{ModHost, TestServer};
use mcsync_core::client::{FileEntry, Store, SyncClient, Tree};
use mcsync_core::files::{blob_tar, sha256_hex};
use mcsync_core::launcher::curseforge::CurseForge;
use mcsync_core::launcher::modrinth::ModrinthApp;
use mcsync_core::launcher::prism::PrismLauncher;
use mcsync_core::launcher::{Instance, Launcher};
use mcsync_core::pack::pack_worlds;
use mcsync_core::packsync::{accept_missing, mirror_dir, Choice, Installed, Outcome, PackSync, Pick, Report};
use mcsync_core::resolve::Resolver;
use mcsync_core::Result;
use std::io::Read;
use std::path::{Path, PathBuf};

/// One computer: a Prism-format launcher, an app data dir and a device token.
struct Computer {
    client: SyncClient,
    resolver: Resolver,
    data: PathBuf,
    launcher: PrismLauncher,
    slug: String,
}

impl Computer {
    fn new(srv: &TestServer, host: &ModHost, tmp: &Path, n: usize) -> Self {
        let home = tmp.join(format!("computer-{n}"));
        std::fs::create_dir_all(home.join("PrismLauncher/instances")).unwrap();
        Computer {
            client: SyncClient::new(&srv.url, &srv.tokens[n]).unwrap(),
            resolver: host.resolver(),
            data: home.join("data"),
            launcher: PrismLauncher::open(&home.join("PrismLauncher")).unwrap(),
            slug: "my-pack".into(),
        }
    }

    /// An instance called "My Pack" made by hand in the launcher.
    fn make_instance(&self, mods: &[&str]) -> Instance {
        let dir = self.launcher.instances_dir().join("My Pack");
        std::fs::create_dir_all(dir.join("minecraft/mods")).unwrap();
        std::fs::write(dir.join("instance.cfg"), "[General]\nname=My Pack\n").unwrap();
        let inst = |mc: &str| write_versions(&dir, mc, "0.15.11");
        inst("1.20.1");
        let inst = self.launcher.read_instance("My Pack").unwrap();
        for m in mods {
            put(&inst, &format!("mods/{m}"), m);
        }
        inst
    }

    fn sync_engine(&self) -> PackSync<'_> {
        PackSync { client: &self.client, resolver: &self.resolver, data_dir: &self.data, progress: &|_| {} }
    }

    async fn try_sync(&self, inst: &Instance, pick: Option<Pick>) -> Result<Outcome> {
        // Read again, as the app does: versions may have changed.
        let inst = self.launcher.read_instance(&inst.id).unwrap();
        self.sync_engine().sync(&inst, &self.slug, &[], pick).await
    }

    async fn sync(&self, inst: &Instance) -> Report {
        match self.try_sync(inst, None).await.unwrap() {
            Outcome::Synced(r) => r,
            Outcome::NeedsChoice(c) => panic!("unexpected question: {c:?}"),
        }
    }

    async fn asks(&self, inst: &Instance) -> Choice {
        match self.try_sync(inst, None).await.unwrap() {
            Outcome::NeedsChoice(c) => c,
            Outcome::Synced(r) => panic!("expected a question: {r:?}"),
        }
    }

    async fn get(&self) -> (Instance, Report) {
        match self.sync_engine().install(&self.slug, &self.launcher, &self.data).await.unwrap() {
            Installed::Instance { instance, report } => (instance, report),
            other => panic!("{other:?}"),
        }
    }
}

fn write_versions(dir: &Path, mc: &str, fabric: &str) {
    let pack = serde_json::json!({ "formatVersion": 1, "components": [
        { "uid": "net.minecraft", "version": mc },
        { "uid": "net.fabricmc.fabric-loader", "version": fabric },
    ]});
    std::fs::write(dir.join("mmc-pack.json"), pack.to_string()).unwrap();
}

fn put(inst: &Instance, rel: &str, content: &str) {
    let p = inst.game_dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

/// Set a config's modification time (seconds since 1970).
fn touch(inst: &Instance, rel: &str, secs: u64) {
    let f = std::fs::File::options().write(true).open(inst.game_dir.join(rel)).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)).unwrap();
}

fn remove(inst: &Instance, rel: &str) {
    std::fs::remove_file(inst.game_dir.join(rel)).unwrap();
}

fn read(inst: &Instance, rel: &str) -> String {
    std::fs::read_to_string(inst.game_dir.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn mods(inst: &Instance) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(inst.game_dir.join("mods"))
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// Nothing half-finished may stay behind.
fn no_leftovers(inst: &Instance) {
    for e in std::fs::read_dir(&inst.game_dir).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".mcsync-staging"), "{name}");
    }
}

async fn setup() -> (TestServer, ModHost, tempfile::TempDir) {
    let host = ModHost::start().await;
    for (project, name) in [
        ("sodium", "sodium-1.jar"),
        ("sodium", "sodium-2.jar"),
        ("sodium", "sodium-3.jar"),
        ("lithium", "lithium-1.jar"),
        ("iris", "iris-1.jar"),
    ] {
        host.publish(project, name);
    }
    (common::start(|_| {}).await, host, tempfile::tempdir().unwrap())
}

#[tokio::test]
async fn a_pack_travels_to_another_computer() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar", "private.jar", "old.jar.disabled"]);
    put(&a, "config/sodium/options.json", "high");
    put(&a, "config/debug.log", "never synced");
    put(&a, "options.txt", "fov:0.5");
    put(&a, "resourcepacks/Mine.zip", "textures");
    put(&a, "saves/World/level.dat", "not part of a pack");

    let r = pc.sync(&a).await;
    assert_eq!((r.revision, r.uploaded, r.added.len(), r.missing.len()), (1, true, 0, 0));
    assert_eq!(r.backup_dir, None);
    // Nothing changed: no new revision and no look-ups.
    let lookups = host.lookups();
    let r = pc.sync(&a).await;
    assert_eq!((r.revision, r.uploaded), (1, false));
    assert_eq!(host.lookups(), lookups);

    let list = mac.sync_engine().list().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!((list[0].slug.as_str(), list[0].name.as_str(), list[0].mods), ("my-pack", "My Pack", 2));
    assert_eq!((list[0].mc_version.as_deref(), list[0].loader.as_str()), (Some("1.20.1"), "Fabric"));
    assert_eq!(list[0].updated_by.as_deref(), Some("laptop"));

    let (b, r) = mac.get().await;
    assert_eq!((b.name.as_str(), b.mc_version.as_deref()), ("My Pack", Some("1.20.1")));
    assert_eq!(b.loader, a.loader);
    assert_eq!(r.added, ["mods/sodium-1.jar"]);
    assert_eq!(r.missing, ["mods/private.jar"], "nobody hosts it, so the user has to get it");
    assert_eq!(mods(&b), ["sodium-1.jar"]);
    assert_eq!(read(&b, "config/sodium/options.json"), "high");
    assert_eq!(read(&b, "options.txt"), "fov:0.5");
    assert_eq!(read(&b, "resourcepacks/Mine.zip"), "textures");
    assert!(!b.game_dir.join("config/debug.log").exists());
    assert!(!b.game_dir.join("saves").exists());
    no_leftovers(&b);

    // The missing mod is not a removal, and stays on the list until the user
    // agrees to play without it.
    let r = mac.sync(&b).await;
    assert_eq!((r.uploaded, r.missing.len()), (false, 1));
    accept_missing(&mac.data, &b).unwrap();
    assert!(mac.sync(&b).await.missing.is_empty());
    // Put there by hand, under whatever name the browser gave it.
    put(&b, "mods/private (1).jar", "private.jar");
    let r = mac.sync(&b).await;
    assert_eq!((r.uploaded, r.missing.len()), (false, 0));
    assert_eq!(mods(&b), ["private (1).jar", "sodium-1.jar"]);
    assert_eq!(mods(&a), ["old.jar.disabled", "private.jar", "sodium-1.jar"]);

    // Getting it twice makes a second instance.
    let (c, _) = mac.get().await;
    assert_ne!(c.root, b.root);
}

#[tokio::test]
async fn changes_from_both_computers_come_together() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar", "lithium-1.jar"]);
    put(&a, "config/a.json", "a1");
    put(&a, "config/b.json", "b1");
    put(&a, "config/both.json", "1");
    put(&a, "config/gone.json", "x");
    pc.sync(&a).await;
    let (b, _) = mac.get().await;

    // PC: updates Sodium, removes Lithium and a config, edits two configs.
    remove(&a, "mods/sodium-1.jar");
    remove(&a, "mods/lithium-1.jar");
    remove(&a, "config/gone.json");
    put(&a, "mods/sodium-2.jar", "sodium-2.jar");
    put(&a, "config/a.json", "a2");
    put(&a, "config/both.json", "from the pc");
    touch(&a, "config/both.json", 4_000_000_000);
    assert!(pc.sync(&a).await.uploaded);

    // Mac: adds Iris and edits configs without having seen any of that.
    put(&b, "mods/iris-1.jar", "iris-1.jar");
    put(&b, "config/b.json", "b2");
    put(&b, "config/both.json", "from the mac");
    let r = mac.sync(&b).await;
    assert!(r.uploaded);
    assert_eq!(r.added, ["mods/sodium-2.jar"]);
    assert_eq!(r.removed.len(), 2);
    assert_eq!(r.overruled, ["config/both.json"], "the PC's copy is newer");
    assert_eq!(mods(&b), ["iris-1.jar", "sodium-2.jar"]);
    assert_eq!((read(&b, "config/a.json"), read(&b, "config/b.json")), ("a2".into(), "b2".into()));
    assert_eq!(read(&b, "config/both.json"), "from the pc");
    assert!(!b.game_dir.join("config/gone.json").exists());
    // Everything that was replaced or removed is in the backup.
    let backup = r.backup_dir.unwrap();
    for (rel, content) in [
        ("mods/sodium-1.jar", "sodium-1.jar"),
        ("mods/lithium-1.jar", "lithium-1.jar"),
        ("config/a.json", "a1"),
        ("config/both.json", "from the mac"),
        ("config/gone.json", "x"),
    ] {
        assert_eq!(std::fs::read_to_string(backup.join(rel)).unwrap(), content);
    }

    let r = pc.sync(&a).await;
    assert_eq!((r.uploaded, r.added.as_slice()), (false, &["mods/iris-1.jar".to_string()][..]));
    assert_eq!(mods(&a), mods(&b));
    assert_eq!(read(&a, "config/b.json"), "b2");
    for (c, i) in [(&pc, &a), (&mac, &b)] {
        let r = c.sync(i).await;
        assert_eq!((r.uploaded, r.added.len(), r.removed.len(), r.configs), (false, 0, 0, 0));
        no_leftovers(i);
    }
}

#[tokio::test]
async fn two_updates_of_one_mod_leave_one_version() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar"]);
    pc.sync(&a).await;
    let (b, _) = mac.get().await;
    for (i, new) in [(&a, "sodium-2.jar"), (&b, "sodium-3.jar")] {
        remove(i, "mods/sodium-1.jar");
        put(i, &format!("mods/{new}"), new);
    }
    pc.sync(&a).await;
    let r = mac.sync(&b).await;
    assert_eq!(r.overruled, ["mods/sodium-3.jar"]);
    assert_eq!(mods(&b), ["sodium-2.jar"]);
    assert!(r.backup_dir.unwrap().join("mods/sodium-3.jar").is_file());
    assert!(!pc.sync(&a).await.uploaded);
}

#[tokio::test]
async fn syncing_at_the_same_time_loses_nothing() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar"]);
    pc.sync(&a).await;
    let (b, _) = mac.get().await;
    put(&a, "mods/iris-1.jar", "iris-1.jar");
    put(&b, "mods/lithium-1.jar", "lithium-1.jar");
    tokio::join!(pc.sync(&a), mac.sync(&b));
    pc.sync(&a).await;
    mac.sync(&b).await;
    for i in [&a, &b] {
        assert_eq!(mods(i), ["iris-1.jar", "lithium-1.jar", "sodium-1.jar"]);
    }
}

#[tokio::test]
async fn other_mods_under_the_same_name_ask_first() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar", "lithium-1.jar"]);
    pc.sync(&a).await;
    let b = mac.make_instance(&["sodium-1.jar", "iris-1.jar"]);

    let c = mac.asks(&b).await;
    assert_eq!(c.pack, "My Pack");
    assert_eq!((c.only_here, c.only_server), (vec!["mods/iris-1.jar".into()], vec!["mods/lithium-1.jar".into()]));
    assert_eq!(c.versions, None);
    assert_eq!(mods(&b), ["iris-1.jar", "sodium-1.jar"], "nothing happens before the answer");
    assert!(!pc.sync(&a).await.uploaded);

    // "Keep it separate" gives it a pack of its own.
    let own = mac.sync_engine().separate_slug("My Pack").await.unwrap();
    assert_eq!(own, "my-pack-2");
    let inst = mac.launcher.read_instance(&b.id).unwrap();
    assert!(matches!(mac.sync_engine().sync(&inst, &own, &[], None).await.unwrap(), Outcome::Synced(_)));
    let names: Vec<String> = mac.sync_engine().list().await.unwrap().into_iter().map(|p| p.name).collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"My Pack (2)".to_string()));

    // "Use this computer's" changes the pack for everyone.
    mac.asks(&b).await;
    mac.try_sync(&b, Some(Pick::Local)).await.unwrap();
    let r = pc.sync(&a).await;
    assert_eq!(mods(&a), ["iris-1.jar", "sodium-1.jar"]);
    assert!(r.backup_dir.unwrap().join("mods/lithium-1.jar").is_file());

    // "Use the server's" changes this computer.
    put(&b, "mods/lithium-1.jar", "lithium-1.jar");
    std::fs::remove_dir_all(&mac.data).unwrap(); // forget the link
    mac.asks(&b).await;
    let Outcome::Synced(r) = mac.try_sync(&b, Some(Pick::Server)).await.unwrap() else { panic!() };
    assert_eq!(r.removed, ["mods/lithium-1.jar"]);
    assert_eq!(mods(&b), ["iris-1.jar", "sodium-1.jar"]);
}

#[tokio::test]
async fn losing_the_mods_folder_does_not_empty_the_pack() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let all = ["iris-1.jar", "lithium-1.jar", "m1.jar", "m2.jar", "sodium-1.jar"];
    host.publish("m1", "m1.jar");
    host.publish("m2", "m2.jar");
    let a = pc.make_instance(&all);
    pc.sync(&a).await;
    let (b, _) = mac.get().await;
    std::fs::remove_dir_all(a.game_dir.join("mods")).unwrap();
    let c = pc.asks(&a).await;
    assert_eq!((c.only_here.len(), c.only_server.len()), (0, 5));
    assert!(!mac.sync(&b).await.uploaded);
    pc.try_sync(&a, Some(Pick::Server)).await.unwrap();
    assert_eq!(mods(&a), all);
}

#[tokio::test]
async fn a_new_minecraft_version_reaches_the_others_through_the_user() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar"]);
    pc.sync(&a).await;
    let (b, _) = mac.get().await;

    // PC moves to 1.21; that is its own decision, so no question.
    write_versions(&a.root, "1.21", "0.16.0");
    remove(&a, "mods/sodium-1.jar");
    put(&a, "mods/sodium-2.jar", "sodium-2.jar");
    assert!(pc.sync(&a).await.uploaded);

    // Mac's instance is still 1.20.1: its mods must not change under it.
    let v = mac.asks(&b).await.versions.unwrap();
    assert_eq!((v.here.as_str(), v.server.as_str()), ("1.20.1 with Fabric", "1.21 with Fabric"));
    assert_eq!(mods(&b), ["sodium-1.jar"]);
    // After changing the version in the launcher it goes through.
    write_versions(&b.root, "1.21", "0.15.11");
    let r = mac.sync(&b).await;
    assert_eq!(mods(&b), ["sodium-2.jar"]);
    assert!(r.note.unwrap().contains("Fabric 0.16.0"));
    // The older loader here does not downgrade the pack.
    assert!(!mac.sync(&b).await.uploaded);
    assert!(!pc.sync(&a).await.uploaded);
}

#[tokio::test]
async fn a_failed_download_changes_nothing() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar"]);
    put(&a, "config/a.json", "1");
    pc.sync(&a).await;
    let (b, _) = mac.get().await;
    remove(&a, "mods/sodium-1.jar");
    put(&a, "mods/sodium-2.jar", "sodium-2.jar");
    put(&a, "mods/iris-1.jar", "iris-1.jar");
    put(&a, "config/a.json", "2");
    pc.sync(&a).await;

    host.set_broken("iris-1.jar", Some(500));
    let e = mac.try_sync(&b, None).await.unwrap_err().to_string();
    assert!(e.contains("could not download iris-1.jar"), "{e}");
    assert_eq!(mods(&b), ["sodium-1.jar"]);
    assert_eq!(read(&b, "config/a.json"), "1");
    assert!(!b.game_dir.join(".mcsync-backup").exists());
    no_leftovers(&b);

    // Taken down for good: everything else arrives and the file is reported.
    host.set_broken("iris-1.jar", Some(404));
    let r = mac.sync(&b).await;
    assert_eq!((r.added, r.missing), (vec!["mods/sodium-2.jar".to_string()], vec!["mods/iris-1.jar".to_string()]));
    assert_eq!(mods(&b), ["sodium-2.jar"]);
    // Back again: it is fetched, and was never taken for a removal.
    host.set_broken("iris-1.jar", None);
    let r = mac.sync(&b).await;
    assert_eq!((r.uploaded, r.added), (false, vec!["mods/iris-1.jar".to_string()]));
}

#[tokio::test]
async fn a_new_server_gets_the_pack_again() {
    let (srv, host, tmp) = setup().await;
    let (mut pc, mut mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar", "private.jar"]);
    pc.sync(&a).await;
    let (b, _) = mac.get().await;
    put(&a, "config/x.json", "1");
    pc.sync(&a).await;

    let srv = common::start(|_| {}).await;
    pc.client = SyncClient::new(&srv.url, &srv.tokens[0]).unwrap();
    mac.client = SyncClient::new(&srv.url, &srv.tokens[1]).unwrap();
    // The Mac never had private.jar and sets the server up first, moving it
    // past the revision the PC last saw.
    for n in 1..=3 {
        put(&b, "config/y.json", &n.to_string());
        assert_eq!(mac.sync(&b).await.revision, n);
    }
    // The PC must not take the missing mod for a removal.
    pc.asks(&a).await;
    assert_eq!(mods(&a), ["private.jar", "sodium-1.jar"]);
    pc.try_sync(&a, Some(Pick::Local)).await.unwrap();
    assert_eq!(mac.sync(&b).await.missing, ["mods/private.jar"]);
    assert_eq!(read(&b, "config/x.json"), "1");
}

#[tokio::test]
async fn world_names_travel_with_the_pack() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar"]);
    pc.sync_engine().sync(&a, "my-pack", &["World".into(), "../evil".into()], None).await.unwrap();
    let (b, _) = mac.get().await;
    assert_eq!(pack_worlds(&mirror_dir(&mac.data, "my-pack")), ["World"]);
    mac.sync_engine().sync(&b, "my-pack", &["Creative".into()], None).await.unwrap();
    pc.sync(&a).await;
    assert_eq!(pack_worlds(&mirror_dir(&pc.data, "my-pack")), ["Creative", "World"]);
}

#[tokio::test]
async fn other_launchers_get_an_import_file() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar", "private.jar"]);
    put(&a, "config/a.json", "1");
    pc.sync(&a).await;
    let entry = |path: &Path, name: &str| {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let mut text = String::new();
        zip.by_name(name).ok()?.read_to_string(&mut text).unwrap();
        Some(text)
    };
    let install = async |l: &dyn Launcher| match mac.sync_engine().install("my-pack", l, &tmp.path().join("exports")).await {
        Ok(Installed::ImportFile { path, manual }) => {
            assert_eq!(manual, ["mods/private.jar"]);
            path
        }
        other => panic!("{other:?}"),
    };

    std::fs::create_dir_all(tmp.path().join("modrinth/profiles")).unwrap();
    let mrpack = install(&ModrinthApp::open(&tmp.path().join("modrinth")).unwrap()).await;
    let index: serde_json::Value = serde_json::from_str(&entry(&mrpack, "modrinth.index.json").unwrap()).unwrap();
    assert_eq!((index["name"].as_str(), index["files"].as_array().unwrap().len()), (Some("My Pack"), 1));
    assert_eq!(entry(&mrpack, "overrides/config/a.json").as_deref(), Some("1"));

    // CurseForge can't fetch from Modrinth, so the mod itself is in the zip.
    std::fs::create_dir_all(tmp.path().join("cf")).unwrap();
    let zip = install(&CurseForge::open(&tmp.path().join("cf")).unwrap()).await;
    let manifest: serde_json::Value = serde_json::from_str(&entry(&zip, "manifest.json").unwrap()).unwrap();
    assert_eq!(manifest["minecraft"]["modLoaders"][0]["id"], "fabric-0.15.11");
    assert_eq!(entry(&zip, "overrides/mods/sodium-1.jar").as_deref(), Some("sodium-1.jar"));
}

#[tokio::test]
async fn hostile_packs_are_refused() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar"]);
    put(&a, "config/a.json", "1");
    pc.sync(&a).await;
    let good = pc.client.tree(Store::Packs, "my-pack").await.unwrap().unwrap();
    let index = std::fs::read_to_string(mirror_dir(&pc.data, "my-pack").join("modrinth.index.json")).unwrap();

    // Any device with a token can upload whatever it likes; the client must
    // still only accept what belongs in a pack.
    let mut rev = good.revision;
    let mut attempt = async |change: &[(&str, &str)]| {
        let mut tree: Tree = good.files.clone();
        for (path, content) in change {
            let sha256 = sha256_hex(content.as_bytes());
            let blobs = blob_tar(&[(sha256.clone(), content.as_bytes().to_vec())]).unwrap();
            pc.client.upload(Store::Packs, "my-pack", blobs).await.unwrap();
            tree.insert(path.to_string(), FileEntry { sha256, size: content.len() as u64, mtime: 1 });
        }
        rev = pc.client.commit(Store::Packs, "my-pack", rev, &tree).await.unwrap();
        mac.sync_engine().install("my-pack", &mac.launcher, &mac.data).await
    };
    for path in ["overrides/mods/evil.jar", "overrides/saves/w/level.dat", "overrides/config/x.lock", "overrides/start.bat"] {
        let e = attempt(&[(path, "evil")]).await.unwrap_err().to_string();
        assert!(e.contains(path), "{e}");
    }
    for (from, to) in [
        ("mods/sodium-1.jar", "config/sodium-1.jar"),
        ("mods/sodium-1.jar", "mods/../../sodium-1.jar"),
        ("https://cdn.modrinth.com", "https://evil.example"),
        ("https://cdn.modrinth.com", "http://cdn.modrinth.com"),
        ("\"sha1\": \"", "\"sha1\": \"../"),
    ] {
        let bad = index.replace(from, to);
        assert_ne!(bad, index);
        assert!(attempt(&[("modrinth.index.json", &bad)]).await.is_err(), "{to}");
    }
    assert!(mac.launcher.list_instances().unwrap().is_empty(), "no half-made instances");
    assert!(attempt(&[]).await.is_ok());
}
