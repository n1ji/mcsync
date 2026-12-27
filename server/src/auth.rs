// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Device tokens, pairing codes and the auth extractor.
//!
//! Tokens are 256-bit random values shown once at issue time. Only their
//! SHA-256 is stored; with that much entropy a fast hash is sufficient.
//!
//! Pairing codes are short enough to type (about 59 bits), work once and
//! expire. An admin creates one with `mcsync-server pair`; the app swaps it
//! for a device token at `POST /v1/pair`.

use crate::routes::ApiError;
use crate::AppState;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use base64::Engine;
use rand::{Rng, RngCore};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

const TOKEN_PREFIX: &str = "mcs_";
/// No 0/O, 1/I/L or U, so codes survive being read out or typed.
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTVWXYZ23456789";
const CODE_LEN: usize = 12;
pub const MAX_DEVICE_NAME: usize = 64;
/// Failed auth attempts allowed per client per window.
const MAX_FAILURES: u32 = 20;
const WINDOW_SECS: i64 = 300;

pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    format!("{TOKEN_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// A new pairing code, e.g. `7KQ2-M9XD-4TRC`.
pub fn generate_pairing_code() -> String {
    let mut rng = rand::rngs::OsRng;
    let mut out = String::with_capacity(CODE_LEN + 2);
    for i in 0..CODE_LEN {
        if i > 0 && i % 4 == 0 {
            out.push('-');
        }
        out.push(CODE_ALPHABET[rng.gen_range(0..CODE_ALPHABET.len())] as char);
    }
    out
}

/// Hash of a pairing code, ignoring case, dashes and spaces.
pub fn hash_pairing_code(code: &str) -> String {
    let plain: String = code.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_uppercase()).collect();
    hash_token(&format!("pair:{plain}"))
}

pub fn valid_device_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_DEVICE_NAME
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// Authenticated device.
pub struct Device {
    pub name: String,
}

#[derive(Default)]
pub struct FailureLimiter {
    inner: Mutex<HashMap<String, (i64, u32)>>,
}

impl FailureLimiter {
    pub(crate) fn blocked(&self, key: &str) -> bool {
        let now = crate::now();
        let map = self.inner.lock().expect("limiter lock");
        matches!(map.get(key), Some((start, n)) if now - start < WINDOW_SECS && *n >= MAX_FAILURES)
    }

    pub(crate) fn fail(&self, key: &str) {
        let now = crate::now();
        let mut map = self.inner.lock().expect("limiter lock");
        if map.len() > 10_000 {
            map.retain(|_, (start, _)| now - *start < WINDOW_SECS);
        }
        let e = map.entry(key.to_string()).or_insert((now, 0));
        if now - e.0 >= WINDOW_SECS {
            *e = (now, 0);
        }
        e.1 += 1;
    }
}

fn client_key(parts: &Parts, state: &AppState) -> String {
    if state.cfg.trust_cf_header {
        if let Some(ip) = parts.headers.get("cf-connecting-ip").and_then(|v| v.to_str().ok()) {
            return ip.to_string();
        }
    }
    parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip().to_string())
        .unwrap_or_else(|| "unknown".into())
}

/// Who to count failed attempts against.
pub struct ClientKey(pub String);

impl FromRequestParts<Arc<AppState>> for ClientKey {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<AppState>) -> Result<Self, Self::Rejection> {
        Ok(ClientKey(client_key(parts, state)))
    }
}

impl FromRequestParts<Arc<AppState>> for Device {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<AppState>) -> Result<Self, Self::Rejection> {
        let key = client_key(parts, state);
        // A valid token always gets through, so failures from a shared
        // address (everyone behind cloudflared) can't lock real devices out;
        // the limiter only throttles bad tokens.
        let too_many = || ApiError::new(axum::http::StatusCode::TOO_MANY_REQUESTS, "too_many_failures");
        let token = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|t| t.starts_with(TOKEN_PREFIX) && t.len() < 100);
        let Some(token) = token else {
            if state.limiter.blocked(&key) {
                return Err(too_many());
            }
            state.limiter.fail(&key);
            return Err(ApiError::unauthorized());
        };
        if state.limiter.blocked(&key) {
            // Skip the DB for blocked clients unless the token is valid.
            return match state.db.device_for_token(&hash_token(token)) {
                Ok(Some(name)) => Ok(Device { name }),
                Ok(None) => Err(too_many()),
                Err(e) => Err(ApiError::internal(e)),
            };
        }
        match state.db.device_for_token(&hash_token(token)) {
            Ok(Some(name)) => Ok(Device { name }),
            Ok(None) => {
                state.limiter.fail(&key);
                Err(ApiError::unauthorized())
            }
            Err(e) => Err(ApiError::internal(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_unique_and_hashed() {
        let a = generate_token();
        let b = generate_token();
        assert_ne!(a, b);
        assert!(a.starts_with(TOKEN_PREFIX));
        assert_eq!(hash_token(&a).len(), 64);
        assert_ne!(hash_token(&a), a);
    }

    #[test]
    fn pairing_codes_are_typable() {
        let c = generate_pairing_code();
        assert_eq!(c.len(), 14);
        assert_ne!(c, generate_pairing_code());
        assert!(c.split('-').all(|g| g.len() == 4 && g.bytes().all(|b| CODE_ALPHABET.contains(&b))));
        let sloppy = format!(" {} ", c.to_lowercase().replace('-', " "));
        assert_eq!(hash_pairing_code(&sloppy), hash_pairing_code(&c));
        assert_ne!(hash_pairing_code(&c), hash_token(&c));
    }

    #[test]
    fn device_names() {
        assert!(valid_device_name("DESKTOP-1.local"));
        for bad in ["", "a b", "a/b", "é", &"a".repeat(65)] {
            assert!(!valid_device_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn limiter_blocks_after_threshold() {
        let l = FailureLimiter::default();
        for _ in 0..MAX_FAILURES {
            assert!(!l.blocked("1.2.3.4"));
            l.fail("1.2.3.4");
        }
        assert!(l.blocked("1.2.3.4"));
        assert!(!l.blocked("5.6.7.8"));
    }
}
