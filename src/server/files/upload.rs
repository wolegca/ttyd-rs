//! File upload handler.

use super::path::{check_dir_writable, rename_noreplace, resolve_base_dir, safe_resolve};
use super::{FileErrorResponse, FileTransferState, UploadQuery, UploadResponse, json_err};
use axum::Json;
use axum::extract::{Multipart, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tracing::warn;

/// RAII guard that removes the upload target file if the upload does not
/// complete successfully. Call `disarm()` on success to keep the file.
///
/// This ensures that no matter which error path is taken (read failure,
/// write failure, size exceeded, connection abort, etc.), the partially
/// written file is cleaned up.
///
/// The removal is intentionally synchronous (`std::fs::remove_file`):
/// `Drop` cannot `await`, and offloading to the blocking pool would make
/// cleanup non-deterministic (it could land *after* the error response is
/// sent), which callers rely on to observe "no leftover `*.tmp`" once the
/// request completes. A single `unlink(2)` of a small temp file on this
/// rare error path is negligible, so doing it inline is the safer trade-off.
struct UploadFileGuard(PathBuf);

impl UploadFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(path)
    }

    /// Disarm the guard, keeping the file on disk.
    /// Must be called when the upload has completed successfully.
    fn disarm(&mut self) {
        self.0 = PathBuf::new();
    }
}

impl Drop for UploadFileGuard {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty()
            && let Err(e) = std::fs::remove_file(&self.0)
        {
            warn!(
                "Failed to clean up partial upload at {}: {}",
                self.0.display(),
                e
            );
        }
    }
}

/// Bounded drain of the remaining multipart body.
///
/// Before returning an error response we must consume the rest of the body:
/// if the server closes while the client is still uploading, the browser
/// gets a TCP RST (ERR_CONNECTION_ABORTED) instead of the error status.
/// The timeout bounds how long a slow client can hold the handler (Slowloris).
async fn drain_multipart(multipart: &mut Multipart, timeout_dur: std::time::Duration) {
    let _ = tokio::time::timeout(timeout_dur, async {
        while let Ok(Some(mut remaining)) = multipart.next_field().await {
            while let Ok(Some(_)) = remaining.chunk().await {}
        }
    })
    .await;
}

/// Drain the current field's remaining chunks (bounded).
async fn drain_field(
    field: &mut axum::extract::multipart::Field<'_>,
    timeout_dur: std::time::Duration,
) {
    let _ = tokio::time::timeout(timeout_dur, async {
        while let Ok(Some(_)) = field.chunk().await {}
    })
    .await;
}

/// POST /api/files/upload — upload a file via multipart/form-data
pub async fn upload_file(
    State(state): State<FileTransferState>,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Json<UploadResponse>, (StatusCode, Json<FileErrorResponse>)> {
    let base = resolve_base_dir(&state, query.session_id.as_deref())
        .await
        .map_err(|(status, msg)| json_err(status, msg))?;
    let max_size = state.config.max_upload_size;

    // Fast-path rejection: if the client provided Content-Length and it
    // already exceeds the limit, reject immediately without reading any body.
    if let Some(cl) = headers.get(header::CONTENT_LENGTH)
        && let Some(len) = cl.to_str().ok().and_then(|s| s.parse::<u64>().ok())
        && len > max_size as u64
    {
        // Drain the multipart body to allow a clean connection close.
        // Without this, the browser gets ERR_CONNECTION_ABORTED because
        // the server closes while the client is still sending data.
        drain_multipart(&mut multipart, std::time::Duration::from_secs(10)).await;
        return Err(json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "File too large: Content-Length {} exceeds max {} bytes",
                len, max_size
            ),
        ));
    }

    // Ensure base directory exists
    if !base.exists() {
        tokio::fs::create_dir_all(&base).await.map_err(|e| {
            json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Cannot create base directory: {}", e),
            )
        })?;
    }

    // Pre-flight: verify the target directory is writable before reading any
    // upload data. Failing here gives the client a fast, clear 403 instead of
    // an opaque 500 after transferring (potentially large) file bytes.
    if let Err(e) = check_dir_writable(&base) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            format!(
                "Target directory is not writable: {}: {}",
                base.display(),
                e
            ),
        ));
    }

    let mut uploaded_filename = String::new();
    let mut uploaded_size: usize = 0;

    while let Some(mut field) = multipart.next_field().await.map_err(|e| {
        json_err(
            StatusCode::BAD_REQUEST,
            format!("Invalid multipart data: {}", e),
        )
    })? {
        // Get filename from the field
        let filename = match field.file_name() {
            Some(name) => name.to_string(),
            None => continue, // Skip non-file fields
        };

        if filename.is_empty() {
            continue;
        }

        // Sanitize filename: strip any path components
        let sanitized = Path::new(&filename)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        if sanitized.is_empty() {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "Invalid filename".to_string(),
            ));
        }

        // Validate target path
        let target =
            safe_resolve(&base, &sanitized).map_err(|(status, msg)| json_err(status, msg))?;

        // Overwrite protection: reject if file exists and overwrite not requested.
        // IMPORTANT: We must drain the remaining body before returning the error
        // response. If we don't, the browser is still uploading when the server
        // closes the connection, causing a TCP RST (ERR_CONNECTION_ABORTED)
        // instead of delivering the 409 response.
        if !query.overwrite && target.exists() {
            // Drain the current field data and any remaining multipart fields
            // so the client receives the 409 response instead of a TCP RST.
            drain_field(&mut field, std::time::Duration::from_secs(10)).await;
            drop(field);
            drain_multipart(&mut multipart, std::time::Duration::from_secs(10)).await;
            return Err(json_err(
                StatusCode::CONFLICT,
                format!(
                    "File already exists: {}. Use overwrite=true to replace.",
                    sanitized
                ),
            ));
        }

        // Stream field data to a temporary file, then atomically rename it
        // into place. The temp file:
        // - prevents concurrent uploads of the same name from interleaving
        //   writes into one corrupt file (last successful rename wins),
        // - means readers never observe a partially written file,
        // - and the rename itself replaces any symlink at the target path
        //   rather than following it (mitigates a TOCTOU on the target).
        let tmp_target = target.with_extension(format!(
            "{}.{}.tmp",
            target
                .extension()
                .map(|e| e.to_string_lossy().to_string())
                .unwrap_or_default(),
            uuid::Uuid::new_v4()
        ));
        let mut file = tokio::fs::File::create(&tmp_target).await.map_err(|e| {
            json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Cannot create file: {}", e),
            )
        })?;

        // RAII guard: ensures the partial temp file is removed on any error
        // path (read failure, write failure, size exceeded, connection abort)
        let mut guard = UploadFileGuard::new(tmp_target.clone());

        const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

        let mut total_size: usize = 0;
        while let Some(chunk) = field.chunk().await.map_err(|e| {
            json_err(
                StatusCode::BAD_REQUEST,
                format!("Failed to read upload data: {}", e),
            )
        })? {
            total_size += chunk.len();
            if total_size > max_size {
                // Abort: drop file handle; the guard will remove the partial file
                drop(file);
                // Drain the remaining body so the client receives the error
                // response instead of a TCP RST — bounded so a slow client
                // cannot hold the handler forever (Slowloris).
                drain_field(&mut field, DRAIN_TIMEOUT).await;
                drop(field);
                drain_multipart(&mut multipart, DRAIN_TIMEOUT).await;
                return Err(json_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("File too large: exceeds max {} bytes", max_size),
                ));
            }
            file.write_all(&chunk).await.map_err(|e| {
                json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to write file: {}", e),
                )
            })?;
        }

        file.flush().await.map_err(|e| {
            json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to flush file: {}", e),
            )
        })?;
        drop(file);

        // Atomically move the completed temp file into place. The guard is
        // still armed: if the rename fails it removes the temp file.
        //
        // When `overwrite` was not requested we use renameat2 with
        // RENAME_NOREPLACE so the "does not exist" check and the move are a
        // single atomic operation — two concurrent uploads of the same name
        // can no longer both pass an exists() check and silently clobber
        // each other. EEXIST maps to 409 Conflict.
        let rename_result = if query.overwrite {
            tokio::fs::rename(&tmp_target, &target).await
        } else {
            let tmp = tmp_target.clone();
            let dst = target.clone();
            tokio::task::spawn_blocking(move || rename_noreplace(&tmp, &dst))
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
        };
        if let Err(e) = rename_result {
            let (status, message) = if e.kind() == std::io::ErrorKind::AlreadyExists {
                (
                    StatusCode::CONFLICT,
                    format!(
                        "File already exists: {}. Use overwrite=true to replace.",
                        sanitized
                    ),
                )
            } else {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to finalize upload: {}", e),
                )
            };
            return Err(json_err(status, message));
        }

        // Upload completed successfully — disarm the guard (the temp file no
        // longer exists; it became the target).
        guard.disarm();

        uploaded_filename = sanitized;
        uploaded_size = total_size;
    }

    if uploaded_filename.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "No file provided in upload".to_string(),
        ));
    }

    Ok(Json(UploadResponse {
        filename: uploaded_filename,
        size: uploaded_size,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::test_utils::test_state;
    use super::*;
    use crate::config::FileTransferConfig;
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::post;
    use std::fs;
    use std::sync::Arc;
    use tower::ServiceExt;

    /// Build a multipart/form-data body for upload testing
    fn multipart_body(boundary: &str, field_name: &str, filename: &str, content: &str) -> String {
        format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"{field_name}\"; filename=\"{filename}\"\r\n\
             Content-Type: application/octet-stream\r\n\
             \r\n\
             {content}\r\n\
             --{boundary}--\r\n"
        )
    }

    /// Build a router with the upload endpoint for testing.
    /// The DefaultBodyLimit is set high so that our streaming size check
    /// (not the axum body limit) enforces the upload limit.
    fn upload_router(state: FileTransferState, max_size: usize) -> Router {
        let state_with_size = FileTransferState {
            config: Arc::new(FileTransferConfig {
                enabled: true,
                dir: state.config.dir.clone(),
                max_upload_size: max_size,
                allow_unauthenticated: true,
            }),
            session_manager: state.session_manager.clone(),
        };
        // Set body limit well above max_size so the multipart parser
        // can read the full body; our streaming check enforces the real limit.
        let body_limit = std::cmp::max(max_size, 1024 * 1024);
        Router::new()
            .route("/upload", post(upload_file).with_state(state_with_size))
            .layer(axum::extract::DefaultBodyLimit::max(body_limit))
    }

    #[tokio::test]
    async fn test_upload_readonly_dir_rejected_before_body() {
        // A read-only target directory must be rejected with 403 before any
        // upload data is processed (pre-flight permission check).
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-upload-readonly");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Skip when running as root: root bypasses DAC permissions, so the
        // access(W_OK) check would succeed and the test premise is invalid.
        if unsafe { libc::geteuid() } == 0 {
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();

        let state = test_state(dir.clone());
        let app = upload_router(state, 1024 * 1024);

        let body = multipart_body("boundary", "file", "hello.txt", "hello");
        let req = Request::builder()
            .method("POST")
            .uri("/upload")
            .header("content-type", "multipart/form-data; boundary=boundary")
            .body(Body::from(body))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Restore permissions so cleanup works, then clean up.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_upload_success() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-upload-ok");
        let _ = fs::create_dir_all(&dir);

        let state = test_state(dir.clone());
        let app = upload_router(state, 1024 * 1024); // 1MB limit

        let boundary = "testboundary123";
        let body = multipart_body(boundary, "file", "hello.txt", "Hello, World!");
        let content_type = format!("multipart/form-data; boundary={boundary}");

        let req = Request::builder()
            .method("POST")
            .uri("/upload")
            .header("Content-Type", content_type)
            .body(Body::from(body))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(json["filename"], "hello.txt");
        assert_eq!(json["size"], 13);

        // Verify file is on disk
        let file_path = dir.join("hello.txt");
        assert!(file_path.exists());
        assert_eq!(fs::read_to_string(&file_path).unwrap(), "Hello, World!");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_upload_conflict() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-upload-conflict");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("existing.txt"), "old content").unwrap();

        let state = test_state(dir.clone());
        let app = upload_router(state, 1024 * 1024);

        let boundary = "testboundary456";
        let body = multipart_body(boundary, "file", "existing.txt", "new content");
        let content_type = format!("multipart/form-data; boundary={boundary}");

        let req = Request::builder()
            .method("POST")
            .uri("/upload")
            .header("Content-Type", content_type)
            .body(Body::from(body))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert!(json["error"].as_str().unwrap().contains("already exists"));

        // Original file should be unchanged
        assert_eq!(
            fs::read_to_string(dir.join("existing.txt")).unwrap(),
            "old content"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_upload_conflict_overwrite() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-upload-ow");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("existing.txt"), "old content").unwrap();

        let state = test_state(dir.clone());
        let app = upload_router(state, 1024 * 1024);

        let boundary = "testboundary789";
        let body = multipart_body(boundary, "file", "existing.txt", "new content");
        let content_type = format!("multipart/form-data; boundary={boundary}");

        let req = Request::builder()
            .method("POST")
            .uri("/upload?overwrite=true")
            .header("Content-Type", content_type)
            .body(Body::from(body))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // File should be overwritten
        assert_eq!(
            fs::read_to_string(dir.join("existing.txt")).unwrap(),
            "new content"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_upload_size_exceeded() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-upload-size");
        let _ = fs::create_dir_all(&dir);

        let state = test_state(dir.clone());
        // Very small limit: 10 bytes
        let app = upload_router(state, 10);

        let boundary = "testboundarysize";
        let content = "This content is way too long for the 10 byte limit";
        let body = multipart_body(boundary, "file", "big.txt", content);
        let content_type = format!("multipart/form-data; boundary={boundary}");

        let req = Request::builder()
            .method("POST")
            .uri("/upload")
            .header("Content-Type", content_type)
            .body(Body::from(body))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert!(json["error"].as_str().unwrap().contains("too large"));

        // No partial file should remain
        assert!(!dir.join("big.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_upload_no_file_field() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-upload-nofile");
        let _ = fs::create_dir_all(&dir);

        let state = test_state(dir.clone());
        let app = upload_router(state, 1024 * 1024);

        let boundary = "testboundarynofile";
        let body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"text\"\r\n\
             \r\n\
             just text\r\n\
             --{boundary}--\r\n"
        );
        let content_type = format!("multipart/form-data; boundary={boundary}");

        let req = Request::builder()
            .method("POST")
            .uri("/upload")
            .header("Content-Type", content_type)
            .body(Body::from(body))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert!(json["error"].as_str().unwrap().contains("No file"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_upload_binary_content() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-upload-bin");
        let _ = fs::create_dir_all(&dir);

        let state = test_state(dir.clone());
        let app = upload_router(state, 1024 * 1024);

        let boundary = "testboundarybin";
        let binary_content: Vec<u8> = vec![0x00, 0x01, 0x02, 0xFF, 0xFE];
        let header = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"data.bin\"\r\n\
             Content-Type: application/octet-stream\r\n\
             \r\n"
        );
        let footer = format!("\r\n--{boundary}--\r\n");
        let mut body_bytes = header.into_bytes();
        body_bytes.extend_from_slice(&binary_content);
        body_bytes.extend_from_slice(footer.as_bytes());
        let content_type = format!("multipart/form-data; boundary={boundary}");

        let req = Request::builder()
            .method("POST")
            .uri("/upload")
            .header("Content-Type", content_type)
            .body(Body::from(body_bytes))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let file_content = fs::read(dir.join("data.bin")).unwrap();
        assert_eq!(file_content, binary_content);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_upload_no_leftover_tmp_files() {
        // After a successful upload no *.tmp files may remain in the base dir.
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-upload-tmp-clean");
        let _ = fs::create_dir_all(&dir);

        let state = test_state(dir.clone());
        let app = upload_router(state, 1024 * 1024);

        let boundary = "testboundary123";
        let body = multipart_body(boundary, "file", "clean.txt", "data");
        let req = Request::builder()
            .method("POST")
            .uri("/upload")
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_upload_failed_size_check_leaves_original_intact() {
        // An oversized upload must not clobber an existing file with the
        // same name (atomic tmp+rename guarantees this).
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-upload-atomic");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("keep.txt"), "original").unwrap();

        let state = test_state(dir.clone());
        let app = upload_router(state.clone(), 8); // tiny limit

        let boundary = "testboundary123";
        let body = multipart_body(
            boundary,
            "file",
            "fresh.txt",
            "this content is way too long",
        );
        let req = Request::builder()
            .method("POST")
            .uri("/upload")
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // The original file must be untouched and no tmp leftovers remain.
        assert_eq!(
            fs::read_to_string(dir.join("keep.txt")).unwrap(),
            "original"
        );
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");

        let _ = fs::remove_dir_all(&dir);
    }
}
