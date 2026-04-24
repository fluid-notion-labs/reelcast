# Reelcast — Project Context

Last updated: 2026-04-24

---

## What it is

Self-hosted local media server written in Rust. Serves video files over HTTP/HTTPS to a browser (Svelte SPA) and to VLC. Aimed at home LAN use — no cloud, no accounts.

---

## Architecture

### Backend (Rust, `src/`)

- `axum` HTTP server with optional TLS (tokio-rustls)
- SQLite DB (`sqlx`) — media catalog, play history
- File scanner (`walkdir`) — indexes media directories on startup, background rescan
- HTTP range request support for seeking (VLC + browser)
- Dual-port when TLS enabled: HTTPS:3000 (browser), HTTP:3001 (VLC, no cert trust issues)
- QR code generation (`/qr`) for easy mobile access
- Remote control (`/control`) — SSE-based, position reporting, seek slider
- Session registry — tracks active players, heartbeat, position

### Frontend (Svelte, `ui/`)

- SvelteKit SPA, compiled to static files, embedded in binary via `rust-embed`
- Routes: `/` (home + recent shelf), `/library` (series groups, episodes)
- Components: MediaCard, RecentShelf, Player
- VLC-style keyboard shortcuts
- Auto-advance queue, natural sort
- Remote control UI (`ui/control/index.html` — vanilla HTML, served inline)

### Feature flags (`Cargo.toml`)

| Flag | Default | Effect |
|---|---|---|
| `svelte` | on | embeds Svelte UI |
| `media-player` | on | enables browser video player (Plyr) |
| `vlc` | off | VLC integration |
| `sync-client` | off | enables `reelcast-sync` binary deps |

### Binaries

| Binary | Path | Purpose |
|---|---|---|
| `reelcast` | `src/main.rs` | media server |
| `reelcast-sync` | `src/bin/reelcast_sync.rs` | sync client (Phase 1 complete) |

---

## Sync Subsystem — Current Status

### Phase 1: Discovery ✅ complete

**Server side (`src/sync/`)**
- `discovery.rs` — `advertise()` registers `_mediasync._tcp.local.` via `mdns-sd` at startup; `spawn_broadcast_beacon()` sends UDP beacons every 5s to `255.255.255.255:47721` as fallback for networks where mDNS multicast is filtered
- `mod.rs` — `SyncState`, `router()` returns `Router<()>` (no coupling to reelcast types); `/sync/info` endpoint live
- `main.rs` — calls advertise + beacon on startup; creates `<first_library_root>/incoming/` directory; holds `_mdns` daemon handle alive for process lifetime

**Client side (`src/bin/`)**
- `reelcast_sync.rs` — CLI binary; `--dir` (source dirs), `--server` (skip discovery), `--timeout`; uses `clap`
- `sync_client/discovery.rs` — `find_server()` runs mDNS browse and UDP beacon listen concurrently in threads, first response wins; returns `http://<ip>:<port>`

**Key design decisions**
- `mdns-sd` (pure Rust, no Avahi daemon required) over `zeroconf`/`astro-dnssd`
- UDP broadcast as fallback (~50 lines, stdlib only)
- Service type: `_mediasync._tcp.local.` (not reelcast-specific, intentionally generic)
- Broadcast beacon format: `MEDIASYNC <port> <instance_name>\n`

### Phase 2: Manifest — pending

Plan:
- `GET /sync/manifest` → `{ "relative/path": { size_bytes, blake3, mtime } }`
- Format is generic — not tied to reelcast DB schema — so it works from either side
- Client fetches manifest, diffs against local files, queues only the delta
- Client-side hash cache: JSON file at `~/.local/share/reelcast-sync/cache.json`, keyed on `(path, mtime, size) → blake3` to avoid rehashing unchanged files
- `blake3` crate (~5 GB/s), already in `Cargo.toml`

### Phase 3: Chunked upload — pending

Plan:
- tus-style resumable upload, hand-rolled in axum (no external tus library needed)
- `POST /sync/uploads` — create upload session, return `upload_id`
- `HEAD /sync/uploads/:id` — query received byte offset (resume support)
- `PATCH /sync/uploads/:id` — stream chunk (`Content-Range`)
- `POST /sync/uploads/:id/complete` — finalise, move to `incoming/<client-hostname>/`, trigger media rescan
- Client: `reqwest` with `stream` feature, 16 MB chunks
- On complete: server calls `scanner::scan_library` on the incoming dir

### Phase 4: TUI — pending

Plan:
- `ratatui` + `crossterm`
- Discovered servers list
- Per-file progress bars, speed, ETA
- Error/retry display

---

## Categorisation / Naming

Deliberately deferred. Ingest copies files flat into `incoming/<hostname>/` preserving source directory structure. The existing scanner (`src/scanner.rs`) handles categorisation as a **view**:

- `extract_series_key()` — extracts normalised series name from `SxxExx` filenames (strips quality tags, release groups, years)
- `series_key` stored in DB — used to group episodes in the library page
- No renaming on ingest — source dirs are preserved as-is

Organisation improvements can come later without touching ingest.

---

## Key Source Files

| File | Purpose |
|---|---|
| `src/main.rs` | entry point, CLI args, server startup, discovery init |
| `src/serve.rs` | HTTP routing, range requests, file serving, SSE |
| `src/scanner.rs` | media directory walker, ffprobe, series key extraction |
| `src/db.rs` | SQLite schema + queries |
| `src/sessions.rs` | active player session registry, SSE broadcast |
| `src/sync/mod.rs` | sync subsystem root, `SyncState`, router |
| `src/sync/discovery.rs` | mDNS registration + UDP broadcast beacon |
| `src/sync/manifest.rs` | (stub) manifest generation |
| `src/sync/ingest.rs` | (stub) tus-style upload handlers |
| `src/bin/reelcast_sync.rs` | sync client binary |
| `src/bin/sync_client/discovery.rs` | client mDNS browse + UDP listen |
| `ui/src/routes/+page.svelte` | main Svelte page |
| `ui/control/index.html` | remote control UI (vanilla HTML, embedded) |
| `docs/vlc-formats.md` | VLC protocol/format research |

---

## Open Concerns

### Two-way sync

The current code assumes a fixed topology: `reelcast` receives, `reelcast-sync` pushes. This is intentional for the reelcast use-case (laptop → server) but is architecturally incomplete for general two-way sync.

**What's missing for two-way:**

| Capability | `reelcast` | `reelcast-sync` |
|---|---|---|
| mDNS advertise | ✅ | ❌ |
| mDNS browse | ❌ | ✅ |
| Serve manifest | planned | ❌ |
| Serve files for download | ✅ (existing `/file/:id`) | ❌ |
| Fetch remote manifest + diff | ❌ | planned |
| Upload to peer | ❌ | planned |
| Receive from peer | planned | ❌ |

**Principle to preserve:** the manifest format and chunked transfer protocol must stay symmetric (generic `{ path, size, blake3, mtime }`, not tied to reelcast's DB). That way two-way is an addition, not a rewrite.

**Future model:** both peers run the same sync engine. Direction is a config flag, not a role:
```
reelcast-sync --mode push   # find server, upload delta
reelcast-sync --mode pull   # find server, download delta
reelcast-sync --mode both   # bidirectional
```

For pull/both, `reelcast-sync` would need a small embedded HTTP server to receive incoming files. `reelcast` already satisfies that role for the server side.

**Extraction note:** the sync subsystem (`src/sync/`) is intentionally decoupled from reelcast domain types. When this grows into a standalone crate, the boundary is already clean.
