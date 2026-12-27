// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Map sync: two devices merging JourneyMap / Xaero data through a real
//! server, and the HTTP-level checks on the map endpoints.

mod common;

use mcsync_core::client::{FileEntry, SyncClient, Tree};
use mcsync_core::files::{blob_tar, read_blob_tar, sha256_hex};
use mcsync_core::maps::{list_map_items, sync_map, MapItem, MapPaths, MapSettings};
use reqwest::StatusCode;
use serde_json::{json, Value};
use std::path::Path;

const M: &str = "pack__jm-mp-server-1a2b3c4d";

fn write(path: &Path, data: &[u8], mtime_ms: u64) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
    let f = std::fs::File::options().write(true).open(path).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(mtime_ms)).unwrap();
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

fn waypoints(entries: &[(&str, &str, i64, i64)]) -> Vec<u8> {
    let mut wps = serde_json::Map::new();
    for (id, name, x, z) in entries {
        wps.insert(id.to_string(), json!({ "name": name, "x": x, "y": 64, "z": z }));
    }
    serde_json::to_vec(&json!({ "waypoints": wps })).unwrap()
}

fn jm_item(game: &Path) -> MapItem {
    let items = list_map_items(game, &MapSettings::default());
    assert_eq!(items.len(), 1, "{items:?}");
    items.into_iter().next().unwrap()
}

#[tokio::test]
async fn two_devices_merge_tiles_and_waypoints() {
    let srv = common::start(|_| {}).await;
    let pc = SyncClient::new(&srv.url, &srv.tokens[0]).unwrap();
    let mac = SyncClient::new(&srv.url, &srv.tokens[1]).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    // A multiplayer server: there is no local save, only map data.
    let rel = "journeymap/data/mp/My~Server";
    let (a, b) = (tmp.path().join("a").join(rel), tmp.path().join("b").join(rel));
    let (data_a, data_b) = (tmp.path().join("data-a"), tmp.path().join("data-b"));

    // PC explored the spawn area and the east; Mac re-rendered spawn later
    // and explored the west.
    write(&a.join("overworld/day/0,0.png"), b"spawn-old", 1_000_000);
    write(&a.join("overworld/day/1,0.png"), b"east", 1_000_000);
    write(&a.join("waypoints/WaypointData.dat"), &waypoints(&[("g1", "Home", 0, 0), ("g2", "Mine", 300, 20)]), 1_000_000);
    write(&b.join("overworld/day/0,0.png"), b"spawn-new", 2_000_000);
    write(&b.join("overworld/day/-1,0.png"), b"west", 2_000_000);
    write(&b.join("waypoints/WaypointData.dat"), &waypoints(&[("g9", "Home", 0, 0), ("g3", "Village", -500, 40)]), 2_000_000);
    write(&b.join("overworld/day/cache/x.bin"), b"never synced", 2_000_000);

    let ia = jm_item(&tmp.path().join("a"));
    let ib = jm_item(&tmp.path().join("b"));
    let id = ia.id("Pack");
    assert_eq!(id, ib.id("Pack"));
    let (pa, pb) = (MapPaths::under(&data_a, &id), MapPaths::under(&data_b, &id));

    let r = sync_map(&pc, &ia, &id, &pa).await.unwrap();
    assert_eq!((r.revision, r.uploaded, r.downloaded), (1, 3, 0));

    let r = sync_map(&mac, &ib, &id, &pb).await.unwrap();
    assert_eq!(r.revision, 2);
    assert_eq!(r.downloaded, 1); // east
    assert_eq!(r.merged, 1);
    assert!(r.unmerged.is_empty());
    assert_eq!(r.backups.len(), 1, "waypoints were backed up before merging");
    assert_eq!(read(&b.join("overworld/day/1,0.png")), b"east");
    assert_eq!(read(&b.join("overworld/day/0,0.png")), b"spawn-new");

    let r = sync_map(&pc, &ia, &id, &pa).await.unwrap();
    assert_eq!(r.revision, 2, "nothing new to upload");
    // spawn-new and west downloaded; waypoints merged (result equals the server's).
    assert_eq!((r.downloaded, r.merged), (2, 1));
    assert_eq!(r.backups.len(), 1, "old spawn tile + waypoints backed up");
    assert_eq!(read(&a.join("overworld/day/0,0.png")), b"spawn-new");
    assert_eq!(read(&a.join("overworld/day/-1,0.png")), b"west");
    assert!(!a.join("overworld/day/cache/x.bin").exists());

    // Both sides now hold the same merged waypoints: Home once, plus Mine and Village.
    assert_eq!(read(&a.join("waypoints/WaypointData.dat")), read(&b.join("waypoints/WaypointData.dat")));
    let v: Value = serde_json::from_slice(&read(&a.join("waypoints/WaypointData.dat"))).unwrap();
    let mut names: Vec<&str> = v["waypoints"].as_object().unwrap().values().map(|w| w["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["Home", "Mine", "Village"]);

    // Steady state: no transfers, no new revision, no backups.
    for (c, i, p) in [(&pc, &ia, &pa), (&mac, &ib, &pb)] {
        let r = sync_map(c, i, &id, p).await.unwrap();
        assert_eq!((r.revision, r.downloaded, r.uploaded, r.merged, r.backups.len()), (2, 0, 0, 0, 0));
    }
}

#[tokio::test]
async fn concurrent_syncs_both_land() {
    let srv = common::start(|_| {}).await;
    let pc = SyncClient::new(&srv.url, &srv.tokens[0]).unwrap();
    let mac = SyncClient::new(&srv.url, &srv.tokens[1]).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let rel = "xaero/minimap/Multiplayer_mc.example.com";
    let (ga, gb) = (tmp.path().join("a"), tmp.path().join("b"));
    write(&ga.join(rel).join("mw$default_1.txt"), b"waypoint:Home:H:0:64:0:0:false:0:gui.xaero_default:false:0:0:false\n", 1_000);
    write(&gb.join(rel).join("mw$default_1.txt"), b"waypoint:Farm:F:9:64:9:0:false:0:gui.xaero_default:false:0:0:false\n", 2_000);
    let (ia, ib) = (list_map_items(&ga, &MapSettings::default()).remove(0), list_map_items(&gb, &MapSettings::default()).remove(0));
    let id = ia.id("p");
    let (pa, pb) = (MapPaths::under(&tmp.path().join("da"), &id), MapPaths::under(&tmp.path().join("db"), &id));
    let (ra, rb) = tokio::join!(sync_map(&pc, &ia, &id, &pa), sync_map(&mac, &ib, &id, &pb));
    ra.unwrap();
    rb.unwrap();
    // Whoever committed first is missing the other's waypoint until it syncs again.
    sync_map(&pc, &ia, &id, &pa).await.unwrap();
    sync_map(&mac, &ib, &id, &pb).await.unwrap();
    for g in [&ga, &gb] {
        let text = String::from_utf8(read(&g.join(rel).join("mw$default_1.txt"))).unwrap();
        assert!(text.contains("waypoint:Home:") && text.contains("waypoint:Farm:"), "{text}");
    }
}

struct Api {
    http: reqwest::Client,
    url: String,
    tok: String,
}

impl Api {
    async fn upload(&self, id: &str, tar: Vec<u8>) -> reqwest::Response {
        self.http.post(format!("{}/v1/maps/{id}/blobs", self.url)).bearer_auth(&self.tok).body(tar).send().await.unwrap()
    }
    async fn commit(&self, id: &str, base: u64, body: &Value) -> reqwest::Response {
        self.http
            .put(format!("{}/v1/maps/{id}/manifest?base_revision={base}", self.url))
            .bearer_auth(&self.tok)
            .json(body)
            .send()
            .await
            .unwrap()
    }
    async fn post(&self, path: &str, body: &Value) -> reqwest::Response {
        self.http.post(format!("{}{path}", self.url)).bearer_auth(&self.tok).json(body).send().await.unwrap()
    }
}

async fn err(resp: reqwest::Response) -> (StatusCode, String) {
    let s = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    (s, v["error"].as_str().unwrap_or_default().to_string())
}

fn manifest(path: &str, data: &[u8]) -> Value {
    let mut m = Tree::new();
    m.insert(path.into(), FileEntry { sha256: sha256_hex(data), size: data.len() as u64, mtime: 1 });
    serde_json::to_value(m).unwrap()
}

#[tokio::test]
async fn map_api_checks() {
    let srv = common::start(|c| c.keep_snapshots = 2).await;
    let api = Api { http: reqwest::Client::new(), url: srv.url.clone(), tok: srv.tokens[0].clone() };
    let tile = b"tile".to_vec();
    let sha = sha256_hex(&tile);

    // Auth is required on every map route.
    let r = reqwest::Client::new().get(format!("{}/v1/maps/{M}", srv.url)).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    // Bad ids are rejected before touching the disk.
    for bad in ["..", "a..b", "Pack", ".x"] {
        let r = api.upload(bad, blob_tar(&[(sha.clone(), tile.clone())]).unwrap()).await;
        assert!(matches!(r.status(), StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND), "{bad}: {}", r.status());
    }
    assert!(!srv.dir.path().join("maps/..").join("blobs").exists());

    // A blob whose name doesn't match its content is refused.
    let (s, e) = err(api.upload(M, blob_tar(&[("0".repeat(64), tile.clone())]).unwrap()).await).await;
    assert_eq!((s, e.as_str()), (StatusCode::BAD_REQUEST, "hash_mismatch"));

    // One bad file: nothing of the batch is stored, and nothing is left behind.
    let batch = blob_tar(&[(sha.clone(), tile.clone()), ("0".repeat(64), tile.clone())]).unwrap();
    assert_eq!(err(api.upload(M, batch).await).await.1, "hash_mismatch");
    assert_eq!(std::fs::read_dir(srv.dir.path().join("tmp")).unwrap().count(), 0);

    // Committing before the blob exists: missing_blobs.
    let (s, e) = err(api.commit(M, 0, &manifest("overworld/day/0,0.png", &tile)).await).await;
    assert_eq!((s, e.as_str()), (StatusCode::CONFLICT, "missing_blobs"));

    let r = api.post(&format!("/v1/maps/{M}/missing"), &json!({ "shas": [sha] })).await;
    assert_eq!(r.json::<Value>().await.unwrap()["missing"], json!([sha]));
    assert!(api.upload(M, blob_tar(&[(sha.clone(), tile.clone())]).unwrap()).await.status().is_success());
    let r = api.post(&format!("/v1/maps/{M}/missing"), &json!({ "shas": [sha] })).await;
    assert_eq!(r.json::<Value>().await.unwrap()["missing"], json!([]));

    // Paths that could escape the map folder are refused.
    for bad in ["../x.png", "/etc/passwd", "a\\..\\b", "C:/x", "a//b", "nul.png"] {
        let (s, e) = err(api.commit(M, 0, &manifest(bad, &tile)).await).await;
        assert_eq!((s, e.as_str()), (StatusCode::BAD_REQUEST, "invalid_manifest"), "{bad}");
    }
    // Unknown fields and bad hashes too.
    let (s, _) = err(api.commit(M, 0, &json!({ "a.png": { "sha256": sha, "size": 4, "mtime": 1, "x": 1 } })).await).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = err(api.commit(M, 0, &json!({ "a.png": { "sha256": "../../x", "size": 4, "mtime": 1 } })).await).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Optimistic concurrency.
    let ok = api.commit(M, 0, &manifest("overworld/day/0,0.png", &tile)).await;
    assert_eq!(ok.json::<Value>().await.unwrap()["revision"], 1);
    let r = api.commit(M, 0, &manifest("overworld/day/0,0.png", &tile)).await;
    let body: Value = r.json().await.unwrap();
    assert_eq!((body["error"].as_str(), body["server_version"].as_u64()), (Some("conflict"), Some(1)));

    // Fetch: known blob comes back as a tar; unknown -> 404; bad sha -> 400.
    let r = api.post(&format!("/v1/maps/{M}/fetch"), &json!({ "shas": [sha] })).await;
    let blobs = read_blob_tar(&r.bytes().await.unwrap()).unwrap();
    assert_eq!(blobs[&sha], tile);
    let (s, _) = err(api.post(&format!("/v1/maps/{M}/fetch"), &json!({ "shas": ["f".repeat(64)] })).await).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = err(api.post(&format!("/v1/maps/{M}/fetch"), &json!({ "shas": ["../mcsync.db"] })).await).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // History: only the last `keep` revisions stay readable.
    for base in 1..4 {
        api.commit(M, base, &manifest(&format!("t{base}.png"), &tile)).await.error_for_status().unwrap();
    }
    let get = |q: &str| api.http.get(format!("{}/v1/maps/{M}{q}", srv.url)).bearer_auth(&api.tok).send();
    assert_eq!(get("").await.unwrap().json::<Value>().await.unwrap()["revision"], 4);
    assert_eq!(get("?revision=3").await.unwrap().status(), StatusCode::OK);
    assert_eq!(get("?revision=2").await.unwrap().status(), StatusCode::NOT_FOUND);
    let list: Value = api.http.get(format!("{}/v1/maps", srv.url)).bearer_auth(&api.tok).send().await.unwrap().json().await.unwrap();
    assert_eq!(list[0]["id"], M);
    assert_eq!(list[0]["files"], 1);
}

#[tokio::test]
async fn oversized_batches_are_refused() {
    let srv = common::start(|_| {}).await;
    let api = Api { http: reqwest::Client::new(), url: srv.url.clone(), tok: srv.tokens[0].clone() };
    let too_many: Vec<String> = (0..9000).map(|i| format!("{:064x}", i)).collect();
    let (s, _) = err(api.post(&format!("/v1/maps/{M}/missing"), &json!({ "shas": too_many })).await).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    let body = vec![0u8; 100 * 1024 * 1024];
    let r = api.http.post(format!("{}/v1/maps/{M}/blobs", srv.url)).bearer_auth(&api.tok).body(body).send().await;
    assert!(r.map(|r| r.status() == StatusCode::PAYLOAD_TOO_LARGE).unwrap_or(true));
}
