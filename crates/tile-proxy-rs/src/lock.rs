//! Port of `FileLock.php`: a per-tile exclusive `flock()` on the tile's
//! `-.metadata` file, polled non-blockingly every <= 50 ms until a deadline.
//!
//! The sequence per attempt is identical to PHP:
//! `mkdirp(dirname)` → `fopen(c+b)` → `flock(LOCK_EX|LOCK_NB)` → compare the
//! path's `(dev, ino)` with the open handle (a pruner may have unlinked or
//! replaced the inode) → otherwise close, sleep `min(50ms, remaining)`, retry.
//! Because it is the same OS primitive on the same file, a Rust process and a
//! PHP-FPM worker sharing one cache directory exclude each other correctly.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Process-wide lock counters (exported via the admin endpoint / bench).
#[derive(Debug, Default)]
pub struct LockStats {
    pub acquired: AtomicU64,
    pub acquired_after_wait: AtomicU64,
    pub retries: AtomicU64,
    pub timeouts: AtomicU64,
    pub stale_inode: AtomicU64,
}

pub static LOCK_STATS: LockStats = LockStats {
    acquired: AtomicU64::new(0),
    acquired_after_wait: AtomicU64::new(0),
    retries: AtomicU64::new(0),
    timeouts: AtomicU64::new(0),
    stale_inode: AtomicU64::new(0),
};

#[derive(Debug)]
pub struct FileLock {
    file: Option<File>,
}

impl FileLock {
    /// `FileLock::acquire($path, $timeout, $create)`.
    ///
    /// * `Ok(Some(lock))` – locked the current inode at `path`.
    /// * `Ok(None)` – timed out (or `create == false` and the file is missing).
    /// * `Err(_)` – invalid timeout, or directory/file creation kept failing
    ///   until the deadline (PHP throws `RuntimeException` in both cases).
    pub fn acquire(path: &Path, timeout: f64, create: bool) -> io::Result<Option<FileLock>> {
        if !timeout.is_finite() || timeout < 0.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Lock timeout must be finite and non-negative",
            ));
        }
        let start = Instant::now();
        let deadline = start + Duration::from_secs_f64(timeout);
        let mut waited = false;
        loop {
            if create {
                if let Some(parent) = path.parent() {
                    if let Err(e) = mkdirp(parent) {
                        // A pruner can remove the directory between mkdir() and is_dir();
                        // let the open attempt below recover within the lock budget.
                        if Instant::now() >= deadline {
                            return Err(e);
                        }
                    }
                }
            }

            let mut opts = OpenOptions::new();
            opts.read(true).write(true).mode(0o666);
            if create {
                opts.create(true);
            }
            match opts.open(path) {
                Err(e) => {
                    if !create {
                        return Ok(None);
                    }
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            e.kind(),
                            format!("Could not open lock file \"{}\"", path.display()),
                        ));
                    }
                }
                Ok(file) => {
                    if try_flock_exclusive(&file) {
                        if is_current_file(&file, path) {
                            LOCK_STATS.acquired.fetch_add(1, Ordering::Relaxed);
                            if waited {
                                LOCK_STATS
                                    .acquired_after_wait
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            return Ok(Some(FileLock { file: Some(file) }));
                        }
                        LOCK_STATS.stale_inode.fetch_add(1, Ordering::Relaxed);
                    }
                    drop(file);
                }
            }

            let now = Instant::now();
            if now >= deadline {
                LOCK_STATS.timeouts.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            let remaining = deadline - now;
            // usleep((int)min(50000, ceil($remaining * 1e6)))
            let micros = (remaining.as_secs_f64() * 1e6).ceil().min(50_000.0) as u64;
            LOCK_STATS.retries.fetch_add(1, Ordering::Relaxed);
            waited = true;
            std::thread::sleep(Duration::from_micros(micros));
        }
    }

    pub fn release(&mut self) {
        if let Some(file) = self.file.take() {
            // Explicitly unlock before closing so a concurrent fork()/exec() in
            // another thread cannot transiently extend the OFD flock past drop().
            // SAFETY: valid owned open file descriptor.
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            drop(file);
        }
    }

    pub fn is_held(&self) -> bool {
        self.file.is_some()
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        self.release();
    }
}

fn try_flock_exclusive(file: &File) -> bool {
    loop {
        // SAFETY: plain syscall on an owned, open descriptor.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return true;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// `FileLock::isCurrentFile()`: the path must still name the locked inode.
fn is_current_file(file: &File, path: &Path) -> bool {
    match (std::fs::metadata(path), file.metadata()) {
        (Ok(current), Ok(opened)) => current.dev() == opened.dev() && current.ino() == opened.ino(),
        _ => false,
    }
}

/// `Utils::mkdirp()`: `@mkdir($dir, 0777, true) || is_dir($dir)`.
pub fn mkdirp(dir: &Path) -> io::Result<()> {
    match std::fs::create_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(_) if dir.is_dir() => Ok(()),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("Directory \"{}\" was not created", dir.display()),
        )),
    }
}

/// PHP `touch($path)`: set atime+mtime to now, creating the file if missing.
pub fn touch(path: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: valid C string, NULL times = "now" for both atime and mtime.
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), std::ptr::null(), 0) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o666)
            .open(path)?;
        return Ok(());
    }
    Err(err)
}

/// Set a file's mtime/atime to an explicit unix timestamp (corpus generation, tests).
pub fn set_file_times(path: &Path, atime: i64, mtime: i64) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let times = [
        libc::timespec {
            tv_sec: atime as libc::time_t,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: mtime as libc::time_t,
            tv_nsec: 0,
        },
    ];
    // SAFETY: valid C string and a 2-element timespec array.
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
