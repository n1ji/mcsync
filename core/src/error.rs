// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Invalid(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("refusing to overwrite existing path {0}")]
    AlreadyExists(PathBuf),
    #[error("world conflict: server is at version {server}, local copy was based on {base:?}")]
    Conflict { server: u64, base: Option<u64> },
    #[error("in use on {holder}. Quit Minecraft there first; if that computer is off, try again in 2 minutes")]
    Locked { holder: String },
    #[error("{}", http_message(.0))]
    Http(#[from] reqwest::Error),
    #[error("The server doesn't know this computer. Paste a new pairing code in Settings.")]
    Unauthorized,
    /// A proxy (Cloudflare) answered because the server itself did not.
    #[error("Your server can't be reached right now (error {0}). Check that it is running.")]
    Unavailable(u16),
    #[error("the upload did not arrive in one piece; try again")]
    Incomplete,
    #[error("server returned {status}: {body}")]
    Server { status: u16, body: String },
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("git error: {0}")]
    Git(#[from] git2::Error),
    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("keychain error: {0}")]
    Keyring(#[from] keyring::Error),
}

impl Error {
    /// Worth another try in a moment.
    pub fn is_temporary(&self) -> bool {
        matches!(self, Error::Http(_) | Error::Unavailable(_))
    }

    /// The server can't be talked to at all; trying the next step is
    /// pointless.
    pub fn is_offline(&self) -> bool {
        matches!(self, Error::Http(_) | Error::Unauthorized | Error::Unavailable(_))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Attach a path to an io::Error.
pub trait IoContext<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T>;
}

impl<T> IoContext<T> for std::io::Result<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: path.into(),
            source,
        })
    }
}

fn http_message(e: &reqwest::Error) -> String {
    let host = e.url().and_then(|u| u.host_str()).unwrap_or("the server").to_string();
    if e.is_timeout() {
        format!("{host} took too long to answer")
    } else if e.is_connect() {
        format!("can't connect to {host}")
    } else if let Some(status) = e.status() {
        format!("{host} answered {status}")
    } else {
        format!("http error: {e}")
    }
}
