//! Authoritative session-scoped resource teardown (#801).
//!
//! Every resource that can outlive an MCP request should either be owned by an
//! explicit handle or be reclaimed here when the owning `Mcp-Session-Id` ends.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use rmcp::{ErrorData, model::ErrorCode};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::json;
use synapse_action::ActionHandle;
use synapse_core::error_codes;
use synapse_storage::{Db, cf};

use crate::{
    http::sse::SseState,
    m1::mcp_error,
    m2::SharedSessionClipboardBuffers,
    m3::SharedM3State,
    m4::{self, OwnedProcessJob},
};

use super::{
    AuthorityFinalizerDrainFailure, AuthorityFinalizerDrainReadback, CdpTargetOwner, SessionTarget,
    SharedCdpTargetOwners, SharedSessionTargets, SynapseService,
    session_registry::{SharedSessionRegistry, unix_time_ms_now},
    target_claims::{self, SharedTargetClaims, TargetClaimCleanupReport},
    url_redaction::redact_url_for_public_readback,
};

const MCP_SESSION_STORE_PREFIX: &str = "mcp/session/v1/";
const PROCESS_JOB_CLOSE_WAIT: Duration = Duration::from_secs(5);
const DAEMON_RESTART_BROWSER_CONTINUITY_GRACE: Duration = Duration::from_mins(30);
pub(crate) const HTTP_STALE_REASON: &str = "http_stale";
pub(crate) type SharedSessionProcessResources =
    Arc<Mutex<BTreeMap<String, BTreeMap<u32, SessionProcessResource>>>>;
pub(crate) type SharedTerminatedSessions = Arc<Mutex<BTreeSet<String>>>;

pub(crate) fn mcp_session_store_key(session_id: &str) -> Vec<u8> {
    format!("{MCP_SESSION_STORE_PREFIX}{session_id}").into_bytes()
}

#[derive(Debug)]
pub(crate) struct SessionProcessResource {
    pub session_id: String,
    pub tool: &'static str,
    pub pid: u32,
    pub registered_at_unix_ms: u64,
    pub resource_id: Option<String>,
    pub launch_target: String,
    pub process_job: Option<OwnedProcessJob>,
    pub desktop_lease: Option<m4::LaunchDesktopLease>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionHiddenDesktopReadback {
    pub session_id: String,
    pub desktop_names: Vec<String>,
    pub launch_pids: Vec<u32>,
    pub resource_count: usize,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionCdpTargetOwnerReadback {
    pub owner_key: String,
    pub session_id: String,
    pub window_hwnd: i64,
    pub endpoint: String,
    pub cdp_target_id: String,
    pub requested_url: String,
    pub target_url: String,
    pub created_at_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionTargetShutdownReadback {
    Window {
        hwnd: i64,
    },
    Cdp {
        window_hwnd: i64,
        cdp_target_id: String,
    },
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionShutdownBrowserContinuityReport {
    pub source_of_truth: String,
    pub recovery_action: String,
    pub restart_grace_remaining_ms: u64,
    pub memory_target_before: Option<SessionTargetShutdownReadback>,
    pub persisted_target_before: Option<SessionTargetShutdownReadback>,
    pub memory_cdp_owner_count_before: usize,
    pub persisted_cdp_owner_count_before: usize,
    pub cdp_target_owners: Vec<SessionCdpTargetOwnerReadback>,
    pub tab_close_attempted: bool,
    pub tab_close_succeeded: bool,
    pub failed: bool,
    pub error_message: Option<String>,
}

impl SessionProcessResource {
    pub(crate) fn new(
        session_id: String,
        tool: &'static str,
        pid: u32,
        resource_id: Option<String>,
        launch_target: String,
        process_job: OwnedProcessJob,
    ) -> Self {
        Self {
            session_id,
            tool,
            pid,
            registered_at_unix_ms: unix_time_ms_now(),
            resource_id,
            launch_target,
            process_job: Some(process_job),
            desktop_lease: None,
        }
    }

    pub(crate) fn with_desktop_lease(
        mut self,
        desktop_lease: Option<m4::LaunchDesktopLease>,
    ) -> Self {
        self.desktop_lease = desktop_lease;
        self
    }
}

#[derive(Clone)]
pub(crate) struct SessionLifecycleState {
    authority_service: SynapseService,
    started_at: Instant,
    action_handle: ActionHandle,
    m3_state: SharedM3State,
    session_targets: SharedSessionTargets,
    cdp_target_owners: SharedCdpTargetOwners,
    session_clipboards: SharedSessionClipboardBuffers,
    session_registry: SharedSessionRegistry,
    target_claims: SharedTargetClaims,
    session_processes: SharedSessionProcessResources,
    terminated_sessions: SharedTerminatedSessions,
    sse_state: SseState,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionTeardownReport {
    pub session_id: String,
    pub reason: String,
    pub started_at_unix_ms: u64,
    pub finished_at_unix_ms: u64,
    pub already_terminated: bool,
    pub marked_terminated: bool,
    pub termination_marker_failed: bool,
    pub termination_marker_error_message: Option<String>,
    pub input: SessionInputCleanupReport,
    pub target: SessionTargetCleanupReport,
    pub continuity: SessionContinuityCleanupReport,
    pub audit_session: SessionAuditSessionCleanupReport,
    pub clipboard: SessionClipboardCleanupReport,
    pub cdp: SessionCdpCleanupReport,
    pub target_claims: TargetClaimCleanupReport,
    pub shell: SessionShellCleanupReport,
    pub processes: SessionProcessCleanupReport,
    pub subscriptions: SessionSubscriptionCleanupReport,
    pub session_store: SessionStoreCleanupReport,
    pub registry: SessionRegistryCleanupReport,
    pub failure_count: u32,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionInputCleanupReport {
    pub snapshot_read_before: bool,
    pub owned_inputs_before: usize,
    pub lease_held_before: bool,
    pub lease_owner_before: Option<String>,
    pub released_keys: u32,
    pub released_buttons: u32,
    pub neutralized_pads: u32,
    pub retained_shared_inputs: u32,
    pub lease_released: bool,
    pub expired_lease_cleanup_completed: bool,
    pub snapshot_read_after: bool,
    pub owned_inputs_after: usize,
    pub lease_held_after: bool,
    pub lease_owner_after: Option<String>,
    pub failed: bool,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "shutdown cleanup reports exact before/after lease row booleans"
)]
pub struct SessionShutdownInputCleanupReport {
    pub session_id: String,
    pub reason: String,
    pub process_jobs: SessionProcessRestartHandoffReport,
    pub browser_continuity: SessionShutdownBrowserContinuityReport,
    pub input: SessionInputCleanupReport,
    pub lease_row_existed_before: bool,
    pub lease_row_deleted: bool,
    pub lease_row_exists_after: bool,
    pub failed: bool,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionProcessRestartHandoffReport {
    pub owned_before: usize,
    pub job_handles_before: usize,
    pub kill_on_close_disarmed: usize,
    pub failed: usize,
    pub items: Vec<SessionProcessRestartHandoffItem>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionProcessRestartHandoffItem {
    pub tool: String,
    pub pid: u32,
    pub resource_id: Option<String>,
    pub launch_target: String,
    pub registered_at_unix_ms: u64,
    pub status: String,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionTargetCleanupReport {
    pub target_cleared: bool,
    pub target_sessions_before: usize,
    pub target_sessions_after: usize,
    pub failed: bool,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionContinuityCleanupReport {
    pub target_row_existed_before: bool,
    pub target_row_deleted: bool,
    pub target_row_exists_after: bool,
    pub lease_row_existed_before: bool,
    pub lease_row_deleted: bool,
    pub lease_row_exists_after: bool,
    pub profile_row_existed_before: bool,
    pub profile_row_deleted: bool,
    pub profile_row_exists_after: bool,
    pub failed: bool,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionAuditSessionCleanupReport {
    pub cache_sessions_before: usize,
    pub cache_sessions_after: usize,
    pub removed: bool,
    pub failed: bool,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionClipboardCleanupReport {
    pub buffer_existed_before: bool,
    pub buffer_count_before: usize,
    pub removed: bool,
    pub buffer_exists_after: bool,
    pub buffer_count_after: usize,
    pub failed: bool,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionCdpCleanupReport {
    pub memory_owned_before: usize,
    pub persisted_owned_before: usize,
    pub owned_before: usize,
    pub closed: usize,
    pub already_absent: usize,
    pub endpoint_unreachable: usize,
    pub persisted_rows_deleted: usize,
    pub failed: usize,
    pub target_ids: Vec<String>,
    pub error_messages: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionShellCleanupReport {
    pub job_root: Option<String>,
    pub status_files_read: usize,
    pub skipped_invalid_job_dirs: usize,
    pub skipped_unreadable_status_files: usize,
    pub skipped_foreign_jobs: usize,
    pub live_jobs_before: usize,
    pub retained_live_jobs: usize,
    pub termination_attempted: usize,
    pub termination_succeeded: usize,
    pub failed: usize,
    pub job_ids: Vec<String>,
    pub remaining_process_ids: Vec<u32>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionProcessCleanupReport {
    pub owned_before: usize,
    pub job_close_attempted: usize,
    pub force_termination_attempted: usize,
    pub terminated: usize,
    pub failed: usize,
    pub items: Vec<SessionProcessCleanupItem>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionProcessCleanupItem {
    pub tool: String,
    pub pid: u32,
    pub resource_id: Option<String>,
    pub launch_target: String,
    pub registered_at_unix_ms: u64,
    pub process_ids_before: Vec<u32>,
    pub live_process_ids_before: Vec<u32>,
    pub job_handle_dropped: bool,
    pub force_termination_status: Option<String>,
    pub desktop_name: Option<String>,
    pub desktop_close_attempted: bool,
    pub desktop_close_succeeded: Option<bool>,
    pub desktop_close_error: Option<String>,
    pub desktop_window_process_ids_before: Vec<u32>,
    pub desktop_window_termination_attempted: bool,
    pub desktop_window_termination_status: Option<String>,
    pub desktop_window_process_ids_after: Vec<u32>,
    pub remaining_process_ids_after: Vec<u32>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionSubscriptionCleanupReport {
    pub owned_before: usize,
    pub cancelled: usize,
    pub subscription_ids: Vec<String>,
    pub failed: bool,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionStoreCleanupReport {
    pub key: String,
    pub existed_before: bool,
    pub deleted: bool,
    pub exists_after: bool,
    pub failed: bool,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionRegistryCleanupReport {
    pub closed_recorded: bool,
    pub reason_code: String,
    pub failed: bool,
    pub error_message: Option<String>,
}

impl SessionTeardownReport {
    fn new(session_id: &str, reason: &str) -> Self {
        let now = unix_time_ms_now();
        Self {
            session_id: session_id.to_owned(),
            reason: reason.to_owned(),
            started_at_unix_ms: now,
            finished_at_unix_ms: now,
            already_terminated: false,
            marked_terminated: false,
            termination_marker_failed: false,
            termination_marker_error_message: None,
            input: SessionInputCleanupReport::default(),
            target: SessionTargetCleanupReport::default(),
            continuity: SessionContinuityCleanupReport::default(),
            audit_session: SessionAuditSessionCleanupReport::default(),
            clipboard: SessionClipboardCleanupReport::default(),
            cdp: SessionCdpCleanupReport::default(),
            target_claims: TargetClaimCleanupReport::default(),
            shell: SessionShellCleanupReport::default(),
            processes: SessionProcessCleanupReport::default(),
            subscriptions: SessionSubscriptionCleanupReport::default(),
            session_store: SessionStoreCleanupReport::default(),
            registry: SessionRegistryCleanupReport::default(),
            failure_count: 0,
        }
    }

    fn finalize(&mut self) {
        self.finished_at_unix_ms = unix_time_ms_now();
        self.failure_count = 0;
        if self.termination_marker_failed {
            self.failure_count = self.failure_count.saturating_add(1);
        }
        if self.input.failed {
            self.failure_count = self.failure_count.saturating_add(1);
        }
        if self.target.failed {
            self.failure_count = self.failure_count.saturating_add(1);
        }
        if self.continuity.failed {
            self.failure_count = self.failure_count.saturating_add(1);
        }
        if self.audit_session.failed {
            self.failure_count = self.failure_count.saturating_add(1);
        }
        if self.clipboard.failed {
            self.failure_count = self.failure_count.saturating_add(1);
        }
        if self.target_claims.failed {
            self.failure_count = self.failure_count.saturating_add(1);
        }
        self.failure_count = self
            .failure_count
            .saturating_add(u32::try_from(self.cdp.failed).unwrap_or(u32::MAX));
        self.failure_count = self
            .failure_count
            .saturating_add(u32::try_from(self.shell.failed).unwrap_or(u32::MAX));
        self.failure_count = self
            .failure_count
            .saturating_add(u32::try_from(self.processes.failed).unwrap_or(u32::MAX));
        if self.subscriptions.failed {
            self.failure_count = self.failure_count.saturating_add(1);
        }
        if self.session_store.failed {
            self.failure_count = self.failure_count.saturating_add(1);
        }
        if self.registry.failed {
            self.failure_count = self.failure_count.saturating_add(1);
        }
    }
}

impl SynapseService {
    pub(crate) fn session_lifecycle_state(&self) -> Result<SessionLifecycleState, ErrorData> {
        Ok(SessionLifecycleState {
            authority_service: self.clone(),
            started_at: self.started_at,
            action_handle: self.unscoped_action_handle().map_err(|error| {
                mcp_error(
                    error_codes::TOOL_INTERNAL_ERROR,
                    format!("read unscoped action handle for session lifecycle: {error}"),
                )
            })?,
            m3_state: self.m3_state_handle(),
            session_targets: Arc::clone(&self.session_targets),
            cdp_target_owners: Arc::clone(&self.cdp_target_owners),
            session_clipboards: Arc::clone(&self.session_clipboards),
            session_registry: Arc::clone(&self.session_registry),
            target_claims: Arc::clone(&self.target_claims),
            session_processes: Arc::clone(&self.session_processes),
            terminated_sessions: Arc::clone(&self.terminated_sessions),
            sse_state: self.sse_state()?,
        })
    }

    pub(crate) fn register_session_process_resource(
        &self,
        resource: SessionProcessResource,
    ) -> Result<(), ErrorData> {
        let session_id = resource.session_id.clone();
        let pid = resource.pid;
        let mut guard = self.session_processes.lock().map_err(|_error| {
            mcp_error(
                error_codes::TOOL_INTERNAL_ERROR,
                "session process resource ledger lock poisoned",
            )
        })?;
        let processes = guard.entry(session_id.clone()).or_default();
        if processes.contains_key(&pid) {
            return Err(ErrorData::new(
                ErrorCode(-32099),
                format!("session process resource already registered for pid {pid}"),
                Some(json!({
                    "code": error_codes::TOOL_INTERNAL_ERROR,
                    "session_id": session_id,
                    "pid": pid,
                    "reason": "duplicate_session_process_resource",
                })),
            ));
        }
        processes.insert(pid, resource);
        tracing::info!(
            code = "MCP_SESSION_PROCESS_RESOURCE_REGISTERED",
            session_id,
            pid,
            "readback=session_process_ledger after=registered"
        );
        Ok(())
    }

    pub(crate) fn session_hidden_desktop_readback(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionHiddenDesktopReadback>, ErrorData> {
        let guard = self.session_processes.lock().map_err(|_error| {
            mcp_error(
                error_codes::TOOL_INTERNAL_ERROR,
                "session process resource lock poisoned while reading hidden desktop ownership",
            )
        })?;
        let Some(resources) = guard.get(session_id) else {
            return Ok(None);
        };
        let mut desktop_names = BTreeSet::new();
        let mut launch_pids = Vec::new();
        for resource in resources.values() {
            let Some(desktop) = resource.desktop_lease.as_ref() else {
                continue;
            };
            if !desktop.is_session_owned() {
                continue;
            }
            desktop_names.insert(desktop.name().to_owned());
            launch_pids.push(resource.pid);
        }
        if desktop_names.is_empty() {
            return Ok(None);
        }
        launch_pids.sort_unstable();
        launch_pids.dedup();
        Ok(Some(SessionHiddenDesktopReadback {
            session_id: session_id.to_owned(),
            desktop_names: desktop_names.into_iter().collect(),
            resource_count: launch_pids.len(),
            launch_pids,
        }))
    }

    pub(crate) fn terminated_sessions_handle(&self) -> SharedTerminatedSessions {
        Arc::clone(&self.terminated_sessions)
    }
}

impl SessionLifecycleState {
    pub(crate) async fn drain_authority_finalizers(
        &self,
    ) -> Result<AuthorityFinalizerDrainReadback, AuthorityFinalizerDrainFailure> {
        self.authority_service.drain_authority_finalizers().await
    }

    pub(crate) fn input_owner_session_ids_for_shutdown(&self) -> Result<BTreeSet<String>, String> {
        self.action_handle
            .session_inputs_snapshot()
            .map(|snapshot| {
                snapshot
                    .sessions
                    .into_iter()
                    .map(|session| session.session_id)
                    .collect()
            })
            .map_err(|error| {
                format!(
                    "read action session-input ownership before daemon shutdown: code={} detail={}",
                    error.code(),
                    error.detail()
                )
            })
    }

    pub(crate) fn is_session_terminated(&self, session_id: &str) -> bool {
        self.terminated_sessions
            .lock()
            .is_ok_and(|terminated| terminated.contains(session_id))
    }

    pub(crate) async fn teardown_session(
        &self,
        session_id: &str,
        reason: &str,
    ) -> Result<SessionTeardownReport, ErrorData> {
        validate_lifecycle_session_id(session_id)?;
        // This is the normal lifecycle authority boundary. The only prelocked
        // path is the explicit two-session target-adoption entry point below.
        let _authority_gate = self
            .authority_service
            .lock_session_authority(session_id)
            .await?;
        self.teardown_session_authority_locked(session_id, reason)
            .await
    }

    /// Teardown entry point for a caller that already owns this session's
    /// authority gate (for example, two-session target-claim adoption).
    pub(crate) async fn teardown_session_authority_locked(
        &self,
        session_id: &str,
        reason: &str,
    ) -> Result<SessionTeardownReport, ErrorData> {
        let report = self
            .teardown_session_report_authority_locked(session_id, reason)
            .await?;
        if report.failure_count == 0 {
            Ok(report)
        } else {
            Err(session_teardown_error(report))
        }
    }

    async fn teardown_session_report_authority_locked(
        &self,
        session_id: &str,
        reason: &str,
    ) -> Result<SessionTeardownReport, ErrorData> {
        validate_lifecycle_session_id(session_id)?;
        let mut report = SessionTeardownReport::new(session_id, reason);
        self.mark_terminated_session(&mut report);
        report.input = self.cleanup_inputs_and_lease(session_id).await;
        report.target = self.cleanup_target(session_id);
        report.continuity = self.cleanup_continuity(session_id);
        report.audit_session = self.cleanup_audit_session(session_id);
        report.clipboard = self.cleanup_clipboard(session_id);
        report.cdp =
            cleanup_session_cdp_targets(&self.m3_state, &self.cdp_target_owners, session_id).await;
        report.target_claims = self.cleanup_target_claims(session_id);
        report.shell = cleanup_shell_jobs(session_id, reason);
        report.processes = self.cleanup_owned_processes(session_id);
        report.subscriptions = self.cleanup_subscriptions(session_id);
        report.session_store = self.delete_session_store_row(session_id);
        report.registry = self.record_registry_closed(session_id, reason);
        report.finalize();
        if report.failure_count == 0 {
            tracing::info!(
                code = "MCP_SESSION_TEARDOWN_COMPLETED",
                session_id,
                reason = %report.reason,
                report = ?report,
                "readback=session_lifecycle after=all_owned_resources_reclaimed"
            );
        } else {
            tracing::error!(
                code = "MCP_SESSION_TEARDOWN_FAILED",
                session_id,
                reason = %report.reason,
                failure_count = report.failure_count,
                report = ?report,
                "session lifecycle teardown encountered cleanup failures"
            );
        }
        Ok(report)
    }

    pub(crate) async fn release_session_inputs_for_daemon_shutdown(
        &self,
        session_id: &str,
        reason: &str,
    ) -> SessionShutdownInputCleanupReport {
        let mut report = SessionShutdownInputCleanupReport {
            session_id: session_id.to_owned(),
            reason: reason.to_owned(),
            ..SessionShutdownInputCleanupReport::default()
        };
        if let Err(error) = validate_lifecycle_session_id(session_id) {
            report.failed = true;
            report.error_message = Some(error.message.to_string());
            return report;
        }
        let _authority_gate = match self
            .authority_service
            .lock_session_authority(session_id)
            .await
        {
            Ok(guard) => guard,
            Err(error) => {
                report.failed = true;
                report.error_message = Some(error.message.to_string());
                tracing::error!(
                    code = error_codes::TOOL_INTERNAL_ERROR,
                    session_id,
                    reason,
                    error = ?error,
                    "daemon-shutdown input cleanup could not acquire the session authority gate"
                );
                return report;
            }
        };
        report.browser_continuity = self.browser_continuity_for_daemon_shutdown(session_id);
        report.process_jobs =
            self.disarm_owned_process_jobs_for_daemon_shutdown(session_id, reason);
        report.input = self.cleanup_inputs_and_lease(session_id).await;
        match super::session_continuity::delete_persisted_session_lease_row(
            &self.m3_state,
            session_id,
        ) {
            Ok(readback) => {
                report.lease_row_existed_before = readback.row_existed_before;
                report.lease_row_deleted = readback.row_deleted;
                report.lease_row_exists_after = readback.row_exists_after;
            }
            Err(error) => {
                report.failed = true;
                report.error_message = Some(error);
            }
        }
        if report.input.failed {
            report.failed = true;
        }
        if report.process_jobs.failed > 0 {
            report.failed = true;
            if report.error_message.is_none() {
                report.error_message = Some(format!(
                    "{} owned process job(s) could not disarm kill-on-close before daemon shutdown",
                    report.process_jobs.failed
                ));
            }
        }
        if report.browser_continuity.failed {
            report.failed = true;
            if report.error_message.is_none() {
                report.error_message = report.browser_continuity.error_message.clone();
            }
        }
        tracing::info!(
            code = "MCP_SESSION_SHUTDOWN_INPUT_CLEANUP",
            session_id,
            reason,
            report = ?report,
            "readback=session_input_ownership edge=daemon_shutdown after_cleanup"
        );
        report
    }

    fn disarm_owned_process_jobs_for_daemon_shutdown(
        &self,
        session_id: &str,
        reason: &str,
    ) -> SessionProcessRestartHandoffReport {
        let mut guard = match self.session_processes.lock() {
            Ok(guard) => guard,
            Err(_error) => {
                tracing::error!(
                    code = error_codes::TOOL_INTERNAL_ERROR,
                    session_id,
                    reason,
                    "session lifecycle could not lock process resources for daemon restart handoff"
                );
                return SessionProcessRestartHandoffReport {
                    failed: 1,
                    ..SessionProcessRestartHandoffReport::default()
                };
            }
        };
        let Some(resources) = guard.get_mut(session_id) else {
            return SessionProcessRestartHandoffReport::default();
        };
        let mut report = SessionProcessRestartHandoffReport {
            owned_before: resources.len(),
            ..SessionProcessRestartHandoffReport::default()
        };
        for resource in resources.values_mut() {
            let mut status = "no_job_handle".to_owned();
            let mut error_message = None;
            if let Some(process_job) = resource.process_job.as_mut() {
                report.job_handles_before = report.job_handles_before.saturating_add(1);
                match process_job.disarm_kill_on_close(
                    resource.tool,
                    resource.pid,
                    resource.resource_id.as_deref(),
                ) {
                    Ok(()) => {
                        report.kill_on_close_disarmed =
                            report.kill_on_close_disarmed.saturating_add(1);
                        status = "kill_on_close_disarmed".to_owned();
                    }
                    Err(error) => {
                        report.failed = report.failed.saturating_add(1);
                        status = "disarm_failed".to_owned();
                        error_message = Some(error.message.to_string());
                    }
                }
            }
            report.items.push(SessionProcessRestartHandoffItem {
                tool: resource.tool.to_owned(),
                pid: resource.pid,
                resource_id: resource.resource_id.clone(),
                launch_target: resource.launch_target.clone(),
                registered_at_unix_ms: resource.registered_at_unix_ms,
                status,
                error_message,
            });
        }
        tracing::info!(
            code = "MCP_SESSION_PROCESS_RESTART_HANDOFF",
            session_id,
            reason,
            report = ?report,
            "readback=session_process_ledger edge=daemon_shutdown after=kill_on_close_disarmed"
        );
        report
    }

    pub(crate) async fn cleanup_expired_lease_inputs_once(&self) {
        let pending = synapse_action::lease::expired_cleanup_snapshot();
        for expired in pending {
            let Some(session_id) = expired.owner_session_id.clone() else {
                continue;
            };
            let _authority_gate = match self
                .authority_service
                .lock_session_authority(&session_id)
                .await
            {
                Ok(guard) => guard,
                Err(error) => {
                    tracing::error!(
                        code = error_codes::TOOL_INTERNAL_ERROR,
                        session_id,
                        error = ?error,
                        "expired-lease cleanup could not acquire the session authority gate"
                    );
                    continue;
                }
            };
            let before = self.action_handle.session_inputs_snapshot();
            let before_lease = synapse_action::lease::status();
            let result = self
                .action_handle
                .release_session_inputs_and_lease(&session_id)
                .await;
            let after = self.action_handle.session_inputs_snapshot();
            let after_lease = synapse_action::lease::status();
            match result {
                Ok(summary) => {
                    tracing::warn!(
                        code = "MCP_SESSION_LEASE_EXPIRED_INPUT_CLEANUP",
                        session_id,
                        released_keys = summary.input_summary.released_keys,
                        released_buttons = summary.input_summary.released_buttons,
                        neutralized_pads = summary.input_summary.neutralized_pads,
                        retained_shared_inputs = summary.input_summary.retained_shared_inputs,
                        input_lease_released = summary.lease_released,
                        expired_lease_cleanup_completed = summary.expired_lease_cleanup_completed,
                        expired = ?expired,
                        before = ?before,
                        after = ?after,
                        before_lease = ?before_lease,
                        after_lease = ?after_lease,
                        "readback=session_input_ownership edge=input_lease_expired after_cleanup"
                    );
                }
                Err(error) => {
                    tracing::error!(
                        code = error.code(),
                        session_id,
                        detail = %error.detail(),
                        expired = ?expired,
                        before = ?before,
                        after = ?after,
                        before_lease = ?before_lease,
                        after_lease = ?after_lease,
                        "session lifecycle expired-lease cleanup failed while releasing owned inputs"
                    );
                }
            }
        }
    }

    pub(crate) fn stale_session_candidates(
        &self,
        active_sessions: &BTreeSet<String>,
    ) -> BTreeMap<String, &'static str> {
        let registry_reads = match self.session_registry.lock() {
            Ok(registry) => registry.reads(unix_time_ms_now()),
            Err(_poisoned) => {
                tracing::error!(
                    code = error_codes::TOOL_INTERNAL_ERROR,
                    "session registry lock poisoned during stale-candidate scan"
                );
                Vec::new()
            }
        };
        let live = active_sessions;

        let mut candidates = BTreeMap::new();
        if let Ok(snapshot) = self.action_handle.session_inputs_snapshot() {
            for session in snapshot.sessions {
                add_if_stale(
                    &mut candidates,
                    live,
                    &session.session_id,
                    HTTP_STALE_REASON,
                );
            }
        }
        let lease_status = synapse_action::lease::status();
        if let Some(owner) = lease_status.owner_session_id.as_ref()
            && owner != synapse_action::OPERATOR_LEASE_OWNER_SESSION_ID
        {
            add_if_stale(&mut candidates, live, owner, HTTP_STALE_REASON);
        }
        if let Ok(targets) = self.session_targets.lock() {
            for session_id in targets.keys() {
                add_if_stale(&mut candidates, live, session_id, HTTP_STALE_REASON);
            }
        }
        match super::session_continuity::persisted_session_target_session_ids(&self.m3_state) {
            Ok(session_ids) => {
                for session_id in session_ids {
                    if self.should_defer_restart_browser_stale_cleanup(&session_id) {
                        continue;
                    }
                    add_if_stale(&mut candidates, live, &session_id, HTTP_STALE_REASON);
                }
            }
            Err(detail) => {
                tracing::error!(
                    code = error_codes::STORAGE_CORRUPTED,
                    detail = %detail,
                    "session lifecycle could not scan persisted session target rows for stale candidates"
                );
            }
        }
        if let Ok(state) = self.m3_state.lock() {
            for session_id in state.mcp_audit_sessions.keys() {
                add_if_stale(&mut candidates, live, session_id, HTTP_STALE_REASON);
            }
        }
        if let Ok(owners) = self.cdp_target_owners.lock() {
            for owner in owners.values() {
                add_if_stale(&mut candidates, live, &owner.session_id, HTTP_STALE_REASON);
            }
        }
        match super::session_continuity::persisted_cdp_target_owner_session_ids(&self.m3_state) {
            Ok(session_ids) => {
                for session_id in session_ids {
                    if self.should_defer_restart_browser_stale_cleanup(&session_id) {
                        continue;
                    }
                    add_if_stale(&mut candidates, live, &session_id, HTTP_STALE_REASON);
                }
            }
            Err(detail) => {
                tracing::error!(
                    code = error_codes::STORAGE_CORRUPTED,
                    detail = %detail,
                    "session lifecycle could not scan persisted CDP target owner rows for stale candidates"
                );
            }
        }
        if let Ok(claims) = self.target_claims.lock() {
            for read in claims.reads(unix_time_ms_now()) {
                add_if_stale(
                    &mut candidates,
                    live,
                    &read.owner_session_id,
                    HTTP_STALE_REASON,
                );
            }
        }
        if let Ok(clipboards) = self.session_clipboards.lock() {
            for session_id in clipboards.keys() {
                add_if_stale(&mut candidates, live, session_id, HTTP_STALE_REASON);
            }
        }
        if let Ok(processes) = self.session_processes.lock() {
            for session_id in processes.keys() {
                add_if_stale(&mut candidates, live, session_id, HTTP_STALE_REASON);
            }
        }
        if let Ok(session_ids) = self.sse_state.subscription_owner_session_ids() {
            for session_id in session_ids {
                add_if_stale(&mut candidates, live, &session_id, HTTP_STALE_REASON);
            }
        }
        for read in &registry_reads {
            if read.lifecycle == "stale" {
                add_if_stale(&mut candidates, live, &read.session_id, HTTP_STALE_REASON);
            }
        }
        candidates
    }

    fn browser_continuity_for_daemon_shutdown(
        &self,
        session_id: &str,
    ) -> SessionShutdownBrowserContinuityReport {
        let mut errors = Vec::new();
        let memory_target = match self.session_targets.lock() {
            Ok(targets) => targets
                .get(session_id)
                .map(session_target_shutdown_readback),
            Err(_error) => {
                errors.push("session target registry lock poisoned".to_owned());
                None
            }
        };
        let persisted_target =
            match super::session_continuity::read_persisted_session_target_for_session(
                &self.m3_state,
                session_id,
            ) {
                Ok(target) => target.as_ref().map(session_target_shutdown_readback),
                Err(error) => {
                    errors.push(format!("read persisted session target failed: {error}"));
                    None
                }
            };
        let memory_owners = match self.memory_cdp_target_owner_readbacks_for_session(session_id) {
            Ok(owners) => owners,
            Err(error) => {
                errors.push(error);
                Vec::new()
            }
        };
        let persisted_owners =
            match persisted_cdp_target_owner_readbacks_for_session(&self.m3_state, session_id) {
                Ok(owners) => owners,
                Err(error) => {
                    errors.push(format!(
                        "read persisted CDP target owner rows failed: {error}"
                    ));
                    Vec::new()
                }
            };
        let memory_cdp_owner_count_before = memory_owners.len();
        let persisted_cdp_owner_count_before = persisted_owners.len();
        let mut cdp_target_owners = Vec::with_capacity(
            memory_cdp_owner_count_before.saturating_add(persisted_cdp_owner_count_before),
        );
        let mut seen = BTreeSet::new();
        for owner in memory_owners.into_iter().chain(persisted_owners) {
            if seen.insert(owner.owner_key.clone()) {
                cdp_target_owners.push(owner);
            }
        }
        let has_browser_continuity = matches!(
            memory_target.as_ref().or(persisted_target.as_ref()),
            Some(SessionTargetShutdownReadback::Cdp { .. })
        ) || !cdp_target_owners.is_empty();
        SessionShutdownBrowserContinuityReport {
            source_of_truth: "in-memory session target/CDP owner registries + CF_SESSIONS persisted target/CDP owner rows".to_owned(),
            recovery_action: if has_browser_continuity {
                "daemon restart preserves browser target rows; create a new MCP session, inspect session_list/session_status(include_closed), then rebind/adopt the same already-open Chrome tab before retrying or proving completion".to_owned()
            } else {
                "no browser target or CDP owner row was present for this session at daemon shutdown".to_owned()
            },
            restart_grace_remaining_ms: self.restart_browser_continuity_grace_remaining_ms(),
            memory_target_before: memory_target,
            persisted_target_before: persisted_target,
            memory_cdp_owner_count_before,
            persisted_cdp_owner_count_before,
            cdp_target_owners,
            tab_close_attempted: false,
            tab_close_succeeded: false,
            failed: !errors.is_empty(),
            error_message: (!errors.is_empty()).then(|| errors.join("; ")),
        }
    }

    fn memory_cdp_target_owner_readbacks_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionCdpTargetOwnerReadback>, String> {
        let guard = self
            .cdp_target_owners
            .lock()
            .map_err(|_error| "CDP target ownership registry lock poisoned".to_owned())?;
        let mut owners = guard
            .iter()
            .filter_map(|(owner_key, owner)| {
                (owner.session_id == session_id)
                    .then(|| session_cdp_target_owner_readback(owner_key.clone(), owner.clone()))
            })
            .collect::<Vec<_>>();
        owners.sort_by(|left, right| left.owner_key.cmp(&right.owner_key));
        Ok(owners)
    }

    fn restart_browser_continuity_grace_remaining_ms(&self) -> u64 {
        let elapsed = self.started_at.elapsed();
        DAEMON_RESTART_BROWSER_CONTINUITY_GRACE
            .checked_sub(elapsed)
            .map(duration_millis_u64)
            .unwrap_or(0)
    }

    fn daemon_restart_browser_continuity_grace_active(&self) -> bool {
        self.restart_browser_continuity_grace_remaining_ms() > 0
    }

    fn should_defer_restart_browser_stale_cleanup(&self, session_id: &str) -> bool {
        if !self.daemon_restart_browser_continuity_grace_active() {
            return false;
        }
        match self.session_has_persisted_browser_continuity(session_id) {
            Ok(true) => true,
            Ok(false) => false,
            Err(error) => {
                tracing::error!(
                    code = error_codes::STORAGE_CORRUPTED,
                    session_id,
                    detail = %error,
                    "restart browser continuity deferral could not read persisted session rows"
                );
                false
            }
        }
    }

    fn session_has_persisted_browser_continuity(&self, session_id: &str) -> Result<bool, String> {
        let target = super::session_continuity::read_persisted_session_target_for_session(
            &self.m3_state,
            session_id,
        )?;
        if matches!(target, Some(SessionTarget::Cdp { .. })) {
            return Ok(true);
        }
        let owners = super::session_continuity::read_persisted_cdp_target_owners_for_session(
            &self.m3_state,
            session_id,
        )?;
        Ok(!owners.is_empty())
    }

    fn mark_terminated_session(&self, report: &mut SessionTeardownReport) {
        match self.terminated_sessions.lock() {
            Ok(mut terminated) => {
                report.already_terminated = terminated.contains(&report.session_id);
                report.marked_terminated = terminated.insert(report.session_id.clone());
            }
            Err(_error) => {
                report.termination_marker_failed = true;
                report.termination_marker_error_message =
                    Some("terminated-session registry lock poisoned".to_owned());
                tracing::error!(
                    code = error_codes::TOOL_INTERNAL_ERROR,
                    session_id = %report.session_id,
                    "session lifecycle could not lock terminated-session registry"
                );
            }
        }
    }

    async fn cleanup_inputs_and_lease(&self, session_id: &str) -> SessionInputCleanupReport {
        let before_snapshot = self.action_handle.session_inputs_snapshot();
        let before_lease = synapse_action::lease::status();
        let mut report = SessionInputCleanupReport {
            snapshot_read_before: before_snapshot.is_ok(),
            owned_inputs_before: before_snapshot
                .as_ref()
                .map_or(0, |snapshot| owned_input_count(snapshot, session_id)),
            lease_held_before: before_lease.held,
            lease_owner_before: before_lease.owner_session_id.clone(),
            ..SessionInputCleanupReport::default()
        };
        match self
            .action_handle
            .release_session_inputs_and_lease(session_id)
            .await
        {
            Ok(summary) => {
                report.released_keys = summary.input_summary.released_keys;
                report.released_buttons = summary.input_summary.released_buttons;
                report.neutralized_pads = summary.input_summary.neutralized_pads;
                report.retained_shared_inputs = summary.input_summary.retained_shared_inputs;
                report.lease_released = summary.lease_released;
                report.expired_lease_cleanup_completed = summary.expired_lease_cleanup_completed;
            }
            Err(error) => {
                report.failed = true;
                report.error_code = Some(error.code().to_owned());
                report.error_message = Some(error.detail().to_owned());
            }
        }
        let after_snapshot = self.action_handle.session_inputs_snapshot();
        let after_lease = synapse_action::lease::status();
        report.snapshot_read_after = after_snapshot.is_ok();
        report.owned_inputs_after = after_snapshot
            .as_ref()
            .map_or(0, |snapshot| owned_input_count(snapshot, session_id));
        report.lease_held_after = after_lease.held;
        report.lease_owner_after = after_lease.owner_session_id;
        if after_snapshot.is_err() {
            report.failed = true;
            if report.error_message.is_none() {
                report.error_code = Some(error_codes::TOOL_INTERNAL_ERROR.to_owned());
                report.error_message = Some("input ownership after-read failed".to_owned());
            }
        }
        report
    }

    fn cleanup_target(&self, session_id: &str) -> SessionTargetCleanupReport {
        match self.session_targets.lock() {
            Ok(mut targets) => {
                let before = targets.len();
                let target_cleared = targets.remove(session_id).is_some();
                let after = targets.len();
                SessionTargetCleanupReport {
                    target_cleared,
                    target_sessions_before: before,
                    target_sessions_after: after,
                    failed: false,
                    error_message: None,
                }
            }
            Err(_error) => SessionTargetCleanupReport {
                failed: true,
                error_message: Some("session target registry lock poisoned".to_owned()),
                ..SessionTargetCleanupReport::default()
            },
        }
    }

    fn cleanup_target_claims(&self, session_id: &str) -> TargetClaimCleanupReport {
        target_claims::cleanup_claims_for_session(&self.target_claims, session_id)
    }

    fn cleanup_continuity(&self, session_id: &str) -> SessionContinuityCleanupReport {
        let mut report = match super::session_continuity::delete_persisted_session_continuity_rows(
            &self.m3_state,
            session_id,
        ) {
            Ok(readback) => SessionContinuityCleanupReport {
                target_row_existed_before: readback.target_row_existed_before,
                target_row_deleted: readback.target_row_deleted,
                target_row_exists_after: readback.target_row_exists_after,
                lease_row_existed_before: readback.lease_row_existed_before,
                lease_row_deleted: readback.lease_row_deleted,
                lease_row_exists_after: readback.lease_row_exists_after,
                ..SessionContinuityCleanupReport::default()
            },
            Err(error) => {
                tracing::error!(
                    code = error_codes::TOOL_INTERNAL_ERROR,
                    session_id,
                    detail = %error,
                    "session lifecycle failed to delete persisted continuity rows"
                );
                SessionContinuityCleanupReport {
                    failed: true,
                    error_message: Some(error),
                    ..SessionContinuityCleanupReport::default()
                }
            }
        };
        match self
            .authority_service
            .delete_tool_profile_assignment_for_terminated_session(session_id)
        {
            Ok((existed_before, deleted)) => {
                report.profile_row_existed_before = existed_before;
                report.profile_row_deleted = deleted;
                report.profile_row_exists_after = false;
            }
            Err(error) => {
                report.failed = true;
                report.profile_row_exists_after = true;
                let detail = error.message.to_string();
                report.error_message = Some(match report.error_message.take() {
                    Some(existing) => format!("{existing}; profile cleanup: {detail}"),
                    None => detail,
                });
            }
        }
        report
    }

    fn cleanup_audit_session(&self, session_id: &str) -> SessionAuditSessionCleanupReport {
        match self.m3_state.lock() {
            Ok(mut state) => {
                let before = state.mcp_audit_sessions.len();
                let removed = state.mcp_audit_sessions.remove(session_id).is_some();
                let after = state.mcp_audit_sessions.len();
                tracing::info!(
                    code = "MCP_SESSION_AUDIT_CACHE_CLEANUP",
                    session_id,
                    before,
                    after,
                    removed,
                    "readback=m3_state.mcp_audit_sessions after=session_cache_removed"
                );
                SessionAuditSessionCleanupReport {
                    cache_sessions_before: before,
                    cache_sessions_after: after,
                    removed,
                    failed: false,
                    error_message: None,
                }
            }
            Err(_error) => SessionAuditSessionCleanupReport {
                failed: true,
                error_message: Some("M3 service state lock poisoned".to_owned()),
                ..SessionAuditSessionCleanupReport::default()
            },
        }
    }

    fn cleanup_clipboard(&self, session_id: &str) -> SessionClipboardCleanupReport {
        super::reply::forget_session(session_id);
        match self.session_clipboards.lock() {
            Ok(mut clipboards) => {
                let buffer_count_before = clipboards.len();
                let buffer_existed_before = clipboards.contains_key(session_id);
                let removed = clipboards.remove(session_id).is_some();
                let buffer_exists_after = clipboards.contains_key(session_id);
                let buffer_count_after = clipboards.len();
                tracing::info!(
                    code = "MCP_SESSION_CLIPBOARD_CLEANUP",
                    session_id,
                    buffer_count_before,
                    buffer_count_after,
                    buffer_existed_before,
                    removed,
                    buffer_exists_after,
                    "readback=session_clipboard_buffer after=session_buffer_removed"
                );
                SessionClipboardCleanupReport {
                    buffer_existed_before,
                    buffer_count_before,
                    removed,
                    buffer_exists_after,
                    buffer_count_after,
                    failed: false,
                    error_message: None,
                }
            }
            Err(_error) => SessionClipboardCleanupReport {
                failed: true,
                error_message: Some("session clipboard registry lock poisoned".to_owned()),
                ..SessionClipboardCleanupReport::default()
            },
        }
    }

    fn cleanup_owned_processes(&self, session_id: &str) -> SessionProcessCleanupReport {
        let resources = match self.session_processes.lock() {
            Ok(mut processes) => processes.remove(session_id).unwrap_or_default(),
            Err(_error) => {
                return SessionProcessCleanupReport {
                    failed: 1,
                    ..SessionProcessCleanupReport::default()
                };
            }
        };
        let mut report = SessionProcessCleanupReport {
            owned_before: resources.len(),
            ..SessionProcessCleanupReport::default()
        };
        for mut resource in resources.into_values() {
            let process_ids = m4::owned_process_tree_ids(resource.pid);
            let live_before = m4::owned_live_process_ids(&process_ids);
            let job_handle_dropped = resource.process_job.is_some();
            let desktop_name = resource
                .desktop_lease
                .as_ref()
                .map(|desktop| desktop.name().to_owned());

            if job_handle_dropped {
                report.job_close_attempted = report.job_close_attempted.saturating_add(1);
            }
            drop(resource.process_job.take());
            let (mut remaining, _waited_ms) =
                m4::wait_for_owned_process_tree_exit(&process_ids, PROCESS_JOB_CLOSE_WAIT);
            let mut force_termination_status = None;
            if !remaining.is_empty() {
                report.force_termination_attempted =
                    report.force_termination_attempted.saturating_add(1);
                let forced = m4::terminate_owned_process_tree(resource.pid);
                force_termination_status = Some(forced.status);
                remaining = forced.remaining_process_ids;
            }
            let desktop_close = resource
                .desktop_lease
                .take()
                .map(m4::LaunchDesktopLease::close);
            let desktop_cleanup_succeeded =
                desktop_close.as_ref().is_none_or(|close| close.succeeded);
            let desktop_close_name = desktop_close.as_ref().map(|close| close.name.clone());
            let desktop_window_process_ids_before = desktop_close
                .as_ref()
                .map_or_else(Vec::new, |close| close.window_process_ids_before.clone());
            let desktop_window_termination_attempted = desktop_close
                .as_ref()
                .is_some_and(|close| close.window_termination_attempted);
            let desktop_window_termination_status = desktop_close
                .as_ref()
                .and_then(|close| close.window_termination_status.clone());
            let desktop_window_process_ids_after = desktop_close
                .as_ref()
                .map_or_else(Vec::new, |close| close.window_process_ids_after.clone());
            if !desktop_window_process_ids_after.is_empty() {
                remaining.extend(desktop_window_process_ids_after.iter().copied());
                remaining.sort_unstable();
                remaining.dedup();
            }
            if remaining.is_empty() && desktop_cleanup_succeeded {
                report.terminated = report.terminated.saturating_add(1);
            } else {
                report.failed = report.failed.saturating_add(1);
            }
            report.items.push(SessionProcessCleanupItem {
                tool: resource.tool.to_owned(),
                pid: resource.pid,
                resource_id: resource.resource_id,
                launch_target: resource.launch_target,
                registered_at_unix_ms: resource.registered_at_unix_ms,
                process_ids_before: process_ids,
                live_process_ids_before: live_before,
                job_handle_dropped,
                force_termination_status,
                desktop_name: desktop_close_name.or(desktop_name),
                desktop_close_attempted: desktop_close
                    .as_ref()
                    .is_some_and(|close| close.attempted),
                desktop_close_succeeded: desktop_close.as_ref().map(|close| close.succeeded),
                desktop_close_error: desktop_close.and_then(|close| close.error_message),
                desktop_window_process_ids_before,
                desktop_window_termination_attempted,
                desktop_window_termination_status,
                desktop_window_process_ids_after,
                remaining_process_ids_after: remaining,
            });
        }
        report
    }

    fn cleanup_subscriptions(&self, session_id: &str) -> SessionSubscriptionCleanupReport {
        match self.sse_state.subscription_ids_for_session(session_id) {
            Ok(ids_before) => match self.sse_state.cancel_session_subscriptions(session_id) {
                Ok(cancelled) => SessionSubscriptionCleanupReport {
                    owned_before: ids_before.len(),
                    cancelled: cancelled.len(),
                    subscription_ids: cancelled,
                    failed: false,
                    error_code: None,
                    error_message: None,
                },
                Err(error) => SessionSubscriptionCleanupReport {
                    owned_before: ids_before.len(),
                    failed: true,
                    error_code: Some(error.code().to_owned()),
                    error_message: Some(error.message(session_id)),
                    ..SessionSubscriptionCleanupReport::default()
                },
            },
            Err(error) => SessionSubscriptionCleanupReport {
                failed: true,
                error_code: Some(error.code().to_owned()),
                error_message: Some(error.message(session_id)),
                ..SessionSubscriptionCleanupReport::default()
            },
        }
    }

    fn delete_session_store_row(&self, session_id: &str) -> SessionStoreCleanupReport {
        let key = mcp_session_store_key(session_id);
        let key_string = String::from_utf8_lossy(&key).into_owned();
        let db = match session_store_db(&self.m3_state) {
            Ok(db) => db,
            Err(error) => {
                return SessionStoreCleanupReport {
                    key: key_string,
                    failed: true,
                    error_message: Some(error),
                    ..SessionStoreCleanupReport::default()
                };
            }
        };
        let existed_before = match session_store_row_exists(&db, &key) {
            Ok(exists) => exists,
            Err(error) => {
                return SessionStoreCleanupReport {
                    key: key_string,
                    failed: true,
                    error_message: Some(error),
                    ..SessionStoreCleanupReport::default()
                };
            }
        };
        if existed_before && let Err(error) = db.delete_batch(cf::CF_KV, [key.clone()]) {
            return SessionStoreCleanupReport {
                key: key_string,
                existed_before,
                failed: true,
                error_message: Some(error.to_string()),
                ..SessionStoreCleanupReport::default()
            };
        }
        let exists_after = match session_store_row_exists(&db, &key) {
            Ok(exists) => exists,
            Err(error) => {
                return SessionStoreCleanupReport {
                    key: key_string,
                    existed_before,
                    deleted: existed_before,
                    failed: true,
                    error_message: Some(error),
                    ..SessionStoreCleanupReport::default()
                };
            }
        };
        SessionStoreCleanupReport {
            key: key_string,
            existed_before,
            deleted: existed_before && !exists_after,
            exists_after,
            failed: exists_after,
            error_message: exists_after
                .then(|| "session store row still exists after delete".to_owned()),
        }
    }

    fn record_registry_closed(
        &self,
        session_id: &str,
        reason: &str,
    ) -> SessionRegistryCleanupReport {
        match self.session_registry.lock() {
            Ok(mut registry) => {
                registry.record_closed_with_reason(session_id, unix_time_ms_now(), Some(reason));
            }
            Err(_error) => {
                return SessionRegistryCleanupReport {
                    closed_recorded: false,
                    reason_code: reason.to_owned(),
                    failed: true,
                    error_message: Some("session registry lock poisoned".to_owned()),
                };
            }
        }
        SessionRegistryCleanupReport {
            closed_recorded: true,
            reason_code: reason.to_owned(),
            failed: false,
            error_message: None,
        }
    }
}

fn cleanup_shell_jobs(session_id: &str, reason: &str) -> SessionShellCleanupReport {
    match m4::cleanup_shell_jobs_for_session(session_id, reason) {
        Ok(readback) => SessionShellCleanupReport {
            job_root: readback.job_root,
            status_files_read: readback.status_files_read,
            skipped_invalid_job_dirs: readback.skipped_invalid_job_dirs,
            skipped_unreadable_status_files: readback.skipped_unreadable_status_files,
            skipped_foreign_jobs: readback.skipped_foreign_jobs,
            live_jobs_before: readback.live_jobs_before,
            retained_live_jobs: readback.retained_live_jobs,
            termination_attempted: readback.termination_attempted,
            termination_succeeded: readback.termination_succeeded,
            failed: readback.failed,
            job_ids: readback.job_ids,
            remaining_process_ids: readback.remaining_process_ids,
            error_code: None,
            error_message: None,
        },
        Err(error) => SessionShellCleanupReport {
            failed: 1,
            error_code: error
                .data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned),
            error_message: Some(error.message.to_string()),
            ..SessionShellCleanupReport::default()
        },
    }
}

async fn cleanup_session_cdp_targets(
    m3_state: &SharedM3State,
    cdp_target_owners: &SharedCdpTargetOwners,
    session_id: &str,
) -> SessionCdpCleanupReport {
    let mut owned = match remove_session_cdp_target_owners(cdp_target_owners, session_id) {
        Ok(owned) => owned,
        Err(detail) => {
            tracing::error!(
                code = error_codes::TOOL_INTERNAL_ERROR,
                session_id,
                detail = %detail,
                "session lifecycle could not lock CDP target ownership registry"
            );
            return SessionCdpCleanupReport {
                failed: 1,
                error_messages: vec![detail],
                ..SessionCdpCleanupReport::default()
            };
        }
    };
    let memory_owned_before = owned.len();
    let persisted = match super::session_continuity::read_persisted_cdp_target_owners_for_session(
        m3_state, session_id,
    ) {
        Ok(persisted) => persisted,
        Err(detail) => {
            tracing::error!(
                code = error_codes::STORAGE_CORRUPTED,
                session_id,
                detail = %detail,
                "session lifecycle could not read persisted CDP target owner rows"
            );
            return SessionCdpCleanupReport {
                memory_owned_before,
                owned_before: memory_owned_before,
                failed: 1,
                target_ids: owned
                    .iter()
                    .map(|(_owner_key, owner)| owner.cdp_target_id.clone())
                    .collect(),
                error_messages: vec![detail],
                ..SessionCdpCleanupReport::default()
            };
        }
    };
    let persisted_owned_before = persisted.len();
    let mut seen = owned
        .iter()
        .map(|(owner_key, owner)| {
            cdp_cleanup_owner_identity(owner_key, &owner.endpoint, &owner.cdp_target_id)
        })
        .collect::<BTreeSet<_>>();
    for (owner_key, row) in persisted {
        let identity =
            cdp_cleanup_owner_identity(&owner_key, &row.owner.endpoint, &row.owner.cdp_target_id);
        if seen.insert(identity) {
            owned.push((owner_key, row.owner));
        }
    }
    let mut report = SessionCdpCleanupReport {
        memory_owned_before,
        persisted_owned_before,
        owned_before: owned.len(),
        target_ids: owned
            .iter()
            .map(|(_owner_key, owner)| owner.cdp_target_id.clone())
            .collect(),
        ..SessionCdpCleanupReport::default()
    };
    for (owner_key, owner) in owned {
        match close_cdp_target_for_cleanup(&owner.cdp_target_id, &owner).await {
            Ok(close_outcome) => {
                match super::session_continuity::delete_persisted_cdp_target_owner_row(
                    m3_state,
                    &owner_key,
                    &owner.cdp_target_id,
                ) {
                    Ok(deleted) => {
                        if deleted {
                            report.persisted_rows_deleted =
                                report.persisted_rows_deleted.saturating_add(1);
                        }
                    }
                    Err(detail) => {
                        report.failed = report.failed.saturating_add(1);
                        report.error_messages.push(detail.clone());
                        tracing::error!(
                            code = error_codes::STORAGE_CORRUPTED,
                            session_id,
                            hwnd = owner.window_hwnd,
                            endpoint = %owner.endpoint,
                            cdp_target_id = %owner.cdp_target_id,
                            detail = %detail,
                            "session lifecycle closed CDP target but failed to delete persisted owner row"
                        );
                        continue;
                    }
                }
                match close_outcome {
                    CdpCleanupCloseOutcome::Closed => {
                        report.closed = report.closed.saturating_add(1);
                    }
                    CdpCleanupCloseOutcome::AlreadyAbsent => {
                        report.already_absent = report.already_absent.saturating_add(1);
                    }
                    CdpCleanupCloseOutcome::EndpointUnreachable => {
                        report.endpoint_unreachable = report.endpoint_unreachable.saturating_add(1);
                    }
                }
                tracing::info!(
                    code = "MCP_SESSION_CDP_TARGET_CLEANUP",
                    session_id,
                    hwnd = owner.window_hwnd,
                    endpoint = %owner.endpoint,
                    cdp_target_id = %owner.cdp_target_id,
                    close_outcome = close_outcome.as_str(),
                    "readback=Target.closeTarget edge=session_cleanup after=resolved"
                );
            }
            Err(detail) => {
                report.failed = report.failed.saturating_add(1);
                report.error_messages.push(detail.clone());
                tracing::error!(
                    code = error_codes::A11Y_CDP_AXTREE_FAILED,
                    session_id,
                    hwnd = owner.window_hwnd,
                    endpoint = %owner.endpoint,
                    cdp_target_id = %owner.cdp_target_id,
                    detail = %detail,
                    "session lifecycle removed CDP owner but failed to close target"
                );
            }
        }
    }
    report
}

fn cdp_cleanup_owner_identity(owner_key: &str, endpoint: &str, target_id: &str) -> String {
    format!(
        "{}|{}|{}",
        owner_key.trim(),
        endpoint.trim(),
        target_id.trim().to_ascii_lowercase()
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CdpCleanupCloseOutcome {
    Closed,
    AlreadyAbsent,
    EndpointUnreachable,
}

impl CdpCleanupCloseOutcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::AlreadyAbsent => "already_absent",
            Self::EndpointUnreachable => "endpoint_unreachable",
        }
    }
}

fn remove_session_cdp_target_owners(
    cdp_target_owners: &SharedCdpTargetOwners,
    session_id: &str,
) -> Result<Vec<(String, CdpTargetOwner)>, String> {
    let mut guard = cdp_target_owners
        .lock()
        .map_err(|_error| "CDP target ownership registry lock poisoned".to_owned())?;
    let mut owned = Vec::new();
    guard.retain(|target_id, owner| {
        if owner.session_id == session_id {
            owned.push((target_id.clone(), owner.clone()));
            false
        } else {
            true
        }
    });
    Ok(owned)
}

#[cfg(windows)]
async fn close_cdp_target_for_cleanup(
    target_id: &str,
    owner: &CdpTargetOwner,
) -> Result<CdpCleanupCloseOutcome, String> {
    if is_chrome_bridge_endpoint(&owner.endpoint) {
        return crate::chrome_debugger_bridge::close_tab(owner.window_hwnd, target_id)
            .await
            .map(|_closed| CdpCleanupCloseOutcome::Closed)
            .or_else(|error| {
                if chrome_bridge_close_target_already_absent(error.detail(), target_id) {
                    Ok(CdpCleanupCloseOutcome::AlreadyAbsent)
                } else {
                    Err(error.detail().to_owned())
                }
            });
    }
    synapse_a11y::cdp_close_target(&owner.endpoint, target_id)
        .await
        .map(|_closed| CdpCleanupCloseOutcome::Closed)
        .or_else(|error| match error {
            synapse_a11y::A11yError::CdpUnreachable { detail } => {
                tracing::warn!(
                    code = error_codes::A11Y_CDP_UNREACHABLE,
                    hwnd = owner.window_hwnd,
                    endpoint = %owner.endpoint,
                    cdp_target_id = %owner.cdp_target_id,
                    detail = %detail,
                    "session lifecycle reclaimed persisted CDP owner row after owner endpoint became unreachable"
                );
                Ok(CdpCleanupCloseOutcome::EndpointUnreachable)
            }
            other => Err(other.to_string()),
        })
}

#[cfg(windows)]
fn is_chrome_bridge_endpoint(endpoint: &str) -> bool {
    endpoint.starts_with("chrome-extension://")
        && (endpoint.ends_with("/chrome.tabs") || endpoint.ends_with("/chrome.debugger"))
}

#[cfg(windows)]
fn chrome_bridge_close_target_already_absent(detail: &str, target_id: &str) -> bool {
    detail.contains("targetIdHint")
        && detail.contains(target_id)
        && detail.contains("did not match any chrome.tabs tab id")
}

#[cfg(not(windows))]
async fn close_cdp_target_for_cleanup(
    target_id: &str,
    owner: &CdpTargetOwner,
) -> Result<CdpCleanupCloseOutcome, String> {
    Err(format!(
        "CDP target cleanup is only available on Windows; target_id={target_id:?} endpoint={:?}",
        owner.endpoint
    ))
}

fn owned_input_count(snapshot: &synapse_action::SessionInputSnapshot, session_id: &str) -> usize {
    snapshot
        .sessions
        .iter()
        .find(|session| session.session_id == session_id)
        .map_or(0, |session| {
            session.keys.len() + session.mouse_buttons.len() + session.pads.len()
        })
}

fn add_if_stale(
    candidates: &mut BTreeMap<String, &'static str>,
    active_sessions: &BTreeSet<String>,
    session_id: &str,
    reason: &'static str,
) {
    if !active_sessions.contains(session_id) {
        candidates.entry(session_id.to_owned()).or_insert(reason);
    }
}

fn session_target_shutdown_readback(target: &SessionTarget) -> SessionTargetShutdownReadback {
    match target {
        SessionTarget::Window { hwnd } => SessionTargetShutdownReadback::Window { hwnd: *hwnd },
        SessionTarget::Cdp {
            window_hwnd,
            cdp_target_id,
        } => SessionTargetShutdownReadback::Cdp {
            window_hwnd: *window_hwnd,
            cdp_target_id: cdp_target_id.clone(),
        },
    }
}

fn session_cdp_target_owner_readback(
    owner_key: String,
    owner: CdpTargetOwner,
) -> SessionCdpTargetOwnerReadback {
    SessionCdpTargetOwnerReadback {
        owner_key,
        session_id: owner.session_id,
        window_hwnd: owner.window_hwnd,
        endpoint: owner.endpoint,
        cdp_target_id: owner.cdp_target_id,
        requested_url: redact_url_for_public_readback(&owner.requested_url),
        target_url: redact_url_for_public_readback(&owner.target_url),
        created_at_unix_ms: owner.created_at_unix_ms,
    }
}

fn persisted_cdp_target_owner_readbacks_for_session(
    m3_state: &SharedM3State,
    session_id: &str,
) -> Result<Vec<SessionCdpTargetOwnerReadback>, String> {
    let mut owners = super::session_continuity::read_persisted_cdp_target_owners_for_session(
        m3_state, session_id,
    )?
    .into_iter()
    .map(|(owner_key, row)| {
        let mut readback = session_cdp_target_owner_readback(owner_key, row.owner);
        readback.session_id = row.owner_session_id;
        readback
    })
    .collect::<Vec<_>>();
    owners.sort_by(|left, right| left.owner_key.cmp(&right.owner_key));
    Ok(owners)
}

fn duration_millis_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn session_store_db(m3_state: &SharedM3State) -> Result<Arc<Db>, String> {
    let mut state = m3_state.lock().map_err(|_error| {
        "M3 service state lock poisoned during session-store cleanup".to_owned()
    })?;
    state
        .ensure_storage()
        .map_err(|error| format!("open storage for session-store cleanup: {error}"))
}

fn session_store_row_exists(db: &Db, key: &[u8]) -> Result<bool, String> {
    db.scan_cf_prefix(cf::CF_KV, key)
        .map_err(|error| error.to_string())
        .map(|rows| {
            rows.into_iter()
                .any(|(row_key, _value)| row_key.as_slice() == key)
        })
}

fn validate_lifecycle_session_id(session_id: &str) -> Result<(), ErrorData> {
    if session_id.trim().is_empty() {
        return Err(mcp_error(
            error_codes::TOOL_PARAMS_INVALID,
            "session id must not be empty",
        ));
    }
    if session_id.chars().count() > 512 {
        return Err(mcp_error(
            error_codes::TOOL_PARAMS_INVALID,
            "session id must be at most 512 Unicode scalar values",
        ));
    }
    if !session_id.chars().all(|ch| ('!'..='~').contains(&ch)) {
        return Err(mcp_error(
            error_codes::TOOL_PARAMS_INVALID,
            "session id must contain only visible ASCII characters",
        ));
    }
    Ok(())
}

fn session_teardown_error(report: SessionTeardownReport) -> ErrorData {
    ErrorData::new(
        ErrorCode(-32099),
        format!(
            "session teardown for {:?} failed with {} cleanup failure(s)",
            report.session_id, report.failure_count
        ),
        Some(json!({
            "code": error_codes::TOOL_INTERNAL_ERROR,
            "report": report,
        })),
    )
}
