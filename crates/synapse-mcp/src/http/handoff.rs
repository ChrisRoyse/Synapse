//! Replacing the daemon without a window of refused connections.
//!
//! `synapse-setup.ps1` starts the replacement while the old daemon still
//! serves. It first writes `<db>/daemon.handoff.json` naming the old daemon.
//! The replacement then stands by here: it retries an ordinary bind every few
//! milliseconds, so it owns the port as soon as the old daemon closes its
//! listener. New connections wait in its backlog until the old daemon has
//! exited and storage is open. Windows retries a refused loopback connect for
//! more than a second, so the few milliseconds between the two listeners only
//! delay a client.
//!
//! The port is deliberately rebound rather than shared or duplicated:
//! `SO_REUSEADDR` makes delivery non-deterministic and lets other processes
//! take the port, and a duplicated socket keeps the dead process as its owner
//! in the TCP table, which setup's exact-PID checks rely on.

use std::{
    net::SocketAddr,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;

use crate::server::session_registry::unix_time_ms_now;

/// Written by setup before it starts the replacement; consumed on read.
const HANDOFF_REQUEST_FILE: &str = "daemon.handoff.json";
/// Written by the replacement while it stands by, so setup can verify it
/// before asking the old daemon to stop.
const STANDBY_FILE: &str = "daemon.standby.json";
const BIND_RETRY_INTERVAL: Duration = Duration::from_millis(5);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Longer than setup's own 300 s stop deadline, after which it force-stops the
/// old daemon by exact PID.
const PREDECESSOR_EXIT_TIMEOUT: Duration = Duration::from_secs(330);

#[derive(Debug, Deserialize)]
struct HandoffRequest {
    from_pid: u32,
    expires_at_unix_ms: u64,
}

#[derive(Serialize)]
struct StandbyReadback {
    pid: u32,
    from_pid: u32,
    bind: String,
    ready_at_unix_ms: u64,
}

/// Stand by for the daemon named in the handoff request and return the bound
/// listener once that daemon has exited. Returns `None` for an ordinary start.
pub(super) async fn take_over(
    db_path: &Path,
    addr: SocketAddr,
) -> anyhow::Result<Option<TcpListener>> {
    let Some(request) = take_request(db_path)? else {
        return Ok(None);
    };
    let holder_pid = crate::single_instance::SingleInstanceGuard::recorded_holder_pid(db_path);
    let now = unix_time_ms_now();
    if holder_pid != Some(request.from_pid) || now >= request.expires_at_unix_ms {
        tracing::warn!(
            code = "MCP_DAEMON_HANDOFF_REQUEST_STALE",
            request = ?request,
            holder_pid = ?holder_pid,
            now_unix_ms = now,
            "ignoring a handoff request that does not name the running daemon or has expired; starting normally"
        );
        return Ok(None);
    }
    let predecessor = Predecessor::open(request.from_pid)?;

    let standby_path = db_path.join(STANDBY_FILE);
    let readback = StandbyReadback {
        pid: std::process::id(),
        from_pid: request.from_pid,
        bind: addr.to_string(),
        ready_at_unix_ms: now,
    };
    std::fs::write(&standby_path, serde_json::to_vec(&readback)?)
        .with_context(|| format!("write standby readback {}", standby_path.display()))?;
    tracing::info!(
        code = "MCP_DAEMON_STANDBY_READY",
        from_pid = request.from_pid,
        bind = %addr,
        "standing by to take over from the running daemon"
    );
    let result = bind_and_wait(&request, addr, &predecessor).await;
    if let Err(error) = std::fs::remove_file(&standby_path) {
        tracing::warn!(
            code = "MCP_DAEMON_STANDBY_READBACK_REMOVE_FAILED",
            path = %standby_path.display(),
            error = %error,
            "could not remove the standby readback"
        );
    }
    result.map(Some)
}

fn take_request(db_path: &Path) -> anyhow::Result<Option<HandoffRequest>> {
    let path = db_path.join(HANDOFF_REQUEST_FILE);
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("read handoff request {}", path.display()));
        }
    };
    // Consumed before use: a request must never affect a later start.
    std::fs::remove_file(&path)
        .with_context(|| format!("consume handoff request {}", path.display()))?;
    serde_json::from_slice(&raw)
        .map(Some)
        .with_context(|| format!("decode handoff request {}", path.display()))
}

async fn bind_and_wait(
    request: &HandoffRequest,
    addr: SocketAddr,
    predecessor: &Predecessor,
) -> anyhow::Result<TcpListener> {
    let mut attempts = 0_u64;
    let listener = loop {
        match TcpListener::bind(addr).await {
            Ok(listener) => break listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(error) => {
                return Err(error).with_context(|| format!("bind {addr} while standing by"));
            }
        }
        attempts += 1;
        anyhow::ensure!(
            unix_time_ms_now() < request.expires_at_unix_ms,
            "MCP_DAEMON_STANDBY_EXPIRED: daemon pid {} did not release {addr} before the handoff request expired; it was left running",
            request.from_pid
        );
        tokio::time::sleep(BIND_RETRY_INTERVAL).await;
    };
    let bound = Instant::now();
    tracing::info!(
        code = "MCP_HTTP_BIND_HANDOFF",
        bind = %addr,
        from_pid = request.from_pid,
        attempts,
        "HTTP listener bound; new connections queue until the old daemon has exited and storage is open"
    );
    // Wait for the process, not just its locks: it still writes the lifecycle
    // ledger after releasing them.
    while !predecessor.has_exited()? {
        anyhow::ensure!(
            bound.elapsed() < PREDECESSOR_EXIT_TIMEOUT,
            "MCP_DAEMON_STANDBY_PREDECESSOR_STUCK: daemon pid {} released {addr} but did not exit within {} s",
            request.from_pid,
            PREDECESSOR_EXIT_TIMEOUT.as_secs()
        );
        tokio::time::sleep(EXIT_POLL_INTERVAL).await;
    }
    tracing::info!(
        code = "MCP_DAEMON_HANDOFF_PREDECESSOR_EXITED",
        from_pid = request.from_pid,
        waited_ms = bound.elapsed().as_millis(),
        "old daemon exited; starting on the already bound listener"
    );
    Ok(listener)
}

/// The old daemon, held by handle so a reused PID cannot be mistaken for it.
#[cfg(windows)]
struct Predecessor(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Predecessor {
    fn open(pid: u32) -> anyhow::Result<Self> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

        // SAFETY: plain Win32 call; the returned handle is owned below.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
            .with_context(|| format!("open running daemon pid {pid} for handoff"))?;
        // SAFETY: the handle was just opened and has no other owner.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle.0) }))
    }

    fn has_exited(&self) -> anyhow::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };

        // SAFETY: the owned handle is live and was opened with SYNCHRONIZE.
        match unsafe { WaitForSingleObject(HANDLE(self.0.as_raw_handle()), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            other => anyhow::bail!(
                "wait for the old daemon to exit failed: result={other:?} error={}",
                std::io::Error::last_os_error()
            ),
        }
    }
}

#[cfg(not(windows))]
struct Predecessor;

#[cfg(not(windows))]
impl Predecessor {
    fn open(_pid: u32) -> anyhow::Result<Self> {
        anyhow::bail!("daemon handoff is only supported on Windows")
    }

    fn has_exited(&self) -> anyhow::Result<bool> {
        Ok(true)
    }
}
