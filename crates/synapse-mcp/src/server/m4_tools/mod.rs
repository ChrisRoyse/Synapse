use super::{
    ActComboParams, ActComboResponse, ActLaunchParams, ActLaunchResponse,
    ActRunShellCancelResponse, ActRunShellJobIdParams, ActRunShellParams, ActRunShellResponse,
    ActRunShellStartParams, ActRunShellStartResponse, ActRunShellStatusParams,
    ActRunShellStatusResponse, ErrorData, Json, LaunchWindowState, Parameters,
    RunShellAuthorization, ShellExecutionContext, SynapseService, assign_owned_process_job,
    authorize_run_shell, authorize_run_shell_start, cancel_shell_job, execute_combo_with_boundary,
    launch_for_session_with_boundary, launch_process_history_row, launch_process_history_row_key,
    launch_request_details, mcp_error, prepare_run_shell_params_for_context,
    prepare_run_shell_start_params_for_context, required_combo_permissions,
    run_authorized_shell_with_boundary, run_shell_idempotency_completed_row,
    run_shell_idempotency_replay, run_shell_idempotency_reservation_row,
    run_shell_idempotency_row_key, run_shell_request_details, run_shell_start_request_details,
    shell_execution_context_for_session, shell_job_status,
    start_authorized_shell_job_with_boundary, tool, tool_router, validate_run_shell_execution_plan,
};

use std::{collections::BTreeMap, sync::Arc};

use rmcp::{RoleServer, model::ErrorCode, service::RequestContext};
use serde_json::{Map, Value, json};
use synapse_core::error_codes;
use synapse_storage::{cf, decode_json};

use crate::m4::ActRunShellExecutionMode;

const SHELL_FACADE_SOURCE_OF_TRUTH: &str = "%LOCALAPPDATA%\\Synapse\\shell-jobs + %LOCALAPPDATA%\\Synapse\\shell-sessions + daemon-tool-events.jsonl";
const PROCESS_FACADE_SOURCE_OF_TRUTH: &str = "live OS process table + CF_PROCESS_HISTORY";
const PROCESS_LIST_DEFAULT_LIMIT: usize = 100;
const PROCESS_LIST_MAX_LIMIT: usize = 1000;
const PROCESS_HISTORY_DEFAULT_LIMIT: usize = 20;
const PROCESS_HISTORY_MAX_LIMIT: usize = 200;

mod changes;
mod facade;
mod types;

pub use self::changes::{FileChanges, WatchFiles};
#[allow(clippy::wildcard_imports)]
use self::facade::*;
pub(super) use self::types::shell_input_schema;
pub use self::types::*;
fn ensure_m4_physical_mutation_boundary(
    preflight: &super::action_preflight::ActionPreflightReadback,
    stage: &'static str,
) -> Result<(), ErrorData> {
    crate::server::operator_panic_boundary::ensure_mcp_mutation(stage)?;
    preflight.ensure_operator_panic_boundary(stage)
}

fn action_preflight_cleanup_error(
    error: ErrorData,
    stage: &'static str,
    cleanup: Value,
) -> ErrorData {
    let mut data = match error.data {
        Some(Value::Object(data)) => data,
        Some(original_data) => {
            let mut data = serde_json::Map::new();
            data.insert("original_data".to_owned(), original_data);
            data
        }
        None => serde_json::Map::new(),
    };
    data.insert("physical_mutation_boundary_stage".to_owned(), json!(stage));
    data.insert("physical_mutation_cleanup".to_owned(), cleanup);
    ErrorData::new(
        error.code,
        error.message.to_string(),
        Some(Value::Object(data)),
    )
}

fn shell_operator_panic_cancel_verified(response: &ActRunShellCancelResponse) -> bool {
    shell_operator_panic_cleanup_verified(
        &response.remaining_process_ids,
        response.status.running,
        response.remote_process_scope.remote_cleanup_required,
        response.remote_process_scope.remote_cleanup_verified,
    )
}

fn shell_operator_panic_cleanup_verified(
    remaining_process_ids: &[u32],
    running: bool,
    remote_cleanup_required: bool,
    remote_cleanup_verified: bool,
) -> bool {
    remaining_process_ids.is_empty()
        && !running
        && (!remote_cleanup_required || remote_cleanup_verified)
}

/// Whether a background job has ended, read from its own status file.
async fn shell_job_finished(job_id: &str, session_id: &str) -> Result<bool, String> {
    let params = ActRunShellStatusParams {
        job_id: job_id.to_owned(),
        tail_bytes: 0,
    };
    shell_job_status_blocking(params, session_id.to_owned(), "watch_files")
        .await
        .map(|status| !status.running)
        .map_err(|error| error.message.to_string())
}

async fn start_watch(params: &mut ShellParams) -> Result<Option<changes::Watch>, ErrorData> {
    match params.watch_files.take() {
        Some(watch) => changes::Watch::start(watch, params.working_dir.clone())
            .await
            .map(Some),
        None => Ok(None),
    }
}

#[tool_router(router = m4_tool_router, vis = "pub(super)")]
impl SynapseService {
    #[tool(
        description = "Execute a timed one-shot sequence of act_press key steps only; use act_stroke for continuous mouse motion/path execution"
    )]
    pub async fn act_combo(
        &self,
        params: Parameters<ActComboParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<ActComboResponse>, ErrorData> {
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "act_combo",
            step_count = params.0.steps.len(),
            "tool.invocation kind=act_combo"
        );
        let required = required_combo_permissions(&params.0)?;
        self.require_m3_permissions("act_combo", &required)?;
        let preflight = match self.ensure_supported_use_allows_action("act_combo") {
            Ok(preflight) => preflight,
            Err(error) => {
                self.audit_action_denied_for_request("act_combo", &error, &request_context);
                return Err(error);
            }
        };
        self.refresh_reflex_audit_context()?;
        self.audit_action_started_for_request("act_combo", &request_context)?;
        let runtime = self.reflex_runtime()?;
        let runtime_for_cleanup = runtime.clone();
        let boundary = |stage| ensure_m4_physical_mutation_boundary(&preflight, stage);
        let mut result = execute_combo_with_boundary(runtime, params.0, &boundary).await;
        if let Ok(response) = &result
            && let Err(error) = boundary("act_combo_immediately_after_reflex_schedule")
        {
            let (cleanup, cleanup_verified) = match runtime_for_cleanup.lock() {
                Ok(mut runtime) => match runtime.cancel(&response.combo_id) {
                    Ok(outcome) => (json!({ "cancel_outcome": format!("{outcome:?}") }), true),
                    Err(cancel_error) => (
                        json!({
                            "cancel_error_code": cancel_error.code(),
                            "cancel_error": cancel_error.to_string(),
                        }),
                        false,
                    ),
                },
                Err(_error) => (
                    json!({
                        "cancel_error_code": error_codes::TOOL_INTERNAL_ERROR,
                        "cancel_error": "reflex runtime lock poisoned while cancelling operator-panic-superseded act_combo",
                    }),
                    false,
                ),
            };
            let drain = if cleanup_verified {
                None
            } else {
                synapse_action::record_operator_panic_safety_incident();
                Some(
                    self.drain_state_handle()
                        .mark_draining("operator_panic_act_combo_cleanup_unverified"),
                )
            };
            result = Err(action_preflight_cleanup_error(
                error,
                "act_combo_immediately_after_reflex_schedule",
                json!({
                    "cleanup": cleanup,
                    "cleanup_verified": cleanup_verified,
                    "drain": drain,
                }),
            ));
        }
        self.audit_action_result_for_request("act_combo", &result, &request_context)?;
        result.map(Json)
    }

    #[tool(
        description = "Facade for shell execution. operation=run executes an allowlisted child process; start creates a durable shell job with artifact paths and uses timeout_ms as the durable lifetime cap; status reads persisted job/output state; cancel terminates the exact durable job and returns before/after readback. durable_timeout_ms, execution_mode, and idempotency_key are run-only fields and are invalid for start/status/cancel. Pass watch_files on run/start to get back the files the command added, edited or deleted, with those outside may_change marked; for a background job the list comes with its status once it ends.",
        input_schema = shell_input_schema()
    )]
    pub async fn shell(
        &self,
        params: Parameters<ShellParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<ShellFacadeResponse>, ErrorData> {
        let mut params = params.0;
        let operation = params.operation;
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "shell",
            operation = operation.as_str(),
            "tool.invocation kind=shell"
        );
        match operation {
            ShellOperation::Run => {
                let watch = start_watch(&mut params).await?;
                let session_id =
                    super::context::mcp_session_id_from_request_context(&request_context)?;
                let low_params = shell_run_params(params)?;
                let source_id = low_params.command.clone();
                let response = self
                    .act_run_shell(Parameters(low_params), request_context)
                    .await
                    .map_err(|error| {
                        shell_facade_delegate_error(
                            operation,
                            source_id,
                            error,
                            "inspect the shell command policy, executable path, and job artifacts before retrying",
                        )
                    })?
                    .0;
                let file_changes = match (watch, &response.job_id, session_id) {
                    (Some(watch), Some(job_id), Some(session_id)) if response.backgrounded => {
                        watch.finish_with_job(job_id.clone(), session_id);
                        None
                    }
                    (Some(watch), ..) => Some(watch.finish().await?),
                    (None, ..) => None,
                };
                Ok(Json(ShellFacadeResponse {
                    operation,
                    source_of_truth: SHELL_FACADE_SOURCE_OF_TRUTH.to_owned(),
                    file_changes,
                    file_changes_pending: false,
                    run: Some(response),
                    start: None,
                    status: None,
                    cancel: None,
                }))
            }
            ShellOperation::Start => {
                let watch = start_watch(&mut params).await?;
                let session_id =
                    super::context::mcp_session_id_from_request_context(&request_context)?;
                let low_params = shell_start_params(params)?;
                let source_id = low_params.command.clone();
                let response = self
                    .act_run_shell_start(Parameters(low_params), request_context)
                    .await
                    .map_err(|error| {
                        shell_facade_delegate_error(
                            operation,
                            source_id,
                            error,
                            "inspect the durable shell command policy and job artifact root before retrying",
                        )
                    })?
                    .0;
                if let (Some(watch), Some(session_id)) = (watch, session_id) {
                    watch.finish_with_job(response.job.job_id.clone(), session_id);
                }
                Ok(Json(ShellFacadeResponse {
                    operation,
                    source_of_truth: SHELL_FACADE_SOURCE_OF_TRUTH.to_owned(),
                    file_changes: None,
                    file_changes_pending: false,
                    run: None,
                    start: Some(response),
                    status: None,
                    cancel: None,
                }))
            }
            ShellOperation::Status => {
                let low_params = shell_status_params(params)?;
                let source_id = low_params.job_id.clone();
                let response = self
                    .act_run_shell_status(Parameters(low_params), request_context)
                    .await
                    .map_err(|error| {
                        shell_facade_delegate_error(
                            operation,
                            source_id,
                            error,
                            "provide an exact job_id owned by this MCP session and inspect the job status file",
                        )
                    })?
                    .0;
                let job_id = response.job.job_id.as_str();
                let ready = response.running || changes::job_report_ready(job_id).await;
                Ok(Json(ShellFacadeResponse {
                    operation,
                    source_of_truth: SHELL_FACADE_SOURCE_OF_TRUTH.to_owned(),
                    file_changes: changes::job_report(job_id, response.running)?,
                    file_changes_pending: !ready,
                    run: None,
                    start: None,
                    status: Some(response),
                    cancel: None,
                }))
            }
            ShellOperation::Cancel => {
                let low_params = shell_cancel_params(params)?;
                let source_id = low_params.job_id.clone();
                let response = self
                    .act_run_shell_cancel(Parameters(low_params), request_context)
                    .await
                    .map_err(|error| {
                        shell_facade_delegate_error(
                            operation,
                            source_id,
                            error,
                            "provide an exact live job_id owned by this MCP session and inspect before/after status",
                        )
                    })?
                    .0;
                Ok(Json(ShellFacadeResponse {
                    operation,
                    source_of_truth: SHELL_FACADE_SOURCE_OF_TRUTH.to_owned(),
                    file_changes: None,
                    file_changes_pending: false,
                    run: None,
                    start: None,
                    status: None,
                    cancel: Some(response),
                }))
            }
        }
    }

    #[tool(
        description = "Facade for process capability. operation=list reads the live OS process table; launch delegates to the audited process launcher and records CF_PROCESS_HISTORY; history reads decoded CF_PROCESS_HISTORY rows for launch readback."
    )]
    pub async fn process(
        &self,
        params: Parameters<ProcessParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<ProcessFacadeResponse>, ErrorData> {
        let params = params.0;
        let operation = params.operation;
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "process",
            operation = operation.as_str(),
            "tool.invocation kind=process"
        );
        match operation {
            ProcessOperation::List => {
                let response = process_list_response(&params)?;
                Ok(Json(ProcessFacadeResponse {
                    operation,
                    source_of_truth: PROCESS_FACADE_SOURCE_OF_TRUTH.to_owned(),
                    launch: None,
                    processes: Some(response),
                    history: None,
                }))
            }
            ProcessOperation::Launch => {
                let low_params = process_launch_params(params)?;
                let source_id = low_params.target.clone();
                let response = self
                    .act_launch(Parameters(low_params), request_context)
                    .await
                    .map_err(|error| {
                        process_facade_delegate_error(
                            operation,
                            source_id,
                            error,
                            "fix the target executable/path or launch policy, then verify CF_PROCESS_HISTORY and the process table",
                        )
                    })?
                    .0;
                Ok(Json(ProcessFacadeResponse {
                    operation,
                    source_of_truth: PROCESS_FACADE_SOURCE_OF_TRUTH.to_owned(),
                    launch: Some(response),
                    processes: None,
                    history: None,
                }))
            }
            ProcessOperation::History => {
                let response = process_history_response(self, &params)?;
                Ok(Json(ProcessFacadeResponse {
                    operation,
                    source_of_truth: PROCESS_FACADE_SOURCE_OF_TRUTH.to_owned(),
                    launch: None,
                    processes: None,
                    history: Some(response),
                }))
            }
        }
    }

    #[tool(
        description = "Run an allowlisted executable child process. command is an executable path/name only; pass flags and shell snippets in args, using an explicit shell executable when shell syntax is required. Do not use this to launch headed Playwright/Chromium automation: Synapse refuses direct or shell-wrapped Chrome/Playwright remote-debugging launches that can surface Chrome debugger/automation banners and shift browser layout. Use the existing authenticated Chrome through cdp_* / target_act / browser_* tools, or act_launch with Synapse-injected isolated CDP flags. execution_mode controls routing: auto preserves compatibility and backgrounds when timeout_ms exceeds the inline await limit, inline waits only while timeout_ms fits inside the MCP client-call budget and otherwise returns a durable job handle, durable returns a job handle immediately. durable_timeout_ms is an explicit durable job lifetime cap only when a durable/background job is created; it is ignored when execution completes inline. Omit it for an unbounded durable job. Poll act_run_shell_status and cancel with act_run_shell_cancel."
    )]
    pub async fn act_run_shell(
        &self,
        params: Parameters<ActRunShellParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<ActRunShellResponse>, ErrorData> {
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "act_run_shell",
            command = %params.0.command,
            "tool.invocation kind=act_run_shell"
        );
        let preflight = match self.ensure_supported_use_allows_action("act_run_shell") {
            Ok(preflight) => preflight,
            Err(error) => {
                self.audit_action_denied_for_request("act_run_shell", &error, &request_context);
                return Err(error);
            }
        };
        let raw_params = params.0;
        let session_id = require_shell_session_id(&request_context)?;
        let shell_context = shell_execution_context_for_session(&session_id)?;
        let params = prepare_run_shell_params_for_context(raw_params, &shell_context)?;
        let command_payload =
            run_shell_request_details(&params, self.m4_config.run_shell_inline_await_limit_ms());
        let command_before = json!({
            "source_of_truth": "durable shell registry/log files or inline child process",
            "session_id": &session_id,
            "execution_mode": params.execution_mode.as_str(),
        });
        self.command_audit_intent(super::command_audit::CommandAuditInput::mcp(
            "act_run_shell",
            "shell_run",
            Some(session_id.clone()),
            Some(session_id.clone()),
            command_payload.clone(),
            command_before.clone(),
            Value::Null,
            "pending",
        ))?;
        self.audit_action_started_with_details_for_session(
            "act_run_shell",
            &command_payload,
            &session_id,
        )?;
        let mut result = match authorize_run_shell(&self.m4_config, &params) {
            Ok(authorization) => {
                run_shell_with_idempotency(
                    self,
                    params,
                    authorization,
                    self.m4_config.run_shell_inline_await_limit_ms(),
                    Some(&shell_context),
                    &preflight,
                )
                .await
            }
            Err(error) => Err(error),
        };
        if let Ok(response) = &result
            && let Err(error) =
                ensure_m4_physical_mutation_boundary(&preflight, "act_run_shell_after_execution")
        {
            let cleanup = cleanup_shell_job_after_operator_panic(
                self,
                response.job_id.as_deref(),
                &session_id,
                "act_run_shell_after_execution",
            )
            .await;
            result = Err(action_preflight_cleanup_error(
                error,
                "act_run_shell_after_execution",
                cleanup,
            ));
        }
        match &result {
            Ok(response) => self.command_audit_final(
                super::command_audit::CommandAuditInput::mcp(
                    "act_run_shell",
                    "shell_run",
                    Some(session_id.clone()),
                    Some(session_id.clone()),
                    command_payload,
                    command_before,
                    json!({
                        "source_of_truth": "durable shell registry/log files or inline child process",
                        "response": response,
                    }),
                    "ok",
                ),
            )?,
            Err(error) => self.command_audit_final(
                super::command_audit::CommandAuditInput::mcp(
                    "act_run_shell",
                    "shell_run",
                    Some(session_id.clone()),
                    Some(session_id.clone()),
                    command_payload,
                    command_before,
                    json!({
                        "source_of_truth": "durable shell registry/log files or inline child process",
                    }),
                    "error",
                )
                .with_error(super::command_audit::command_audit_error_from_error_data(error)),
            )?,
        };
        self.audit_action_result_for_session("act_run_shell", &result, &session_id)?;
        result.map(Json)
    }

    #[tool(
        description = "Start an allowlisted executable as a durable background shell job. Do not use this to launch headed Playwright/Chromium automation: Synapse refuses direct or shell-wrapped Chrome/Playwright remote-debugging launches that can surface Chrome debugger/automation banners and shift browser layout. Use existing authenticated Chrome via cdp_* / target_act / browser_* tools, or act_launch with Synapse-injected isolated CDP flags. Returns immediately with a job id plus status/stdout/stderr file paths. Omitting timeout_ms leaves the durable job unbounded until normal exit, explicit act_run_shell_cancel, or session cleanup; providing timeout_ms is an explicit lifetime cap for that job only."
    )]
    pub async fn act_run_shell_start(
        &self,
        params: Parameters<ActRunShellStartParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<ActRunShellStartResponse>, ErrorData> {
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "act_run_shell_start",
            command = %params.0.command,
            "tool.invocation kind=act_run_shell_start"
        );
        let preflight = match self.ensure_supported_use_allows_action("act_run_shell") {
            Ok(preflight) => preflight,
            Err(error) => {
                self.audit_action_denied_for_request(
                    "act_run_shell_start",
                    &error,
                    &request_context,
                );
                return Err(error);
            }
        };
        let raw_params = params.0;
        let session_id = require_shell_session_id(&request_context)?;
        let shell_context = shell_execution_context_for_session(&session_id)?;
        let params = prepare_run_shell_start_params_for_context(raw_params, &shell_context)?;
        let command_payload = run_shell_start_request_details(&params);
        let command_before = json!({
            "source_of_truth": "durable shell registry/log files/process table",
            "session_id": &session_id,
            "job_id": &params.job_id,
        });
        self.command_audit_intent(super::command_audit::CommandAuditInput::mcp(
            "act_run_shell_start",
            "shell_spawn",
            Some(session_id.clone()),
            Some(session_id.clone()),
            command_payload.clone(),
            command_before.clone(),
            Value::Null,
            "pending",
        ))?;
        self.audit_action_started_with_details_for_session(
            "act_run_shell_start",
            &command_payload,
            &session_id,
        )?;
        let boundary = |stage| ensure_m4_physical_mutation_boundary(&preflight, stage);
        let mut result = match authorize_run_shell_start(&self.m4_config, &params) {
            Ok(authorization) => start_authorized_shell_job_with_boundary(
                params,
                &authorization,
                Some(&shell_context),
                &boundary,
            ),
            Err(error) => Err(error),
        };
        if let Ok(response) = &result
            && let Err(error) = boundary("act_run_shell_start_after_process_launch")
        {
            let cleanup = cleanup_shell_job_after_operator_panic(
                self,
                Some(&response.job.job_id),
                &session_id,
                "act_run_shell_start_after_process_launch",
            )
            .await;
            result = Err(action_preflight_cleanup_error(
                error,
                "act_run_shell_start_after_process_launch",
                cleanup,
            ));
        }
        match &result {
            Ok(response) => {
                self.command_audit_final(super::command_audit::CommandAuditInput::mcp(
                    "act_run_shell_start",
                    "shell_spawn",
                    Some(session_id.clone()),
                    Some(session_id.clone()),
                    command_payload,
                    command_before,
                    json!({
                        "source_of_truth": "durable shell registry/log files/process table",
                        "response": response,
                    }),
                    "ok",
                ))?
            }
            Err(error) => self.command_audit_final(
                super::command_audit::CommandAuditInput::mcp(
                    "act_run_shell_start",
                    "shell_spawn",
                    Some(session_id.clone()),
                    Some(session_id.clone()),
                    command_payload,
                    command_before,
                    json!({
                        "source_of_truth": "durable shell registry/log files/process table",
                    }),
                    "error",
                )
                .with_error(
                    super::command_audit::command_audit_error_from_error_data(error),
                ),
            )?,
        };
        self.audit_action_result_for_session("act_run_shell_start", &result, &session_id)?;
        result.map(Json)
    }

    #[tool(
        description = "Read durable background shell job status, no-output/stall diagnostics, process-tree summary, SSH/SCP/SFTP transfer hints, and tails of persisted stdout/stderr logs by job id. This is a separate source-of-truth readback and does not wait for the process to finish."
    )]
    pub async fn act_run_shell_status(
        &self,
        params: Parameters<ActRunShellStatusParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<ActRunShellStatusResponse>, ErrorData> {
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "act_run_shell_status",
            job_id = %params.0.job_id,
            "tool.invocation kind=act_run_shell_status"
        );
        if let Err(error) = self.ensure_supported_use_allows_shell_observe_or_cancel() {
            self.audit_action_denied_for_request("act_run_shell_status", &error, &request_context);
            return Err(error);
        }
        let params = params.0;
        let session_id = require_shell_session_id(&request_context)?;
        self.audit_action_started_with_details_for_session(
            "act_run_shell_status",
            &json!({
                "job_id": &params.job_id,
                "tail_bytes": params.tail_bytes,
                "session_id": &session_id,
            }),
            &session_id,
        )?;
        let result =
            shell_job_status_blocking(params, session_id.clone(), "act_run_shell_status").await;
        self.audit_action_result_for_session("act_run_shell_status", &result, &session_id)?;
        result.map(Json)
    }

    #[tool(
        description = "Cancel a durable background shell job by exact job id, terminating the recorded local job-owned process tree and returning status/log/process readback. Direct SSH jobs with a tracked remote pid/process-group attempt bounded remote cleanup and report whether that cleanup was verified; untracked SSH modes fail closed with the remote cleanup handle/status marked unverified."
    )]
    pub async fn act_run_shell_cancel(
        &self,
        params: Parameters<ActRunShellJobIdParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<ActRunShellCancelResponse>, ErrorData> {
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "act_run_shell_cancel",
            job_id = %params.0.job_id,
            "tool.invocation kind=act_run_shell_cancel"
        );
        if let Err(error) = self.ensure_supported_use_allows_shell_observe_or_cancel() {
            self.audit_action_denied_for_request("act_run_shell_cancel", &error, &request_context);
            return Err(error);
        }
        let params = params.0;
        let session_id = require_shell_session_id(&request_context)?;
        let before_status = shell_job_status_blocking(
            ActRunShellStatusParams {
                job_id: params.job_id.clone(),
                tail_bytes: 1024,
            },
            session_id.clone(),
            "act_run_shell_cancel.before_status",
        )
        .await;
        let command_payload = json!({
            "job_id": &params.job_id,
            "session_id": &session_id,
        });
        let command_before = json!({
            "source_of_truth": "durable shell registry/log files/process table",
            "status_readback": before_status.as_ref().ok(),
            "status_error": before_status.as_ref().err().map(|error| json!({
                "code": error.data.as_ref().and_then(|data| data.get("code")).and_then(Value::as_str),
                "message": error.message.to_string(),
            })),
        });
        self.command_audit_intent(super::command_audit::CommandAuditInput::mcp(
            "act_run_shell_cancel",
            "kill",
            Some(session_id.clone()),
            Some(session_id.clone()),
            command_payload.clone(),
            command_before.clone(),
            Value::Null,
            "pending",
        ))?;
        self.audit_action_started_with_details_for_session(
            "act_run_shell_cancel",
            &command_payload,
            &session_id,
        )?;
        let result = cancel_shell_job_blocking(params.clone(), session_id.clone()).await;
        let after_status = shell_job_status_blocking(
            ActRunShellStatusParams {
                job_id: params.job_id.clone(),
                tail_bytes: 1024,
            },
            session_id.clone(),
            "act_run_shell_cancel.after_status",
        )
        .await;
        match &result {
            Ok(response) => self.command_audit_final(
                super::command_audit::CommandAuditInput::mcp(
                    "act_run_shell_cancel",
                    "kill",
                    Some(session_id.clone()),
                    Some(session_id.clone()),
                    command_payload,
                    command_before,
                    json!({
                        "source_of_truth": "durable shell registry/log files/process table",
                        "response": response,
                        "status_readback": after_status.as_ref().ok(),
                        "status_error": after_status.as_ref().err().map(|error| json!({
                            "code": error.data.as_ref().and_then(|data| data.get("code")).and_then(Value::as_str),
                            "message": error.message.to_string(),
                        })),
                    }),
                    "ok",
                ),
            )?,
            Err(error) => self.command_audit_final(
                super::command_audit::CommandAuditInput::mcp(
                    "act_run_shell_cancel",
                    "kill",
                    Some(session_id.clone()),
                    Some(session_id.clone()),
                    command_payload,
                    command_before,
                    json!({
                        "source_of_truth": "durable shell registry/log files/process table",
                        "status_readback": after_status.as_ref().ok(),
                        "status_error": after_status.as_ref().err().map(|error| json!({
                            "code": error.data.as_ref().and_then(|data| data.get("code")).and_then(Value::as_str),
                            "message": error.message.to_string(),
                        })),
                    }),
                    "error",
                )
                .with_error(super::command_audit::command_audit_error_from_error_data(error)),
            )?,
        };
        self.audit_action_result_for_session("act_run_shell_cancel", &result, &session_id)?;
        result.map(Json)
    }

    #[tool(
        description = "Launch an allowlisted local process, optionally on a session-owned hidden desktop, and optionally wait for a visible-desktop window when no desktop override is used"
    )]
    pub async fn act_launch(
        &self,
        params: Parameters<ActLaunchParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<ActLaunchResponse>, ErrorData> {
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = "act_launch",
            target = %params.0.target,
            "tool.invocation kind=act_launch"
        );
        let preflight = match self.ensure_supported_use_allows_action("act_launch") {
            Ok(preflight) => preflight,
            Err(error) => {
                self.audit_action_denied_for_request("act_launch", &error, &request_context);
                return Err(error);
            }
        };
        let params = params.0;
        let session_id = super::context::mcp_session_id_from_request_context(&request_context)?;
        self.act_launch_for_session_id(params, session_id, &preflight)
            .await
            .map(Json)
    }
}

impl SynapseService {}

impl SynapseService {
    pub(super) async fn act_launch_for_session_id(
        &self,
        params: ActLaunchParams,
        session_id: Option<String>,
        preflight: &super::action_preflight::ActionPreflightReadback,
    ) -> Result<ActLaunchResponse, ErrorData> {
        let command_payload = launch_request_details(&params);
        let command_before = json!({
            "source_of_truth": "process table plus CF_PROCESS_HISTORY/session lifecycle resources",
            "session_id": &session_id,
        });
        self.command_audit_intent(super::command_audit::CommandAuditInput::mcp(
            "act_launch",
            "spawn",
            session_id.clone(),
            session_id.clone(),
            command_payload.clone(),
            command_before.clone(),
            Value::Null,
            "pending",
        ))?;
        if let Some(session_id) = session_id.as_deref() {
            self.audit_action_started_with_details_for_session(
                "act_launch",
                &command_payload,
                session_id,
            )?;
        } else {
            self.audit_action_started_with_details("act_launch", &command_payload)?;
        }
        let boundary = |stage| ensure_m4_physical_mutation_boundary(preflight, stage);
        let result = match launch_for_session_with_boundary(
            &self.m4_config,
            params.clone(),
            session_id.as_deref(),
            &boundary,
        )
        .await
        {
            Ok(mut outcome) => {
                let response = outcome.response.clone();
                if let Err(error) = boundary("act_launch_after_low_level_launch") {
                    let cleanup = crate::m4::terminate_owned_process_tree(response.pid);
                    let cleanup_verified = cleanup.remaining_process_ids.is_empty();
                    let drain = if cleanup_verified {
                        None
                    } else {
                        synapse_action::record_operator_panic_safety_incident();
                        Some(
                            self.drain_state_handle()
                                .mark_draining("operator_panic_act_launch_cleanup_unverified"),
                        )
                    };
                    return Err(action_preflight_cleanup_error(
                        error,
                        "act_launch_after_low_level_launch",
                        json!({
                            "source_of_truth": "exact launched process tree + separate process-table readback",
                            "pid": response.pid,
                            "termination": cleanup,
                            "cleanup_verified": cleanup_verified,
                            "drain": drain,
                        }),
                    ));
                }
                let process_job = if session_id.is_some() {
                    match assign_owned_process_job(response.pid, "act_launch", None) {
                        Ok(process_job) => Some(process_job),
                        Err(error) => {
                            let cleanup = crate::m4::terminate_owned_process_tree(response.pid);
                            return Err(launch_lifecycle_tool_error(
                                "act_launch spawned the process but failed to assign a session process job; exact spawned PID cleanup was attempted",
                                json!({
                                    "code": error_codes::TOOL_INTERNAL_ERROR,
                                    "reason": "process_job_assign_failed",
                                    "pid": response.pid,
                                    "source_error": error.message,
                                    "cleanup": cleanup,
                                }),
                            ));
                        }
                    }
                } else {
                    None
                };
                if let Err(error) = record_launch_process_history(self, &params, &response) {
                    let cleanup = crate::m4::terminate_owned_process_tree(response.pid);
                    return Err(launch_lifecycle_tool_error(
                        "act_launch spawned the process but failed to record process history; exact spawned PID cleanup was attempted",
                        json!({
                            "code": error_codes::TOOL_INTERNAL_ERROR,
                            "reason": "process_history_record_failed",
                            "pid": response.pid,
                            "source_error": error.message,
                            "cleanup": cleanup,
                        }),
                    ));
                }
                if let (Some(session_id), Some(process_job)) = (session_id.clone(), process_job) {
                    if let Err(error) = self.register_session_process_resource(
                        super::session_lifecycle::SessionProcessResource::new(
                            session_id,
                            "act_launch",
                            response.pid,
                            None,
                            params.target.clone(),
                            process_job,
                        )
                        .with_desktop_lease(outcome.desktop_lease.take()),
                    ) {
                        let cleanup = crate::m4::terminate_owned_process_tree(response.pid);
                        return Err(launch_lifecycle_tool_error(
                            "act_launch spawned the process but failed to register the session process resource; exact spawned PID cleanup was attempted",
                            json!({
                                "code": error_codes::TOOL_INTERNAL_ERROR,
                                "reason": "session_process_register_failed",
                                "pid": response.pid,
                                "source_error": error.message,
                                "cleanup": cleanup,
                            }),
                        ));
                    }
                }
                Ok(response)
            }
            Err(error) => Err(error),
        };
        match &result {
            Ok(response) => self.command_audit_final(
                super::command_audit::CommandAuditInput::mcp(
                    "act_launch",
                    "spawn",
                    session_id.clone(),
                    session_id.clone(),
                    command_payload,
                    command_before,
                    json!({
                        "source_of_truth": "process table plus CF_PROCESS_HISTORY/session lifecycle resources",
                        "response": response,
                    }),
                    "ok",
                ),
            )?,
            Err(error) => self.command_audit_final(
                super::command_audit::CommandAuditInput::mcp(
                    "act_launch",
                    "spawn",
                    session_id.clone(),
                    session_id.clone(),
                    command_payload,
                    command_before,
                    json!({
                        "source_of_truth": "process table plus CF_PROCESS_HISTORY/session lifecycle resources",
                    }),
                    "error",
                )
                .with_error(super::command_audit::command_audit_error_from_error_data(error)),
            )?,
        };
        if let Some(session_id) = session_id.as_deref() {
            self.audit_action_result_for_session("act_launch", &result, session_id)?;
        } else {
            self.audit_action_result("act_launch", &result)?;
        }
        result
    }
}

fn record_launch_process_history(
    service: &SynapseService,
    params: &ActLaunchParams,
    response: &ActLaunchResponse,
) -> Result<(), ErrorData> {
    let row = launch_process_history_row(params, response)?;
    let row_key = launch_process_history_row_key(response);
    let runtime = service.reflex_runtime()?;
    let runtime = runtime.lock().map_err(|_error| {
        mcp_error(
            synapse_core::error_codes::TOOL_INTERNAL_ERROR,
            "reflex runtime lock poisoned while recording act_launch process history",
        )
    })?;
    runtime
        .storage_put_process_history_rows(vec![(row_key, row)])
        .map_err(|error| mcp_error(error.code(), error.to_string()))
}

fn require_shell_session_id(
    request_context: &RequestContext<RoleServer>,
) -> Result<String, ErrorData> {
    super::context::mcp_session_id_from_request_context(request_context)?.ok_or_else(|| {
        mcp_error(
            error_codes::HTTP_SESSION_INVALID,
            "act_run_shell tools require an MCP session id (run the daemon in HTTP mode so each agent has its own Mcp-Session-Id)",
        )
    })
}

async fn shell_job_status_blocking(
    params: ActRunShellStatusParams,
    session_id: String,
    tool: &'static str,
) -> Result<ActRunShellStatusResponse, ErrorData> {
    tokio::task::spawn_blocking(move || shell_job_status(&params, Some(&session_id)))
        .await
        .map_err(|error| blocking_worker_join_error(tool, error))?
}

async fn cancel_shell_job_blocking(
    params: ActRunShellJobIdParams,
    session_id: String,
) -> Result<ActRunShellCancelResponse, ErrorData> {
    tokio::task::spawn_blocking(move || cancel_shell_job(&params, Some(&session_id)))
        .await
        .map_err(|error| blocking_worker_join_error("act_run_shell_cancel", error))?
}

async fn cleanup_shell_job_after_operator_panic(
    service: &SynapseService,
    job_id: Option<&str>,
    session_id: &str,
    stage: &'static str,
) -> Value {
    let Some(job_id) = job_id else {
        return json!({
            "source_of_truth": "inline shell response (child already exited and was reaped)",
            "stage": stage,
            "cleanup_verified": true,
            "cancel_attempted": false,
        });
    };
    let cancel = cancel_shell_job_blocking(
        ActRunShellJobIdParams {
            job_id: job_id.to_owned(),
        },
        session_id.to_owned(),
    )
    .await;
    let cleanup_verified = cancel
        .as_ref()
        .is_ok_and(shell_operator_panic_cancel_verified);
    let drain = if cleanup_verified {
        None
    } else {
        synapse_action::record_operator_panic_safety_incident();
        Some(
            service
                .drain_state_handle()
                .mark_draining("operator_panic_shell_cleanup_unverified"),
        )
    };
    json!({
        "source_of_truth": "durable shell status + identity-bound local process tree + remote cleanup readback",
        "stage": stage,
        "job_id": job_id,
        "cancel": cancel,
        "cleanup_verified": cleanup_verified,
        "drain": drain,
    })
}

fn blocking_worker_join_error(tool: &str, error: tokio::task::JoinError) -> ErrorData {
    mcp_error(
        error_codes::TOOL_INTERNAL_ERROR,
        format!("{tool}: blocking worker join failed: {error}"),
    )
}

impl SynapseService {}

async fn run_shell_with_idempotency(
    service: &SynapseService,
    params: ActRunShellParams,
    authorization: RunShellAuthorization,
    inline_await_limit_ms: u64,
    context: Option<&ShellExecutionContext>,
    preflight: &super::action_preflight::ActionPreflightReadback,
) -> Result<ActRunShellResponse, ErrorData> {
    validate_run_shell_execution_plan(&params, inline_await_limit_ms)?;
    let session_id = context.map(ShellExecutionContext::session_id);
    let boundary = |stage| ensure_m4_physical_mutation_boundary(preflight, stage);
    let Some(row_key) = run_shell_idempotency_row_key(&params, session_id)? else {
        return run_authorized_shell_with_boundary(
            params,
            &authorization,
            inline_await_limit_ms,
            context,
            &boundary,
        )
        .await;
    };

    let runtime = service.reflex_runtime()?;
    {
        let runtime = runtime.lock().map_err(|_error| {
            mcp_error(
                synapse_core::error_codes::TOOL_INTERNAL_ERROR,
                "reflex runtime lock poisoned while checking act_run_shell idempotency",
            )
        })?;
        if let Some(existing) = runtime
            .storage_kv_row(&row_key)
            .map_err(|error| mcp_error(error.code(), error.to_string()))?
        {
            drop(runtime);
            return run_shell_idempotency_replay(&params, &existing, session_id);
        }
        let reservation =
            run_shell_idempotency_reservation_row(&params, &authorization, session_id)?;
        runtime
            .storage_put_kv_rows(vec![(row_key.clone(), reservation)])
            .map_err(|error| mcp_error(error.code(), error.to_string()))?;
    }

    if let Err(error) = boundary("act_run_shell_before_idempotent_process_launch") {
        return Err(clear_failed_run_shell_idempotency_reservation(
            service,
            &runtime,
            &row_key,
            "act_run_shell_before_idempotent_process_launch",
            error,
        ));
    }
    let response = match run_authorized_shell_with_boundary(
        params.clone(),
        &authorization,
        inline_await_limit_ms,
        context,
        &boundary,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            return Err(clear_failed_run_shell_idempotency_reservation(
                service,
                &runtime,
                &row_key,
                "act_run_shell_authorized_execution_failed",
                error,
            ));
        }
    };
    let completed =
        run_shell_idempotency_completed_row(&params, &authorization, &response, session_id)?;
    {
        let runtime = runtime.lock().map_err(|_error| {
            mcp_error(
                synapse_core::error_codes::TOOL_INTERNAL_ERROR,
                "reflex runtime lock poisoned while recording act_run_shell idempotency",
            )
        })?;
        runtime
            .storage_put_kv_rows(vec![(row_key, completed)])
            .map_err(|error| mcp_error(error.code(), error.to_string()))?;
    }
    Ok(response)
}

fn clear_failed_run_shell_idempotency_reservation(
    service: &SynapseService,
    runtime: &Arc<std::sync::Mutex<synapse_reflex::ReflexRuntime>>,
    row_key: &[u8],
    stage: &'static str,
    error: ErrorData,
) -> ErrorData {
    let mut delete_error = None;
    let mut readback_error = None;
    let mut row_exists_after = None;
    match runtime.lock() {
        Ok(runtime) => {
            if let Err(storage_error) =
                runtime.storage_delete_rows(cf::CF_KV, vec![row_key.to_vec()])
            {
                delete_error = Some(storage_error.to_string());
            }
            match runtime.storage_kv_row(row_key) {
                Ok(row) => row_exists_after = Some(row.is_some()),
                Err(storage_error) => readback_error = Some(storage_error.to_string()),
            }
        }
        Err(_error) => {
            delete_error = Some(
                "reflex runtime lock poisoned while deleting failed act_run_shell idempotency reservation"
                    .to_owned(),
            );
        }
    }
    let cleanup_verified =
        delete_error.is_none() && readback_error.is_none() && row_exists_after == Some(false);
    let drain = (!cleanup_verified).then(|| {
        service
            .drain_state_handle()
            .mark_draining("act_run_shell_idempotency_cleanup_unverified")
    });
    if !cleanup_verified {
        tracing::error!(
            code = error_codes::ACTION_POSTCONDITION_FAILED,
            detail_code = "ACT_RUN_SHELL_IDEMPOTENCY_RESERVATION_CLEANUP_UNVERIFIED",
            stage,
            row_key = %String::from_utf8_lossy(row_key),
            delete_error = ?delete_error,
            readback_error = ?readback_error,
            row_exists_after = ?row_exists_after,
            drain = ?drain,
            "failed act_run_shell left an idempotency reservation whose physical cleanup could not be verified"
        );
    }
    let mut data = match error.data {
        Some(Value::Object(data)) => data,
        Some(original_data) => {
            let mut data = Map::new();
            data.insert("original_data".to_owned(), original_data);
            data
        }
        None => Map::new(),
    };
    data.insert(
        "idempotency_reservation_cleanup".to_owned(),
        json!({
            "stage": stage,
            "row_key": String::from_utf8_lossy(row_key),
            "delete_error": delete_error,
            "readback_error": readback_error,
            "row_exists_after": row_exists_after,
            "cleanup_verified": cleanup_verified,
            "source_of_truth": "CF_KV exact idempotency row readback after synchronous delete",
            "drain": drain,
        }),
    );
    ErrorData::new(
        error.code,
        error.message.to_string(),
        Some(Value::Object(data)),
    )
}

fn launch_lifecycle_tool_error(message: &'static str, data: serde_json::Value) -> ErrorData {
    tracing::warn!(
        code = error_codes::TOOL_INTERNAL_ERROR,
        "M4 launch lifecycle tool error: {message}"
    );
    ErrorData::new(ErrorCode(-32099), message, Some(data))
}
