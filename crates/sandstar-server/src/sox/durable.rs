//! Writing a saved file so that a power cut leaves the old file or the new
//! one, never an empty or a half-written one.
//!
//! A rename puts the new name in place at once, but the bytes of the file
//! and the rename itself reach the disk later, when the kernel gets to them.
//! A power cut in between can leave the new name on a file with no content.
//! So the file is flushed before it is renamed, and its directory after.
//!
//! This is file I/O: on the runtime thread it belongs in `spawn_blocking`.

use std::io::Write as _;
use std::path::Path;

/// Write `data` to `path` (made anew, or emptied first) and flush it to the
/// disk. The file is whole on the disk when this returns `Ok`.
pub(crate) fn write_synced(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::File::create(path)?;
    f.write_all(data)?;
    f.sync_all()
}

/// Flush a file that was written by other means (a copy) to the disk.
pub(crate) fn sync_file(path: &Path) -> std::io::Result<()> {
    // Opened for reading where that is enough: a copy takes the mode of
    // its source, and a read-only source must not fail the flush.
    #[cfg(unix)]
    let f = std::fs::File::open(path)?;
    // Windows does not flush a file opened for reading.
    #[cfg(not(unix))]
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.sync_all()
}

/// [`write_synced`], and on a failure the part that was written is removed:
/// a disk that is full must not stay full of a file nothing reads.
pub(crate) fn write_synced_or_remove(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let result = write_synced(path, data);
    if result.is_err() {
        // Best effort; the error below is what counts.
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Flush the directory `path` is in, so that a rename to `path` survives a
/// power cut.
///
/// A failure is logged and not returned: the file is in place already, and
/// the caller has nothing to undo. Without the flush the rename may be lost
/// in a power cut, which leaves the file that was there before.
pub(crate) fn sync_dir_of(path: &Path) {
    #[cfg(unix)]
    {
        let dir = match path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        if let Err(e) = std::fs::File::open(dir).and_then(|d| d.sync_all()) {
            tracing::warn!(
                dir = %dir.display(),
                error = %e,
                "saved file is in place, but its directory could not be flushed to disk"
            );
        }
    }
    // Windows has no flush of a directory. The service runs on Linux.
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// The whole milliseconds since `started`, for the log lines that say how
/// long a save took: with the flush a save takes as long as the storage
/// needs, and the wait at shutdown is bounded (`LAST_SAVE_WAIT`).
pub(crate) fn elapsed_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_synced_makes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.json");
        write_synced(&p, b"new").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"new");
    }

    #[test]
    fn write_synced_empties_a_longer_file_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.json.tmp");
        std::fs::write(&p, b"a much longer leftover").unwrap();
        write_synced(&p, b"new").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"new");
    }

    #[test]
    fn write_synced_fails_when_the_name_is_taken_by_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.json.tmp");
        std::fs::create_dir(&p).unwrap();
        assert!(write_synced(&p, b"new").is_err());
        assert!(p.is_dir());
    }

    #[test]
    fn write_synced_or_remove_leaves_nothing_of_a_failed_write() {
        let dir = tempfile::tempdir().unwrap();
        // The directory is not there: the write fails, and no file is left.
        let p = dir.path().join("gone").join("a.json.tmp");
        assert!(write_synced_or_remove(&p, b"new").is_err());
        assert!(!p.exists());
        let ok = dir.path().join("a.json.tmp");
        write_synced_or_remove(&ok, b"new").unwrap();
        assert_eq!(std::fs::read(&ok).unwrap(), b"new");
    }

    #[test]
    fn sync_file_flushes_a_copy_and_fails_for_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("a.json");
        let to = dir.path().join("a.json.bak");
        std::fs::write(&from, b"content").unwrap();
        std::fs::copy(&from, &to).unwrap();
        sync_file(&to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"content");
        assert!(sync_file(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn elapsed_ms_counts_whole_milliseconds_from_the_start() {
        let started = std::time::Instant::now();
        assert!(elapsed_ms(started) < 60_000);
        let earlier = started.checked_sub(std::time::Duration::from_millis(250));
        // A clock that cannot go back that far has nothing to check.
        if let Some(earlier) = earlier {
            let ms = elapsed_ms(earlier);
            assert!((250..60_000).contains(&ms), "{ms}");
        }
    }

    #[test]
    fn sync_dir_of_does_not_fail_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        // A directory that is there, one that is not, and a bare file name.
        sync_dir_of(&dir.path().join("a.json"));
        sync_dir_of(&dir.path().join("gone").join("a.json"));
        sync_dir_of(Path::new("a.json"));
    }
}
