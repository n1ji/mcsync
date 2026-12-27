// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Connect this computer to a server with one pasted line:
//! `https://mcsync.example.com#7KQ2-M9XD-4TRC`.
//!
//! `mcsync-server pair` prints it. The part after `#` works once and
//! expires; it is swapped for a device token, which goes into the OS
//! keychain.

use crate::client::SyncClient;
use crate::config::{Secret, Settings};
use crate::error::{Error, Result};
use serde::Serialize;

const CODE_LEN: usize = 12;
/// Longest device name the server accepts.
const MAX_NAME: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCode {
    pub server_url: String,
    code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Paired {
    pub server_url: String,
    /// Name of this computer on the server.
    pub device: String,
}

impl PairingCode {
    /// Accepts what people paste: line breaks, quotes and lower case are fine.
    pub fn parse(text: &str) -> Result<Self> {
        let text: String = text.chars().filter(|c| !c.is_whitespace() && !"\"'`<>".contains(*c)).collect();
        let (url, code) = text.rsplit_once('#').ok_or_else(|| {
            Error::Invalid("That is not a pairing code. Copy the whole line that the server printed, from https:// to the end.".into())
        })?;
        let code: String = code.chars().filter(|c| *c != '-').map(|c| c.to_ascii_uppercase()).collect();
        if code.len() != CODE_LEN || !code.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error::Invalid(format!(
                "The pairing code is incomplete: {CODE_LEN} letters and digits belong after the #."
            )));
        }
        let server_url = if url.contains("://") { url.to_string() } else { format!("https://{url}") };
        // Checks the scheme (https, or http on this machine).
        SyncClient::new(&server_url, "")?;
        Ok(PairingCode { server_url: server_url.trim_end_matches('/').to_string(), code })
    }

    /// Use up the code. Returns the device token too; it is a secret.
    pub async fn redeem(&self, device: &str) -> Result<(Paired, String)> {
        let (device, token) = SyncClient::new(&self.server_url, "")?.redeem(&self.code, device).await?;
        Ok((Paired { server_url: self.server_url.clone(), device }, token))
    }
}

/// Pair this computer and remember the server.
pub async fn pair(text: &str) -> Result<Paired> {
    let code = PairingCode::parse(text)?;
    let mut settings = Settings::load()?;
    let (paired, token) = code.redeem(&device_name()).await?;
    Secret::DeviceToken.set(&token)?;
    settings.server_url = Some(paired.server_url.clone());
    settings.save()?;
    Ok(paired)
}

/// This computer's name, in the form the server accepts.
pub fn device_name() -> String {
    clean_name(&sysinfo::System::host_name().unwrap_or_default())
}

fn clean_name(host: &str) -> String {
    let host = host.strip_suffix(".local").unwrap_or(host);
    let mut out = String::new();
    for c in host.chars() {
        if c.is_ascii_alphanumeric() || "-_.".contains(c) {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(MAX_NAME);
    let out = out.trim_matches(['-', '.']).to_string();
    if out.is_empty() {
        "computer".into()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_what_people_paste() {
        let want = PairingCode { server_url: "https://mc.example.com".into(), code: "7KQ2M9XD4TRC".into() };
        for text in [
            "https://mc.example.com#7KQ2-M9XD-4TRC",
            "  https://mc.example.com/#7kq2-m9xd-4trc\n",
            "\"https://mc.example.com#7KQ2-\nM9XD-4TRC\"",
            "mc.example.com#7KQ2M9XD4TRC",
        ] {
            assert_eq!(PairingCode::parse(text).unwrap(), want, "{text:?}");
        }
        let local = PairingCode::parse("http://localhost:8080#7KQ2-M9XD-4TRC").unwrap();
        assert_eq!(local.server_url, "http://localhost:8080");
    }

    #[test]
    fn rejects_other_text() {
        for text in ["", "7KQ2-M9XD-4TRC", "https://mc.example.com#7KQ2", "http://mc.example.com#7KQ2-M9XD-4TRC", "https://#7KQ2-M9XD-4TRC"] {
            assert!(PairingCode::parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn device_names_fit_the_server() {
        assert_eq!(clean_name("DESKTOP-1AB"), "DESKTOP-1AB");
        assert_eq!(clean_name("Ünal's MacBook Pro.local"), "nal-s-MacBook-Pro");
        assert_eq!(clean_name("日本"), "computer");
        assert_eq!(clean_name(&"x".repeat(80)).len(), 64);
        assert!(!device_name().is_empty());
    }
}
