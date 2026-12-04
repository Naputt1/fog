use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const READ_TIMEOUT_SECS: u64 = 5;
/// How long the IPC thread waits for the App to execute a per-service
/// `start`/`stop`/`restart` request before answering with a timeout.
const CONTROL_TIMEOUT_SECS: u64 = 30;
/// Maximum accepted length for a single IPC request line.
const MAX_IPC_LINE_LEN: usize = 8192;
/// Upper bound for a `logs` request's `tail`, so a single request cannot
/// request an unbounded backfill.
const MAX_LOG_TAIL: usize = 10_000;
/// Poll interval while following a log file or the proxy queue.
const LOG_FOLLOW_POLL_MS: u64 = 150;
/// How long a follow loop keeps waiting for output after the underlying
/// service has stopped before ending the stream.
const LOG_FOLLOW_IDLE: Duration = Duration::from_secs(15);

mod types;
pub use types::*;
mod handoff;
pub use handoff::*;
mod server;
pub use server::{
    cleanup_socket, find_instances, query_logs, query_status, query_terminal_snapshot,
    sanitize_service_name, send_kill, send_kill_with_reuse, send_service_action, spawn_server,
};
#[allow(unused_imports)]
pub(crate) use server::{
    client_closed, handle_connection, handle_logs, proxy_running, read_tail_lines,
    send_service_action_with_timeout, service_running, stream_proxy_log, stream_service_log,
    write_log_entry,
};
pub mod transport;
pub use transport::connect_async;

/// Returns the per-user directory holding this user's fog instance endpoints
/// and logs.
///
/// On Unix this is `$TMPDIR/fog-<uid>`, so the socket never lives in the
/// shared, world-writable temp directory where another local user could
/// connect to it. The directory is created and locked down to `0700` by
/// [`ensure_instance_dir`] when a listener binds. On Windows the per-user temp
/// directory already isolates it.
pub fn instance_dir() -> PathBuf {
    std::env::temp_dir().join(instance_dir_name())
}

/// Name of the per-user instance directory under the temp dir.
#[cfg(unix)]
fn instance_dir_name() -> String {
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    format!("fog-{uid}")
}

/// Name of the per-user instance directory under the temp dir. Windows' temp
/// directory is already per-user, so no uid is needed.
#[cfg(windows)]
fn instance_dir_name() -> String {
    "fog".to_string()
}

/// Returns the socket path for a given PID: `$TMPDIR/fog-<uid>/fog-<pid>.sock`.
pub fn socket_path(pid: u32) -> PathBuf {
    instance_dir().join(format!("fog-{pid}.sock"))
}

/// Returns the directory holding an instance's captured logs:
/// `$TMPDIR/fog-<uid>/fog-<pid>.logs/`. Every run (interactive or detached)
/// tees each service's raw PTY output into `<service>.log` here; detached runs
/// also write their own diagnostics to `daemon.log`.
pub fn instance_log_dir(pid: u32) -> PathBuf {
    instance_dir().join(format!("fog-{pid}.logs"))
}

/// Returns the socket path for the current process.
pub fn current_socket_path() -> PathBuf {
    socket_path(std::process::id())
}

/// Spawns `fog <script>` detached (mirroring `daemonize`), waits until the child
/// reports that every service has started, and returns its PID. Returns
/// `io::Error` on spawn failure or if the child exits / never becomes ready
/// during startup.
///
/// `branch` is passed through as `--branch` when set; `extra_args` are appended
/// to the child's command line (used by `fog restart` to replay `--share`), and
/// `extra_env` is added to the child's environment (used to carry the
/// cross-instance start chain).
pub fn spawn_detached(
    config_path: &Path,
    script: &str,
    branch: Option<&str>,
    extra_args: &[String],
    extra_env: &[(&str, String)],
    timeout: Duration,
) -> io::Result<u32> {
    const POLL_MS: u64 = 100;
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fog"));
    let mut cmd = Command::new(&exe);
    cmd.arg("--config")
        .arg(config_path)
        .arg(script)
        .env("FOG_DAEMON_CHILD", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(b) = branch {
        cmd.arg("--branch").arg(b);
    }
    cmd.args(extra_args);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    crate::process::detach_command(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| io::Error::other(format!("could not start fog '{script}': {e}")))?;
    let pid = child.id();
    let socket = socket_path(pid);
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match query_status(&socket) {
            Ok(status) if status.started => return Ok(pid),
            _ => {}
        }
        if child.try_wait().ok().flatten().is_some() {
            return Err(io::Error::other(format!(
                "fog '{script}' (pid {pid}) exited during startup: {}; logs: {}",
                daemon_error_hint(pid).unwrap_or_else(|| "no error line in daemon.log".into()),
                instance_log_dir(pid).display()
            )));
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "fog '{script}' (pid {pid}) did not become ready within {}s: {}; logs: {}",
                timeout.as_secs(),
                daemon_error_hint(pid).unwrap_or_else(|| "no error line in daemon.log".into()),
                instance_log_dir(pid).display()
            )));
        }
        std::thread::sleep(Duration::from_millis(POLL_MS));
    }
}

/// Last `error:` line from a daemon's log (falling back to its last non-empty
/// line), so a failed startup reports the cause without opening the log.
pub fn daemon_error_hint(pid: u32) -> Option<String> {
    const TAIL_BYTES: usize = 64 * 1024;
    let raw = std::fs::read_to_string(instance_log_dir(pid).join("daemon.log")).ok()?;
    let tail = if raw.len() > TAIL_BYTES {
        let mut start = raw.len() - TAIL_BYTES;
        while !raw.is_char_boundary(start) {
            start += 1;
        }
        &raw[start..]
    } else {
        &raw
    };
    tail.lines()
        .rfind(|line| line.contains("error:"))
        .or_else(|| tail.lines().rev().find(|line| !line.trim().is_empty()))
        .map(clean_error_line)
}

/// Unwraps the `Error: Custom { kind: …, error: "…" }` debug form that a
/// daemon's `main` prints for an `io::Error`, so hints read like the message
/// the child actually failed with.
fn clean_error_line(line: &str) -> String {
    let line = line.trim();
    if !line.starts_with("Error: Custom {") {
        return line.to_string();
    }
    let Some(start) = line.find(", error: \"") else {
        return line.to_string();
    };
    let rest = &line[start + ", error: \"".len()..];
    let Some(end) = rest.rfind("\" }") else {
        return line.to_string();
    };
    let mut out = String::new();
    let mut chars = rest[..end].chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push(' '),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

/// Creates the per-user instance directory (if needed) and restricts it to the
/// owner (`0700` on Unix). Callers that bind an instance socket should invoke
/// this first so the endpoint is unreachable by other local users.
///
/// # Errors
/// Returns an error if the directory cannot be created or secured.
pub fn ensure_instance_dir() -> io::Result<PathBuf> {
    let dir = instance_dir();
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&dir)?.permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&dir, perms)?;
    }
    Ok(dir)
}

/// What a prune pass removed, or would remove for a dry run.
#[derive(Debug, Default)]
pub struct PruneSummary {
    /// Log directories removed (or that a dry run would remove).
    pub removed: Vec<PathBuf>,
    /// Total bytes of captured logs reclaimed.
    pub bytes: u64,
    /// Stale socket files removed; crashed instances leave these behind.
    pub sockets: usize,
    /// Instances left alone because they are still running.
    pub running: usize,
}

/// Removes the log directories of instances that are no longer running,
/// keeping the most recent one so `fog logs <pid>` can still read the run that
/// just finished.
///
/// Every run creates `fog-<pid>.logs` and never removes it, so without this the
/// captured logs of every past run accumulate in the temp directory.
pub fn prune_stale_instance_logs() {
    let _ = prune_instance_dirs(&instance_dir(), true, false);
}

/// Prunes an instance directory: log directories and stale socket files whose
/// PID is gone. With `keep_newest` the most recent finished run's logs stay
/// readable. `dry_run` reports without deleting anything. Best-effort: an entry
/// that cannot be inspected or removed is skipped.
pub fn prune_instance_dirs(root: &Path, keep_newest: bool, dry_run: bool) -> PruneSummary {
    let Ok(entries) = std::fs::read_dir(root) else {
        return PruneSummary::default();
    };
    let mut summary = PruneSummary::default();
    let mut finished: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let mut sockets: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(pid) = instance_entry_pid(&path, ".logs") {
            if crate::process::is_pid_alive(pid) {
                summary.running += 1;
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            finished.push((modified, path));
        } else if instance_entry_pid(&path, ".sock")
            .is_some_and(|pid| !crate::process::is_pid_alive(pid))
        {
            // A live socket belongs to a running instance: leave it alone.
            sockets.push(path);
        }
    }

    // Newest first, so `keep_newest` leaves the latest finished run readable.
    finished.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    if keep_newest && !finished.is_empty() {
        finished.remove(0);
    }
    for (_, path) in finished {
        summary.bytes += dir_size(&path);
        if !dry_run {
            let _ = std::fs::remove_dir_all(&path);
        }
        summary.removed.push(path);
    }
    for path in sockets {
        if !dry_run {
            let _ = std::fs::remove_file(&path);
        }
        summary.sockets += 1;
    }
    summary
}

/// Total size of the regular files directly inside `dir`. A log directory is
/// flat: one `.log` per service plus the daemon's own files.
fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
        .sum()
}

/// Extracts the PID from an instance entry name (`fog-<pid><suffix>`).
fn instance_entry_pid(path: &Path, suffix: &str) -> Option<u32> {
    path.file_name()?
        .to_str()?
        .strip_prefix("fog-")?
        .strip_suffix(suffix)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::LogEntry;
    use std::collections::VecDeque;
    use std::fs::{self};
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn test_socket_path_format() {
        let path = socket_path(12345);
        assert_eq!(path, instance_dir().join("fog-12345.sock"));
    }

    #[test]
    fn test_find_instances_sorted() {
        // Not asserting the temp dir is empty: other running `fog` instances
        // may legitimately have sockets there. Just verify the scan returns a
        // sorted list (and does not choke on unrelated files).
        let instances = find_instances().unwrap();
        for w in instances.windows(2) {
            assert!(w[0].0 <= w[1].0, "instances must be sorted by pid");
        }
    }

    /// A scratch instance directory, so the prune tests never touch the real
    /// `$TMPDIR/fog-<uid>` (running `cargo test` must not wipe a developer's
    /// own finished-run logs).
    fn temp_instance_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "fog-test-prune-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    /// PIDs far above anything alive, so entries built from them count as
    /// finished instances.
    fn dead_pids() -> [u32; 2] {
        let base = 3_900_000 + (std::process::id() % 500) * 2;
        let pids = [base, base + 1];
        for pid in pids {
            assert!(!crate::process::is_pid_alive(pid));
        }
        pids
    }

    #[test]
    fn test_prune_instance_dirs_removes_finished_and_keeps_running() {
        let root = temp_instance_root("finished");
        let [dead, also_dead] = dead_pids();
        let live = std::process::id();
        fs::create_dir_all(root.join(format!("fog-{live}.logs"))).unwrap();
        for pid in [dead, also_dead] {
            let dir = root.join(format!("fog-{pid}.logs"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("web.log"), "0123456789").unwrap();
            fs::write(root.join(format!("fog-{pid}.sock")), "").unwrap();
        }
        fs::write(root.join(format!("fog-{live}.sock")), "").unwrap();

        let summary = prune_instance_dirs(&root, false, false);

        assert!(
            root.join(format!("fog-{live}.logs")).is_dir(),
            "live logs kept"
        );
        assert!(
            root.join(format!("fog-{live}.sock")).exists(),
            "live socket kept"
        );
        for pid in [dead, also_dead] {
            assert!(!root.join(format!("fog-{pid}.logs")).exists());
            assert!(!root.join(format!("fog-{pid}.sock")).exists());
        }
        assert_eq!(summary.removed.len(), 2);
        assert_eq!(summary.bytes, 20);
        assert_eq!(summary.sockets, 2);
        assert_eq!(summary.running, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_prune_instance_dirs_keeps_newest_finished_run() {
        let root = temp_instance_root("keep");
        let [older, newer] = dead_pids();
        for pid in [older, newer] {
            fs::create_dir_all(root.join(format!("fog-{pid}.logs"))).unwrap();
            // A distinct mtime per directory: both are created back to back.
            std::thread::sleep(Duration::from_millis(20));
        }

        let summary = prune_instance_dirs(&root, true, false);

        assert!(!root.join(format!("fog-{older}.logs")).exists());
        assert!(
            root.join(format!("fog-{newer}.logs")).is_dir(),
            "the most recent finished run must stay readable"
        );
        assert_eq!(summary.removed.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_prune_instance_dirs_dry_run_removes_nothing() {
        let root = temp_instance_root("dry");
        let [dead, _] = dead_pids();
        let dir = root.join(format!("fog-{dead}.logs"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("web.log"), "0123456789").unwrap();
        fs::write(root.join(format!("fog-{dead}.sock")), "").unwrap();

        let summary = prune_instance_dirs(&root, false, true);

        assert!(dir.is_dir(), "a dry run must not delete anything");
        assert!(root.join(format!("fog-{dead}.sock")).exists());
        assert_eq!(summary.removed.len(), 1);
        assert_eq!(summary.bytes, 10);
        assert_eq!(summary.sockets, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_prune_instance_dirs_missing_root_is_quiet() {
        let summary = prune_instance_dirs(
            &std::env::temp_dir().join("fog-test-prune-does-not-exist"),
            false,
            false,
        );
        assert!(summary.removed.is_empty());
        assert_eq!(summary.bytes, 0);
    }

    #[test]
    fn test_stream_service_log_follows_after_truncation() {
        let dir = std::env::temp_dir().join(format!("fog-test-follow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Fill past the tail window so the follow reader starts at a high
        // offset: a stale offset is what truncation has to recover from.
        let path = dir.join("web.log");
        let mut f = fs::File::create(&path).unwrap();
        for _ in 0..200_000 {
            let _ = writeln!(f, "old output line");
        }
        drop(f);

        let sock = instance_dir().join(format!("fog-test-follow-{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        let listener = super::transport::Listener::bind(&sock).unwrap();
        let state = IpcState::new("dev".to_string(), None, None, false);
        state.services.lock().unwrap().push(ServiceStatus {
            name: "web".into(),
            running: true,
            health: "unknown".into(),
            endpoints: Vec::new(),
            shutdown_cmd: None,
            shared: false,
            port_names: Vec::new(),
            skipped: false,
        });
        let state = Arc::new(state);
        let server_dir = dir.clone();
        let server = thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            stream_service_log(&mut stream, &state, &server_dir, "web", 3, true);
        });

        let mut client = super::transport::connect(&sock).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut client = BufReader::new(client);
        let mut line = String::new();
        assert!(
            read_until(&mut client, &mut line, "old output line"),
            "the tail must arrive before truncation"
        );

        // The tee truncates a log that outgrows its cap; a follower parked at
        // the old offset must rewind and pick up the new content.
        let mut f = fs::File::create(&path).unwrap();
        let _ = writeln!(f, "after truncation");
        drop(f);
        assert!(
            read_until(&mut client, &mut line, "after truncation"),
            "a follower must resume reading a truncated log from the start"
        );

        drop(client);
        let _ = server.join();
        let _ = fs::remove_file(&sock);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Reads lines until one contains `needle` or `timeout` elapses.
    fn read_until(
        reader: &mut BufReader<super::transport::Stream>,
        line: &mut String,
        needle: &str,
    ) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            line.clear();
            match reader.read_line(line) {
                Ok(0) => return false,
                Ok(_) if line.contains(needle) => return true,
                Ok(_) => {}
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => return false,
            }
        }
        false
    }

    #[test]
    fn test_server_and_client_roundtrip() {
        // Build the state before wrapping it in an Arc so the plain `config_dir`
        // field (which is set once, before the server shares the state) can be
        // populated, mirroring `run_script`.
        let mut state = IpcState::new("dev".to_string(), None, None, false);
        state.services.lock().unwrap().push(ServiceStatus {
            name: "web".into(),
            running: true,
            health: "healthy".into(),
            endpoints: Vec::new(),
            shutdown_cmd: None,
            shared: false,
            port_names: Vec::new(),
            skipped: false,
        });
        state.proxy.lock().unwrap().replace(ProxyStatus {
            running: true,
            port: 8080,
        });
        state.config_dir = Some("/srv/example".to_string());
        let state = Arc::new(state);

        let path = instance_dir().join("fog-test-roundtrip.sock");
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap();
            handle_connection(stream, server_state);
        });

        let resp = query_status(&path).unwrap();
        server.join().unwrap();

        assert_eq!(resp.script, "dev");
        assert_eq!(resp.pid, std::process::id());
        assert!(resp.started_at > 0);
        assert_eq!(resp.config_dir.as_deref(), Some("/srv/example"));
        assert_eq!(resp.services.len(), 1);
        assert_eq!(resp.services[0].name, "web");
        assert_eq!(resp.services[0].health, "healthy");
        let proxy = resp.proxy.unwrap();
        assert_eq!(proxy.port, 8080);
        assert!(proxy.running);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_kill_sets_flag() {
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let path = instance_dir().join("fog-test-kill.sock");
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap();
            handle_connection(stream, server_state);
        });

        send_kill(&path).unwrap();
        server.join().unwrap();

        assert!(state.kill_flag.load(Ordering::SeqCst));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_terminate_instances_sends_kill_request() {
        // A live socket server must receive the kill request even though the
        // instance PID is long gone; the nonexistent PID also exercises the
        // signal fallback path without signalling anything real.
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let path = instance_dir().join("fog-test-terminate.sock");
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap();
            handle_connection(stream, server_state);
        });

        let n = terminate_instances(&[(999_999_u32, path.clone())]);
        server.join().unwrap();

        assert!(state.kill_flag.load(Ordering::SeqCst));
        assert_eq!(n, 1);

        let _ = fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn test_reclaim_receives_handoffs() {
        // Build a real PTY master fd to transfer.
        let pty = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let master_fd = pty.master.as_raw_fd().expect("pty master fd");
        let dup_fd = unsafe { libc::dup(master_fd) };
        assert!(dup_fd >= 0);

        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        state.handoff_results.lock().unwrap().push(HandoffItem {
            name: "db".into(),
            pid: 99_999,
            fd: dup_fd,
            history: Vec::new(),
            rows: 0,
            cols: 0,
        });
        state.handoff_prepared.store(true, Ordering::SeqCst);

        let path = instance_dir().join("fog-test-reclaim.sock");
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap();
            handle_connection(stream, server_state);
        });

        let outcome = reclaim(&path, &["db".to_string()], false);
        server.join().unwrap();
        assert!(
            outcome.error.is_none(),
            "reclaim error: {:?}",
            outcome.error
        );
        assert!(!outcome.incomplete);
        assert_eq!(outcome.handoffs.len(), 1);
        assert_eq!(outcome.handoffs[0].name, "db");
        assert!(outcome.handoffs[0].fd >= 0);
        assert!(state.kill_flag.load(Ordering::SeqCst));
        assert_eq!(
            state.reuse_skip.lock().unwrap().clone(),
            vec!["db".to_string()]
        );
        assert!(state.handoff_done.load(Ordering::SeqCst));

        // SAFETY: the returned fd is owned by the test.
        unsafe { libc::close(outcome.handoffs[0].fd) };
        let _ = fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn test_reclaim_transfers_history_and_force() {
        // A full-session takeover (force=true) carries screen history and its
        // source size across the socket.
        let pty = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 40,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let master_fd = pty.master.as_raw_fd().expect("pty master fd");
        let dup_fd = unsafe { libc::dup(master_fd) };
        assert!(dup_fd >= 0);

        let history = b"hello \x1b[31mworld\x1b[0m\r\n".to_vec();
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        state.handoff_results.lock().unwrap().push(HandoffItem {
            name: "web".into(),
            pid: 99_999,
            fd: dup_fd,
            history: history.clone(),
            rows: 40,
            cols: 100,
        });
        state.handoff_prepared.store(true, Ordering::SeqCst);

        let path = instance_dir().join("fog-test-history.sock");
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap();
            handle_connection(stream, server_state);
        });

        let outcome = reclaim(&path, &["web".to_string()], true);
        server.join().unwrap();
        assert!(
            outcome.error.is_none(),
            "reclaim error: {:?}",
            outcome.error
        );
        assert_eq!(outcome.handoffs.len(), 1);
        let got = &outcome.handoffs[0];
        assert_eq!(got.name, "web");
        assert_eq!(got.history, history);
        assert_eq!(got.rows, 40);
        assert_eq!(got.cols, 100);
        assert!(state.handoff_all.load(Ordering::SeqCst));

        // SAFETY: the returned fd is owned by the test.
        unsafe { libc::close(got.fd) };
        let _ = fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn test_reclaim_reports_eof_when_fd_never_arrives() {
        // If the sender's fd transfer fails it closes the connection instead of
        // writing a refusal line (which the receiver would read as fd payload).
        // The receiver must surface that as an EOF error without hanging.
        let path = instance_dir().join("fog-test-reclaim-eof.sock");
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            // Consume the reclaim request first; closing before the client has
            // written it makes that write fail with EPIPE.
            let mut byte = [0u8; 1];
            let mut request = Vec::new();
            while request.last() != Some(&b'\n') {
                if io::Read::read(&mut stream, &mut byte).unwrap() == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            // pid 999999999 does not exist; the orphan guard's kill is a no-op.
            let line =
                r#"{"type":"handoff","name":"web","pid":999999999,"rows":0,"cols":0,"history":""}"#;
            io::Write::write_all(&mut stream, format!("{line}\n").as_bytes()).unwrap();
            io::Write::flush(&mut stream).unwrap();
            // Drop without sending an fd: the receiver sees EOF.
        });

        let started = std::time::Instant::now();
        let outcome = reclaim(&path, &["web".to_string()], true);
        server.join().unwrap();
        let error = outcome.error.expect("reclaim should report the failure");
        assert!(error.contains("failed to receive fd for 'web'"), "{error}");
        assert!(outcome.incomplete);
        assert!(outcome.handoffs.is_empty());
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn test_reclaim_single_winner() {
        // Two concurrent reclaims: exactly one gets the handoff, the other is
        // refused with ok:false and must not consume the handoff results.
        let pty = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let master_fd = pty.master.as_raw_fd().expect("pty master fd");
        let dup_fd = unsafe { libc::dup(master_fd) };
        assert!(dup_fd >= 0);

        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        state.handoff_results.lock().unwrap().push(HandoffItem {
            name: "db".into(),
            pid: 99_999,
            fd: dup_fd,
            history: Vec::new(),
            rows: 0,
            cols: 0,
        });
        state.handoff_prepared.store(true, Ordering::SeqCst);

        let path = instance_dir().join(format!(
            "fog-test-single-winner-{}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();

        let server_state = state.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = server_state.clone();
                thread::spawn(move || handle_connection(stream, st));
            }
        });

        let outcome_a = reclaim(&path, &["db".to_string()], false);
        let outcome_b = reclaim(&path, &["db".to_string()], false);

        drop(server);
        let _ = fs::remove_file(&path);

        for outcome in [&outcome_a, &outcome_b] {
            for item in &outcome.handoffs {
                // SAFETY: the returned fd is owned by the test.
                unsafe { libc::close(item.fd) };
            }
        }
        let winners = [&outcome_a, &outcome_b]
            .iter()
            .filter(|o| o.error.is_none() && o.handoffs.len() == 1)
            .count();
        let refusals = [&outcome_a, &outcome_b]
            .iter()
            .filter(|o| {
                o.error
                    .as_deref()
                    .is_some_and(|e| e.contains("already being replaced"))
            })
            .count();
        assert_eq!(winners, 1, "exactly one reclaim must win");
        assert_eq!(refusals, 1, "the other reclaim must be refused");
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn test_plain_kill_does_not_consume_handoffs() {
        // A plain kill arriving while a handoff is pending must not take the
        // prepared results away from the reclaiming client.
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let pty = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let master_fd = pty.master.as_raw_fd().expect("pty master fd");
        let dup_fd = unsafe { libc::dup(master_fd) };
        assert!(dup_fd >= 0);
        state.handoff_results.lock().unwrap().push(HandoffItem {
            name: "db".into(),
            pid: 99_998,
            fd: dup_fd,
            history: Vec::new(),
            rows: 0,
            cols: 0,
        });
        state.handoff_prepared.store(true, Ordering::SeqCst);

        let path = instance_dir().join(format!("fog-test-plain-kill-{}.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = server_state.clone();
                thread::spawn(move || handle_connection(stream, st));
            }
        });

        // Plain kill first, then the reclaiming client.
        let kill_res = send_kill(&path);
        assert!(kill_res.is_ok());
        let outcome = reclaim(&path, &["db".to_string()], false);

        drop(server);
        let _ = fs::remove_file(&path);

        assert!(
            outcome.error.is_none(),
            "reclaim error: {:?}",
            outcome.error
        );
        assert_eq!(
            outcome.handoffs.len(),
            1,
            "plain kill must not steal handoffs"
        );
        assert_eq!(outcome.handoffs[0].name, "db");
        // SAFETY: the returned fd is owned by the test.
        unsafe { libc::close(outcome.handoffs[0].fd) };
    }

    #[test]
    fn test_service_action_roundtrip() {
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let path = unique("svcaction.sock");
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap();
            handle_connection(stream, server_state);
        });

        let client_path = path.clone();
        let client = thread::spawn(move || {
            send_service_action(&client_path, "web", ServiceAction::Restart).unwrap()
        });

        // The test main thread acts as the App loop: wait for the request to
        // be published, then answer it.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let req = loop {
            if let Some(req) = state.control_req.lock().expect("mutex poisoned").clone() {
                break req;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "control request was never published"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(req.name, "web");
        assert_eq!(req.action, ServiceAction::Restart);
        *state.control_result.lock().expect("mutex poisoned") = Some(ControlResponse {
            ok: true,
            reason: String::new(),
        });
        state.control_done.store(true, Ordering::SeqCst);

        let resp = client.join().unwrap();
        server.join().unwrap();
        assert!(resp.ok);
        assert!(resp.reason.is_empty());

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_service_action_timeout() {
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let path = unique("svcaction-timeout.sock");
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap();
            handle_connection(stream, server_state);
        });

        // The App loop never sets `control_done`: the server would answer
        // "timed out" only after the full CONTROL_TIMEOUT_SECS. Give the
        // client a short read timeout so the test fails fast instead of
        // blocking the whole window when the wait misbehaves.
        let res = send_service_action_with_timeout(
            &path,
            "web",
            ServiceAction::Stop,
            Duration::from_millis(300),
        );
        assert!(
            res.is_err(),
            "client must give up when the App never answers, got: {res:?}"
        );
        // The request must still have been published for the App loop.
        assert!(
            state.control_req.lock().expect("mutex poisoned").is_some(),
            "control request must be published before the wait"
        );

        drop(server);
        let _ = fs::remove_file(&path);
    }

    fn unique(name: &str) -> PathBuf {
        instance_dir().join(format!("fog-{name}-{}", std::process::id()))
    }

    #[test]
    fn test_instance_log_dir_naming() {
        assert_eq!(instance_log_dir(1234), instance_dir().join("fog-1234.logs"));
    }

    #[test]
    fn test_sanitize_service_name() {
        assert_eq!(sanitize_service_name("web"), "web");
        assert_eq!(sanitize_service_name("my service"), "my service");
        assert_eq!(sanitize_service_name("a/b"), "a_b");
        assert_eq!(sanitize_service_name("../../etc"), ".._.._etc");
        assert_eq!(sanitize_service_name("a;rm -rf"), "a_rm -rf");
        assert_eq!(sanitize_service_name(""), "");
    }

    #[test]
    fn test_read_tail_lines() {
        let dir = unique("readtail");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.log");
        fs::write(&path, "l1\nl2\nl3\nl4\nl5\n").unwrap();

        let mut f = fs::File::open(&path).unwrap();
        let (lines, offset_after) = read_tail_lines(&mut f, 3);
        assert_eq!(lines, vec!["l3", "l4", "l5"]);
        // Offset points past the last tail line, so a follow reader gets only
        // new output — no duplication.
        assert_eq!(offset_after, 15);
        let mut reader = BufReader::new(fs::File::open(&path).unwrap());
        reader.seek(SeekFrom::Start(offset_after)).unwrap();
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "");

        // n larger than the file returns everything.
        let mut f = fs::File::open(&path).unwrap();
        let (lines, _) = read_tail_lines(&mut f, 10);
        assert_eq!(lines, vec!["l1", "l2", "l3", "l4", "l5"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_stream_service_log_tail() {
        let dir = unique("svclog");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("web.log"), "l1\nl2\nl3\nl4\nl5\n").unwrap();
        let sock = unique("svclog.sock");
        let _ = fs::remove_file(&sock);

        let listener = super::transport::Listener::bind(&sock).unwrap();
        let dir_clone = dir.clone();
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            stream_service_log(&mut stream, &server_state, &dir_clone, "web", 2, false);
        });

        let mut client = super::transport::connect(&sock).unwrap();
        let mut out = String::new();
        client.read_to_string(&mut out).unwrap();
        server.join().unwrap();

        assert_eq!(out, "l4\nl5\n");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn test_stream_service_log_missing() {
        let dir = unique("misslog");
        fs::create_dir_all(&dir).unwrap();
        let sock = unique("misslog.sock");
        let _ = fs::remove_file(&sock);

        let listener = super::transport::Listener::bind(&sock).unwrap();
        let dir_clone = dir.clone();
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            stream_service_log(&mut stream, &server_state, &dir_clone, "web", 5, false);
        });

        let mut client = super::transport::connect(&sock).unwrap();
        let mut out = String::new();
        client.read_to_string(&mut out).unwrap();
        server.join().unwrap();

        assert!(out.contains("[fog] no captured log"));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn test_stream_proxy_log_tail() {
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let q = Arc::new(Mutex::new(VecDeque::new()));
        {
            let mut lk = q.lock().unwrap();
            lk.push_back(LogEntry {
                method: "GET".into(),
                path: "/api/bookings".into(),
                upstream: "127.0.0.1:8000".into(),
                status: 200,
                latency_ms: 3,
                ws: false,
            });
            lk.push_back(LogEntry {
                method: "WS".into(),
                path: "/ws".into(),
                upstream: "127.0.0.1:8000".into(),
                status: 101,
                latency_ms: 1,
                ws: true,
            });
        }
        *state.proxy_logs.lock().unwrap() = Some(q);

        let sock = unique("proxylog.sock");
        let _ = fs::remove_file(&sock);
        let listener = super::transport::Listener::bind(&sock).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            stream_proxy_log(&mut stream, &server_state, 10, false);
        });

        let mut client = super::transport::connect(&sock).unwrap();
        let mut out = String::new();
        client.read_to_string(&mut out).unwrap();
        server.join().unwrap();

        assert!(out.contains("GET"));
        assert!(out.contains("/api/bookings"));
        assert!(out.contains("200"));
        assert!(out.contains("3ms"));
        assert!(out.contains("WS"));
        assert!(out.contains("/ws"));

        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn test_logs_request_missing_file_roundtrip() {
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let sock = unique("logsreq.sock");
        let _ = fs::remove_file(&sock);
        let listener = super::transport::Listener::bind(&sock).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap();
            handle_connection(stream, server_state);
        });

        let mut client = super::transport::connect(&sock).unwrap();
        client
            .write_all(b"{\"type\":\"logs\",\"service\":\"nonexistent\",\"follow\":false}\n")
            .unwrap();
        let mut out = String::new();
        client.read_to_string(&mut out).unwrap();
        server.join().unwrap();

        assert!(out.contains("[fog] no captured log"));
        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn test_query_logs_proxy_roundtrip() {
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let q = Arc::new(Mutex::new(VecDeque::new()));
        {
            let mut lk = q.lock().unwrap();
            lk.push_back(LogEntry {
                method: "GET".into(),
                path: "/api/bookings".into(),
                upstream: "127.0.0.1:8000".into(),
                status: 200,
                latency_ms: 3,
                ws: false,
            });
        }
        *state.proxy_logs.lock().unwrap() = Some(q);

        let sock = unique("querylogs.sock");
        let _ = fs::remove_file(&sock);
        let listener = super::transport::Listener::bind(&sock).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap();
            handle_connection(stream, server_state);
        });

        let lines = super::server::query_logs(&sock, "proxy", 10).unwrap();
        server.join().unwrap();

        assert!(lines.iter().any(|l| l.contains("/api/bookings")));
        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn test_query_logs_missing_service_roundtrip() {
        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        let sock = unique("querylogs-miss.sock");
        let _ = fs::remove_file(&sock);
        let listener = super::transport::Listener::bind(&sock).unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap();
            handle_connection(stream, server_state);
        });

        let lines = super::server::query_logs(&sock, "nonexistent", 10).unwrap();
        server.join().unwrap();

        assert!(lines.iter().any(|l| l.contains("[fog] no captured log")));
        let _ = fs::remove_file(&sock);
    }

    #[cfg(unix)]
    #[test]
    fn test_socket_and_dir_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = ensure_instance_dir().unwrap();
        let path = dir.join(format!("fog-perm-{}.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();

        let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "socket file mode: {file_mode:o}");
        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "instance dir mode: {dir_mode:o}");

        drop(listener);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_find_instances_discovers_bound_socket() {
        // Use a PID that will not collide with sockets other tests create.
        let pid = 4_000_000_000_u32;
        let dir = instance_dir();
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("fog-{pid}.sock"));
        let _ = fs::remove_file(&path);
        let listener = super::transport::Listener::bind(&path).unwrap();

        let found = find_instances().unwrap();
        assert!(
            found.iter().any(|(p, s)| *p == pid && s == &path),
            "bound socket must be discovered, got {found:?}"
        );

        drop(listener);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_spawn_server_stale_and_live_handling() {
        let path = current_socket_path();
        let _ = fs::remove_file(&path);

        // A bound-then-dropped listener leaves a stale socket file behind.
        {
            let listener = super::transport::Listener::bind(&path).unwrap();
            drop(listener);
        }
        assert!(path.exists(), "stale socket file should remain after drop");

        let state = Arc::new(IpcState::new("dev".to_string(), None, None, false));
        // A stale socket must be replaced, not refused.
        spawn_server(state.clone()).unwrap();
        assert!(
            query_status(&path).is_ok(),
            "replaced endpoint must answer status"
        );

        // A second server must refuse to steal the live endpoint.
        let err = spawn_server(state).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);

        cleanup_socket();
    }
}
