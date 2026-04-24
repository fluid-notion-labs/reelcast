//! reelcast-sync — media sync client
//!
//! Discovers a mediasync server on the LAN via mDNS-SD with UDP broadcast
//! fallback, then syncs local media files to it.
//!
//! Usage:
//!   reelcast-sync --dir ~/Downloads/media
//!   reelcast-sync --dir ~/Downloads/media --server http://192.168.1.5:3000

#[path = "sync_client/discovery.rs"]
mod discovery;
#[path = "sync_client/cache.rs"]
mod cache;
#[path = "sync_client/diff.rs"]
mod diff;
#[path = "sync_client/transfer.rs"]
mod transfer;

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use tracing::info;

#[derive(Debug, Parser)]
#[command(name = "reelcast-sync", about = "Sync local media to a reelcast server")]
struct Args {
    /// Directory to sync from (repeatable)
    #[arg(short, long, required = true, value_name = "DIR")]
    dir: Vec<PathBuf>,

    /// Server URL — skip discovery and connect directly
    /// e.g. http://192.168.1.5:3000
    #[arg(short, long, value_name = "URL")]
    server: Option<String>,

    /// Discovery timeout in seconds
    #[arg(long, default_value = "10")]
    timeout: u64,

    /// Log level
    #[arg(long, default_value = "info", env = "RUST_LOG")]
    log_level: String,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    tracing_subscriber::fmt()
        .with_env_filter(&args.log_level)
        .init();

    // ── 1. Discover server ────────────────────────────────────────────────────
    let server_url = if let Some(url) = args.server {
        info!("Using explicit server: {}", url);
        url
    } else {
        info!("Discovering server on LAN (timeout: {}s)…", args.timeout);
        match discovery::find_server(Duration::from_secs(args.timeout)) {
            Some(url) => {
                info!("Found server: {}", url);
                url
            }
            None => {
                eprintln!("No server found. Use --server <url> to connect directly.");
                std::process::exit(1);
            }
        }
    };

    // ── 2. Fetch remote manifest ──────────────────────────────────────────────
    let remote_hashes = diff::fetch_manifest(&server_url)?;

    // ── 3. Walk local dirs, diff against remote ───────────────────────────────
    let mut hash_cache = cache::HashCache::load();
    let pending = diff::compute_pending(&args.dir, &remote_hashes, &mut hash_cache);
    // cache is saved on drop

    if pending.is_empty() {
        info!("Nothing to upload — server is up to date.");
        return Ok(());
    }

    info!("{} file(s) queued for upload", pending.len());

    // ── 4. Upload each file ───────────────────────────────────────────────────
    let total_files = pending.len();
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for (i, file) in pending.iter().enumerate() {
        info!(
            "[{}/{}] uploading: {} ({} bytes)",
            i + 1, total_files,
            file.relative_path.display(),
            file.size_bytes,
        );

        let mut last_pct = 0u64;
        let result = transfer::upload_file(
            &server_url,
            file,
            &mut |sent, total| {
                let pct = sent * 100 / total.max(1);
                if pct >= last_pct + 10 {
                    info!("  {}%", pct);
                    last_pct = pct;
                }
            },
        );

        match result {
            Ok(dest) => {
                info!("  done → {}", dest);
                succeeded += 1;
            }
            Err(e) => {
                tracing::error!("  failed: {}", e);
                failed += 1;
            }
        }
    }

    info!(
        "sync complete — {} uploaded, {} failed",
        succeeded, failed
    );

    if failed > 0 {
        std::process::exit(1);
    }

    Ok(())
}
