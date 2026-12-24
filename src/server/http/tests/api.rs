use super::super::*;
use super::common::{test_state, test_state_with_basic_auth};
use crate::config::ValidationConfig;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

#[test]
fn test_router_creation() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let _app = create_router(&config, app_state, api_state);
}

// ── HTTP API integration tests ──────────────────────────────────

#[tokio::test]
async fn test_api_health_check() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/health")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert!(json["version"].is_string());
}

#[tokio::test]
async fn test_api_list_sessions_empty() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/sessions")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["total"], 0);
    assert!(json["sessions"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn test_api_get_session_not_found() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/sessions/nonexistent")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["error"].as_str().unwrap().contains("nonexistent"));
}

#[tokio::test]
async fn test_api_delete_session_not_found() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .method("DELETE")
        .uri("/api/sessions/nonexistent")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_api_stats() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/stats")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["total_sessions"], 0);
    assert_eq!(json["total_clients"], 0);
}

#[tokio::test]
async fn test_api_status() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/status")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["version"].is_string());
    assert!(json["uptime_seconds"].is_u64());
    assert_eq!(json["sessions"]["total"], 0);
    assert_eq!(json["sessions"]["clients"], 0);
    assert!(json["connections"]["max"].is_u64());
    // Process/host metrics may be absent on exotic /proc setups, but
    // the cpu_percent fields are always present (samplers start at 0)
    assert!(json["application"]["cpu_percent"].is_f64());
    assert!(json["server"]["cpu_percent"].is_f64());
}

#[tokio::test]
async fn test_api_status_401_without_credentials() {
    let (config, app_state, api_state) = test_state_with_basic_auth();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/status")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_no_cors_headers_by_default() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .method("OPTIONS")
        .uri("/api/health")
        .header("origin", "https://example.com")
        .header("access-control-request-method", "GET")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    // Without a CORS layer, no access-control-allow-origin header is set
    assert!(!resp.headers().contains_key("access-control-allow-origin"));
}

#[tokio::test]
async fn test_api_config_no_auth() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/config")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["auth_method"].is_null());
}

#[tokio::test]
async fn test_api_config_with_auth() {
    let mut config = Config::default();
    config.auth = Some(crate::config::AuthConfig {
        method: "basic".to_string(),
        username: Some("admin".to_string()),
        password: Some("secret".to_string()),
        token: None,
    });
    let session_manager = Arc::new(SessionManager::new(
        Duration::from_secs(3600),
        SessionMode::Isolated,
    ));
    let config_arc = Arc::new(config.clone());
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
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/config")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["auth_method"], "basic");
}
