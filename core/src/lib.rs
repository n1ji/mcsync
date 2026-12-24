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
pub mod process;
pub mod resolve;
pub mod scope;
pub mod state;
pub mod sync;
pub mod world;

pub use error::{Error, Result};
