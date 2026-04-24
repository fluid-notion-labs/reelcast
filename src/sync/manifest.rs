//! Manifest generation — `GET /sync/manifest`
//!
//! Returns a JSON map of `{ "absolute/path": FileEntry }` describing every
//! media file the server knows about. Clients diff this against their local
//! files to determine what needs uploading.
//!
//! Hash values are BLAKE3. Computed on first request and cached in the DB
//! (`sync_hashes` table). Cache is invalidated when `size_bytes` changes.
//!
//! # Symmetry note
//! `FileEntry` is deliberately generic — no reelcast-specific fields. The
//! same struct and endpoint contract will be usable from either side when
//! two-way sync is added.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tracing::{debug, warn};

use super::SyncState;

/// One entry in the manifest — describes a single file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    /// Absolute path on the serving machine.
    pub path: String,
    /// File size in bytes.
    pub size_bytes: i64,
    /// BLAKE3 hex digest of the full file content.
    pub blake3: String,
    /// Last-modified unix timestamp (seconds).
    pub mtime: i64,
}

/// The full manifest: path → entry.
pub type Manifest = HashMap<String, FileEntry>;

/// Axum handler: `GET /sync/manifest`
pub async fn serve_manifest(State(state): State<SyncState>) -> Json<Manifest> {
    let manifest = build_manifest(&state.pool).await;
    Json(manifest)
}

/// Build the manifest from the DB, computing/caching BLAKE3 hashes as needed.
pub async fn build_manifest(pool: &SqlitePool) -> Manifest {
    ensure_hash_table(pool).await;

    #[derive(sqlx::FromRow)]
    struct Row {
        path: String,
        size_bytes: i64,
    }

    let rows: Vec<Row> =
        sqlx::query_as("SELECT path, size_bytes FROM media_files")
            .fetch_all(pool)
            .await
            .unwrap_or_default();

    let mut manifest = Manifest::new();

    for row in rows {
        let path_str = row.path.clone();
        let path = Path::new(&path_str);

        if !path.exists() {
            continue;
        }

        let size_bytes = row.size_bytes;

        let mtime = std::fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        #[derive(sqlx::FromRow)]
        struct HashRow {
            blake3: String,
            cached_size: i64,
        }

        let cached: Option<HashRow> =
            sqlx::query_as("SELECT blake3, cached_size FROM sync_hashes WHERE path = ?")
                .bind(&path_str)
                .fetch_optional(pool)
                .await
                .unwrap_or(None);

        let blake3 = if let Some(c) = cached {
            if c.cached_size == size_bytes {
                debug!("manifest: cache hit for {}", path_str);
                c.blake3
            } else {
                debug!("manifest: size changed, rehashing {}", path_str);
                rehash_and_cache(pool, path, &path_str, size_bytes).await
            }
        } else {
            debug!("manifest: no cache entry, hashing {}", path_str);
            rehash_and_cache(pool, path, &path_str, size_bytes).await
        };

        manifest.insert(
            path_str.clone(),
            FileEntry { path: path_str, size_bytes, blake3, mtime },
        );
    }

    manifest
}

async fn rehash_and_cache(
    pool: &SqlitePool,
    path: &Path,
    path_str: &str,
    size_bytes: i64,
) -> String {
    let path_owned = path.to_path_buf();
    let hex = tokio::task::spawn_blocking(move || hash_file(&path_owned))
        .await
        .unwrap_or_else(|_| Ok(String::from("error")))
        .unwrap_or_else(|e| {
            warn!("hash failed: {}", e);
            String::from("error")
        });

    let _ = sqlx::query(
        "INSERT INTO sync_hashes (path, blake3, cached_size)
         VALUES (?, ?, ?)
         ON CONFLICT(path) DO UPDATE SET
             blake3      = excluded.blake3,
             cached_size = excluded.cached_size",
    )
    .bind(path_str)
    .bind(&hex)
    .bind(size_bytes)
    .execute(pool)
    .await;

    hex
}

pub fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 { break; }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

async fn ensure_hash_table(pool: &SqlitePool) {
    let _ = sqlx::query(
        "CREATE TABLE IF NOT EXISTS sync_hashes (
            path        TEXT PRIMARY KEY,
            blake3      TEXT NOT NULL,
            cached_size INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await;
}
