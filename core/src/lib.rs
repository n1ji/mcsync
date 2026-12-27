// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! mcsync core: launcher adapters, pack manifests, mod resolution, and pack,
//! world and map (JourneyMap/Xaero) sync against the mcsync server, with an
//! optional git backup of the packs.

pub mod client;
pub mod config;
pub mod error;
pub mod files;
pub mod git;
pub mod hashing;
pub mod launcher;
pub mod manifest;
pub mod maps;
pub mod pack;
pub mod packsync;
pub mod pairing;
pub mod play;
pub mod process;
pub mod resolve;
pub mod scope;
pub mod state;
pub mod status;
pub mod sync;
pub mod world;

pub use error::{Error, Result};

/// Run slow file work off the async threads.
pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| Error::Invalid(e.to_string()))
}
