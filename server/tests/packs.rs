// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Pack sync between two computers through a real server, with a stand-in
//! for Modrinth.

mod common;

use common::computer::{mods, put, read, remove, setup, touch, write_versions, Computer};
use mcsync_core::client::{FileEntry, Store, SyncClient, Tree};
use mcsync_core::files::{blob_tar, sha256_hex};
use mcsync_core::launcher::curseforge::CurseForge;
use mcsync_core::launcher::modrinth::ModrinthApp;
use mcsync_core::launcher::{Instance, Launcher};
use mcsync_core::pack::{pack_worlds, Lists};
use mcsync_core::packsync::{accept_missing, mirror_dir, Installed, Outcome, Pick};
use std::io::Read;
use std::path::Path;

/// Nothing half-finished may stay behind.
fn no_leftovers(inst: &Instance) {
    for e in std::fs::read_dir(&inst.game_dir).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".mcsync-staging"), "{name}");
    }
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
    // Nobody hosts this one, so the server has to.
    assert_eq!(r.stored, ["mods/private.jar"]);
    let note = "Stored 1 mod on your server that can't be downloaded anywhere else: private.jar.";
    assert!(r.notes().iter().any(|n| n == note), "{:?}", r.notes());
    // Nothing changed: no new revision and no look-ups.
    let lookups = host.lookups();
    let r = pc.sync(&a).await;
    assert_eq!((r.revision, r.uploaded, r.stored.len()), (1, false, 0));
    assert_eq!(host.lookups(), lookups);

    let list = mac.sync_engine().list().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!((list[0].slug.as_str(), list[0].name.as_str(), list[0].mods), ("my-pack", "My Pack", 2));
    assert_eq!((list[0].mc_version.as_deref(), list[0].loader.as_str()), (Some("1.20.1"), "Fabric"));
    assert_eq!(list[0].updated_by.as_deref(), Some("laptop"));

    let (b, r) = mac.get().await;
    assert_eq!((b.name.as_str(), b.mc_version.as_deref()), ("My Pack", Some("1.20.1")));
    assert_eq!(b.loader, a.loader);
    assert_eq!((r.added.len(), r.missing.len(), r.uploaded), (2, 0, false));
    assert_eq!(mods(&b), ["private.jar", "sodium-1.jar"]);
    assert_eq!(read(&b, "mods/private.jar"), "private.jar");
    assert_eq!(read(&b, "config/sodium/options.json"), "high");
    assert_eq!(read(&b, "options.txt"), "fov:0.5");
    assert_eq!(read(&b, "resourcepacks/Mine.zip"), "textures");
    assert!(!b.game_dir.join("config/debug.log").exists());
    assert!(!b.game_dir.join("saves").exists());
    no_leftovers(&b);
    let r = mac.sync(&b).await;
    assert_eq!((r.uploaded, r.added.len(), r.removed.len()), (false, 0, 0));
    assert_eq!(mods(&a), ["old.jar.disabled", "private.jar", "sodium-1.jar"]);

    // Getting it twice makes a second instance.
    let (c, _) = mac.get().await;
    assert_ne!(c.root, b.root);
}

#[tokio::test]
async fn a_mod_that_nobody_can_send_yet() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar", "private.jar", "secret.jar"]);
    pc.sync(&a).await;
    pc.drop_own_files().await;

    let (b, mut r) = mac.get().await;
    r.missing.sort();
    assert_eq!((r.added, r.missing), (vec!["mods/sodium-1.jar".into()], vec!["mods/private.jar".into(), "mods/secret.jar".into()]));
    assert_eq!(mods(&b), ["sodium-1.jar"]);
    // They are not removals, and stay on the list until the user agrees to
    // play without them.
    let r = mac.sync(&b).await;
    assert_eq!((r.uploaded, r.missing.len()), (false, 2));
    accept_missing(&mac.data, &b).unwrap();
    assert!(mac.sync(&b).await.missing.is_empty());

    // One is put there by hand, under whatever name the browser gave it. Now
    // this computer can send it to the others.
    put(&b, "mods/private (1).jar", "private.jar");
    let r = mac.sync(&b).await;
    assert_eq!((r.uploaded, r.stored, r.missing.len()), (true, vec!["mods/private.jar".to_string()], 0));
    assert_eq!(mods(&b), ["private (1).jar", "sodium-1.jar"]);

    // The next sync of the computer that always had them sends the rest.
    let r = pc.sync(&a).await;
    assert_eq!((r.stored, r.added.len()), (vec!["mods/secret.jar".to_string()], 0));
    let r = mac.sync(&b).await;
    assert_eq!((r.added, r.uploaded), (vec!["mods/secret.jar".to_string()], false));
    assert_eq!(read(&b, "mods/secret.jar"), "secret.jar");
}

#[tokio::test]
async fn stored_mods_are_updated_and_removed_like_others() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar", "private-1.jar"]);
    pc.sync(&a).await;
    let (b, _) = mac.get().await;
    let stored = async || pc.on_server().await.into_keys().filter(|p| p.starts_with("files/")).count();
    assert_eq!(stored().await, 1);

    remove(&a, "mods/private-1.jar");
    put(&a, "mods/private-2.jar", "private-2.jar");
    assert_eq!(pc.sync(&a).await.stored, ["mods/private-2.jar"]);
    assert_eq!(stored().await, 1);
    let r = mac.sync(&b).await;
    assert_eq!((r.added, r.removed), (vec!["mods/private-2.jar".to_string()], vec!["mods/private-1.jar".to_string()]));
    assert_eq!(std::fs::read_to_string(r.backup_dir.unwrap().join("mods/private-1.jar")).unwrap(), "private-1.jar");

    remove(&b, "mods/private-2.jar");
    assert!(mac.sync(&b).await.uploaded);
    assert_eq!(stored().await, 0);
    assert_eq!(pc.sync(&a).await.removed, ["mods/private-2.jar"]);
    assert_eq!((mods(&a), mods(&b)), (vec!["sodium-1.jar".to_string()], vec!["sodium-1.jar".to_string()]));
}

#[tokio::test]
async fn a_wrong_file_on_the_server_is_not_used() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar", "private.jar"]);
    pc.sync(&a).await;
    let evil = async || {
        let sha256 = sha256_hex(b"evil");
        pc.client.upload(Store::Packs, "my-pack", blob_tar(&[(sha256.clone(), b"evil".to_vec())]).unwrap()).await.unwrap();
        pc.tamper(|files| {
            files.iter_mut().filter(|(p, _)| p.starts_with("files/")).for_each(|(_, f)| (f.sha256, f.size) = (sha256.clone(), 4));
            files.insert("files/evil.jar".into(), FileEntry { sha256, size: 4, mtime: 1 });
        })
        .await;
    };
    evil().await;
    let (b, r) = mac.get().await;
    assert_eq!((r.added, r.missing), (vec!["mods/sodium-1.jar".to_string()], vec!["mods/private.jar".to_string()]));
    assert_eq!(mods(&b), ["sodium-1.jar"]);

    // The computer that has the right one sends it again.
    assert_eq!(pc.sync(&a).await.stored, ["mods/private.jar"]);
    assert!(!pc.on_server().await.contains_key("files/evil.jar"));
    assert_eq!(mac.sync(&b).await.added, ["mods/private.jar"]);
    assert_eq!(read(&b, "mods/private.jar"), "private.jar");

    // Wrong again, and removed before anybody could repair it.
    evil().await;
    remove(&b, "mods/private.jar");
    assert!(mac.sync(&b).await.uploaded);
    assert_eq!(pc.sync(&a).await.removed, ["mods/private.jar"]);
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
    assert!(matches!(mac.sync_engine().sync(&inst, &own, &Lists::default(), None).await.unwrap(), Outcome::Synced(_)));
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
    pc.drop_own_files().await;
    let (b, _) = mac.get().await;
    put(&a, "config/x.json", "1");
    assert_eq!(pc.sync(&a).await.revision, 3);

    let srv = common::start(|_| {}).await;
    pc.client = SyncClient::new(&srv.url, &srv.tokens[0]).unwrap();
    mac.client = SyncClient::new(&srv.url, &srv.tokens[1]).unwrap();
    // The Mac never had private.jar and sets the server up first, moving it
    // past the revision the PC last saw.
    for n in 1..=4 {
        put(&b, "config/y.json", &n.to_string());
        assert_eq!(mac.sync(&b).await.revision, n);
    }
    // The PC must not take the missing mod for a removal.
    pc.asks(&a).await;
    assert_eq!(mods(&a), ["private.jar", "sodium-1.jar"]);
    pc.try_sync(&a, Some(Pick::Local)).await.unwrap();
    assert_eq!(mac.sync(&b).await.added, ["mods/private.jar"]);
    assert_eq!(read(&b, "config/x.json"), "1");
}

#[tokio::test]
async fn world_names_travel_with_the_pack() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar"]);
    let worlds = |names: &[&str]| Lists { worlds: names.iter().map(|n| n.to_string()).collect(), ..Lists::default() };
    pc.sync_engine().sync(&a, "my-pack", &worlds(&["World", "../evil"]), None).await.unwrap();
    let (b, _) = mac.get().await;
    assert_eq!(pack_worlds(&mirror_dir(&mac.data, "my-pack")), ["World"]);
    mac.sync_engine().sync(&b, "my-pack", &worlds(&["Creative"]), None).await.unwrap();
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
    let install = async |l: &dyn Launcher, missing: &[&str]| {
        match mac.sync_engine().install("my-pack", l, &tmp.path().join("exports")).await {
            Ok(Installed::ImportFile { path, manual }) => {
                assert_eq!(manual, missing);
                path
            }
            other => panic!("{other:?}"),
        }
    };

    std::fs::create_dir_all(tmp.path().join("modrinth/profiles")).unwrap();
    let modrinth = ModrinthApp::open(&tmp.path().join("modrinth")).unwrap();
    let mrpack = install(&modrinth, &[]).await;
    let index: serde_json::Value = serde_json::from_str(&entry(&mrpack, "modrinth.index.json").unwrap()).unwrap();
    assert_eq!((index["name"].as_str(), index["files"].as_array().unwrap().len()), (Some("My Pack"), 1));
    assert_eq!(entry(&mrpack, "overrides/config/a.json").as_deref(), Some("1"));
    assert_eq!(entry(&mrpack, "overrides/mods/private.jar").as_deref(), Some("private.jar"));
    assert_eq!(entry(&mrpack, "overrides/mods/sodium-1.jar"), None, "the launcher downloads it");

    // CurseForge can't fetch from Modrinth, so the mod itself is in the zip.
    std::fs::create_dir_all(tmp.path().join("cf")).unwrap();
    let curseforge = CurseForge::open(&tmp.path().join("cf")).unwrap();
    let zip = install(&curseforge, &[]).await;
    let manifest: serde_json::Value = serde_json::from_str(&entry(&zip, "manifest.json").unwrap()).unwrap();
    assert_eq!(manifest["minecraft"]["modLoaders"][0]["id"], "fabric-0.15.11");
    assert_eq!(entry(&zip, "overrides/mods/sodium-1.jar").as_deref(), Some("sodium-1.jar"));
    assert_eq!(entry(&zip, "overrides/mods/private.jar").as_deref(), Some("private.jar"));
    assert_eq!(entry(&zip, "overrides/config/a.json").as_deref(), Some("1"));

    // The user hears about mods that are not in the file.
    pc.drop_own_files().await;
    let mrpack = install(&modrinth, &["mods/private.jar"]).await;
    assert_eq!(entry(&mrpack, "overrides/mods/private.jar"), None);
    install(&curseforge, &["mods/private.jar"]).await;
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
