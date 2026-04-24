//! Diff local files against the server manifest.
//!
//! Dedup is hash-based: if a file's BLAKE3 matches any entry in the remote
//! manifest (regardless of path), it is considered already present and skipped.
//! This means:
//!   - Same file, different path → skip (already on server)
//!   - Same filename, different encode → different hash → upload
//!   - Partial/interrupted upload → size differs from any remote entry → upload

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tracing::{debug, info};
use walkdir::WalkDir;

use super::cache::HashCache;

/// A file that needs to be uploaded to the server.
#[derive(Debug)]
pub struct PendingUpload {
    pub local_path: PathBuf,
    pub size_bytes: u64,
    /// Pre-computed BLAKE3 hex — used for server-side verification after transfer.
    pub blake3: String,
    /// Path relative to the source root — used as the destination path on server.
    pub relative_path: PathBuf,
}

/// Remote manifest entry — matches the server's `FileEntry` struct.
#[derive(Debug, Deserialize)]
pub struct RemoteEntry {
    pub path: String,
    pub size_bytes: i64,
    pub blake3: String,
    pub mtime: i64,
}

/// Fetch the server manifest and return a set of known BLAKE3 hashes.
pub fn fetch_manifest(server_url: &str) -> anyhow::Result<HashSet<String>> {
    let url = format!("{}/sync/manifest", server_url.trim_end_matches('/'));
    info!("Fetching manifest from {}", url);

    let resp = ureq::get(&url)
        .call()
        .map_err(|e| anyhow::anyhow!("manifest fetch failed: {}", e))?;

    let entries: std::collections::HashMap<String, RemoteEntry> = resp
        .into_json()
        .map_err(|e| anyhow::anyhow!("manifest parse failed: {}", e))?;

    let hashes: HashSet<String> = entries.into_values().map(|e| e.blake3).collect();
    info!("Remote manifest: {} files", hashes.len());
    Ok(hashes)
}

/// Walk source directories, hash each media file, return those not on the server.
pub fn compute_pending(
    source_dirs: &[PathBuf],
    remote_hashes: &HashSet<String>,
    cache: &mut HashCache,
) -> Vec<PendingUpload> {
    let mut pending = Vec::new();

    for root in source_dirs {
        for entry in WalkDir::new(root)
            .follow_links(true)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
        {
            let path = entry.path();
            if !is_media(path) {
                continue;
            }

            let size_bytes = match std::fs::metadata(path) {
                Ok(m) => m.len(),
                Err(e) => {
                    tracing::warn!("metadata failed for {}: {}", path.display(), e);
                    continue;
                }
            };

            let blake3 = match cache.get_or_hash(path) {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("hash failed for {}: {}", path.display(), e);
                    continue;
                }
            };

            if remote_hashes.contains(&blake3) {
                debug!("skip (already on server): {}", path.display());
                continue;
            }

            let relative_path = path.strip_prefix(root)
                .unwrap_or(path)
                .to_path_buf();

            info!("queued: {} ({} bytes)", relative_path.display(), size_bytes);
            pending.push(PendingUpload {
                local_path: path.to_path_buf(),
                size_bytes,
                blake3,
                relative_path,
            });
        }
    }

    info!("{} file(s) to upload", pending.len());
    pending
}

const MEDIA_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "m4v", "wmv", "flv", "webm", "ts", "m2ts",
];

fn is_media(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| MEDIA_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}
