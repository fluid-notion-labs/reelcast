use std::sync::Arc;

use axum::{
    Router,
    extract::{ConnectInfo, Path, Query, State},
    http::StatusCode,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tower::ServiceExt;
use tower_http::{cors::CorsLayer, services::ServeFile, trace::TraceLayer};

use crate::{
    cache::MediaCache,
    config::Config,
    db::{self, MediaFile},
    error::{ReelcastError, Result},
    vlc,
};

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub media_cache: MediaCache,
    pub config: Arc<Config>,
    pub sessions: crate::sessions::SessionRegistry,
    pub sync_state: crate::sync::SyncState,
}

pub fn router(state: AppState) -> Router {
    let sync_state = state.sync_state.clone();

    // Main router — all routes parameterised on AppState
    let main_router = Router::new()
        .route("/", get(index))
        .route("/media", get(list_media))
        .route("/search", get(search))
        .route("/recent", get(recent_played))
        .route("/play/:id", get(play_xspf))
        .route("/playlist/:id", get(play_m3u))
        .route("/file/:id", get(serve_file))
        .route("/file/:id/*name", get(serve_file_named))
        .route("/health", get(health))
        .route("/setup", get(setup_page))
        .route("/cert", get(serve_cert))
        .route("/qr", get(serve_qr))
        .route("/debug/ui", get(debug_ui))
        .route("/control", get(control_page))
        .route("/sessions", get(list_sessions))
        .route("/events/:session", get(sse_events))
        .route("/command/:session", post(send_command))
        .route("/playing/:session", post(update_playing))
        .route("/position/:session", post(update_position))
        .fallback(get(serve_static))
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    // Sync sub-router has its own SyncState, resolved to Router<()> — merge after
    let sync_router = crate::sync::router(sync_state);

    Router::new()
        .merge(main_router)
        .merge(sync_router)
}

/// Minimal HTTP router for VLC — file serving and playlists only, no TLS required
pub fn file_router(state: AppState) -> Router {
    Router::new()
        .route("/file/:id", get(serve_file))
        .route("/file/:id/*name", get(serve_file_named))
        .route("/play/:id", get(play_xspf))
        .route("/playlist/:id", get(play_m3u))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }))
}

async fn index() -> impl IntoResponse {
    let bytes = crate::ui::get("index.html")
        .map(|f| f.data)
        .unwrap_or_default();
    let html = String::from_utf8_lossy(&bytes)
        .replace(
            "const FEATURE_PLAYER = false;",
            if cfg!(feature = "media-player") { "const FEATURE_PLAYER = true;" }
            else { "const FEATURE_PLAYER = false;" },
        )
        .replace(
            "const FEATURE_VLC = false;",
            if cfg!(feature = "vlc") { "const FEATURE_VLC = true;" }
            else { "const FEATURE_VLC = false;" },
        );
    axum::response::Html(html)
}

async fn debug_ui() -> impl IntoResponse {
    let files: Vec<String> = crate::ui::Assets::iter().map(|f| f.to_string()).collect();
    let feature = if cfg!(feature = "svelte") { "svelte" } else { "vanilla" };
    Json(serde_json::json!({
        "ui_feature": feature,
        "embedded_files": files,
        "file_count": files.len(),
    }))
}

/// Serve embedded static assets — handles /_app/... and any other embedded files.
/// This is the fallback for the Svelte build's JS/CSS chunks.
async fn serve_static(uri: axum::http::Uri) -> impl IntoResponse {
    let path = uri.path().trim_start_matches('/');
    match crate::ui::get(path) {
        Some(file) => {
            let mime = mime_guess::from_path(path)
                .first_or_octet_stream()
                .to_string();
            (
                [(axum::http::header::CONTENT_TYPE, mime)],
                file.data.to_vec(),
            ).into_response()
        }
        None => {
            // SPA fallback — serve index.html for unknown paths
            index().await.into_response()
        }
    }
}

async fn setup_page() -> impl IntoResponse {
    let bytes = crate::ui::get("setup.html")
        .map(|f| f.data)
        .unwrap_or_default();
    axum::response::Html(String::from_utf8_lossy(&bytes).into_owned())
}

async fn serve_cert(State(state): State<AppState>) -> Result<Response> {
    let cert_path = state.config.cert.as_ref()
        .ok_or_else(|| ReelcastError::Scanner("No cert configured".into()))?;
    let bytes = tokio::fs::read(cert_path).await?;
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "application/x-pem-file"),
            (axum::http::header::CONTENT_DISPOSITION, "attachment; filename=\"reelcast.pem\""),
        ],
        bytes,
    ).into_response())
}

#[derive(Deserialize)]
struct SearchQuery {
    q: Option<String>,
}

#[derive(Serialize)]
struct MediaItem {
    id: String,
    title: String,
    year: Option<i64>,
    duration_secs: Option<i64>,
    size_bytes: i64,
    container: Option<String>,
    resolution: Option<String>,
    file_url: String,
    file_url_https: String,
    play_url: String,
    playlist_url: String,
    dir: String,      // parent directory path — for grouping/sorting
    filename: String, // original filename — for natural sort within dir
    series_key: Option<String>,
}

impl MediaItem {
    fn from_media(m: &MediaFile, base_url: &str, file_base: &str) -> Self {
        let resolution = match (m.width, m.height) {
            (Some(w), Some(h)) => Some(format!("{}x{}", w, h)),
            _ => None,
        };
        Self {
            file_url: {
                let ext = std::path::Path::new(&m.path)
                    .extension().and_then(|e| e.to_str()).unwrap_or("mkv");
                format!("{}/file/{}/{}.{}", file_base, m.id, urlenc(&m.title), ext)
            },
            file_url_https: {
                let ext = std::path::Path::new(&m.path)
                    .extension().and_then(|e| e.to_str()).unwrap_or("mkv");
                format!("{}/file/{}/{}.{}", base_url, m.id, urlenc(&m.title), ext)
            },
            play_url: format!("{}/play/{}", base_url, m.id),
            playlist_url: format!("{}/playlist/{}", base_url, m.id),
            dir: std::path::Path::new(&m.path)
                .parent().and_then(|p| p.to_str()).unwrap_or("").to_string(),
            filename: std::path::Path::new(&m.path)
                .file_name().and_then(|f| f.to_str()).unwrap_or("").to_string(),
            series_key: m.series_key.clone(),
            id: m.id.clone(),
            title: m.title.clone(),
            year: m.year,
            duration_secs: m.duration_secs,
            size_bytes: m.size_bytes,
            container: m.container.clone(),
            resolution,
        }
    }
}

#[derive(Serialize)]
struct RecentItem {
    media_id: String,
    title: String,
    played_at: i64,
    file_url: String,
    file_url_https: String,
    play_url: String,
}

async fn list_media(State(state): State<AppState>) -> Result<impl IntoResponse> {
    let base_url = base_url(&state.config);
    let files = state.media_cache.get().await;
    let file_base = file_base_url(&state.config);
    let items: Vec<_> = files.iter().map(|m| MediaItem::from_media(m, &base_url, &file_base)).collect();
    Ok(Json(items))
}

async fn search(
    State(state): State<AppState>,
    Query(params): Query<SearchQuery>,
) -> Result<impl IntoResponse> {
    let base_url = base_url(&state.config);
    let files = state.media_cache.get().await;
    let file_base = file_base_url(&state.config);
    let items: Vec<_> = match params.q.as_deref().filter(|q| !q.is_empty()) {
        Some(q) => {
            let q_lower = q.to_lowercase();
            files.iter()
                .filter(|m| m.title.to_lowercase().contains(&q_lower))
                .map(|m| MediaItem::from_media(m, &base_url, &file_base))
                .collect()
        }
        None => files.iter().map(|m| MediaItem::from_media(m, &base_url, &file_base)).collect(),
    };
    Ok(Json(items))
}

async fn recent_played(State(state): State<AppState>) -> Result<impl IntoResponse> {
    let base_url = base_url(&state.config);
    let rows = db::recent_plays(&state.pool, 20).await?;
    let file_base = file_base_url(&state.config);
    let items: Vec<_> = rows.into_iter().map(|r| RecentItem {
        file_url: format!("{}/file/{}/{}", file_base, r.media_id, urlenc(&r.title)),
        file_url_https: format!("{}/file/{}/{}", base_url, r.media_id, urlenc(&r.title)),
        play_url: format!("{}/play/{}", base_url, r.media_id),
        media_id: r.media_id,
        title: r.title,
        played_at: r.played_at,
    }).collect();
    Ok(Json(items))
}

async fn play_xspf(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response> {
    let m = get_media_or_404(&state, &id).await?;
    let _ = db::record_play(&state.pool, &m.id, &m.title).await;
    let base_url = base_url(&state.config);
    let disposition = format!("attachment; filename=\"{}.xspf\"", m.title);
    let playlist = vlc::xspf(&[m], &base_url);
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "application/xspf+xml"),
            (axum::http::header::CONTENT_DISPOSITION, disposition.as_str()),
        ],
        playlist,
    ).into_response())
}

async fn play_m3u(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response> {
    let m = get_media_or_404(&state, &id).await?;
    let _ = db::record_play(&state.pool, &m.id, &m.title).await;
    let base_url = base_url(&state.config);
    let disposition = format!("attachment; filename=\"{}.m3u\"", m.title);
    let playlist = vlc::m3u_single(&m, &base_url);
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "audio/x-mpegurl"),
            (axum::http::header::CONTENT_DISPOSITION, disposition.as_str()),
        ],
        playlist,
    ).into_response())
}

async fn serve_file(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    let m = get_media_or_404(&state, &id).await?;
    let path = std::path::PathBuf::from(&m.path);
    if !path.exists() {
        return Err(ReelcastError::MediaNotFound { id });
    }
    let mut req = axum::http::Request::builder()
        .body(axum::body::Body::empty())
        .unwrap();
    *req.headers_mut() = headers;
    ServeFile::new(&path)
        .oneshot(req)
        .await
        .map(|r| r.map(axum::body::Body::new).into_response())
        .map_err(|e| ReelcastError::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))
}

/// Same as serve_file but with a filename hint in the URL for VLC on macOS.
/// e.g. /file/<id>/Movie.Title.mkv — VLC uses the extension to identify format.
async fn serve_file_named(
    state: State<AppState>,
    Path((id, _name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    serve_file(state, Path(id), headers).await
}

/// Look up from cache first, fall back to DB for freshness
async fn get_media_or_404(state: &AppState, id: &str) -> Result<MediaFile> {
    let files = state.media_cache.get().await;
    if let Some(m) = files.iter().find(|m| m.id == id) {
        return Ok(m.clone());
    }
    db::get_by_id(&state.pool, id)
        .await?
        .ok_or_else(|| ReelcastError::MediaNotFound { id: id.to_string() })
}

fn urlenc(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn base_url(config: &Config) -> String {
    let host = crate::net::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| config.host.clone());
    format!("{}://{}:{}", config.scheme(), host, config.port)
}

/// File URLs always use plain HTTP — VLC doesn't trust self-signed certs.
/// When TLS is enabled, points to the dedicated HTTP media_port.
fn file_base_url(config: &Config) -> String {
    let host = crate::net::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| config.host.clone());
    let port = if config.tls_enabled() { config.media_port } else { config.port };
    format!("http://{}:{}", host, port)
}

// ── Control / SSE handlers ────────────────────────────────────────────────────

async fn control_page() -> impl IntoResponse {
    axum::response::Html(include_str!("../ui/control/index.html"))
}

async fn serve_qr(State(state): State<AppState>) -> impl IntoResponse {
    let base = base_url(&state.config);
    let control_url = format!("{}/control", base);
    let svg = crate::qr::svg_for_url(&control_url);
    ([(axum::http::header::CONTENT_TYPE, "image/svg+xml")], svg)
}

async fn list_sessions(State(state): State<AppState>) -> impl IntoResponse {
    let sessions = state.sessions.list();
    tracing::debug!("list_sessions: {} active", sessions.len());
    Json(sessions)
}

async fn update_playing(
    State(state): State<AppState>,
    Path(session): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let media_id = body["media_id"].as_str().unwrap_or("");
    let media_title = body["media_title"].as_str().unwrap_or("");
    tracing::debug!("update_playing: session={}, media={}", session, media_title);
    state.sessions.update_media(&session, media_id, media_title);
    StatusCode::OK
}

async fn update_position(
    State(state): State<AppState>,
    Path(session): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let position = body["position"].as_f64().unwrap_or(0.0);
    tracing::debug!("update_position: session={}, pos={}", session, position);
    state.sessions.update_position(&session, position);
    StatusCode::OK
}

async fn sse_events(
    State(state): State<AppState>,
    Path(session): Path<String>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    use axum::response::sse::{Event, KeepAlive, Sse};
    use tokio_stream::wrappers::BroadcastStream;
    use tokio_stream::StreamExt;
    use tokio::time::{interval, Duration};

    let client_ip = addr.ip().to_string();
    let client_name = params.get("client_name").cloned();
    let rx = state.sessions.register(session.clone(), client_ip, client_name);
    let sessions = state.sessions.clone();
    let session_for_heartbeat = session.clone();

    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(10));
        loop {
            ticker.tick().await;
            sessions.heartbeat(&session_for_heartbeat);
        }
    });

    let stream = BroadcastStream::new(rx)
        .filter_map(|msg| match msg {
            Ok(cmd) => {
                tracing::debug!("SSE sending cmd: {}", cmd.cmd);
                let data = serde_json::to_string(&cmd).unwrap_or_default();
                Some(Ok::<_, std::convert::Infallible>(Event::default().data(data)))
            }
            Err(e) => {
                tracing::warn!("SSE error: {}", e);
                None
            }
        });

    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn send_command(
    State(state): State<AppState>,
    Path(session): Path<String>,
    Json(cmd): Json<crate::sessions::PlayerCommand>,
) -> impl IntoResponse {
    let sessions = state.sessions.list();
    tracing::debug!("send_command: session={}, cmd={}, active_sessions={}", session, cmd.cmd, sessions.len());
    let sent = state.sessions.send_command(&session, cmd.clone());
    if sent {
        tracing::debug!("broadcast sent to session {}", session);
        StatusCode::OK
    } else {
        tracing::warn!("send_command: session {} not found", session);
        StatusCode::NOT_FOUND
    }
}
