use super::super::*;
use crate::config::ValidationConfig;

/// Build test AppState and ApiState with default config
pub(super) fn test_state() -> (AppState, ApiState) {
    let config = Config::default();
    let session_manager = Arc::new(SessionManager::new(
        Duration::from_secs(3600),
        SessionMode::Isolated,
    ));
    let config_arc = Arc::new(config);

    let app_state = AppState {
        config: config_arc.clone(),
        audit_logger: Arc::new(AuditLogger::new(None, false)),
        validation: Arc::new(ValidationConfig::default()),
        rate_limiter: Arc::new(RateLimiter::default()),
        session_manager: session_manager.clone(),
        shutdown_token: CancellationToken::new(),
        active_connections: Arc::new(AtomicUsize::new(0)),
        auth_method: None,
        file_rate_limiter: Arc::new(RateLimiter::new(10, 60)),
        file_transfer_config: Arc::new(config_arc.file_transfer.clone()),
    };

    let api_state = ApiState {
        session_manager,
        config: config_arc,
        status: crate::server::status::StatusState::new(),
    };
    (app_state, api_state)
}

/// Build test AppState and ApiState with basic auth configured
pub(super) fn test_state_with_basic_auth() -> (Config, AppState, ApiState) {
    let mut config = Config::default();
    config.auth = Some(crate::config::AuthConfig {
        method: "basic".to_string(),
        username: Some("admin".to_string()),
        password: Some("secret".to_string()),
        token: None,
    });
    build_auth_test_state(config)
}

/// Build test AppState and ApiState with token auth configured
pub(super) fn test_state_with_token_auth() -> (Config, AppState, ApiState) {
    let mut config = Config::default();
    config.auth = Some(crate::config::AuthConfig {
        method: "token".to_string(),
        username: None,
        password: None,
        token: Some("test-secret-token".to_string()),
    });
    build_auth_test_state(config)
}

/// Shared builder for auth test states: constructs the pre-built
/// authenticator the same way startup does (L12 — the router now reads
/// it from `AppState.auth_method` instead of re-hashing the config).
pub(super) fn build_auth_test_state(config: Config) -> (Config, AppState, ApiState) {
    let session_manager = Arc::new(SessionManager::new(
        Duration::from_secs(3600),
        SessionMode::Isolated,
    ));
    let config_arc = Arc::new(config.clone());

    let auth_method = config.auth.as_ref().and_then(|auth_config| {
        match crate::server::websocket::AuthMethod::build(auth_config) {
            Ok(method) => Some(Arc::new(method)),
            Err(_) => None,
        }
    });

    let app_state = AppState {
        config: config_arc.clone(),
        audit_logger: Arc::new(AuditLogger::new(None, false)),
        validation: Arc::new(ValidationConfig::default()),
        rate_limiter: Arc::new(RateLimiter::default()),
        session_manager: session_manager.clone(),
        shutdown_token: CancellationToken::new(),
        active_connections: Arc::new(AtomicUsize::new(0)),
        auth_method,
        file_rate_limiter: Arc::new(RateLimiter::new(10, 60)),
        file_transfer_config: Arc::new(config_arc.file_transfer.clone()),
    };

    let api_state = ApiState {
        session_manager,
        config: config_arc,
        status: crate::server::status::StatusState::new(),
    };
    (config, app_state, api_state)
}

/// Helper: start server on a random port, return the bound address
pub(super) async fn start_test_server(config: Config) -> SocketAddr {
    let audit_logger = AuditLogger::new(config.audit.log_file.clone(), config.audit.enabled);
    let validation = config.validation.clone();
    let rate_limiter = RateLimiter::new(
        config.rate_limit.max_requests,
        config.rate_limit.window_seconds,
    );
    let session_mode: SessionMode = config.session.mode.parse().unwrap();
    let session_manager = Arc::new(SessionManager::new(
        Duration::from_secs(config.session.timeout),
        session_mode,
    ));
    let shutdown_token = CancellationToken::new();

    // Build the WebSocket authenticator the same way start_server does.
    let ws_auth_method = config.auth.as_ref().and_then(|auth_config| {
        crate::server::websocket::AuthMethod::build(auth_config)
            .ok()
            .map(Arc::new)
    });

    let app_state = AppState {
        config: Arc::new(config.clone()),
        audit_logger: Arc::new(audit_logger),
        validation: Arc::new(validation),
        rate_limiter: Arc::new(rate_limiter),
        file_rate_limiter: Arc::new(RateLimiter::new(10, 60)),
        session_manager: session_manager.clone(),
        shutdown_token: shutdown_token.clone(),
        active_connections: Arc::new(AtomicUsize::new(0)),
        auth_method: ws_auth_method,
        file_transfer_config: Arc::new(config.file_transfer.clone()),
    };
    let api_state = ApiState {
        session_manager,
        config: Arc::new(config.clone()),
        status: crate::server::status::StatusState::new(),
    };

    let app = create_router(&config, app_state, api_state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { shutdown_token.cancelled().await })
        .await
        .unwrap();
    });

    // Give the server a moment to start
    tokio::time::sleep(Duration::from_millis(50)).await;
    addr
}

/// Helper: read one WebSocket text message and parse it as JSON
pub(super) async fn read_ws_msg(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> serde_json::Value {
    use futures::StreamExt;
    let msg = ws.next().await.unwrap().unwrap();
    let text = msg.into_text().unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Helper: send a JSON message over WebSocket
pub(super) async fn send_ws_msg(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    msg: &serde_json::Value,
) {
    use futures::SinkExt;
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        msg.to_string().into(),
    ))
    .await
    .unwrap();
}

pub(super) type TestWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Read messages until a non-`output` frame arrives.
///
/// After `ready` the shell emits its prompt/echo asynchronously as
/// `output` frames, which would otherwise race the message under test.
pub(super) async fn read_ws_msg_skip_output(ws: &mut TestWs) -> serde_json::Value {
    use futures::StreamExt;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let msg = ws.next().await.unwrap().unwrap();
            let parsed: serde_json::Value =
                serde_json::from_str(&msg.into_text().unwrap()).unwrap();
            if parsed["type"] != "output" {
                return parsed;
            }
        }
    })
    .await
    .expect("timed out waiting for a non-output message")
}
