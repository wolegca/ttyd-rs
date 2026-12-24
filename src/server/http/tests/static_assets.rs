use super::super::*;
use super::common::test_state;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

#[tokio::test]
async fn test_static_not_found() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/nonexistent/file.txt")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ── Compression tests ───────────────────────────────────────────

#[tokio::test]
async fn test_static_index_gzip_when_requested() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/")
        .header("accept-encoding", "gzip")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let vary = resp
        .headers()
        .get("vary")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        vary.to_ascii_lowercase().contains("accept-encoding"),
        "Vary header should include Accept-Encoding, got: {vary}"
    );

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(!body.is_empty());

    // Compressed body must be smaller than the embedded original
    let original = crate::assets::Assets::get("index.html")
        .map(|f| f.data.len())
        .unwrap_or(0);
    assert!(
        body.len() < original,
        "compressed body ({}) should be smaller than original ({})",
        body.len(),
        original
    );
}

#[tokio::test]
async fn test_static_no_gzip_when_not_requested() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/vendor/scripts/xterm.css")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get("content-encoding").is_none());
}

#[tokio::test]
async fn test_static_gzip_body_is_valid() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/vendor/scripts/xterm.js")
        .header("accept-encoding", "gzip")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();

    // Decompress and verify it matches the embedded original byte-for-byte
    let mut decoder = flate2::read::GzDecoder::new(&body[..]);
    let mut decompressed = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decompressed).unwrap();

    let original = crate::assets::Assets::get("vendor/scripts/xterm.js")
        .map(|f| f.data)
        .unwrap_or_default();
    assert_eq!(original, decompressed);
}

#[tokio::test]
async fn test_compression_disabled_in_config() {
    let mut config = Config::default();
    config.compression.enabled = false;
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/")
        .header("accept-encoding", "gzip")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get("content-encoding").is_none());
}

#[tokio::test]
async fn test_api_not_compressed() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/api/health")
        .header("accept-encoding", "gzip")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().get("content-encoding").is_none(),
        "API responses must not be compressed"
    );
}

// ── Static asset header tests ───────────────────────────────────

#[tokio::test]
async fn test_static_font_not_gzipped() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/vendor/fonts/0xProtoNerdFontMono-Regular.woff2")
        .header("accept-encoding", "gzip")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("font/woff2")
    );
    // Already-compressed fonts must NOT be gzipped again.
    assert!(
        resp.headers().get("content-encoding").is_none(),
        "woff2 fonts must not be compressed, got: {:?}",
        resp.headers().get("content-encoding")
    );
}

#[tokio::test]
async fn test_static_cache_headers() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    // Vendor assets are immutable (embedded at compile time).
    let req = Request::builder()
        .uri("/vendor/scripts/xterm.js")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=31536000, immutable")
    );

    // The index page is revalidated on every load.
    let req = Request::builder().uri("/").body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
}

#[tokio::test]
async fn test_static_security_headers() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder().uri("/").body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let csp = resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        csp.contains("default-src 'self'"),
        "CSP should restrict to same-origin, got: {csp}"
    );
    assert!(
        csp.contains("connect-src 'self'"),
        "CSP should allow same-origin connections, got: {csp}"
    );
    assert_eq!(
        resp.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        resp.headers()
            .get("referrer-policy")
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
}

#[tokio::test]
async fn test_static_path_traversal_rejected() {
    let config = Config::default();
    let (app_state, api_state) = test_state();
    let app = create_router(&config, app_state, api_state);

    let req = Request::builder()
        .uri("/../etc/passwd")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
}
