//! `/file/*path` — editor-compatible file transfer.
//!
//! The Vue editor downloads `app.sab`, manifests, and kit binaries from
//! the target device and uploads modified content back. The Fantom pod
//! translates these HTTP calls into SOX DASP file ops; Sandstar is the
//! device, so we serve files directly off disk under a configurable
//! root.
//!
//! Path safety (R-15, S-160): every URI is resolved against
//! `resolve_file_root()` and must stay inside it, in two steps.
//! 1. Syntax (`safe_join`): `..` segments, absolute paths, backslashes and
//!    NUL bytes are refused.
//! 2. Real location: the root and the target are canonicalized, so a
//!    symbolic link inside the root cannot lead out of it. A `PUT` is
//!    checked before any directory is created and again after, refuses a
//!    link or a directory as its target, and writes through a temp file
//!    renamed over the target (a replaced file keeps its permission bits).
//!
//! The checks and the file work use `std::fs` and run in `spawn_blocking`.
//!
//! Env var `SANDSTAR_FILE_ROOT` selects the on-disk root. If unset, the
//! handlers fall back to `$SANDSTAR_WEB_DIR/files` (so a one-env setup
//! works), and if that's unset too, return 503 — explicitly refusing to
//! serve from the process CWD.
//!
//! MVP scope: direct GET + PUT. Chunked SOX file ops (`fileOpen` /
//! `fileChunk` / `fileClose`) skipped — HTTP bodies don't hit MTU limits
//! the way DASP UDP frames do, so the editor's `axios.put(blob)` just
//! works with a single round trip. `/kit` install deferred to a follow-up.
//!
//! Phase 14.0G-4 (2026-04-23).

use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::Router;
use tracing::{debug, warn};

use crate::safe_fs::{resolve_existing, write_atomic_keep_mode};
use crate::sox::sox_ops::SoxState;

pub const FILE_ROOT_ENV: &str = "SANDSTAR_FILE_ROOT";

/// Longest request path below `/file/`, in bytes. Kit and manifest paths
/// are a few dozen bytes; the cap keeps a request from making the server
/// walk or create a path the file system will refuse anyway.
const MAX_URI_LEN: usize = 1024;
/// Longest single path segment, in bytes (`NAME_MAX` on Linux).
const MAX_SEGMENT_LEN: usize = 255;

/// Resolve the filesystem root for `/file/*` operations.
///
/// Order: `SANDSTAR_FILE_ROOT` → `SANDSTAR_WEB_DIR/files` → None (503).
pub fn resolve_file_root() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var(FILE_ROOT_ENV) {
        if !raw.trim().is_empty() {
            let p = PathBuf::from(raw);
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    if let Ok(raw) = std::env::var(super::editor_assets::WEB_DIR_ENV) {
        if !raw.trim().is_empty() {
            let p = PathBuf::from(raw).join("files");
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    None
}

/// `GET` sits behind the editor gate (bearer or session cookie, plus Origin;
/// R-55, S-33): the browser editor fetches kit files same-origin with its
/// cookie. `PUT` writes files and sits behind the write gate: bearer, or
/// session cookie with a required allowed `Origin` (R-56, S-37); the editor
/// uploads kits with its cookie. With no auth configured both pass every
/// request.
pub fn router(state: SoxState, auth_state: crate::auth::AuthState) -> Router {
    let read = Router::new()
        .route("/file/{*path}", get(get_file))
        .with_state(state.clone());
    let write = Router::new()
        .route("/file/{*path}", put(put_file))
        .with_state(state);
    super::require_upgrade_auth(read, auth_state.clone())
        .merge(super::require_write_auth(write, auth_state))
}

// ── Handlers ───────────────────────────────────────

async fn get_file(AxumPath(uri_path): AxumPath<String>, State(_): State<SoxState>) -> Response {
    let uri = uri_path.clone();
    let done = tokio::task::spawn_blocking(move || {
        let root = resolve_file_root().ok_or(FileError::NoRoot)?;
        read_checked(&root, &uri)
    })
    .await;
    match done {
        Ok(Ok(bytes)) => {
            let ct = guess_content_type(Path::new(&uri_path));
            debug!(path = %uri_path, bytes = bytes.len(), "serving file");
            (StatusCode::OK, [(header::CONTENT_TYPE, ct)], bytes).into_response()
        }
        Ok(Err(e)) => e.into_response(&uri_path),
        Err(e) => {
            warn!(path = %uri_path, error = %e, "file read task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "file read failed").into_response()
        }
    }
}

async fn put_file(
    AxumPath(uri_path): AxumPath<String>,
    State(_): State<SoxState>,
    body: Bytes,
) -> Response {
    let uri = uri_path.clone();
    let len = body.len();
    let done = tokio::task::spawn_blocking(move || {
        let root = resolve_file_root().ok_or(FileError::NoRoot)?;
        write_checked(&root, &uri, &body)
    })
    .await;
    match done {
        Ok(Ok(())) => {
            debug!(path = %uri_path, bytes = len, "wrote file");
            (StatusCode::OK, format!("wrote {len} bytes")).into_response()
        }
        Ok(Err(e)) => e.into_response(&uri_path),
        Err(e) => {
            warn!(path = %uri_path, error = %e, "file write task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "file write failed").into_response()
        }
    }
}

// ── Checked file work (blocking) ───────────────────

/// Why a file request was not served.
#[derive(Debug, PartialEq, Eq)]
enum FileError {
    /// No usable file root: not configured, or gone since it was read (503).
    NoRoot,
    /// The request path is refused (400); the text goes to the client.
    BadPath(String),
    /// Nothing to serve at that path, or it lies outside the root (404).
    NotFound,
    /// A file system call failed (500); the cause is in the log.
    Io(&'static str),
}

impl FileError {
    fn into_response(self, uri: &str) -> Response {
        match self {
            FileError::NoRoot => service_unavailable(),
            FileError::BadPath(reason) => bad_request(&reason),
            FileError::NotFound => {
                (StatusCode::NOT_FOUND, format!("file not found: {uri}")).into_response()
            }
            FileError::Io(what) => (StatusCode::INTERNAL_SERVER_ERROR, what).into_response(),
        }
    }
}

/// The root with links resolved; what every real location is compared with.
fn real_root(root: &Path) -> Result<PathBuf, FileError> {
    std::fs::canonicalize(root).map_err(|e| {
        warn!(error = %e, "file root cannot be resolved");
        FileError::NoRoot
    })
}

/// Read the regular file `uri` names below `root`. A path that resolves to
/// a place outside the root answers like a missing file, so the request
/// does not tell whether a file exists out there.
fn read_checked(root: &Path, uri: &str) -> Result<Vec<u8>, FileError> {
    let joined = safe_join(root, uri).map_err(FileError::BadPath)?;
    let real_root = real_root(root)?;
    let real = match std::fs::canonicalize(&joined) {
        Ok(p) => p,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                debug!(path = %uri, error = %e, "file path cannot be resolved");
            }
            return Err(FileError::NotFound);
        }
    };
    if !real.starts_with(&real_root) {
        warn!(path = %uri, "file read refused: the path leaves the file root");
        return Err(FileError::NotFound);
    }
    if !real.is_file() {
        return Err(FileError::NotFound);
    }
    std::fs::read(&real).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            return FileError::NotFound;
        }
        warn!(path = %uri, error = %e, "file read failed");
        FileError::Io("file read failed")
    })
}

/// Write `body` to the file `uri` names below `root`.
///
/// Order: syntax → where the parent directory really is, with the links in
/// its existing part followed, before anything is created → create the
/// missing directories → the parent's real location again → the target
/// must not be a link or a directory → atomic write; a file that is
/// replaced keeps its permission bits.
fn write_checked(root: &Path, uri: &str, body: &[u8]) -> Result<(), FileError> {
    let escapes = || {
        warn!(path = %uri, "file write refused: the path leaves the file root");
        FileError::BadPath("path escapes root".into())
    };
    let joined = safe_join(root, uri).map_err(FileError::BadPath)?;
    let real_root = real_root(root)?;
    let (Some(parent), Some(name)) = (joined.parent(), joined.file_name()) else {
        return Err(FileError::BadPath("invalid path".into()));
    };

    let not_a_directory = || FileError::BadPath("parent is not a directory".into());
    let planned_parent = match resolve_existing(parent) {
        Ok(p) => p,
        // Linux does not look below a file, or into a directory it may not
        // search. What is told about it depends on where the nearest
        // existing part really is: outside the root, only that it is outside.
        Err(reason) => {
            let nearest = parent
                .ancestors()
                .find_map(|a| std::fs::canonicalize(a).ok());
            return Err(match nearest {
                Some(real) if !real.starts_with(&real_root) => escapes(),
                Some(real) if !real.is_dir() => not_a_directory(),
                _ => FileError::BadPath(reason.into()),
            });
        }
    };
    if !planned_parent.starts_with(&real_root) {
        return Err(escapes());
    }
    // A missing component that is a link leads nowhere: not a name to create.
    if parent
        .ancestors()
        .take_while(|a| !a.exists())
        .any(|a| std::fs::symlink_metadata(a).is_ok())
    {
        warn!(path = %uri, "file write refused: a parent is a dangling link");
        return Err(FileError::BadPath("parent is a dangling link".into()));
    }
    if let Some(existing) = parent.ancestors().find(|a| a.exists()) {
        if !existing.is_dir() {
            return Err(not_a_directory());
        }
    }

    std::fs::create_dir_all(parent).map_err(|e| {
        warn!(path = %uri, error = %e, "mkdir -p failed");
        FileError::Io("mkdir failed")
    })?;
    let real_parent = std::fs::canonicalize(parent).map_err(|e| {
        warn!(path = %uri, error = %e, "file directory cannot be resolved");
        FileError::Io("file write failed")
    })?;
    if !real_parent.starts_with(&real_root) {
        return Err(escapes());
    }

    let target = real_parent.join(name);
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            warn!(path = %uri, "file write refused: the target is a link");
            return Err(FileError::BadPath("target is a link".into()));
        }
        Ok(meta) if meta.is_dir() => {
            return Err(FileError::BadPath("target is a directory".into()));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            warn!(path = %uri, error = %e, "file target cannot be checked");
            return Err(FileError::Io("file write failed"));
        }
    }

    write_atomic_keep_mode(&target, body).map_err(|e| {
        warn!(path = %uri, error = %e, "file write failed");
        FileError::Io("file write failed")
    })
}

// ── Helpers ────────────────────────────────────────

fn service_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "file root not configured (set SANDSTAR_FILE_ROOT or SANDSTAR_WEB_DIR/files)",
    )
        .into_response()
}

fn bad_request(reason: &str) -> Response {
    (StatusCode::BAD_REQUEST, reason.to_string()).into_response()
}

/// Join `root` with a URI-supplied relative path, rejecting any segment
/// that could escape the root (`..`, absolute, drive-prefix, NUL). This is
/// the syntax check only: links are followed later, in `read_checked` and
/// `write_checked`.
pub(crate) fn safe_join(root: &Path, uri: &str) -> Result<PathBuf, String> {
    if uri.contains('\0') {
        return Err("path contains NUL".into());
    }
    if uri.len() > MAX_URI_LEN {
        return Err("path too long".into());
    }
    let cleaned = uri.trim_start_matches('/');
    if cleaned.is_empty() {
        return Err("empty path".into());
    }
    let mut buf = root.to_path_buf();
    for seg in cleaned.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err("'..' is not allowed".into());
        }
        if seg.len() > MAX_SEGMENT_LEN {
            return Err("path segment too long".into());
        }
        // Reject absolute-like segments (Windows drive letters, leading backslash).
        if seg.contains('\\') || (seg.len() >= 2 && seg.as_bytes()[1] == b':') {
            return Err("invalid path segment".into());
        }
        buf.push(seg);
    }
    // A path of only `/` and `.` names the root itself, not a file in it.
    if buf == root {
        return Err("empty path".into());
    }
    if !buf.starts_with(root) {
        return Err("path escapes root".into());
    }
    Ok(buf)
}

fn guess_content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("sab") => "application/octet-stream",
        Some("sax") => "text/xml; charset=utf-8",
        Some("xml") => "text/xml; charset=utf-8",
        Some("json") => "application/json",
        Some("txt") => "text/plain; charset=utf-8",
        Some("kit") => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

// ── Test utilities ─────────────────────────────────

/// Serialises env-var-mutating tests across this module and
/// `editor_assets::tests`. Exposed `pub(crate)` so sibling test modules
/// can acquire the same lock.
#[cfg(test)]
pub(crate) fn test_env_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

// ── Tests ──────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_join_accepts_plain_segments() {
        let root = PathBuf::from("/srv/root");
        let r = safe_join(&root, "app.sab").unwrap();
        assert_eq!(r, PathBuf::from("/srv/root/app.sab"));
    }

    #[test]
    fn safe_join_accepts_nested() {
        let root = PathBuf::from("/srv/root");
        let r = safe_join(&root, "kits/control/ConstFloat.kit").unwrap();
        assert_eq!(r, PathBuf::from("/srv/root/kits/control/ConstFloat.kit"));
    }

    #[test]
    fn safe_join_strips_leading_slash() {
        let root = PathBuf::from("/srv/root");
        let r = safe_join(&root, "/app.sab").unwrap();
        assert_eq!(r, PathBuf::from("/srv/root/app.sab"));
    }

    #[test]
    fn safe_join_rejects_dotdot() {
        let root = PathBuf::from("/srv/root");
        let e = safe_join(&root, "../etc/passwd").unwrap_err();
        assert!(e.contains(".."));
    }

    #[test]
    fn safe_join_rejects_nul() {
        let root = PathBuf::from("/srv/root");
        let e = safe_join(&root, "app.sab\0.bak").unwrap_err();
        assert!(e.contains("NUL"));
    }

    #[test]
    fn safe_join_rejects_backslash_segment() {
        let root = PathBuf::from("/srv/root");
        let e = safe_join(&root, "foo\\bar").unwrap_err();
        assert!(e.contains("invalid"));
    }

    #[test]
    fn safe_join_rejects_drive_letter_segment() {
        let root = PathBuf::from("/srv/root");
        let e = safe_join(&root, "C:/etc/passwd").unwrap_err();
        assert!(e.contains("invalid"));
    }

    #[test]
    fn safe_join_rejects_empty() {
        let root = PathBuf::from("/srv/root");
        assert!(safe_join(&root, "").is_err());
        assert!(safe_join(&root, "/").is_err());
    }

    #[test]
    fn content_type_maps_extensions() {
        assert_eq!(
            guess_content_type(Path::new("a.sab")),
            "application/octet-stream"
        );
        assert_eq!(
            guess_content_type(Path::new("a.sax")),
            "text/xml; charset=utf-8"
        );
        assert_eq!(guess_content_type(Path::new("a.json")), "application/json");
        assert_eq!(
            guess_content_type(Path::new("a.unknown")),
            "application/octet-stream"
        );
    }

    fn env_lock() -> &'static std::sync::Mutex<()> {
        super::test_env_lock()
    }

    #[tokio::test]
    async fn get_file_returns_503_without_root() {
        let _g = env_lock().lock().unwrap();
        std::env::remove_var(FILE_ROOT_ENV);
        std::env::remove_var(super::super::editor_assets::WEB_DIR_ENV);
        let tree = std::sync::Arc::new(std::sync::RwLock::new(
            crate::sox::sox_handlers::ComponentTree::new_with_manifest(std::sync::Arc::new(
                crate::sox::sox_handlers::ManifestDb::load(""),
            )),
        ));
        let state = SoxState {
            tree,
            manifest_db: std::sync::Arc::new(crate::sox::sox_handlers::ManifestDb::load("")),
            dyn_store: None,
        };
        let response = get_file(AxumPath("app.sab".into()), State(state)).await;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "expected 503 when root unset"
        );
    }

    #[tokio::test]
    async fn put_then_get_roundtrip() {
        let _g = env_lock().lock().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        std::env::set_var(FILE_ROOT_ENV, tmp.path());
        let state = SoxState {
            tree: std::sync::Arc::new(std::sync::RwLock::new(
                crate::sox::sox_handlers::ComponentTree::new_with_manifest(std::sync::Arc::new(
                    crate::sox::sox_handlers::ManifestDb::load(""),
                )),
            )),
            manifest_db: std::sync::Arc::new(crate::sox::sox_handlers::ManifestDb::load("")),
            dyn_store: None,
        };
        let body = Bytes::from_static(b"hello sab");
        let resp = put_file(
            AxumPath("demo/app.sab".into()),
            State(state.clone()),
            body.clone(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        let got = get_file(AxumPath("demo/app.sab".into()), State(state)).await;
        assert_eq!(got.status(), StatusCode::OK);
        // Body check via axum is awkward without full pipeline — the
        // earlier PUT having written to disk, we verify via direct fs.
        let disk = tmp.path().join("demo/app.sab");
        assert_eq!(std::fs::read(&disk).unwrap(), b"hello sab");
        std::env::remove_var(FILE_ROOT_ENV);
    }

    // ── Real-location checks (R-15, S-160) ─────────────

    fn bad(reason: &str) -> FileError {
        FileError::BadPath(reason.into())
    }

    /// Names in `dir`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    /// A directory link `link` → `target`: a symbolic link on Unix, a
    /// junction on Windows (no privilege needed there).
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let done = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(done.status.success(), "mklink /J failed: {done:?}");
        }
    }

    #[test]
    fn safe_join_rejects_a_path_that_names_the_root() {
        let root = PathBuf::from("/srv/root");
        assert!(safe_join(&root, ".").is_err());
        assert!(safe_join(&root, "/././/").is_err());
    }

    #[test]
    fn a_path_past_the_length_limits_or_with_nul_is_refused_before_the_disk() {
        let root = tempfile::tempdir().unwrap();
        let long_segment = "s".repeat(MAX_SEGMENT_LEN + 1);
        let long_path = "a/".repeat(MAX_URI_LEN / 2) + "b";
        let multi_byte = "ö".repeat(MAX_SEGMENT_LEN / 2 + 1);
        for (uri, reason) in [
            (long_segment.as_str(), "path segment too long"),
            (multi_byte.as_str(), "path segment too long"),
            (long_path.as_str(), "path too long"),
            ("a\0b", "path contains NUL"),
        ] {
            assert_eq!(read_checked(root.path(), uri), Err(bad(reason)));
            assert_eq!(write_checked(root.path(), uri, b"x"), Err(bad(reason)));
        }
        assert!(names(root.path()).is_empty(), "nothing was created");
        // At the limit the name is taken.
        let at_limit = "s".repeat(200);
        write_checked(root.path(), &at_limit, b"x").unwrap();
        assert_eq!(read_checked(root.path(), &at_limit).unwrap(), b"x");
    }

    #[test]
    fn write_replaces_the_file_and_does_not_write_into_the_old_one() {
        let root = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        write_checked(root.path(), "a.kit", b"old bytes").unwrap();
        // A second name for the old file: it keeps the old bytes only if
        // the write put a new file in place.
        let kept = holder.path().join("old.kit");
        std::fs::hard_link(root.path().join("a.kit"), &kept).unwrap();

        write_checked(root.path(), "a.kit", b"new").unwrap();
        assert_eq!(std::fs::read(root.path().join("a.kit")).unwrap(), b"new");
        assert_eq!(std::fs::read(&kept).unwrap(), b"old bytes");
    }

    #[test]
    fn read_serves_a_regular_file_only() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("kits")).unwrap();
        std::fs::write(root.path().join("kits/a.kit"), b"kit").unwrap();

        assert_eq!(read_checked(root.path(), "kits/a.kit").unwrap(), b"kit");
        assert_eq!(read_checked(root.path(), "/kits/./a.kit").unwrap(), b"kit");
        assert_eq!(read_checked(root.path(), "kits"), Err(FileError::NotFound));
        assert_eq!(
            read_checked(root.path(), "kits/missing.kit"),
            Err(FileError::NotFound)
        );
        assert_eq!(
            read_checked(root.path(), "kits/a.kit/below"),
            Err(FileError::NotFound)
        );
        assert_eq!(
            read_checked(root.path(), "../x"),
            Err(bad("'..' is not allowed"))
        );
    }

    #[test]
    fn write_creates_missing_directories_and_replaces_the_whole_file() {
        let root = tempfile::tempdir().unwrap();
        write_checked(root.path(), "kits/control/a.kit", b"a longer first body").unwrap();
        write_checked(root.path(), "kits/control/a.kit", b"short").unwrap();
        let dir = root.path().join("kits/control");
        assert_eq!(std::fs::read(dir.join("a.kit")).unwrap(), b"short");
        assert_eq!(names(&dir), ["a.kit"], "no temp file left");

        write_checked(root.path(), "empty.bin", b"").unwrap();
        assert_eq!(std::fs::read(root.path().join("empty.bin")).unwrap(), b"");
    }

    #[test]
    fn write_and_read_keep_a_multi_byte_name() {
        let root = tempfile::tempdir().unwrap();
        let uri = "kits/ölçüm-温度.xml";
        write_checked(root.path(), uri, "değer".as_bytes()).unwrap();
        assert_eq!(read_checked(root.path(), uri).unwrap(), "değer".as_bytes());
        assert_eq!(names(&root.path().join("kits")), ["ölçüm-温度.xml"]);
    }

    #[test]
    fn write_refuses_a_directory_target_and_a_file_as_parent() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("kits")).unwrap();
        std::fs::write(root.path().join("a.txt"), b"keep").unwrap();

        assert_eq!(
            write_checked(root.path(), "kits", b"x"),
            Err(bad("target is a directory"))
        );
        assert_eq!(
            write_checked(root.path(), "a.txt/b.txt", b"x"),
            Err(bad("parent is not a directory"))
        );
        assert_eq!(
            write_checked(root.path(), "a.txt/new/b.txt", b"x"),
            Err(bad("parent is not a directory"))
        );
        assert_eq!(std::fs::read(root.path().join("a.txt")).unwrap(), b"keep");
        assert_eq!(names(root.path()), ["a.txt", "kits"]);
        assert!(names(&root.path().join("kits")).is_empty());
    }

    #[test]
    fn a_root_that_is_gone_answers_no_root() {
        let holder = tempfile::tempdir().unwrap();
        let gone = holder.path().join("gone");
        assert_eq!(read_checked(&gone, "a.txt"), Err(FileError::NoRoot));
        assert_eq!(write_checked(&gone, "a.txt", b"x"), Err(FileError::NoRoot));
        assert!(names(holder.path()).is_empty(), "nothing was created");
    }

    #[test]
    fn a_directory_link_out_of_the_root_is_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("sub")).unwrap();
        std::fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        link_dir(outside.path(), &root.path().join("out"));

        // The file is there, and reachable through the link by plain file I/O.
        assert_eq!(
            std::fs::read(root.path().join("out/secret.txt")).unwrap(),
            b"secret"
        );
        assert_eq!(
            read_checked(root.path(), "out/secret.txt"),
            Err(FileError::NotFound)
        );

        for uri in [
            "out/new.txt",
            "out/secret.txt",
            "out/sub/new.txt",
            "out/made/deeper/new.txt",
        ] {
            assert_eq!(
                write_checked(root.path(), uri, b"x"),
                Err(bad("path escapes root")),
                "{uri}"
            );
        }
        assert_eq!(names(outside.path()), ["secret.txt", "sub"]);
        assert!(names(&outside.path().join("sub")).is_empty());
        assert_eq!(
            std::fs::read(outside.path().join("secret.txt")).unwrap(),
            b"secret"
        );
    }

    #[test]
    fn a_link_to_a_sibling_that_shares_the_roots_name_is_outside() {
        let holder = tempfile::tempdir().unwrap();
        let root = holder.path().join("root");
        let sibling = holder.path().join("root-evil");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("secret.txt"), b"secret").unwrap();
        link_dir(&sibling, &root.join("out"));

        assert_eq!(
            read_checked(&root, "out/secret.txt"),
            Err(FileError::NotFound)
        );
        assert_eq!(
            write_checked(&root, "out/new.txt", b"x"),
            Err(bad("path escapes root"))
        );
        assert_eq!(names(&sibling), ["secret.txt"]);
    }

    #[test]
    fn a_write_tells_nothing_about_what_is_behind_a_link_out_of_the_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("file"), b"x").unwrap();
        link_dir(outside.path(), &root.path().join("out"));

        // A file out there, and a name that is not there: the same answer.
        for uri in ["out/file/x/y.txt", "out/nothing/x/y.txt"] {
            assert_eq!(
                write_checked(root.path(), uri, b"x"),
                Err(bad("path escapes root")),
                "{uri}"
            );
        }
        assert_eq!(names(outside.path()), ["file"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_directory_link_is_not_a_place_to_write() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("missing"), root.path().join("d")).unwrap();

        for uri in ["d/f.txt", "d/a/f.txt"] {
            assert_eq!(
                write_checked(root.path(), uri, b"x"),
                Err(bad("parent is a dangling link")),
                "{uri}"
            );
        }
        assert!(names(outside.path()).is_empty(), "nothing was created");
        assert_eq!(
            read_checked(root.path(), "d/f.txt"),
            Err(FileError::NotFound)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_file_keeps_its_permission_bits() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("a.kit");
        std::fs::write(&file, b"old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        write_checked(root.path(), "a.kit", b"new").unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o644);
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
    }

    #[test]
    fn a_directory_link_that_stays_in_the_root_is_followed() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("real")).unwrap();
        std::fs::write(root.path().join("real/a.txt"), b"a").unwrap();
        link_dir(&root.path().join("real"), &root.path().join("alias"));

        assert_eq!(read_checked(root.path(), "alias/a.txt").unwrap(), b"a");
        write_checked(root.path(), "alias/b.txt", b"b").unwrap();
        assert_eq!(std::fs::read(root.path().join("real/b.txt")).unwrap(), b"b");
    }

    #[test]
    fn a_root_that_is_itself_a_link_works() {
        let holder = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(holder.path().join("real")).unwrap();
        let root = holder.path().join("root");
        link_dir(&holder.path().join("real"), &root);

        write_checked(&root, "kits/a.kit", b"kit").unwrap();
        assert_eq!(read_checked(&root, "kits/a.kit").unwrap(), b"kit");
        assert_eq!(
            std::fs::read(holder.path().join("real/kits/a.kit")).unwrap(),
            b"kit"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_link_out_of_the_root_is_neither_read_nor_written() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, b"secret").unwrap();
        std::os::unix::fs::symlink(&secret, root.path().join("leak.txt")).unwrap();

        assert_eq!(
            read_checked(root.path(), "leak.txt"),
            Err(FileError::NotFound)
        );
        assert_eq!(
            write_checked(root.path(), "leak.txt", b"overwritten"),
            Err(bad("target is a link"))
        );
        assert_eq!(std::fs::read(&secret).unwrap(), b"secret");
        assert_eq!(names(outside.path()), ["secret.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_never_a_write_target() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("real.txt"), b"real").unwrap();
        std::os::unix::fs::symlink(root.path().join("real.txt"), root.path().join("alias.txt"))
            .unwrap();
        std::os::unix::fs::symlink(
            root.path().join("nowhere"),
            root.path().join("dangling.txt"),
        )
        .unwrap();

        // A link to a file in the root is read, but not written through.
        assert_eq!(read_checked(root.path(), "alias.txt").unwrap(), b"real");
        for uri in ["alias.txt", "dangling.txt"] {
            assert_eq!(
                write_checked(root.path(), uri, b"x"),
                Err(bad("target is a link")),
                "{uri}"
            );
        }
        assert_eq!(
            std::fs::read(root.path().join("real.txt")).unwrap(),
            b"real"
        );
        assert!(!root.path().join("nowhere").exists());
    }

    #[test]
    fn file_errors_map_to_their_statuses() {
        let status = |e: FileError| e.into_response("a.txt").status();
        assert_eq!(status(FileError::NoRoot), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(status(bad("x")), StatusCode::BAD_REQUEST);
        assert_eq!(status(FileError::NotFound), StatusCode::NOT_FOUND);
        assert_eq!(
            status(FileError::Io("file read failed")),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn handlers_answer_404_for_a_directory_and_400_for_a_refused_write() {
        let _g = env_lock().lock().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("kits")).unwrap();
        std::env::set_var(FILE_ROOT_ENV, tmp.path());
        let state = SoxState {
            tree: std::sync::Arc::new(std::sync::RwLock::new(
                crate::sox::sox_handlers::ComponentTree::new_with_manifest(std::sync::Arc::new(
                    crate::sox::sox_handlers::ManifestDb::load(""),
                )),
            )),
            manifest_db: std::sync::Arc::new(crate::sox::sox_handlers::ManifestDb::load("")),
            dyn_store: None,
        };
        let got = get_file(AxumPath("kits".into()), State(state.clone())).await;
        assert_eq!(got.status(), StatusCode::NOT_FOUND);
        let put = put_file(
            AxumPath("kits".into()),
            State(state.clone()),
            Bytes::from_static(b"x"),
        )
        .await;
        assert_eq!(put.status(), StatusCode::BAD_REQUEST);
        let put = put_file(AxumPath(".".into()), State(state), Bytes::from_static(b"x")).await;
        assert_eq!(put.status(), StatusCode::BAD_REQUEST);
        std::env::remove_var(FILE_ROOT_ENV);
    }
}
