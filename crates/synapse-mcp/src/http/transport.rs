use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::SocketAddr,
    pin::Pin,
    process::ExitCode,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
#[cfg(windows)]
use axum::serve::Listener;
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, header},
    middleware,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use futures_util::future::join_all;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService,
    session::local::SessionError,
    session::{SessionState, SessionStore, SessionStoreError, local::LocalSessionManager},
};
use serde::{Deserialize, Serialize};
use synapse_core::Health;
use synapse_storage::{Db, cf};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpListener,
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;
#[cfg(windows)]
use windows::Win32::Networking::WinSock::{
    SD_BOTH, SOCKET, WSAGetLastError, shutdown as winsock_shutdown,
};

#[cfg(windows)]
use std::os::windows::io::AsRawSocket;

use crate::{
    emitter_shutdown::{
        M2EmitterOwner, ShutdownTaskOwner, drain_m2_emitter_owner, take_m2_emitter_owner,
        wait_for_m2_emitter_done,
    },
    http::auth::{self, HttpAuth},
    http::session,
    http::sse::{self, SseState},
    m2::M2ServiceConfig,
    m3::M3ServiceConfig,
    m4::M4ServiceConfig,
    server::SynapseService,
};

type McpHttpService = StreamableHttpService<SynapseService, LocalSessionManager>;
type HttpBackgroundTaskOwner = (&'static str, ShutdownTaskOwner<()>);
const STALE_SESSION_INPUT_CLEANUP_INTERVAL: Duration = Duration::from_millis(250);
const DRAIN_RESPONSE_GRACE_TIMEOUT: Duration = Duration::from_secs(2);
const MCP_SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const DAEMON_SESSION_INPUT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_BACKGROUND_TASK_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_BACKGROUND_TASK_ABORT_TIMEOUT: Duration = Duration::from_secs(2);
const HTTP_SERVER_TASK_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const HTTP_SERVER_TASK_ABORT_TIMEOUT: Duration = Duration::from_secs(2);
const TRAY_BODY_LIMIT_BYTES: usize = 64 * 1024;
static HTTP_ACCEPTED_SOCKETS_TOTAL: AtomicU64 = AtomicU64::new(0);
static HTTP_ACCEPTED_SOCKETS_CURRENT: AtomicU64 = AtomicU64::new(0);
static HTTP_MCP_REQUEST_STARTED_TOTAL: AtomicU64 = AtomicU64::new(0);
static HTTP_MCP_REQUEST_COMPLETED_TOTAL: AtomicU64 = AtomicU64::new(0);
static HTTP_MCP_REQUEST_IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
static HTTP_MCP_REQUEST_ERROR_STATUS_TOTAL: AtomicU64 = AtomicU64::new(0);
static HTTP_MCP_LAST_EVENT: Mutex<Option<HttpMcpTransportEvent>> = Mutex::new(None);

#[derive(Clone, Debug)]
struct HttpMcpTransportEvent {
    request_id: u64,
    phase: &'static str,
    method: String,
    path: String,
    status_code: Option<u16>,
    elapsed_ms: Option<u128>,
    unix_ms: u64,
}

#[derive(Clone, Debug)]
struct HttpTransportDiagnosticsSnapshot {
    accepted_sockets_total: u64,
    accepted_sockets_current: u64,
    mcp_request_started_total: u64,
    mcp_request_completed_total: u64,
    mcp_request_in_flight: u64,
    mcp_request_error_status_total: u64,
    last_event: Option<HttpMcpTransportEvent>,
}

pub(crate) fn http_transport_diagnostics_detail() -> String {
    http_transport_diagnostics_detail_from_snapshot(http_transport_diagnostics_snapshot())
}

fn http_transport_diagnostics_snapshot() -> HttpTransportDiagnosticsSnapshot {
    HttpTransportDiagnosticsSnapshot {
        accepted_sockets_total: HTTP_ACCEPTED_SOCKETS_TOTAL.load(Ordering::Relaxed),
        accepted_sockets_current: HTTP_ACCEPTED_SOCKETS_CURRENT.load(Ordering::Relaxed),
        mcp_request_started_total: HTTP_MCP_REQUEST_STARTED_TOTAL.load(Ordering::Relaxed),
        mcp_request_completed_total: HTTP_MCP_REQUEST_COMPLETED_TOTAL.load(Ordering::Relaxed),
        mcp_request_in_flight: HTTP_MCP_REQUEST_IN_FLIGHT.load(Ordering::Relaxed),
        mcp_request_error_status_total: HTTP_MCP_REQUEST_ERROR_STATUS_TOTAL.load(Ordering::Relaxed),
        last_event: HTTP_MCP_LAST_EVENT
            .lock()
            .ok()
            .and_then(|event| event.clone()),
    }
}

fn http_transport_diagnostics_detail_from_snapshot(
    snapshot: HttpTransportDiagnosticsSnapshot,
) -> String {
    let last_event = snapshot.last_event.map_or_else(
        || "none".to_owned(),
        |event| {
            format!(
                "request_id:{} phase:{} method:{} path:{} status:{} elapsed_ms:{} unix_ms:{}",
                event.request_id,
                event.phase,
                event.method,
                event.path,
                event
                    .status_code
                    .map_or_else(|| "none".to_owned(), |status| status.to_string()),
                event
                    .elapsed_ms
                    .map_or_else(|| "none".to_owned(), |elapsed| elapsed.to_string()),
                event.unix_ms
            )
        },
    );
    format!(
        "mcp_transport_diagnostics=request_started_total:{} request_completed_total:{} request_in_flight:{} request_error_status_total:{} accepted_sockets_total:{} accepted_sockets_current:{} last_event=\"{}\" classification_hint=\"if client send errors occur while process/socket SoT is listening and request_started_total does not increase, the request did not reach the daemon HTTP middleware; if started increases without completed, inspect request_in_flight and daemon_lifecycle in-flight tools; if completed status is 5xx/4xx, inspect status and daemon-tool-events\"",
        snapshot.mcp_request_started_total,
        snapshot.mcp_request_completed_total,
        snapshot.mcp_request_in_flight,
        snapshot.mcp_request_error_status_total,
        snapshot.accepted_sockets_total,
        snapshot.accepted_sockets_current,
        last_event.replace('"', "'")
    )
}

fn store_http_mcp_last_event(event: HttpMcpTransportEvent) {
    if let Ok(mut last_event) = HTTP_MCP_LAST_EVENT.lock() {
        *last_event = Some(event);
    }
}

fn saturating_decrement(counter: &AtomicU64) {
    let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        Some(value.saturating_sub(1))
    });
}

fn record_http_mcp_request_started(method: &str, path: &str) -> u64 {
    let request_id = HTTP_MCP_REQUEST_STARTED_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
    HTTP_MCP_REQUEST_IN_FLIGHT.fetch_add(1, Ordering::Relaxed);
    store_http_mcp_last_event(HttpMcpTransportEvent {
        request_id,
        phase: "started",
        method: method.to_owned(),
        path: path.to_owned(),
        status_code: None,
        elapsed_ms: None,
        unix_ms: unix_time_ms_lossy(),
    });
    request_id
}

fn record_http_mcp_request_completed(
    request_id: u64,
    method: &str,
    path: &str,
    status: StatusCode,
    elapsed: Duration,
) {
    HTTP_MCP_REQUEST_COMPLETED_TOTAL.fetch_add(1, Ordering::Relaxed);
    saturating_decrement(&HTTP_MCP_REQUEST_IN_FLIGHT);
    if status.is_client_error() || status.is_server_error() {
        HTTP_MCP_REQUEST_ERROR_STATUS_TOTAL.fetch_add(1, Ordering::Relaxed);
    }
    synapse_telemetry::metrics::counter!(
        synapse_telemetry::metrics::HTTP_REQUESTS_TOTAL,
        "path" => normalized_http_metric_path(path),
        "status" => http_status_metric_label(status)
    )
    .increment(1);
    store_http_mcp_last_event(HttpMcpTransportEvent {
        request_id,
        phase: "completed",
        method: method.to_owned(),
        path: path.to_owned(),
        status_code: Some(status.as_u16()),
        elapsed_ms: Some(elapsed.as_millis()),
        unix_ms: unix_time_ms_lossy(),
    });
}

fn emit_http_active_sessions(count: usize) {
    synapse_telemetry::metrics::gauge!(synapse_telemetry::metrics::HTTP_ACTIVE_SESSIONS)
        .set(usize_metric_value(count));
}

fn usize_metric_value(value: usize) -> f64 {
    u32::try_from(value).map_or(f64::from(u32::MAX), f64::from)
}

fn normalized_http_metric_path(path: &str) -> String {
    match path {
        "/mcp" | "/health" | "/agent-events" | "/events" => path.to_owned(),
        "" => "/".to_owned(),
        _ => "__other__".to_owned(),
    }
}

fn http_status_metric_label(status: StatusCode) -> &'static str {
    if status.is_success() {
        "2xx"
    } else if status.is_redirection() {
        "3xx"
    } else if status.is_client_error() {
        "4xx"
    } else if status.is_server_error() {
        "5xx"
    } else {
        "other"
    }
}

#[derive(Clone)]
struct HttpState {
    bind_addr: SocketAddr,
    health_service: Arc<SynapseService>,
    session_manager: Arc<LocalSessionManager>,
    shutdown_cancel: CancellationToken,
    drain_state: crate::server::drain::DaemonDrainState,
    active_http_sockets: ActiveHttpSockets,
    sse_state: SseState,
    /// Journal handle for the push-telemetry ingress (#899); the same DB the
    /// MCP session store writes through.
    agent_events_db: Arc<Db>,
}

struct HttpRouterRuntime {
    app: Router,
    session_manager: Arc<LocalSessionManager>,
    session_lifecycle: crate::server::session_lifecycle::SessionLifecycleState,
    drain_state: crate::server::drain::DaemonDrainState,
    background_tasks: Vec<HttpBackgroundTaskOwner>,
}

#[derive(Debug, Serialize)]
struct DaemonShutdownInputCleanupReport {
    reason: &'static str,
    authority_finalizer_drain_readback: Option<crate::server::AuthorityFinalizerDrainReadback>,
    authority_finalizer_drain_error: Option<String>,
    active_sessions_before: usize,
    live_spawn_snapshot_read_before: bool,
    live_spawn_snapshot_error: Option<String>,
    live_spawn_sessions_before: usize,
    close_candidate_sessions_before: usize,
    input_owner_snapshot_read_before: bool,
    input_owner_session_ids_before: Vec<String>,
    shutdown_sessions_before: usize,
    shutdown_session_ids: Vec<String>,
    cleaned_sessions: usize,
    session_cleanup_timeout_ms: u64,
    session_cleanup_timeouts: Vec<String>,
    orphan_lease_owner_cleanup:
        Option<crate::server::session_lifecycle::SessionShutdownInputCleanupReport>,
    final_lease_held: bool,
    final_lease_owner_session_id: Option<String>,
    final_lease_is_operator: bool,
    lease_still_held_after_cleanup: bool,
    input_owner_snapshot_read_after: bool,
    input_owner_session_ids_after: Vec<String>,
    input_owner_snapshot_errors: Vec<String>,
    failure_count: usize,
    session_reports: Vec<crate::server::session_lifecycle::SessionShutdownInputCleanupReport>,
}

impl DaemonShutdownInputCleanupReport {
    fn authority_finalizer_owners_quiescent(&self) -> bool {
        self.authority_finalizer_drain_readback
            .as_ref()
            .is_some_and(crate::server::AuthorityFinalizerDrainReadback::safe_to_unlock)
    }

    fn all_input_owners_quiescent(&self) -> bool {
        self.authority_finalizer_owners_quiescent()
            && self.failure_count == 0
            && self.live_spawn_snapshot_read_before
            && self.live_spawn_snapshot_error.is_none()
            && self.input_owner_snapshot_read_before
            && self.input_owner_snapshot_errors.is_empty()
            && !self.lease_still_held_after_cleanup
            && (!self.final_lease_held || self.final_lease_is_operator)
            && self.input_owner_snapshot_read_after
            && self.input_owner_session_ids_after.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
struct M3StorageOwnerReadback {
    strong_owner_count: usize,
    expected_owner_count: usize,
    owners_quiescent: bool,
}

fn m3_storage_owner_readback<T>(owner: &Arc<T>) -> M3StorageOwnerReadback {
    let strong_owner_count = Arc::strong_count(owner);
    let expected_owner_count = 1;
    M3StorageOwnerReadback {
        strong_owner_count,
        expected_owner_count,
        owners_quiescent: strong_owner_count == expected_owner_count,
    }
}

#[derive(Debug, Serialize)]
struct McpSessionShutdownCloseReport {
    reason: &'static str,
    sessions_before: usize,
    close_attempted: usize,
    close_succeeded: usize,
    already_terminated: usize,
    failure_count: usize,
    session_ids: Vec<String>,
    failures: Vec<String>,
    sessions_after: usize,
    session_ids_after: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ActiveHttpSocketShutdownReport {
    reason: &'static str,
    tracked_before: usize,
    shutdown_attempted: usize,
    shutdown_succeeded: usize,
    failure_count: usize,
    tracked_after_shutdown_attempt: usize,
    sockets: Vec<ActiveHttpSocketShutdownRow>,
    failures: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ActiveHttpSocketShutdownOnDropReport {
    reason: &'static str,
    enabled_now: bool,
    was_enabled: bool,
    tracked_now: usize,
}

#[derive(Debug, Serialize)]
struct ActiveHttpSocketShutdownRow {
    raw_socket: usize,
    peer_addr: String,
    accepted_at_unix_ms: u128,
}

#[derive(Debug, Serialize)]
struct HttpShutdownFailure {
    phase: &'static str,
    detail: String,
}

#[derive(Debug, Default, Serialize)]
struct HttpShutdownFailures {
    failures: Vec<HttpShutdownFailure>,
}

#[derive(Debug, Serialize)]
struct HttpBackgroundTaskDrainReport {
    tasks_before: usize,
    graceful_joined: usize,
    abort_requests_sent: usize,
    joined_after_abort: usize,
    still_live_task_names: Vec<&'static str>,
    failures: Vec<String>,
}

#[derive(Debug)]
struct HttpActivityOwnerDrainReport {
    recorder_expected: bool,
    recorder_present: bool,
    recorder_owners_quiescent: bool,
    a11y_expected: bool,
    a11y_present: bool,
    a11y_owners_quiescent: bool,
    retained_a11y_bridge_task_owners: usize,
    win_event_shutdown_history: crate::WinEventShutdownHistoryReadback,
    recorder_retained_owner_readback:
        crate::m3::activity_recorder::ActivityRecorderRetainedOwnerReadback,
    retained_interaction_hook_owners: usize,
    failures: Vec<String>,
}

impl HttpActivityOwnerDrainReport {
    fn safe_to_unlock(&self) -> bool {
        (!self.recorder_expected || self.recorder_present)
            && self.recorder_owners_quiescent
            && (!self.a11y_expected || self.a11y_present)
            && self.a11y_owners_quiescent
            && self.retained_a11y_bridge_task_owners == 0
            && self.win_event_shutdown_history.owners_quiescent()
            && self.recorder_retained_owner_readback.safe_to_unlock()
            && self.retained_interaction_hook_owners == 0
    }

    fn verdict(&self) -> anyhow::Result<()> {
        if self.failures.is_empty() && self.safe_to_unlock() {
            Ok(())
        } else {
            anyhow::bail!(
                "activity owner shutdown failed: {}; readback={self:?}",
                self.failures.join("; ")
            )
        }
    }
}

async fn drain_http_activity_owners(
    m3_state: &crate::m3::SharedM3State,
    recorder_expected: bool,
    a11y_expected: bool,
) -> HttpActivityOwnerDrainReport {
    let mut failures = Vec::new();
    let (recorder, a11y_bridge) = match m3_state.lock() {
        Ok(mut state) => (
            state.activity_recorder.take(),
            state.a11y_event_bridge.take(),
        ),
        Err(error) => {
            failures.push(format!(
                "m3 state lock poisoned while taking recorder/a11y owners: {error}"
            ));
            (None, None)
        }
    };
    let recorder_present = recorder.is_some();
    let a11y_present = a11y_bridge.is_some();
    if recorder_expected && !recorder_present {
        failures.push("eagerly configured activity recorder was missing at shutdown".to_owned());
    }
    if a11y_expected && !a11y_present {
        failures.push("eagerly configured a11y bridge was missing at shutdown".to_owned());
    }

    // Stop the event source first so no new record can race the recorder's
    // session_end boundary. The bridge report includes its exact Tokio owner;
    // dropping the subscription joins the OS hook thread before that await.
    let a11y_owners_quiescent = if let Some(bridge) = a11y_bridge {
        let report = bridge.shutdown().await;
        let quiescent = report.owners_quiescent();
        if let Err(error) = report.verdict() {
            failures.push(format!("a11y bridge: {error:#}"));
        }
        quiescent
    } else {
        !a11y_expected
    };

    let recorder_owners_quiescent = if let Some(recorder) = recorder {
        let report = recorder.shutdown().await;
        let quiescent = report.owners_quiescent();
        if let Err(error) = report.verdict() {
            failures.push(format!("activity recorder: {error:#}"));
        }
        quiescent
    } else {
        !recorder_expected
    };
    let retained_a11y_bridge_task_owners = crate::m3::a11y_events::retained_live_owner_count();
    if retained_a11y_bridge_task_owners != 0 {
        failures.push(format!(
            "{retained_a11y_bridge_task_owners} a11y bridge task owner(s) remain retained after bounded cleanup"
        ));
    }
    let win_event_shutdown_history = crate::win_event_shutdown_history_readback();
    if let Err(error) = win_event_shutdown_history.verdict() {
        failures.push(format!("WinEvent shutdown history: {error:#}"));
    }
    let recorder_retained_owner_readback = crate::m3::activity_recorder::retained_owner_readback();
    if !recorder_retained_owner_readback.safe_to_unlock() {
        failures.push(format!(
            "recorder retained-owner state is not safe to unlock after bounded cleanup: {recorder_retained_owner_readback:?}"
        ));
    }
    let retained_interaction_hook_owners =
        crate::m3::interaction_cadence::retained_live_owner_count();
    if retained_interaction_hook_owners != 0 {
        failures.push(format!(
            "{retained_interaction_hook_owners} interaction-hook thread owner(s) remain live after bounded cleanup"
        ));
    }

    HttpActivityOwnerDrainReport {
        recorder_expected,
        recorder_present,
        recorder_owners_quiescent,
        a11y_expected,
        a11y_present,
        a11y_owners_quiescent,
        retained_a11y_bridge_task_owners,
        win_event_shutdown_history,
        recorder_retained_owner_readback,
        retained_interaction_hook_owners,
        failures,
    }
}

impl HttpBackgroundTaskDrainReport {
    fn owners_quiescent(&self) -> bool {
        self.still_live_task_names.is_empty()
    }

    fn verdict(&self) -> anyhow::Result<()> {
        if self.failures.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(
                "HTTP background-task shutdown failed: {}; readback={self:?}",
                self.failures.join("; ")
            )
        }
    }
}

impl HttpShutdownFailures {
    fn push(&mut self, phase: &'static str, detail: impl Into<String>) {
        self.failures.push(HttpShutdownFailure {
            phase,
            detail: detail.into(),
        });
    }

    fn inspect_session_close(&mut self, report: &McpSessionShutdownCloseReport) {
        if report.failure_count != 0 || report.sessions_after != 0 {
            self.push("session_close", format!("report={report:?}"));
        }
    }

    fn inspect_socket_shutdown(&mut self, report: &ActiveHttpSocketShutdownReport) {
        // A successful `shutdown(SD_BOTH)` wakes connection tasks but does not
        // itself drop their tracked stream wrappers. Registry emptiness is a
        // distinct postcondition read after the HTTP server has stopped.
        if report.failure_count != 0 {
            self.push("socket_shutdown", format!("report={report:?}"));
        }
    }

    fn inspect_final_socket_count(&mut self, result: Result<usize, String>) {
        match result {
            Ok(0) => {}
            Ok(tracked_count) => self.push(
                "socket_registry_readback",
                format!("tracked_count={tracked_count}"),
            ),
            Err(error) => self.push("socket_registry_readback", error),
        }
    }

    fn inspect_final_session_ids(&mut self, session_ids: &BTreeSet<String>) {
        if !session_ids.is_empty() {
            self.push(
                "session_manager_readback",
                format!(
                    "session_count={} session_ids={session_ids:?}",
                    session_ids.len()
                ),
            );
        }
    }

    fn inspect_input_cleanup(&mut self, report: &DaemonShutdownInputCleanupReport) {
        if report.failure_count != 0 || report.lease_still_held_after_cleanup {
            self.push("input_cleanup", format!("report={report:?}"));
        }
    }

    fn inspect_result<E>(&mut self, phase: &'static str, result: Result<(), E>)
    where
        E: std::fmt::Display,
    {
        if let Err(error) = result {
            self.push(phase, error.to_string());
        }
    }

    fn is_empty(&self) -> bool {
        self.failures.is_empty()
    }

    fn into_result(self) -> anyhow::Result<()> {
        use std::io::Write as _;

        if self.is_empty() {
            return Ok(());
        }
        tracing::error!(
            code = "MCP_HTTP_SHUTDOWN_POSTCONDITION_FAILED",
            failure_count = self.failures.len(),
            failures = ?self.failures,
            "HTTP shutdown completed every cleanup phase but one or more required postconditions failed"
        );
        let stderr = std::io::stderr();
        let mut stderr = stderr.lock();
        let _ = writeln!(
            stderr,
            "synapse-mcp shutdown error: code=MCP_HTTP_SHUTDOWN_POSTCONDITION_FAILED failure_count={} failures={:?}",
            self.failures.len(),
            self.failures
        );
        anyhow::bail!(
            "HTTP shutdown postconditions failed ({}): {:?}",
            self.failures.len(),
            self.failures
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct HttpLifetimeOwnerReadback {
    authority_finalizers_quiescent: bool,
    session_input_owners_quiescent: bool,
    session_manager_quiescent: bool,
    active_socket_owners_quiescent: bool,
    server_dispatch_quiescent: bool,
    background_tasks_quiescent: bool,
    m2_emitter_safe: bool,
    activity_owners_quiescent: bool,
    win_event_shutdown_history_quiescent: bool,
    storage_service_owners_quiescent: bool,
    operator_hotkey_quiescent: bool,
    operator_panic_k2_tasks_quiescent: bool,
}

#[derive(Debug)]
struct HttpOperatorOwnerDrain {
    hotkey_report: Option<synapse_action::OperatorHotkeyShutdownReport>,
    install_unwind_retained_live_owner: bool,
    k2_report: crate::safety::OperatorPanicK2TaskDrainReport,
}

impl HttpOperatorOwnerDrain {
    fn hotkey_owners_quiescent(&self) -> bool {
        !self.install_unwind_retained_live_owner
            && self
                .hotkey_report
                .as_ref()
                .is_none_or(synapse_action::OperatorHotkeyShutdownReport::owners_quiescent)
    }

    fn k2_tasks_quiescent(&self) -> bool {
        self.k2_report.owners_quiescent()
    }

    fn inspect_failures(&self, failures: &mut HttpShutdownFailures) {
        if self.install_unwind_retained_live_owner {
            failures.push(
                "operator_hotkey_install_unwind",
                "operator-hotkey installation unwind retained a live exact owner",
            );
        }
        if let Some(report) = self.hotkey_report.as_ref() {
            failures.inspect_result(
                "operator_hotkey_shutdown",
                report.verdict().map_err(|error| anyhow::anyhow!("{error}")),
            );
        }
        failures.inspect_result("operator_panic_k2_drain", self.k2_report.verdict());
    }
}

async fn drain_http_operator_owners(
    guard: &mut Option<synapse_action::OperatorHotkeyGuard>,
    reason: &'static str,
) -> HttpOperatorOwnerDrain {
    let k2_owners_before = crate::safety::operator_panic_k2_task_owner_readback();
    let hotkey_report = crate::safety::shutdown_operator_hotkey(guard, reason);
    let install_unwind_retained_live_owner =
        crate::safety::operator_hotkey_install_unwind_retained_live_owner();
    let hotkey_owners_quiescent = !install_unwind_retained_live_owner
        && hotkey_report
            .as_ref()
            .is_none_or(synapse_action::OperatorHotkeyShutdownReport::owners_quiescent);
    let k2_report =
        crate::safety::drain_operator_panic_k2_tasks(reason, hotkey_owners_quiescent).await;
    let report = HttpOperatorOwnerDrain {
        hotkey_report,
        install_unwind_retained_live_owner,
        k2_report,
    };
    tracing::info!(
        code = "MCP_HTTP_OPERATOR_OWNER_DRAIN_READBACK",
        reason,
        k2_owners_before = ?k2_owners_before,
        report = ?report,
        "readback=operator_hotkey_and_k2_owners edge=http_shutdown after_checked_drain"
    );
    report
}

impl HttpLifetimeOwnerReadback {
    const fn safe_to_unlock(self) -> bool {
        self.authority_finalizers_quiescent
            && self.session_input_owners_quiescent
            && self.session_manager_quiescent
            && self.active_socket_owners_quiescent
            && self.server_dispatch_quiescent
            && self.background_tasks_quiescent
            && self.m2_emitter_safe
            && self.activity_owners_quiescent
            && self.win_event_shutdown_history_quiescent
            && self.storage_service_owners_quiescent
            && self.operator_hotkey_quiescent
            && self.operator_panic_k2_tasks_quiescent
    }
}

const fn http_lifetime_locks_safe_to_close(
    owners: HttpLifetimeOwnerReadback,
    desktop_worker_active_owner_count: usize,
    retained_shutdown_task_owners_quiescent: bool,
    unresolved_shell_child_owners_quiescent: bool,
    activity_recorder_retained_owners_quiescent: bool,
) -> bool {
    owners.safe_to_unlock()
        && desktop_worker_active_owner_count == 0
        && retained_shutdown_task_owners_quiescent
        && unresolved_shell_child_owners_quiescent
        && activity_recorder_retained_owners_quiescent
}

fn close_or_retain_http_lifetime_locks(
    shell_job_store: crate::single_instance::ShellJobStoreLockGuard,
    single_instance: crate::single_instance::SingleInstanceGuard,
    owners: HttpLifetimeOwnerReadback,
    reason: &'static str,
) -> anyhow::Result<()> {
    // Re-read the process-global retained-owner ledger at the destructive
    // boundary. A worker may have outlived an earlier transport instance even
    // though it is not represented by this HTTP runtime's local task vectors.
    let desktop_worker_owner_report = crate::desktop_worker::desktop_worker_retained_owner_report();
    let desktop_worker_owners_quiescent = desktop_worker_owner_report.active_owner_count == 0;
    let retained_shutdown_task_owner_report =
        crate::emitter_shutdown::retained_shutdown_task_owner_report();
    let retained_shutdown_task_owners_quiescent =
        retained_shutdown_task_owner_report.safe_to_unlock();
    let unresolved_shell_child_owner_report = crate::m4::unresolved_shell_child_owner_report();
    let unresolved_shell_child_owners_quiescent =
        unresolved_shell_child_owner_report.safe_to_unlock();
    let activity_recorder_retained_owner_readback =
        crate::m3::activity_recorder::retained_owner_readback();
    let activity_recorder_retained_owners_quiescent =
        activity_recorder_retained_owner_readback.safe_to_unlock();
    if !http_lifetime_locks_safe_to_close(
        owners,
        desktop_worker_owner_report.active_owner_count,
        retained_shutdown_task_owners_quiescent,
        unresolved_shell_child_owners_quiescent,
        activity_recorder_retained_owners_quiescent,
    ) {
        tracing::error!(
            code = "MCP_HTTP_LIFETIME_LOCKS_RETAINED",
            reason,
            owners = ?owners,
            desktop_worker_owners_quiescent,
            desktop_worker_owner_report = ?desktop_worker_owner_report,
            retained_shutdown_task_owners_quiescent,
            retained_shutdown_task_owner_report = ?retained_shutdown_task_owner_report,
            unresolved_shell_child_owners_quiescent,
            unresolved_shell_child_owner_report = ?unresolved_shell_child_owner_report,
            activity_recorder_retained_owners_quiescent,
            activity_recorder_retained_owner_readback = ?activity_recorder_retained_owner_readback,
            "one or more daemon-owned task sets remained live; retaining both lifetime locks until process teardown"
        );
        use std::io::Write as _;
        if let Err(stderr_error) = writeln!(
            std::io::stderr().lock(),
            "synapse-mcp fatal shutdown error: reason={reason} owners={owners:?} desktop_worker_owners_quiescent={desktop_worker_owners_quiescent} desktop_worker_owner_report={desktop_worker_owner_report:?} retained_shutdown_task_owners_quiescent={retained_shutdown_task_owners_quiescent} retained_shutdown_task_owner_report={retained_shutdown_task_owner_report:?} unresolved_shell_child_owners_quiescent={unresolved_shell_child_owners_quiescent} unresolved_shell_child_owner_report={unresolved_shell_child_owner_report:?} activity_recorder_retained_owners_quiescent={activity_recorder_retained_owners_quiescent} activity_recorder_retained_owner_readback={activity_recorder_retained_owner_readback:?}; daemon lifetime locks retained until process teardown"
        ) {
            tracing::error!(
                code = "MCP_HTTP_LIFETIME_LOCK_RETAIN_STDERR_WRITE_FAILED",
                reason,
                error = %stderr_error,
                "failed to write retained HTTP lifetime-lock failure to stderr"
            );
        }
        // Deliberately retain the exact file handles. Dropping either guard
        // here would admit a successor while an old task can still mutate the
        // DB, shell-job store, input state, or audit ledger. The OS releases
        // both locks only when this process is torn down.
        std::mem::forget(shell_job_store);
        std::mem::forget(single_instance);
        anyhow::bail!(
            "refused to release HTTP daemon lifetime locks after {reason}: owners={owners:?} desktop_worker_owners_quiescent={desktop_worker_owners_quiescent} desktop_worker_owner_report={desktop_worker_owner_report:?} retained_shutdown_task_owners_quiescent={retained_shutdown_task_owners_quiescent} retained_shutdown_task_owner_report={retained_shutdown_task_owner_report:?} unresolved_shell_child_owners_quiescent={unresolved_shell_child_owners_quiescent} unresolved_shell_child_owner_report={unresolved_shell_child_owner_report:?} activity_recorder_retained_owners_quiescent={activity_recorder_retained_owners_quiescent} activity_recorder_retained_owner_readback={activity_recorder_retained_owner_readback:?}"
        );
    }
    crate::single_instance::close_daemon_lifetime_locks(shell_job_store, single_instance)
        .map(|_readback| ())
        .map_err(anyhow::Error::new)
        .context("close daemon lifetime locks after HTTP transport cleanup")
}

async fn drain_http_background_tasks(
    tasks: Vec<HttpBackgroundTaskOwner>,
) -> HttpBackgroundTaskDrainReport {
    let tasks_before = tasks.len();
    // Supervise every independent task concurrently. One non-cooperative task
    // gets its own graceful and post-abort deadlines without serially adding
    // those deadlines to every later task's shutdown latency.
    let outcomes = join_all(tasks.into_iter().map(|(name, mut task)| async move {
        match time::timeout(HTTP_BACKGROUND_TASK_STOP_TIMEOUT, &mut task).await {
            Ok(result) => {
                let outcome = match result {
                    Ok(()) => (name, true, false, true, None),
                    Err(error) => (
                        name,
                        true,
                        false,
                        true,
                        Some(format!("{name}: join failed: {error}")),
                    ),
                };
                task.acknowledge_terminal_outcome();
                outcome
            }
            Err(_elapsed) => {
                task.abort();
                match time::timeout(HTTP_BACKGROUND_TASK_ABORT_TIMEOUT, &mut task).await {
                    Ok(result) => {
                        let outcome = (
                            name,
                            false,
                            true,
                            true,
                            Some(format!(
                                "{name}: did not stop within {} ms after shutdown cancellation; abort_join={result:?}",
                                HTTP_BACKGROUND_TASK_STOP_TIMEOUT.as_millis()
                            )),
                        );
                        task.acknowledge_terminal_outcome();
                        outcome
                    }
                    Err(_elapsed) => (
                        name,
                        false,
                        true,
                        false,
                        Some(format!(
                            "{name}: did not stop within {} ms after shutdown cancellation and did not join within {} ms after abort; exact JoinHandle retained until process teardown",
                            HTTP_BACKGROUND_TASK_STOP_TIMEOUT.as_millis(),
                            HTTP_BACKGROUND_TASK_ABORT_TIMEOUT.as_millis()
                        )),
                    ),
                }
            }
        }
    }))
    .await;
    let mut graceful_joined = 0;
    let mut abort_requests_sent = 0;
    let mut joined_after_abort = 0;
    let mut still_live_task_names = Vec::new();
    let mut failures = Vec::new();
    for (name, joined_during_grace, abort_requested, terminal_readback, failure) in outcomes {
        graceful_joined += usize::from(joined_during_grace);
        abort_requests_sent += usize::from(abort_requested);
        joined_after_abort += usize::from(abort_requested && terminal_readback);
        if !terminal_readback {
            still_live_task_names.push(name);
        }
        if let Some(failure) = failure {
            failures.push(failure);
        }
    }
    HttpBackgroundTaskDrainReport {
        tasks_before,
        graceful_joined,
        abort_requests_sent,
        joined_after_abort,
        still_live_task_names,
        failures,
    }
}

struct HttpRuntimeStartup {
    background_tasks: Vec<HttpBackgroundTaskOwner>,
    operator_hotkey_guard: Option<synapse_action::OperatorHotkeyGuard>,
    runtime: HttpRouterRuntime,
}

struct HttpRuntimeStartupFailure {
    phase: &'static str,
    error: anyhow::Error,
    background_tasks: Vec<HttpBackgroundTaskOwner>,
    operator_hotkey_guard: Option<synapse_action::OperatorHotkeyGuard>,
}

impl HttpRuntimeStartupFailure {
    fn new(
        phase: &'static str,
        error: anyhow::Error,
        background_tasks: Vec<HttpBackgroundTaskOwner>,
        operator_hotkey_guard: Option<synapse_action::OperatorHotkeyGuard>,
    ) -> Self {
        Self {
            phase,
            error,
            background_tasks,
            operator_hotkey_guard,
        }
    }
}

fn own_http_background_task(name: &'static str, task: JoinHandle<()>) -> HttpBackgroundTaskOwner {
    (name, ShutdownTaskOwner::new(name, task))
}

fn start_http_runtime(
    service: &SynapseService,
    shutdown_cancel: &CancellationToken,
    local_addr: SocketAddr,
    sse_state: SseState,
    active_http_sockets: ActiveHttpSockets,
) -> Result<HttpRuntimeStartup, HttpRuntimeStartupFailure> {
    let mut background_tasks = Vec::new();
    let routine_miner = match crate::m3::routine_miner_job::spawn_periodic_miner(
        service.m3_state_handle(),
        shutdown_cancel.clone(),
    )
    .context("spawn periodic routine miner")
    {
        Ok(task) => task,
        Err(error) => {
            return Err(HttpRuntimeStartupFailure::new(
                "routine_miner",
                error,
                background_tasks,
                None,
            ));
        }
    };
    if let Some(task) = routine_miner {
        background_tasks.push(own_http_background_task("routine_miner", task));
    }

    let intent_detector = match crate::m3::intent_events::spawn_intent_detector(
        service.m3_state_handle(),
        shutdown_cancel.clone(),
    )
    .context("spawn periodic intent detector")
    {
        Ok(task) => task,
        Err(error) => {
            return Err(HttpRuntimeStartupFailure::new(
                "intent_detector",
                error,
                background_tasks,
                None,
            ));
        }
    };
    if let Some(task) = intent_detector {
        background_tasks.push(own_http_background_task("intent_detector", task));
    }

    let armed_routine_runner =
        match crate::server::suggestions::spawn_periodic_armed_routine_runner(
            service.clone(),
            shutdown_cancel.clone(),
        )
        .context("spawn periodic armed routine runner")
        {
            Ok(task) => task,
            Err(error) => {
                return Err(HttpRuntimeStartupFailure::new(
                    "armed_routine_runner",
                    error,
                    background_tasks,
                    None,
                ));
            }
        };
    if let Some(task) = armed_routine_runner {
        background_tasks.push(own_http_background_task("armed_routine_runner", task));
    }

    let transcript_ingest =
        match crate::server::agent_transcripts::spawn_periodic_transcript_ingest(
            service.m3_state_handle(),
            shutdown_cancel.clone(),
        )
        .context("spawn periodic transcript ingester")
        {
            Ok(task) => task,
            Err(error) => {
                return Err(HttpRuntimeStartupFailure::new(
                    "transcript_ingest",
                    error,
                    background_tasks,
                    None,
                ));
            }
        };
    if let Some(task) = transcript_ingest {
        background_tasks.push(own_http_background_task("transcript_ingest", task));
    }

    let ambient_ingest = match crate::server::ambient_agents::spawn_periodic_ambient_ingest(
        service.m3_state_handle(),
        shutdown_cancel.clone(),
    )
    .context("spawn periodic ambient agent discovery")
    {
        Ok(task) => task,
        Err(error) => {
            return Err(HttpRuntimeStartupFailure::new(
                "ambient_ingest",
                error,
                background_tasks,
                None,
            ));
        }
    };
    if let Some(task) = ambient_ingest {
        background_tasks.push(own_http_background_task("ambient_ingest", task));
    }

    let operator_hotkey_guard = match crate::safety::install_operator_hotkey(service.clone())
        .context("install operator panic hotkey")
    {
        Ok(guard) => guard,
        Err(error) => {
            return Err(HttpRuntimeStartupFailure::new(
                "operator_hotkey",
                error,
                background_tasks,
                None,
            ));
        }
    };
    let runtime = match router(
        shutdown_cancel,
        local_addr,
        sse_state,
        service.clone(),
        active_http_sockets,
    )
    .context("build HTTP MCP router")
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return Err(HttpRuntimeStartupFailure::new(
                "http_router",
                error,
                background_tasks,
                operator_hotkey_guard,
            ));
        }
    };
    Ok(HttpRuntimeStartup {
        background_tasks,
        operator_hotkey_guard,
        runtime,
    })
}

async fn fail_http_startup_after_service(
    failure: HttpRuntimeStartupFailure,
    service: SynapseService,
    m3_state: crate::m3::SharedM3State,
    m2_emitter_owner: M2EmitterOwner,
    recorder_expected: bool,
    a11y_expected: bool,
    shutdown_cancel: CancellationToken,
    connection_closed_cancel: CancellationToken,
    shell_job_store_lock_guard: crate::single_instance::ShellJobStoreLockGuard,
    single_instance_guard: crate::single_instance::SingleInstanceGuard,
) -> anyhow::Result<ExitCode> {
    let HttpRuntimeStartupFailure {
        phase,
        error,
        background_tasks,
        mut operator_hotkey_guard,
    } = failure;
    let primary_detail = format!("{error:#}");
    tracing::error!(
        code = "MCP_HTTP_STARTUP_TRANSACTION_FAILED",
        phase,
        detail = %primary_detail,
        "HTTP startup failed after daemon task activation; cancelling and reading every exact owner before lifetime-lock disposition"
    );
    shutdown_cancel.cancel();
    connection_closed_cancel.cancel();

    let mut failures = HttpShutdownFailures::default();
    failures.push(phase, primary_detail.clone());

    let operator_panic_k2_owners_before = crate::safety::operator_panic_k2_task_owner_readback();
    let hotkey_report =
        crate::safety::shutdown_operator_hotkey(&mut operator_hotkey_guard, "http_startup_failure");
    let install_unwind_retained_live_owner =
        crate::safety::operator_hotkey_install_unwind_retained_live_owner();
    let operator_hotkey_quiescent = !install_unwind_retained_live_owner
        && hotkey_report
            .as_ref()
            .is_none_or(synapse_action::OperatorHotkeyShutdownReport::owners_quiescent);
    if install_unwind_retained_live_owner {
        failures.push(
            "operator_hotkey_install_unwind",
            "operator-hotkey installation unwind retained a live exact owner",
        );
    }
    if let Some(report) = hotkey_report.as_ref() {
        failures.inspect_result(
            "operator_hotkey_shutdown",
            report.verdict().map_err(anyhow::Error::msg),
        );
    }
    let operator_panic_k2_drain = crate::safety::drain_operator_panic_k2_tasks(
        "http_startup_failure",
        operator_hotkey_quiescent,
    )
    .await;
    let operator_panic_k2_tasks_quiescent = operator_panic_k2_drain.owners_quiescent();
    failures.inspect_result("operator_panic_k2_drain", operator_panic_k2_drain.verdict());

    let authority_result = service.drain_authority_finalizers().await;
    let authority_finalizers_quiescent = match &authority_result {
        Ok(readback) => readback.safe_to_unlock(),
        Err(error) => error.readback.safe_to_unlock(),
    };
    failures.inspect_result(
        "authority_finalizer_drain",
        authority_result
            .map(|_readback| ())
            .map_err(anyhow::Error::new),
    );

    let activity_drain =
        drain_http_activity_owners(&m3_state, recorder_expected, a11y_expected).await;
    let activity_owners_quiescent = activity_drain.safe_to_unlock();
    let win_event_shutdown_history_quiescent =
        activity_drain.win_event_shutdown_history.owners_quiescent();
    failures.inspect_result("activity_owner_drain", activity_drain.verdict());

    let background_task_drain = drain_http_background_tasks(background_tasks).await;
    let background_tasks_quiescent = background_task_drain.owners_quiescent();
    failures.inspect_result("background_task_drain", background_task_drain.verdict());

    let m2_emitter_drain =
        drain_m2_emitter_owner(Some(m2_emitter_owner), "http", "http_startup_failure").await;
    let m2_emitter_safe = m2_emitter_drain.safe_to_unlock();
    failures.inspect_result("m2_emitter_drain", m2_emitter_drain.verdict());

    let (session_registry_readback_ok, session_registry_rows) =
        match service.session_registry_handle().lock() {
            Ok(registry) => (
                true,
                registry.reads(crate::server::session_registry::unix_time_ms_now()),
            ),
            Err(error) => {
                failures.push(
                    "session_registry_readback",
                    format!("session registry lock poisoned during startup cleanup: {error}"),
                );
                (false, Vec::new())
            }
        };
    if !session_registry_rows.is_empty() {
        failures.push(
            "session_registry_readback",
            format!(
                "startup failure left {} session registry rows: {session_registry_rows:?}",
                session_registry_rows.len()
            ),
        );
    }
    let lease_after = synapse_action::lease::status();
    if lease_after.held {
        failures.push(
            "input_lease_readback",
            format!("input lease remained held after startup cleanup: {lease_after:?}"),
        );
    }
    let session_manager_quiescent =
        session_registry_readback_ok && session_registry_rows.is_empty();
    let session_input_owners_quiescent = authority_finalizers_quiescent && !lease_after.held;

    drop(service);
    drop(shutdown_cancel);
    drop(connection_closed_cancel);
    let storage_owner_readback = m3_storage_owner_readback(&m3_state);
    if !storage_owner_readback.owners_quiescent {
        failures.push(
            "storage_service_owner_readback",
            format!("readback={storage_owner_readback:?}"),
        );
    }
    drop(m3_state);
    let owners = HttpLifetimeOwnerReadback {
        authority_finalizers_quiescent,
        session_input_owners_quiescent,
        session_manager_quiescent,
        active_socket_owners_quiescent: true,
        server_dispatch_quiescent: true,
        background_tasks_quiescent,
        m2_emitter_safe,
        activity_owners_quiescent,
        win_event_shutdown_history_quiescent,
        storage_service_owners_quiescent: storage_owner_readback.owners_quiescent,
        operator_hotkey_quiescent,
        operator_panic_k2_tasks_quiescent,
    };
    if !operator_hotkey_quiescent {
        crate::safety::retain_operator_hotkey_guard_to_process_exit(
            &mut operator_hotkey_guard,
            "http_startup_failure",
        );
    }
    let lifetime_lock_close = close_or_retain_http_lifetime_locks(
        shell_job_store_lock_guard,
        single_instance_guard,
        owners,
        "http_startup_failure",
    );
    let lifetime_locks_closed = lifetime_lock_close.is_ok();
    failures.inspect_result("lifetime_lock_close", lifetime_lock_close);
    if lifetime_locks_closed {
        let lifecycle_result = crate::daemon_lifecycle::record_startup_exit(
            "startup_http_runtime_failed",
            serde_json::json!({
                "phase": phase,
                "detail": primary_detail,
                "authority_finalizers_quiescent": authority_finalizers_quiescent,
                "session_input_owners_quiescent": session_input_owners_quiescent,
                "session_manager_quiescent": session_manager_quiescent,
                "background_tasks_quiescent": background_tasks_quiescent,
                "storage_service_owners": storage_owner_readback,
                "m2_emitter": format!("{m2_emitter_drain:?}"),
                "activity_owners": format!("{activity_drain:?}"),
                "operator_hotkey": format!("{hotkey_report:?}"),
                "operator_hotkey_install_unwind_retained_live_owner": install_unwind_retained_live_owner,
                "operator_panic_k2_owners_before": operator_panic_k2_owners_before,
                "operator_panic_k2_drain": operator_panic_k2_drain,
                "session_registry_rows": session_registry_rows.len(),
                "lease_after": lease_after,
                "lifetime_locks_closed": true,
            }),
        )
        .context("record daemon lifecycle HTTP runtime startup failure after lock close");
        failures.inspect_result("startup_lifecycle_record", lifecycle_result);
    } else {
        tracing::error!(
            code = "MCP_HTTP_STARTUP_EXIT_RECORD_SUPPRESSED",
            phase,
            owners = ?owners,
            "startup-exit lifecycle record suppressed because daemon lifetime locks were retained or failed to close"
        );
    }
    failures.into_result()?;
    anyhow::bail!("HTTP startup transaction failed without a recorded failure")
}

#[derive(Clone, Default)]
struct ActiveHttpSockets {
    #[cfg(windows)]
    inner: Arc<Mutex<BTreeMap<usize, ActiveHttpSocketInfo>>>,
    #[cfg(windows)]
    shutdown_on_drop: Arc<AtomicBool>,
}

#[cfg(windows)]
#[derive(Clone)]
struct ActiveHttpSocketInfo {
    raw_socket: usize,
    peer_addr: String,
    accepted_at_unix_ms: u128,
}

impl ActiveHttpSockets {
    #[cfg(windows)]
    fn begin_shutdown_on_drop(&self, reason: &'static str) -> ActiveHttpSocketShutdownOnDropReport {
        let was_enabled = self.shutdown_on_drop.swap(true, Ordering::SeqCst);
        let tracked_now = self.inner.lock().map_or(0, |sockets| sockets.len());
        ActiveHttpSocketShutdownOnDropReport {
            reason,
            enabled_now: true,
            was_enabled,
            tracked_now,
        }
    }

    #[cfg(not(windows))]
    fn begin_shutdown_on_drop(&self, reason: &'static str) -> ActiveHttpSocketShutdownOnDropReport {
        ActiveHttpSocketShutdownOnDropReport {
            reason,
            enabled_now: false,
            was_enabled: false,
            tracked_now: 0,
        }
    }

    #[cfg(windows)]
    fn shutdown_on_drop_enabled(&self) -> bool {
        self.shutdown_on_drop.load(Ordering::SeqCst)
    }

    #[cfg(windows)]
    fn register(&self, raw_socket: usize, peer_addr: SocketAddr) {
        HTTP_ACCEPTED_SOCKETS_TOTAL.fetch_add(1, Ordering::Relaxed);
        HTTP_ACCEPTED_SOCKETS_CURRENT.fetch_add(1, Ordering::Relaxed);
        let info = ActiveHttpSocketInfo {
            raw_socket,
            peer_addr: peer_addr.to_string(),
            accepted_at_unix_ms: u128::from(crate::server::session_registry::unix_time_ms_now()),
        };
        match self.inner.lock() {
            Ok(mut sockets) => {
                sockets.insert(raw_socket, info);
                tracing::debug!(
                    code = "MCP_HTTP_ACCEPTED_SOCKET_TRACKED",
                    raw_socket,
                    peer_addr = %peer_addr,
                    tracked_count = sockets.len(),
                    "tracked accepted HTTP socket for shutdown"
                );
            }
            Err(error) => {
                tracing::error!(
                    code = "MCP_HTTP_ACCEPTED_SOCKET_TRACK_FAILED",
                    raw_socket,
                    peer_addr = %peer_addr,
                    error = %error,
                    "accepted HTTP socket registry lock poisoned"
                );
            }
        }
    }

    #[cfg(windows)]
    fn unregister(&self, raw_socket: usize) {
        saturating_decrement(&HTTP_ACCEPTED_SOCKETS_CURRENT);
        match self.inner.lock() {
            Ok(mut sockets) => {
                let removed = sockets.remove(&raw_socket).is_some();
                tracing::debug!(
                    code = "MCP_HTTP_ACCEPTED_SOCKET_UNTRACKED",
                    raw_socket,
                    removed,
                    tracked_count = sockets.len(),
                    "untracked accepted HTTP socket"
                );
            }
            Err(error) => {
                tracing::error!(
                    code = "MCP_HTTP_ACCEPTED_SOCKET_UNTRACK_FAILED",
                    raw_socket,
                    error = %error,
                    "accepted HTTP socket registry lock poisoned while untracking"
                );
            }
        }
    }

    #[cfg(windows)]
    fn shutdown_socket_on_drop(&self, raw_socket: usize, reason: &'static str) {
        if !self.shutdown_on_drop_enabled() {
            return;
        }
        let shutdown_result = unsafe { winsock_shutdown(SOCKET(raw_socket), SD_BOTH) };
        if shutdown_result == 0 {
            tracing::warn!(
                code = "MCP_HTTP_ACCEPTED_SOCKET_DROP_SHUTDOWN",
                raw_socket,
                reason,
                "accepted HTTP socket was shut down during drop after daemon restart drain began"
            );
        } else {
            let error = unsafe { WSAGetLastError() };
            tracing::warn!(
                code = "MCP_HTTP_ACCEPTED_SOCKET_DROP_SHUTDOWN_FAILED",
                raw_socket,
                reason,
                wsa_error = error.0,
                "accepted HTTP socket drop shutdown failed after daemon restart drain began"
            );
        }
    }

    fn shutdown_all(&self, reason: &'static str) -> ActiveHttpSocketShutdownReport {
        #[cfg(windows)]
        {
            let _ = self.begin_shutdown_on_drop(reason);
            let tracked = match self.inner.lock() {
                Ok(sockets) => sockets.values().cloned().collect::<Vec<_>>(),
                Err(error) => {
                    return ActiveHttpSocketShutdownReport {
                        reason,
                        tracked_before: 0,
                        shutdown_attempted: 0,
                        shutdown_succeeded: 0,
                        failure_count: 1,
                        tracked_after_shutdown_attempt: 0,
                        sockets: Vec::new(),
                        failures: vec![format!("registry_lock_poisoned:{error}")],
                    };
                }
            };
            let mut failures = Vec::new();
            let mut succeeded = 0;
            for socket in &tracked {
                let shutdown_result =
                    unsafe { winsock_shutdown(SOCKET(socket.raw_socket), SD_BOTH) };
                if shutdown_result == 0 {
                    succeeded += 1;
                } else {
                    let error = unsafe { WSAGetLastError() };
                    failures.push(format!(
                        "raw_socket={} peer_addr={} wsa_error={}",
                        socket.raw_socket, socket.peer_addr, error.0
                    ));
                }
            }
            let tracked_after_shutdown_attempt = match self.inner.lock() {
                Ok(sockets) => sockets.len(),
                Err(error) => {
                    failures.push(format!("registry_readback_lock_poisoned:{error}"));
                    0
                }
            };
            ActiveHttpSocketShutdownReport {
                reason,
                tracked_before: tracked.len(),
                shutdown_attempted: tracked.len(),
                shutdown_succeeded: succeeded,
                failure_count: failures.len(),
                tracked_after_shutdown_attempt,
                sockets: tracked
                    .into_iter()
                    .map(|socket| ActiveHttpSocketShutdownRow {
                        raw_socket: socket.raw_socket,
                        peer_addr: socket.peer_addr,
                        accepted_at_unix_ms: socket.accepted_at_unix_ms,
                    })
                    .collect(),
                failures,
            }
        }
        #[cfg(not(windows))]
        {
            ActiveHttpSocketShutdownReport {
                reason,
                tracked_before: 0,
                shutdown_attempted: 0,
                shutdown_succeeded: 0,
                failure_count: 0,
                tracked_after_shutdown_attempt: 0,
                sockets: Vec::new(),
                failures: Vec::new(),
            }
        }
    }

    /// Separately read the accepted-socket registry after the listener and all
    /// connection tasks have stopped. This is the registry Source of Truth;
    /// the earlier socket-shutdown syscall result is only a trigger verdict.
    #[cfg(windows)]
    fn final_tracked_count(&self) -> Result<usize, String> {
        self.inner
            .lock()
            .map(|sockets| sockets.len())
            .map_err(|error| format!("registry_lock_poisoned:{error}"))
    }

    #[cfg(not(windows))]
    fn final_tracked_count(&self) -> Result<usize, String> {
        Ok(0)
    }
}

#[cfg(windows)]
struct TrackedTcpListener {
    inner: TcpListener,
    sockets: ActiveHttpSockets,
}

#[cfg(windows)]
impl Listener for TrackedTcpListener {
    type Io = TrackedTcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => {
                    if let Err(error) = stream.set_zero_linger() {
                        tracing::error!(
                            code = "MCP_HTTP_ACCEPTED_SOCKET_ZERO_LINGER_FAILED",
                            error = %error,
                            peer_addr = %addr,
                            "failed to configure accepted HTTP socket for abortive close on daemon shutdown"
                        );
                    }
                    let raw_socket = stream.as_raw_socket() as usize;
                    self.sockets.register(raw_socket, addr);
                    return (
                        TrackedTcpStream {
                            inner: stream,
                            sockets: self.sockets.clone(),
                            raw_socket,
                        },
                        addr,
                    );
                }
                Err(error) => handle_http_accept_error(error).await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

#[cfg(windows)]
struct TrackedTcpStream {
    inner: tokio::net::TcpStream,
    sockets: ActiveHttpSockets,
    raw_socket: usize,
}

#[cfg(windows)]
impl Drop for TrackedTcpStream {
    fn drop(&mut self) {
        self.sockets
            .shutdown_socket_on_drop(self.raw_socket, "tracked_tcp_stream_drop");
        self.sockets.unregister(self.raw_socket);
    }
}

#[cfg(windows)]
impl AsyncRead for TrackedTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

#[cfg(windows)]
impl AsyncWrite for TrackedTcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub(super) async fn serve(
    bind: &str,
    allow_non_loopback: bool,
    m2_config: &M2ServiceConfig,
    m3_config: M3ServiceConfig,
    m4_config: M4ServiceConfig,
) -> anyhow::Result<ExitCode> {
    synapse_action::install_panic_hook();

    // Validate the bind address first — a pure argument check with no side
    // effects. Doing this before acquiring the single-instance lock means a
    // misconfigured non-loopback bind always fails with HTTP_BIND_NON_LOOPBACK_
    // REFUSED (exit 2), even when another daemon already holds the DB lock
    // (which would otherwise short-circuit to exit 3 and mask the real problem).
    let addr = bind
        .parse::<SocketAddr>()
        .with_context(|| format!("parse HTTP bind address {bind}"))?;
    if !addr.ip().is_loopback() && !allow_non_loopback {
        tracing::error!(
            code = synapse_core::error_codes::HTTP_BIND_NON_LOOPBACK_REFUSED,
            bind = %addr,
            "refusing non-loopback HTTP bind without --allow-non-loopback"
        );
        return Ok(ExitCode::from(2));
    }

    // Single-instance guard: at most one daemon may own a given RocksDB path.
    // Acquired before binding the port or opening storage so a duplicate launch
    // fails fast with a clear, holder-naming error instead of a cryptic RocksDB
    // LOCK failure surfacing later inside a tool call.
    let db_path = m3_config
        .db_path
        .clone()
        .unwrap_or_else(crate::m3::default_db_path);
    let single_instance_guard = match crate::single_instance::SingleInstanceGuard::acquire(&db_path)
    {
        Ok(guard) => {
            tracing::info!(
                code = "MCP_DAEMON_SINGLE_INSTANCE_ACQUIRED",
                lock_path = %guard.lock_path().display(),
                db_path = %db_path.display(),
                pid = std::process::id(),
                "daemon single-instance lock acquired"
            );
            guard
        }
        Err(crate::single_instance::SingleInstanceError::AlreadyRunning {
            lock_path,
            holder_pid,
        }) => {
            tracing::error!(
                code = "MCP_DAEMON_ALREADY_RUNNING",
                lock_path = %lock_path.display(),
                holder_pid = holder_pid.map_or_else(|| "unknown".to_owned(), |pid| pid.to_string()),
                db_path = %db_path.display(),
                "refusing to start: another synapse-mcp daemon already owns this DB path"
            );
            return Ok(ExitCode::from(3));
        }
        Err(err @ crate::single_instance::SingleInstanceError::Io { .. }) => {
            return Err(anyhow::Error::new(err)).context("acquire daemon single-instance lock");
        }
    };

    let shell_job_root = match crate::m4::shell_job_root_dir() {
        Ok(root) => root,
        Err(error) => {
            let detail = error.message.to_string();
            let error_data = error.data.unwrap_or(serde_json::Value::Null);
            tracing::error!(
                code = "MCP_DAEMON_SHELL_JOB_STORE_ROOT_RESOLUTION_FAILED",
                mode = "http",
                bind = %addr,
                db_path = %db_path.display(),
                detail = %detail,
                error_data = ?error_data,
                "refusing to start: durable shell-job store root could not be resolved"
            );
            anyhow::bail!("resolve durable shell-job store root: {detail}; data={error_data}");
        }
    };
    let shell_job_store_lock_guard = match crate::single_instance::ShellJobStoreLockGuard::acquire(
        &shell_job_root,
    ) {
        Ok(guard) => {
            tracing::info!(
                code = "MCP_DAEMON_SHELL_JOB_STORE_LOCK_ACQUIRED",
                mode = "http",
                bind = %addr,
                store_root = %guard.store_root().display(),
                lock_path = %guard.lock_path().display(),
                pid = std::process::id(),
                "daemon acquired exclusive shell-job store ownership"
            );
            guard
        }
        Err(crate::single_instance::ShellJobStoreLockError::AlreadyOwned {
            store_root,
            lock_path,
            holder_pid,
        }) => {
            tracing::error!(
                code = "MCP_DAEMON_SHELL_JOB_STORE_ALREADY_OWNED",
                mode = "http",
                bind = %addr,
                store_root = %store_root.display(),
                lock_path = %lock_path.display(),
                holder_pid = holder_pid.map_or_else(|| "unknown".to_owned(), |pid| pid.to_string()),
                db_path = %db_path.display(),
                "refusing to start: another daemon owns the durable shell-job store"
            );
            return Ok(ExitCode::from(3));
        }
        Err(error @ crate::single_instance::ShellJobStoreLockError::Io { .. }) => {
            tracing::error!(
                code = "MCP_DAEMON_SHELL_JOB_STORE_LOCK_FAILED",
                mode = "http",
                bind = %addr,
                detail = %error,
                db_path = %db_path.display(),
                "refusing to start: durable shell-job store ownership could not be acquired"
            );
            return Err(anyhow::Error::new(error))
                .context("acquire durable shell-job store lifetime lock");
        }
    };
    let canonical_shell_job_root = shell_job_store_lock_guard.store_root().to_path_buf();
    if let Err(error) = crate::m4::freeze_shell_job_root_for_daemon(&canonical_shell_job_root) {
        let detail = error.message.to_string();
        let error_data = error.data.unwrap_or(serde_json::Value::Null);
        tracing::error!(
            code = "MCP_DAEMON_SHELL_JOB_STORE_ROOT_FREEZE_FAILED",
            mode = "http",
            bind = %addr,
            db_path = %db_path.display(),
            shell_job_root = %canonical_shell_job_root.display(),
            detail = %detail,
            error_data = ?error_data,
            "refusing to start: guarded shell-job store root could not be frozen for daemon operations"
        );
        anyhow::bail!(
            "freeze guarded durable shell-job store root {}: {detail}; data={error_data}",
            canonical_shell_job_root.display()
        );
    }

    let lifecycle_paths =
        crate::daemon_lifecycle::configure(crate::daemon_lifecycle::DaemonLifecycleConfig {
            mode: "http",
            bind_addr: Some(addr.to_string()),
            db_path: db_path.clone(),
        })
        .context("configure daemon lifecycle ledger")?;
    crate::daemon_lifecycle::install_panic_hook();
    tracing::info!(
        code = "MCP_DAEMON_LIFECYCLE_READY",
        run_current_path = %lifecycle_paths.run_current_path,
        tool_last_path = %lifecycle_paths.tool_last_path,
        tool_events_path = %lifecycle_paths.tool_events_path,
        exit_events_path = %lifecycle_paths.exit_events_path,
        "daemon lifecycle ledger ready"
    );

    // #1568: corrupt durable shell-job evidence is a startup safety gate. Run
    // it after the independent shell-job lifetime lock proves this process owns
    // that store and before binding a listener or constructing request-serving
    // state. Ordinary TTL retention inside this pass remains best-effort.
    if let Err(error) = crate::m4::reap_stale_shell_jobs_on_startup() {
        let detail = error.message.to_string();
        let error_data = error.data.unwrap_or(serde_json::Value::Null);
        tracing::error!(
            code = "MCP_DAEMON_STARTUP_SHELL_JOB_RECOVERY_FAILED",
            mode = "http",
            bind = %addr,
            db_path = %db_path.display(),
            shell_job_root = %canonical_shell_job_root.display(),
            detail = %detail,
            error_data = ?error_data,
            "refusing to start: corrupt durable shell-job recovery did not reach a verified terminal disposition"
        );
        crate::daemon_lifecycle::record_startup_exit(
            "startup_corrupt_shell_job_recovery_failed",
            serde_json::json!({
                "mode": "http",
                "bind": addr.to_string(),
                "db_path": db_path.display().to_string(),
                "shell_job_root": canonical_shell_job_root.display().to_string(),
                "detail": detail,
                "error_data": error_data,
            }),
        )
        .context("record daemon lifecycle startup corrupt-shell-job recovery failure")?;
        return Ok(ExitCode::from(4));
    }

    if !addr.ip().is_loopback() {
        tracing::warn!(
            code = "MCP_HTTP_NON_LOOPBACK_BIND_ALLOWED",
            bind = %addr,
            "non-loopback HTTP bind allowed by explicit operator flag"
        );
    }
    let listener = bind_http_listener(addr).await?;
    let local_addr = listener
        .local_addr()
        .context("read HTTP listener address")?;
    let shutdown_cancel = CancellationToken::new();
    let connection_closed_cancel = CancellationToken::new();
    let sse_state = SseState::with_max_subscriptions(m3_config.max_subscriptions);
    let service = http_service(
        shutdown_cancel.clone(),
        connection_closed_cancel.clone(),
        sse_state.clone(),
        m2_config,
        m3_config,
        m4_config,
    )
    .context("initialize shared HTTP service state")?;
    let m3_state_for_recorder = service.m3_state_handle();
    let m2_emitter_owner = take_m2_emitter_owner(&service);

    // Eager storage open + maintenance startup: validate RocksDB and retain the
    // periodic GC/pressure task handles before serving any MCP request, so a
    // lock/schema/task/probe fault fails fast instead of reporting healthy
    // storage while retention is inert. The handle is cached and reused by the
    // reflex runtime, so there is no open-then-reopen race.
    {
        let open_or_maintenance_result = match m3_state_for_recorder.lock() {
            Ok(mut state) => Some(
                state
                    .ensure_storage()
                    .and_then(|_| state.ensure_storage_maintenance_tasks()),
            ),
            Err(poisoned) => {
                drop(poisoned);
                None
            }
        };
        let Some(open_or_maintenance_result) = open_or_maintenance_result else {
            drop(listener);
            return fail_http_startup_after_service(
                HttpRuntimeStartupFailure::new(
                    "storage_state_lock",
                    anyhow::anyhow!(
                        "m3 service state lock poisoned during startup storage open/maintenance"
                    ),
                    Vec::new(),
                    None,
                ),
                service,
                Arc::clone(&m3_state_for_recorder),
                m2_emitter_owner,
                false,
                false,
                shutdown_cancel,
                connection_closed_cancel,
                shell_job_store_lock_guard,
                single_instance_guard,
            )
            .await;
        };
        if let Err(error) = open_or_maintenance_result {
            let detail = error.to_string();
            if detail.to_lowercase().contains("lock") {
                tracing::error!(
                    code = "STORAGE_LOCK_CONTENDED",
                    db_path = %db_path.display(),
                    detail = %detail,
                    "refusing to start: RocksDB storage lock is held by another process; run `synapse-mcp doctor` to find and stop the holder, or point this daemon at a different --db path"
                );
            } else {
                tracing::error!(
                    code = "STORAGE_OPEN_OR_MAINTENANCE_START_FAILED",
                    db_path = %db_path.display(),
                    detail = %detail,
                    "refusing to start: storage open/maintenance startup failed at daemon startup"
                );
            }
            drop(listener);
            return fail_http_startup_after_service(
                HttpRuntimeStartupFailure::new(
                    "storage_open_or_maintenance_start",
                    anyhow::anyhow!(detail),
                    Vec::new(),
                    None,
                ),
                service,
                m3_state_for_recorder,
                m2_emitter_owner,
                false,
                false,
                shutdown_cancel,
                connection_closed_cancel,
                shell_job_store_lock_guard,
                single_instance_guard,
            )
            .await;
        }
        tracing::info!(
            code = "MCP_DAEMON_STORAGE_OPENED_AND_MAINTENANCE_STARTED",
            db_path = %db_path.display(),
            "daemon storage opened eagerly and storage maintenance tasks started at startup"
        );
    }

    // Always-on activity recorder (#837): started eagerly so the operator
    // timeline records whenever the daemon runs, before any tool call can
    // lazily start a recorder-less WinEvent bridge. A recorder that cannot
    // record is a startup failure, not a degraded mode.
    {
        let recorder_result = match m3_state_for_recorder.lock() {
            Ok(mut state) => Some(state.ensure_activity_recorder(sse_state.event_bus())),
            Err(poisoned) => {
                drop(poisoned);
                None
            }
        };
        let Some(recorder_result) = recorder_result else {
            drop(listener);
            return fail_http_startup_after_service(
                HttpRuntimeStartupFailure::new(
                    "activity_recorder_state_lock",
                    anyhow::anyhow!(
                        "m3 service state lock poisoned during activity recorder startup"
                    ),
                    Vec::new(),
                    None,
                ),
                service,
                Arc::clone(&m3_state_for_recorder),
                m2_emitter_owner,
                false,
                false,
                shutdown_cancel,
                connection_closed_cancel,
                shell_job_store_lock_guard,
                single_instance_guard,
            )
            .await;
        };
        if let Err(error) = recorder_result {
            let detail = format!("{error:#}");
            tracing::error!(
                code = "TIMELINE_RECORDER_START_FAILED",
                db_path = %db_path.display(),
                detail = %detail,
                "refusing to start: activity recorder failed at daemon startup"
            );
            drop(listener);
            return fail_http_startup_after_service(
                HttpRuntimeStartupFailure::new(
                    "activity_recorder_start",
                    anyhow::anyhow!(detail),
                    Vec::new(),
                    None,
                ),
                service,
                m3_state_for_recorder,
                m2_emitter_owner,
                false,
                false,
                shutdown_cancel,
                connection_closed_cancel,
                shell_job_store_lock_guard,
                single_instance_guard,
            )
            .await;
        }
        tracing::info!(
            code = "MCP_DAEMON_ACTIVITY_RECORDER_STARTED",
            "activity recorder started eagerly at startup"
        );
    }

    let active_http_sockets = ActiveHttpSockets::default();
    let HttpRuntimeStartup {
        mut background_tasks,
        mut operator_hotkey_guard,
        mut runtime,
    } = match start_http_runtime(
        &service,
        &shutdown_cancel,
        local_addr,
        sse_state,
        active_http_sockets.clone(),
    ) {
        Ok(startup) => startup,
        Err(failure) => {
            drop(listener);
            return fail_http_startup_after_service(
                failure,
                service,
                m3_state_for_recorder,
                m2_emitter_owner,
                true,
                true,
                shutdown_cancel,
                connection_closed_cancel,
                shell_job_store_lock_guard,
                single_instance_guard,
            )
            .await;
        }
    };
    let m2_emitter_done = m2_emitter_owner.done_receiver();

    tracing::info!(
        code = "MCP_HTTP_STARTED",
        bind = %local_addr,
        "starting streamable HTTP MCP transport"
    );

    let shutdown_cancel_for_http_endpoint = shutdown_cancel.clone();
    let mut server_task = ShutdownTaskOwner::new(
        "http_server_dispatch",
        spawn_server(
            listener,
            runtime.app.clone(),
            shutdown_cancel.clone(),
            active_http_sockets.clone(),
        ),
    );
    let m2_done_after_server_stop = m2_emitter_done.clone();
    let m2_done_after_signal = m2_emitter_done.clone();
    let m2_done_after_http_endpoint = m2_emitter_done;
    let (
        code,
        shutdown_source,
        mut shutdown_failures,
        authority_finalizers_quiescent,
        session_input_owners_quiescent,
        operator_owner_drain,
    ) = tokio::select! {
        result = &mut server_task => {
            let mut failures = HttpShutdownFailures::default();
            let server_result = result
                .context("join HTTP MCP transport")
                .and_then(|result| result.context("serve HTTP MCP transport"));
            let shutdown_was_requested = shutdown_cancel.is_cancelled();
            let source = if shutdown_was_requested {
                "http_endpoint"
            } else {
                "server_task_unexpected_stop"
            };
            if shutdown_was_requested {
                tracing::info!(
                    code = "MCP_HTTP_SERVER_STOPPED",
                    source,
                    pid = std::process::id(),
                    "HTTP listener task stopped after shutdown endpoint cancellation"
                );
            } else {
                tracing::error!(
                    code = "MCP_HTTP_SERVER_STOPPED_UNEXPECTEDLY",
                    source,
                    pid = std::process::id(),
                    "HTTP listener task stopped without a shutdown request; draining daemon state before failing"
                );
                shutdown_cancel.cancel();
            }
            connection_closed_cancel.cancel();
            let operator_owner_drain =
                drain_http_operator_owners(&mut operator_hotkey_guard, source).await;
            let session_close =
                close_active_mcp_sessions_for_shutdown(&runtime.session_manager, source).await;
            tracing::warn!(
                code = "MCP_HTTP_SHUTDOWN_SESSIONS_CLOSED",
                source,
                session_close = ?session_close,
                "active MCP sessions received close attempts and the session-manager Source of Truth was reread"
            );
            failures.inspect_session_close(&session_close);
            let socket_shutdown = active_http_sockets.shutdown_all(source);
            tracing::warn!(
                code = "MCP_HTTP_ACTIVE_SOCKETS_SHUTDOWN",
                source,
                socket_shutdown = ?socket_shutdown,
                "accepted HTTP sockets explicitly shut down during daemon shutdown"
            );
            failures.inspect_socket_shutdown(&socket_shutdown);
            let cleanup = cleanup_active_session_inputs_for_shutdown(
                &runtime.session_lifecycle,
                &runtime.session_manager,
                &session_close.session_ids,
                source,
            ).await;
            tracing::info!(
                code = "MCP_HTTP_SHUTDOWN_INPUT_CLEANUP",
                source,
                cleanup = ?cleanup,
                "readback=session_input_ownership edge=http_server_task_stop after_cleanup"
            );
            let authority_finalizers_quiescent =
                cleanup.authority_finalizer_owners_quiescent();
            let session_input_owners_quiescent = cleanup.all_input_owners_quiescent();
            failures.inspect_input_cleanup(&cleanup);
            let emitter_drain = wait_for_m2_emitter_done(
                m2_done_after_server_stop,
                "http",
                source,
            )
            .await;
            failures.inspect_result(
                "m2_emitter_drain",
                emitter_drain.context("drain M2 emitter after HTTP server task completed"),
            );
            failures.inspect_result("server_task", server_result);
            if !shutdown_was_requested {
                failures.push(
                    "shutdown_request",
                    "HTTP MCP transport stopped without a shutdown request",
                );
            }
            (
                ExitCode::SUCCESS,
                source,
                failures,
                authority_finalizers_quiescent,
                session_input_owners_quiescent,
                operator_owner_drain,
            )
        }
        signal = wait_for_shutdown_signal("http") => {
            let mut failures = HttpShutdownFailures::default();
            if let Err(error) = &signal {
                tracing::error!(
                    code = "MCP_HTTP_SHUTDOWN_SIGNAL_WAIT_FAILED",
                    source = "signal",
                    error = %error,
                    "HTTP shutdown-signal listener failed; draining daemon state before returning the error"
                );
            }
            let drain = runtime.drain_state.mark_draining("signal");
            let shutdown_on_drop = active_http_sockets.begin_shutdown_on_drop("signal");
            tracing::warn!(
                code = "MCP_HTTP_SOCKET_SHUTDOWN_ON_DROP_ENABLED",
                source = "signal",
                shutdown_on_drop = ?shutdown_on_drop,
                "accepted HTTP socket drop now performs socket shutdown during daemon restart drain"
            );
            if signal.is_ok() {
                tracing::info!(code = "MCP_SHUTDOWN_GRACEFUL", "HTTP shutdown signal received");
            }
            let operator_owner_drain =
                drain_http_operator_owners(&mut operator_hotkey_guard, "signal").await;
            let session_close =
                close_active_mcp_sessions_for_shutdown(&runtime.session_manager, "signal").await;
            tracing::warn!(
                code = "MCP_HTTP_SHUTDOWN_SESSIONS_CLOSED",
                source = "signal",
                session_close = ?session_close,
                "active MCP sessions received close attempts and the session-manager Source of Truth was reread"
            );
            failures.inspect_session_close(&session_close);
            time::sleep(DRAIN_RESPONSE_GRACE_TIMEOUT).await;
            shutdown_cancel.cancel();
            connection_closed_cancel.cancel();
            let socket_shutdown = active_http_sockets.shutdown_all("signal");
            tracing::warn!(
                code = "MCP_HTTP_ACTIVE_SOCKETS_SHUTDOWN",
                source = "signal",
                socket_shutdown = ?socket_shutdown,
                "accepted HTTP sockets explicitly shut down during daemon shutdown"
            );
            failures.inspect_socket_shutdown(&socket_shutdown);
            let server_stop = wait_for_server_stop(&mut server_task, "signal").await;
            let cleanup = cleanup_active_session_inputs_for_shutdown(
                &runtime.session_lifecycle,
                &runtime.session_manager,
                &session_close.session_ids,
                "signal",
            ).await;
            tracing::info!(
                code = "MCP_HTTP_SHUTDOWN_INPUT_CLEANUP",
                drain = ?drain,
                cleanup = ?cleanup,
                "readback=session_input_ownership edge=signal_shutdown after_cleanup"
            );
            let authority_finalizers_quiescent =
                cleanup.authority_finalizer_owners_quiescent();
            let session_input_owners_quiescent = cleanup.all_input_owners_quiescent();
            failures.inspect_input_cleanup(&cleanup);
            let emitter_drain =
                wait_for_m2_emitter_done(m2_done_after_signal, "http", "signal").await;
            failures.inspect_result("server_stop", server_stop);
            failures.inspect_result(
                "shutdown_signal",
                signal.context("wait for HTTP shutdown signal"),
            );
            failures.inspect_result(
                "m2_emitter_drain",
                emitter_drain.context("drain M2 emitter after HTTP signal shutdown"),
            );
            (
                ExitCode::SUCCESS,
                "signal",
                failures,
                authority_finalizers_quiescent,
                session_input_owners_quiescent,
                operator_owner_drain,
            )
        }
        _ = shutdown_cancel_for_http_endpoint.cancelled() => {
            let mut failures = HttpShutdownFailures::default();
            // The `/shutdown` handler marks drain state, returns its ACCEPTED
            // response, and only cancels this token after
            // DRAIN_RESPONSE_GRACE_TIMEOUT. Reaching this branch therefore
            // means the bounded response-flush grace has already elapsed.
            tracing::info!(
                code = "MCP_HTTP_SHUTDOWN_TOKEN_CANCELLED",
                source = "http_endpoint",
                pid = std::process::id(),
                response_grace_ms = DRAIN_RESPONSE_GRACE_TIMEOUT.as_millis(),
                "HTTP shutdown endpoint cancellation observed by daemon supervisor"
            );
            let shutdown_on_drop = active_http_sockets.begin_shutdown_on_drop("http_endpoint");
            tracing::warn!(
                code = "MCP_HTTP_SOCKET_SHUTDOWN_ON_DROP_ENABLED",
                source = "http_endpoint",
                shutdown_on_drop = ?shutdown_on_drop,
                "accepted HTTP socket drop now performs socket shutdown during daemon restart drain"
            );
            let operator_owner_drain =
                drain_http_operator_owners(&mut operator_hotkey_guard, "http_endpoint").await;
            let session_close =
                close_active_mcp_sessions_for_shutdown(&runtime.session_manager, "http_endpoint").await;
            tracing::warn!(
                code = "MCP_HTTP_SHUTDOWN_SESSIONS_CLOSED",
                source = "http_endpoint",
                session_close = ?session_close,
                "active MCP sessions received close attempts and the session-manager Source of Truth was reread"
            );
            failures.inspect_session_close(&session_close);
            connection_closed_cancel.cancel();
            let socket_shutdown = active_http_sockets.shutdown_all("http_endpoint");
            tracing::warn!(
                code = "MCP_HTTP_ACTIVE_SOCKETS_SHUTDOWN",
                source = "http_endpoint",
                socket_shutdown = ?socket_shutdown,
                "accepted HTTP sockets explicitly shut down during daemon shutdown"
            );
            failures.inspect_socket_shutdown(&socket_shutdown);
            tracing::info!(
                code = "MCP_HTTP_CONNECTIONS_CANCELLED",
                source = "http_endpoint",
                pid = std::process::id(),
                "connection-scoped work cancelled before waiting for HTTP listener stop"
            );
            let server_stop = wait_for_server_stop(&mut server_task, "http_endpoint").await;
            let cleanup = cleanup_active_session_inputs_for_shutdown(
                &runtime.session_lifecycle,
                &runtime.session_manager,
                &session_close.session_ids,
                "http_endpoint",
            ).await;
            tracing::info!(
                code = "MCP_HTTP_SHUTDOWN_INPUT_CLEANUP",
                cleanup = ?cleanup,
                "readback=session_input_ownership edge=http_endpoint_shutdown after_cleanup"
            );
            let authority_finalizers_quiescent =
                cleanup.authority_finalizer_owners_quiescent();
            let session_input_owners_quiescent = cleanup.all_input_owners_quiescent();
            failures.inspect_input_cleanup(&cleanup);
            let emitter_drain =
                wait_for_m2_emitter_done(m2_done_after_http_endpoint, "http", "http_endpoint")
                    .await;
            failures.inspect_result("server_stop", server_stop);
            failures.inspect_result(
                "m2_emitter_drain",
                emitter_drain.context("drain M2 emitter after HTTP endpoint shutdown"),
            );
            (
                ExitCode::SUCCESS,
                "http_endpoint",
                failures,
                authority_finalizers_quiescent,
                session_input_owners_quiescent,
                operator_owner_drain,
            )
        }
    };
    let operator_hotkey_quiescent = operator_owner_drain.hotkey_owners_quiescent();
    let operator_panic_k2_tasks_quiescent = operator_owner_drain.k2_tasks_quiescent();
    operator_owner_drain.inspect_failures(&mut shutdown_failures);
    let server_dispatch_quiescent = server_task.terminal_join_observed();
    tracing::info!(
        code = "MCP_HTTP_SERVER_TASK_FINAL_READBACK",
        source = shutdown_source,
        server_dispatch_quiescent,
        "readback=http_server_join_handle edge=shutdown_supervisor after_stop_attempt"
    );
    if !server_dispatch_quiescent {
        shutdown_failures.push(
            "server_dispatch_readback",
            "HTTP server dispatch JoinHandle remained live after stop/abort attempts",
        );
    }
    let final_tracked_count = active_http_sockets.final_tracked_count();
    let active_socket_owners_quiescent = final_tracked_count
        .as_ref()
        .is_ok_and(|tracked_count| *tracked_count == 0);
    tracing::info!(
        code = "MCP_HTTP_ACTIVE_SOCKET_REGISTRY_FINAL_READBACK",
        source = shutdown_source,
        final_tracked_count = ?final_tracked_count,
        "readback=accepted_http_socket_registry edge=http_server_stopped after_cleanup"
    );
    shutdown_failures.inspect_final_socket_count(final_tracked_count);
    let final_session_ids = active_http_session_ids(&runtime.session_manager).await;
    let session_manager_quiescent = final_session_ids.is_empty();
    tracing::info!(
        code = "MCP_HTTP_SESSION_MANAGER_FINAL_READBACK",
        source = shutdown_source,
        final_session_count = final_session_ids.len(),
        final_session_ids = ?final_session_ids,
        "readback=local_session_manager edge=http_server_stopped after_cleanup"
    );
    shutdown_failures.inspect_final_session_ids(&final_session_ids);
    // Stop the WinEvent source before the recorder so session_end is the final
    // timeline row, then require terminal readback from all Tokio/OS owners.
    let activity_drain = drain_http_activity_owners(&m3_state_for_recorder, true, true).await;
    let activity_owners_quiescent = activity_drain.safe_to_unlock();
    let win_event_shutdown_history_quiescent =
        activity_drain.win_event_shutdown_history.owners_quiescent();
    shutdown_failures.inspect_result("activity_owner_drain", activity_drain.verdict());

    let m2_emitter_drain =
        drain_m2_emitter_owner(Some(m2_emitter_owner), "http", shutdown_source).await;
    let m2_emitter_safe = m2_emitter_drain.safe_to_unlock();
    shutdown_failures.inspect_result("m2_emitter_owner_join", m2_emitter_drain.verdict());
    background_tasks.append(&mut runtime.background_tasks);
    let background_task_drain = drain_http_background_tasks(background_tasks).await;
    let background_tasks_quiescent = background_task_drain.owners_quiescent();
    tracing::info!(
        code = "MCP_HTTP_BACKGROUND_TASKS_FINAL_READBACK",
        source = shutdown_source,
        background_tasks_quiescent,
        report = ?background_task_drain,
        "readback=http_background_join_handles edge=shutdown_supervisor after_drain"
    );
    shutdown_failures.inspect_result(
        "background_task_drain",
        background_task_drain
            .verdict()
            .context("drain HTTP daemon background tasks before releasing lifetime locks"),
    );

    // The custom daemon lock must outlive every RocksDB/service owner. Dropping
    // these Arcs and callbacks before unlock prevents a successor from winning
    // daemon.lock only to collide with this process's still-live RocksDB LOCK.
    drop(runtime);
    drop(service);
    drop(shutdown_cancel);
    drop(connection_closed_cancel);
    let storage_owner_readback = m3_storage_owner_readback(&m3_state_for_recorder);
    tracing::info!(
        code = "MCP_HTTP_STORAGE_SERVICE_OWNER_FINAL_READBACK",
        source = shutdown_source,
        readback = ?storage_owner_readback,
        "readback=m3_storage_arc_owners edge=shutdown_supervisor after_expected_owner_drop"
    );
    if !storage_owner_readback.owners_quiescent {
        shutdown_failures.push(
            "storage_service_owner_readback",
            format!("readback={storage_owner_readback:?}"),
        );
    }
    drop(m3_state_for_recorder);
    let owners = HttpLifetimeOwnerReadback {
        authority_finalizers_quiescent,
        session_input_owners_quiescent,
        session_manager_quiescent,
        active_socket_owners_quiescent,
        server_dispatch_quiescent,
        background_tasks_quiescent,
        m2_emitter_safe,
        activity_owners_quiescent,
        win_event_shutdown_history_quiescent,
        storage_service_owners_quiescent: storage_owner_readback.owners_quiescent,
        operator_hotkey_quiescent,
        operator_panic_k2_tasks_quiescent,
    };
    if !operator_hotkey_quiescent {
        crate::safety::retain_operator_hotkey_guard_to_process_exit(
            &mut operator_hotkey_guard,
            shutdown_source,
        );
    }
    let unresolved_shell_child_owner_report_before_lifecycle =
        crate::m4::unresolved_shell_child_owner_report();
    let unresolved_shell_child_owners_quiescent_before_lifecycle =
        unresolved_shell_child_owner_report_before_lifecycle.safe_to_unlock();
    if !unresolved_shell_child_owners_quiescent_before_lifecycle {
        shutdown_failures.push(
            "unresolved_shell_child_owner_readback",
            format!("readback={unresolved_shell_child_owner_report_before_lifecycle:?}"),
        );
    }
    let lifecycle_finalization = if owners.safe_to_unlock()
        && unresolved_shell_child_owners_quiescent_before_lifecycle
    {
        tracing::info!(
            code = "MCP_DAEMON_LIFECYCLE_EXIT_WRITE_START",
            source = "http_service_completed",
            pid = std::process::id(),
            "locking daemon lifecycle finalization before releasing HTTP lifetime locks"
        );
        match crate::daemon_lifecycle::begin_graceful_exit_finalization() {
            Ok(finalization) => Some(finalization),
            Err(error) => {
                shutdown_failures.push(
                    "lifecycle_finalization_begin",
                    format!(
                        "lock graceful lifecycle transaction before HTTP lifetime-lock close: {error:#}"
                    ),
                );
                None
            }
        }
    } else {
        None
    };
    // Keep the exact listener output unacknowledged across every awaited
    // cleanup phase. Cancellation before this final synchronous lock gate must
    // remain a sticky incident rather than losing the transport verdict.
    if server_task.terminal_join_observed() {
        server_task.acknowledge_terminal_outcome();
    }
    drop(server_task);
    let lifetime_lock_close = close_or_retain_http_lifetime_locks(
        shell_job_store_lock_guard,
        single_instance_guard,
        owners,
        shutdown_source,
    );
    shutdown_failures.inspect_result("lifetime_lock_close", lifetime_lock_close);
    shutdown_failures.into_result()?;
    let lifecycle_finalization = lifecycle_finalization.ok_or_else(|| {
        anyhow::anyhow!(
            "HTTP shutdown postconditions passed without an owned lifecycle finalization guard"
        )
    })?;
    crate::daemon_lifecycle::record_graceful_exit_after_lifetime_lock_close(
        lifecycle_finalization,
        "http_service_completed",
    )
    .map_err(|error| {
        tracing::error!(
            code = "MCP_DAEMON_LIFECYCLE_EXIT_WRITE_FAILED",
            source = "http_service_completed",
            pid = std::process::id(),
            error = %error,
            "failed to write daemon lifecycle graceful HTTP service completion"
        );
        error
    })
    .context("record daemon lifecycle graceful HTTP service completion")?;
    tracing::info!(
        code = "MCP_DAEMON_LIFECYCLE_EXIT_WRITE_OK",
        source = "http_service_completed",
        pid = std::process::id(),
        "daemon lifecycle graceful HTTP service completion written"
    );
    tracing::info!(
        code = "MCP_HTTP_PROCESS_EXIT_DECISION",
        source = "http_service_completed",
        pid = std::process::id(),
        exit_code = 0,
        "HTTP daemon process returning success after graceful shutdown"
    );
    Ok(code)
}

async fn bind_http_listener(addr: SocketAddr) -> anyhow::Result<TcpListener> {
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind HTTP MCP transport to {addr}"))?;
    tracing::info!(
        code = "MCP_HTTP_BIND_NORMAL",
        bind = %addr,
        "HTTP listener bound with normal bind path"
    );
    Ok(listener)
}

fn router(
    shutdown_cancel: &CancellationToken,
    bind_addr: SocketAddr,
    sse_state: SseState,
    service: SynapseService,
    active_http_sockets: ActiveHttpSockets,
) -> anyhow::Result<HttpRouterRuntime> {
    let auth = Arc::new(HttpAuth::load(bind_addr).context("load HTTP bearer token")?);
    tracing::info!(
        code = "MCP_HTTP_AUTH_CONFIGURED",
        source = auth.source_label(),
        "HTTP bearer token configured"
    );
    let health_service = Arc::new(service.clone());
    let drain_state = service.drain_state_handle();
    let session_registry = service.session_registry_handle();
    let terminated_sessions = service.terminated_sessions_handle();
    let session_lifecycle = service
        .session_lifecycle_state()
        .map_err(|error| anyhow::anyhow!("initialize session lifecycle state: {error:?}"))?;
    let (mcp_service, session_manager) = streamable_service(shutdown_cancel, service)
        .context("initialize HTTP MCP session state")?;
    let agent_events_db =
        session_store_db(&health_service).context("open storage for agent-event ingress")?;
    // #898: install the live-event sink, rebuild agent states from the
    // journal, and start the heartbeat/process-probe liveness sweep.
    let liveness_config = crate::server::agent_state::load_liveness_config()
        .map_err(|detail| anyhow::anyhow!("agent liveness configuration invalid: {detail}"))?;
    crate::server::agent_state::rebuild_from_journal(&agent_events_db)
        .context("rebuild agent state tracker from CF_AGENT_EVENTS")?;
    // Install process-global projections only after every fallible router
    // preflight has passed. Both sinks are non-owning/one-shot callbacks and no
    // fallible return remains after this point.
    crate::server::agent_events::install_session_registry_activity_sink(Arc::clone(
        &session_registry,
    ));
    crate::server::agent_state::install_event_bus(sse_state.event_bus());
    let agent_liveness_task = spawn_agent_liveness_sweep(
        Arc::clone(&agent_events_db),
        liveness_config,
        shutdown_cancel.child_token(),
    );
    // #948: start the AFK escalation delivery worker (Tier 0 on-PC toast +
    // operator-supplied Tier 1 webhook ladder). Installs the wake signal that
    // `agent_state::emit_transitions` pulses on each live attention transition.
    let escalation_worker = crate::server::escalation::spawn_worker(
        Arc::clone(&agent_events_db),
        shutdown_cancel.child_token(),
    );
    let session_request = session::SessionCleanupState::request_state(
        Arc::clone(&session_registry),
        terminated_sessions,
    );
    let session_cleanup =
        session::SessionCleanupState::new(Arc::clone(&session_manager), session_lifecycle.clone());
    let stale_cleanup_task = spawn_stale_session_input_cleanup(
        Arc::clone(&session_manager),
        session_lifecycle.clone(),
        shutdown_cancel.child_token(),
    );
    let state = HttpState {
        bind_addr,
        health_service,
        session_manager: Arc::clone(&session_manager),
        shutdown_cancel: shutdown_cancel.clone(),
        drain_state: drain_state.clone(),
        active_http_sockets,
        sse_state,
        agent_events_db,
    };
    let protected_routes = Router::new()
        .route("/health", get(health))
        .route("/shutdown", post(shutdown))
        .route("/events", get(events).post(publish_event))
        .route("/events/stats", get(event_stats))
        .route(
            "/agent-events",
            post(agent_events_ingest).layer(DefaultBodyLimit::max(
                crate::server::agent_event_ingress::MAX_AGENT_EVENT_INGRESS_BODY_BYTES,
            )),
        )
        .route("/agent-events/stats", get(agent_events_ingress_stats))
        .route(
            "/codex-app-server/request",
            post(codex_app_server_request).layer(DefaultBodyLimit::max(
                crate::server::codex_app_server_bridge::MAX_CODEX_APP_SERVER_REQUEST_BODY_BYTES,
            )),
        )
        .route(
            "/agent-transcripts/stats",
            get(agent_transcripts_ingest_stats),
        )
        .route(
            "/chrome-debugger/native/register",
            post(crate::chrome_debugger_bridge::http_register),
        )
        .route(
            "/chrome-debugger/native/message",
            // Command results: the framework's 2 MB default refused large ones, which
            // the extension treats as a lost daemon connection.
            post(crate::chrome_debugger_bridge::http_message).layer(DefaultBodyLimit::max(
                crate::chrome_debugger_bridge::MAX_NATIVE_MESSAGE_FROM_CHROME,
            )),
        )
        .route(
            "/chrome-debugger/native/next",
            get(crate::chrome_debugger_bridge::http_next),
        )
        .route(
            "/chrome-debugger/native/ws",
            get(crate::chrome_debugger_bridge::http_ws),
        )
        .route(
            "/chrome-debugger/native/maintenance-pause",
            post(crate::chrome_debugger_bridge::http_maintenance_pause),
        )
        .nest_service("/mcp", mcp_service)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            refuse_mcp_while_draining,
        ))
        .layer(middleware::from_fn_with_state(
            session_request,
            session::require_mcp_session,
        ))
        .layer(middleware::from_fn_with_state(
            session_cleanup,
            session::release_held_inputs_on_delete,
        ))
        .layer(middleware::from_fn_with_state(
            auth,
            auth::require_http_security,
        ))
        .layer(middleware::from_fn(record_mcp_transport_diagnostics));
    // Loopback-only companion routes: the tray overlay's status poll and recorder
    // toggle, plus the approval toast activation link.
    let local_routes = Router::new()
        .route("/tray/state.json", get(tray_state))
        .route(
            "/tray/timeline/pause",
            post(tray_timeline_pause).layer(DefaultBodyLimit::max(TRAY_BODY_LIMIT_BYTES)),
        )
        .route(
            "/tray/timeline/resume",
            post(tray_timeline_resume).layer(DefaultBodyLimit::max(TRAY_BODY_LIMIT_BYTES)),
        )
        .route("/approval/activate", get(approval_activate));
    let app = Router::new()
        .merge(local_routes)
        .merge(protected_routes)
        .with_state(state)
        .layer(middleware::map_response(force_connection_close));
    Ok(HttpRouterRuntime {
        app,
        session_manager,
        session_lifecycle,
        drain_state,
        background_tasks: vec![
            own_http_background_task("agent_liveness", agent_liveness_task),
            own_http_background_task("escalation_worker", escalation_worker),
            own_http_background_task("stale_session_cleanup", stale_cleanup_task),
        ],
    })
}

fn streamable_service(
    shutdown_cancel: &CancellationToken,
    service: SynapseService,
) -> anyhow::Result<(McpHttpService, Arc<LocalSessionManager>)> {
    let session_config = session::load_session_config().context("load HTTP session config")?;
    {
        let session_registry = service.session_registry_handle();
        let mut registry = session_registry.lock().map_err(|_poisoned| {
            anyhow::anyhow!("session registry lock poisoned during HTTP session setup")
        })?;
        registry.set_stale_after(session_config.keep_alive);
    }
    let session_store = Arc::new(SynapseMcpSessionStore::new(
        session_store_db(&service)?,
        session_config.keep_alive,
        service.session_registry_handle(),
    ));
    let mut config = StreamableHttpServerConfig::default()
        .with_cancellation_token(shutdown_cancel.child_token());
    config.session_store = Some(session_store);
    let mut session_manager = LocalSessionManager::default();
    session_manager.session_config = session_config;
    let session_manager = Arc::new(session_manager);
    let service = StreamableHttpService::new(
        move || Ok(service.clone()),
        Arc::clone(&session_manager),
        config,
    );
    Ok((service, session_manager))
}

fn spawn_stale_session_input_cleanup(
    session_manager: Arc<LocalSessionManager>,
    session_lifecycle: crate::server::session_lifecycle::SessionLifecycleState,
    shutdown_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = time::interval(STALE_SESSION_INPUT_CLEANUP_INTERVAL);
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown_cancel.cancelled() => {
                    tracing::debug!(
                        code = "MCP_HTTP_SESSION_INPUT_STALE_CLEANUP_STOPPED",
                        "stopping stale HTTP session held-input cleanup"
                    );
                    break;
                }
                _ = interval.tick() => {
                    cleanup_stale_session_resources_once(
                        &session_lifecycle,
                        &session_manager,
                    ).await;
                }
            }
        }
    })
}

/// #898 liveness sweep: periodically cross-checks heartbeat silence with the
/// process table so stuck and dead agents surface within one sweep interval.
fn spawn_agent_liveness_sweep(
    agent_events_db: Arc<Db>,
    config: crate::server::agent_state::LivenessConfig,
    shutdown_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = time::interval(Duration::from_millis(config.sweep_interval_ms));
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        tracing::info!(
            code = "AGENT_LIVENESS_SWEEP_STARTED",
            sweep_interval_ms = config.sweep_interval_ms,
            stuck_after_ms = config.stuck_after_ms,
            runaway_identical_calls = config.runaway_identical_calls,
            "agent liveness sweep running"
        );
        loop {
            tokio::select! {
                _ = shutdown_cancel.cancelled() => {
                    tracing::debug!(
                        code = "AGENT_LIVENESS_SWEEP_STOPPED",
                        "stopping agent liveness sweep"
                    );
                    break;
                }
                _ = interval.tick() => {
                    let db = Arc::clone(&agent_events_db);
                    // `block_in_place` keeps blocking Win32 probes off this
                    // reactor worker without creating a nested JoinHandle that
                    // an aborted outer sweep could detach. Tokio cannot cancel
                    // the in-place closure; the exact outer owner remains
                    // nonterminal until the probe returns and is retained by
                    // the shutdown supervisor on deadline.
                    let transition_count = tokio::task::block_in_place(move || {
                        crate::server::agent_state::liveness_sweep_once(
                            &db,
                            crate::server::session_registry::unix_time_ms_now(),
                        )
                    });
                    if transition_count > 0 {
                        tracing::info!(
                            code = "AGENT_LIVENESS_SWEEP_TRANSITIONS",
                            transition_count,
                            "liveness sweep emitted state transitions"
                        );
                    }
                }
            }
        }
    })
}

async fn cleanup_stale_session_resources_once(
    session_lifecycle: &crate::server::session_lifecycle::SessionLifecycleState,
    session_manager: &LocalSessionManager,
) {
    let active_sessions = active_http_session_ids(session_manager).await;
    session_lifecycle.cleanup_expired_lease_inputs_once().await;
    let stale_sessions = session_lifecycle.stale_session_candidates(&active_sessions);
    for (session_id, reason) in stale_sessions {
        match session_lifecycle
            .teardown_session(&session_id, reason)
            .await
        {
            Ok(report) => {
                tracing::info!(
                    code = "MCP_HTTP_SESSION_STALE_LIFECYCLE_CLEANUP",
                    session_id = %session_id,
                    reason,
                    active_session_count = active_sessions.len(),
                    report = ?report,
                    "readback=session_lifecycle edge=http_session_gone after_cleanup"
                );
            }
            Err(error) => {
                tracing::error!(
                    code = synapse_core::error_codes::TOOL_INTERNAL_ERROR,
                    session_id = %session_id,
                    reason,
                    active_session_count = active_sessions.len(),
                    detail = %error.message,
                    data = ?error.data,
                    "HTTP MCP stale-session lifecycle cleanup failed"
                );
            }
        }
    }
}

async fn active_http_session_ids(session_manager: &LocalSessionManager) -> BTreeSet<String> {
    let sessions: BTreeSet<String> = session_manager
        .sessions
        .read()
        .await
        .keys()
        .map(|session_id| session_id.as_ref().to_owned())
        .collect();
    emit_http_active_sessions(sessions.len());
    sessions
}

async fn close_active_mcp_sessions_for_shutdown(
    session_manager: &LocalSessionManager,
    reason: &'static str,
) -> McpSessionShutdownCloseReport {
    let (sessions_before, sessions) = {
        let mut guard = session_manager.sessions.write().await;
        let sessions_before = guard.len();
        let sessions = guard
            .drain()
            .map(|(session_id, handle)| (session_id.as_ref().to_owned(), handle))
            .collect::<Vec<_>>();
        (sessions_before, sessions)
    };
    emit_http_active_sessions(0);
    let close_attempted = sessions.len();
    let session_ids = sessions
        .iter()
        .map(|(session_id, _)| session_id.clone())
        .collect::<Vec<_>>();
    // A single wedged session must not suppress close attempts for every other
    // session. Start every independent close concurrently and give each one its
    // own deadline. rmcp's close only queues `SessionEvent::Close`; it does not
    // join the private session worker/service task. Consequently this report is
    // only a trigger/readback for the manager. The final accepted-socket,
    // server-task, and M3 Arc strong-count readbacks independently prove that no
    // per-session transport, service clone, or storage owner survived.
    let close_results = join_all(sessions.into_iter().map(|(session_id, handle)| async move {
        (
            session_id,
            time::timeout(MCP_SESSION_CLOSE_TIMEOUT, handle.close()).await,
        )
    }))
    .await;
    let mut close_succeeded = 0;
    let mut already_terminated = 0;
    let mut failures = Vec::new();
    for (session_id, result) in close_results {
        match result {
            Ok(Ok(())) => close_succeeded += 1,
            Ok(Err(SessionError::SessionServiceTerminated)) => already_terminated += 1,
            Ok(Err(error)) => failures.push(format!("{session_id}: close_failed: {error}")),
            Err(_elapsed) => failures.push(format!(
                "{session_id}: close_timeout_ms={}",
                MCP_SESSION_CLOSE_TIMEOUT.as_millis()
            )),
        }
    }
    // Read the session-manager Source of Truth independently after every
    // close attempt. `handle.close()` is a trigger result, not proof that no
    // live session remains registered.
    let session_ids_after = active_http_session_ids(session_manager)
        .await
        .into_iter()
        .collect::<Vec<_>>();
    McpSessionShutdownCloseReport {
        reason,
        sessions_before,
        close_attempted,
        close_succeeded,
        already_terminated,
        failure_count: failures.len(),
        session_ids,
        failures,
        sessions_after: session_ids_after.len(),
        session_ids_after,
    }
}

async fn cleanup_active_session_inputs_for_shutdown(
    session_lifecycle: &crate::server::session_lifecycle::SessionLifecycleState,
    session_manager: &LocalSessionManager,
    close_candidate_session_ids: &[String],
    reason: &'static str,
) -> DaemonShutdownInputCleanupReport {
    // Cancellation/unwind finalizers own durable profile/lease/audit cleanup.
    // Drain them before lifecycle teardown reads or deletes the same session
    // Sources of Truth.
    let (authority_finalizer_drain_readback, authority_finalizer_drain_error) =
        match session_lifecycle.drain_authority_finalizers().await {
            Ok(readback) => (Some(readback), None),
            Err(error) => (Some(error.readback.clone()), Some(error.to_string())),
        };
    let active_sessions = active_http_session_ids(session_manager).await;
    let (live_spawn_sessions, live_spawn_snapshot_error) =
        match session_lifecycle.live_spawned_session_ids_for_shutdown() {
            Ok(session_ids) => (session_ids, None),
            Err(error) => (BTreeSet::new(), Some(error)),
        };
    let live_spawn_snapshot_read_before = live_spawn_snapshot_error.is_none();
    let close_candidate_sessions = close_candidate_session_ids
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut input_owner_snapshot_errors = Vec::new();
    let input_owner_sessions_before = match session_lifecycle.input_owner_session_ids_for_shutdown()
    {
        Ok(session_ids) => session_ids
            .into_iter()
            .filter(|session_id| session_id != synapse_action::OPERATOR_LEASE_OWNER_SESSION_ID)
            .collect::<BTreeSet<_>>(),
        Err(error) => {
            input_owner_snapshot_errors.push(format!("before_cleanup: {error}"));
            BTreeSet::new()
        }
    };
    let input_owner_snapshot_read_before = input_owner_snapshot_errors.is_empty();
    let shutdown_sessions = shutdown_cleanup_session_ids(
        &active_sessions,
        &live_spawn_sessions,
        &close_candidate_sessions,
        &input_owner_sessions_before,
    );
    let shutdown_session_ids = shutdown_sessions.iter().cloned().collect::<Vec<_>>();
    // The bounded authority-finalizer drain above can deliberately return with
    // a retained cooperative owner. Never follow that bounded verdict with an
    // unbounded reacquisition of the same session gate or an unbounded emitter
    // acknowledgement. Start every independent cleanup so one retained owner
    // cannot suppress the remaining attempts, and give each exact operation its
    // own terminal deadline.
    let cleanup_results = join_all(shutdown_sessions.iter().map(|session_id| {
        await_daemon_session_input_cleanup(
            session_id,
            reason,
            session_lifecycle.release_session_inputs_for_daemon_shutdown(session_id, reason),
        )
    }))
    .await;
    let mut session_cleanup_timeouts = Vec::new();
    let session_reports = cleanup_results
        .into_iter()
        .map(|(report, timed_out)| {
            if timed_out {
                session_cleanup_timeouts.push(report.session_id.clone());
            }
            report
        })
        .collect::<Vec<_>>();
    let mut orphan_lease_owner_cleanup = None;
    let mut final_lease = synapse_action::lease::status();
    if let Some(owner_session_id) = final_lease.owner_session_id.clone()
        && owner_session_id != synapse_action::OPERATOR_LEASE_OWNER_SESSION_ID
        && !shutdown_sessions.contains(&owner_session_id)
    {
        let (report, timed_out) = await_daemon_session_input_cleanup(
            &owner_session_id,
            reason,
            session_lifecycle.release_session_inputs_for_daemon_shutdown(&owner_session_id, reason),
        )
        .await;
        if timed_out {
            session_cleanup_timeouts.push(owner_session_id);
        }
        orphan_lease_owner_cleanup = Some(report);
        final_lease = synapse_action::lease::status();
    }
    let final_lease_is_operator = final_lease.owner_session_id.as_deref()
        == Some(synapse_action::OPERATOR_LEASE_OWNER_SESSION_ID);
    let lease_still_held_after_cleanup = final_lease.held && !final_lease_is_operator;
    let input_owner_sessions_after = match session_lifecycle.input_owner_session_ids_for_shutdown()
    {
        Ok(session_ids) => session_ids
            .into_iter()
            .filter(|session_id| session_id != synapse_action::OPERATOR_LEASE_OWNER_SESSION_ID)
            .collect::<BTreeSet<_>>(),
        Err(error) => {
            input_owner_snapshot_errors.push(format!("after_cleanup: {error}"));
            BTreeSet::new()
        }
    };
    let input_owner_snapshot_read_after = !input_owner_snapshot_errors
        .iter()
        .any(|error| error.starts_with("after_cleanup:"));
    let mut failure_count = session_reports
        .iter()
        .filter(|report| report.failed)
        .count();
    if orphan_lease_owner_cleanup
        .as_ref()
        .is_some_and(|report| report.failed)
    {
        failure_count += 1;
    }
    if lease_still_held_after_cleanup {
        failure_count += 1;
    }
    failure_count += input_owner_snapshot_errors.len();
    failure_count += input_owner_sessions_after.len();
    failure_count += usize::from(authority_finalizer_drain_error.is_some());
    failure_count += usize::from(live_spawn_snapshot_error.is_some());
    DaemonShutdownInputCleanupReport {
        reason,
        authority_finalizer_drain_readback,
        authority_finalizer_drain_error,
        active_sessions_before: active_sessions.len(),
        live_spawn_snapshot_read_before,
        live_spawn_snapshot_error,
        live_spawn_sessions_before: live_spawn_sessions.len(),
        close_candidate_sessions_before: close_candidate_sessions.len(),
        input_owner_snapshot_read_before,
        input_owner_session_ids_before: input_owner_sessions_before.into_iter().collect(),
        shutdown_sessions_before: shutdown_sessions.len(),
        shutdown_session_ids,
        cleaned_sessions: session_reports.len(),
        session_cleanup_timeout_ms: u64::try_from(DAEMON_SESSION_INPUT_CLEANUP_TIMEOUT.as_millis())
            .unwrap_or(u64::MAX),
        session_cleanup_timeouts,
        orphan_lease_owner_cleanup,
        final_lease_held: final_lease.held,
        final_lease_owner_session_id: final_lease.owner_session_id,
        final_lease_is_operator,
        lease_still_held_after_cleanup,
        input_owner_snapshot_read_after,
        input_owner_session_ids_after: input_owner_sessions_after.into_iter().collect(),
        input_owner_snapshot_errors,
        failure_count,
        session_reports,
    }
}

async fn await_daemon_session_input_cleanup<F>(
    session_id: &str,
    reason: &str,
    cleanup: F,
) -> (
    crate::server::session_lifecycle::SessionShutdownInputCleanupReport,
    bool,
)
where
    F: std::future::Future<
            Output = crate::server::session_lifecycle::SessionShutdownInputCleanupReport,
        >,
{
    match time::timeout(DAEMON_SESSION_INPUT_CLEANUP_TIMEOUT, cleanup).await {
        Ok(report) => (report, false),
        Err(_elapsed) => (
            crate::server::session_lifecycle::SessionShutdownInputCleanupReport {
                session_id: session_id.to_owned(),
                reason: reason.to_owned(),
                failed: true,
                error_message: Some(format!(
                    "daemon-shutdown session authority/input cleanup exceeded its {} ms terminal deadline; authority or emitter completion remains unproven",
                    DAEMON_SESSION_INPUT_CLEANUP_TIMEOUT.as_millis()
                )),
                ..Default::default()
            },
            true,
        ),
    }
}

fn shutdown_cleanup_session_ids(
    active_sessions: &BTreeSet<String>,
    live_spawn_sessions: &BTreeSet<String>,
    close_candidate_sessions: &BTreeSet<String>,
    input_owner_sessions: &BTreeSet<String>,
) -> BTreeSet<String> {
    active_sessions
        .iter()
        .cloned()
        .chain(live_spawn_sessions.iter().cloned())
        .chain(close_candidate_sessions.iter().cloned())
        .chain(input_owner_sessions.iter().cloned())
        .collect()
}

fn session_store_db(service: &SynapseService) -> anyhow::Result<Arc<Db>> {
    let m3_handle = service.m3_state_handle();
    let mut state = m3_handle.lock().map_err(|_poisoned| {
        anyhow::anyhow!("m3 service state lock poisoned during session-store setup")
    })?;
    state
        .ensure_storage()
        .context("open storage for HTTP MCP session store")
}

#[derive(Clone)]
struct SynapseMcpSessionStore {
    db: Arc<Db>,
    ttl: Option<Duration>,
    session_registry: crate::server::session_registry::SharedSessionRegistry,
}

impl SynapseMcpSessionStore {
    fn new(
        db: Arc<Db>,
        ttl: Option<Duration>,
        session_registry: crate::server::session_registry::SharedSessionRegistry,
    ) -> Self {
        Self {
            db,
            ttl,
            session_registry,
        }
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct PersistedMcpSessionState {
    stored_at_unix_ms: u64,
    state: SessionState,
}

#[async_trait::async_trait]
impl SessionStore for SynapseMcpSessionStore {
    async fn load(&self, session_id: &str) -> Result<Option<SessionState>, SessionStoreError> {
        let key = mcp_session_store_key(session_id);
        let rows = self
            .db
            .scan_cf_prefix(cf::CF_KV, &key)
            .map_err(session_store_error)?;
        let Some((_key, value)) = rows.into_iter().find(|(row_key, _value)| row_key == &key) else {
            return Ok(None);
        };
        let now_ms = unix_time_ms()?;
        let persisted = match synapse_storage::decode_json::<PersistedMcpSessionState>(&value) {
            Ok(persisted) => persisted,
            Err(wrapper_error) => {
                if synapse_storage::decode_json::<SessionState>(&value).is_ok() {
                    self.db
                        .delete_batch(cf::CF_KV, [key])
                        .map_err(session_store_error)?;
                    delete_session_continuity_rows(&self.db, session_id)?;
                    tracing::warn!(
                        code = "MCP_HTTP_SESSION_STORE_LEGACY_STALE_DELETE",
                        session_id,
                        detail = %wrapper_error,
                        "deleted legacy MCP HTTP session state without persistent TTL metadata"
                    );
                    return Ok(None);
                }
                tracing::error!(
                    code = "MCP_HTTP_SESSION_STORE_DECODE_FAILED",
                    session_id,
                    detail = %wrapper_error,
                    "failed to decode persisted MCP HTTP session state"
                );
                return Err(session_store_error(wrapper_error));
            }
        };
        if session_store_expired(persisted.stored_at_unix_ms, now_ms, self.ttl) {
            self.db
                .delete_batch(cf::CF_KV, [key])
                .map_err(session_store_error)?;
            delete_session_continuity_rows(&self.db, session_id)?;
            tracing::warn!(
                code = "MCP_HTTP_SESSION_STORE_EXPIRED",
                session_id,
                stored_at_unix_ms = persisted.stored_at_unix_ms,
                now_unix_ms = now_ms,
                ttl_ms = self.ttl.map(duration_millis_u64),
                "deleted expired MCP HTTP session state from CF_KV"
            );
            return Ok(None);
        }
        tracing::info!(
            code = "MCP_HTTP_SESSION_STORE_LOAD",
            session_id,
            stored_at_unix_ms = persisted.stored_at_unix_ms,
            "loaded MCP HTTP session state from CF_KV"
        );
        let newly_visible = record_registry_initialized(
            &self.session_registry,
            session_id,
            &persisted.state,
            persisted.stored_at_unix_ms,
        )
        .map_err(session_store_error)?;
        if newly_visible {
            journal_session_live_event(&self.db, session_id, &persisted.state, "session_restored")
                .map_err(session_store_error)?;
        }
        Ok(Some(persisted.state))
    }

    async fn store(&self, session_id: &str, state: &SessionState) -> Result<(), SessionStoreError> {
        let key = mcp_session_store_key(session_id);
        let stored_at_unix_ms = unix_time_ms()?;
        let persisted = PersistedMcpSessionState {
            stored_at_unix_ms,
            state: state.clone(),
        };
        let encoded = synapse_storage::encode_json(&persisted).map_err(session_store_error)?;
        self.db
            .put_batch_pressure_bypass(cf::CF_KV, [(key, encoded)])
            .map_err(session_store_error)?;
        tracing::info!(
            code = "MCP_HTTP_SESSION_STORE_WRITE",
            session_id,
            stored_at_unix_ms,
            ttl_ms = self.ttl.map(duration_millis_u64),
            "persisted MCP HTTP session state to CF_KV"
        );
        let newly_visible = record_registry_initialized(
            &self.session_registry,
            session_id,
            state,
            stored_at_unix_ms,
        )
        .map_err(session_store_error)?;
        if newly_visible {
            journal_session_live_event(&self.db, session_id, state, "session_initialized")
                .map_err(session_store_error)?;
        }
        Ok(())
    }

    async fn delete(&self, session_id: &str) -> Result<(), SessionStoreError> {
        let key = mcp_session_store_key(session_id);
        self.db
            .delete_batch(cf::CF_KV, [key])
            .map_err(session_store_error)?;
        delete_session_continuity_rows(&self.db, session_id)?;
        tracing::info!(
            code = "MCP_HTTP_SESSION_STORE_DELETE",
            session_id,
            "deleted MCP HTTP session state from CF_KV"
        );
        let transitioned = record_registry_closed(&self.session_registry, session_id)
            .map_err(session_store_error)?;
        if transitioned {
            journal_session_exited_event(&self.db, session_id, "http_session_store_deleted")
                .map_err(session_store_error)?;
        }
        Ok(())
    }
}

fn record_registry_initialized(
    session_registry: &crate::server::session_registry::SharedSessionRegistry,
    session_id: &str,
    state: &SessionState,
    now_unix_ms: u64,
) -> Result<bool, synapse_storage::StorageError> {
    let mut registry =
        session_registry
            .lock()
            .map_err(|_error| synapse_storage::StorageError::WriteFailed {
                cf_name: cf::CF_KV.to_owned(),
                detail: "session registry lock poisoned during session store".to_owned(),
            })?;
    Ok(registry.record_initialized(session_id, state, "http", now_unix_ms))
}

fn record_registry_closed(
    session_registry: &crate::server::session_registry::SharedSessionRegistry,
    session_id: &str,
) -> Result<bool, synapse_storage::StorageError> {
    let mut registry =
        session_registry
            .lock()
            .map_err(|_error| synapse_storage::StorageError::WriteFailed {
                cf_name: cf::CF_KV.to_owned(),
                detail: "session registry lock poisoned during session delete".to_owned(),
            })?;
    Ok(registry.record_closed(
        session_id,
        crate::server::session_registry::unix_time_ms_now(),
    ))
}

/// Journals a `state_changed → live` agent event for a session that just
/// became visible through the HTTP session store (#897).
fn journal_session_live_event(
    db: &Db,
    session_id: &str,
    state: &SessionState,
    reason_code: &str,
) -> Result<(), synapse_storage::StorageError> {
    use crate::server::{agent_events, session_registry};
    let client_name = state.initialize_params.client_info.name.clone();
    let agent_kind = session_registry::infer_agent_kind(&client_name);
    let mut record = synapse_core::AgentEventRecord::new(
        agent_events::unix_time_ns_now(),
        synapse_core::AgentEventKind::StateChanged,
    );
    record.session_id = Some(session_id.to_owned());
    record.reason_code = Some(reason_code.to_owned());
    record.state_to = Some("live".to_owned());
    record.attributes.operation_name = Some(synapse_core::GenAiOperationName::InvokeAgent);
    record.attributes.conversation_id = Some(session_id.to_owned());
    record.attributes.agent_name = Some(client_name);
    record.attributes.provider_name = agent_events::provider_for_agent_kind(&agent_kind);
    agent_events::record_agent_event(db, &record).map(|_readback| ())
}

/// Journals a terminal `exited` agent event (durable flush) for a session
/// the HTTP session store just deleted (#897). The outcome of the agent's
/// work is unknown at this layer, so the end state is `indeterminate`.
fn journal_session_exited_event(
    db: &Db,
    session_id: &str,
    reason_code: &str,
) -> Result<(), synapse_storage::StorageError> {
    use crate::server::agent_events;
    let mut record = synapse_core::AgentEventRecord::new(
        agent_events::unix_time_ns_now(),
        synapse_core::AgentEventKind::Exited,
    );
    record.session_id = Some(session_id.to_owned());
    record.reason_code = Some(reason_code.to_owned());
    record.end_state = Some(synapse_core::AgentEndState::Indeterminate);
    record.attributes.conversation_id = Some(session_id.to_owned());
    agent_events::record_agent_event_durable(db, &record).map(|_readback| ())
}

fn mcp_session_store_key(session_id: &str) -> Vec<u8> {
    crate::server::session_lifecycle::mcp_session_store_key(session_id)
}

fn delete_session_continuity_rows(db: &Db, session_id: &str) -> Result<(), SessionStoreError> {
    let readback =
        crate::server::session_continuity::delete_persisted_session_continuity_rows_from_db(
            db, session_id,
        )
        .map_err(|error| -> SessionStoreError { Box::new(io::Error::other(error)) })?;
    tracing::info!(
        code = "MCP_HTTP_SESSION_CONTINUITY_DELETE",
        session_id,
        readback = ?readback,
        "readback=CF_SESSIONS after=http_session_store_deleted_continuity"
    );
    Ok(())
}

fn session_store_error(error: synapse_storage::StorageError) -> SessionStoreError {
    Box::new(error)
}

fn unix_time_ms() -> Result<u64, SessionStoreError> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| -> SessionStoreError { Box::new(error) })?;
    Ok(duration_millis_u64(elapsed))
}

fn duration_millis_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn session_store_expired(stored_at_unix_ms: u64, now_unix_ms: u64, ttl: Option<Duration>) -> bool {
    let Some(ttl) = ttl else {
        return false;
    };
    now_unix_ms.saturating_sub(stored_at_unix_ms) > duration_millis_u64(ttl)
}

fn http_service(
    shutdown_cancel: CancellationToken,
    connection_closed_cancel: CancellationToken,
    sse_state: SseState,
    m2_config: &M2ServiceConfig,
    m3_config: M3ServiceConfig,
    m4_config: M4ServiceConfig,
) -> io::Result<SynapseService> {
    SynapseService::try_with_m2_shutdown_reason_and_sse_state_and_m3_config(
        shutdown_cancel,
        "http",
        connection_closed_cancel,
        sse_state,
        m2_config,
        m3_config,
        m4_config,
    )
    .map_err(|error| io::Error::other(format!("{error:#}")))
}

#[derive(Serialize)]
struct TrayStateResponse {
    schema_version: u32,
    generated_at_unix_ms: u64,
    bind_addr: String,
    token_policy: &'static str,
    source_of_truth: &'static str,
    timings: TrayStateTimings,
    sessions: TrayPanel,
    lease: TrayPanel,
    timeline: TrayPanel,
    approvals: TrayPanel,
    demo_recording: TrayPanel,
}

#[derive(Serialize)]
struct TrayStateTimings {
    source_of_truth: &'static str,
    total_elapsed_ms: u64,
    segments: Vec<TrayStateTiming>,
}

#[derive(Serialize)]
struct TrayStateTiming {
    segment: &'static str,
    elapsed_ms: u64,
}

#[derive(Serialize)]
struct TrayPanel {
    status: &'static str,
    source: &'static str,
    data: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl TrayPanel {
    fn ok(source: &'static str, data: impl Serialize) -> Self {
        Self {
            status: "ok",
            source,
            data: serde_json::to_value(data).unwrap_or_else(|error| {
                serde_json::json!({
                    "serialization_error": error.to_string(),
                })
            }),
            error: None,
        }
    }

    fn error(source: &'static str, error: impl ToString) -> Self {
        Self {
            status: "error",
            source,
            data: serde_json::json!({}),
            error: Some(error.to_string()),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrayTimelinePauseRequest {
    #[serde(default)]
    duration_ms: Option<u64>,
}

#[derive(Serialize)]
struct TrayTimelineControlResponse<T>
where
    T: Serialize,
{
    ok: bool,
    trigger: &'static str,
    source_of_truth: &'static str,
    readback: T,
}

#[derive(Serialize)]
struct TrayApprovalSurface {
    tool: &'static str,
    available: bool,
    rows: Vec<crate::m3::approvals::ApprovalQueueItem>,
}

async fn tray_state(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_local_request(&state, &headers) {
        return with_local_security_headers(response);
    }
    let state_started = Instant::now();
    let mut timing_segments = Vec::new();
    let sessions = tray_timed_state_segment(&mut timing_segments, "sessions", || {
        match state.health_service.session_list_impl(false) {
            Ok(sessions) => TrayPanel::ok(
                "session_list primary agent feed + acknowledged escalation suppression",
                tray_primary_session_list_data(
                    &sessions,
                    state.health_service.acked_open_attention_anchors_snapshot(),
                ),
            ),
            Err(error) => TrayPanel::error("session_list", format!("{error:?}")),
        }
    });
    let lease = tray_timed_state_segment(&mut timing_segments, "lease", || {
        TrayPanel::ok("control_lease_status", synapse_action::lease::status())
    });
    let timeline = tray_timed_state_segment(&mut timing_segments, "timeline", || {
        match state.health_service.timeline_stats_snapshot() {
            Ok(snapshot) => TrayPanel::ok("timeline_stats", snapshot),
            Err(error) => TrayPanel::error("timeline_stats", format!("{error:?}")),
        }
    });
    let approvals = tray_timed_state_segment(&mut timing_segments, "approvals", || {
        match state.health_service.approval_queue_snapshot(None) {
            Ok(rows) => TrayPanel::ok(
                "approval_list",
                TrayApprovalSurface {
                    tool: "approval_list",
                    available: true,
                    rows,
                },
            ),
            Err(error) => TrayPanel::error("approval_list", format!("{error:?}")),
        }
    });
    let demo_recording = tray_timed_state_segment(&mut timing_segments, "demo_recording", || {
        match state.health_service.demo_record_status_snapshot() {
            Ok(snapshot) => TrayPanel::ok("demo_record_status", snapshot),
            Err(error) => TrayPanel::error("demo_record_status", format!("{error:?}")),
        }
    });
    let timings = TrayStateTimings {
        source_of_truth: "daemon Instant wall-clock around tray_state segments",
        total_elapsed_ms: tray_elapsed_ms(state_started.elapsed()),
        segments: timing_segments,
    };
    let response = TrayStateResponse {
        schema_version: 1,
        generated_at_unix_ms: unix_time_ms_lossy(),
        bind_addr: state.bind_addr.to_string(),
        token_policy: "tray responses never include bearer tokens",
        source_of_truth: "live daemon snapshot methods shared with the MCP tools",
        timings,
        sessions,
        lease,
        timeline,
        approvals,
        demo_recording,
    };
    with_local_security_headers(Json(response).into_response())
}

fn tray_timed_state_segment<T>(
    timings: &mut Vec<TrayStateTiming>,
    segment: &'static str,
    action: impl FnOnce() -> T,
) -> T {
    let started = Instant::now();
    let result = action();
    tray_push_state_timing(timings, segment, started);
    result
}

fn tray_push_state_timing(
    timings: &mut Vec<TrayStateTiming>,
    segment: &'static str,
    started: Instant,
) {
    timings.push(TrayStateTiming {
        segment,
        elapsed_ms: tray_elapsed_ms(started.elapsed()),
    });
}

fn tray_elapsed_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

async fn tray_timeline_pause(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Json(request): Json<TrayTimelinePauseRequest>,
) -> Response {
    if let Err(response) = require_local_request(&state, &headers) {
        return with_local_security_headers(response);
    }
    let params = crate::m3::timeline_control::TimelinePauseParams {
        duration_ms: request.duration_ms,
    };
    match state.health_service.tray_timeline_pause(params) {
        Ok(readback) => with_local_security_headers(
            Json(TrayTimelineControlResponse {
                ok: true,
                trigger: "tray.timeline_pause",
                source_of_truth: "CF_KV timeline recorder control row + live recorder gate",
                readback,
            })
            .into_response(),
        ),
        Err(error) => with_local_security_headers(tray_error_response(
            StatusCode::BAD_REQUEST,
            &tray_error_code(&error),
            &error.message,
            error.data,
        )),
    }
}

async fn tray_timeline_resume(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_local_request(&state, &headers) {
        return with_local_security_headers(response);
    }
    match state
        .health_service
        .tray_timeline_resume(crate::m3::timeline_control::TimelineResumeParams::default())
    {
        Ok(readback) => with_local_security_headers(
            Json(TrayTimelineControlResponse {
                ok: true,
                trigger: "tray.timeline_resume",
                source_of_truth: "CF_KV timeline recorder control row + live recorder gate",
                readback,
            })
            .into_response(),
        ),
        Err(error) => with_local_security_headers(tray_error_response(
            StatusCode::BAD_REQUEST,
            &tray_error_code(&error),
            &error.message,
            error.data,
        )),
    }
}

fn tray_error_response(
    status: StatusCode,
    code: &str,
    message: &str,
    data: Option<serde_json::Value>,
) -> Response {
    (
        status,
        Json(serde_json::json!({
            "ok": false,
            "code": code,
            "message": message,
            "data": data,
        })),
    )
        .into_response()
}

fn tray_error_code(error: &rmcp::ErrorData) -> String {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{:?}", error.code))
}

async fn approval_activate(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Query(params): Query<crate::m3::approvals::ApprovalActivationParams>,
) -> Response {
    if let Err(response) = require_local_request(&state, &headers) {
        return with_local_security_headers(response);
    }
    if params.bind != state.bind_addr.to_string() {
        return with_local_security_headers(
            (StatusCode::BAD_REQUEST, "APPROVAL_ACTIVATION_BIND_MISMATCH").into_response(),
        );
    }
    match state
        .health_service
        .approval_decide_from_activation(&params, "approval_protocol")
    {
        Ok(response) => {
            with_local_security_headers(Html(approval_activation_html(&response)).into_response())
        }
        Err(error) => with_local_security_headers(
            (
                StatusCode::BAD_REQUEST,
                format!("APPROVAL_ACTIVATION_FAILED: {}", error.message),
            )
                .into_response(),
        ),
    }
}

fn approval_activation_html(
    response: &crate::m3::approvals::ApprovalActivationDecisionResponse,
) -> String {
    let status = response.decision.after_status.as_str();
    format!(
        concat!(
            "<!doctype html><html><head><meta charset=\"utf-8\">",
            "<title>Synapse Approval</title>",
            "</head><body><h1>Synapse Approval</h1>",
            "<p>Approval <strong>{approval_id}</strong> is now <strong>{status}</strong>.</p>",
            "<p>Activation <code>{activation_id}</code> consumed.</p>",
            "</body></html>"
        ),
        approval_id = escape_html(&response.decision.approval_id),
        status = escape_html(status),
        activation_id = escape_html(&response.activation_id),
    )
}

fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn with_local_security_headers(mut response: Response) -> Response {
    const LOCAL_CSP: &str =
        "default-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(LOCAL_CSP),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static(
            "camera=(), microphone=(), geolocation=(), payment=(), usb=(), serial=(), clipboard-read=(), clipboard-write=()",
        ),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(header::EXPIRES, HeaderValue::from_static("0"));
    response
}

fn tray_primary_session_list_data(
    sessions: impl Serialize,
    acked_attention_anchors: Result<BTreeSet<String>, rmcp::ErrorData>,
) -> serde_json::Value {
    let mut data = serde_json::to_value(sessions).unwrap_or_else(|error| {
        serde_json::json!({
            "serialization_error": error.to_string(),
        })
    });
    let Some(object) = data.as_object_mut() else {
        return data;
    };
    let Some(unbound_value) = object.remove("unbound_agent_states") else {
        return data;
    };
    let Some(unbound_rows) = unbound_value.as_array() else {
        object.insert("unbound_agent_states".to_owned(), unbound_value);
        return data;
    };
    let existing_terminal_rows = object
        .remove("terminal_unbound_agent_states")
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();

    let mut primary_rows = Vec::new();
    let mut acknowledged_rows = Vec::new();
    let mut terminal_rows = existing_terminal_rows;
    let (acked_anchors, acked_anchor_error) = match acked_attention_anchors {
        Ok(anchors) => (anchors, None),
        Err(error) => (BTreeSet::new(), Some(error.message.to_string())),
    };
    for row in unbound_rows.iter().cloned() {
        if tray_agent_row_is_terminal(&row) {
            terminal_rows.push(row);
        } else if tray_agent_row_is_acknowledged_attention(&row, &acked_anchors) {
            acknowledged_rows.push(tray_mark_acknowledged_attention(row));
        } else {
            primary_rows.push(row);
        }
    }
    let primary_count = primary_rows.len();
    let acknowledged_count = acknowledged_rows.len();
    let terminal_count = terminal_rows.len();

    object.insert(
        "unbound_agent_states".to_owned(),
        serde_json::Value::Array(primary_rows),
    );
    object.insert(
        "acknowledged_unbound_agent_states".to_owned(),
        serde_json::Value::Array(acknowledged_rows),
    );
    object.insert(
        "terminal_unbound_agent_states".to_owned(),
        serde_json::Value::Array(terminal_rows),
    );
    object.insert(
        "tray_unbound_agent_filter".to_owned(),
        serde_json::json!({
            "source_of_truth": "session_list unbound_agent_states/terminal_unbound_agent_states + CF_KV escalation/v1/item acknowledged-open anchors split for tray attention feed",
            "primary_unbound_agent_count": primary_count,
            "acknowledged_unbound_agent_count": acknowledged_count,
            "terminal_unbound_agent_count": terminal_count,
            "terminal_states": ["dead", "done", "exited", "closed"],
            "terminal_attention_classes": ["terminal_setup_failure", "terminal_runtime_failure"],
            "acknowledged_attention_statuses": ["acked"],
            "acknowledged_attention_anchor_count": acked_anchors.len(),
            "acknowledged_attention_read_error": acked_anchor_error,
            "reason": "terminal unbound history is diagnostic history, not actionable attention",
        }),
    );
    data
}

fn tray_agent_row_is_terminal(row: &serde_json::Value) -> bool {
    if let Some(attention_class) = row
        .get("attention_class")
        .and_then(serde_json::Value::as_str)
    {
        return matches!(
            attention_class,
            "terminal_setup_failure" | "terminal_runtime_failure"
        );
    }
    row.get("state")
        .and_then(serde_json::Value::as_str)
        .map(|state| matches!(state, "dead" | "done" | "exited" | "closed"))
        .unwrap_or(false)
}

fn tray_agent_row_is_acknowledged_attention(
    row: &serde_json::Value,
    acked_anchors: &BTreeSet<String>,
) -> bool {
    let Some(state) = row.get("state").and_then(serde_json::Value::as_str) else {
        return false;
    };
    if !matches!(
        state,
        "stuck" | "needs_input" | "awaiting_approval" | "ready_for_review"
    ) {
        return false;
    }
    tray_agent_row_anchor(row).is_some_and(|anchor| acked_anchors.contains(anchor))
}

fn tray_agent_row_anchor(row: &serde_json::Value) -> Option<&str> {
    row.get("anchor")
        .and_then(serde_json::Value::as_str)
        .or_else(|| row.get("spawn_id").and_then(serde_json::Value::as_str))
        .or_else(|| row.get("session_id").and_then(serde_json::Value::as_str))
}

fn tray_mark_acknowledged_attention(mut row: serde_json::Value) -> serde_json::Value {
    if let Some(object) = row.as_object_mut() {
        object.insert(
            "tray_attention_suppressed".to_owned(),
            serde_json::json!({
                "reason": "acknowledged_escalation",
                "source_of_truth": "CF_KV escalation/v1/item status=acked",
            }),
        );
    }
    row
}

/// The tray/approval routes' ONLY access control, by deliberate policy.
///
/// POLICY (binding — see STATE/DECISION_LOG.md, issues #892/#913): these
/// local routes must NEVER be locked behind an access token, login, cookie session,
/// or CSRF gate. Synapse is single-user on the operator's own machine; the OS
/// login is the trust boundary and an app-layer credential is pure friction that
/// has been removed twice. This guard is transport hardening, NOT authentication:
/// it requires a loopback bind and a loopback `Host` header (blocking DNS-rebind /
/// cross-origin reach) and nothing else. Do not add `Authorization`/cookie/token
/// checks to any `/tray/*` or `/approval/*` route.
fn require_local_request(state: &HttpState, headers: &HeaderMap) -> Result<(), Response> {
    if !state.bind_addr.ip().is_loopback() {
        return Err((StatusCode::FORBIDDEN, "LOCAL_LOOPBACK_BIND_REQUIRED").into_response());
    }
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return Err((StatusCode::FORBIDDEN, "LOCAL_HOST_REQUIRED").into_response());
    };
    if local_host_allowed(host) {
        Ok(())
    } else {
        Err((StatusCode::FORBIDDEN, "LOCAL_HOST_REFUSED").into_response())
    }
}

fn local_host_allowed(raw: &str) -> bool {
    let raw = raw.trim();
    let host = if let Some(rest) = raw.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        raw.split(':').next().unwrap_or(raw)
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn unix_time_ms_lossy() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

async fn record_mcp_transport_diagnostics(
    request: Request<Body>,
    next: middleware::Next,
) -> Response {
    let path = request.uri().path().to_owned();
    if !path.starts_with("/mcp") {
        return next.run(request).await;
    }

    let method = request.method().to_string();
    let request_id = record_http_mcp_request_started(&method, &path);
    let started = Instant::now();
    let response = next.run(request).await;
    record_http_mcp_request_completed(
        request_id,
        &method,
        &path,
        response.status(),
        started.elapsed(),
    );
    response
}

async fn health(State(state): State<HttpState>) -> Json<Health> {
    tracing::info!(
        code = "MCP_HTTP_HEALTH",
        "tool.invocation kind=health transport=http"
    );
    let active_sessions = state.session_manager.sessions.read().await.len();
    emit_http_active_sessions(active_sessions);
    Json(
        state
            .health_service
            .health_payload_with_http_sessions(Some(active_sessions)),
    )
}

async fn shutdown(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    let active_sessions = state.session_manager.sessions.read().await.len();
    emit_http_active_sessions(active_sessions);
    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("<missing>");
    let drain = state.drain_state.mark_draining("http_shutdown");
    let shutdown_on_drop = state
        .active_http_sockets
        .begin_shutdown_on_drop("http_shutdown");
    tracing::warn!(
        code = "MCP_HTTP_SHUTDOWN_DRAIN_STARTED",
        pid = std::process::id(),
        active_sessions,
        user_agent,
        drain = ?drain,
        shutdown_on_drop = ?shutdown_on_drop,
        delay_ms = DRAIN_RESPONSE_GRACE_TIMEOUT.as_millis(),
        "HTTP shutdown request accepted and daemon drain state marked before cancellation"
    );
    let shutdown_cancel = state.shutdown_cancel.clone();
    tokio::spawn(async move {
        time::sleep(DRAIN_RESPONSE_GRACE_TIMEOUT).await;
        shutdown_cancel.cancel();
    });
    tracing::warn!(
        code = "MCP_HTTP_SHUTDOWN_REQUESTED",
        pid = std::process::id(),
        active_sessions,
        user_agent,
        "authenticated HTTP daemon shutdown requested"
    );
    tracing::info!(
        code = "MCP_SHUTDOWN_GRACEFUL",
        source = "http_shutdown",
        pid = std::process::id(),
        delay_ms = DRAIN_RESPONSE_GRACE_TIMEOUT.as_millis(),
        "HTTP shutdown endpoint scheduled daemon shutdown after drain grace"
    );
    (
        StatusCode::ACCEPTED,
        [(header::CONNECTION, HeaderValue::from_static("close"))],
        Json(serde_json::json!({
            "ok": true,
            "pid": std::process::id(),
            "shutdown": "requested",
            "drain": drain,
            "active_sessions_before_shutdown": active_sessions,
            "session_close": "scheduled_by_daemon_supervisor",
        })),
    )
        .into_response()
}

async fn force_connection_close(mut response: Response) -> Response {
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

async fn refuse_mcp_while_draining(
    State(state): State<HttpState>,
    request: Request<Body>,
    next: middleware::Next,
) -> Response {
    let path = request.uri().path().to_owned();
    if !path.starts_with("/mcp") {
        return next.run(request).await;
    }
    let drain_snapshot = state.drain_state.snapshot();
    if !drain_snapshot.draining && !state.shutdown_cancel.is_cancelled() {
        return next.run(request).await;
    }
    let snapshot = if drain_snapshot.draining {
        drain_snapshot
    } else {
        state.drain_state.mark_draining("shutdown_token")
    };
    tracing::warn!(
        code = synapse_core::error_codes::DAEMON_RESTARTING,
        path = %path,
        method = %request.method(),
        drain = ?snapshot,
        "HTTP MCP request refused because daemon is draining for restart"
    );
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "code": synapse_core::error_codes::DAEMON_RESTARTING,
            "retryable": true,
            "path": path,
            "drain": snapshot,
            "message": "daemon is restarting; initialize a new MCP session after the replacement daemon is healthy"
        })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

async fn events(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Query(query): Query<sse::EventsQuery>,
) -> Response {
    state.sse_state.open(&headers, query)
}

async fn publish_event(
    State(state): State<HttpState>,
    Json(request): Json<sse::PublishRequest>,
) -> Response {
    state.sse_state.publish(request)
}

async fn event_stats(
    State(state): State<HttpState>,
    Query(query): Query<sse::StatsQuery>,
) -> Response {
    state.sse_state.stats(&query)
}

/// Push-telemetry ingress (#899): spawned agents POST their native hook /
/// notify payloads here; the daemon normalizes them into `CF_AGENT_EVENTS`
/// rows. Authentication is enforced by the surrounding bearer middleware.
async fn agent_events_ingest(
    State(state): State<HttpState>,
    Query(query_pairs): Query<Vec<(String, String)>>,
    request: Request<Body>,
) -> Response {
    use crate::server::agent_event_ingress as ingress;

    let identity = match ingress::validate_ingress_identity(&query_pairs) {
        Ok(identity) => identity,
        Err(refusal) => return agent_events_refusal_response(&refusal),
    };
    let body = match axum::body::to_bytes(
        request.into_body(),
        ingress::MAX_AGENT_EVENT_INGRESS_BODY_BYTES,
    )
    .await
    {
        Ok(body) => body,
        Err(error) => {
            return agent_events_refusal_response(&ingress::refuse_oversized_or_unreadable_body(
                &identity.spawn_id,
                &error.to_string(),
            ));
        }
    };
    match ingress::ingest_agent_event(&state.agent_events_db, &identity, &body) {
        Ok((readback, record)) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "accepted": true,
                "kind": record.kind,
                "ts_ns": readback.ts_ns,
                "seq": readback.seq,
            })),
        )
            .into_response(),
        Err(refusal) => agent_events_refusal_response(&refusal),
    }
}

fn agent_events_refusal_response(
    refusal: &crate::server::agent_event_ingress::AgentEventIngressRefusal,
) -> Response {
    let status =
        StatusCode::from_u16(refusal.http_status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(refusal.response_body())).into_response()
}

/// Codex app-server bridge: the PowerShell runner POSTs server-to-client
/// app-server requests here, this route blocks on the durable Synapse approval
/// row, then returns the app-server response payload the runner should send.
async fn codex_app_server_request(
    State(state): State<HttpState>,
    Json(request): Json<crate::server::codex_app_server_bridge::CodexAppServerRequestEnvelope>,
) -> Response {
    match crate::server::codex_app_server_bridge::handle_codex_app_server_request(
        &state.agent_events_db,
        request,
    )
    .await
    {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => {
            let status = StatusCode::from_u16(error.http_status)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (status, Json(error.response_body())).into_response()
        }
    }
}

/// Process-lifetime acceptance/rejection counters for the ingress, proving
/// "no silent drops" (#899 acceptance).
async fn agent_events_ingress_stats() -> Response {
    Json(crate::server::agent_event_ingress::ingress_stats()).into_response()
}

async fn agent_transcripts_ingest_stats() -> Response {
    Json(serde_json::json!({
        "spawn_dir": crate::server::agent_transcripts::ingest_stats(),
        "ambient": crate::server::ambient_agents::ingest_stats(),
    }))
    .into_response()
}

fn spawn_server(
    listener: TcpListener,
    app: Router,
    shutdown_cancel: CancellationToken,
    active_http_sockets: ActiveHttpSockets,
) -> JoinHandle<io::Result<()>> {
    tokio::spawn(async move {
        #[cfg(windows)]
        let listener = TrackedTcpListener {
            inner: listener,
            sockets: active_http_sockets,
        };
        #[cfg(not(windows))]
        let _ = active_http_sockets;
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { shutdown_cancel.cancelled_owned().await })
            .await
    })
}

async fn handle_http_accept_error(error: io::Error) {
    if matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    ) {
        return;
    }
    tracing::error!(code = "MCP_HTTP_ACCEPT_ERROR", error = %error, "HTTP accept error");
    tokio::time::sleep(Duration::from_secs(1)).await;
}

async fn wait_for_server_stop(
    server_task: &mut ShutdownTaskOwner<io::Result<()>>,
    source: &'static str,
) -> anyhow::Result<()> {
    wait_for_server_stop_with_timeouts(
        server_task,
        source,
        HTTP_SERVER_TASK_STOP_TIMEOUT,
        HTTP_SERVER_TASK_ABORT_TIMEOUT,
    )
    .await
}

async fn wait_for_server_stop_with_timeouts(
    server_task: &mut ShutdownTaskOwner<io::Result<()>>,
    source: &'static str,
    stop_timeout: Duration,
    abort_timeout: Duration,
) -> anyhow::Result<()> {
    let started = Instant::now();
    tracing::info!(
        code = "MCP_HTTP_SERVER_STOP_WAIT",
        source,
        timeout_ms = stop_timeout.as_millis(),
        "waiting for HTTP listener task to stop"
    );
    match tokio::time::timeout(stop_timeout, &mut *server_task).await {
        Ok(result) => {
            let stopped = result
                .context("join stopped HTTP MCP transport")
                .and_then(|result| result.context("stop HTTP MCP transport"));
            stopped?;
            tracing::info!(
                code = "MCP_HTTP_SERVER_STOPPED",
                source,
                elapsed_ms = started.elapsed().as_millis(),
                "HTTP listener task stopped"
            );
        }
        Err(_elapsed) => {
            server_task.abort();
            tracing::warn!(
                code = "MCP_HTTP_SHUTDOWN_TIMEOUT",
                source,
                timeout_ms = stop_timeout.as_millis(),
                elapsed_ms = started.elapsed().as_millis(),
                "HTTP transport did not stop within shutdown timeout"
            );
            let terminal_after_abort = match tokio::time::timeout(abort_timeout, &mut *server_task)
                .await
            {
                Ok(result) => match result {
                    Ok(Ok(())) => {
                        tracing::info!(
                            code = "MCP_HTTP_SERVER_STOPPED_AFTER_ABORT",
                            source,
                            elapsed_ms = started.elapsed().as_millis(),
                            "HTTP listener task stopped after abort request"
                        );
                        "listener returned success only after its graceful deadline and abort request"
                    }
                    Ok(Err(error)) => {
                        return Err(error).context(format!(
                            "stop HTTP MCP transport after missing the {}ms graceful deadline and requesting abort",
                            stop_timeout.as_millis()
                        ));
                    }
                    Err(join_error) if join_error.is_cancelled() => {
                        tracing::warn!(
                            code = "MCP_HTTP_SERVER_ABORTED",
                            source,
                            elapsed_ms = started.elapsed().as_millis(),
                            "HTTP listener task aborted after shutdown timeout"
                        );
                        "listener reached a cancelled terminal join only after its graceful deadline and abort request"
                    }
                    Err(join_error) => {
                        return Err(join_error).context(format!(
                            "join HTTP MCP transport after missing the {}ms graceful deadline and requesting abort",
                            stop_timeout.as_millis()
                        ));
                    }
                },
                Err(_elapsed) => {
                    anyhow::bail!(
                        "HTTP listener task did not stop after abort request within {}ms",
                        abort_timeout.as_millis()
                    );
                }
            };
            anyhow::bail!(
                "HTTP listener task missed its {}ms graceful shutdown deadline; {terminal_after_abort}",
                stop_timeout.as_millis()
            );
        }
    }
    Ok(())
}

#[cfg(windows)]
async fn wait_for_shutdown_signal(phase: &'static str) -> anyhow::Result<()> {
    let mut ctrl_break = tokio::signal::windows::ctrl_break()
        .with_context(|| format!("register ctrl-break handler {phase}"))?;
    tokio::select! {
        signal = tokio::signal::ctrl_c() => {
            signal.with_context(|| format!("wait for ctrl-c {phase}"))?;
        }
        received = ctrl_break.recv() => {
            if received.is_none() {
                anyhow::bail!("ctrl-break stream ended while waiting for shutdown signal {phase}");
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
async fn wait_for_shutdown_signal(phase: &'static str) -> anyhow::Result<()> {
    tokio::signal::ctrl_c()
        .await
        .with_context(|| format!("wait for ctrl-c {phase}"))
}
