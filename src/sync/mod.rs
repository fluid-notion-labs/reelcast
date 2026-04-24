//! Media sync subsystem — discovery, manifest, and chunked ingest.
//!
//! Dependency rule: nothing in this module imports from the rest of the
//! reelcast crate's domain logic. The router is wired in from `serve.rs`
//! with an explicit `SyncState`.

pub mod discovery;
pub mod manifest;
pub mod ingest;

use std::path::PathBuf;
use std::sync::Arc;

use axum::{Router, routing::{get, head, patch, post}};
use serde::Serialize;
use sqlx::SqlitePool;

pub use manifest::FileEntry;
pub use ingest::UploadRegistry;

/// State threaded through the sync routes. Kept separate from `AppState`
/// so this module has no dependency on the rest of reelcast.
#[derive(Clone)]
pub struct SyncState {
    /// Root directory where ingested files land: `<incoming_root>/<relative_path>`
    pub incoming_root: PathBuf,
    /// DB pool — used by manifest and rescan trigger
    pub pool: SqlitePool,
    /// Instance name advertised over mDNS (e.g. hostname)
    pub instance_name: Arc<String>,
    /// In-memory upload session registry
    pub uploads: UploadRegistry,
}

/// Returns a `Router<()>` — state is fully applied, ready to merge into any outer router.
pub fn router(state: SyncState) -> Router<()> {
    Router::new()
        .route("/sync/info",                   get(info))
        .route("/sync/manifest",               get(manifest::serve_manifest))
        .route("/sync/uploads",                post(ingest::create_upload))
        .route("/sync/uploads/:id",            head(ingest::upload_offset))
        .route("/sync/uploads/:id",            patch(ingest::upload_chunk))
        .route("/sync/uploads/:id/complete",   post(ingest::complete_upload))
        .with_state(state)
}

#[derive(Serialize)]
struct SyncInfo {
    version: &'static str,
    service: &'static str,
}

async fn info() -> axum::Json<SyncInfo> {
    axum::Json(SyncInfo {
        version: env!("CARGO_PKG_VERSION"),
        service: discovery::SERVICE_TYPE,
    })
}
