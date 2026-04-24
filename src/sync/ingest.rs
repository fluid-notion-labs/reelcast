//! Chunked file ingest — resumable upload handlers.
//!
//! Protocol (tus-inspired, simplified):
//!
//!   POST  /sync/uploads
//!       Body: JSON { "relative_path": "Show/S01E01.mkv", "size_bytes": 1234, "blake3": "abc..." }
//!       Response 201: JSON { "upload_id": "<uuid>" }
//!
//!   HEAD  /sync/uploads/:id
//!       Response 200: JSON { "offset": <bytes received so far> }
//!       Response 404: unknown upload_id
//!
//!   PATCH /sync/uploads/:id
//!       Headers: Content-Range: bytes <start>-<end>/<total>
//!       Body: raw bytes for this chunk
//!       Response 204: chunk accepted
//!       Response 409: offset mismatch (client should HEAD to re-sync)
//!
//!   POST  /sync/uploads/:id/complete
//!       Verifies BLAKE3 of assembled file, moves to incoming/<client>/<relative_path>.
//!       Response 200: { "path": "<final path>" }
//!       Response 422: hash mismatch — client must restart upload

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::{
    body::Bytes,
    extract::{Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use super::SyncState;

// ── In-memory upload session registry ────────────────────────────────────────

#[derive(Debug, Clone)]
struct UploadSession {
    /// Destination relative path under incoming_root/<client>/
    relative_path: PathBuf,
    /// Expected total size in bytes
    size_bytes: u64,
    /// Expected BLAKE3 hex after completion
    blake3: String,
    /// Temp file path for assembled chunks
    tmp_path: PathBuf,
    /// Bytes received so far
    offset: u64,
}

#[derive(Clone, Default)]
pub struct UploadRegistry(Arc<Mutex<HashMap<String, UploadSession>>>);

impl UploadRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn insert(&self, id: String, session: UploadSession) {
        self.0.lock().unwrap().insert(id, session);
    }

    fn get_offset(&self, id: &str) -> Option<u64> {
        self.0.lock().unwrap().get(id).map(|s| s.offset)
    }

    fn append_chunk(&self, id: &str, data: &[u8], expected_offset: u64) -> ChunkResult {
        let mut map = self.0.lock().unwrap();
        let Some(session) = map.get_mut(id) else {
            return ChunkResult::NotFound;
        };
        if session.offset != expected_offset {
            return ChunkResult::OffsetMismatch {
                expected: session.offset,
            };
        }
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&session.tmp_path)
        {
            Ok(mut f) => {
                if let Err(e) = f.write_all(data) {
                    warn!("chunk write failed: {}", e);
                    return ChunkResult::IoError;
                }
                session.offset += data.len() as u64;
                ChunkResult::Ok
            }
            Err(e) => {
                warn!("open tmp file failed: {}", e);
                ChunkResult::IoError
            }
        }
    }

    fn take(&self, id: &str) -> Option<UploadSession> {
        self.0.lock().unwrap().remove(id)
    }
}

enum ChunkResult {
    Ok,
    NotFound,
    OffsetMismatch { expected: u64 },
    IoError,
}

// ── Handlers ─────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct CreateRequest {
    relative_path: String,
    size_bytes: u64,
    blake3: String,
}

#[derive(Serialize)]
struct CreateResponse {
    upload_id: String,
}

/// POST /sync/uploads — create a new upload session.
pub async fn create_upload(
    State(state): State<SyncState>,
    Json(req): Json<CreateRequest>,
) -> impl IntoResponse {
    // Sanitise relative_path — strip any leading / or ..
    let rel = sanitise_path(&req.relative_path);

    let upload_id = Uuid::new_v4().to_string();
    let tmp_path = std::env::temp_dir()
        .join(format!("reelcast-upload-{}", upload_id));

    state.uploads.insert(
        upload_id.clone(),
        UploadSession {
            relative_path: rel,
            size_bytes: req.size_bytes,
            blake3: req.blake3,
            tmp_path,
            offset: 0,
        },
    );

    info!("upload created: {} ({}B)", upload_id, req.size_bytes);
    (StatusCode::CREATED, Json(CreateResponse { upload_id }))
}

/// HEAD /sync/uploads/:id — query current byte offset.
pub async fn upload_offset(
    State(state): State<SyncState>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    match state.uploads.get_offset(&id) {
        Some(offset) => (StatusCode::OK, Json(serde_json::json!({ "offset": offset }))).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// PATCH /sync/uploads/:id — receive a chunk.
///
/// Expects `Content-Range: bytes <start>-<end>/<total>` header.
pub async fn upload_chunk(
    State(state): State<SyncState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let start = match parse_content_range_start(&headers) {
        Some(s) => s,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                "Missing or invalid Content-Range header",
            )
                .into_response()
        }
    };

    match state.uploads.append_chunk(&id, &body, start) {
        ChunkResult::Ok => StatusCode::NO_CONTENT.into_response(),
        ChunkResult::NotFound => StatusCode::NOT_FOUND.into_response(),
        ChunkResult::OffsetMismatch { expected } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "expected_offset": expected })),
        )
            .into_response(),
        ChunkResult::IoError => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[derive(Serialize)]
struct CompleteResponse {
    path: String,
}

/// POST /sync/uploads/:id/complete — verify hash, move to incoming/, trigger rescan.
pub async fn complete_upload(
    State(state): State<SyncState>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    let session = match state.uploads.take(&id) {
        Some(s) => s,
        None => return StatusCode::NOT_FOUND.into_response(),
    };

    // Verify BLAKE3 on blocking thread
    let tmp = session.tmp_path.clone();
    let expected_hash = session.blake3.clone();
    let actual_hash = match tokio::task::spawn_blocking(move || {
        super::manifest::hash_file(&tmp)
    })
    .await
    {
        Ok(Ok(h)) => h,
        _ => {
            warn!("hash verification failed for upload {}", id);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if actual_hash != expected_hash {
        warn!(
            "hash mismatch for upload {} — expected {} got {}",
            id, expected_hash, actual_hash
        );
        let _ = std::fs::remove_file(&session.tmp_path);
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "error": "hash_mismatch",
                "expected": expected_hash,
                "actual": actual_hash,
            })),
        )
            .into_response();
    }

    // Move to final destination: incoming_root/<relative_path>
    let dest = state.incoming_root.join(&session.relative_path);
    if let Some(parent) = dest.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            warn!("create_dir_all failed: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    if let Err(e) = std::fs::rename(&session.tmp_path, &dest) {
        // rename fails across filesystems (tmp on different mount) — fall back to copy+delete
        if let Err(e2) = std::fs::copy(&session.tmp_path, &dest) {
            warn!("move failed: rename={} copy={}", e, e2);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let _ = std::fs::remove_file(&session.tmp_path);
    }

    let dest_str = dest.to_string_lossy().into_owned();
    info!("upload complete: {} → {}", id, dest_str);

    // Trigger a background rescan of the incoming directory
    {
        let pool = state.pool.clone();
        let incoming = state.incoming_root.clone();
        tokio::spawn(async move {
            info!("rescanning incoming after upload…");
            let _ = crate::scanner::scan_library(&pool, &[incoming]).await;
        });
    }

    (StatusCode::OK, Json(CompleteResponse { path: dest_str })).into_response()
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Parse the start byte from `Content-Range: bytes <start>-<end>/<total>`.
fn parse_content_range_start(headers: &HeaderMap) -> Option<u64> {
    let val = headers.get("content-range")?.to_str().ok()?;
    // "bytes 0-1048575/5000000000"
    let rest = val.strip_prefix("bytes ")?;
    let dash = rest.find('-')?;
    rest[..dash].parse().ok()
}

/// Strip leading slashes and `..` components to prevent path traversal.
fn sanitise_path(raw: &str) -> PathBuf {
    Path::new(raw)
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .collect()
}
