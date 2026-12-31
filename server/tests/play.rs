// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! The Play button on two computers: mods, worlds and maps before the game,
//! and back to the server after it.

mod common;

use common::computer::{mods, put, read, remove, setup, Computer, TestHost};
use mcsync_core::client::Store;
use mcsync_core::launcher::Instance;
use mcsync_core::play::{Answer, Mode, Phase, Player, Question, SessionView};
use mcsync_core::state::instance_key;
use mcsync_core::status::{Copy, Summary};
use mcsync_core::sync::{Locks, Outcome, Resolution};
use mcsync_core::world::world_id;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

const LEVEL: &str = "saves/World/level.dat";

/// Wait until the session reaches one of these phases.
async fn wait(p: &Player<TestHost>, inst: &Instance, phases: &[Phase]) -> SessionView {
    let key = instance_key(inst);
    for _ in 0..1000 {
        let view = p.sessions().into_iter().find(|s| s.key == key).expect("a session");
        if phases.contains(&view.phase) {
            return view;
        }
        let over = matches!(view.phase, Phase::Done | Phase::Failed | Phase::UploadFailed | Phase::NeedsAnswer);
        assert!(!over, "expected {phases:?}: {view:#?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never reached {phases:?}: {:#?}", p.sessions());
}

/// Press Play, start the game, do something, quit, wait for the upload.
async fn play(c: &Computer, p: &Arc<Player<TestHost>>, inst: &Instance, during: impl FnOnce()) -> SessionView {
    p.start(&instance_key(inst), Mode::Play).unwrap();
    wait(p, inst, &[Phase::WaitingForGame]).await;
    play_on(c, p, inst, during).await
}

async fn play_on(c: &Computer, p: &Player<TestHost>, inst: &Instance, during: impl FnOnce()) -> SessionView {
    c.game.store(true, Ordering::Relaxed);
    wait(p, inst, &[Phase::Playing]).await;
    during();
    c.game.store(false, Ordering::Relaxed);
    wait(p, inst, &[Phase::Done]).await
}

#[tokio::test]
async fn one_button_moves_everything_to_the_other_computer() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let (on_pc, on_mac) = (pc.player(|_| {}), mac.player(|_| {}));
    let a = pc.make_instance(&["sodium-1.jar"]);
    put(&a, "options.txt", "fov:1");
    put(&a, LEVEL, "day 1");
    let tile = "journeymap/data/sp/World/overworld/day/0,0.png";

    // First session: upload mods, then play.
    let done = play(&pc, &on_pc, &a, || {
        put(&a, LEVEL, "day 2");
        put(&a, tile, "explored on the pc");
        put(&a, "mods/lithium-1.jar", "lithium-1.jar");
    })
    .await;
    assert!(done.notes.iter().any(|n| n == "Uploaded World."), "{:?}", done.notes);
    assert!(pc.client.list_worlds().await.unwrap().iter().all(|w| w.lock.is_none()), "locks are released");

    // Second computer: get the pack, press Play.
    let slug = "my-pack";
    let got = on_mac.install(slug, &mac.launcher, &|_| {}).await.unwrap();
    let mcsync_core::packsync::Installed::Instance { instance: b, .. } = got else { panic!("{got:?}") };
    assert_eq!(mods(&b), ["lithium-1.jar", "sodium-1.jar"], "including the mod added during the first session");
    let d = on_mac.detail(&instance_key(&b)).await.unwrap();
    assert_eq!((d.worlds[0].status, d.maps[0].status), (Copy::ServerOnly, Copy::ServerOnly));
    on_mac.start(&instance_key(&b), Mode::Play).unwrap();
    wait(&on_mac, &b, &[Phase::WaitingForGame]).await;
    assert_eq!(read(&b, LEVEL), "day 2");
    assert_eq!(read(&b, tile), "explored on the pc", "although JourneyMap never made a folder here");

    // While the Mac plays, the PC can't start the same world.
    on_pc.start(&instance_key(&a), Mode::Play).unwrap();
    let v = wait(&on_pc, &a, &[Phase::Failed]).await;
    assert!(v.error.as_deref().unwrap().starts_with("World: in use on mac"), "{:?}", v.error);
    assert_eq!(read(&a, LEVEL), "day 2");

    play_on(&mac, &on_mac, &b, || {
        put(&b, LEVEL, "day 3");
        put(&b, "journeymap/data/sp/World/overworld/day/1,1.png", "explored on the mac");
        remove(&b, "mods/lithium-1.jar");
    })
    .await;

    let v = play(&pc, &on_pc, &a, || assert_eq!(read(&a, LEVEL), "day 3")).await;
    assert_eq!(mods(&a), ["sodium-1.jar"]);
    assert_eq!(read(&a, "journeymap/data/sp/World/overworld/day/1,1.png"), "explored on the mac");
    assert!(v.notes.iter().any(|n| n.starts_with("Removed 1 mod")), "{:?}", v.notes);
    assert_eq!(v.error, None);
}

#[tokio::test]
async fn every_computer_keeps_its_own_far_view() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let (on_pc, on_mac) = (pc.player(|_| {}), mac.player(|_| {}));
    let a = pc.make_instance(&["sodium-1.jar"]);
    put(&a, LEVEL, "day 1");
    let far = "saves/World/data/DistantHorizons.sqlite";
    play(&pc, &on_pc, &a, || put(&a, far, "seen on the pc")).await;

    let got = on_mac.install("my-pack", &mac.launcher, &|_| {}).await.unwrap();
    let mcsync_core::packsync::Installed::Instance { instance: b, .. } = got else { panic!("{got:?}") };
    play(&mac, &on_mac, &b, || {
        assert_eq!(read(&b, LEVEL), "day 1");
        assert!(!b.game_dir.join(far).exists(), "the mod builds it there");
        put(&b, far, "seen on the mac");
        put(&b, LEVEL, "day 2");
    })
    .await;
    play(&pc, &on_pc, &a, || {
        assert_eq!(read(&a, LEVEL), "day 2");
        assert_eq!(read(&a, far), "seen on the pc");
        put(&a, far, "seen even more on the pc");
    })
    .await;

    // That alone is nothing to upload.
    for (p, i) in [(&on_pc, &a), (&on_mac, &b)] {
        let d = p.detail(&instance_key(i)).await.unwrap();
        assert_eq!(d.worlds[0].status, Copy::Synced, "{d:?}");
    }
    assert_eq!(pc.client.world(&world_id("my-pack", "World")).await.unwrap().unwrap().version, 2);
}

#[tokio::test]
async fn questions_about_mods_hold_no_locks() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let (on_pc, on_mac) = (pc.player(|_| {}), mac.player(|_| {}));
    let a = pc.make_instance(&["sodium-1.jar", "private.jar"]);
    put(&a, LEVEL, "from the pc");
    play(&pc, &on_pc, &a, || {}).await;
    pc.drop_own_files().await;

    let b = mac.make_instance(&["iris-1.jar"]);
    put(&b, LEVEL, "another world with the same name");
    let key = instance_key(&b);
    let id = world_id("my-pack", "World");
    let unlocked = async || pc.client.world(&id).await.unwrap().unwrap().lock.is_none();

    on_mac.start(&key, Mode::Play).unwrap();
    let v = wait(&on_mac, &b, &[Phase::NeedsAnswer]).await;
    let Some(Question::Choice(c)) = v.question else { panic!("{v:?}") };
    assert_eq!((c.only_here.len(), c.only_server.len()), (1, 2));
    assert!(unlocked().await);

    // "Use the server's": nobody has one of the files, so that's the next question.
    on_mac.answer(&key, Answer::Server).unwrap();
    let v = wait(&on_mac, &b, &[Phase::NeedsAnswer]).await;
    assert_eq!(v.question, Some(Question::Missing { files: vec!["mods/private.jar".into()] }));
    assert_eq!(mods(&b), ["sodium-1.jar"]);
    assert!(unlocked().await);

    // Checking again without having added it asks again.
    on_mac.answer(&key, Answer::Retry).unwrap();
    wait(&on_mac, &b, &[Phase::NeedsAnswer]).await;

    // Going on without it reaches the worlds: same name, other world.
    on_mac.answer(&key, Answer::WithoutMissing).unwrap();
    let v = wait(&on_mac, &b, &[Phase::NeedsAnswer]).await;
    assert_eq!((v.question, v.conflicts.len()), (None, 1));
    assert_eq!(read(&b, LEVEL), "another world with the same name");
    assert!(on_mac.answer(&key, Answer::Server).is_err(), "there is no question any more");
    on_mac.resolve(&key, "World", Resolution::KeepServer).await.unwrap();
    assert!(on_mac.resolve(&key, "World", Resolution::KeepLocal).await.is_err());
    wait(&on_mac, &b, &[Phase::WaitingForGame]).await;
    assert_eq!(read(&b, LEVEL), "from the pc");
    assert!(!unlocked().await);
    on_mac.cancel(&key).await.unwrap();
    assert!(unlocked().await);
    assert_eq!(wait(&on_mac, &b, &[Phase::Done]).await.conflicts, []);
    // The answer is remembered.
    play(&mac, &on_mac, &b, || {}).await;
}

#[tokio::test]
async fn a_separate_pack_keeps_its_own_worlds() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let (on_pc, on_mac) = (pc.player(|_| {}), mac.player(|_| {}));
    let a = pc.make_instance(&["sodium-1.jar"]);
    put(&a, LEVEL, "from the pc");
    play(&pc, &on_pc, &a, || {}).await;
    let b = mac.make_instance(&["iris-1.jar"]);
    put(&b, LEVEL, "from the mac");
    on_mac.start(&instance_key(&b), Mode::Play).unwrap();
    wait(&on_mac, &b, &[Phase::NeedsAnswer]).await;
    on_mac.answer(&instance_key(&b), Answer::Separate).unwrap();
    wait(&on_mac, &b, &[Phase::WaitingForGame]).await;
    play_on(&mac, &on_mac, &b, || {}).await;
    assert_eq!((read(&a, LEVEL), read(&b, LEVEL)), ("from the pc".into(), "from the mac".into()));
    let worlds: Vec<String> = pc.client.list_worlds().await.unwrap().into_iter().map(|w| w.id).collect();
    assert_eq!(worlds, [world_id("my-pack-2", "World"), world_id("my-pack", "World")]);
    // It stays separate.
    play(&mac, &on_mac, &b, || {}).await;
    assert_eq!(pc.client.list_sets(Store::Packs).await.unwrap().len(), 2);
}

#[tokio::test]
async fn worlds_that_changed_twice_wait_for_a_decision() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let (on_pc, on_mac) = (pc.player(|_| {}), mac.player(|_| {}));
    let a = pc.make_instance(&["sodium-1.jar"]);
    put(&a, LEVEL, "start");
    play(&pc, &on_pc, &a, || {}).await;
    let (b, _) = mac.get().await;
    let (key_a, key_b) = (instance_key(&a), instance_key(&b));
    play(&mac, &on_mac, &b, || {}).await;

    // The PC played without mcsync, the Mac with it.
    put(&a, LEVEL, "pc, offline");
    play(&mac, &on_mac, &b, || put(&b, LEVEL, "mac 1")).await;
    on_pc.start(&key_a, Mode::Play).unwrap();
    let v = wait(&on_pc, &a, &[Phase::NeedsAnswer]).await;
    assert_eq!((v.conflicts[0].world.as_str(), v.conflicts[0].uploading), ("World", false));
    assert_eq!(read(&a, LEVEL), "pc, offline");
    on_pc.resolve(&key_a, "World", Resolution::KeepLocal).await.unwrap();
    wait(&on_pc, &a, &[Phase::WaitingForGame]).await;
    play_on(&pc, &on_pc, &a, || {}).await;
    play(&mac, &on_mac, &b, || assert_eq!(read(&b, LEVEL), "pc, offline")).await;

    // The conflict only shows up after the game: the PC's game was already
    // running when mcsync noticed it.
    pc.game.store(true, Ordering::Relaxed);
    play(&mac, &on_mac, &b, || put(&b, LEVEL, "mac 2")).await;
    let auto = pc.player(|s| s.auto_mode = true);
    auto.adopt_running_games().unwrap();
    wait(&auto, &a, &[Phase::Playing]).await;
    assert!(auto.cancel(&key_a).await.is_err(), "the game is still running");
    put(&a, LEVEL, "pc 2");
    pc.game.store(false, Ordering::Relaxed);
    let v = wait(&auto, &a, &[Phase::NeedsAnswer]).await;
    assert!(v.conflicts[0].uploading);
    auto.resolve(&key_a, "World", Resolution::KeepServer).await.unwrap();
    wait(&auto, &a, &[Phase::Done]).await;
    assert_eq!(read(&a, LEVEL), "mac 2");
    let backups = a.game_dir.join("saves/.mcsync-backups");
    let kept = std::fs::read_dir(&backups).unwrap().any(|e| {
        std::fs::read_to_string(e.unwrap().path().join("level.dat")).is_ok_and(|t| t == "pc 2")
    });
    assert!(kept, "the copy that lost is in the backup");
    auto.dismiss(&key_a);
    assert!(auto.sessions().is_empty());
    // Without auto mode, running games are left alone.
    pc.game.store(true, Ordering::Relaxed);
    on_pc.adopt_running_games().unwrap();
    assert!(!on_pc.is_busy(&key_a));
    assert!(on_pc.start(&key_a, Mode::Play).unwrap_err().to_string().contains("Quit it first"));
    assert!(on_pc.upload_world(&key_a, "World", None).await.is_err());
    let _ = key_b;
}

#[tokio::test]
async fn sync_without_playing_and_single_worlds() {
    let (srv, host, tmp) = setup().await;
    let pc = Computer::new(&srv, &host, tmp.path(), 0);
    let bare = tmp.path().join("backup.git");
    git2::Repository::init_bare(&bare).unwrap();
    let on_pc = pc.player(|s| s.git_repo_url = Some(bare.to_string_lossy().replace('\\', "/")));
    let a = pc.make_instance(&["sodium-1.jar"]);
    put(&a, LEVEL, "1");
    let key = instance_key(&a);
    on_pc.start(&key, Mode::Sync).unwrap();
    assert!(on_pc.start(&key, Mode::Sync).is_err(), "one at a time");
    let v = wait(&on_pc, &a, &[Phase::Done]).await;
    assert!(v.notes.iter().any(|n| n == "Backed up the pack to git."), "{:?}", v.notes);
    let repo = git2::Repository::open_bare(&bare).unwrap();
    let tree = repo.find_reference("refs/heads/main").unwrap().peel_to_tree().unwrap();
    assert!(tree.get_path(std::path::Path::new("packs/my-pack/modrinth.index.json")).is_ok());

    put(&a, LEVEL, "22");
    assert!(matches!(on_pc.upload_world(&key, "World", None).await.unwrap(), Outcome::Pushed { version: 2, .. }));
    assert!(matches!(on_pc.download_world(&key, "World", None).await.unwrap(), Outcome::UpToDate { version: 2, .. }));
    assert!(pc.client.list_worlds().await.unwrap()[0].lock.is_none());
    assert!(on_pc.download_world(&key, "../World", None).await.is_err());
    assert_eq!(on_pc.sync_maps(&key, None).await.unwrap(), []);
}

#[tokio::test]
async fn failures_leave_the_world_free_and_can_be_retried() {
    let (srv, host, tmp) = setup().await;
    let (mut pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let a = pc.make_instance(&["sodium-1.jar"]);
    put(&a, LEVEL, "1");
    let key = instance_key(&a);
    let online = pc.player(|_| {});
    play(&pc, &online, &a, || {}).await;

    // No connection: says so, and does not ask about mods.
    let good = pc.client.clone();
    pc.client = mcsync_core::client::SyncClient::new("http://127.0.0.1:9", "x").unwrap();
    let offline = pc.player(|_| {});
    offline.start(&key, Mode::Play).unwrap();
    let v = wait(&offline, &a, &[Phase::Failed]).await;
    assert_eq!(v.error.as_deref(), Some("can't connect to 127.0.0.1"));

    // Mods can't be looked up: offer to play anyway, and then leave them alone.
    pc.client = good;
    put(&a, "mods/unknown.jar", "unknown");
    let resolver = std::mem::replace(
        &mut pc.resolver,
        mcsync_core::resolve::Resolver::with_endpoints("http://127.0.0.1:9", "http://127.0.0.1:9", None),
    );
    let p = pc.player(|_| {});
    p.start(&key, Mode::Play).unwrap();
    let v = wait(&p, &a, &[Phase::NeedsAnswer]).await;
    assert!(matches!(v.question, Some(Question::Failed { .. })), "{v:?}");
    p.answer(&key, Answer::SkipMods).unwrap();
    wait(&p, &a, &[Phase::WaitingForGame]).await;

    // The upload fails because another computer has the world by then.
    let id = world_id("my-pack", "World");
    pc.game.store(true, Ordering::Relaxed);
    wait(&p, &a, &[Phase::Playing]).await;
    put(&a, LEVEL, "22");
    pc.client.unlock(&id).await.unwrap();
    mac.client.lock(&id).await.unwrap();
    pc.game.store(false, Ordering::Relaxed);
    let v = wait(&p, &a, &[Phase::UploadFailed]).await;
    assert!(v.error.as_deref().unwrap().contains("World was not uploaded: in use on mac"), "{:?}", v.error);
    mac.client.unlock(&id).await.unwrap();
    pc.resolver = resolver;
    let p = pc.player(|_| {});
    p.start(&key, Mode::Upload).unwrap();
    let v = wait(&p, &a, &[Phase::Done]).await;
    assert!(v.notes.iter().any(|n| n == "Uploaded World."), "{:?}", v.notes);
}

#[tokio::test]
async fn the_status_line_tells_the_truth() {
    let (srv, host, tmp) = setup().await;
    let (pc, mac) = (Computer::new(&srv, &host, tmp.path(), 0), Computer::new(&srv, &host, tmp.path(), 1));
    let (on_pc, on_mac) = (pc.player(|_| {}), mac.player(|_| {}));
    let a = pc.make_instance(&["sodium-1.jar"]);
    put(&a, "options.txt", "fov:1");
    put(&a, LEVEL, "1");
    let tile = "journeymap/data/sp/World/overworld/day/0,0.png";
    put(&a, tile, "tile");
    // A shader pack nobody hosts travels like a settings file.
    put(&a, "shaderpacks/own.zip", "own");
    let key = instance_key(&a);
    let says = async |p: &Arc<Player<TestHost>>, i: &Instance| p.detail(&instance_key(i)).await.unwrap().summary;
    let list = |what: &[&str]| what.iter().map(|w| w.to_string()).collect::<Vec<_>>();

    assert_eq!(says(&on_pc, &a).await, Summary::New);
    play(&pc, &on_pc, &a, || {}).await;
    assert_eq!(says(&on_pc, &a).await, Summary::UpToDate);
    let d = on_pc.detail(&key).await.unwrap();
    assert!(d.on_server && d.worlds[0].status == Copy::Synced && d.maps[0].status == Copy::Synced, "{d:?}");
    assert_eq!(d.worlds[0].updated_by.as_deref(), Some("laptop"));

    // Each kind of change here is noticed.
    put(&a, "options.txt", "fov:22");
    assert_eq!(says(&on_pc, &a).await, Summary::Upload { what: list(&["mods or settings"]) });
    put(&a, "options.txt", "fov:1");
    put(&a, "mods/lithium-1.jar", "lithium-1.jar");
    assert_eq!(says(&on_pc, &a).await, Summary::Upload { what: list(&["mods or settings"]) });
    remove(&a, "mods/lithium-1.jar");
    remove(&a, "mods/sodium-1.jar");
    assert_eq!(says(&on_pc, &a).await, Summary::Upload { what: list(&["mods or settings"]) });
    put(&a, "mods/sodium-1.jar", "sodium-1.jar");
    put(&a, "journeymap/data/sp/World/overworld/day/9,9.png", "new tile");
    assert_eq!(says(&on_pc, &a).await, Summary::Upload { what: list(&["maps"]) });
    put(&a, LEVEL, "22");
    put(&a, "saves/Second/level.dat", "x");
    assert_eq!(says(&on_pc, &a).await, Summary::Upload { what: list(&["Second", "World", "maps"]) });

    // The other computer: same name, then in use, then newer, then changed twice.
    let b = mac.make_instance(&["sodium-1.jar"]);
    put(&b, "options.txt", "fov:1");
    assert_eq!(says(&on_mac, &b).await, Summary::SameName);
    on_mac.start(&instance_key(&b), Mode::Play).unwrap();
    wait(&on_mac, &b, &[Phase::WaitingForGame]).await;
    assert_eq!(says(&on_pc, &a).await, Summary::InUse { world: "World".into(), device: "mac".into() });
    let d = on_mac.detail(&instance_key(&b)).await.unwrap();
    assert_eq!(d.worlds[0].in_use_by, None, "its own lock is not in the way");
    play_on(&mac, &on_mac, &b, || put(&b, LEVEL, "333")).await;
    assert_eq!(says(&on_mac, &b).await, Summary::UpToDate);
    assert_eq!(says(&on_pc, &a).await, Summary::Conflict { world: "World".into() });
    on_pc.download_world(&key, "World", Some(Resolution::KeepServer)).await.unwrap();
    play(&pc, &on_pc, &a, || {}).await;
    assert_eq!(says(&on_pc, &a).await, Summary::UpToDate);
    let Summary::Download { what } = says(&on_mac, &b).await else { panic!() };
    assert!(what.contains(&"mods or settings".to_string()), "a new world is part of the pack: {what:?}");

    pc.game.store(true, Ordering::Relaxed);
    assert_eq!(says(&on_pc, &a).await, Summary::Running);
    let mut lost = Computer::new(&srv, &host, tmp.path(), 0);
    lost.client = mcsync_core::client::SyncClient::new(&srv.url, "wrong").unwrap();
    let d = lost.player(|_| {}).detail(&key).await.unwrap();
    assert!(matches!(&d.summary, Summary::Offline { error } if error.contains("pair")), "{:?}", d.summary);
    assert!(d.worlds.iter().all(|w| w.status == Copy::Unknown));
}

#[tokio::test]
async fn locks_outlast_a_long_upload() {
    // The server counts in whole seconds: this lock lasts 1 to 2 seconds.
    let srv = common::start(|c| c.lock_ttl_secs = 2).await;
    let c = |n: usize| mcsync_core::client::SyncClient::new(&srv.url, &srv.tokens[n]).unwrap();
    let (pc, mac) = (c(0), c(1));
    let locks = Locks::renewing_every(&pc, Duration::from_millis(200));
    locks.take("pack__world").await.unwrap();
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert!(mac.lock("pack__world").await.is_err());
    locks.release("pack__world").await.unwrap();
    mac.lock("pack__world").await.unwrap();
    mac.unlock("pack__world").await.unwrap();
    // Released locks are not renewed.
    tokio::time::sleep(Duration::from_millis(500)).await;
    mac.lock("pack__world").await.unwrap();
}
