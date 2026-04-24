//! Chunked file ingest — tus-style resumable upload handlers.
//!
//! POST /sync/uploads              — create upload session
//! HEAD /sync/uploads/:id          — query received byte offset
//! PATCH /sync/uploads/:id         — stream a chunk
//! POST /sync/uploads/:id/complete — finalise, move to incoming/, trigger rescan

// Phase 3 — placeholder
