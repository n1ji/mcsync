// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! HTTP client for the mcsync server.

use crate::blocking;
use crate::error::{Error, IoContext, Result};
use crate::files::sha256_file;
use crate::resolve::{read_json, API_TIMEOUT, MAX_API_RESPONSE};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockInfo {
    pub device: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorldInfo {
    pub id: String,
    pub version: u64,
    pub size: u64,
    /// Hash of the current snapshot.
    #[serde(default)]
    pub sha256: Option<String>,
    pub updated_at: i64,
    pub updated_by: Option<String>,
    pub lock: Option<LockInfo>,
    #[serde(default)]
    pub versions: Vec<u64>,
}

/// One version of a world on the server.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Snapshot {
    pub version: u64,
    #[serde(default)]
    pub sha256: Option<String>,
}

/// Which versioned file set on the server: map data or packs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Store {
    Maps,
    Packs,
}

impl Store {
    fn segment(self) -> &'static str {
        match self {
            Store::Maps => "maps",
            Store::Packs => "packs",
        }
    }
}

/// One file of a synced map or pack.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub sha256: String,
    pub size: u64,
    /// Modification time, ms since the Unix epoch.
    pub mtime: i64,
}

/// Path (relative to the map or pack, `/`-separated) -> file.
pub type Tree = BTreeMap<String, FileEntry>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeState {
    pub id: String,
    pub revision: u64,
    pub files: Tree,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SetInfo {
    pub id: String,
    pub revision: u64,
    pub files: u64,
    pub size: u64,
    pub updated_at: i64,
    pub updated_by: Option<String>,
}

/// Largest file tree manifest the client accepts.
pub const MAX_TREE: u64 = 64 * 1024 * 1024;
/// Largest blob batch the client accepts.
pub const MAX_BATCH: u64 = 2 * crate::files::BATCH_BYTES + 16 * 1024 * 1024;

/// Largest world snapshot the client will download.
pub const MAX_WORLD_DOWNLOAD: u64 = 16 * 1024 * 1024 * 1024;

/// Bigger world archives are uploaded in parts of this size. Proxies limit
/// the size of a request (Cloudflare's free plan to 100 MB), and an upload
/// can go on where it stopped.
const PART_BYTES: u64 = 16 * 1024 * 1024;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);
/// Failures in a row before an upload is given up.
const MAX_RETRIES: u32 = 5;

/// Told how many bytes of how many have been transferred.
pub type Progress<'a> = &'a (dyn Fn(u64, u64) + Send + Sync);

#[derive(Clone)]
pub struct SyncClient {
    http: reqwest::Client,
    base: url::Url,
    token: String,
    part_bytes: u64,
    retry_delay: Duration,
}

impl SyncClient {
    pub fn new(server_url: &str, token: &str) -> Result<Self> {
        let mut base = url::Url::parse(server_url)
            .map_err(|e| Error::Invalid(format!("bad server url {server_url}: {e}")))?;
        let loopback = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if base.scheme() != "https" && !(base.scheme() == "http" && loopback) {
            return Err(Error::Invalid("server url must use https (http only for localhost)".into()));
        }
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        Ok(SyncClient {
            http: crate::resolve::http_client(),
            base,
            token: token.to_string(),
            part_bytes: PART_BYTES,
            retry_delay: Duration::from_secs(2),
        })
    }

    /// For tests: smaller parts and less waiting.
    pub fn with_parts(mut self, bytes: u64, retry_delay: Duration) -> Self {
        self.part_bytes = bytes;
        self.retry_delay = retry_delay;
        self
    }

    fn url(&self, path: &str) -> url::Url {
        self.base.join(path).expect("relative api path")
    }

    fn world_url(&self, id: &str, suffix: &str) -> url::Url {
        let mut u = self.url("v1/worlds/");
        u.path_segments_mut().expect("base url").pop_if_empty().push(id);
        if !suffix.is_empty() {
            u.path_segments_mut().expect("base url").push(suffix);
        }
        u
    }

    fn set_url(&self, store: Store, id: &str, suffix: &str) -> url::Url {
        let mut u = self.url(&format!("v1/{}/", store.segment()));
        u.path_segments_mut().expect("base url").pop_if_empty().push(id);
        if !suffix.is_empty() {
            u.path_segments_mut().expect("base url").push(suffix);
        }
        u
    }

    async fn check(resp: reqwest::Response) -> Result<reqwest::Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = crate::resolve::error_body(resp).await;
        #[derive(Deserialize)]
        struct ErrBody {
            error: String,
            holder: Option<String>,
            server_version: Option<u64>,
            base_version: Option<u64>,
        }
        if let Ok(e) = serde_json::from_str::<ErrBody>(&body) {
            match e.error.as_str() {
                "locked" => return Err(Error::Locked { holder: e.holder.unwrap_or_default() }),
                "conflict" => {
                    return Err(Error::Conflict { server: e.server_version.unwrap_or(0), base: e.base_version })
                }
                "unauthorized" => return Err(Error::Unauthorized),
                "incomplete" => return Err(Error::Incomplete),
                "invalid_code" => {
                    return Err(Error::Invalid(
                        "This pairing code is wrong, already used or expired. Make a new one on the server.".into(),
                    ))
                }
                "too_many_failures" => {
                    return Err(Error::Invalid("Too many failed attempts. Wait 5 minutes and try again.".into()))
                }
                _ => {}
            }
        } else if matches!(status.as_u16(), 502..=504 | 520..=530) {
            return Err(Error::Unavailable(status.as_u16()));
        }
        Err(Error::Server { status: status.as_u16(), body })
    }

    pub async fn health(&self) -> Result<()> {
        Self::check(self.http.get(self.url("health")).timeout(API_TIMEOUT).send().await?).await?;
        Ok(())
    }

    pub async fn whoami(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Me {
            device: String,
        }
        let resp = self.http.get(self.url("v1/whoami")).bearer_auth(&self.token).timeout(API_TIMEOUT).send().await?;
        Ok(read_json::<Me>(Self::check(resp).await?, MAX_API_RESPONSE).await?.device)
    }

    pub async fn list_worlds(&self) -> Result<Vec<WorldInfo>> {
        let resp = self.http.get(self.url("v1/worlds")).bearer_auth(&self.token).timeout(API_TIMEOUT).send().await?;
        read_json(Self::check(resp).await?, MAX_API_RESPONSE).await
    }

    /// World metadata, or None if the server has never seen it.
    pub async fn world(&self, id: &str) -> Result<Option<WorldInfo>> {
        let resp = self.http.get(self.world_url(id, "")).bearer_auth(&self.token).timeout(API_TIMEOUT).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(read_json(Self::check(resp).await?, MAX_API_RESPONSE).await?))
    }

    /// Take a world lock, or renew it (see [`crate::sync::Locks`]).
    pub async fn lock(&self, id: &str) -> Result<LockInfo> {
        let resp = self.http.post(self.world_url(id, "lock")).bearer_auth(&self.token).timeout(API_TIMEOUT).send().await?;
        read_json(Self::check(resp).await?, MAX_API_RESPONSE).await
    }

    pub async fn unlock(&self, id: &str) -> Result<()> {
        let resp = self.http.delete(self.world_url(id, "lock")).bearer_auth(&self.token).timeout(API_TIMEOUT).send().await?;
        Self::check(resp).await?;
        Ok(())
    }

    /// Every map or pack on the server.
    pub async fn list_sets(&self, store: Store) -> Result<Vec<SetInfo>> {
        let url = self.url(&format!("v1/{}", store.segment()));
        let resp = self.http.get(url).bearer_auth(&self.token).timeout(API_TIMEOUT).send().await?;
        read_json(Self::check(resp).await?, MAX_API_RESPONSE).await
    }

    /// Current file tree of a map or pack, or None if the server has never
    /// seen it.
    pub async fn tree(&self, store: Store, id: &str) -> Result<Option<TreeState>> {
        let resp =
            self.http.get(self.set_url(store, id, "")).bearer_auth(&self.token).timeout(API_TIMEOUT).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(read_json(Self::check(resp).await?, MAX_TREE).await?))
    }

    /// Which of these blobs the server does not have.
    pub async fn missing(&self, store: Store, id: &str, shas: &[String]) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Missing {
            missing: Vec<String>,
        }
        let resp = self
            .http
            .post(self.set_url(store, id, "missing"))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "shas": shas }))
            .timeout(API_TIMEOUT)
            .send()
            .await?;
        Ok(read_json::<Missing>(Self::check(resp).await?, MAX_API_RESPONSE).await?.missing)
    }

    /// Upload a blob batch (see [`crate::files::blob_tar`]).
    pub async fn upload(&self, store: Store, id: &str, tar: Vec<u8>) -> Result<()> {
        let resp = self
            .http
            .post(self.set_url(store, id, "blobs"))
            .bearer_auth(&self.token)
            .header(reqwest::header::CONTENT_TYPE, "application/x-tar")
            .body(tar)
            .send()
            .await?;
        Self::check(resp).await?;
        Ok(())
    }

    /// Download a blob batch as a tar.
    pub async fn fetch(&self, store: Store, id: &str, shas: &[String]) -> Result<Vec<u8>> {
        let resp = self
            .http
            .post(self.set_url(store, id, "fetch"))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "shas": shas }))
            .send()
            .await?;
        crate::resolve::read_limited(Self::check(resp).await?, MAX_BATCH).await
    }

    /// Commit a new file tree on top of `base` (optimistic concurrency).
    pub async fn commit(&self, store: Store, id: &str, base: u64, files: &Tree) -> Result<u64> {
        #[derive(Deserialize)]
        struct Rev {
            revision: u64,
        }
        let mut url = self.set_url(store, id, "manifest");
        url.query_pairs_mut().append_pair("base_revision", &base.to_string());
        let resp = self.http.put(url).bearer_auth(&self.token).json(files).send().await?;
        Ok(read_json::<Rev>(Self::check(resp).await?, MAX_API_RESPONSE).await?.revision)
    }

    /// Swap a pairing code for a device token (see [`crate::pairing`]).
    pub(crate) async fn redeem(&self, code: &str, device: &str) -> Result<(String, String)> {
        #[derive(Deserialize)]
        struct Paired {
            device: String,
            token: String,
        }
        let resp = self
            .http
            .post(self.url("v1/pair"))
            .json(&serde_json::json!({ "code": code, "device": device }))
            .timeout(API_TIMEOUT)
            .send()
            .await?;
        let p: Paired = read_json(Self::check(resp).await?, MAX_API_RESPONSE).await?;
        Ok((p.device, p.token))
    }

    /// Upload a snapshot. `base` is the version the local copy came from;
    /// `force` overwrites a newer server version (the server keeps history).
    /// Survives short interruptions.
    pub async fn push(
        &self,
        id: &str,
        archive: &Path,
        base: Option<u64>,
        force: bool,
        progress: Progress<'_>,
    ) -> Result<Snapshot> {
        let path = archive.to_path_buf();
        let (len, sha256) =
            blocking(move || Ok::<_, Error>((std::fs::metadata(&path).at(&path)?.len(), sha256_file(&path)?))).await??;
        let up = Upload { id, archive, base, force, len, sha256 };
        let mut failures = 0;
        let mut restarted = false;
        let mut have = None;
        loop {
            let e = match self.push_step(&up, &mut have, progress).await {
                Ok(Some(snapshot)) => return Ok(snapshot),
                Ok(None) => {
                    failures = 0;
                    continue;
                }
                Err(e) => e,
            };
            // The server may have saved it although the answer got lost.
            if e.is_temporary() || failures > 0 {
                if let Ok(Some(w)) = self.world(id).await {
                    if w.sha256.as_ref() == Some(&up.sha256) {
                        return Ok(Snapshot { version: w.version, sha256: w.sha256 });
                    }
                }
            }
            let again = match e {
                Error::Incomplete => !std::mem::replace(&mut restarted, true),
                _ => e.is_temporary() && failures < MAX_RETRIES,
            };
            if !again {
                return Err(e);
            }
            tracing::warn!("upload of {id} was interrupted: {e}");
            failures += 1;
            have = None;
            tokio::time::sleep(self.retry_delay * failures).await;
        }
    }

    /// Send the next part, or finish the upload.
    async fn push_step(&self, up: &Upload<'_>, have: &mut Option<u64>, progress: Progress<'_>) -> Result<Option<Snapshot>> {
        #[derive(Deserialize)]
        struct Received {
            have: u64,
        }
        let in_parts = up.len > self.part_bytes;
        if in_parts {
            let mut url = self.world_url(up.id, "parts");
            url.path_segments_mut().expect("base url").push(&up.sha256);
            let at = match *have {
                Some(n) => n,
                None => {
                    let resp = self.http.get(url.clone()).bearer_auth(&self.token).timeout(API_TIMEOUT).send().await?;
                    read_json::<Received>(Self::check(resp).await?, MAX_API_RESPONSE).await?.have
                }
            };
            progress(at.min(up.len), up.len);
            if at < up.len {
                let part = read_part(up.archive, at, self.part_bytes.min(up.len - at)).await?;
                url.query_pairs_mut().append_pair("offset", &at.to_string());
                let resp =
                    self.http.put(url).bearer_auth(&self.token).timeout(TRANSFER_TIMEOUT).body(part).send().await?;
                *have = Some(read_json::<Received>(Self::check(resp).await?, MAX_API_RESPONSE).await?.have);
                return Ok(None);
            }
        }
        let mut url = self.world_url(up.id, "snapshot");
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("base_version", &up.base.unwrap_or(0).to_string());
            if up.force {
                q.append_pair("force", "true");
            }
            if in_parts {
                q.append_pair("sha256", &up.sha256);
            }
        }
        let body = if in_parts { Vec::new() } else { read_part(up.archive, 0, up.len).await? };
        let resp = self
            .http
            .put(url)
            .bearer_auth(&self.token)
            .header(reqwest::header::CONTENT_TYPE, "application/zstd")
            .timeout(TRANSFER_TIMEOUT)
            .body(body)
            .send()
            .await?;
        read_json(Self::check(resp).await?, MAX_API_RESPONSE).await.map(Some)
    }

    /// Download a snapshot (latest if `version` is None) to `out`.
    pub async fn pull(&self, id: &str, version: Option<u64>, out: &Path, progress: Progress<'_>) -> Result<Snapshot> {
        let mut url = self.world_url(id, "snapshot");
        if let Some(v) = version {
            url.query_pairs_mut().append_pair("version", &v.to_string());
        }
        let resp = Self::check(self.http.get(url).bearer_auth(&self.token).send().await?).await?;
        let header = |name: &str| resp.headers().get(name).and_then(|h| h.to_str().ok()).map(str::to_string);
        let version: u64 = header("x-world-version")
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| Error::Invalid("server did not send x-world-version".into()))?;
        let sha256 = header("x-sha256");
        let declared = resp.content_length().unwrap_or(MAX_WORLD_DOWNLOAD);
        if declared > MAX_WORLD_DOWNLOAD {
            return Err(Error::Invalid(format!("world snapshot larger than {MAX_WORLD_DOWNLOAD} bytes")));
        }
        let mut f = tokio::fs::File::create(out).await.at(out)?;
        let mut stream = resp.bytes_stream();
        let mut hasher = sha2::Sha256::new();
        let mut written: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            written += chunk.len() as u64;
            if written > declared {
                return Err(Error::Invalid("world snapshot exceeded its declared size".into()));
            }
            hasher.update(&chunk);
            f.write_all(&chunk).await.at(out)?;
            progress(written, declared);
        }
        f.flush().await.at(out)?;
        if sha256.as_ref().is_some_and(|want| *want != hex::encode(hasher.finalize())) {
            return Err(Error::Invalid("the world arrived damaged; try again".into()));
        }
        Ok(Snapshot { version, sha256 })
    }
}

/// A world archive on its way to the server.
struct Upload<'a> {
    id: &'a str,
    archive: &'a Path,
    base: Option<u64>,
    force: bool,
    len: u64,
    sha256: String,
}

async fn read_part(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>> {
    let mut file = tokio::fs::File::open(path).await.at(path)?;
    file.seek(std::io::SeekFrom::Start(offset)).await.at(path)?;
    let mut data = vec![0; len as usize];
    file.read_exact(&mut data).await.at(path)?;
    Ok(data)
}
