//! Chunked upload client — sends a single file to the server using the
//! tus-inspired protocol implemented in `sync::ingest`.
//!
//! Flow per file:
//!   1. POST  /sync/uploads          — create session, get upload_id
//!   2. HEAD  /sync/uploads/:id      — query current offset (resume support)
//!   3. Loop: PATCH /sync/uploads/:id with Content-Range chunks until done
//!   4. POST  /sync/uploads/:id/complete — server verifies hash, moves file

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::Deserialize;
use tracing::{debug, info, warn};

use super::diff::PendingUpload;

/// Chunk size: 16 MiB — good balance for LAN transfers.
const CHUNK_SIZE: u64 = 16 * 1024 * 1024;

#[derive(Debug)]
pub enum UploadError {
    /// Server returned an unexpected status for a request.
    Http { step: &'static str, status: u16 },
    /// IO error reading local file.
    Io(std::io::Error),
    /// Network or protocol error.
    Network(String),
    /// Server reported a hash mismatch after completion.
    HashMismatch,
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http { step, status } => write!(f, "{}: HTTP {}", step, status),
            Self::Io(e) => write!(f, "IO: {}", e),
            Self::Network(e) => write!(f, "network: {}", e),
            Self::HashMismatch => write!(f, "hash mismatch after upload"),
        }
    }
}

impl From<std::io::Error> for UploadError {
    fn from(e: std::io::Error) -> Self { Self::Io(e) }
}

/// Upload a single file to the server, resuming if an upload_id is provided.
///
/// Returns the final server-side path on success.
pub fn upload_file(
    server_url: &str,
    file: &PendingUpload,
    progress: &mut dyn FnMut(u64, u64), // (bytes_sent, total)
) -> Result<String, UploadError> {
    let base = server_url.trim_end_matches('/');

    // ── 1. Create upload session ──────────────────────────────────────────────
    let rel_path = file.relative_path.to_string_lossy();
    let create_body = serde_json::json!({
        "relative_path": rel_path,
        "size_bytes":    file.size_bytes,
        "blake3":        file.blake3,
    });

    let resp = ureq::post(&format!("{}/sync/uploads", base))
        .set("Content-Type", "application/json")
        .send_json(&create_body)
        .map_err(|e| UploadError::Network(e.to_string()))?;

    if resp.status() != 201 {
        return Err(UploadError::Http { step: "create", status: resp.status() });
    }

    #[derive(Deserialize)]
    struct CreateResp { upload_id: String }
    let created: CreateResp = resp.into_json()
        .map_err(|e| UploadError::Network(e.to_string()))?;
    let upload_id = created.upload_id;
    info!("upload session: {}", upload_id);

    // ── 2. Query current offset (resume) ─────────────────────────────────────
    let offset_resp = ureq::head(&format!("{}/sync/uploads/{}", base, upload_id))
        .call()
        .map_err(|e| UploadError::Network(e.to_string()))?;

    if offset_resp.status() != 200 {
        return Err(UploadError::Http { step: "head", status: offset_resp.status() });
    }

    #[derive(Deserialize)]
    struct OffsetResp { offset: u64 }
    let offset_body: OffsetResp = offset_resp.into_json()
        .map_err(|e| UploadError::Network(e.to_string()))?;
    let mut offset = offset_body.offset;

    if offset > 0 {
        info!("resuming from byte {}", offset);
    }

    // ── 3. Stream chunks ──────────────────────────────────────────────────────
    let mut f = File::open(&file.local_path)?;
    let total = file.size_bytes;

    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; CHUNK_SIZE as usize];

    while offset < total {
        let to_read = std::cmp::min(CHUNK_SIZE, total - offset) as usize;
        let n = f.read(&mut buf[..to_read])?;
        if n == 0 { break; }

        let end = offset + n as u64 - 1;
        let content_range = format!("bytes {}-{}/{}", offset, end, total);
        debug!("PATCH {} Content-Range: {}", upload_id, content_range);

        let resp = ureq::patch(&format!("{}/sync/uploads/{}", base, upload_id))
            .set("Content-Range", &content_range)
            .set("Content-Type", "application/octet-stream")
            .send_bytes(&buf[..n])
            .map_err(|e| UploadError::Network(e.to_string()))?;

        match resp.status() {
            204 => {
                offset += n as u64;
                progress(offset, total);
            }
            409 => {
                // Offset mismatch — server tells us the real offset
                #[derive(Deserialize)]
                struct ConflictResp { expected_offset: u64 }
                let body: ConflictResp = resp.into_json()
                    .map_err(|e| UploadError::Network(e.to_string()))?;
                warn!("offset conflict — rewinding to {}", body.expected_offset);
                offset = body.expected_offset;
                f.seek(SeekFrom::Start(offset))?;
            }
            s => return Err(UploadError::Http { step: "patch", status: s }),
        }
    }

    // ── 4. Complete ───────────────────────────────────────────────────────────
    let resp = ureq::post(&format!("{}/sync/uploads/{}/complete", base, upload_id))
        .set("Content-Length", "0")
        .call()
        .map_err(|e| UploadError::Network(e.to_string()))?;

    match resp.status() {
        200 => {
            #[derive(Deserialize)]
            struct CompleteResp { path: String }
            let body: CompleteResp = resp.into_json()
                .map_err(|e| UploadError::Network(e.to_string()))?;
            info!("uploaded: {} → {}", rel_path, body.path);
            Ok(body.path)
        }
        422 => Err(UploadError::HashMismatch),
        s   => Err(UploadError::Http { step: "complete", status: s }),
    }
}
