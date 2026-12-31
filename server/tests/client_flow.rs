// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! End-to-end: two devices syncing one world through the core client and
//! its conflict handling.

mod common;

use mcsync_core::client::SyncClient;
use mcsync_core::state::SyncState;
use mcsync_core::sync::{pull_world, push_world, Outcome, Resolution, WorldRef};
use mcsync_core::world::world_id;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn make_world(game: &Path, level: &[u8]) {
    let w = game.join("saves/World");
    std::fs::create_dir_all(w.join("region")).unwrap();
    std::fs::write(w.join("level.dat"), level).unwrap();
    std::fs::write(w.join("region/r.0.0.mca"), vec![1u8; 2048]).unwrap();
}

fn level(game: &Path) -> Vec<u8> {
    std::fs::read(game.join("saves/World/level.dat")).unwrap()
}

#[tokio::test]
async fn two_devices_sync_and_resolve_conflicts() {
    let srv = common::start(|_| {}).await;
    let laptop = SyncClient::new(&srv.url, &srv.tokens[0]).unwrap();
    let mac = SyncClient::new(&srv.url, &srv.tokens[1]).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let (game_a, game_b) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut st_a, mut st_b) = (SyncState::default(), SyncState::default());
    let id = mcsync_core::world::world_id("Pack", "World");
    let wa = WorldRef { game_dir: &game_a, world: "World", id: id.clone(), progress: &|_, _| {} };
    let wb = WorldRef { game_dir: &game_b, world: "World", id: id.clone(), progress: &|_, _| {} };

    assert_eq!(pull_world(&mac, &mut st_b, &wb, None).await.unwrap(), Outcome::NothingOnServer);

    // Laptop creates and pushes v1.
    make_world(&game_a, b"laptop-1");
    laptop.lock(&id).await.unwrap();
    assert!(matches!(push_world(&laptop, &mut st_a, &wa, None).await.unwrap(), Outcome::Pushed { version: 1, .. }));
    // Mac can't take the lock while the laptop plays.
    assert!(matches!(mac.lock(&id).await, Err(mcsync_core::Error::Locked { .. })));
    laptop.unlock(&id).await.unwrap();

    // Mac pulls v1, plays, pushes v2.
    assert!(matches!(pull_world(&mac, &mut st_b, &wb, None).await.unwrap(), Outcome::Pulled { version: 1, .. }));
    assert_eq!(level(&game_b), b"laptop-1");
    mac.lock(&id).await.unwrap();
    std::fs::write(game_b.join("saves/World/level.dat"), b"mac-2").unwrap();
    assert!(matches!(push_world(&mac, &mut st_b, &wb, None).await.unwrap(), Outcome::Pushed { version: 2, .. }));
    mac.unlock(&id).await.unwrap();

    // Laptop played offline meanwhile: both sides changed -> conflict.
    std::fs::write(game_a.join("saves/World/level.dat"), b"laptop-offline").unwrap();
    assert_eq!(
        pull_world(&laptop, &mut st_a, &wa, None).await.unwrap(),
        Outcome::Conflict { server_version: 2, base_version: Some(1) }
    );
    laptop.lock(&id).await.unwrap();
    assert_eq!(
        push_world(&laptop, &mut st_a, &wa, None).await.unwrap(),
        Outcome::Conflict { server_version: 2, base_version: Some(1) }
    );
    assert_eq!(level(&game_a), b"laptop-offline", "nothing overwritten on conflict");

    // Keep local: server copy is saved locally, then local is force-pushed.
    let Outcome::Pushed { version: 3, server_backup: Some(backup) } =
        push_world(&laptop, &mut st_a, &wa, Some(Resolution::KeepLocal)).await.unwrap()
    else {
        panic!("expected forced push");
    };
    assert!(backup.is_file());
    laptop.unlock(&id).await.unwrap();

    // Mac changed locally too; keep server -> its copy is backed up.
    std::fs::write(game_b.join("saves/World/level.dat"), b"mac-unsynced").unwrap();
    let Outcome::Pulled { version: 3, backup: Some(b) } =
        pull_world(&mac, &mut st_b, &wb, Some(Resolution::KeepServer)).await.unwrap()
    else {
        panic!("expected pull");
    };
    assert_eq!(level(&game_b), b"laptop-offline");
    assert_eq!(std::fs::read(b.join("level.dat")).unwrap(), b"mac-unsynced");

    // In sync now.
    assert!(matches!(pull_world(&mac, &mut st_b, &wb, None).await.unwrap(), Outcome::UpToDate { version: 3, .. }));
}

/// Up to version 0.1.2, the far view of Distant Horizons counted as a part
/// of the world.
#[tokio::test]
async fn the_update_from_0_1_2_causes_no_upload_and_no_question() {
    let srv = common::start(|_| {}).await;
    let laptop = SyncClient::new(&srv.url, &srv.tokens[0]).unwrap();
    let mac = SyncClient::new(&srv.url, &srv.tokens[1]).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let (game_a, game_b) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut st_a, mut st_b) = (SyncState::default(), SyncState::default());
    let id = world_id("Pack", "World");
    let wa = WorldRef { game_dir: &game_a, world: "World", id: id.clone(), progress: &|_, _| {} };
    let wb = WorldRef { game_dir: &game_b, world: "World", id: id.clone(), progress: &|_, _| {} };

    make_world(&game_a, b"laptop-1");
    let far = "data/DistantHorizons.sqlite";
    std::fs::create_dir_all(game_a.join("saves/World/data")).unwrap();
    std::fs::write(game_a.join("saves/World").join(far), "far").unwrap();
    for (file, secs) in [("level.dat", 1_700_000_000), (far, 1_700_000_001), ("region/r.0.0.mca", 1_700_000_002)] {
        let f = std::fs::File::options().write(true).open(game_a.join("saves/World").join(file)).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }
    laptop.lock(&id).await.unwrap();
    push_world(&laptop, &mut st_a, &wa, None).await.unwrap();
    // What version 0.1.2 would have recorded.
    let known = "35b74800bd116c417f903146a8f385e96d9de057".to_string();
    st_a.worlds.values_mut().next().unwrap().fingerprint = Some(known);
    assert_eq!(
        push_world(&laptop, &mut st_a, &wa, None).await.unwrap(),
        Outcome::UpToDate { version: 1, local_changed: false }
    );
    laptop.unlock(&id).await.unwrap();

    pull_world(&mac, &mut st_b, &wb, None).await.unwrap();
    std::fs::write(game_b.join("saves/World/level.dat"), b"mac-2").unwrap();
    mac.lock(&id).await.unwrap();
    push_world(&mac, &mut st_b, &wb, None).await.unwrap();
    assert!(matches!(pull_world(&laptop, &mut st_a, &wa, None).await.unwrap(), Outcome::Pulled { version: 2, .. }));
    assert_eq!(level(&game_a), b"mac-2");
}

#[tokio::test]
async fn worlds_move_to_a_new_server() {
    let (old, new) = (common::start(|_| {}).await, common::start(|_| {}).await);
    let tmp = tempfile::tempdir().unwrap();
    make_world(tmp.path(), b"one");
    let mut st = SyncState::default();
    let id = mcsync_core::world::world_id("Pack", "World");
    let w = WorldRef { game_dir: tmp.path(), world: "World", id: id.clone(), progress: &|_, _| {} };
    let c = SyncClient::new(&old.url, &old.tokens[0]).unwrap();
    c.lock(&id).await.unwrap();
    for version in 1..=3 {
        std::fs::write(tmp.path().join("saves/World/level.dat"), "x".repeat(version)).unwrap();
        push_world(&c, &mut st, &w, None).await.unwrap();
    }

    // Unchanged since the last push, but this server has never seen it.
    let c = SyncClient::new(&new.url, &new.tokens[0]).unwrap();
    c.lock(&id).await.unwrap();
    assert!(matches!(push_world(&c, &mut st, &w, None).await.unwrap(), Outcome::Pushed { version: 1, .. }));
    assert!(matches!(push_world(&c, &mut st, &w, None).await.unwrap(), Outcome::UpToDate { version: 1, .. }));
}

#[tokio::test]
async fn a_server_that_is_down_is_explained() {
    // What Cloudflare answers for a tunnel without a server behind it.
    let page = (axum::http::StatusCode::from_u16(530).unwrap(), "<!doctype html><title>Error 1033</title>");
    let router = axum::Router::new().fallback(move || async move { page });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let e = SyncClient::new(&url, "x").unwrap().list_worlds().await.unwrap_err();
    assert!(e.is_offline());
    assert_eq!(e.to_string(), "Your server can't be reached right now (error 530). Check that it is running.");
}

/// A world folder that doesn't compress.
fn big_world(game: &Path, bytes: usize) {
    use rand::RngCore;
    let dir = game.join("saves/World/region");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(game.join("saves/World/level.dat"), "level").unwrap();
    let mut data = vec![0; bytes];
    rand::thread_rng().fill_bytes(&mut data);
    std::fs::write(dir.join("r.0.0.mca"), data).unwrap();
}

#[tokio::test]
async fn big_worlds_get_through_a_proxy_with_limits() {
    const LIMIT: usize = 100_000;
    let srv = common::start(|_| {}).await;
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    std::fs::create_dir_all(&b).unwrap();
    big_world(&a, 1_000_000);
    let id = world_id("pack", "World");

    // Requests 5 to 8 go wrong in different ways, and so does the first
    // attempt to finish the upload.
    let finished = Arc::new(AtomicUsize::new(0));
    let tries = finished.clone();
    let proxy = common::Proxy::start(
        &srv.url,
        LIMIT,
        Arc::new(move |what, n| match n {
            _ if what.starts_with("PUT") && what.ends_with("/snapshot") => match tries.fetch_add(1, Ordering::Relaxed) {
                0 => common::Weather::Lost,
                1 => common::Weather::NoAnswer,
                _ => common::Weather::Fine,
            },
            5 => common::Weather::Lost,
            7 => common::Weather::Cut,
            9 => common::Weather::NoAnswer,
            _ => common::Weather::Fine,
        }),
    )
    .await;
    let client = |n: usize| {
        SyncClient::new(&proxy.url, &srv.tokens[n]).unwrap().with_parts(64 * 1024, Duration::from_millis(1))
    };
    let steps = Mutex::new(Vec::new());
    let progress = |done: u64, total: u64| steps.lock().unwrap().push(done * 100 / total);
    let w = WorldRef { game_dir: &a, world: "World", id: id.clone(), progress: &progress };
    let mut state = SyncState::default();
    client(0).lock(&id).await.unwrap();
    assert!(matches!(push_world(&client(0), &mut state, &w, None).await.unwrap(), Outcome::Pushed { version: 1, .. }));

    let seen = proxy.seen.lock().unwrap().clone();
    assert!(seen.iter().all(|(_, size)| *size <= LIMIT), "every request is small enough");
    let sent: usize = seen.iter().map(|(_, size)| size).sum();
    assert!((1_000_000..1_300_000).contains(&sent), "it goes on instead of starting over: {sent} bytes");
    assert_eq!(finished.load(Ordering::Relaxed), 2, "the lost answer did not lead to a second version");
    let steps = steps.lock().unwrap().clone();
    assert!(steps.len() > 10 && steps.last() == Some(&100), "{steps:?}");
    assert_eq!(std::fs::read_dir(srv.dir.path().join("uploads")).unwrap().count(), 0, "nothing is left over");

    // The other computer gets exactly that world.
    let w2 = WorldRef { game_dir: &b, world: "World", id: id.clone(), progress: &|_, _| {} };
    pull_world(&client(1), &mut SyncState::default(), &w2, None).await.unwrap();
    let region = "saves/World/region/r.0.0.mca";
    assert!(std::fs::read(a.join(region)).unwrap() == std::fs::read(b.join(region)).unwrap());

    // Nothing changed, so nothing is sent.
    assert!(matches!(push_world(&client(0), &mut state, &w, None).await.unwrap(), Outcome::UpToDate { .. }));
}

#[tokio::test]
async fn an_upload_gives_up_when_the_server_stays_away() {
    let srv = common::start(|_| {}).await;
    let tmp = tempfile::tempdir().unwrap();
    big_world(tmp.path(), 300_000);
    let id = world_id("pack", "World");
    let proxy = common::Proxy::start(
        &srv.url,
        usize::MAX,
        Arc::new(|what, n| if n > 6 && !what.ends_with("/lock") { common::Weather::Lost } else { common::Weather::Fine }),
    )
    .await;
    let client = SyncClient::new(&proxy.url, &srv.tokens[0]).unwrap().with_parts(64 * 1024, Duration::from_millis(1));
    client.lock(&id).await.unwrap();
    let w = WorldRef { game_dir: tmp.path(), world: "World", id: id.clone(), progress: &|_, _| {} };
    let mut state = SyncState::default();
    let e = push_world(&client, &mut state, &w, None).await.unwrap_err();
    assert!(e.to_string().starts_with("Your server can't be reached"), "{e}");
    assert!(state.worlds.is_empty());

    // Later it goes on where it stopped.
    let direct = SyncClient::new(&srv.url, &srv.tokens[0]).unwrap().with_parts(64 * 1024, Duration::from_millis(1));
    let first = Mutex::new(None);
    let progress = |done: u64, _: u64| {
        first.lock().unwrap().get_or_insert(done);
    };
    let w = WorldRef { progress: &progress, ..w };
    push_world(&direct, &mut state, &w, None).await.unwrap();
    assert!(first.lock().unwrap().unwrap() >= 64 * 1024, "{first:?}");
}
