// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

#![allow(dead_code)]

pub mod computer;

use axum::extract::{Path as UrlPath, State};
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use mcsync_core::hashing::hash_bytes;
use mcsync_core::resolve::Resolver;
use mcsync_server::{app, generate_token, hash_token, Config, Db};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub struct TestServer {
    pub url: String,
    pub tokens: Vec<String>,
    pub dir: tempfile::TempDir,
}

/// Start a server on a random port with devices `laptop` and `mac`.
pub async fn start(tweak: impl FnOnce(&mut Config)) -> TestServer {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config { data_dir: dir.path().to_path_buf(), ..Config::default() };
    tweak(&mut cfg);
    let router = app(cfg).unwrap();
    let db = Db::open(&dir.path().join("mcsync.db")).unwrap();
    let mut tokens = Vec::new();
    for name in ["laptop", "mac"] {
        let t = generate_token();
        db.add_device(name, &hash_token(&t)).unwrap();
        tokens.push(t);
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
    });
    TestServer { url: format!("http://{addr}"), tokens, dir }
}

/// A small valid world archive (tar.zst) with the given level.dat content.
pub fn world_archive(dir: &Path, name: &str, level: &[u8]) -> std::path::PathBuf {
    let world = dir.join(format!("src-{name}"));
    std::fs::create_dir_all(&world).unwrap();
    std::fs::write(world.join("level.dat"), level).unwrap();
    let out = dir.join(format!("{name}.tar.zst"));
    mcsync_core::world::pack_world(&world, &out).unwrap();
    out
}

#[derive(Default)]
struct Shelf {
    /// file name -> (project, content)
    files: BTreeMap<String, (String, Vec<u8>)>,
    /// file name -> status to answer downloads with
    broken: BTreeMap<String, u16>,
}

/// Stand-in for Modrinth: looks files up by hash and serves downloads.
pub struct ModHost {
    url: String,
    shelf: Arc<Mutex<Shelf>>,
    lookups: Arc<AtomicUsize>,
}

type HostState = (Arc<Mutex<Shelf>>, Arc<AtomicUsize>);

impl ModHost {
    pub async fn start() -> Self {
        async fn lookup(State((shelf, lookups)): State<HostState>, Json(q): Json<Value>) -> Json<Value> {
            lookups.fetch_add(1, Ordering::Relaxed);
            let mut out = serde_json::Map::new();
            for (name, (project, data)) in &shelf.lock().unwrap().files {
                let h = hash_bytes(data).sha512;
                if q["hashes"].as_array().unwrap().contains(&json!(h)) {
                    let url = format!("https://cdn.modrinth.com/data/{name}");
                    let file = json!({ "url": url, "primary": true, "hashes": { "sha512": h } });
                    out.insert(h, json!({ "id": name, "project_id": project, "files": [file] }));
                }
            }
            Json(Value::Object(out))
        }
        async fn download(
            State((shelf, _)): State<HostState>,
            UrlPath(name): UrlPath<String>,
        ) -> Result<Vec<u8>, StatusCode> {
            let shelf = shelf.lock().unwrap();
            if let Some(status) = shelf.broken.get(&name) {
                return Err(StatusCode::from_u16(*status).unwrap());
            }
            shelf.files.get(&name).map(|(_, data)| data.clone()).ok_or(StatusCode::NOT_FOUND)
        }
        let (shelf, lookups) = (Arc::new(Mutex::new(Shelf::default())), Arc::new(AtomicUsize::new(0)));
        let router = Router::new()
            .route("/v2/version_files", post(lookup))
            .route("/v2/projects", get(|| async { "[]" }))
            .route("/data/{name}", get(download))
            .with_state((shelf.clone(), lookups.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        ModHost { url, shelf, lookups }
    }

    /// Host a file whose content is its name.
    pub fn publish(&self, project: &str, name: &str) {
        self.shelf.lock().unwrap().files.insert(name.into(), (project.into(), name.into()));
    }

    /// Answer downloads of `name` with an error, or with the file again.
    pub fn set_broken(&self, name: &str, status: Option<u16>) {
        let mut shelf = self.shelf.lock().unwrap();
        match status {
            Some(s) => shelf.broken.insert(name.into(), s),
            None => shelf.broken.remove(name),
        };
    }

    pub fn lookups(&self) -> usize {
        self.lookups.load(Ordering::Relaxed)
    }

    pub fn resolver(&self) -> Resolver {
        Resolver::with_endpoints(&self.url, "http://127.0.0.1:9", None).with_download_mirror(&self.url)
    }
}

/// What a [`Proxy`] does with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weather {
    Fine,
    /// The request never reaches the server.
    Lost,
    /// Only the first half of the body reaches the server.
    Cut,
    /// The server does it, but the answer gets lost.
    NoAnswer,
}

pub type Forecast = Arc<dyn Fn(&str, usize) -> Weather + Send + Sync>;

/// Stands in for Cloudflare: limits the size of requests and has bad
/// moments. The forecast gets `METHOD /path` and the number of the request.
pub struct Proxy {
    pub url: String,
    /// `METHOD /path` and body size of every request so far.
    pub seen: Arc<Mutex<Vec<(String, usize)>>>,
}

impl Proxy {
    pub async fn start(upstream: &str, max_body: usize, forecast: Forecast) -> Proxy {
        let seen: Arc<Mutex<Vec<(String, usize)>>> = Arc::default();
        let (log, upstream, http) = (seen.clone(), upstream.to_string(), reqwest::Client::new());
        let handler = move |req: axum::extract::Request| {
            let (log, upstream, http, forecast) = (log.clone(), upstream.clone(), http.clone(), forecast.clone());
            async move {
                let (parts, body) = req.into_parts();
                let mut body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let what = format!("{} {}", parts.method, parts.uri.path());
                let n = {
                    let mut log = log.lock().unwrap();
                    log.push((what.clone(), body.len()));
                    log.len()
                };
                let gateway_error = |code| (StatusCode::from_u16(code).unwrap(), "<html>cloudflare</html>").into_response();
                if body.len() > max_body {
                    return gateway_error(413);
                }
                let weather = forecast(&what, n);
                match weather {
                    Weather::Lost => return gateway_error(530),
                    Weather::Cut => body = body.slice(..body.len() / 2),
                    Weather::Fine | Weather::NoAnswer => {}
                }
                let mut out = http.request(parts.method, format!("{upstream}{}", parts.uri)).body(body);
                for (name, value) in parts.headers.iter().filter(|(n, _)| !["host", "content-length"].contains(&n.as_str())) {
                    out = out.header(name, value);
                }
                let resp = out.send().await.unwrap();
                let mut back = Response::builder().status(resp.status());
                for (name, value) in resp.headers().iter().filter(|(n, _)| *n != "transfer-encoding") {
                    back = back.header(name, value);
                }
                let data = resp.bytes().await.unwrap();
                match weather {
                    Weather::Cut | Weather::NoAnswer => gateway_error(502),
                    _ => back.body(Body::from(data)).unwrap(),
                }
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, Router::new().fallback(handler)).await });
        Proxy { url, seen }
    }
}
