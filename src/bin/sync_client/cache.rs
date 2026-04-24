//! Client-side hash cache.
//!
//! Avoids rehashing large files that haven't changed. Stored as a JSON file
//! at `~/.local/share/reelcast-sync/hash_cache.json` (XDG) or
//! `~/Library/Application Support/reelcast-sync/hash_cache.json` (macOS).
//!
//! Cache key: `(canonical_path, size_bytes, mtime_secs)` → blake3 hex.
//! If any of the three change, the entry is considered stale and the file
//! is rehashed.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    size_bytes: u64,
    mtime_secs: u64,
    blake3: String,
}

/// Persistent hash cache backed by a JSON file.
pub struct HashCache {
    path: PathBuf,
    entries: HashMap<String, CacheEntry>,
    dirty: bool,
}

impl HashCache {
    /// Load from disk, creating an empty cache if the file doesn't exist.
    pub fn load() -> Self {
        let path = cache_path();
        let entries = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self { path, entries, dirty: false }
    }

    /// Get or compute the BLAKE3 hash for a file.
    /// Uses the cache if `(path, size, mtime)` matches; otherwise hashes and caches.
    pub fn get_or_hash(&mut self, path: &Path) -> std::io::Result<String> {
        let meta = std::fs::metadata(path)?;
        let size_bytes = meta.len();
        let mtime_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let key = path.to_string_lossy().into_owned();

        if let Some(entry) = self.entries.get(&key) {
            if entry.size_bytes == size_bytes && entry.mtime_secs == mtime_secs {
                debug!("cache hit: {}", key);
                return Ok(entry.blake3.clone());
            }
            debug!("cache stale (size/mtime changed): {}", key);
        } else {
            debug!("cache miss: {}", key);
        }

        let hex = hash_file(path)?;
        self.entries.insert(
            key,
            CacheEntry { size_bytes, mtime_secs, blake3: hex.clone() },
        );
        self.dirty = true;
        Ok(hex)
    }

    /// Flush cache to disk if anything changed.
    pub fn save(&self) {
        if !self.dirty {
            return;
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_vec_pretty(&self.entries) {
            Ok(bytes) => {
                if let Err(e) = std::fs::write(&self.path, bytes) {
                    warn!("failed to save hash cache: {}", e);
                }
            }
            Err(e) => warn!("failed to serialise hash cache: {}", e),
        }
    }
}

impl Drop for HashCache {
    fn drop(&mut self) {
        self.save();
    }
}

fn cache_path() -> PathBuf {
    // XDG / platform data dir
    let base = dirs_next::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("reelcast-sync").join("hash_cache.json")
}

pub fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024]; // 1 MB read buffer
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 { break; }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}
