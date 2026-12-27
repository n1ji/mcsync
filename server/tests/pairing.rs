// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Pairing codes: one use, a time limit, and a device token in return.

mod common;

use mcsync_core::client::SyncClient;
use mcsync_core::pairing::PairingCode;
use mcsync_server::{generate_pairing_code, hash_pairing_code, Db};
use reqwest::StatusCode;
use serde_json::{json, Value};

fn new_code(srv: &common::TestServer, ttl_secs: i64) -> String {
    let code = generate_pairing_code();
    Db::open(&srv.dir.path().join("mcsync.db")).unwrap().add_pairing(&hash_pairing_code(&code), ttl_secs).unwrap();
    code
}

async fn post(srv: &common::TestServer, code: &str, device: &str) -> (StatusCode, Value) {
    let body = json!({ "code": code, "device": device });
    let r = reqwest::Client::new().post(format!("{}/v1/pair", srv.url)).json(&body).send().await.unwrap();
    (r.status(), r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_pasted_code_connects_one_computer() {
    let srv = common::start(|_| {}).await;
    let line = format!(" {}#{} \n", srv.url, new_code(&srv, 60).to_lowercase());
    let code = PairingCode::parse(&line).unwrap();
    let (paired, token) = code.redeem("gaming-pc").await.unwrap();
    assert_eq!((paired.server_url.as_str(), paired.device.as_str()), (srv.url.as_str(), "gaming-pc"));
    assert_eq!(SyncClient::new(&paired.server_url, &token).unwrap().whoami().await.unwrap(), "gaming-pc");

    // Used up.
    let e = code.redeem("someone-else").await.unwrap_err().to_string();
    assert!(e.contains("already used"), "{e}");
    // Neither the code nor the token is in the database.
    let db = std::fs::read(srv.dir.path().join("mcsync.db")).unwrap();
    let has = |needle: &str| db.windows(needle.len()).any(|w| w == needle.as_bytes());
    assert!(!has(&token));
}

#[tokio::test]
async fn two_computers_cannot_share_a_code() {
    let srv = common::start(|_| {}).await;
    let code = new_code(&srv, 60);
    let (a, b) = tokio::join!(post(&srv, &code, "a"), post(&srv, &code, "b"));
    let mut got = [a.0, b.0];
    got.sort();
    assert_eq!(got, [StatusCode::OK, StatusCode::UNAUTHORIZED]);
}

#[tokio::test]
async fn expired_and_wrong_codes_are_refused() {
    let srv = common::start(|_| {}).await;
    let (s, b) = post(&srv, &new_code(&srv, 0), "pc").await;
    assert_eq!((s, b["error"].as_str()), (StatusCode::UNAUTHORIZED, Some("invalid_code")));
    for bad in ["", "a b", "../x", &"x".repeat(65)] {
        assert_eq!(post(&srv, &new_code(&srv, 60), bad).await.0, StatusCode::BAD_REQUEST, "{bad:?}");
    }
    let mut last = StatusCode::OK;
    for _ in 0..25 {
        last = post(&srv, "AAAA-AAAA-AAAA", "pc").await.0;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    // A real code still gets through from the same address.
    assert_eq!(post(&srv, &new_code(&srv, 60), "pc").await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_new_computer_never_takes_over_a_name() {
    let srv = common::start(|_| {}).await;
    let device = |r: (StatusCode, Value)| r.1["device"].as_str().unwrap().to_string();
    assert_eq!(device(post(&srv, &new_code(&srv, 60), "laptop").await), "laptop-2");
    assert_eq!(device(post(&srv, &new_code(&srv, 60), "laptop").await), "laptop-3");
    let long = "x".repeat(64);
    assert_eq!(device(post(&srv, &new_code(&srv, 60), &long).await), long);
    assert_eq!(device(post(&srv, &new_code(&srv, 60), &long).await), format!("{}-2", "x".repeat(62)));
    // The existing laptop still works.
    assert_eq!(SyncClient::new(&srv.url, &srv.tokens[0]).unwrap().whoami().await.unwrap(), "laptop");
    // A revoked name is free again.
    Db::open(&srv.dir.path().join("mcsync.db")).unwrap().revoke_device("laptop-2").unwrap();
    assert_eq!(device(post(&srv, &new_code(&srv, 60), "laptop").await), "laptop-2");
}
