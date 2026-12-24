//! File download handler.

use super::path::{open_nofollow_recursive, resolve_base_dir};
use super::{FileErrorResponse, FileTransferState, PathQuery, json_err};
use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use tokio_util::io::ReaderStream;

/// Build an RFC 6266/5987-compliant `Content-Disposition` value.
///
/// Emits `filename="..."` for the (sanitized) name plus a
/// `filename*=UTF-8''...` percent-encoded form so non-ASCII filenames are
/// rendered correctly by modern clients instead of turning into mojibake.
fn content_disposition(filename: &str) -> String {
    let mut encoded = String::with_capacity(filename.len());
    for byte in filename.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        filename, encoded
    )
}

/// GET /api/files/download?path=... — download a file (streaming)
pub async fn download_file(
    State(state): State<FileTransferState>,
    Query(query): Query<PathQuery>,
) -> Result<Response, (StatusCode, Json<FileErrorResponse>)> {
    let relative = query.path.as_deref().unwrap_or("");

    if relative.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "Missing 'path' query parameter".to_string(),
        ));
    }

    let base = resolve_base_dir(&state, query.session_id.as_deref())
        .await
        .map_err(|(status, msg)| json_err(status, msg))?;

    // Resolve and open in a single kernel walk rooted at the base directory.
    // Unlike safe_resolve() + open(), this cannot be raced with a symlink
    // swapped into a *middle* path component (see open_nofollow_recursive).
    let (std_file, target) =
        open_nofollow_recursive(&base, relative).map_err(|(status, msg)| {
            json_err(
                status,
                if msg == "Path not found" {
                    format!("File not found: {}", relative)
                } else {
                    msg
                },
            )
        })?;

    let metadata = std_file.metadata().map_err(|e| {
        json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Cannot read file metadata: {}", e),
        )
    })?;

    // Convert to async after all synchronous metadata work is done.
    let file = tokio::fs::File::from_std(std_file);

    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());

    // Sanitize filename for Content-Disposition: remove control chars and quotes
    let safe_name: String = file_name
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\\')
        .collect();
    let safe_name = if safe_name.is_empty() {
        "download".to_string()
    } else {
        safe_name
    };
    let disposition = content_disposition(&safe_name);

    let mime = mime_guess::from_path(&target).first_or_octet_stream();
    let stream = ReaderStream::new(file);
    let body = Body::from_stream(stream);

    let response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header(header::CONTENT_LENGTH, metadata.len())
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(body)
        .map_err(|_| {
            json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to build response".to_string(),
            )
        })?;

    Ok(response)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::test_utils::test_state;
    use super::*;
    use std::fs;

    #[test]
    fn test_content_disposition_ascii() {
        let cd = content_disposition("report.txt");
        assert_eq!(
            cd,
            "attachment; filename=\"report.txt\"; filename*=UTF-8''report.txt"
        );
    }

    #[test]
    fn test_content_disposition_utf8() {
        let cd = content_disposition("报告.md");
        // Non-ASCII bytes must be percent-encoded in the filename* form
        assert!(cd.contains("filename=\"报告.md\""));
        assert!(cd.contains("filename*=UTF-8''%E6%8A%A5%E5%91%8A.md",));
    }

    #[test]
    fn test_content_disposition_special_chars() {
        let cd = content_disposition("a b+c.txt");
        // Space and '+' are not in the RFC 5987 attr-char set
        assert!(cd.contains("filename*=UTF-8''a%20b%2Bc.txt"));
    }

    #[tokio::test]
    async fn test_download_file_not_found() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-dl");
        let _ = fs::create_dir_all(&dir);

        let state = test_state(dir.clone());
        let query = PathQuery {
            path: Some("nonexistent.txt".to_string()),
            session_id: None,
            show_hidden: false,
        };
        let result = download_file(State(state), Query(query)).await;
        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_download_file_success() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-dl2");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("data.bin"), b"binary content").unwrap();

        let state = test_state(dir.clone());
        let query = PathQuery {
            path: Some("data.bin".to_string()),
            session_id: None,
            show_hidden: false,
        };
        let result = download_file(State(state), Query(query)).await;
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_download_traversal_blocked() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-dl3");
        let _ = fs::create_dir_all(&dir);

        let state = test_state(dir.clone());
        let query = PathQuery {
            path: Some("../../etc/passwd".to_string()),
            session_id: None,
            show_hidden: false,
        };
        let result = download_file(State(state), Query(query)).await;
        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);

        let _ = fs::remove_dir_all(&dir);
    }
}
