//! File transfer endpoints: upload, download, and directory listing.

mod download;
mod list;
mod path;
mod upload;

pub use download::download_file;
pub use list::{list_directory, list_files};
pub use upload::upload_file;

use crate::config::FileTransferConfig;
use crate::session::SessionManager;
use axum::Json;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Shared state for file transfer handlers
#[derive(Clone)]
pub struct FileTransferState {
    pub config: Arc<FileTransferConfig>,
    pub session_manager: Arc<SessionManager>,
}

/// Error response for file operations
#[derive(Debug, Serialize)]
pub struct FileErrorResponse {
    pub error: String,
}

/// Build a `(StatusCode, Json<FileErrorResponse>)` error pair.
///
/// Centralises the mapping from the module's internal `(StatusCode, String)`
/// errors (returned by `resolve_base_dir`, `safe_resolve`, `list_directory`)
/// to the HTTP error body, so the response shape is defined in one place.
fn json_err(status: StatusCode, msg: String) -> (StatusCode, Json<FileErrorResponse>) {
    (status, Json(FileErrorResponse { error: msg }))
}

/// A single entry in a directory listing
#[derive(Debug, Serialize)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    pub modified: Option<String>,
}

/// Response for directory listing
#[derive(Debug, Serialize)]
pub struct ListResponse {
    pub path: String,
    pub entries: Vec<FileEntry>,
}

/// Response for successful upload
#[derive(Debug, Serialize)]
pub struct UploadResponse {
    pub filename: String,
    pub size: usize,
}

/// Query parameters for download/list
#[derive(Debug, Deserialize)]
pub struct PathQuery {
    pub path: Option<String>,
    pub session_id: Option<String>,
    /// Show hidden files (dotfiles) in listing. Default: false
    #[serde(default)]
    pub show_hidden: bool,
}

/// Query parameters for upload (session_id passed via query string)
#[derive(Debug, Deserialize)]
pub struct UploadQuery {
    pub session_id: Option<String>,
    /// Allow overwriting an existing file. Default: false
    #[serde(default)]
    pub overwrite: bool,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod test_utils {
    use super::{FileTransferConfig, FileTransferState};
    use crate::session::{SessionManager, SessionMode};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    pub(super) fn test_state(dir: PathBuf) -> FileTransferState {
        FileTransferState {
            config: Arc::new(FileTransferConfig {
                enabled: true,
                dir: Some(dir),
                max_upload_size: 1024,
                allow_unauthenticated: true,
            }),
            session_manager: Arc::new(SessionManager::new(
                Duration::from_secs(3600),
                SessionMode::Isolated,
            )),
        }
    }
}
