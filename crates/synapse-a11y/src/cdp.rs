//! CDP probe + attach for Chromium-family foregrounds.
//!
//! The diagnostic *types* ([`CdpDiagnostics`], [`CdpStatus`], [`CdpCapability`])
//! live in `synapse-core` because they are embedded in every `Observation`.
//! This module owns the *behaviour*: detecting a Chromium foreground, probing
//! for a reachable remote-debugging port, and attaching a `chromiumoxide`
//! client. It also owns the launched-port registry that ties
//! `act_launch` (#684) to the probe so a Synapse-launched browser is found
//! without the agent remembering manual flags.
//!
//! Background (research, 2026-06): since Chrome 136 the `--remote-debugging-port`
//! switch is ignored unless paired with a non-default `--user-data-dir`, so a
//! normal profile can still own the port through Chrome's permission-based
//! auto-connect flow. That listener returns 404 for /json/version and must
//! leave the extension in charge of normal-profile tabs.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use synapse_core::error_codes;

pub use synapse_core::{CdpCapability, CdpDiagnostics, CdpStatus};

use crate::{A11yError, A11yResult};

/// Default remote-debugging port probed when no launched port is registered for
/// the foreground process. 9222 is Chrome's conventional debug port.
pub const DEFAULT_CDP_PORT: u16 = 9222;

/// Environment override for the probed port list, e.g. `9222,9333`.
const CDP_PORTS_ENV: &str = "SYNAPSE_CDP_PORTS";
const CDP_UNREACHABLE_DETAIL: &str = "no reachable loopback CDP HTTP endpoint on checked ports; manual /json/version attach \
     requires Chrome/Edge to be started with --remote-debugging-port and, on Chrome 136+, \
     a non-default --user-data-dir. Chrome 144+ chrome://inspect/#remote-debugging is an \
     auto-connect permission flow, not a raw HTTP endpoint Synapse can probe through \
     SYNAPSE_CDP_PORTS";

#[must_use]
pub fn cdp_capabilities() -> Vec<CdpCapability> {
    vec![
        CdpCapability::DomSnapshot,
        CdpCapability::AccessibilityFullAxTree,
        CdpCapability::DomQuerySelector,
        CdpCapability::PageCaptureScreenshot,
        CdpCapability::PageFrameTree,
        CdpCapability::FlatIframeSessions,
        CdpCapability::PiercedShadowDom,
    ]
}

#[must_use]
pub fn is_chromium_family(process_name: &str) -> bool {
    let lower = process_name.to_ascii_lowercase();
    [
        "chrome.exe",
        "chromium.exe",
        "msedge.exe",
        "brave.exe",
        "vivaldi.exe",
        "opera.exe",
        "chrome",
        "chromium",
        "msedge",
        "brave",
        "vivaldi",
        "opera",
    ]
    .iter()
    .any(|candidate| lower.ends_with(candidate))
}

// === Launched-port registry =================================================
//
// `act_launch` (#684) registers the ephemeral debug port it opened for a
// browser it launched, keyed by the browser's process id. The observe/find
// probe consults this registry first so a Synapse-launched browser is attached
// without any default-port collision or manual flag.

fn registry() -> &'static Mutex<HashMap<u32, u16>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u32, u16>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Records the CDP debug `port` that `act_launch` opened for browser process
/// `pid`, so a later `observe`/`find` can find it.
pub fn register_launched_port(pid: u32, port: u16) {
    if let Ok(mut map) = registry().lock() {
        map.insert(pid, port);
        tracing::info!(
            code = "A11Y_CDP_PORT_REGISTERED",
            pid,
            port,
            "registered Synapse-launched CDP debug port"
        );
    }
}

/// Removes a registered port (e.g. when the browser process exits).
pub fn forget_launched_port(pid: u32) {
    if let Ok(mut map) = registry().lock() {
        map.remove(&pid);
    }
}

/// The CDP debug port registered for `pid` by `act_launch`, if any.
#[must_use]
pub fn launched_port_for_pid(pid: u32) -> Option<u16> {
    registry()
        .lock()
        .ok()
        .and_then(|map| map.get(&pid).copied())
}

/// The ordered list of ports to probe for `pid`: the registered launched port
/// (if any) first, then the env-configured / default port list. De-duplicated,
/// order-preserving.
#[must_use]
pub fn candidate_ports_for_pid(pid: u32) -> Vec<u16> {
    let mut ports = Vec::new();
    if let Some(port) = launched_port_for_pid(pid) {
        ports.push(port);
    }
    for port in configured_ports() {
        if !ports.contains(&port) {
            ports.push(port);
        }
    }
    ports
}

fn configured_ports() -> Vec<u16> {
    std::env::var(CDP_PORTS_ENV).map_or_else(
        |_| vec![DEFAULT_CDP_PORT],
        |raw| {
            let parsed: Vec<u16> = raw
                .split(',')
                .filter_map(|token| token.trim().parse::<u16>().ok())
                .filter(|port| *port != 0)
                .collect();
            if parsed.is_empty() {
                vec![DEFAULT_CDP_PORT]
            } else {
                parsed
            }
        },
    )
}

// === Probing ================================================================

fn endpoint_for_port(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn endpoints_for_ports(ports: &[u16]) -> Vec<String> {
    ports.iter().map(|port| endpoint_for_port(*port)).collect()
}

fn ok_diagnostics(process_name: &str, port: u16, checked_ports: Vec<u16>) -> CdpDiagnostics {
    CdpDiagnostics {
        process_name: process_name.to_owned(),
        status: CdpStatus::Ok,
        endpoint: Some(endpoint_for_port(port)),
        checked_endpoints: endpoints_for_ports(&checked_ports),
        checked_ports,
        reason_code: None,
        detail: None,
        capabilities: cdp_capabilities(),
        attached_node_count: None,
        selected_target_id: None,
        selected_session_id: None,
        target_selection_reason: None,
        target_candidate_count: None,
        frame_tree_frame_count: None,
        attached_frame_target_count: None,
        blocked_frame_targets: Vec::new(),
        frame_snapshot_errors: Vec::new(),
    }
}

/// Check ownership before asking a candidate for its discovery document.
///
/// Windows lists every listening socket with its owner. Probing closed ports costs the
/// whole timeout on every call, because Windows retries a refused loopback connection
/// for about two seconds, and would accept another program that happens to hold the port.
#[must_use]
pub fn probe_chromium_cdp_blocking(process_name: &str, pid: u32, ports: &[u16]) -> CdpDiagnostics {
    if !is_chromium_family(process_name) {
        return CdpDiagnostics::not_chromium(process_name);
    }
    match first_open_port(pid, ports) {
        Ok(Some(port)) => ok_diagnostics(process_name, port, ports.to_vec()),
        Ok(None) => CdpDiagnostics::unreachable_with_probe(
            process_name,
            error_codes::A11Y_CDP_UNREACHABLE,
            ports.to_vec(),
            CDP_UNREACHABLE_DETAIL,
        ),
        Err(detail) => {
            tracing::error!(
                code = "A11Y_CDP_PORT_LOOKUP_FAILED",
                pid,
                detail = %detail,
                "could not read which debug port the browser has open"
            );
            CdpDiagnostics::unreachable_with_probe(
                process_name,
                error_codes::A11Y_CDP_UNREACHABLE,
                ports.to_vec(),
                format!("could not read which debug port the browser has open: {detail}"),
            )
        }
    }
}

/// The first of `ports` on which process `pid` itself listens for loopback connections.
#[cfg(windows)]
fn first_open_port(pid: u32, ports: &[u16]) -> Result<Option<u16>, String> {
    use windows::Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
        NetworkManagement::IpHelper::{
            GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
            TCP_TABLE_OWNER_PID_LISTENER,
        },
        Networking::WinSock::AF_INET,
    };

    const ROWS_AT: usize = std::mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table);
    const ROW: usize = size_of::<MIB_TCPROW_OWNER_PID>();
    let mut buffer: Vec<u32> = vec![0; 2048];
    // The table can grow between the size answer and the next read, so ask a few times.
    for _ in 0..8 {
        let mut bytes = u32::try_from(buffer.len() * 4).map_err(|error| error.to_string())?;
        // SAFETY: `buffer` is writable for `bytes` bytes and aligned for the table's u32 fields.
        let status = unsafe {
            GetExtendedTcpTable(
                Some(buffer.as_mut_ptr().cast()),
                &raw mut bytes,
                false,
                u32::from(AF_INET.0),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER.0 {
            buffer.resize(bytes as usize / 4 + 1024, 0);
            continue;
        }
        if status != NO_ERROR.0 {
            return Err(format!("GetExtendedTcpTable returned {status}"));
        }
        let count = (buffer[0] as usize).min((buffer.len() * 4 - ROWS_AT) / ROW);
        let open = (0..count)
            .map(|index| {
                // SAFETY: `index < count`, and `count` rows fit inside `buffer`.
                unsafe {
                    buffer
                        .as_ptr()
                        .byte_add(ROWS_AT + index * ROW)
                        .cast::<MIB_TCPROW_OWNER_PID>()
                        .read_unaligned()
                }
            })
            .filter(|row| {
                row.dwOwningPid == pid
                    && (row.dwLocalAddr == 0 || row.dwLocalAddr.to_ne_bytes()[0] == 127)
            })
            .map(|row| {
                let port = row.dwLocalPort.to_ne_bytes();
                u16::from_be_bytes([port[0], port[1]])
            })
            .collect::<Vec<_>>();
        for port in ports.iter().copied().filter(|port| open.contains(port)) {
            if has_http_discovery(port)
                .map_err(|e| format!("CDP /json/version on port {port}: {e}"))?
            {
                return Ok(Some(port));
            }
        }
        return Ok(None);
    }
    Err("the listening-port table kept growing while it was read".to_owned())
}

/// Chrome 144+ can listen on 9222 solely for auto-connect. Distinguish it
/// without initiating a WebSocket handshake or asking for a debugging grant.
#[cfg(windows)]
fn has_http_discovery(port: u16) -> std::io::Result<bool> {
    use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Write};
    use std::net::{Ipv4Addr, TcpStream};

    let timeout = Duration::from_millis(250);
    let mut stream = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )?;
    let mut status = String::new();
    BufReader::new(stream.take(512)).read_line(&mut status)?;
    let mut fields = status.split_ascii_whitespace();
    match (fields.next(), fields.next()) {
        (Some("HTTP/1.1" | "HTTP/1.0"), Some("200")) => Ok(true),
        (Some("HTTP/1.1" | "HTTP/1.0"), Some("404")) => Ok(false),
        _ => Err(Error::new(
            ErrorKind::InvalidData,
            "unexpected HTTP discovery response",
        )),
    }
}

/// Linux refuses a closed loopback port at once, so asking the port itself is cheap.
#[cfg(not(windows))]
fn first_open_port(_pid: u32, ports: &[u16]) -> Result<Option<u16>, String> {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
    Ok(ports.iter().copied().find(|port| {
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), *port);
        TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_ok()
    }))
}

/// Resolves a reachable CDP endpoint for the browser window `hwnd`.
///
/// Used by action routing (#686). Looks up the window's pid, gathers its
/// candidate debug ports (launched-port registry first, then defaults), and
/// returns the first reachable `http://127.0.0.1:<port>`. `None` if the window
/// is gone, not a Chromium browser, or has no reachable debug port.
/// On Linux `SYNAPSE_CDP_ENDPOINT` can name a browser on another machine or in a
/// container, which has no process here to look up.
#[must_use]
pub fn endpoint_for_window(hwnd: i64) -> Option<String> {
    #[cfg(target_os = "linux")]
    if let Ok(endpoint) = std::env::var("SYNAPSE_CDP_ENDPOINT")
        && !endpoint.trim().is_empty()
    {
        return Some(endpoint.trim().to_owned());
    }
    let context = crate::foreground_context(hwnd).ok()?;
    let ports = candidate_ports_for_pid(context.pid);
    probe_chromium_cdp_blocking(&context.process_name, context.pid, &ports).endpoint
}

#[derive(Debug)]
pub struct CdpAttachment {
    pub browser: chromiumoxide::Browser,
    pub handler: chromiumoxide::Handler,
    pub endpoint: String,
}

/// Attaches a `chromiumoxide` browser client to a reachable CDP endpoint.
///
/// # Errors
///
/// Returns `A11Y_CDP_UNREACHABLE` when `chromiumoxide` cannot connect to the
/// supplied endpoint.
pub async fn attach_chromiumoxide(endpoint: &str) -> A11yResult<CdpAttachment> {
    let (browser, handler) = chromiumoxide::Browser::connect(endpoint)
        .await
        .map_err(|err| A11yError::CdpUnreachable {
            detail: err.to_string(),
        })?;
    Ok(CdpAttachment {
        browser,
        handler,
        endpoint: endpoint.to_owned(),
    })
}

#[derive(Clone, Debug)]
pub struct CdpTargetSummary {
    pub target_id: String,
    pub target_type: String,
    pub title: String,
    pub url: String,
    pub attached: bool,
}

#[derive(Clone, Debug)]
pub struct CdpOpenTabResult {
    pub target: CdpTargetSummary,
    pub target_count_before: u32,
    pub target_count_after: u32,
}

#[derive(Clone, Debug)]
pub struct CdpCloseTabResult {
    pub target_id: String,
    pub target_count_before: u32,
    pub target_count_after: u32,
}

#[derive(Clone, Debug)]
pub struct CdpActivateTabResult {
    pub target_id: String,
    pub title: String,
    pub url: String,
}

/// Reads the current CDP `Target.getTargets` table for `endpoint`.
///
/// This is the physical Source of Truth for tab-target lifecycle checks; callers
/// should inspect it separately from any create/close return value.
///
/// # Errors
///
/// Returns `A11Y_CDP_UNREACHABLE` when the endpoint cannot be connected and
/// `A11Y_CDP_ATTACH_FAILED` when `Target.getTargets` itself fails.
pub async fn cdp_list_targets(endpoint: &str) -> A11yResult<Vec<CdpTargetSummary>> {
    use futures_util::StreamExt as _;

    let CdpAttachment {
        browser,
        mut handler,
        ..
    } = attach_chromiumoxide(endpoint).await?;
    let handler_task = tokio::spawn(async move { while handler.next().await.is_some() {} });
    let result = cdp_list_targets_with_browser(&browser).await;
    handler_task.abort();
    result
}

/// Opens a visible background tab with `Target.createTarget(background=true)`,
/// then reads `Target.getTargets` until the returned target id is present.
///
/// # Errors
///
/// Returns fail-loud CDP errors when the endpoint is unreachable, the protocol
/// command fails, or the target does not appear in the target table.
pub async fn cdp_open_background_tab(endpoint: &str, url: &str) -> A11yResult<CdpOpenTabResult> {
    use chromiumoxide::cdp::browser_protocol::target::CreateTargetParams;
    use futures_util::StreamExt as _;

    let CdpAttachment {
        browser,
        mut handler,
        ..
    } = attach_chromiumoxide(endpoint).await?;
    let handler_task = tokio::spawn(async move { while handler.next().await.is_some() {} });

    let result = async {
        let before = cdp_list_targets_with_browser(&browser).await?;
        let params = CreateTargetParams::builder()
            .url(url)
            .new_window(false)
            .background(true)
            .build()
            .map_err(|error| A11yError::CdpAxtreeFailed {
                detail: format!("Target.createTarget params: {error}"),
            })?;
        let created =
            browser
                .execute(params)
                .await
                .map_err(|error| A11yError::CdpAxtreeFailed {
                    detail: format!("Target.createTarget(background=true): {error}"),
                })?;
        let target_id = created.result.target_id.inner().clone();
        let after = wait_for_target_present(&browser, &target_id).await?;
        let Some(target) = after
            .iter()
            .find(|target| target.target_id == target_id)
            .cloned()
        else {
            return Err(A11yError::CdpAxtreeFailed {
                detail: format!(
                    "Target.createTarget returned {target_id:?}, but Target.getTargets readback did not contain it"
                ),
            });
        };
        Ok(CdpOpenTabResult {
            target,
            target_count_before: u32::try_from(before.len()).unwrap_or(u32::MAX),
            target_count_after: u32::try_from(after.len()).unwrap_or(u32::MAX),
        })
    }
    .await;

    handler_task.abort();
    result
}

/// Closes `target_id` with `Target.closeTarget`, then reads `Target.getTargets`
/// until the target is absent.
///
/// # Errors
///
/// Returns fail-loud CDP errors when the endpoint is unreachable, the target was
/// absent before close, the protocol command fails, or the target remains after
/// the close command.
pub async fn cdp_close_target(endpoint: &str, target_id: &str) -> A11yResult<CdpCloseTabResult> {
    use chromiumoxide::cdp::browser_protocol::target::CloseTargetParams;
    use futures_util::StreamExt as _;

    let CdpAttachment {
        browser,
        mut handler,
        ..
    } = attach_chromiumoxide(endpoint).await?;
    let handler_task = tokio::spawn(async move { while handler.next().await.is_some() {} });

    let result = async {
        let before = cdp_list_targets_with_browser(&browser).await?;
        if !before.iter().any(|target| target.target_id == target_id) {
            return Err(A11yError::CdpAxtreeFailed {
                detail: format!(
                    "Target.closeTarget refused: Target.getTargets readback did not contain target_id {target_id:?} before close"
                ),
            });
        }
        browser
            .execute(CloseTargetParams::new(target_id.to_owned()))
            .await
            .map_err(|error| A11yError::CdpAxtreeFailed {
                detail: format!("Target.closeTarget({target_id:?}): {error}"),
            })?;
        let after = wait_for_target_absent(&browser, target_id).await?;
        Ok(CdpCloseTabResult {
            target_id: target_id.to_owned(),
            target_count_before: u32::try_from(before.len()).unwrap_or(u32::MAX),
            target_count_after: u32::try_from(after.len()).unwrap_or(u32::MAX),
        })
    }
    .await;

    handler_task.abort();
    result
}

/// Brings a raw-CDP page target to the front of its automation browser via
/// `Target.activateTarget` (the CDP-level analogue of selecting the tab). This
/// is for Synapse-launched automation profiles; it does not seize the human OS
/// foreground. Background-safe tab activation (#1189).
pub async fn cdp_activate_target(
    endpoint: &str,
    target_id: &str,
) -> A11yResult<CdpActivateTabResult> {
    use chromiumoxide::cdp::browser_protocol::target::ActivateTargetParams;
    use futures_util::StreamExt as _;

    let CdpAttachment {
        browser,
        mut handler,
        ..
    } = attach_chromiumoxide(endpoint).await?;
    let handler_task = tokio::spawn(async move { while handler.next().await.is_some() {} });

    let result = async {
        let targets = cdp_list_targets_with_browser(&browser).await?;
        let Some(summary) = targets
            .into_iter()
            .find(|target| target.target_id == target_id)
        else {
            return Err(A11yError::CdpAxtreeFailed {
                detail: format!(
                    "Target.activateTarget refused: Target.getTargets readback did not contain target_id {target_id:?}"
                ),
            });
        };
        browser
            .execute(ActivateTargetParams::new(target_id.to_owned()))
            .await
            .map_err(|error| A11yError::CdpAxtreeFailed {
                detail: format!("Target.activateTarget({target_id:?}): {error}"),
            })?;
        Ok(CdpActivateTabResult {
            target_id: target_id.to_owned(),
            title: summary.title,
            url: summary.url,
        })
    }
    .await;

    handler_task.abort();
    result
}

async fn cdp_list_targets_with_browser(
    browser: &chromiumoxide::Browser,
) -> A11yResult<Vec<CdpTargetSummary>> {
    use chromiumoxide::cdp::browser_protocol::target::GetTargetsParams;

    let targets = browser
        .execute(GetTargetsParams::default())
        .await
        .map_err(|error| A11yError::CdpAttachFailed {
            detail: format!("Target.getTargets: {error}"),
        })?
        .result
        .target_infos
        .into_iter()
        .map(|target| CdpTargetSummary {
            target_id: target.target_id.inner().clone(),
            target_type: target.r#type,
            title: target.title,
            url: target.url,
            attached: target.attached,
        })
        .collect();
    Ok(targets)
}

async fn wait_for_target_present(
    browser: &chromiumoxide::Browser,
    target_id: &str,
) -> A11yResult<Vec<CdpTargetSummary>> {
    let mut last = Vec::new();
    for _ in 0..30 {
        last = cdp_list_targets_with_browser(browser).await?;
        if last.iter().any(|target| target.target_id == target_id) {
            return Ok(last);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(A11yError::CdpAxtreeFailed {
        detail: format!(
            "target_id {target_id:?} did not appear in Target.getTargets within 3s; last target ids: {}",
            target_ids_for_error(&last)
        ),
    })
}

async fn wait_for_target_absent(
    browser: &chromiumoxide::Browser,
    target_id: &str,
) -> A11yResult<Vec<CdpTargetSummary>> {
    let mut last = Vec::new();
    for _ in 0..30 {
        last = cdp_list_targets_with_browser(browser).await?;
        if !last.iter().any(|target| target.target_id == target_id) {
            return Ok(last);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(A11yError::CdpAxtreeFailed {
        detail: format!(
            "target_id {target_id:?} remained in Target.getTargets after close for 3s; last target ids: {}",
            target_ids_for_error(&last)
        ),
    })
}

fn target_ids_for_error(targets: &[CdpTargetSummary]) -> String {
    targets
        .iter()
        .map(|target| target.target_id.as_str())
        .collect::<Vec<_>>()
        .join(",")
}
