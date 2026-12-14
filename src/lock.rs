//! Per-(project, script, branch) owner lock used to make concurrent `fog`
//! startups deterministic.
//!
//! When two instances try to start the same script in the same git project on
//! the same branch (e.g. two worktrees, or a human plus an agent), the owner
//! lock ensures exactly one of them performs the reclaim of any existing
//! instance. The lock is held only for the startup critical section (scan →
//! reclaim → spawn services) and released once the instance is serving, so a
//! later worktree switch can still replace it.
//!
//! The branch is part of the identity: `fog dev --branch A` and
//! `fog dev --branch B` are different instances and do not contend, so multiple
//! branches of the same repo can run concurrently.
//!
//! [`flock`] is used because it is released automatically when the holding
//! process dies, so stale locks are impossible. The lock file lives in the
//! temp directory, namespaced by a hash of the (project, script, branch)
//! identity.

use crate::error::FogResult;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Attempts to take an exclusive, non-blocking lock on `file`.
///
/// Returns `Ok(true)` when the lock was acquired and `Ok(false)` when another
/// process already holds it.
#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `file` owns a valid descriptor.
    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(err)
    }
}

/// Releases the exclusive lock held on `file`.
#[cfg(unix)]
fn unlock(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `file` owns a valid descriptor.
    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Byte range used to represent the owner lock on Windows, placed far beyond
/// any holder metadata the file stores.
///
/// Windows byte-range locks are mandatory (unlike Unix `flock`), so locking
/// offset 0 — where the holder JSON lives — would make the metadata unreadable
/// to other processes, breaking `HeldBy(Some(..))`. Locking a byte past the
/// payload keeps the exclusive claim while leaving the payload readable
/// (locking beyond EOF is allowed).
#[cfg(windows)]
const LOCK_BYTE_OFFSET: u64 = 1 << 40;

/// Builds the `OVERLAPPED` identifying the lock byte. `LockFileEx` and
/// `UnlockFileEx` must reference the same range, so both go through here.
#[cfg(windows)]
fn lock_overlapped() -> windows_sys::Win32::System::IO::OVERLAPPED {
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    // Writing union fields is safe (only reads are not), so no `unsafe` here.
    overlapped.Anonymous.Anonymous.Offset = (LOCK_BYTE_OFFSET & 0xffff_ffff) as u32;
    overlapped.Anonymous.Anonymous.OffsetHigh = (LOCK_BYTE_OFFSET >> 32) as u32;
    overlapped
}

/// Attempts to take an exclusive, non-blocking lock on `file`.
///
/// Windows file locks are released automatically when the owning handle is
/// closed or the process exits, matching `flock`'s stale-lock safety.
#[cfg(windows)]
fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    let mut overlapped = lock_overlapped();
    // SAFETY: the handle is owned by `file` and `overlapped` is fully zeroed
    // except for the lock offset.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Ok(false)
    } else {
        Err(err)
    }
}

/// Releases the exclusive lock held on `file`.
#[cfg(windows)]
fn unlock(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    let mut overlapped = lock_overlapped();
    // SAFETY: the handle is owned by `file` and `overlapped` is fully zeroed
    // except for the lock offset.
    let ok = unsafe { UnlockFileEx(file.as_raw_handle() as _, 0, 1, 0, &mut overlapped) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Runs `f` while holding an exclusive lock on `path` (created if missing),
/// so a read-modify-write of a small shared state file cannot interleave with
/// another process doing the same.
///
/// Best-effort by design: an unavailable lock file or an unsupported platform
/// still runs `f` (after a short wait), because losing the update beats
/// blocking a launch on a locking problem.
pub fn with_file_lock<T>(path: &Path, f: impl FnOnce() -> T) -> T {
    with_file_lock_timeout(path, Duration::from_secs(2), f).0
}

/// Like [`with_file_lock`], but waits up to `timeout` for the lock before
/// running `f` unlocked. For operations whose body takes seconds (e.g. a
/// dnsmasq restart), where the default ~2s wait would routinely expire and
/// the lock would never actually serialize anything.
///
/// Returns `(value, held)`: `held` is false when the wait timed out (or the
/// lock file could not be opened) and `f` ran unlocked, so callers that
/// cannot tolerate the race can surface it instead of silently proceeding.
pub fn with_file_lock_timeout<T>(
    path: &Path,
    timeout: Duration,
    f: impl FnOnce() -> T,
) -> (T, bool) {
    const WAIT_STEP_MS: u64 = 5;
    let started = std::time::Instant::now();
    let Ok(file) = ({
        // The sidecar may live in a state dir that does not exist yet; opening
        // the lock must not depend on the payload's own write creating it.
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    }) else {
        return (f(), false);
    };
    let mut held = false;
    while started.elapsed() < timeout {
        match try_lock_exclusive(&file) {
            Ok(true) => {
                held = true;
                break;
            }
            Ok(false) => std::thread::sleep(Duration::from_millis(WAIT_STEP_MS)),
            Err(_) => break,
        }
    }
    let out = f();
    if held {
        let _ = unlock(&file);
    } else {
        // The wait timed out; running the update unlocked is the documented
        // trade-off, but a wedged launch usually starts here.
        tracing::debug!(
            lock = %path.display(),
            waited_ms = started.elapsed().as_millis() as u64,
            "shared state lock unavailable, updated without it"
        );
    }
    (out, held)
}

/// FNV-1a 64-bit hash of the `(project, script, branch)` identity, hex-encoded.
///
/// Deterministic across processes so two fog instances derive the same lock
/// path. A `None` branch (outside a git worktree) hashes the plain
/// `(project, script)` pair, preserving pre-branch behavior.
pub fn identity_hash(project: &str, script: &str, branch: Option<&str>) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let identity = match branch {
        Some(b) => format!("{project}\u{1}{script}\u{1}{b}"),
        None => format!("{project}\u{1}{script}"),
    };
    for b in identity.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Returns the lock file path for a given (project, script, branch) identity.
pub fn owner_lock_path(project: &str, script: &str, branch: Option<&str>) -> PathBuf {
    std::env::temp_dir().join(format!(
        "fog-owner-{}.lock",
        identity_hash(project, script, branch)
    ))
}

/// Current epoch time in milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Metadata about the process currently holding the owner lock.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HolderInfo {
    /// PID of the holding fog process.
    pub pid: u32,
    /// Epoch milliseconds when the holder started.
    pub started_at: u64,
    /// Project identity the holder serves.
    pub project: String,
    /// Script name the holder runs.
    pub script: String,
    /// Branch the holder serves, if any.
    pub branch: Option<String>,
}

/// Result of a non-blocking acquire attempt.
#[derive(Debug)]
pub enum AcquireResult {
    /// This process now holds the lock.
    Locked(OwnerLock),
    /// Another process holds the lock (with its metadata, if readable).
    HeldBy(Option<HolderInfo>),
}

/// A held owner lock. Dropping it releases the underlying `flock`.
#[derive(Debug)]
pub struct OwnerLock {
    file: File,
}

impl OwnerLock {
    /// Attempts to acquire the owner lock for `(project, script, branch)`
    /// without blocking.
    pub fn try_acquire(
        project: &str,
        script: &str,
        branch: Option<&str>,
    ) -> FogResult<AcquireResult> {
        let path = owner_lock_path(project, script, branch);
        let started = std::time::Instant::now();
        let hash = identity_hash(project, script, branch);
        // Not `truncate(true)` here on purpose: opening with truncate would
        // wipe a held lock's payload before we even attempt `flock`.
        #[allow(clippy::suspicious_open_options)]
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)?;
        if try_lock_exclusive(&file)? {
            write_payload(&file, project, script, branch)?;
            tracing::debug!(
                hash = %hash,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "owner lock acquired"
            );
            Ok(AcquireResult::Locked(OwnerLock { file }))
        } else {
            let holder = read_payload(&path).ok().flatten();
            tracing::debug!(
                hash = %hash,
                holder_pid = holder.as_ref().map(|h| h.pid),
                "owner lock held by another instance"
            );
            Ok(AcquireResult::HeldBy(holder))
        }
    }

    /// Acquires the owner lock, retrying until `timeout` elapses.
    ///
    /// Returns `None` on timeout. A holder that crashes mid-start releases its
    /// lock automatically, so this succeeds early instead of waiting the full
    /// timeout.
    pub fn acquire_with_timeout(
        project: &str,
        script: &str,
        branch: Option<&str>,
        timeout: Duration,
    ) -> FogResult<Option<OwnerLock>> {
        let deadline = std::time::Instant::now() + timeout;
        let started = std::time::Instant::now();
        let hash = identity_hash(project, script, branch);
        tracing::debug!(
            hash = %hash,
            timeout_ms = timeout.as_millis() as u64,
            "owner lock wait started"
        );
        loop {
            match Self::try_acquire(project, script, branch)? {
                AcquireResult::Locked(lock) => {
                    let waited_ms = started.elapsed().as_millis() as u64;
                    if waited_ms > 0 {
                        tracing::debug!(
                            hash = %hash,
                            waited_ms,
                            "owner lock acquired after waiting"
                        );
                    }
                    return Ok(Some(lock));
                }
                AcquireResult::HeldBy(_) => {
                    if std::time::Instant::now() >= deadline {
                        tracing::warn!(
                            hash = %hash,
                            waited_ms = started.elapsed().as_millis() as u64,
                            "owner lock wait timed out"
                        );
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
}

impl Drop for OwnerLock {
    fn drop(&mut self) {
        // The unlock is process-wide, so the pid identifies the holder even
        // though the path is no longer in scope here.
        tracing::debug!(pid = std::process::id(), "owner lock released");
        let _ = unlock(&self.file);
    }
}

fn write_payload(file: &File, project: &str, script: &str, branch: Option<&str>) -> io::Result<()> {
    let info = HolderInfo {
        pid: std::process::id(),
        started_at: now_ms(),
        project: project.to_string(),
        script: script.to_string(),
        branch: branch.map(String::from),
    };
    let json = serde_json::to_string(&info).unwrap_or_default();
    let mut file = file.try_clone()?;
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(json.as_bytes())?;
    file.flush()
}

fn read_payload(path: &Path) -> io::Result<Option<HolderInfo>> {
    let mut contents = String::new();
    let mut file = File::open(path)?;
    file.read_to_string(&mut contents)?;
    Ok(serde_json::from_str(contents.trim()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_identity(tag: &str) -> (String, String) {
        (
            format!("{}-{}-{}", tag, std::process::id(), tag.len()),
            "dev".to_string(),
        )
    }

    #[test]
    fn test_identity_hash_stable_and_distinct() {
        let a = identity_hash("proj-a", "dev", None);
        let b = identity_hash("proj-a", "dev", None);
        let c = identity_hash("proj-a", "test", None);
        let d = identity_hash("proj-b", "dev", None);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn test_identity_hash_branch_scoped() {
        // Same project+script on different branches must not contend...
        assert_ne!(
            identity_hash("proj", "dev", Some("main")),
            identity_hash("proj", "dev", Some("feature-x"))
        );
        // ...while the same branch maps to the same lock.
        assert_eq!(
            identity_hash("proj", "dev", Some("feature-x")),
            identity_hash("proj", "dev", Some("feature-x"))
        );
        // A branch instance differs from a branch-less instance.
        assert_ne!(
            identity_hash("proj", "dev", None),
            identity_hash("proj", "dev", Some("main"))
        );
    }

    #[test]
    fn test_lock_contention_and_release() {
        let (project, script) = unique_identity("contend");
        let a = OwnerLock::try_acquire(&project, &script, None).expect("open lock");
        let lock_a = match a {
            AcquireResult::Locked(l) => l,
            _ => panic!("first acquire should succeed"),
        };
        // A second, independently opened descriptor must conflict.
        match OwnerLock::try_acquire(&project, &script, None).expect("open lock") {
            AcquireResult::HeldBy(info) => {
                let info = info.expect("holder metadata readable");
                assert_eq!(info.pid, std::process::id());
                assert_eq!(info.script, script);
                assert_eq!(info.project, project);
                assert!(info.started_at > 0);
            }
            AcquireResult::Locked(_) => panic!("second acquire must be denied"),
        }
        // Releasing lets another acquire succeed.
        drop(lock_a);
        let b = OwnerLock::try_acquire(&project, &script, None).expect("open lock");
        match b {
            AcquireResult::Locked(_) => {}
            AcquireResult::HeldBy(_) => panic!("lock should be free after drop"),
        }
    }

    #[test]
    fn test_lock_branch_does_not_contend() {
        let (project, script) = unique_identity("branch");
        let a = OwnerLock::try_acquire(&project, &script, Some("main")).expect("open lock");
        let lock_a = match a {
            AcquireResult::Locked(l) => l,
            _ => panic!("first acquire should succeed"),
        };
        // A different branch on the same project+script must NOT contend.
        match OwnerLock::try_acquire(&project, &script, Some("feature-x")).expect("open lock") {
            AcquireResult::Locked(_) => {}
            AcquireResult::HeldBy(_) => panic!("different branch must not contend"),
        }
        // The same branch still contends.
        match OwnerLock::try_acquire(&project, &script, Some("main")).expect("open lock") {
            AcquireResult::HeldBy(_) => {}
            AcquireResult::Locked(_) => panic!("same branch must contend"),
        }
        drop(lock_a);
    }

    #[test]
    fn test_acquire_with_timeout_when_held() {
        let (project, script) = unique_identity("timeout");
        let a = OwnerLock::try_acquire(&project, &script, None).expect("open lock");
        let lock_a = match a {
            AcquireResult::Locked(l) => l,
            _ => panic!("first acquire should succeed"),
        };
        let start = std::time::Instant::now();
        let got =
            OwnerLock::acquire_with_timeout(&project, &script, None, Duration::from_millis(150))
                .expect("timeout acquire");
        assert!(got.is_none());
        assert!(start.elapsed() >= Duration::from_millis(100));
        drop(lock_a);
    }
}
