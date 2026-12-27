//! Path checks and an atomic write for the two places that take a file path
//! from a request: SOX file transfer and HTTP `/file/*` (R-15).
//!
//! A path is compared by component and on its real location: the part that
//! exists is canonicalized, so a symbolic link cannot lead out of an allowed
//! directory.
//!
//! This is file I/O: on the runtime thread it belongs in `spawn_blocking`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Makes the temp name of each [`write_atomic`] call its own, so two writes
/// of one file at the same time do not meet in one temp file.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// `path` is one of `dirs` or below it, compared by path components
/// (`/tmp` does not admit `/tmpX`).
pub(crate) fn under_any(path: &Path, dirs: &[PathBuf]) -> bool {
    dirs.iter().any(|d| path.starts_with(d))
}

/// `path` with its longest existing prefix canonicalized (links resolved)
/// and the remaining, not yet existing components appended. Where a
/// missing directory would really be created. A stat error is an error,
/// never "missing".
pub(crate) fn resolve_existing(path: &Path) -> Result<PathBuf, &'static str> {
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    for anc in path.ancestors() {
        match anc.try_exists() {
            Ok(true) => {
                let mut out = std::fs::canonicalize(anc).map_err(|e| {
                    tracing::warn!(path = ?anc, err = %e, "cannot resolve path");
                    "invalid path"
                })?;
                out.extend(rest.iter().rev());
                return Ok(out);
            }
            Ok(false) => match anc.file_name() {
                Some(name) => rest.push(name),
                None => return Err("invalid path"),
            },
            Err(e) => {
                tracing::warn!(path = ?anc, err = %e, "cannot stat path");
                return Err("invalid path");
            }
        }
    }
    Err("invalid path")
}

/// Write `data` to `path` atomically: a new temp file in the same
/// directory (never an existing file or link), flushed, then renamed over
/// the target, and the directory flushed after that. A failure leaves the
/// old file as it was. The file is a new one: it gets the process default
/// permissions.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    write_atomic_with(path, data, None)
}

/// [`write_atomic`], and on Unix a file that is replaced keeps its
/// permission bits. The owner still becomes the process user: the old file
/// is not written to, it is replaced.
pub(crate) fn write_atomic_keep_mode(path: &Path, data: &[u8]) -> std::io::Result<()> {
    // Off Unix the only bit is "read-only", which would stop the rename.
    let old = if cfg!(unix) {
        match std::fs::metadata(path) {
            Ok(meta) => Some(meta.permissions()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    write_atomic_with(path, data, old)
}

fn write_atomic_with(
    path: &Path,
    data: &[u8],
    permissions: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no parent directory"))?;
    if path.file_name().is_none() {
        return Err(std::io::Error::other("no file name"));
    }
    // The temp name does not carry the file's name, so a name at the length
    // limit of the file system can still be written.
    let tmp = dir.join(format!(
        ".sox-{}-{}.tmp",
        std::process::id(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));

    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        if let Some(permissions) = permissions {
            f.set_permissions(permissions)?;
        }
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    match result {
        // So that the rename itself survives a power cut (S-140).
        Ok(()) => crate::sox::durable::sync_dir_of(path),
        Err(_) => {
            let _ = std::fs::remove_file(&tmp); // best effort; the error below is what counts
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_any_compares_by_component() {
        let dirs = [PathBuf::from("/tmp"), PathBuf::from("/srv/files")];
        assert!(under_any(Path::new("/tmp"), &dirs));
        assert!(under_any(Path::new("/tmp/a/b"), &dirs));
        assert!(under_any(Path::new("/srv/files/x"), &dirs));
        assert!(!under_any(Path::new("/tmpX/a"), &dirs));
        assert!(!under_any(Path::new("/srv/filesystem"), &dirs));
        assert!(!under_any(Path::new("/srv"), &dirs));
        assert!(!under_any(Path::new("/tmp"), &[]));
    }

    #[test]
    fn resolve_existing_keeps_the_missing_tail() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        let got = resolve_existing(&dir.path().join("a").join("b.txt")).expect("resolve");
        assert_eq!(got, root.join("a").join("b.txt"));
        assert_eq!(resolve_existing(dir.path()).expect("resolve"), root);
    }

    #[test]
    fn write_atomic_replaces_the_file_and_leaves_no_temp() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = dir.path().join("cfg.xml");
        std::fs::write(&file, b"old").expect("old");
        write_atomic(&file, b"new content").expect("write");
        assert_eq!(std::fs::read(&file).expect("read"), b"new content");
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("ls").count(),
            1,
            "no temp file left"
        );
    }

    #[test]
    fn write_atomic_takes_a_name_at_the_length_limit() {
        let dir = tempfile::tempdir().expect("tmpdir");
        // Short enough for a Windows path, far longer than fits beside a
        // temp suffix if the temp name were built from it.
        let name = format!("{}.kit", "n".repeat(180));
        write_atomic(&dir.path().join(&name), b"kit").expect("write");
        assert_eq!(std::fs::read(dir.path().join(&name)).expect("read"), b"kit");
    }

    #[test]
    fn writes_of_one_file_at_the_same_time_all_succeed() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = dir.path().join("cfg.xml");
        let failed: usize = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8u8)
                .map(|n| {
                    let file = &file;
                    scope.spawn(move || {
                        (0..25)
                            .filter(|_| write_atomic(file, &[n; 64]).is_err())
                            .count()
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().expect("join")).sum()
        });
        // Windows can refuse a rename while another thread renames onto the
        // same name; the file is still whole. On Unix none may fail.
        if cfg!(unix) {
            assert_eq!(failed, 0);
        }
        let got = std::fs::read(&file).expect("read");
        assert_eq!(got.len(), 64);
        assert!(got.iter().all(|b| *b == got[0]), "one writer's bytes only");
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("ls").count(),
            1,
            "no temp file left"
        );
    }

    #[cfg(unix)]
    #[test]
    fn keep_mode_carries_the_permission_bits_over() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = dir.path().join("a.kit");
        std::fs::write(&file, b"old").expect("old");
        for mode in [0o640, 0o755, 0o444] {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).expect("chmod");
            write_atomic_keep_mode(&file, b"new").expect("write");
            let got = std::fs::metadata(&file).expect("stat").permissions().mode() & 0o7777;
            assert_eq!(got, mode);
            assert_eq!(std::fs::read(&file).expect("read"), b"new");
        }
        // A file that was not there is simply created.
        write_atomic_keep_mode(&dir.path().join("b.kit"), b"b").expect("new file");
    }

    #[test]
    fn write_atomic_fails_into_a_missing_directory_and_leaves_nothing() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = dir.path().join("missing").join("cfg.xml");
        assert!(write_atomic(&file, b"x").is_err());
        assert_eq!(std::fs::read_dir(dir.path()).expect("ls").count(), 0);
    }
}
