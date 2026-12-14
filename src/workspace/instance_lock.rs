//! Per-workspace singleton server coordination.
//!
//! Two editor windows on the same workspace must not each build (and hold)
//! a full index. The first `kmp-lsp` process for a candidate workspace
//! root "acquires" a lock file next to that workspace's on-disk cache and
//! serves a shared TCP endpoint; later processes for the same root relay
//! their stdio bytes to the holder's endpoint instead of starting a
//! backend of their own (no second `Indexer`, no second sidecar).
//!
//! The lock is keyed by a *candidate* root resolved before `initialize`
//! (the client's `rootUri` is only known afterwards): the
//! `KMP_LSP_WORKSPACE_ROOT` env var, else the path text in
//! `~/.config/kmp-lsp/workspace`, else the process cwd. A client that
//! later resolves to a different root simply keeps its own lock.
//!
//! Ownership is `create_new` plus pid liveness, not `std::fs` locking:
//! the holder records `"<pid> <port>\n"` in the lock file. A later process
//! that finds the file either joins the recorded endpoint (pid alive) or
//! reclaims the stale file (pid dead, or contents empty/corrupt) and
//! retries once. Normal shutdown goes through `process::exit`, which
//! skips `Drop`, so stale reclamation — not file removal on drop — is the
//! load-bearing cleanup path; `Drop` removal is only a fast path for
//! in-process holders (tests).

use std::path::{Path, PathBuf};

/// Outcome of [`InstanceLock::try_acquire`].
pub(crate) enum InstanceLockOutcome {
    /// This process owns the workspace singleton. Hold the lock for the
    /// process lifetime; dropping it removes the lock file.
    Acquired(InstanceLock),
    /// Another live process already serves this workspace; relay to it.
    AlreadyRunning {
        /// Pid recorded in the holder's lock file.
        pid: u32,
        /// Shared TCP endpoint port recorded in the holder's lock file.
        port: u16,
    },
}

/// Exclusive per-workspace ownership of the server. Dropping removes the
/// lock file.
pub(crate) struct InstanceLock {
    path: PathBuf,
}

impl InstanceLock {
    /// Try to become the singleton server for `root`, publishing `port`
    /// (the caller's already-bound shared endpoint) in the lock file.
    pub(crate) fn try_acquire(root: &Path, port: u16) -> std::io::Result<InstanceLockOutcome> {
        let path = lock_path_for_root(root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut stale_reclaim_attempts = 0_u8;
        loop {
            match std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&path)
            {
                Ok(mut lock_file) => {
                    use std::io::Write;
                    let contents = format!("{} {port}\n", std::process::id());
                    lock_file.write_all(contents.as_bytes())?;
                    return Ok(InstanceLockOutcome::Acquired(InstanceLock { path }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let contents = std::fs::read_to_string(&path).unwrap_or_default();
                    match parse_lock_contents(&contents) {
                        Some((pid, running_port)) if pid_is_alive(pid) => {
                            return Ok(InstanceLockOutcome::AlreadyRunning {
                                pid,
                                port: running_port,
                            });
                        }
                        _ => {
                            // Empty/corrupt contents or a dead owner pid:
                            // the file is stale. Reclaim it and retry once;
                            // a second stale file means a racing starter —
                            // surface the contention as an error instead of
                            // spinning.
                            let _ = std::fs::remove_file(&path);
                            stale_reclaim_attempts += 1;
                            if stale_reclaim_attempts > 1 {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::AlreadyExists,
                                    "instance lock contested by a racing starter",
                                ));
                            }
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Lock file path for `root`: `server.lock` beside the workspace index
/// cache (`<cache>/kmp-lsp/<root-hash>/server.lock`).
pub(crate) fn lock_path_for_root(root: &Path) -> PathBuf {
    crate::indexer::workspace_cache_path(root).with_file_name("server.lock")
}

/// Parse `"<pid> <port>\n"` lock contents. `None` for empty/corrupt files.
fn parse_lock_contents(contents: &str) -> Option<(u32, u16)> {
    let mut fields = contents.split_whitespace();
    let pid: u32 = fields.next()?.parse().ok()?;
    let port: u16 = fields.next()?.parse().ok()?;
    Some((pid, port))
}

/// Conservative candidate workspace root for lock keying, resolved before
/// the client's `rootUri` is known: `KMP_LSP_WORKSPACE_ROOT`, else the
/// path text in `~/.config/kmp-lsp/workspace`, else the process cwd.
pub(crate) fn candidate_workspace_root() -> PathBuf {
    if let Ok(value) = std::env::var("KMP_LSP_WORKSPACE_ROOT") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(home_directory) = crate::util::home_dir() {
        let configured_root_path = home_directory
            .join(".config")
            .join("kmp-lsp")
            .join("workspace");
        if let Ok(contents) = std::fs::read_to_string(&configured_root_path) {
            let trimmed = contents.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Pure byte relay for a joining process: forward this process's stdio to
/// the holder's shared endpoint on `port` until either direction ends.
/// No LSP stack of its own runs here — the holder's backend answers.
pub(crate) async fn share_running_server(port: u16) -> std::io::Result<()> {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    let (mut tcp_reader, mut tcp_writer) = tokio::io::split(stream);
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut upload_task = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stdin, &mut tcp_writer).await;
    });
    let mut download_task = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut tcp_reader, &mut stdout).await;
    });
    tokio::select! {
        _ = &mut upload_task => {}
        _ = &mut download_task => {}
    }
    upload_task.abort();
    download_task.abort();
    Ok(())
}

/// Whether `pid` names a live process. Only consulted on lock contention
/// (a lock file already exists), so a subprocess probe is acceptable.
/// Any probe failure is treated as "alive" — stealing a live holder's
/// lock is worse than joining a dead one's stale endpoint, whose connect
/// failure the caller already handles by reclaiming and serving standalone.
#[cfg(windows)]
fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output();
    match output {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            text.lines().any(|line| {
                let mut columns = line.split_whitespace();
                // tasklist columns: image name, pid, session name, …
                columns.next();
                columns
                    .next()
                    .is_some_and(|column| column == pid.to_string())
            })
        }
        Err(_) => true,
    }
}

#[cfg(not(windows))]
fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        return std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|status| status.success())
            .unwrap_or(true);
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_contents_round_trip_and_reject_corrupt() {
        assert_eq!(parse_lock_contents("1234 9876\n"), Some((1234, 9876)));
        assert_eq!(parse_lock_contents(""), None);
        assert_eq!(parse_lock_contents("garbage\n"), None);
        assert_eq!(parse_lock_contents("1234\n"), None);
        assert_eq!(parse_lock_contents("1234 notaport\n"), None);
    }

    #[test]
    fn own_pid_is_alive_and_zero_is_not() {
        assert!(pid_is_alive(std::process::id()));
        assert!(!pid_is_alive(0));
    }

    #[test]
    fn acquire_then_second_acquire_reports_running_then_drop_releases() {
        let directory = tempfile::tempdir().expect("tempdir");
        crate::indexer::test_helpers::with_xdg_cache(directory.path(), || {
            let root = directory.path().join("workspace");
            std::fs::create_dir_all(&root).expect("create root");
            let first = InstanceLock::try_acquire(&root, 41001).expect("first acquire");
            let InstanceLockOutcome::Acquired(first_lock) = first else {
                panic!("first acquire must succeed");
            };
            let second = InstanceLock::try_acquire(&root, 41002).expect("second acquire");
            match second {
                InstanceLockOutcome::AlreadyRunning { pid, port } => {
                    assert_eq!(pid, std::process::id());
                    assert_eq!(port, 41001);
                }
                InstanceLockOutcome::Acquired(_) => {
                    panic!("second acquire must report the running holder")
                }
            }
            drop(first_lock);
            let third = InstanceLock::try_acquire(&root, 41003).expect("third acquire");
            assert!(
                matches!(third, InstanceLockOutcome::Acquired(_)),
                "dropping the holder must release the lock"
            );
        });
    }
}
