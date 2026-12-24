/// HTTP server implementation using axum
use crate::assets::Assets;
use crate::audit::AuditLogger;
use crate::config::Config;
use crate::rate_limit::RateLimiter;
use crate::server::api::ApiState;
use crate::server::websocket::AppState;
use crate::session::{SessionManager, SessionMode};
use axum::middleware::Next;
use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{StatusCode, Uri, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// Start the HTTP/WebSocket server.
///
/// `bound_port_tx` optionally receives the actually-bound port after the
/// listener is created — useful when the config binds to port 0 (e.g. tests).
pub async fn start_server(
    config: Config,
    bound_port_tx: Option<tokio::sync::oneshot::Sender<u16>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let audit_logger = AuditLogger::new(config.audit.log_file.clone(), config.audit.enabled);
    if config.audit.enabled {
        audit_logger.prepare().await.map_err(|e| {
            format!("audit logging is enabled but its log file cannot be prepared: {e}")
        })?;
    }
    let validation = config.validation.clone();
    let rate_limiter = RateLimiter::new(
        config.rate_limit.max_requests,
        config.rate_limit.window_seconds,
    );

    // Parse session mode
    let session_mode: SessionMode = config.session.mode.parse()?;

    // Create session manager
    let session_manager = Arc::new(
        SessionManager::new(Duration::from_secs(config.session.timeout), session_mode)
            .with_reconnect_window(Duration::from_secs(config.session.reconnect_window)),
    );

    let shutdown_token = CancellationToken::new();

    // Build the WebSocket authenticator once at startup: Argon2 password
    // hashing is expensive (~100 ms) and must never run per connection.
    // A build failure is logged here; `AppState.auth_method` stays `None`
    // and the WS auth path fails closed (rejects every connection).
    let ws_auth_method = config.auth.as_ref().and_then(|auth_config| {
        match crate::server::websocket::AuthMethod::build(auth_config) {
            Ok(method) => Some(Arc::new(method)),
            Err(reason) => {
                error!("Failed to build WebSocket authenticator: {}", reason);
                None
            }
        }
    });

    // Dedicated limiter for file endpoints (see AppState::file_rate_limiter).
    let file_rate_limiter = Arc::new(RateLimiter::new(
        config.rate_limit.max_requests,
        config.rate_limit.window_seconds,
    ));

    let app_state = AppState {
        config: Arc::new(config.clone()),
        audit_logger: Arc::new(audit_logger),
        validation: Arc::new(validation),
        rate_limiter: Arc::new(rate_limiter.clone()),
        session_manager: session_manager.clone(),
        shutdown_token: shutdown_token.clone(),
        active_connections: Arc::new(AtomicUsize::new(0)),
        auth_method: ws_auth_method,
        file_rate_limiter: file_rate_limiter.clone(),
        file_transfer_config: Arc::new(config.file_transfer.clone()),
    };

    // Status endpoint state: shares the live connection counter with
    // AppState so the numbers cannot diverge, and carries the CPU samplers'
    // milli-percent slots plus the server start instant (uptime).
    let status_state = crate::server::status::StatusState {
        active_connections: app_state.active_connections.clone(),
        started_at: std::time::Instant::now(),
        cpu_percent_milli: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        host_cpu_percent_milli: Arc::new(std::sync::atomic::AtomicU32::new(0)),
    };
    // Background CPU sampler (process + host) for /api/status (aborted on
    // shutdown below, same pattern as the limiter/session cleanup tasks).
    let cpu_sampler_task = crate::server::status::spawn_cpu_sampler(
        status_state.cpu_percent_milli.clone(),
        status_state.host_cpu_percent_milli.clone(),
    );

    let api_state = ApiState {
        session_manager: session_manager.clone(),
        config: Arc::new(config.clone()),
        status: status_state,
    };

    // Spawn cleanup task for both rate limiters
    let cleanup_limiter = rate_limiter.clone();
    let cleanup_file_limiter = file_rate_limiter.clone();
    let limiter_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(300)); // Cleanup every 5 minutes
        loop {
            interval.tick().await;
            cleanup_limiter.cleanup().await;
            cleanup_file_limiter.cleanup().await;
        }
    });

    // Spawn cleanup task for sessions
    let cleanup_manager = session_manager.clone();
    let session_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            let cleaned = cleanup_manager.cleanup_inactive().await;
            if cleaned > 0 {
                info!("Cleaned up {} inactive sessions", cleaned);
            }
        }
    });

    let app = create_router(&config, app_state, api_state);
    let addr = config.bind;

    info!("Listening on {} — ws://{}/ws", addr, addr);
    info!(
        "Auth: {}  |  Audit: {}  |  Rate limit: {}/{}s",
        if config.auth.is_some() { "on" } else { "off" },
        if config.audit.enabled { "on" } else { "off" },
        config.rate_limit.max_requests,
        config.rate_limit.window_seconds,
    );
    info!(
        "Sessions: mode={}, timeout={}s  |  Compression: {}",
        config.session.mode,
        config.session.timeout,
        if config.compression.enabled {
            format!("gzip level {}", config.compression.level)
        } else {
            "off".to_string()
        },
    );

    // Spawn task to cancel token when shutdown signal is received.
    // This must happen before with_graceful_shutdown so that WebSocket handlers
    // can break out of their message loops and complete.
    let token_for_signal = shutdown_token.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        token_for_signal.cancel();
    });

    let listener = tokio::net::TcpListener::bind(addr).await?;
    // Report the actually-bound port back to the caller. Essential when the
    // config uses port 0 (OS-assigned) — e.g. integration tests.
    if let Some(port_tx) = bound_port_tx
        && let Ok(local) = listener.local_addr()
    {
        let _ = port_tx.send(local.port());
    }
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move { shutdown_token.cancelled().await })
    .await?;

    info!("Server stopped, cleaning up sessions...");
    session_manager.shutdown().await;

    // Abort background tasks so the tokio runtime can shut down cleanly
    limiter_task.abort();
    session_task.abort();
    cpu_sampler_task.abort();

    info!("Shutdown complete");

    Ok(())
}

/// Wait for a shutdown signal (SIGINT or SIGTERM)
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            error!("Failed to listen for Ctrl+C: {}", e);
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(e) => {
                error!("Failed to listen for SIGTERM: {}", e);
                // Block forever so this branch never resolves
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("Received SIGINT (Ctrl+C), shutting down..."),
        _ = terminate => info!("Received SIGTERM, shutting down..."),
    }
}

/// Middleware: per-client-IP rate limiting for the file transfer endpoints.
///
/// Uses a dedicated [`RateLimiter`] (`AppState::file_rate_limiter`) so file
/// browsing cannot exhaust the WebSocket auth budget (and vice versa). The
/// rate-limit key is built with the same `build_rate_limit_key` logic as the
/// WebSocket auth path, so `trust_proxy` deployments mix in the unforgeable
/// socket address — keeping the two paths consistent and stopping a
/// directly-connected client from forging another client's bucket with a
/// spoofed header.
async fn file_rate_limit_middleware(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Result<Response, (StatusCode, axum::Json<super::api::ErrorResponse>)> {
    let (remote_addr, client_key) =
        super::client_ip::client_rate_limit_key(&headers, addr.ip(), state.config.trust_proxy);

    if let Err(retry_after) = state.file_rate_limiter.check(&client_key).await {
        warn!(
            "Rate limit exceeded for {} on file transfer endpoint (retry after {}s)",
            remote_addr,
            retry_after.as_secs()
        );
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(super::api::ErrorResponse {
                error: format!(
                    "Rate limit exceeded. Try again in {} seconds",
                    retry_after.as_secs()
                ),
            }),
        ));
    }

    Ok(next.run(request).await)
}

/// Create the axum router with all routes
fn create_router(config: &Config, app_state: AppState, api_state: ApiState) -> Router {
    // Public API routes (no auth required)
    let public_api = Router::new()
        .route("/api/health", get(super::api::health_check))
        .route(
            "/api/config",
            get(super::api::get_config).with_state(api_state.clone()),
        );

    // Protected API routes (auth required when configured)
    let protected_api = Router::new()
        .route(
            "/api/sessions",
            get(super::api::list_sessions).with_state(api_state.clone()),
        )
        .route(
            "/api/sessions/{id}",
            get(super::api::get_session)
                .delete(super::api::delete_session)
                .with_state(api_state.clone()),
        )
        .route(
            "/api/stats",
            get(super::api::get_stats).with_state(api_state.clone()),
        )
        .route(
            "/api/status",
            get(super::status::get_status).with_state(api_state.clone()),
        );

    // File transfer routes (conditionally enabled)
    let protected_api = if config.file_transfer.enabled {
        let file_state = super::files::FileTransferState {
            config: Arc::new(config.file_transfer.clone()),
            session_manager: app_state.session_manager.clone(),
        };
        // The upload route needs a larger body limit than axum's 2MB default.
        // We set it to max_upload_size since we do our own incremental checking.
        let upload_router = Router::new()
            .route(
                "/api/files/upload",
                post(super::files::upload_file).with_state(file_state.clone()),
            )
            .layer(axum::extract::DefaultBodyLimit::max(
                config.file_transfer.max_upload_size,
            ));
        let other_file_routes = Router::new()
            .route(
                "/api/files/download",
                get(super::files::download_file).with_state(file_state.clone()),
            )
            .route(
                "/api/files/list",
                get(super::files::list_files).with_state(file_state),
            );
        // Rate-limit file endpoints per client IP. Without this, an
        // authenticated (or, when auth is disabled, unauthenticated) client
        // could hammer downloads or repeatedly upload large files to
        // exhaust bandwidth and disk. Uses the same limiter and real-IP
        // extraction as the WebSocket auth path.
        let rate_limit_state = app_state.clone();
        let file_router =
            upload_router
                .merge(other_file_routes)
                .layer(middleware::from_fn_with_state(
                    rate_limit_state,
                    file_rate_limit_middleware,
                ));
        protected_api.merge(file_router)
    } else {
        protected_api
    };

    // Apply auth middleware to protected routes when auth is configured.
    // Reuses the authenticator already built once at startup
    // (`app_state.auth_method`) — no second Argon2 hash pass.
    let protected_api = if config.auth.is_some() {
        let auth: Option<Arc<dyn crate::auth::Authenticator>> =
            app_state.auth_method.as_deref().map(|method| {
                let a: Arc<dyn crate::auth::Authenticator> = match method {
                    crate::server::websocket::AuthMethod::Basic { validator, .. } => {
                        Arc::new(validator.clone())
                    }
                    crate::server::websocket::AuthMethod::Token { validator } => {
                        Arc::new(validator.clone())
                    }
                };
                a
            });
        let auth_state = super::api::ApiAuthState { auth };
        protected_api.layer(middleware::from_fn_with_state(
            auth_state,
            super::api::api_auth_middleware,
        ))
    } else {
        protected_api
    };

    // Static asset routes (index page + embedded fallback files).
    // Gzip compression is applied only to these routes — API and WebSocket
    // responses are intentionally left uncompressed.
    let mut static_router = Router::new()
        .route("/", get(index_handler))
        .fallback(static_handler);

    if config.compression.enabled {
        // Skip compression for already-compressed formats (fonts, icons) —
        // gzipping them wastes CPU and can even increase size.
        static_router = static_router.layer(
            tower_http::compression::CompressionLayer::new()
                .quality(tower_http::compression::CompressionLevel::Precise(
                    config.compression.level as i32,
                ))
                .compress_when(
                    |_status: axum::http::StatusCode,
                     _version: axum::http::Version,
                     headers: &axum::http::HeaderMap,
                     _extensions: &axum::http::Extensions| {
                        let content_type = headers
                            .get(header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        !content_type.starts_with("font/") && content_type != "image/x-icon"
                    },
                ),
        );
    }

    Router::new()
        .route("/ws", get(super::websocket::websocket_handler))
        .merge(public_api)
        .merge(protected_api)
        .merge(static_router)
        .with_state(app_state)
}

/// Handler for the index page
async fn index_handler() -> impl IntoResponse {
    static_handler(Uri::from_static("/index.html")).await
}

/// Content-Security-Policy for the embedded frontend.
///
/// The page only loads same-origin resources (xterm.js, fonts, CSS) and makes
/// same-origin WebSocket/fetch/XHR calls, so a strict policy is safe. Inline
/// `<script>` and `<style>` blocks in index.html require `'unsafe-inline'`.
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'";

/// Handler for embedded static files
async fn static_handler(uri: Uri) -> impl IntoResponse {
    let raw_path = uri.path().trim_start_matches('/');

    // Default to index.html for root
    let path = if raw_path.is_empty() {
        "index.html"
    } else {
        raw_path
    };

    // Reject path traversal attempts explicitly. rust_embed does a map lookup
    // so this cannot escape the embedded set, but being explicit keeps intent
    // clear and avoids serving anything unexpected.
    if path.split('/').any(|segment| segment == "..") {
        return not_found_response();
    }

    match Assets::get(path) {
        Some(content) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();

            // Vendor assets are embedded at compile time and only change when
            // the binary is rebuilt, so they can be cached aggressively. The
            // index page is revalidated on every load so clients pick up a new
            // entry point after an upgrade.
            let is_vendor = path.starts_with("vendor/");
            let cache_control = if is_vendor {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };

            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime.as_ref())
                .header(header::CACHE_CONTROL, cache_control)
                .header(header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY)
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .header(header::REFERRER_POLICY, "no-referrer")
                .body(Body::from(content.data))
                .ok()
                .unwrap_or_else(|| {
                    Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::empty())
                        .unwrap_or_default()
                })
        }
        None => not_found_response(),
    }
}

/// Build a 404 response with an explicit text/plain content type.
fn not_found_response() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from("404 Not Found"))
        .ok()
        .unwrap_or_else(|| {
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::empty())
                .unwrap_or_default()
        })
}

#[cfg(test)]
mod tests;
