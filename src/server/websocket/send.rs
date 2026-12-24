//! Outbound WebSocket message helpers: sending, error reporting, and message names.
use crate::protocol::{DisconnectData, ErrorData, Message};
use axum::extract::ws::Message as WsMessage;
use futures::{Sink, SinkExt};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::warn;

use super::AppState;

/// Send a structured error message to the client via the WebSocket sender.
///
/// Returns `Ok(())` on success, or the serialization/send error on failure.
/// Callers decide whether to propagate the error (`?`) or ignore it (`let _ =`).
///
/// Generic over the sink type so it can be unit-tested with a mock sender such
/// as `futures::channel::mpsc::UnboundedSender`. In production the inferred
/// `S` is `futures::stream::SplitSink<WebSocket, WsMessage>` (via [`WsSender`]).
pub(crate) async fn send_ws_error<S>(
    sender: &Arc<Mutex<S>>,
    code: &str,
    message: String,
    fatal: bool,
) -> Result<(), Box<dyn std::error::Error>>
where
    S: Sink<WsMessage> + Unpin,
    S::Error: std::error::Error + 'static,
{
    let msg = Message::Error(ErrorData {
        code: code.to_string(),
        message,
        fatal,
    });
    sender
        .lock()
        .await
        .send(WsMessage::Text(msg.to_json()?.into()))
        .await?;
    Ok(())
}

/// Returns a human-readable name for a protocol message variant.
pub(crate) fn message_type_name(msg: &Message) -> &'static str {
    match msg {
        Message::Auth(_) => "auth",
        Message::Input(_) => "input",
        Message::Resize(_) => "resize",
        Message::Ping(_) => "ping",
        Message::AuthOk(_) => "auth_ok",
        Message::AuthFail(_) => "auth_fail",
        Message::Output(_) => "output",
        Message::Pong(_) => "pong",
        Message::Error(_) => "error",
        Message::Disconnect(_) => "disconnect",
        Message::Ready(_) => "ready",
        Message::Join(_) => "join",
        Message::FileList(_) => "file_list",
        Message::FileListResult(_) => "file_list_result",
    }
}

/// Send a JSON-serialized protocol message to the client.
///
/// Logs a warning on serialization failure (which would mean a bug in the
/// protocol types). Send errors are silently ignored — the connection may
/// already be closing and the caller can't act on it here. Use
/// [`send_ws_error`] when the caller needs to know about failures.
///
/// Generic over the sink type (see [`send_ws_error`]) so it can be unit-tested
/// with a mock sender.
pub(crate) async fn send_message<S>(sender: &Arc<Mutex<S>>, msg: &Message)
where
    S: Sink<WsMessage> + Unpin,
    S::Error: std::error::Error + 'static,
{
    match msg.to_json() {
        Ok(json) => {
            let _ = sender.lock().await.send(WsMessage::Text(json.into())).await;
        }
        Err(e) => {
            tracing::warn!("Failed to serialize outbound message: {}", e);
        }
    }
}

/// Serialize and send a protocol message, surfacing serialization/send errors.
///
/// Generic over the sink type (see [`send_ws_error`]). Use this when the caller
/// must react to a failure (e.g. aborting the auth flow with `?`); use
/// [`send_message`] when a failure can be ignored.
pub(crate) async fn send_message_result<S>(
    sender: &Arc<Mutex<S>>,
    msg: &Message,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: Sink<WsMessage> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    sender
        .lock()
        .await
        .send(WsMessage::Text(msg.to_json()?.into()))
        .await?;
    Ok(())
}

/// Send a `Disconnect` message with the given reason and exit code.
///
/// A send failure is ignored: the connection is already ending, so the caller
/// cannot act on it (mirrors [`send_message`]).
pub(crate) async fn send_disconnect<S>(sender: &Arc<Mutex<S>>, reason: &str, code: i32)
where
    S: Sink<WsMessage> + Unpin,
    S::Error: std::error::Error + 'static,
{
    let msg = Message::Disconnect(DisconnectData {
        reason: reason.to_string(),
        code,
    });
    send_message(sender, &msg).await;
}

/// Report a rejected inbound message to the logs, the audit trail and the
/// client in one place.
///
/// Every validation failure follows the same sequence — a `warn!`, an audit
/// `log_error`, then a protocol `error` frame — so centralising it keeps the
/// three in sync. `fatal` is supplied by the caller because it is
/// phase-dependent: a handshake failure terminates the connection (fatal),
/// whereas a rejected `input`/`resize` after `ready` does not.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn report_rejection<S>(
    state: &AppState,
    ws_sender: &Arc<Mutex<S>>,
    remote_addr: &str,
    session_id: &str,
    code: &str,
    message: String,
    fatal: bool,
) where
    S: Sink<WsMessage> + Unpin,
    S::Error: std::error::Error + 'static,
{
    warn!("{}", message);
    state
        .audit_logger
        .log_error(remote_addr, session_id, &message)
        .await;
    let _ = send_ws_error(ws_sender, code, message, fatal).await;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::protocol::*;
    use futures::StreamExt;
    use futures::channel::mpsc;

    // ── message_type_name: 14 个变体全覆盖 ─────────────────────────

    #[test]
    fn test_message_type_name_all_variants() {
        let cases = [
            (
                Message::Auth(AuthData {
                    method: "basic".to_string(),
                    credentials: "x".to_string(),
                }),
                "auth",
            ),
            (
                Message::Input(InputData {
                    payload: "x".to_string(),
                }),
                "input",
            ),
            (Message::Resize(ResizeData { cols: 80, rows: 24 }), "resize"),
            (Message::Ping(PingData { timestamp: 1 }), "ping"),
            (
                Message::AuthOk(AuthOkData {
                    client_id: "c".to_string(),
                    readonly: false,
                    capabilities: crate::protocol::ClientCapabilities {
                        file_transfer: false,
                        max_upload_size: None,
                    },
                }),
                "auth_ok",
            ),
            (
                Message::AuthFail(AuthFailData {
                    reason: "r".to_string(),
                }),
                "auth_fail",
            ),
            (
                Message::Output(OutputData {
                    payload: "o".to_string(),
                }),
                "output",
            ),
            (Message::Pong(PongData { timestamp: 1 }), "pong"),
            (
                Message::Error(ErrorData {
                    code: "E".to_string(),
                    message: "m".to_string(),
                    fatal: false,
                }),
                "error",
            ),
            (
                Message::Disconnect(DisconnectData {
                    reason: "d".to_string(),
                    code: 0,
                }),
                "disconnect",
            ),
            (
                Message::Ready(ReadyData {
                    session_id: "s".to_string(),
                    cols: 80,
                    rows: 24,
                    readonly: false,
                }),
                "ready",
            ),
            (
                Message::Join(JoinData {
                    session_id: "s".to_string(),
                }),
                "join",
            ),
            (
                Message::FileList(FileListData {
                    path: ".".to_string(),
                    show_hidden: false,
                }),
                "file_list",
            ),
            (
                Message::FileListResult(FileListResultData {
                    path: ".".to_string(),
                    entries: vec![],
                }),
                "file_list_result",
            ),
        ];

        for (msg, expected) in cases {
            assert_eq!(message_type_name(&msg), expected);
        }
    }

    // ── send_ws_error / send_message: 用 mpsc mock 覆盖 ────────────

    #[tokio::test]
    async fn test_send_ws_error_sends_error_message() {
        let (tx, mut rx) = mpsc::unbounded::<WsMessage>();
        let sender = Arc::new(Mutex::new(tx));

        send_ws_error(&sender, "TEST_CODE", "test message".to_string(), true)
            .await
            .unwrap();

        let received = rx.next().await.unwrap();
        match received {
            WsMessage::Text(text) => {
                let parsed = Message::from_json(&text).unwrap();
                match parsed {
                    Message::Error(data) => {
                        assert_eq!(data.code, "TEST_CODE");
                        assert_eq!(data.message, "test message");
                        assert!(data.fatal);
                    }
                    _ => panic!("expected Error message"),
                }
            }
            _ => panic!("expected Text message"),
        }
    }

    #[tokio::test]
    async fn test_send_ws_error_non_fatal() {
        let (tx, mut rx) = mpsc::unbounded::<WsMessage>();
        let sender = Arc::new(Mutex::new(tx));

        send_ws_error(&sender, "C", "m".to_string(), false)
            .await
            .unwrap();

        let received = rx.next().await.unwrap();
        match received {
            WsMessage::Text(text) => {
                let parsed = Message::from_json(&text).unwrap();
                match parsed {
                    Message::Error(data) => {
                        assert_eq!(data.code, "C");
                        assert!(!data.fatal);
                    }
                    _ => panic!("expected Error message"),
                }
            }
            _ => panic!("expected Text message"),
        }
    }

    #[tokio::test]
    async fn test_send_message_sends_serialized_message() {
        let (tx, mut rx) = mpsc::unbounded::<WsMessage>();
        let sender = Arc::new(Mutex::new(tx));

        let msg = Message::Pong(PongData { timestamp: 42 });
        send_message(&sender, &msg).await;

        let received = rx.next().await.unwrap();
        match received {
            WsMessage::Text(text) => {
                assert!(text.contains(r#""type":"pong""#));
                assert!(text.contains(r#""timestamp":42"#));
            }
            _ => panic!("expected Text message"),
        }
    }

    // ── send_message_result / send_disconnect ───────────────────────

    #[tokio::test]
    async fn test_send_message_result_sends_and_reports_ok() {
        let (tx, mut rx) = mpsc::unbounded::<WsMessage>();
        let sender = Arc::new(Mutex::new(tx));

        let msg = Message::AuthFail(AuthFailData {
            reason: "nope".to_string(),
        });
        send_message_result(&sender, &msg).await.unwrap();

        let received = rx.next().await.unwrap();
        match received {
            WsMessage::Text(text) => {
                assert!(text.contains(r#""type":"auth_fail""#));
                assert!(text.contains("nope"));
            }
            _ => panic!("expected Text message"),
        }
    }

    #[tokio::test]
    async fn test_send_disconnect_sends_disconnect_message() {
        let (tx, mut rx) = mpsc::unbounded::<WsMessage>();
        let sender = Arc::new(Mutex::new(tx));

        send_disconnect(&sender, "Shell exited", 0).await;

        let received = rx.next().await.unwrap();
        match received {
            WsMessage::Text(text) => match Message::from_json(&text).unwrap() {
                Message::Disconnect(data) => {
                    assert_eq!(data.reason, "Shell exited");
                    assert_eq!(data.code, 0);
                }
                _ => panic!("expected Disconnect message"),
            },
            _ => panic!("expected Text message"),
        }
    }
}
