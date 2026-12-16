//! Map data (JourneyMap / Xaero) storage: content-addressed blobs per map
//! plus a versioned manifest. There is no lock: clients merge locally and
//! commit on top of the revision they read; a stale base gets 409 and the
//! client merges again. The last N manifests are kept, and blobs nothing
//! refers to any more are removed.

use crate::auth::Device;
use crate::routes::{check_id, conflict, ApiError, ApiResult};
use crate::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

/// Largest single map file.
pub const MAX_BLOB: u64 = 64 * 1024 * 1024;
/// Largest blob batch upload or download.
pub const MAX_BATCH_BYTES: usize = 96 * 1024 * 1024;
const MAX_BATCH_ENTRIES: usize = 1024;
const MAX_QUERY_SHAS: usize = 8192;
const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
const MAX_FILES: usize = 200_000;
/// Unreferenced blobs younger than this survive GC (an upload may be about
/// to commit them).
const GC_GRACE_SECS: u64 = 3600;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MapFile {
    pub sha256: String,
    pub size: u64,
    pub mtime: i64,
}

pub type Manifest = BTreeMap<String, MapFile>;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/maps", get(list_maps))
        .route("/v1/maps/{id}", get(get_map))
        .route("/v1/maps/{id}/missing", post(missing).layer(DefaultBodyLimit::max(1024 * 1024)))
        .route("/v1/maps/{id}/fetch", post(fetch).layer(DefaultBodyLimit::max(1024 * 1024)))
        .route("/v1/maps/{id}/blobs", post(upload).layer(DefaultBodyLimit::max(MAX_BATCH_BYTES)))
        .route("/v1/maps/{id}/manifest", put(commit).layer(DefaultBodyLimit::max(MAX_MANIFEST_BYTES)))
}

pub fn valid_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn safe_component(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 || name == "." || name == ".." {
        return false;
    }
    if name.contains(['/', '\\', ':', '\0']) || name.chars().any(char::is_control) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
    !reserved
}

/// Same rule as the client: relative, `/`-separated, safe names only.
pub fn valid_map_path(rel: &str) -> bool {
    !rel.is_empty() && rel.len() <= 512 && rel.split('/').all(safe_component)
}

fn blob_dir(s: &AppState, id: &str) -> PathBuf {
    s.cfg.data_dir.join("maps").join(id).join("blobs")
}

fn blob_path(s: &AppState, id: &str, sha: &str) -> PathBuf {
    blob_dir(s, id).join(sha)
}

#[derive(Deserialize)]
struct Shas {
    shas: Vec<String>,
}

fn check_shas(shas: &[String], max: usize) -> ApiResult<()> {
    if shas.len() > max {
        return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_many"));
    }
    if !shas.iter().all(|s| valid_sha(s)) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_sha"));
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> ApiResult<T> {
    Ok(tokio::task::spawn_blocking(f).await.map_err(ApiError::internal)??)
}

async fn list_maps(State(s): State<Arc<AppState>>, _d: Device) -> ApiResult<Json<Value>> {
    let rows = blocking(move || s.db.list_maps()).await?;
    Ok(Json(serde_json::to_value(rows).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct RevQuery {
    revision: Option<u64>,
}

async fn get_map(
    State(s): State<Arc<AppState>>,
    _d: Device,
    Path(id): Path<String>,
    Query(q): Query<RevQuery>,
) -> ApiResult<Response> {
    check_id(&id)?;
    let id2 = id.clone();
    let Some((revision, manifest)) = blocking(move || s.db.map_manifest(&id2, q.revision)).await? else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"));
    };
    // The manifest is stored as validated JSON; splice it in without re-parsing.
    let body = format!(
        "{{\"id\":{},\"revision\":{revision},\"files\":{manifest}}}",
        serde_json::to_string(&id).map_err(ApiError::internal)?
    );
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

async fn missing(
    State(s): State<Arc<AppState>>,
    _d: Device,
    Path(id): Path<String>,
    Json(q): Json<Shas>,
) -> ApiResult<Json<Value>> {
    check_id(&id)?;
    check_shas(&q.shas, MAX_QUERY_SHAS)?;
    let missing = blocking(move || {
        Ok(q.shas.into_iter().filter(|sha| !blob_path(&s, &id, sha).is_file()).collect::<Vec<_>>())
    })
    .await?;
    Ok(Json(json!({ "missing": missing })))
}

async fn upload(State(s): State<Arc<AppState>>, _d: Device, Path(id): Path<String>, body: Bytes) -> ApiResult<Json<Value>> {
    check_id(&id)?;
    let stored = blocking(move || -> anyhow::Result<Result<usize, &'static str>> {
        let dir = blob_dir(&s, &id);
        std::fs::create_dir_all(&dir)?;
        let mut ar = tar::Archive::new(&body[..]);
        let mut n = 0usize;
        let Ok(entries) = ar.entries() else { return Ok(Err("bad_tar")) };
        for entry in entries {
            let Ok(mut entry) = entry else { return Ok(Err("bad_tar")) };
            n += 1;
            if n > MAX_BATCH_ENTRIES {
                return Ok(Err("too_many"));
            }
            if !entry.header().entry_type().is_file() || entry.size() > MAX_BLOB {
                return Ok(Err("bad_entry"));
            }
            let name = match entry.path() {
                Ok(p) => p.to_string_lossy().into_owned(),
                Err(_) => return Ok(Err("bad_entry")),
            };
            if !valid_sha(&name) {
                return Ok(Err("invalid_sha"));
            }
            let mut data = Vec::with_capacity(entry.size() as usize);
            if std::io::Read::read_to_end(&mut entry, &mut data).is_err() {
                return Ok(Err("bad_tar"));
            }
            if hex::encode(Sha256::digest(&data)) != name {
                return Ok(Err("hash_mismatch"));
            }
            let dst = dir.join(&name);
            if dst.is_file() {
                continue;
            }
            let tmp = s.cfg.data_dir.join("tmp").join(format!("{}.blob", crate::generate_token()));
            std::fs::write(&tmp, &data)?;
            std::fs::rename(&tmp, &dst)?;
        }
        Ok(Ok(n))
    })
    .await?;
    match stored {
        Ok(n) => Ok(Json(json!({ "stored": n }))),
        Err(e) => Err(ApiError::new(StatusCode::BAD_REQUEST, e)),
    }
}

async fn fetch(State(s): State<Arc<AppState>>, _d: Device, Path(id): Path<String>, Json(q): Json<Shas>) -> ApiResult<Response> {
    check_id(&id)?;
    check_shas(&q.shas, MAX_BATCH_ENTRIES)?;
    let out = blocking(move || -> anyhow::Result<Result<Vec<u8>, ApiError>> {
        let mut b = tar::Builder::new(Vec::new());
        let mut total = 0usize;
        for sha in q.shas.iter().collect::<BTreeSet<_>>() {
            let data = match std::fs::read(blob_path(&s, &id, sha)) {
                Ok(d) => d,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Err(ApiError::new(StatusCode::NOT_FOUND, "blob_not_found")))
                }
                Err(e) => return Err(e.into()),
            };
            total += data.len();
            if total > MAX_BATCH_BYTES {
                return Ok(Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "batch_too_large")));
            }
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            b.append_data(&mut h, sha, data.as_slice())?;
        }
        Ok(Ok(b.into_inner()?))
    })
    .await??;
    let mut resp = Body::from(out).into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-tar"));
    Ok(resp)
}

#[derive(Deserialize)]
struct CommitQuery {
    base_revision: u64,
}

async fn commit(
    State(s): State<Arc<AppState>>,
    d: Device,
    Path(id): Path<String>,
    Query(q): Query<CommitQuery>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    check_id(&id)?;
    let manifest: Manifest =
        serde_json::from_slice(&body).map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid_manifest"))?;
    if manifest.len() > MAX_FILES {
        return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_many_files"));
    }
    if !manifest.iter().all(|(p, f)| valid_map_path(p) && valid_sha(&f.sha256) && f.size <= MAX_BLOB) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_manifest"));
    }
    let result = blocking(move || -> anyhow::Result<Result<u64, ApiError>> {
        // One commit + GC at a time, so GC never sees a half-made revision.
        let _gate = s.maps_gate.lock().unwrap_or_else(|p| p.into_inner());
        for f in manifest.values() {
            match std::fs::metadata(blob_path(&s, &id, &f.sha256)) {
                Ok(m) if m.len() == f.size => {}
                _ => return Ok(Err(ApiError::new(StatusCode::CONFLICT, "missing_blobs"))),
            }
        }
        let size: u64 = manifest.values().map(|f| f.size).sum();
        let json = serde_json::to_string(&manifest)?;
        let rev = match s.db.commit_map(&id, &d.name, q.base_revision, &json, manifest.len() as u64, size, s.cfg.keep_snapshots)? {
            Ok(rev) => rev,
            Err(current) => return Ok(Err(conflict(current, q.base_revision))),
        };
        gc(&s, &id)?;
        Ok(Ok(rev))
    })
    .await??;
    Ok(Json(json!({ "revision": result })))
}

/// Remove blobs no kept revision refers to (after a grace period).
fn gc(s: &AppState, id: &str) -> anyhow::Result<()> {
    let mut keep = BTreeSet::new();
    for m in s.db.kept_map_manifests(id)? {
        let m: Manifest = serde_json::from_str(&m)?;
        keep.extend(m.into_values().map(|f| f.sha256));
    }
    let Ok(rd) = std::fs::read_dir(blob_dir(s, id)) else { return Ok(()) };
    let now = std::time::SystemTime::now();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if keep.contains(&name) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age.as_secs() >= GC_GRACE_SECS);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation() {
        assert!(valid_sha(&"a".repeat(64)));
        assert!(!valid_sha(&"A".repeat(64)));
        assert!(!valid_sha("../x"));
        assert!(valid_map_path("overworld/day/0,0.png"));
        for bad in ["", "../x", "a//b", "/x", "a\\b", "C:/x", "nul/x", "a/./b"] {
            assert!(!valid_map_path(bad), "{bad:?}");
        }
    }
}
