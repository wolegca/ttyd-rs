use super::super::*;
use super::common::{read_ws_msg, send_ws_msg, start_test_server};

// ── WebSocket integration tests ─────────────────────────────────

#[tokio::test]
async fn test_max_connections_rejected_at_zero() {
    let config = Config {
        max_connections: 0, // Set limit to 0 to force rejection
        ..Default::default()
    };
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);
    let result = tokio_tungstenite::connect_async(&url).await;

    // Connection should be rejected with 503
    assert!(result.is_err(), "Expected connection to be rejected");
}

#[tokio::test]
async fn test_max_connections_allowed_under_limit() {
    let config = Config {
        max_connections: 10,
        ..Default::default()
    };
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    // Connection should succeed, send resize to get ready
    let resize = serde_json::json!({
        "type": "resize",
        "data": { "cols": 80, "rows": 24 }
    });
    send_ws_msg(&mut ws, &resize).await;
    let ready = read_ws_msg(&mut ws).await;
    assert_eq!(ready["type"], "ready");

    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn test_max_connections_rejected_at_limit() {
    let config = Config {
        max_connections: 1,
        ..Default::default()
    };
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);

    // First connection should succeed
    let (mut ws1, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let resize = serde_json::json!({
        "type": "resize",
        "data": { "cols": 80, "rows": 24 }
    });
    send_ws_msg(&mut ws1, &resize).await;
    let ready = read_ws_msg(&mut ws1).await;
    assert_eq!(ready["type"], "ready");

    // Second connection should be rejected
    let result = tokio_tungstenite::connect_async(&url).await;
    assert!(result.is_err(), "Expected second connection to be rejected");

    ws1.close(None).await.unwrap();
}

#[tokio::test]
async fn test_max_connections_reopens_after_close() {
    let config = Config {
        max_connections: 1,
        ..Default::default()
    };
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);

    // First connection
    let (mut ws1, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let resize = serde_json::json!({
        "type": "resize",
        "data": { "cols": 80, "rows": 24 }
    });
    send_ws_msg(&mut ws1, &resize).await;
    let ready = read_ws_msg(&mut ws1).await;
    assert_eq!(ready["type"], "ready");

    // Second connection should be rejected while first is open
    let result = tokio_tungstenite::connect_async(&url).await;
    assert!(result.is_err(), "Expected second connection to be rejected");

    // Close first connection
    ws1.close(None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // New connection should succeed after close
    let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let resize = serde_json::json!({
        "type": "resize",
        "data": { "cols": 80, "rows": 24 }
    });
    send_ws_msg(&mut ws2, &resize).await;
    let ready = read_ws_msg(&mut ws2).await;
    assert_eq!(ready["type"], "ready");

    ws2.close(None).await.unwrap();
}

#[tokio::test]
async fn test_websocket_no_auth_flow() {
    let config = Config::default();
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    // Send resize
    let resize = serde_json::json!({
        "type": "resize",
        "data": { "cols": 80, "rows": 24 }
    });
    send_ws_msg(&mut ws, &resize).await;

    // Receive ready
    let ready = read_ws_msg(&mut ws).await;
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["data"]["cols"], 80);
    assert_eq!(ready["data"]["rows"], 24);
    assert!(!ready["data"]["readonly"].as_bool().unwrap());
    let _session_id = ready["data"]["session_id"].as_str().unwrap().to_string();

    // Send input
    let input = serde_json::json!({
        "type": "input",
        "data": { "payload": "echo hello\n" }
    });
    send_ws_msg(&mut ws, &input).await;

    // Collect output until we see "hello" or timeout
    let found = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let msg = read_ws_msg(&mut ws).await;
            if msg["type"] == "output" {
                let payload = msg["data"]["payload"].as_str().unwrap();
                if payload.contains("hello") {
                    return true;
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(found, "Expected output containing 'hello'");

    // Ping/pong
    let ping = serde_json::json!({
        "type": "ping",
        "data": { "timestamp": 12345 }
    });
    send_ws_msg(&mut ws, &ping).await;

    let pong = read_ws_msg(&mut ws).await;
    assert_eq!(pong["type"], "pong");
    assert_eq!(pong["data"]["timestamp"], 12345);

    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn test_websocket_basic_auth_success() {
    use base64::Engine as _;

    let mut config = Config::default();
    config.auth = Some(crate::config::AuthConfig {
        method: "basic".to_string(),
        username: Some("admin".to_string()),
        password: Some("secret".to_string()),
        token: None,
    });
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    // Send auth
    let creds = base64::engine::general_purpose::STANDARD.encode("admin:secret");
    let auth = serde_json::json!({
        "type": "auth",
        "data": { "method": "basic", "credentials": creds }
    });
    send_ws_msg(&mut ws, &auth).await;

    // Receive auth_ok
    let auth_ok = read_ws_msg(&mut ws).await;
    assert_eq!(auth_ok["type"], "auth_ok");
    assert!(!auth_ok["data"]["readonly"].as_bool().unwrap());

    // Continue with resize → ready
    let resize = serde_json::json!({
        "type": "resize",
        "data": { "cols": 80, "rows": 24 }
    });
    send_ws_msg(&mut ws, &resize).await;

    let ready = read_ws_msg(&mut ws).await;
    assert_eq!(ready["type"], "ready");

    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn test_websocket_basic_auth_failure() {
    use base64::Engine as _;

    let mut config = Config::default();
    config.auth = Some(crate::config::AuthConfig {
        method: "basic".to_string(),
        username: Some("admin".to_string()),
        password: Some("secret".to_string()),
        token: None,
    });
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    // Send auth with wrong password
    let creds = base64::engine::general_purpose::STANDARD.encode("admin:wrong");
    let auth = serde_json::json!({
        "type": "auth",
        "data": { "method": "basic", "credentials": creds }
    });
    send_ws_msg(&mut ws, &auth).await;

    // Should receive auth_fail
    let auth_fail = read_ws_msg(&mut ws).await;
    assert_eq!(auth_fail["type"], "auth_fail");
    assert!(
        auth_fail["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("Invalid")
    );

    // Connection should close after auth failure
    use futures::StreamExt;
    let next = ws.next().await;
    assert!(next.is_none() || next.unwrap().is_err());
}

#[tokio::test]
async fn test_websocket_token_auth_success() {
    // Token may contain arbitrary characters (e.g. -, _, .) since
    // validate_token_credentials only checks length, not charset.
    let token = "my-secret_token.v2";

    let mut config = Config::default();
    config.auth = Some(crate::config::AuthConfig {
        method: "token".to_string(),
        username: None,
        password: None,
        token: Some(token.to_string()),
    });
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    // Send auth with valid token
    let auth = serde_json::json!({
        "type": "auth",
        "data": { "method": "token", "credentials": token }
    });
    send_ws_msg(&mut ws, &auth).await;

    // Should receive auth_ok
    let auth_ok = read_ws_msg(&mut ws).await;
    assert_eq!(auth_ok["type"], "auth_ok");

    // Continue with resize → ready
    let resize = serde_json::json!({
        "type": "resize",
        "data": { "cols": 120, "rows": 40 }
    });
    send_ws_msg(&mut ws, &resize).await;

    let ready = read_ws_msg(&mut ws).await;
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["data"]["cols"], 120);
    assert_eq!(ready["data"]["rows"], 40);

    ws.close(None).await.unwrap();
}

/// PTY output bursts are coalesced into fewer messages; the key
/// property is that every byte still arrives intact and in order.
///
/// Uses `seq -s ,` (comma-separated, no newlines) so the output is
/// deterministic and unaffected by the PTY line discipline (OPOST/ONLCR
/// would rewrite `\n` to `\r\n` for a non-raw-mode child).
#[tokio::test]
#[allow(clippy::panic)]
async fn test_output_coalescing_delivers_all_data() {
    let config = Config {
        command: vec![
            "seq".to_string(),
            "-s".to_string(),
            ",".to_string(),
            "1".to_string(),
            "1000".to_string(),
        ],
        ..Config::default()
    };
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    let resize = serde_json::json!({
        "type": "resize",
        "data": { "cols": 120, "rows": 40 }
    });
    send_ws_msg(&mut ws, &resize).await;

    let numbers: String = (1..=1000)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let mut got = String::new();
    loop {
        let msg = read_ws_msg(&mut ws).await;
        let msg_type = msg["type"].as_str().unwrap();
        match msg_type {
            "ready" => {}
            "output" => {
                got.push_str(msg["data"]["payload"].as_str().unwrap());
                if got.contains("1000") {
                    break;
                }
            }
            "disconnect" => break,
            other => panic!("unexpected message: {other}"),
        }
    }

    // Coalescing must not lose or reorder any output byte. (seq emits a
    // trailing newline which the PTY line discipline may rewrite to
    // \r\n, so assert on the number sequence prefix.)
    assert!(
        got.starts_with(&numbers),
        "expected the full number sequence at the start of {} bytes of output",
        got.len()
    );
}

/// A normal session must also log `connection_closed`, with the
/// client-closed reason (previously this event was hardcoded to
/// "normal closure" even on timeout/shutdown/error).
#[tokio::test]
async fn test_audit_logs_connection_closed_on_normal_close() {
    let dir = std::env::temp_dir().join("ttyd-rs-audit-normal-ws");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log_path = dir.join("audit.log");

    let mut config = Config::default();
    config.audit = crate::config::AuditConfig {
        enabled: true,
        log_file: Some(log_path.clone()),
    };
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    // resize → ready, then close the session normally
    let resize = serde_json::json!({
        "type": "resize",
        "data": { "cols": 120, "rows": 40 }
    });
    send_ws_msg(&mut ws, &resize).await;
    let ready = read_ws_msg(&mut ws).await;
    assert_eq!(ready["type"], "ready");

    ws.close(None).await.unwrap();

    // Let the audit write flush before reading the file
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let content = std::fs::read_to_string(&log_path).unwrap();

    assert!(content.contains("connection_opened"));
    assert!(content.contains("session_started"));
    assert!(content.contains("connection_closed"));
    assert!(content.contains("client closed the connection"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// The audit log must record a `connection_closed` event even when
/// authentication fails (previously the close event was only logged on
/// the happy path), carrying the actual reason.
#[tokio::test]
async fn test_audit_logs_connection_closed_on_auth_failure() {
    let dir = std::env::temp_dir().join("ttyd-rs-audit-authfail-ws");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log_path = dir.join("audit.log");

    let mut config = Config::default();
    config.auth = Some(crate::config::AuthConfig {
        method: "basic".to_string(),
        username: Some("admin".to_string()),
        password: Some("secret".to_string()),
        token: None,
    });
    config.audit = crate::config::AuditConfig {
        enabled: true,
        log_file: Some(log_path.clone()),
    };
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    // Send auth with a wrong password → auth_fail, then the server closes
    use base64::Engine as _;
    let creds = base64::engine::general_purpose::STANDARD.encode("admin:wrong-password");
    let auth = serde_json::json!({
        "type": "auth",
        "data": { "method": "basic", "credentials": creds }
    });
    send_ws_msg(&mut ws, &auth).await;
    let auth_fail = read_ws_msg(&mut ws).await;
    assert_eq!(auth_fail["type"], "auth_fail");

    // Let the audit write flush before reading the file
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let content = std::fs::read_to_string(&log_path).unwrap();

    assert!(content.contains("connection_opened"));
    assert!(content.contains("auth_failure"));
    assert!(content.contains("connection_closed"));
    assert!(content.contains("authentication failed"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// The audit log must also record `connection_closed` (with the
/// handshake-failed reason) when the client sends an invalid terminal
/// size during the handshake.
#[tokio::test]
async fn test_audit_logs_connection_closed_on_handshake_failure() {
    let dir = std::env::temp_dir().join("ttyd-rs-audit-handshake-ws");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log_path = dir.join("audit.log");

    let mut config = Config::default();
    config.audit = crate::config::AuditConfig {
        enabled: true,
        log_file: Some(log_path.clone()),
    };
    let addr = start_test_server(config).await;

    let url = format!("ws://{}/ws", addr);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    // Below the minimum allowed size (default min_cols = 10)
    let resize = serde_json::json!({
        "type": "resize",
        "data": { "cols": 5, "rows": 24 }
    });
    send_ws_msg(&mut ws, &resize).await;
    let err = read_ws_msg(&mut ws).await;
    assert_eq!(err["type"], "error");
    assert_eq!(err["data"]["code"], "INVALID_SIZE");
    // A handshake-stage size failure terminates the connection, so it is
    // reported as fatal (unlike a rejected resize after `ready`).
    assert!(err["data"]["fatal"].as_bool().unwrap());

    // Let the audit write flush before reading the file
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let content = std::fs::read_to_string(&log_path).unwrap();

    assert!(content.contains("connection_opened"));
    assert!(content.contains("connection_closed"));
    assert!(content.contains("handshake failed"));

    let _ = std::fs::remove_dir_all(&dir);
}
