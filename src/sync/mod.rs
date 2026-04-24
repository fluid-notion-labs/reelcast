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

use axum::{Router, routing::get};
use serde::Serialize;
use sqlx::SqlitePool;

pub use manifest::FileEntry;

/// State threaded through the sync routes. Kept separate from `AppState`
/// so this module has no dependency on the rest of reelcast.
#[derive(Clone)]
pub struct SyncState {
    /// Root directory where ingested files land: `<incoming_root>/<client>/`
    pub incoming_root: PathBuf,
    /// DB pool — used by manifest to read known file hashes
    pub pool: SqlitePool,
    /// Instance name advertised over mDNS (e.g. hostname)
    pub instance_name: Arc<String>,
}

/// Returns a `Router<()>` — state is fully applied, ready to merge into any outer router.
pub fn router(state: SyncState) -> Router<()> {
    Router::new()
        .route("/sync/info", get(info))
        .route("/sync/manifest", get(manifest::serve_manifest))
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
