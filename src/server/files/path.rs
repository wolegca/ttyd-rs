//! Path resolution and low-level filesystem helpers for file transfer.

use super::FileTransferState;
use axum::http::StatusCode;
use std::path::{Path, PathBuf};
use tracing::debug;

/// Resolve the base directory for file operations.
///
/// When `file_transfer.dir` is explicitly configured, use it directly.
/// Otherwise, resolve the CWD of the specified session's PTY child process
/// via `/proc/<pid>/cwd`. A non-empty `session_id` is **required** in that
/// case: falling back to "the most recently active session" would let one
/// client reach into another user's isolated session working directory
/// simply by omitting the parameter, and a silent fallback to the server
/// process CWD would widen the accessible surface unexpectedly.
pub(super) async fn resolve_base_dir(
    state: &FileTransferState,
    session_id: Option<&str>,
) -> Result<PathBuf, (StatusCode, String)> {
    // Explicitly configured directory takes priority
    if let Some(ref dir) = state.config.dir {
        return Ok(dir.clone());
    }

    // No configured directory: a session must be named so the base
    // directory is scoped to that session's working directory.
    let sid = match session_id {
        Some(sid) if !sid.is_empty() => sid,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                "session_id is required when file_transfer.dir is not configured".to_string(),
            ));
        }
    };

    let session = state
        .session_manager
        .get_session(sid)
        .await
        .ok_or_else(|| {
            // Session not found: reject to prevent cross-session access
            (
                StatusCode::NOT_FOUND,
                crate::session::session_not_found_message(sid),
            )
        })?;

    let pty = session.pty_session();
    let pty_guard = pty.lock().await;
    let pid = pty_guard.child_pid().as_raw();
    drop(pty_guard);

    let cwd_link = PathBuf::from(format!("/proc/{}/cwd", pid));
    match tokio::fs::read_link(&cwd_link).await {
        Ok(cwd) => {
            debug!(
                "Resolved file transfer base dir from session {} (pid {}): {}",
                sid,
                pid,
                cwd.display()
            );
            Ok(cwd)
        }
        Err(e) => {
            debug!(
                "Failed to read /proc/{}/cwd for session {}: {}",
                pid, sid, e
            );
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Cannot resolve working directory for session: {}", e),
            ))
        }
    }
}

/// Validate that a resolved path does not escape the base directory.
/// Returns the canonicalized path on success.
pub(super) fn safe_resolve(base: &Path, relative: &str) -> Result<PathBuf, (StatusCode, String)> {
    // Reject absolute paths and obvious traversal attempts early
    let candidate = base.join(relative);

    // Canonicalize the base to get a stable prefix
    let canonical_base = base.canonicalize().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Base directory not accessible: {}", e),
        )
    })?;

    // For files that don't exist yet (upload), canonicalize the parent
    let canonical_candidate = if candidate.exists() {
        candidate.canonicalize().map_err(|e| {
            (
                StatusCode::FORBIDDEN,
                format!("Path resolution failed: {}", e),
            )
        })?
    } else {
        // Canonicalize parent directory, then append filename
        let parent = candidate
            .parent()
            .ok_or_else(|| (StatusCode::FORBIDDEN, "Invalid path".to_string()))?;
        let canonical_parent = parent.canonicalize().map_err(|e| {
            (
                StatusCode::FORBIDDEN,
                format!("Parent directory not accessible: {}", e),
            )
        })?;
        let file_name = candidate
            .file_name()
            .ok_or_else(|| (StatusCode::FORBIDDEN, "Invalid filename".to_string()))?;
        canonical_parent.join(file_name)
    };

    // Ensure the resolved path is within the base directory
    if !canonical_candidate.starts_with(&canonical_base) {
        return Err((StatusCode::FORBIDDEN, "Path traversal detected".to_string()));
    }

    Ok(canonical_candidate)
}

/// Open a file for reading with `O_NOFOLLOW`, rejecting symlinked final
/// components. Superseded by [`open_nofollow_recursive`] for downloads,
/// but still used by unit tests to verify O_NOFOLLOW semantics.
#[cfg(test)]
fn open_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// Resolve and open a file under `base` without ever following a symlink.
///
/// Walks each component of `relative` with `openat(O_NOFOLLOW | O_DIRECTORY)`
/// starting from a canonicalized `base`, then opens the final component with
/// `O_NOFOLLOW`. Because resolution and opening happen in a single kernel
/// walk rooted at an fd, an attacker who can create symlinks inside the base
/// (e.g. via upload) cannot swap a *middle* directory for a symlink between
/// a `canonicalize()` check and the final `open` — the TOCTOU that
/// `safe_resolve` + `open_nofollow` leaves open.
///
/// Returns the opened file plus its full path (for MIME/Content-Disposition).
pub(super) fn open_nofollow_recursive(
    base: &Path,
    relative: &str,
) -> Result<(std::fs::File, PathBuf), (StatusCode, String)> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let err = |status: StatusCode, msg: &str| -> (StatusCode, String) { (status, msg.to_string()) };

    // Reject absolute paths and traversal components up front.
    if relative.starts_with('/') {
        return Err(err(StatusCode::FORBIDDEN, "Absolute paths are not allowed"));
    }

    // Root the walk at the canonical base directory.
    let base_canon = base.canonicalize().map_err(|_| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Base directory not accessible",
        )
    })?;
    let mut dir_fd = match std::fs::File::open(&base_canon) {
        Ok(f) => f,
        Err(e) => {
            return Err(err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Base directory not accessible: {}", e),
            ));
        }
    };
    let mut resolved = base_canon;

    let components: Vec<&std::ffi::OsStr> = Path::new(relative)
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(os) => Some(os),
            // "." and trailing slashes are harmless; ".." is rejected outright
            std::path::Component::ParentDir => None,
            _ => None,
        })
        .collect();
    if Path::new(relative)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(err(StatusCode::FORBIDDEN, "Path traversal detected"));
    }
    if components.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "Empty path"));
    }

    let last_idx = components.len() - 1;
    for (i, comp) in components.iter().enumerate() {
        let c_comp = std::ffi::CString::new(comp.as_bytes())
            .map_err(|_| err(StatusCode::BAD_REQUEST, "Invalid path component"))?;

        let is_last = i == last_idx;
        let flags = if is_last {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC
        };

        // SAFETY: c_comp is a valid NUL-terminated string; dir_fd.raw_fd()
        // is an open directory fd. The returned fd is wrapped in a File so
        // it is closed on drop / error paths.
        let fd = unsafe { libc::openat(dir_fd.as_raw_fd(), c_comp.as_ptr(), flags) };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            let status = match e.raw_os_error() {
                Some(libc::ELOOP) => StatusCode::FORBIDDEN,
                Some(libc::ENOENT) => StatusCode::NOT_FOUND,
                Some(libc::ENOTDIR) => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            let msg = match e.raw_os_error() {
                Some(libc::ELOOP) => "Path is a symbolic link",
                Some(libc::ENOENT) => "Path not found",
                Some(libc::ENOTDIR) => "Path component is not a directory",
                _ => "Cannot open path",
            };
            return Err(err(status, msg));
        }
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        resolved = resolved.join(comp);
        dir_fd = file;
    }

    Ok((dir_fd, resolved))
}

/// Atomically rename `from` to `to` without replacing an existing target.
///
/// Uses `renameat2(RENAME_NOREPLACE)` on Linux. Returns
/// `ErrorKind::AlreadyExists` when the target exists, closing the TOCTOU
/// window between an `exists()` check and a plain `rename` (which would
/// otherwise silently overwrite a file created concurrently).
pub(super) fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let from_c = std::ffi::CString::new(from.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid path"))?;
    let to_c = std::ffi::CString::new(to.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid path"))?;

    // SAFETY: both pointers are valid NUL-terminated C strings; the syscall
    // does not retain them beyond the call.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from_c.as_ptr(),
            libc::AT_FDCWD,
            to_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

/// Pre-flight check: verify that `dir` is writable by the current process
/// using `access(2)` with `W_OK`. This runs *before* any upload data is
/// read so a permission problem fails fast with 403 instead of surfacing
/// as an opaque 500 mid-stream after bytes have already been transferred.
///
/// Note: `access()` uses the real UID/GID, which matches the server process
/// identity that will actually create the file, so this is authoritative here.
pub(super) fn check_dir_writable(dir: &Path) -> Result<(), std::io::Error> {
    use std::os::unix::ffi::OsStrExt;

    let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid path"))?;
    // SAFETY: c_path is a valid NUL-terminated C string; access() does not
    // retain it beyond the call.
    let rc = unsafe { libc::access(c_path.as_ptr(), libc::W_OK) };
    if rc == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::test_utils::test_state;
    use super::*;
    use crate::config::FileTransferConfig;
    use crate::session::{SessionManager, SessionMode};
    use std::fs;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn test_safe_resolve_valid_path() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-resolve");
        let _ = fs::create_dir_all(&dir);

        let result = safe_resolve(&dir, "test.txt");
        assert!(result.is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_safe_resolve_traversal_blocked() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-traversal");
        let _ = fs::create_dir_all(&dir);

        let result = safe_resolve(&dir, "../../etc/passwd");
        assert!(result.is_err());
        let (status, msg) = result.unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(msg.contains("traversal"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_safe_resolve_absolute_path_blocked() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-absolute");
        let _ = fs::create_dir_all(&dir);

        // Absolute path joined with base still resolves outside
        let result = safe_resolve(&dir, "/etc/passwd");
        // This should either be forbidden or resolve within base
        if let Ok(resolved) = &result {
            let canonical_base = dir.canonicalize().unwrap();
            assert!(resolved.starts_with(&canonical_base));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_safe_resolve_subdirectory() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-subdir");
        let subdir = dir.join("sub");
        let _ = fs::create_dir_all(&subdir);

        let result = safe_resolve(&dir, "sub/file.txt");
        assert!(result.is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_open_nofollow_rejects_symlink() {
        let dir = std::env::temp_dir().join("ttyd-rs-files-test-nofollow");
        let _ = fs::create_dir_all(&dir);
        let secret = std::env::temp_dir().join("ttyd-rs-files-test-nofollow-secret");
        fs::write(&secret, b"secret").unwrap();

        // Symlink inside the base pointing outside it
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, dir.join("link")).unwrap();

        // O_NOFOLLOW must reject the symlinked final component (ELOOP)
        let result = open_nofollow(&dir.join("link"));
        assert!(result.is_err(), "O_NOFOLLOW must reject a symlink");

        // A regular file still opens fine
        fs::write(dir.join("regular.txt"), b"data").unwrap();
        assert!(open_nofollow(&dir.join("regular.txt")).is_ok());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&secret);
    }

    // ── open_nofollow_recursive ─────────────────────────────────────

    #[test]
    fn test_open_nofollow_recursive_opens_nested_file() {
        let dir = std::env::temp_dir().join("ttyd-rs-onr-nested");
        let _ = fs::remove_dir_all(&dir);
        let sub = dir.join("a").join("b");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("f.txt"), b"payload").unwrap();

        let (file, path) = open_nofollow_recursive(&dir, "a/b/f.txt").unwrap();
        assert!(path.starts_with(dir.canonicalize().unwrap()));
        assert!(path.ends_with("f.txt"));
        drop(file);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_open_nofollow_recursive_rejects_absolute_and_empty() {
        let dir = std::env::temp_dir().join("ttyd-rs-onr-guards");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Absolute paths are refused outright.
        let (status, _) = open_nofollow_recursive(&dir, "/etc/passwd").unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Empty and dot-only paths resolve to no components.
        for p in ["", ".", "./", "a/.."] {
            let (status, msg) = open_nofollow_recursive(&dir, p).unwrap_err();
            assert!(
                status == StatusCode::BAD_REQUEST || status == StatusCode::FORBIDDEN,
                "path {p:?} produced {status:?} ({msg})"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_open_nofollow_recursive_rejects_traversal() {
        let dir = std::env::temp_dir().join("ttyd-rs-onr-traversal");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let (status, msg) = open_nofollow_recursive(&dir, "../secret").unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(msg.contains("traversal"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_open_nofollow_recursive_rejects_symlinked_component() {
        let dir = std::env::temp_dir().join("ttyd-rs-onr-symlink");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let outside = std::env::temp_dir().join("ttyd-rs-onr-symlink-outside");
        fs::write(&outside, b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();

        // Symlink as a *middle* component: O_NOFOLLOW stops at the link, so
        // the walk never crosses into the target. Because O_DIRECTORY is also
        // set the kernel reports ENOTDIR (→400) rather than ELOOP; either way
        // the symlink is refused, never followed.
        let (status, _) = open_nofollow_recursive(&dir, "link/child").unwrap_err();
        assert!(
            status == StatusCode::FORBIDDEN || status == StatusCode::BAD_REQUEST,
            "a symlinked directory component must be refused, got {status:?}"
        );

        // Symlink as the *final* component: plain O_NOFOLLOW → ELOOP → 403.
        let (status, _) = open_nofollow_recursive(&dir, "link").unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn test_open_nofollow_recursive_missing_and_not_dir() {
        let dir = std::env::temp_dir().join("ttyd-rs-onr-missing");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("file.txt"), b"x").unwrap();

        // Missing leaf → 404.
        let (status, _) = open_nofollow_recursive(&dir, "nope.txt").unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A regular file used as a directory component → 400.
        let (status, _) = open_nofollow_recursive(&dir, "file.txt/child").unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_open_nofollow_recursive_base_unavailable() {
        let dir = std::env::temp_dir().join("ttyd-rs-onr-nobase");
        let _ = fs::remove_dir_all(&dir);
        let (status, _) = open_nofollow_recursive(&dir, "x").unwrap_err();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    // ── rename_noreplace ────────────────────────────────────────────

    #[test]
    fn test_rename_noreplace_success_then_conflict() {
        let dir = std::env::temp_dir().join("ttyd-rs-rename-noreplace");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let src = dir.join("src");
        let dst = dir.join("dst");
        fs::write(&src, b"data").unwrap();

        // No existing target → the rename succeeds and moves the bytes.
        rename_noreplace(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"data");

        // Existing target → AlreadyExists, and neither side is disturbed.
        let src2 = dir.join("src2");
        fs::write(&src2, b"new").unwrap();
        let err = rename_noreplace(&src2, &dst).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&dst).unwrap(), b"data");
        assert!(src2.exists(), "source must survive a failed rename");

        // Missing source → error.
        assert!(rename_noreplace(&dir.join("ghost"), &dir.join("x")).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    // ── check_dir_writable ──────────────────────────────────────────

    #[test]
    fn test_check_dir_writable_ok_and_missing() {
        let dir = std::env::temp_dir().join("ttyd-rs-check-writable");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(check_dir_writable(&dir).is_ok());
        // A nonexistent directory surfaces as an error (ENOENT).
        assert!(check_dir_writable(&dir.join("missing")).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_base_dir_uses_config() {
        let state = test_state(PathBuf::from("/tmp/custom"));
        assert_eq!(
            resolve_base_dir(&state, None).await.unwrap(),
            PathBuf::from("/tmp/custom")
        );
    }

    #[tokio::test]
    async fn test_base_dir_requires_session_when_no_config() {
        let state = FileTransferState {
            config: Arc::new(FileTransferConfig {
                enabled: true,
                dir: None,
                max_upload_size: 1024,
                allow_unauthenticated: true,
            }),
            session_manager: Arc::new(SessionManager::new(
                Duration::from_secs(3600),
                SessionMode::Isolated,
            )),
        };
        // Omitting session_id must be rejected (400): a fallback to the most
        // recently active session would allow cross-session directory access.
        let result = resolve_base_dir(&state, None).await;
        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // An empty session_id is likewise rejected.
        let result = resolve_base_dir(&state, Some("")).await;
        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_base_dir_invalid_session_returns_error() {
        let state = FileTransferState {
            config: Arc::new(FileTransferConfig {
                enabled: true,
                dir: None,
                max_upload_size: 1024,
                allow_unauthenticated: true,
            }),
            session_manager: Arc::new(SessionManager::new(
                Duration::from_secs(3600),
                SessionMode::Isolated,
            )),
        };
        // Non-existent session_id should return 404, NOT fallback
        let result = resolve_base_dir(&state, Some("nonexistent-session")).await;
        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_base_dir_follows_session_pwd() {
        // Create a session with a long-running process
        let sm = Arc::new(SessionManager::new(
            Duration::from_secs(3600),
            SessionMode::Isolated,
        ));
        sm.create_session(
            "test-pwd".to_string(),
            &["sleep".to_string(), "30".to_string()],
            None,
            80,
            24,
            None,
        )
        .await
        .unwrap();

        let state = FileTransferState {
            config: Arc::new(FileTransferConfig {
                enabled: true,
                dir: None,
                max_upload_size: 1024,
                allow_unauthenticated: true,
            }),
            session_manager: sm,
        };

        // The resolved dir should be a valid existing directory (the shell's CWD)
        let resolved = resolve_base_dir(&state, Some("test-pwd")).await.unwrap();
        assert!(resolved.exists());
        assert!(resolved.is_dir());
    }
}
