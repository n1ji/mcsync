// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

use crate::auth::{generate_token, hash_pairing_code, hash_token, valid_device_name, ClientKey, Device};
use crate::db::{CommitResult, LockResult};
use crate::filesets::valid_sha;
use crate::{valid_world_id, AppState};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tower_http::set_header::SetResponseHeaderLayer;

/// JSON request bodies are tiny; only snapshot uploads get a larger limit.
const SMALL_BODY_LIMIT: usize = 16 * 1024;
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
/// Largest part of a world upload. (Cloudflare's free plan allows 100 MB per
/// request.)
const MAX_PART_BYTES: u64 = 64 * 1024 * 1024;

pub struct ApiError {
    status: StatusCode,
    body: Value,
}

impl ApiError {
    pub fn new(status: StatusCode, error: &str) -> Self {
        ApiError { status, body: json!({ "error": error }) }
    }
    fn with(status: StatusCode, body: Value) -> Self {
        ApiError { status, body }
    }
    pub fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized")
    }
    pub fn internal(e: impl std::fmt::Display) -> Self {
        tracing::error!("internal error: {e}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal")
    }
    fn locked(holder: String) -> Self {
        Self::with(StatusCode::CONFLICT, json!({ "error": "locked", "holder": holder }))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError::internal(e)
    }
}

pub(crate) type ApiResult<T> = Result<T, ApiError>;

pub(crate) fn check_id(id: &str) -> ApiResult<()> {
    if valid_world_id(id) {
        Ok(())
    } else {
        Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_world_id"))
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    let upload_limit = usize::try_from(state.cfg.max_upload_bytes).unwrap_or(usize::MAX);
    let snapshot = Router::new()
        .route("/v1/worlds/{id}/snapshot", put(push_snapshot).get(pull_snapshot))
        .route("/v1/worlds/{id}/parts/{sha256}", put(push_part).get(get_parts))
        .layer(DefaultBodyLimit::max(upload_limit));
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/v1/pair", post(pair))
        .route("/v1/whoami", get(whoami))
        .route("/v1/worlds", get(list_worlds))
        .route("/v1/worlds/{id}", get(get_world))
        .route("/v1/worlds/{id}/lock", post(lock).delete(unlock))
        .route("/v1/worlds/{id}/heartbeat", post(lock))
        .layer(DefaultBodyLimit::max(SMALL_BODY_LIMIT))
        .merge(snapshot)
        .merge(crate::filesets::router::<crate::filesets::Maps>())
        .merge(crate::filesets::router::<crate::filesets::Packs>())
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(header::CACHE_CONTROL, HeaderValue::from_static("no-store")))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state)
}

#[derive(Deserialize)]
struct PairRequest {
    code: String,
    device: String,
}

/// Swap a pairing code for a device token. The only `/v1` route without a
/// token. Like valid tokens, a valid code always gets through, so junk
/// requests from a shared address can't block pairing; at about 59 bits a
/// code can't be guessed before it expires.
async fn pair(State(s): State<Arc<AppState>>, key: ClientKey, Json(req): Json<PairRequest>) -> ApiResult<Json<Value>> {
    if !valid_device_name(&req.device) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_device_name"));
    }
    let token = generate_token();
    match s.db.redeem_pairing(&hash_pairing_code(&req.code), &req.device, &hash_token(&token))? {
        Some(device) => {
            tracing::info!("paired device '{device}'");
            Ok(Json(json!({ "device": device, "token": token })))
        }
        None if s.limiter.blocked(&key.0) => Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_failures")),
        None => {
            s.limiter.fail(&key.0);
            Err(ApiError::new(StatusCode::UNAUTHORIZED, "invalid_code"))
        }
    }
}

async fn whoami(device: Device) -> Json<Value> {
    Json(json!({ "device": device.name }))
}

async fn list_worlds(State(s): State<Arc<AppState>>, _d: Device) -> ApiResult<Json<Value>> {
    Ok(Json(serde_json::to_value(s.db.list_worlds()?).map_err(ApiError::internal)?))
}

async fn get_world(State(s): State<Arc<AppState>>, _d: Device, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    check_id(&id)?;
    match s.db.world(&id)? {
        Some(w) => Ok(Json(serde_json::to_value(w).map_err(ApiError::internal)?)),
        None => Err(ApiError::new(StatusCode::NOT_FOUND, "not_found")),
    }
}

async fn lock(State(s): State<Arc<AppState>>, d: Device, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    check_id(&id)?;
    match s.db.lock(&id, &d.name, s.cfg.lock_ttl_secs)? {
        LockResult::Acquired(l) => Ok(Json(json!({ "device": l.device, "expires_at": l.expires_at }))),
        LockResult::HeldBy(holder) => Err(ApiError::locked(holder)),
    }
}

async fn unlock(State(s): State<Arc<AppState>>, d: Device, Path(id): Path<String>) -> ApiResult<StatusCode> {
    check_id(&id)?;
    match s.db.unlock(&id, &d.name)? {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(holder) => Err(ApiError::locked(holder)),
    }
}

#[derive(Deserialize)]
struct PushQuery {
    base_version: u64,
    #[serde(default)]
    force: bool,
    /// Take the archive with this hash, which arrived in parts. The request
    /// has no body then.
    sha256: Option<String>,
}

fn snapshot_path(s: &AppState, id: &str, version: u64) -> PathBuf {
    s.cfg.data_dir.join("snapshots").join(id).join(format!("{version}.tar.zst"))
}

/// Unfinished uploads of a world.
fn uploads_dir(s: &AppState, id: &str) -> PathBuf {
    s.cfg.data_dir.join("uploads").join(id)
}

fn require_lock(s: &AppState, id: &str, d: &Device) -> ApiResult<()> {
    let holder = s.db.lock_holder(id)?;
    if holder.as_deref() == Some(d.name.as_str()) {
        Ok(())
    } else {
        Err(lock_required(holder))
    }
}

/// Checks a request about an upload in parts and returns the file for it.
/// The name comes from the content, so requests that repeat a part write
/// the same bytes to the same place.
fn upload_path(s: &AppState, d: &Device, id: &str, sha256: &str) -> ApiResult<PathBuf> {
    check_id(id)?;
    if !valid_sha(sha256) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_sha"));
    }
    require_lock(s, id, d)?;
    Ok(uploads_dir(s, id).join(format!("{sha256}.part")))
}

async fn received(path: &std::path::Path) -> ApiResult<u64> {
    match tokio::fs::metadata(path).await {
        Ok(m) => Ok(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(ApiError::internal(e)),
    }
}

fn incomplete(have: u64) -> ApiError {
    ApiError::with(StatusCode::CONFLICT, json!({ "error": "incomplete", "have": have }))
}

/// How much of an upload has arrived.
async fn get_parts(
    State(s): State<Arc<AppState>>,
    d: Device,
    Path((id, sha256)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let path = upload_path(&s, &d, &id, &sha256)?;
    Ok(Json(json!({ "have": received(&path).await? })))
}

#[derive(Deserialize)]
struct PartQuery {
    offset: u64,
}

/// Receive the next part of a world. Whatever arrives before the connection
/// breaks counts; the client goes on from there.
async fn push_part(
    State(s): State<Arc<AppState>>,
    d: Device,
    Path((id, sha256)): Path<(String, String)>,
    Query(q): Query<PartQuery>,
    body: Body,
) -> ApiResult<Json<Value>> {
    let path = upload_path(&s, &d, &id, &sha256)?;
    let have = received(&path).await?;
    if q.offset > have {
        return Err(incomplete(have));
    }
    if q.offset == 0 {
        let data_dir = s.cfg.data_dir.clone();
        tokio::task::spawn_blocking(move || crate::drop_old_uploads(&data_dir)).await.map_err(ApiError::internal)?;
        tokio::fs::create_dir_all(uploads_dir(&s, &id)).await.map_err(ApiError::internal)?;
    }
    let max = s.cfg.max_upload_bytes.min(q.offset + MAX_PART_BYTES);
    let mut file = tokio::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .await
        .map_err(ApiError::internal)?;
    file.seek(std::io::SeekFrom::Start(q.offset)).await.map_err(ApiError::internal)?;
    let mut end = q.offset;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            tracing::debug!("upload stopped: {e}");
            ApiError::new(StatusCode::BAD_REQUEST, "aborted")
        })?;
        end += chunk.len() as u64;
        if end > max {
            return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large"));
        }
        file.write_all(&chunk).await.map_err(ApiError::internal)?;
    }
    file.flush().await.map_err(ApiError::internal)?;
    Ok(Json(json!({ "have": received(&path).await? })))
}

/// Check an archive that arrived in parts. Returns its size.
fn verify_upload(path: &std::path::Path, sha256: &str) -> ApiResult<u64> {
    use std::io::Read;
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(incomplete(0)),
        Err(e) => return Err(ApiError::internal(e)),
    };
    let mut head = Vec::new();
    (&mut file).take(4).read_to_end(&mut head).map_err(ApiError::internal)?;
    let mut hasher = Sha256::new();
    hasher.update(&head);
    let size = head.len() as u64 + std::io::copy(&mut file, &mut hasher).map_err(ApiError::internal)?;
    drop(file);
    if hex::encode(hasher.finalize()) != sha256 {
        std::fs::remove_file(path).map_err(ApiError::internal)?;
        return Err(incomplete(0));
    }
    if head != ZSTD_MAGIC {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "not_zstd"));
    }
    crate::sync_to_disk(path).map_err(ApiError::internal)?;
    Ok(size)
}

async fn push_snapshot(
    State(s): State<Arc<AppState>>,
    d: Device,
    Path(id): Path<String>,
    Query(q): Query<PushQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Json<Value>> {
    check_id(&id)?;
    let max = s.cfg.max_upload_bytes;
    if let Some(len) = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<u64>().ok()) {
        if len > max {
            return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large"));
        }
    }
    // Fail fast before reading a large body.
    require_lock(&s, &id, &d)?;
    let current = s.db.current_version(&id)?;
    if !q.force && q.base_version != current {
        return Err(conflict(current, q.base_version));
    }

    if let Some(sha256) = q.sha256.clone() {
        let path = upload_path(&s, &d, &id, &sha256)?;
        // Goes on even if the client is gone by now: hashing a big world
        // can take longer than a proxy waits, and the client asks again.
        return tokio::spawn(async move {
            let (path2, sha2) = (path.clone(), sha256.clone());
            let size = tokio::task::spawn_blocking(move || verify_upload(&path2, &sha2))
                .await
                .map_err(ApiError::internal)??;
            commit(s, d, id, q, path, size, sha256).await
        })
        .await
        .map_err(ApiError::internal)?;
    }

    // Stream to a temp file, counting bytes and hashing.
    let tmp_path = s.cfg.data_dir.join("tmp").join(format!("{}.part", crate::generate_token()));
    match receive(body, &tmp_path, max).await {
        Ok((size, sha256)) => {
            let res = commit(s, d, id, q, tmp_path.clone(), size, sha256).await;
            if res.is_err() {
                let _ = tokio::fs::remove_file(&tmp_path).await;
            }
            res
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            Err(e)
        }
    }
}

/// Make a received archive the next version of a world.
async fn commit(
    s: Arc<AppState>,
    d: Device,
    id: String,
    q: PushQuery,
    archive: PathBuf,
    size: u64,
    sha256: String,
) -> ApiResult<Json<Value>> {
    let dir = s.cfg.data_dir.join("snapshots").join(&id);
    tokio::fs::create_dir_all(&dir).await.map_err(ApiError::internal)?;
    let (s2, id2, sha2) = (s.clone(), id.clone(), sha256.clone());
    let res = tokio::task::spawn_blocking(move || {
        s2.db.commit_snapshot(&id2, &d.name, q.base_version, q.force, size, &sha2, s2.cfg.keep_snapshots, |v| {
            std::fs::rename(&archive, snapshot_path(&s2, &id2, v))
        })
    })
    .await
    .map_err(ApiError::internal)??;

    match res {
        CommitResult::Committed { version, pruned } => {
            for v in pruned {
                let _ = tokio::fs::remove_file(snapshot_path(&s, &id, v)).await;
            }
            // Other unfinished uploads are based on an older version.
            let _ = tokio::fs::remove_dir_all(uploads_dir(&s, &id)).await;
            Ok(Json(json!({ "version": version, "sha256": sha256 })))
        }
        CommitResult::Conflict { server_version } => Err(conflict(server_version, q.base_version)),
        CommitResult::NotLockHolder { holder } => Err(lock_required(holder)),
    }
}

fn lock_required(holder: Option<String>) -> ApiError {
    match holder {
        Some(h) => ApiError::locked(h),
        None => ApiError::new(StatusCode::CONFLICT, "lock_required"),
    }
}

pub(crate) fn conflict(server: u64, base: u64) -> ApiError {
    ApiError::with(
        StatusCode::CONFLICT,
        json!({ "error": "conflict", "server_version": server, "base_version": base }),
    )
}

async fn receive(body: Body, path: &std::path::Path, max: u64) -> ApiResult<(u64, String)> {
    let mut file = tokio::fs::File::create(path).await.map_err(ApiError::internal)?;
    let mut stream = body.into_data_stream();
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    let mut head: Vec<u8> = Vec::with_capacity(4);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            // Body limit hits surface as stream errors.
            tracing::debug!("upload stream error: {e}");
            ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large_or_aborted")
        })?;
        size += chunk.len() as u64;
        if size > max {
            return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large"));
        }
        if head.len() < 4 {
            head.extend(chunk.iter().take(4 - head.len()));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(ApiError::internal)?;
    }
    file.flush().await.map_err(ApiError::internal)?;
    if head != ZSTD_MAGIC {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "not_zstd"));
    }
    file.sync_all().await.map_err(ApiError::internal)?;
    Ok((size, hex::encode(hasher.finalize())))
}

#[derive(Deserialize)]
struct PullQuery {
    version: Option<u64>,
}

async fn pull_snapshot(
    State(s): State<Arc<AppState>>,
    _d: Device,
    Path(id): Path<String>,
    Query(q): Query<PullQuery>,
) -> ApiResult<Response> {
    check_id(&id)?;
    let Some((version, size, sha)) = s.db.snapshot_meta(&id, q.version)? else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let file = tokio::fs::File::open(snapshot_path(&s, &id, version)).await.map_err(ApiError::internal)?;
    let stream = tokio_util::io::ReaderStream::new(file);
    let mut resp = Body::from_stream(stream).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zstd"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    h.insert("x-world-version", HeaderValue::from(version));
    h.insert("x-sha256", HeaderValue::from_str(&sha).map_err(ApiError::internal)?);
    Ok(resp)
}
