//! Filesystem primitives: locks, durable atomic writes, and cleanup.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::Digest;
use super::error::{Result, io_at};

/// The prefix of unfinished files.
const TEMP_PREFIX: &str = ".tmp-";

/// Unfinished files older than this belong to a dead process. Index segments
/// are written outside the scope locks, so age is the only safe signal.
const TEMP_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// An exclusive lock on one file, released on drop or when the process dies.
///
/// Each acquisition opens its own handle, so it also excludes other threads
/// and sessions in this process.
#[derive(Debug)]
pub(super) struct FileLock {
    _file: File,
}

impl FileLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        let file = private_options()
            .create(true)
            .open(path)
            .map_err(io_at(path))?;
        file.lock().map_err(io_at(path))?;
        Ok(Self { _file: file })
    }
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Creates `path` and its parents, readable only by the owner on Unix, and
/// makes the new entries durable.
pub(super) fn create_private_dir(path: &Path) -> Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dir(parent)?;
    }
    #[cfg(unix)]
    let builder = {
        let mut builder = fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    match builder.create(path) {
        Ok(()) => {}
        // Another process got there first.
        Err(_) if path.is_dir() => return Ok(()),
        Err(error) => return Err(io_at(path)(error)),
    }
    path.parent().map_or(Ok(()), sync_dir)
}

/// Makes a rename or creation inside `dir` survive power loss. Windows offers
/// no directory flush.
pub(super) fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    if !dir.as_os_str().is_empty() {
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(io_at(dir))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Writes `parts` to `dir/name` so that the name only ever refers to the old
/// complete file or the new complete file. `check` sees the finished temporary
/// file before it takes the name.
pub(super) fn write_atomic(
    dir: &Path,
    name: &str,
    parts: &[&[u8]],
    check: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let temp = dir.join(format!(
        "{TEMP_PREFIX}{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        // A leftover from a dead process that had the same id is replaced.
        let mut file = private_options()
            .create(true)
            .truncate(true)
            .open(&temp)
            .map_err(io_at(&temp))?;
        for part in parts {
            file.write_all(part).map_err(io_at(&temp))?;
        }
        file.sync_all().map_err(io_at(&temp))?;
        drop(file);
        check(&temp)?;
        let target = dir.join(name);
        replace(&temp, &target).map_err(io_at(&target))
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    // The name is taken, so for every reader the write has happened: this is
    // a success. A directory flush that fails risks only the old name coming
    // back after a crash, and a caller told "failed" would retry a commit
    // that already happened. `Pack::write` flushes again where the answer
    // must be known before a manifest lists the file.
    let _ = sync_dir(dir);
    Ok(())
}

/// How long [`replace`] keeps trying on Windows.
#[cfg(windows)]
const REPLACE_WAIT: Duration = Duration::from_secs(1);

/// Moves `from` onto `to`, replacing it, in one step as far as every reader
/// can tell.
///
/// Windows refuses to replace a file that is open anywhere, even in a reader
/// that allows deletion, and antivirus scans hold new files the same way.
/// Readers hold a manifest for microseconds, so the rename is retried until
/// one lets go.
fn replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    return fs::rename(from, to);
    #[cfg(windows)]
    {
        let deadline = std::time::Instant::now() + REPLACE_WAIT;
        loop {
            let error = match fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(error) => error,
            };
            let transient = !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
            );
            if !transient || std::time::Instant::now() >= deadline {
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Deletes the files in `dir` whose name starts with a digest not in `keep`,
/// and long-abandoned temporary files. Returns how many went.
///
/// A file that cannot be deleted (open elsewhere, on Windows) is left for next
/// time.
pub(super) fn sweep(dir: &Path, keep: &HashSet<Digest>) -> Result<usize> {
    let mut removed = 0;
    for entry in fs::read_dir(dir).map_err(io_at(dir))? {
        let entry = entry.map_err(io_at(dir))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let path: PathBuf = entry.path();
        let unused = match name.split('.').next().and_then(|id| id.parse().ok()) {
            Some(id) => !keep.contains(&id),
            None => name.starts_with(TEMP_PREFIX) && is_abandoned(&path),
        };
        if unused && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

fn is_abandoned(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age > TEMP_MAX_AGE)
}
