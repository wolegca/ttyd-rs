use super::super::*;
use super::common::{test_state, test_state_with_basic_auth, test_state_with_token_auth};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

#[tokio::test]
async fn test_api_auth_basic_sessions_401_without_credentials() {
    let (config, app_state, api_state) = test_state_with_basic_auth();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/sessions")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_api_auth_basic_sessions_401_with_wrong_credentials() {
    use base64::Engine as _;

    let (config, app_state, api_state) = test_state_with_basic_auth();
    let app = create_router(&config, app_state, api_state);

    let creds = base64::engine::general_purpose::STANDARD.encode("admin:wrong");
    let req = Request::builder()
        .uri("/api/sessions")
        .header("authorization", format!("Basic {}", creds))
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_api_auth_basic_sessions_ok_with_correct_credentials() {
    use base64::Engine as _;

    let (config, app_state, api_state) = test_state_with_basic_auth();
    let app = create_router(&config, app_state, api_state);

    let creds = base64::engine::general_purpose::STANDARD.encode("admin:secret");
    let req = Request::builder()
        .uri("/api/sessions")
        .header("authorization", format!("Basic {}", creds))
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_api_auth_basic_stats_401_without_credentials() {
    let (config, app_state, api_state) = test_state_with_basic_auth();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/stats")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_api_auth_basic_delete_session_401_without_credentials() {
    let (config, app_state, api_state) = test_state_with_basic_auth();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .method("DELETE")
        .uri("/api/sessions/some-id")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_api_auth_token_sessions_401_without_credentials() {
    let (config, app_state, api_state) = test_state_with_token_auth();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/sessions")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_api_auth_token_sessions_401_with_wrong_token() {
    let (config, app_state, api_state) = test_state_with_token_auth();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/sessions")
        .header("authorization", "Bearer wrong-token")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_api_auth_token_sessions_ok_with_correct_token() {
    let (config, app_state, api_state) = test_state_with_token_auth();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/sessions")
        .header("authorization", "Bearer test-secret-token")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_api_auth_health_public_with_auth_configured() {
    let (config, app_state, api_state) = test_state_with_basic_auth();
    let app = create_router(&config, app_state, api_state);

    // /api/health should be accessible without credentials
    let req = Request::builder()
        .uri("/api/health")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_api_auth_config_public_with_auth_configured() {
    let (config, app_state, api_state) = test_state_with_basic_auth();
    let app = create_router(&config, app_state, api_state);

    // /api/config should be accessible without credentials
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

#[tokio::test]
async fn test_api_auth_no_auth_config_all_endpoints_open() {
    // When no auth is configured, all API endpoints should be accessible
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    for uri in ["/api/sessions", "/api/stats", "/api/health", "/api/config"] {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();

        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "Expected 200 for {}", uri);
    }
}
