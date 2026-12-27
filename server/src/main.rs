// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

use anyhow::Result;
use clap::{Parser, Subcommand};
use mcsync_server::{
    app, generate_pairing_code, generate_token, hash_pairing_code, hash_token, valid_device_name, Config, Db,
};
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "mcsync-server", version, about = "mcsync server: packs, worlds and maps")]
struct Cli {
    /// Data directory (snapshots + database)
    #[arg(long, env = "MCSYNC_DATA", default_value = "/data", global = true)]
    data: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the HTTP server
    Serve {
        #[arg(long, env = "MCSYNC_BIND", default_value = "0.0.0.0:8080")]
        bind: SocketAddr,
        /// Snapshots kept per world
        #[arg(long, env = "MCSYNC_KEEP_SNAPSHOTS", default_value_t = 10)]
        keep: u64,
        /// Seconds a lock survives without a heartbeat
        #[arg(long, env = "MCSYNC_LOCK_TTL", default_value_t = 90)]
        lock_ttl: i64,
        /// Max upload size in MiB
        #[arg(long, env = "MCSYNC_MAX_UPLOAD_MB", default_value_t = 4096)]
        max_upload_mb: u64,
        /// Trust CF-Connecting-IP for rate limiting (only behind Cloudflare)
        #[arg(long, env = "MCSYNC_TRUST_CF_HEADER", default_value_t = false)]
        trust_cf_header: bool,
    },
    /// Print a pairing code to paste into the mcsync app. Each code adds one computer.
    Pair {
        /// Address the app should use, e.g. https://mcsync.example.com
        #[arg(long, env = "MCSYNC_PUBLIC_URL")]
        url: Option<String>,
        /// Minutes until the code expires
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=1440))]
        minutes: u32,
    },
    /// Issue (or re-issue) a token for a device by hand. Printed once; only its hash is stored.
    IssueToken {
        #[arg(long)]
        device: String,
    },
    /// Revoke a device's token
    Revoke {
        #[arg(long)]
        device: String,
    },
    /// List devices
    ListDevices,
    /// Exit 0 if the local server answers /health (for container healthchecks)
    Healthcheck {
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: SocketAddr,
    },
}

fn healthcheck(addr: SocketAddr) -> Result<()> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(3))?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    s.write_all(b"GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    let mut buf = [0u8; 12];
    s.read_exact(&mut buf)?;
    anyhow::ensure!(buf.ends_with(b"200"), "unhealthy");
    Ok(())
}

const LOCAL_URL: &str = "http://localhost:8080";

/// Tidy the public address and check that the app will accept it.
fn public_url(raw: Option<String>) -> Result<String> {
    let raw = raw.unwrap_or_default();
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Ok(LOCAL_URL.into());
    }
    let url = if raw.contains("://") { raw.to_string() } else { format!("https://{raw}") };
    anyhow::ensure!(
        !url.contains('#') && !url.chars().any(|c| c.is_whitespace() || c.is_control()),
        "'{raw}' is not a valid address"
    );
    let loopback = ["http://localhost", "http://127.0.0.1", "http://[::1]"]
        .iter()
        .any(|p| url.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/'])));
    anyhow::ensure!(url.starts_with("https://") || loopback, "the address must start with https://");
    Ok(url)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let cli = Cli::parse();
    if let Cmd::Healthcheck { addr } = cli.cmd {
        return healthcheck(addr);
    }
    std::fs::create_dir_all(&cli.data)?;
    match cli.cmd {
        Cmd::Serve { bind, keep, lock_ttl, max_upload_mb, trust_cf_header } => {
            anyhow::ensure!(keep >= 1, "keep must be at least 1");
            anyhow::ensure!(lock_ttl >= 10, "lock ttl must be at least 10s");
            let cfg = Config {
                data_dir: cli.data,
                keep_snapshots: keep,
                lock_ttl_secs: lock_ttl,
                max_upload_bytes: max_upload_mb * 1024 * 1024,
                trust_cf_header,
            };
            let router = app(cfg)?;
            let listener = tokio::net::TcpListener::bind(bind).await?;
            tracing::info!("listening on {bind}");
            axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
        }
        Cmd::Pair { url, minutes } => {
            let url = public_url(url)?;
            let db = Db::open(&cli.data.join("mcsync.db"))?;
            let code = generate_pairing_code();
            db.add_pairing(&hash_pairing_code(&code), i64::from(minutes) * 60)?;
            println!("Pairing code for one computer (works once, for {minutes} minutes):\n\n  {url}#{code}\n");
            println!("Paste the whole line into the mcsync app.");
            if url == LOCAL_URL {
                println!("No public address is set, so this code only works on this machine.");
            }
        }
        Cmd::IssueToken { device } => {
            anyhow::ensure!(valid_device_name(&device), "device name: 1-64 chars of A-Z a-z 0-9 - _ .");
            let db = Db::open(&cli.data.join("mcsync.db"))?;
            let token = generate_token();
            db.add_device(&device, &hash_token(&token))?;
            println!("Device '{device}' token (shown once, store it in the mcsync app):\n{token}");
        }
        Cmd::Revoke { device } => {
            let db = Db::open(&cli.data.join("mcsync.db"))?;
            if db.revoke_device(&device)? {
                println!("Revoked '{device}'.");
            } else {
                anyhow::bail!("no device '{device}'");
            }
        }
        Cmd::ListDevices => {
            let db = Db::open(&cli.data.join("mcsync.db"))?;
            for d in db.list_devices()? {
                println!(
                    "{}\tcreated {}\tlast seen {}\t{}",
                    d.name,
                    d.created_at,
                    d.last_seen.map(|v| v.to_string()).unwrap_or_else(|| "never".into()),
                    if d.revoked { "REVOKED" } else { "active" }
                );
            }
        }
        Cmd::Healthcheck { .. } => unreachable!("handled above"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_urls() {
        let ok = |s: &str| public_url(Some(s.into())).unwrap();
        assert_eq!(ok("mcsync.example.com"), "https://mcsync.example.com");
        assert_eq!(ok(" https://mcsync.example.com/ "), "https://mcsync.example.com");
        assert_eq!(ok("http://localhost:9000"), "http://localhost:9000");
        assert_eq!(ok(""), LOCAL_URL);
        assert_eq!(public_url(None).unwrap(), LOCAL_URL);
        for bad in ["http://mcsync.example.com", "http://localhost.evil.com", "https://a b", "https://a#b"] {
            assert!(public_url(Some(bad.into())).is_err(), "{bad}");
        }
    }
}
