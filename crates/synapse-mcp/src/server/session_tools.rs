//! Cross-session registry MCP tools for multi-agent coordination (#794).
//!
//! The registry is a read model: HTTP lifecycle/heartbeat state is joined with
//! the existing active-target registry and input lease snapshot at read time.
//! It does not gate any action/perception path.

use std::collections::{BTreeMap, BTreeSet};

use rmcp::{RoleServer, model::ErrorCode, service::RequestContext};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use synapse_action::lease;
use synapse_core::error_codes;
use synapse_storage::cf;

use super::{
    ErrorData, Json, Parameters, SessionTarget, SynapseService, TargetWire, mcp_error,
    session_registry::{SessionRegistryRead, unix_time_ms_now},
    target_claims::{self, TargetClaimRead},
    tool, tool_router,
    url_redaction::redact_url_for_public_readback,
};

const SESSION_LIST_SOURCE_OF_TRUTH: &str =
    "MCP session registry + session target, target claim and input lease state";
const SESSION_TARGET_ROW_PREFIX: &str = "mcp/session-target/v1/";
const SESSION_LIST_DEFAULT_LIMIT: usize = 50;
const SESSION_LIST_MAX_LIMIT: usize = 500;
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionListParams {
    /// Include explicitly closed sessions. Live and stale sessions are always
    /// included because stale peers are part of the crash/disconnect readback.
    #[serde(default)]
    #[schemars(default)]
    pub include_closed: bool,
    /// Return only sessions whose registry lifecycle is `live`.
    #[serde(default)]
    #[schemars(default)]
    pub live_only: bool,
    /// Response projection. `compact` is the MCP default to keep orchestrator
    /// reads under response limits; `full` preserves the verbose session rows.
    #[serde(default = "default_session_list_view")]
    #[schemars(default = "default_session_list_view")]
    pub view: SessionListView,
    /// Zero-based cursor into the filtered, sorted session list.
    #[serde(default)]
    #[schemars(default)]
    pub cursor: usize,
    /// Maximum sessions to return. Omit for the default compact page size.
    /// Use `view=full` with an explicit higher limit only when needed.
    #[serde(default)]
    #[schemars(default)]
    pub limit: Option<usize>,
}

impl Default for SessionListParams {
    fn default() -> Self {
        Self {
            include_closed: false,
            live_only: false,
            view: default_session_list_view(),
            cursor: 0,
            limit: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionListView {
    Compact,
    Full,
}

const fn default_session_list_view() -> SessionListView {
    SessionListView::Compact
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionStatusParams {
    /// MCP Streamable HTTP session id to inspect.
    pub session_id: String,
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionEndParams {
    /// Optional explicit session id. Cross-session teardown is restricted to
    /// cleanup-required stale rows.
    #[serde(default)]
    #[schemars(default)]
    pub session_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionOperation {
    List,
}

impl SessionOperation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::List => "list",
        }
    }
}

impl Default for SessionOperation {
    fn default() -> Self {
        default_session_operation()
    }
}

const fn default_session_operation() -> SessionOperation {
    SessionOperation::List
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionParams {
    #[serde(default = "default_session_operation")]
    #[schemars(default = "default_session_operation")]
    pub operation: SessionOperation,
    #[serde(default, flatten)]
    pub list: SessionListParams,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionResponse {
    pub operation: SessionOperation,
    pub source_of_truth: &'static str,
    pub list: SessionListResponse,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionLeaseReadback {
    pub held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session_id: Option<String>,
    pub is_owner: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_at_ms_ago: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renewed_at_ms_ago: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PersistedCdpTargetOwnerReadback {
    pub source_of_truth: String,
    pub row_key: String,
    pub owner_key: String,
    pub owner_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_client_name: Option<String>,
    pub owner_agent_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_started_at_unix_ms: Option<u64>,
    pub stored_at_unix_ms: u64,
    pub target: TargetWire,
    pub window_hwnd: i64,
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chrome_window_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_window_hwnd: Option<i64>,
    pub cdp_target_id: String,
    pub requested_url: String,
    pub target_url: String,
    pub created_at_unix_ms: u64,
    pub target_live: PersistedCdpTargetOwnerLiveReadback,
    pub cleanup_action: String,
    pub recovery_guidance: String,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PersistedCdpTargetOwnerLiveReadback {
    pub source_of_truth: String,
    pub status: String,
    pub stale_orphan: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_error_message: Option<String>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionSummary {
    #[serde(flatten)]
    pub registry: SessionRegistryRead,
    /// Legacy alias for agent_logical_foreground.target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_target: Option<TargetWire>,
    pub agent_logical_foreground: AgentLogicalForegroundReadback,
    pub foreground_lane: ForegroundLaneReadback,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_claims: Vec<TargetClaimRead>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub persisted_cdp_target_owners: Vec<PersistedCdpTargetOwnerReadback>,
    pub lease: SessionLeaseReadback,
    #[serde(default, skip_serializing_if = "SessionAttentionClass::is_none")]
    pub attention_class: SessionAttentionClass,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionListResponse {
    pub now_unix_ms: u64,
    pub stale_after_ms: u64,
    pub view: SessionListView,
    pub include_closed: bool,
    pub live_only: bool,
    pub cursor: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    pub total_count: usize,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_sections: Vec<&'static str>,
    pub human_os_foreground: HumanOsForegroundReadback,
    pub foreground_lane_capacity: ForegroundLaneCapacityReadback,
    pub registry_entry_count: usize,
    pub target_session_count: usize,
    pub returned_count: usize,
    pub input_lease_held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_lease_owner_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compact_sessions: Vec<SessionListCompactRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<SessionSummary>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionListCompactRow {
    pub session_id: String,
    pub agent_kind: String,
    pub lifecycle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    pub transport: String,
    pub last_seen_ms_ago: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reason_code: Option<String>,
    pub agent_logical_foreground_status: String,
    pub foreground_lane_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_lane_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_target_key: Option<String>,
    pub target_claim_count: usize,
    pub persisted_cdp_target_owner_count: usize,
    pub lease_is_owner: bool,
    #[serde(default, skip_serializing_if = "SessionAttentionClass::is_none")]
    pub attention_class: SessionAttentionClass,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionAttentionClass {
    #[default]
    None,
    /// The session is gone but still owns a target, claim, lease or tab.
    CleanupRequired,
}

impl SessionAttentionClass {
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

#[derive(Clone, Copy, Debug)]
struct SessionListOptions {
    include_closed: bool,
    live_only: bool,
    view: SessionListView,
    cursor: usize,
    limit: Option<usize>,
}

impl SessionListOptions {
    fn from_tool_params(params: SessionListParams) -> Result<Self, ErrorData> {
        let limit = params.limit.unwrap_or(SESSION_LIST_DEFAULT_LIMIT);
        if limit == 0 {
            return Err(mcp_error(
                error_codes::TOOL_PARAMS_INVALID,
                "session_list limit must be greater than zero",
            ));
        }
        if limit > SESSION_LIST_MAX_LIMIT {
            return Err(mcp_error(
                error_codes::TOOL_PARAMS_INVALID,
                format!("session_list limit must be <= {SESSION_LIST_MAX_LIMIT}, got {limit}"),
            ));
        }
        Ok(Self {
            include_closed: params.include_closed,
            live_only: params.live_only,
            view: params.view,
            cursor: params.cursor,
            limit: Some(limit),
        })
    }

    const fn full_internal(include_closed: bool) -> Self {
        Self {
            include_closed,
            live_only: false,
            view: SessionListView::Full,
            cursor: 0,
            limit: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionStatusResponse {
    pub now_unix_ms: u64,
    pub stale_after_ms: u64,
    pub human_os_foreground: HumanOsForegroundReadback,
    pub found: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionSummary>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentLogicalForegroundReadback {
    pub source_of_truth: String,
    pub session_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TargetWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persisted_row_key: Option<String>,
    pub no_human_os_foreground_fallback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForegroundLaneReadback {
    pub source_of_truth: String,
    pub session_id: String,
    pub status: String,
    pub capacity_model: String,
    pub capacity_exhausted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TargetWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_claim: Option<TargetClaimRead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session_id: Option<String>,
    pub explicit_real_foreground_lease: bool,
    pub no_human_os_foreground_fallback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForegroundLaneCapacityReadback {
    pub source_of_truth: &'static str,
    pub capacity_model: &'static str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_lane_pool_limit: Option<usize>,
    pub active_agent_logical_foreground_count: usize,
    pub active_foreground_lane_count: usize,
    pub claimed_target_lane_count: usize,
    pub explicit_real_foreground_lease_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_daemon_lane_slots: Option<usize>,
    pub capacity_exhausted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exhausted_reason: Option<String>,
    pub target_backed_lane_kinds: Vec<&'static str>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HumanOsForegroundReadback {
    pub source_of_truth: &'static str,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_error_message: Option<String>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionEndResponse {
    pub report: crate::server::session_lifecycle::SessionTeardownReport,
}

#[tool_router(router = session_tool_router, vis = "pub(super)")]
impl SynapseService {
    #[tool(
        description = "Public session facade. operation=list reads the MCP session registry joined with session-target rows, target claims, agent logical foreground, input lease, and compact pagination. Unknown operations fail schema validation; this facade is read-only and never ends sessions."
    )]
    pub async fn session(
        &self,
        params: Parameters<SessionParams>,
    ) -> Result<Json<SessionResponse>, ErrorData> {
        let params = params.0;
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "session",
            operation = params.operation.as_str(),
            "tool.invocation kind=session"
        );
        match params.operation {
            SessionOperation::List => Ok(Json(SessionResponse {
                operation: SessionOperation::List,
                source_of_truth: SESSION_LIST_SOURCE_OF_TRUTH,
                list: self.session_list_impl_with_options(SessionListOptions::from_tool_params(
                    params.list,
                )?)?,
            })),
        }
    }

    #[tool(
        description = "List MCP sessions as a non-blocking cross-session read model. Defaults to a compact paginated projection for orchestrators; pass view=full and explicit include_* flags for verbose diagnostics. Supports include_closed, live_only, cursor, and limit. Stale sessions are reported unless filtered; agent logical foreground never falls back to the human OS foreground."
    )]
    pub async fn session_list(
        &self,
        params: Parameters<SessionListParams>,
    ) -> Result<Json<SessionListResponse>, ErrorData> {
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "session_list",
            "tool.invocation kind=session_list"
        );
        self.session_list_impl_with_options(SessionListOptions::from_tool_params(params.0)?)
            .map(Json)
    }

    #[tool(
        description = "Return one MCP session's registry row joined with agent_logical_foreground, foreground_lane, human_os_foreground, target claims, and input-lease state. Unknown sessions return found=false instead of blocking or scanning external state; missing agent logical foreground is reported explicitly and never replaced with the human OS foreground."
    )]
    pub async fn session_status(
        &self,
        params: Parameters<SessionStatusParams>,
        _request_context: RequestContext<RoleServer>,
    ) -> Result<Json<SessionStatusResponse>, ErrorData> {
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "session_status",
            "tool.invocation kind=session_status"
        );
        validate_session_id(&params.0.session_id)?;
        self.session_status_impl(&params.0.session_id).map(Json)
    }

    #[tool(
        description = "Explicitly end this MCP session and atomically reclaim all resources owned by it: held inputs, input lease, active target, virtual clipboard buffer, CDP targets, durable shell jobs, launched process resources, event subscriptions, persisted session row, and registry lifecycle. The optional session_id may target this caller's session, or a stale/non-live cleanup_required session; live peers fail closed."
    )]
    pub async fn session_end(
        &self,
        params: Parameters<SessionEndParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<SessionEndResponse>, ErrorData> {
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "session_end",
            "tool.invocation kind=session_end"
        );
        let current_session_id = super::context::mcp_session_id_from_request_context(
            &request_context,
        )?
        .ok_or_else(|| {
            mcp_error(
                error_codes::HTTP_SESSION_INVALID,
                "session_end requires an MCP session id",
            )
        })?;
        let params = params.0;
        let requested_session_id = params.session_id.clone();
        let target_session_id = match requested_session_id.clone() {
            Some(session_id) => {
                validate_session_id(&session_id)?;
                if session_id != current_session_id {
                    let status = self.session_status_impl(&session_id)?;
                    ensure_cross_session_cleanup_allowed(
                        &current_session_id,
                        &session_id,
                        &status,
                    )?;
                }
                session_id
            }
            None => current_session_id.clone(),
        };
        let command_payload = json!({
            "requested_session_id": &requested_session_id,
            "target_session_id": &target_session_id,
        });
        let command_before = json!({
            "source_of_truth": "session lifecycle registry, input lease, target/session-owned resources",
            "target_session_id": &target_session_id,
            "session_status": self.session_status_impl(&target_session_id).ok(),
        });
        self.command_audit_intent(super::command_audit::CommandAuditInput::mcp(
            "session_end",
            "kill",
            Some(current_session_id.clone()),
            Some(target_session_id.clone()),
            command_payload.clone(),
            command_before.clone(),
            Value::Null,
            "pending",
        ))?;
        let lifecycle = self.session_lifecycle_state()?;
        let report = match lifecycle
            .teardown_session(&target_session_id, "explicit_session_end")
            .await
        {
            Ok(report) => report,
            Err(error) => {
                self.command_audit_final(
                    super::command_audit::CommandAuditInput::mcp(
                        "session_end",
                        "kill",
                        Some(current_session_id.clone()),
                        Some(target_session_id.clone()),
                        command_payload,
                        command_before,
                        json!({
                            "source_of_truth": "session lifecycle registry, input lease, target/session-owned resources",
                            "session_status": self.session_status_impl(&target_session_id).ok(),
                        }),
                        "error",
                    )
                    .with_error(super::command_audit::command_audit_error_from_error_data(
                        &error,
                    )),
                )?;
                return Err(error);
            }
        };
        self.command_audit_final(super::command_audit::CommandAuditInput::mcp(
            "session_end",
            "kill",
            Some(current_session_id.clone()),
            Some(target_session_id.clone()),
            command_payload,
            command_before,
            json!({
                "source_of_truth": "session lifecycle registry, input lease, target/session-owned resources",
                "report": &report,
                "session_status": self.session_status_impl(&target_session_id).ok(),
            }),
            "ok",
        ))?;
        Ok(Json(SessionEndResponse { report }))
    }
}

impl SynapseService {
    pub(crate) fn session_list_impl(
        &self,
        include_closed: bool,
    ) -> Result<SessionListResponse, ErrorData> {
        self.session_list_impl_with_options(SessionListOptions::full_internal(include_closed))
    }

    fn session_list_impl_with_options(
        &self,
        options: SessionListOptions,
    ) -> Result<SessionListResponse, ErrorData> {
        let now_unix_ms = unix_time_ms_now();
        let (registry_reads, stale_after_ms, registry_entry_count) =
            self.session_registry_reads(now_unix_ms)?;
        let memory_targets = self.session_targets()?;
        let persisted_target_session_ids = self.persisted_session_target_session_ids()?;
        let persisted_cdp_owner_session_ids = self.persisted_cdp_target_owner_session_ids()?;
        let persisted_cdp_owners_by_session =
            self.persisted_cdp_target_owner_readbacks_by_session(&persisted_cdp_owner_session_ids)?;
        let all_target_claims = self.target_claim_status_snapshot()?.claims;
        let target_claims_by_owner = target_claim_reads_by_owner(&all_target_claims);
        let lease_status = lease::status();
        let mut session_ids = registry_reads
            .keys()
            .chain(memory_targets.keys())
            .chain(persisted_target_session_ids.iter())
            .chain(persisted_cdp_owner_session_ids.iter())
            .chain(target_claims_by_owner.keys())
            .cloned()
            .collect::<BTreeSet<_>>();
        if let Some(owner) = lease_status.owner_session_id.as_ref() {
            session_ids.insert(owner.clone());
        }
        let mut targets = BTreeMap::new();
        for session_id in &session_ids {
            if let Some(target) = self.agent_logical_foreground_read_model(session_id)? {
                targets.insert(session_id.clone(), target);
            }
        }
        let mut sessions = Vec::new();
        for session_id in session_ids {
            let persisted_cdp_target_owners = persisted_cdp_owners_by_session
                .get(&session_id)
                .cloned()
                .unwrap_or_default();
            let Some(mut summary) = build_session_summary(
                &session_id,
                registry_reads.get(&session_id).cloned(),
                targets.get(&session_id).cloned(),
                target_claims_by_owner
                    .get(&session_id)
                    .cloned()
                    .unwrap_or_default(),
                &all_target_claims,
                &lease_status,
                now_unix_ms,
                stale_after_ms,
                !persisted_cdp_target_owners.is_empty(),
            ) else {
                continue;
            };
            summary.persisted_cdp_target_owners = persisted_cdp_target_owners;
            if !options.include_closed && summary.registry.lifecycle == "closed" {
                continue;
            }
            if options.live_only && summary.registry.lifecycle != "live" {
                continue;
            }
            sessions.push(summary);
        }
        sessions.sort_by(|a, b| a.registry.session_id.cmp(&b.registry.session_id));
        let total_count = sessions.len();
        let cursor = options.cursor.min(total_count);
        let end = options
            .limit
            .map(|limit| cursor.saturating_add(limit).min(total_count))
            .unwrap_or(total_count);
        let page_sessions = sessions[cursor..end].to_vec();
        let returned_count = page_sessions.len();
        let has_more = end < total_count;
        let next_cursor = has_more.then_some(end);
        let foreground_lane_capacity =
            build_foreground_lane_capacity(&sessions, &all_target_claims, &lease_status);
        let compact_sessions = if options.view == SessionListView::Compact {
            page_sessions.iter().map(compact_session_row).collect()
        } else {
            Vec::new()
        };
        let full_sessions = if options.view == SessionListView::Full {
            page_sessions
        } else {
            Vec::new()
        };
        let mut omitted_sections = Vec::new();
        if options.view == SessionListView::Compact {
            omitted_sections.push("sessions");
        } else {
            omitted_sections.push("compact_sessions");
        }
        Ok(SessionListResponse {
            now_unix_ms,
            stale_after_ms,
            view: options.view,
            include_closed: options.include_closed,
            live_only: options.live_only,
            cursor,
            limit: options.limit,
            total_count,
            has_more,
            next_cursor,
            omitted_sections,
            human_os_foreground: self.human_os_foreground_readback(),
            foreground_lane_capacity,
            registry_entry_count,
            target_session_count: targets.len(),
            returned_count,
            input_lease_held: lease_status.held,
            input_lease_owner_session_id: lease_status.owner_session_id,
            compact_sessions,
            sessions: full_sessions,
        })
    }

    pub(crate) fn session_status_impl(
        &self,
        session_id: &str,
    ) -> Result<SessionStatusResponse, ErrorData> {
        let now_unix_ms = unix_time_ms_now();
        let (registry_reads, stale_after_ms, _registry_entry_count) =
            self.session_registry_reads(now_unix_ms)?;
        let active_target = self.agent_logical_foreground_read_model(session_id)?;
        let all_target_claims = self.target_claim_status_snapshot()?.claims;
        let target_claims = target_claim_reads_by_owner(&all_target_claims)
            .remove(session_id)
            .unwrap_or_default();
        let persisted_cdp_target_owners =
            self.persisted_cdp_target_owner_readbacks_for_session(session_id)?;
        let has_persisted_cdp_owner = !persisted_cdp_target_owners.is_empty();
        let lease_status = lease::status();
        let mut session = build_session_summary(
            session_id,
            registry_reads.get(session_id).cloned(),
            active_target,
            target_claims,
            &all_target_claims,
            &lease_status,
            now_unix_ms,
            stale_after_ms,
            has_persisted_cdp_owner,
        );
        if let Some(summary) = session.as_mut() {
            summary.persisted_cdp_target_owners = persisted_cdp_target_owners;
        }
        Ok(SessionStatusResponse {
            now_unix_ms,
            stale_after_ms,
            human_os_foreground: self.human_os_foreground_readback(),
            found: session.is_some(),
            session,
        })
    }

    fn session_registry_reads(
        &self,
        now_unix_ms: u64,
    ) -> Result<(BTreeMap<String, SessionRegistryRead>, u64, usize), ErrorData> {
        let guard = self.session_registry_ref().lock().map_err(|_error| {
            mcp_error(
                error_codes::TOOL_INTERNAL_ERROR,
                "session registry lock poisoned",
            )
        })?;
        let stale_after_ms = guard.stale_after_ms();
        let reads = guard
            .reads(now_unix_ms)
            .into_iter()
            .map(|entry| (entry.session_id.clone(), entry))
            .collect::<BTreeMap<_, _>>();
        let count = reads.len();
        drop(guard);
        Ok((reads, stale_after_ms, count))
    }

    fn session_targets(&self) -> Result<BTreeMap<String, SessionTarget>, ErrorData> {
        let guard = self.session_targets_ref().lock().map_err(|_error| {
            mcp_error(
                error_codes::TOOL_INTERNAL_ERROR,
                "session target registry lock poisoned",
            )
        })?;
        let targets = guard
            .iter()
            .map(|(session_id, target)| (session_id.clone(), target.clone()))
            .collect::<BTreeMap<_, _>>();
        drop(guard);
        Ok(targets)
    }

    pub(crate) fn agent_logical_foreground_read_model(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionTarget>, ErrorData> {
        if let Some(target) = self.memory_session_target(session_id)? {
            return Ok(Some(target));
        }
        self.persisted_session_target_read_model(session_id)
    }

    fn persisted_session_target_session_ids(&self) -> Result<BTreeSet<String>, ErrorData> {
        let db = self.m3_storage()?;
        let rows = db
            .scan_cf_prefix(cf::CF_SESSIONS, SESSION_TARGET_ROW_PREFIX.as_bytes())
            .map_err(|error| mcp_error(error.code(), error.to_string()))?;
        let mut session_ids = BTreeSet::new();
        for (row_key, _value) in rows {
            if let Some(session_id) = session_id_from_target_row_key(&row_key)? {
                session_ids.insert(session_id);
            }
        }
        Ok(session_ids)
    }

    fn persisted_cdp_target_owner_readbacks_by_session(
        &self,
        session_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, Vec<PersistedCdpTargetOwnerReadback>>, ErrorData> {
        let mut by_session = BTreeMap::new();
        for session_id in session_ids {
            let readbacks = self.persisted_cdp_target_owner_readbacks_for_session(session_id)?;
            if !readbacks.is_empty() {
                by_session.insert(session_id.clone(), readbacks);
            }
        }
        Ok(by_session)
    }

    fn persisted_cdp_target_owner_readbacks_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<PersistedCdpTargetOwnerReadback>, ErrorData> {
        let m3_state = self.m3_state_handle();
        let rows = super::session_continuity::read_persisted_cdp_target_owners_for_session(
            &m3_state, session_id,
        )
        .map_err(|detail| {
            mcp_error(
                error_codes::STORAGE_CORRUPTED,
                format!(
                    "read persisted CDP target owner rows for session {session_id:?}: {detail}"
                ),
            )
        })?;
        Ok(rows
            .into_iter()
            .map(|(owner_key, row)| persisted_cdp_target_owner_readback(owner_key, row))
            .collect())
    }

    pub(crate) fn human_os_foreground_readback(&self) -> HumanOsForegroundReadback {
        match self.current_audit_foreground() {
            Ok(foreground) => HumanOsForegroundReadback {
                source_of_truth: "GetForegroundWindow + foreground process/window context; human OS foreground only",
                status: "observed".to_owned(),
                hwnd: Some(foreground.hwnd),
                pid: Some(foreground.pid),
                process_name: Some(foreground.process_name),
                process_path: Some(foreground.process_path),
                window_title: Some(foreground.window_title),
                read_error_code: None,
                read_error_message: None,
            },
            Err(error) => HumanOsForegroundReadback {
                source_of_truth: "GetForegroundWindow + foreground process/window context; human OS foreground only",
                status: "read_error".to_owned(),
                hwnd: None,
                pid: None,
                process_name: None,
                process_path: None,
                window_title: None,
                read_error_code: error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("code"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                read_error_message: Some(error.message.to_string()),
            },
        }
    }
}

fn persisted_cdp_target_owner_readback(
    owner_key: String,
    row: super::session_continuity::PersistedCdpTargetOwner,
) -> PersistedCdpTargetOwnerReadback {
    let row_key = super::session_continuity::persisted_cdp_target_owner_row_key_string(
        &owner_key,
        &row.owner.cdp_target_id,
    );
    let target_live =
        persisted_cdp_target_owner_live_readback(row.owner.window_hwnd, &row.owner.cdp_target_id);
    let stale_orphan = target_live.stale_orphan;
    let cleanup_action = if stale_orphan {
        format!(
            "stale_orphan: session list is read-only and did not delete this row; public close/cleanup may delete CF_SESSIONS:{row_key} only after a separate Chrome bridge tabs.query/readback proves target {} is absent",
            row.owner.cdp_target_id
        )
    } else {
        format!(
            "call session_end with session_id={} while the Chrome bridge is healthy; browser_tabs/cdp_close_tab recovery requires an exact target_claim, active CDP session target, or exact explicit CDP target authority",
            row.owner_session_id
        )
    };
    let recovery_guidance = if stale_orphan {
        "row points at an absent or unreadable browser window; do not silently drop it from read-only session list. Retry public close only with the exact original window_hwnd/cdp_target_id after Chrome bridge readback is available, or leave the row visible for forensic storage cleanup."
            .to_owned()
    } else {
        "durable owner row remains until cleanup closes the tab or proves it already absent; use the already-open authenticated Chrome bridge, never foreground the human browser or launch a second Chrome profile"
            .to_owned()
    };
    PersistedCdpTargetOwnerReadback {
        source_of_truth: format!("CF_SESSIONS:{row_key}"),
        row_key,
        owner_key,
        owner_session_id: row.owner_session_id.clone(),
        owner_client_name: row.owner_client_name,
        owner_agent_kind: row.owner_agent_kind,
        owner_started_at_unix_ms: row.owner_started_at_unix_ms,
        stored_at_unix_ms: row.stored_at_unix_ms,
        target: TargetWire::Cdp {
            window_hwnd: row.owner.window_hwnd,
            cdp_target_id: row.owner.cdp_target_id.clone(),
        },
        window_hwnd: row.owner.window_hwnd,
        endpoint: row.owner.endpoint,
        chrome_window_id: row.owner.chrome_window_id,
        capture_window_hwnd: row.owner.capture_window_hwnd,
        cdp_target_id: row.owner.cdp_target_id,
        requested_url: redact_url_for_public_readback(&row.owner.requested_url),
        target_url: redact_url_for_public_readback(&row.owner.target_url),
        created_at_unix_ms: row.owner.created_at_unix_ms,
        target_live,
        cleanup_action,
        recovery_guidance,
    }
}

fn persisted_cdp_target_owner_live_readback(
    window_hwnd: i64,
    _cdp_target_id: &str,
) -> PersistedCdpTargetOwnerLiveReadback {
    match super::m1_tools::validate_target_window(window_hwnd) {
        Ok((window_title, process_name)) => PersistedCdpTargetOwnerLiveReadback {
            source_of_truth:
                "synapse_capture::validate_hwnd + UI foreground_context for owner window; target existence is not checked by read-only session list"
                    .to_owned(),
            status: "window_present_target_not_checked".to_owned(),
            stale_orphan: false,
            window_title: Some(window_title),
            process_name: Some(process_name),
            read_error_code: None,
            read_error_message: None,
        },
        Err(error) => PersistedCdpTargetOwnerLiveReadback {
            source_of_truth:
                "synapse_capture::validate_hwnd + UI foreground_context for owner window"
                    .to_owned(),
            status: "window_absent_or_unreadable".to_owned(),
            stale_orphan: true,
            window_title: None,
            process_name: None,
            read_error_code: error
                .data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            read_error_message: Some(error.message.to_string()),
        },
    }
}

fn compact_session_row(summary: &SessionSummary) -> SessionListCompactRow {
    SessionListCompactRow {
        session_id: summary.registry.session_id.clone(),
        agent_kind: summary.registry.agent_kind.clone(),
        lifecycle: summary.registry.lifecycle.clone(),
        client_name: summary.registry.client_name.clone(),
        transport: summary.registry.transport.clone(),
        last_seen_ms_ago: summary.registry.last_seen_ms_ago,
        last_action: summary.registry.last_action.clone(),
        last_reason_code: summary.registry.last_reason_code.clone(),
        agent_logical_foreground_status: summary.agent_logical_foreground.status.clone(),
        foreground_lane_status: summary.foreground_lane.status.clone(),
        foreground_lane_kind: summary.foreground_lane.lane_kind.clone(),
        foreground_target_key: summary.foreground_lane.target_key.clone(),
        target_claim_count: summary.target_claims.len(),
        persisted_cdp_target_owner_count: summary.persisted_cdp_target_owners.len(),
        lease_is_owner: summary.lease.is_owner,
        attention_class: summary.attention_class,
    }
}

fn build_session_summary(
    session_id: &str,
    registry: Option<SessionRegistryRead>,
    active_target: Option<SessionTarget>,
    target_claims: Vec<TargetClaimRead>,
    all_target_claims: &[TargetClaimRead],
    lease_status: &synapse_action::LeaseStatus,
    now_unix_ms: u64,
    stale_after_ms: u64,
    has_persisted_cdp_owner: bool,
) -> Option<SessionSummary> {
    let active_target_wire = active_target.as_ref().map(session_target_wire);
    let registry = registry.or_else(|| {
        (active_target_wire.is_some()
            || !target_claims.is_empty()
            || lease_status.owner_session_id.as_deref() == Some(session_id)
            || has_persisted_cdp_owner)
            .then(|| synthetic_registry_read(session_id, now_unix_ms, stale_after_ms))
    })?;
    let lease = SessionLeaseReadback {
        held: lease_status.held,
        owner_session_id: lease_status.owner_session_id.clone(),
        is_owner: lease_status.owner_session_id.as_deref() == Some(session_id),
        acquired_at_ms_ago: lease_status.acquired_at_ms_ago,
        renewed_at_ms_ago: lease_status.renewed_at_ms_ago,
        ttl_ms: lease_status.ttl_ms,
        expires_in_ms: lease_status.expires_in_ms,
    };
    let owns_cleanup_resource = active_target.is_some()
        || !target_claims.is_empty()
        || lease.is_owner
        || has_persisted_cdp_owner;
    let attention_class = if registry.lifecycle != "live" && owns_cleanup_resource {
        SessionAttentionClass::CleanupRequired
    } else {
        SessionAttentionClass::None
    };
    Some(SessionSummary {
        registry,
        active_target: active_target_wire,
        agent_logical_foreground: build_agent_logical_foreground(
            session_id,
            active_target.as_ref(),
        ),
        foreground_lane: build_foreground_lane(
            session_id,
            active_target.as_ref(),
            all_target_claims,
            lease_status,
        ),
        target_claims,
        persisted_cdp_target_owners: Vec::new(),
        lease,
        attention_class,
    })
}

fn ensure_cross_session_cleanup_allowed(
    current_session_id: &str,
    requested_session_id: &str,
    status: &SessionStatusResponse,
) -> Result<(), ErrorData> {
    let Some(summary) = status.session.as_ref() else {
        return Err(ErrorData::new(
            ErrorCode(-32099),
            "session_end cross-session cleanup target was not found",
            Some(json!({
                "code": error_codes::TOOL_PARAMS_INVALID,
                "current_session_id": current_session_id,
                "requested_session_id": requested_session_id,
                "required_attention_class": "cleanup_required",
            })),
        ));
    };
    if summary.registry.lifecycle != "live"
        && summary.attention_class == SessionAttentionClass::CleanupRequired
    {
        return Ok(());
    }
    Err(ErrorData::new(
        ErrorCode(-32099),
        "session_end cross-session cleanup is allowed only for non-live cleanup_required sessions",
        Some(json!({
            "code": error_codes::TOOL_PARAMS_INVALID,
            "current_session_id": current_session_id,
            "requested_session_id": requested_session_id,
            "target_lifecycle": summary.registry.lifecycle,
            "target_attention_class": summary.attention_class,
            "required": "non-live cleanup_required",
        })),
    ))
}

fn target_claim_reads_by_owner(
    claims: &[TargetClaimRead],
) -> BTreeMap<String, Vec<TargetClaimRead>> {
    let mut by_owner = BTreeMap::new();
    for claim in claims {
        by_owner
            .entry(claim.owner_session_id.clone())
            .or_insert_with(Vec::new)
            .push(claim.clone());
    }
    by_owner
}

fn build_agent_logical_foreground(
    session_id: &str,
    active_target: Option<&SessionTarget>,
) -> AgentLogicalForegroundReadback {
    let persisted_row_key = session_target_row_key(session_id);
    match active_target {
        Some(target) => AgentLogicalForegroundReadback {
            source_of_truth: format!(
                "CF_SESSIONS row {persisted_row_key} + daemon session target registry; never human OS foreground fallback"
            ),
            session_id: session_id.to_owned(),
            status: "set".to_owned(),
            target: Some(session_target_wire(target)),
            persisted_row_key: Some(persisted_row_key),
            no_human_os_foreground_fallback: true,
            missing_reason: None,
        },
        None => AgentLogicalForegroundReadback {
            source_of_truth: format!(
                "CF_SESSIONS row {persisted_row_key} + daemon session target registry; never human OS foreground fallback"
            ),
            session_id: session_id.to_owned(),
            status: "missing".to_owned(),
            target: None,
            persisted_row_key: Some(persisted_row_key),
            no_human_os_foreground_fallback: true,
            missing_reason: Some("no session-owned logical foreground target is set".to_owned()),
        },
    }
}

fn build_foreground_lane(
    session_id: &str,
    active_target: Option<&SessionTarget>,
    all_target_claims: &[TargetClaimRead],
    lease_status: &synapse_action::LeaseStatus,
) -> ForegroundLaneReadback {
    if let Some(target) = active_target {
        let target_key = target_claims::target_key(target);
        let target_claim = all_target_claims
            .iter()
            .find(|claim| claim.target_key == target_key)
            .cloned();
        let owner_session_id = target_claim
            .as_ref()
            .map(|claim| claim.owner_session_id.clone())
            .unwrap_or_else(|| session_id.to_owned());
        let status = match target_claim.as_ref() {
            Some(claim) if claim.owner_session_id != session_id => "conflicting_owner",
            Some(_) => "claimed_by_session",
            None => "unclaimed_session_target",
        };
        return ForegroundLaneReadback {
            source_of_truth: "daemon session target registry + CF_SESSIONS session-target row + daemon target-claim registry + synapse_action input lease".to_owned(),
            session_id: session_id.to_owned(),
            status: status.to_owned(),
            capacity_model: "target_owned_lane_not_daemon_pool_limited".to_owned(),
            capacity_exhausted: false,
            lane_kind: Some(match target {
                SessionTarget::Window { .. } => "owned_window_target".to_owned(),
                SessionTarget::Cdp { .. } => "owned_chrome_tab_target".to_owned(),
            }),
            target_key: Some(target_key),
            target: Some(session_target_wire(target)),
            target_claim,
            owner_session_id: Some(owner_session_id),
            explicit_real_foreground_lease: false,
            no_human_os_foreground_fallback: true,
            missing_reason: None,
        };
    }

    if lease_status.owner_session_id.as_deref() == Some(session_id) {
        return ForegroundLaneReadback {
            source_of_truth:
                "synapse_action input lease; explicit real OS foreground lease only, no implicit fallback"
                    .to_owned(),
            session_id: session_id.to_owned(),
            status: "explicit_real_foreground_lease".to_owned(),
            capacity_model: "serialized_real_os_foreground_singleton".to_owned(),
            capacity_exhausted: false,
            lane_kind: Some("real_os_foreground_lease".to_owned()),
            target_key: None,
            target: None,
            target_claim: None,
            owner_session_id: Some(session_id.to_owned()),
            explicit_real_foreground_lease: true,
            no_human_os_foreground_fallback: true,
            missing_reason: None,
        };
    }

    ForegroundLaneReadback {
        source_of_truth:
            "CF_SESSIONS session-target row + daemon session target registry + synapse_action input lease"
                .to_owned(),
        session_id: session_id.to_owned(),
        status: "missing".to_owned(),
        capacity_model: "no_lane_acquired".to_owned(),
        capacity_exhausted: false,
        lane_kind: None,
        target_key: None,
        target: None,
        target_claim: None,
        owner_session_id: None,
        explicit_real_foreground_lease: false,
        no_human_os_foreground_fallback: true,
        missing_reason: Some(
            "no agent logical foreground target and no explicit real foreground lease".to_owned(),
        ),
    }
}

fn build_foreground_lane_capacity(
    sessions: &[SessionSummary],
    all_target_claims: &[TargetClaimRead],
    lease_status: &synapse_action::LeaseStatus,
) -> ForegroundLaneCapacityReadback {
    let active_agent_logical_foreground_count = sessions
        .iter()
        .filter(|session| session.agent_logical_foreground.status == "set")
        .count();
    let active_foreground_lane_count = sessions
        .iter()
        .filter(|session| session.foreground_lane.status != "missing")
        .count();
    let explicit_real_foreground_lease_count = usize::from(lease_status.held);

    ForegroundLaneCapacityReadback {
        source_of_truth: "session_list read model over CF_SESSIONS session-target rows, daemon session target registry, daemon target-claim registry, and synapse_action input lease",
        capacity_model: "target_owned_lanes_not_daemon_pool_limited; real_os_foreground_lease_is_singleton_break_glass",
        daemon_lane_pool_limit: None,
        active_agent_logical_foreground_count,
        active_foreground_lane_count,
        claimed_target_lane_count: all_target_claims.len(),
        explicit_real_foreground_lease_count,
        remaining_daemon_lane_slots: None,
        capacity_exhausted: false,
        exhausted_reason: None,
        target_backed_lane_kinds: vec!["owned_window_target", "owned_chrome_tab_target"],
    }
}

fn session_target_row_key(session_id: &str) -> String {
    format!("{SESSION_TARGET_ROW_PREFIX}{session_id}")
}

fn session_id_from_target_row_key(row_key: &[u8]) -> Result<Option<String>, ErrorData> {
    let key = std::str::from_utf8(row_key).map_err(|error| {
        mcp_error(
            error_codes::STORAGE_CORRUPTED,
            format!("CF_SESSIONS session-target row key is not UTF-8: {error}"),
        )
    })?;
    let Some(session_id) = key.strip_prefix(SESSION_TARGET_ROW_PREFIX) else {
        return Ok(None);
    };
    if session_id.is_empty()
        || session_id.chars().count() > 512
        || !session_id.chars().all(|ch| ('!'..='~').contains(&ch))
    {
        return Err(mcp_error(
            error_codes::STORAGE_CORRUPTED,
            format!("CF_SESSIONS session-target row key has invalid session id: {key}"),
        ));
    }
    Ok(Some(session_id.to_owned()))
}

fn synthetic_registry_read(
    session_id: &str,
    now_unix_ms: u64,
    stale_after_ms: u64,
) -> SessionRegistryRead {
    SessionRegistryRead {
        session_id: session_id.to_owned(),
        transport: "unknown".to_owned(),
        client_name: None,
        client_version: None,
        protocol_version: None,
        agent_kind: "unknown".to_owned(),
        lifecycle: "unregistered".to_owned(),
        started_at_unix_ms: now_unix_ms,
        last_seen_unix_ms: now_unix_ms,
        last_seen_ms_ago: 0,
        stale_after_ms,
        closed_at_unix_ms: None,
        last_action: None,
        last_reason_code: None,
    }
}

fn session_target_wire(target: &SessionTarget) -> TargetWire {
    match target {
        SessionTarget::Window { hwnd } => TargetWire::Window { window_hwnd: *hwnd },
        SessionTarget::Cdp {
            window_hwnd,
            cdp_target_id,
        } => TargetWire::Cdp {
            window_hwnd: *window_hwnd,
            cdp_target_id: cdp_target_id.clone(),
        },
    }
}

pub(crate) fn validate_session_id(session_id: &str) -> Result<(), ErrorData> {
    if session_id.trim().is_empty() {
        return Err(ErrorData::new(
            ErrorCode(-32099),
            "session_id must not be empty",
            Some(json!({"code": error_codes::TOOL_PARAMS_INVALID})),
        ));
    }
    if session_id.chars().count() > 512 {
        return Err(ErrorData::new(
            ErrorCode(-32099),
            "session_id must be at most 512 Unicode scalar values",
            Some(json!({"code": error_codes::TOOL_PARAMS_INVALID})),
        ));
    }
    if !session_id.chars().all(|ch| ('!'..='~').contains(&ch)) {
        return Err(ErrorData::new(
            ErrorCode(-32099),
            "session_id must contain only visible ASCII characters",
            Some(json!({"code": error_codes::TOOL_PARAMS_INVALID})),
        ));
    }
    Ok(())
}
