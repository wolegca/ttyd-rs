//! Directory listing handlers.

use super::path::{resolve_base_dir, safe_resolve};
use super::{FileEntry, FileErrorResponse, FileTransferState, ListResponse, PathQuery, json_err};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;

/// Core directory listing logic, reusable by both HTTP and WebSocket handlers.
///
/// Resolves the base directory for the given session, then lists entries.
/// Returns `(resolved_path_display, entries)` on success.
pub async fn list_directory(
    state: &FileTransferState,
    session_id: Option<&str>,
    relative: &str,
    show_hidden: bool,
) -> Result<(String, Vec<FileEntry>), (StatusCode, String)> {
    let base = resolve_base_dir(state, session_id).await?;

    let target = safe_resolve(&base, relative)?;

    if !target.exists() {
        return Err((
            StatusCode::NOT_FOUND,
            format!("Directory not found: {}", relative),
        ));
    }

    if !target.is_dir() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Path is not a directory".to_string(),
        ));
    }

    let mut entries = Vec::new();
    let mut read_dir = tokio::fs::read_dir(&target).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Cannot read directory: {}", e),
        )
    })?;

    while let Some(entry) = read_dir.next_entry().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Error reading entry: {}", e),
        )
    })? {
        let name = entry.file_name().to_string_lossy().to_string();

        if !show_hidden && name.starts_with('.') {
            continue;
        }

        let metadata = entry.metadata().await.ok();
        let is_dir = metadata.as_ref().is_some_and(|m| m.is_dir());
        let size = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified = metadata.as_ref().and_then(|m| m.modified().ok()).map(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
                .to_string()
        });

        entries.push(FileEntry {
            name,
            size,
            is_dir,
            modified,
        });
    }

    // Sort: directories first, then by name
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));

    Ok((relative.to_string(), entries))
}

/// GET /api/files/list?path=... — list directory contents
pub async fn list_files(
    State(state): State<FileTransferState>,
    Query(query): Query<PathQuery>,
) -> Result<Json<ListResponse>, (StatusCode, Json<FileErrorResponse>)> {
    let relative = query.path.as_deref().unwrap_or(".");
    let (path, entries) = list_directory(
        &state,
        query.session_id.as_deref(),
        relative,
        query.show_hidden,
    )
    .await
    .map_err(|(status, msg)| json_err(status, msg))?;

    Ok(Json(ListResponse { path, entries }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::test_utils::test_state;
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[tokio::test]
    async fn test_list_files_nonexistent_dir() {
        let state = test_state(PathBuf::from("/nonexistent-dir-xyz"));
        let query = PathQuery {
            path: None,
            session_id: None,
            show_hidden: false,
        };
        let result = list_files(State(state), Query(query)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_list_files_valid_dir() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-list");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("hello.txt"), "world").unwrap();

        let state = test_state(dir.clone());
        let query = PathQuery {
            path: None,
            session_id: None,
            show_hidden: false,
        };
        let result = list_files(State(state), Query(query)).await;
        assert!(result.is_ok());
        let Json(resp) = result.unwrap();
        assert!(resp.entries.iter().any(|e| e.name == "hello.txt"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_list_files_hides_dotfiles_by_default() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-hidden");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("visible.txt"), "yes").unwrap();
        fs::write(dir.join(".secret"), "hidden").unwrap();

        let state = test_state(dir.clone());

        // Default: hidden files filtered
        let query = PathQuery {
            path: None,
            session_id: None,
            show_hidden: false,
        };
        let result = list_files(State(state.clone()), Query(query))
            .await
            .unwrap();
        let Json(resp) = result;
        assert!(resp.entries.iter().any(|e| e.name == "visible.txt"));
        assert!(!resp.entries.iter().any(|e| e.name == ".secret"));

        // show_hidden=true: all files shown
        let query = PathQuery {
            path: None,
            session_id: None,
            show_hidden: true,
        };
        let result = list_files(State(state), Query(query)).await.unwrap();
        let Json(resp) = result;
        assert!(resp.entries.iter().any(|e| e.name == ".secret"));

        let _ = fs::remove_dir_all(&dir);
    }
}
