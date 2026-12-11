//! Filesystem primitives: locks, durable atomic writes, and cleanup.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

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
/// Windows can refuse to replace a file that another process has open, or
/// that an antivirus scan is reading. Readers hold a manifest for
/// microseconds, so the rename is retried until one lets go.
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

/// Marks `path` as in use for the age-based sweeps: a file not modified
/// within the day gets the current time, so however often it is read it is
/// touched at most once a day. Best effort, as a file that cannot be touched
/// is still used.
pub(super) fn touch(path: &Path) {
    let fresh = fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < TEMP_MAX_AGE);
    if fresh {
        return;
    }
    let now = SystemTime::now();
    let _ = OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(now));
}

/// Deletes the files in `dir` whose name starts with a digest not in `keep`,
/// and long-abandoned temporary files. A build journal for a live pack goes
/// once it has been abandoned for a day. Returns how many files went.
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
            Some(id) if name.ends_with(PARTIAL_SUFFIX) => {
                !keep.contains(&id) || older_than(&path, TEMP_MAX_AGE)
            }
            Some(id) => !keep.contains(&id),
            None => name.starts_with(TEMP_PREFIX) && older_than(&path, TEMP_MAX_AGE),
        };
        if unused && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// How long an index segment built for a spec nobody has asked for since
/// stays, so a model or chunker change does not keep a full set of vectors
/// for good.
pub(super) const STALE_SPEC_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Deletes the `<pack>.<spec>.idx` files in `dir` whose pack is in `live`
/// but whose spec is not in `wanted`, once older than [`STALE_SPEC_MAX_AGE`].
/// Returns how many went.
///
/// Age is all there is to go on: a spec is "in use" exactly when somebody
/// asks for its segment, and a build or a load touches the file ([`touch`]).
pub(super) fn sweep_stale_specs(
    dir: &Path,
    live: &HashSet<Digest>,
    wanted: &HashSet<Digest>,
) -> Result<usize> {
    let mut removed = 0;
    for entry in fs::read_dir(dir).map_err(io_at(dir))? {
        let entry = entry.map_err(io_at(dir))?;
        let path = entry.path();
        let Some((pack, spec)) = segment_name(&entry.file_name()) else {
            continue;
        };
        let stale = live.contains(&pack)
            && !wanted.contains(&spec)
            && older_than(&path, STALE_SPEC_MAX_AGE);
        if stale && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// The file-name suffix of a build journal.
pub(super) const PARTIAL_SUFFIX: &str = ".partial";

/// The pack and spec a segment's file name names.
pub(super) fn segment_name(name: &OsStr) -> Option<(Digest, Digest)> {
    let mut parts = name.to_str()?.split('.');
    let pack = parts.next()?.parse().ok()?;
    let spec = parts.next()?.parse().ok()?;
    (parts.next() == Some("idx") && parts.next().is_none()).then_some((pack, spec))
}

fn older_than(path: &Path, max_age: Duration) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age > max_age)
}
