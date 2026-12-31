//! `steps`: run several tool calls in one request, stopping at the first failure.
//!
//! Each step names a public tool and its normal arguments and is executed by the
//! same router entry as a standalone call, so permissions, target ownership, audit
//! rows and verification are identical. Steps run in order inside one session;
//! other sessions are not blocked.

use std::time::Instant;

use rmcp::{
    RoleServer,
    handler::server::tool::ToolCallContext,
    model::{CallToolRequestParams, CallToolResult, JsonObject},
    schemars::JsonSchema,
    service::RequestContext,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use synapse_core::error_codes;

use super::{
    ErrorData, Json, Parameters, SynapseService, mcp_error,
    settle::{SettleParams, SettleReport},
    tool,
    tool_profiles::PUBLIC_TOOL_NAMES,
    tool_router,
};

pub(super) const STEPS_TOOL: &str = "steps";
const MAX_STEPS: usize = 50;
const BROWSER_WAIT_TOOL: &str = "browser_wait";
/// Long enough for one look at the page, short enough not to be noticed.
const PROBE_TIMEOUT_MS: u64 = 60;

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// Public tool to call, for example `act`, `browser_form`, `browser_wait` or `observe`.
    pub tool: String,
    /// Exactly the arguments that tool takes when called on its own.
    #[serde(default)]
    #[schemars(with = "Option<serde_json::Map<String, Value>>")]
    pub arguments: JsonObject,
    /// Leave this step's result out of the response when it succeeds.
    #[serde(default)]
    #[schemars(default)]
    pub omit_result: bool,
    /// Keep going if this step fails. Use only for steps the rest do not depend on.
    #[serde(default)]
    #[schemars(default)]
    pub continue_on_failure: bool,
    /// After the step succeeds, wait until its tab or window stops changing and report
    /// what is different from before the step. Watches this session's target unless
    /// `target` names another. Still changing at `timeout_ms` counts as a failed step.
    #[serde(default)]
    pub settle: Option<SettleParams>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepsParams {
    /// Tool calls to run in order. All of them are checked before the first one runs.
    #[schemars(length(min = 1, max = 50))]
    pub steps: Vec<Step>,
}

#[derive(Clone, Copy, Debug, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Ok,
    Failed,
    /// Not run, because an earlier step failed.
    Skipped,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepResult {
    pub index: usize,
    pub tool: String,
    pub status: StepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle: Option<SettleReport>,
    /// This wait's condition already held before the step in front of it ran, so its
    /// success says nothing about whether that step worked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub true_before: bool,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepsResponse {
    /// True only when every step ran and succeeded.
    pub ok: bool,
    /// The failing step that stopped the run. Later steps were not executed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<usize>,
    pub elapsed_ms: u64,
    pub steps: Vec<StepResult>,
}

#[tool_router(router = steps_tool_router, vis = "pub(super)")]
impl SynapseService {
    #[tool(
        description = "Run up to 50 tool calls in one request, in order, stopping at the first failure. Each step is {tool, arguments} using any other public tool exactly as you would call it alone, so browser, desktop, shell and read steps can be mixed. A step fails if the tool returns an error, reports ok=false, a wait condition was not met or timed out, or a shell command exits non-zero. Later steps are then reported as skipped and never run. All steps are checked for unknown or nested tools before the first one runs. Set omit_result on steps whose output you do not need. A browser_wait whose condition was already true before the step in front of it is marked true_before: it proves nothing about that step. Set settle on a step to wait until its tab or window stops changing and get back what the step changed."
    )]
    pub async fn steps(
        &self,
        params: Parameters<StepsParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<StepsResponse>, ErrorData> {
        let steps = params.0.steps;
        validate_steps(&steps)?;
        let started = Instant::now();
        let session_id = super::context::mcp_session_id_from_request_context(&request_context)?;
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = STEPS_TOOL,
            steps = steps.len(),
            "tool.invocation kind=steps"
        );
        let mut results = Vec::with_capacity(steps.len());
        let mut stopped_at = None;
        let mut true_before = false;
        for (index, step) in steps.iter().cloned().enumerate() {
            if stopped_at.is_some() {
                results.push(StepResult {
                    index,
                    tool: step.tool,
                    status: StepStatus::Skipped,
                    elapsed_ms: None,
                    result: None,
                    error: None,
                    settle: None,
                    true_before: false,
                });
                continue;
            }
            let wait_already_true = std::mem::take(&mut true_before);
            if let Some(next) = steps.get(index + 1)
                && step.tool != BROWSER_WAIT_TOOL
                && let Some(probe) = wait_probe(next)
            {
                // No tab yet, or a condition that does not hold: both mean "not true".
                true_before = self
                    .call_step(&probe, session_id.as_deref(), &request_context)
                    .await
                    .is_ok();
            }
            let step_started = Instant::now();
            let outcome = self
                .run_step(&step, session_id.as_deref(), &request_context)
                .await;
            let elapsed_ms = Some(elapsed_ms(step_started));
            match outcome {
                Ok((result, settle)) => results.push(StepResult {
                    index,
                    tool: step.tool,
                    status: StepStatus::Ok,
                    elapsed_ms,
                    result: (!step.omit_result).then_some(result),
                    error: None,
                    settle,
                    true_before: wait_already_true,
                }),
                Err(failure) => {
                    if !step.continue_on_failure {
                        stopped_at = Some(index);
                    }
                    results.push(StepResult {
                        index,
                        tool: step.tool,
                        status: StepStatus::Failed,
                        elapsed_ms,
                        result: failure.result,
                        error: Some(failure.error),
                        settle: failure.settle,
                        true_before: false,
                    });
                }
            }
        }
        Ok(Json(StepsResponse {
            ok: results.iter().all(|step| step.status == StepStatus::Ok),
            stopped_at,
            elapsed_ms: elapsed_ms(started),
            steps: results,
        }))
    }
}

/// A quick look at a page condition `step` waits for, or `None` when the wait is about
/// time, page loading or network traffic, which past state says nothing about.
fn wait_probe(step: &Step) -> Option<Step> {
    if step.tool != BROWSER_WAIT_TOOL {
        return None;
    }
    let mut probe = step.clone();
    probe.settle = None;
    let wait = probe.arguments.get_mut("wait")?.as_object_mut()?;
    let condition = wait.get("condition")?.as_str()?.to_owned();
    if !matches!(condition.as_str(), "text" | "url" | "selector" | "function") {
        return None;
    }
    let spec = wait.get_mut(&condition)?.as_object_mut()?;
    if condition == "text" && spec.get("text").is_none_or(Value::is_null) {
        return None;
    }
    spec.insert("timeout_ms".to_owned(), json!(PROBE_TIMEOUT_MS));
    Some(probe)
}

struct StepFailure {
    error: Value,
    /// What the tool did return, when it answered but reported failure.
    result: Option<Value>,
    settle: Option<SettleReport>,
}

impl From<ErrorData> for StepFailure {
    fn from(error: ErrorData) -> Self {
        Self {
            error: json!({ "message": error.message, "data": error.data }),
            result: None,
            settle: None,
        }
    }
}

impl SynapseService {
    /// Run one step and, if asked, wait for its target to settle.
    async fn run_step(
        &self,
        step: &Step,
        session_id: Option<&str>,
        request_context: &RequestContext<RoleServer>,
    ) -> Result<(Value, Option<SettleReport>), StepFailure> {
        let Some(settle) = &step.settle else {
            let value = self.call_step(step, session_id, request_context).await?;
            return Ok((value, None));
        };
        let session_id = session_id.ok_or_else(|| {
            mcp_error(
                error_codes::HTTP_SESSION_INVALID,
                "settle needs an MCP session; the step was not run",
            )
        })?;
        // The step itself may open or bind the target, so having none yet is fine.
        let before = match self.settle_target(settle, session_id).await {
            Ok(Some(target)) => self
                .read_target_view(session_id, &target)
                .await
                .ok()
                .map(|view| (target, view)),
            Ok(None) | Err(_) => None,
        };
        let value = self
            .call_step(step, Some(session_id), request_context)
            .await?;
        match self.settle(settle, session_id, before).await {
            Ok(report) if report.settled => Ok((value, Some(report))),
            Ok(report) => Err(StepFailure {
                error: json!({
                    "message": format!(
                        "{} succeeded, but its target was still changing after {} ms",
                        step.tool, report.elapsed_ms
                    ),
                    "data": { "code": error_codes::BROWSER_WAIT_TIMEOUT },
                }),
                result: Some(value),
                settle: Some(report),
            }),
            Err(error) => Err(StepFailure {
                error: json!({
                    "message": format!(
                        "{} succeeded, but waiting for its target to settle failed: {}",
                        step.tool, error.message
                    ),
                    "data": error.data,
                }),
                result: Some(value),
                settle: None,
            }),
        }
    }

    async fn call_step(
        &self,
        step: &Step,
        session_id: Option<&str>,
        request_context: &RequestContext<RoleServer>,
    ) -> Result<Value, StepFailure> {
        // A shutdown between steps must not start another action.
        super::operator_panic_boundary::ensure_mcp_request_not_cancelled("steps_before_step")?;
        if let Some(session_id) = session_id {
            self.reject_terminated_session_tool_call(&step.tool, session_id)?;
        }
        self.admit_tool_call_for_profile(&step.tool, session_id)?;
        let request =
            CallToolRequestParams::new(step.tool.clone()).with_arguments(step.arguments.clone());
        let response = self
            .tool_router
            .call(ToolCallContext::new(self, request, request_context.clone()))
            .await
            .map_err(|error| super::handler::normalize_tool_error(&step.tool, error))?;
        let is_error = response.is_error == Some(true);
        let value = result_value(response);
        let reason = if is_error {
            Some("the tool returned an error result".to_owned())
        } else {
            reported_failure(&value)
        };
        match reason {
            None => Ok(value),
            Some(reason) => Err(StepFailure {
                error: json!({
                    "message": format!("{} did not succeed: {reason}", step.tool),
                    "data": { "code": error_codes::ACTION_POSTCONDITION_FAILED },
                }),
                result: Some(value),
                settle: None,
            }),
        }
    }
}

fn validate_steps(steps: &[Step]) -> Result<(), ErrorData> {
    if steps.is_empty() || steps.len() > MAX_STEPS {
        return Err(mcp_error(
            error_codes::TOOL_PARAMS_INVALID,
            format!("steps needs 1 to {MAX_STEPS} steps, got {}", steps.len()),
        ));
    }
    for (index, step) in steps.iter().enumerate() {
        if step.tool == STEPS_TOOL {
            return Err(mcp_error(
                error_codes::TOOL_PARAMS_INVALID,
                format!("step {index}: steps cannot be nested; no step was run"),
            ));
        }
        if !PUBLIC_TOOL_NAMES.contains(&step.tool.as_str()) {
            return Err(mcp_error(
                error_codes::TOOL_PARAMS_INVALID,
                format!(
                    "step {index}: unknown tool {:?}; no step was run. Available: {}",
                    step.tool,
                    PUBLIC_TOOL_NAMES.join(", ")
                ),
            ));
        }
        if let Some(settle) = &step.settle {
            settle.validate().map_err(|error| {
                mcp_error(
                    error_codes::TOOL_PARAMS_INVALID,
                    format!("step {index}: {}; no step was run", error.message),
                )
            })?;
        }
    }
    Ok(())
}

fn result_value(response: CallToolResult) -> Value {
    if let Some(value) = response.structured_content {
        return value;
    }
    serde_json::to_value(response.content).unwrap_or(Value::Null)
}

/// Tools answer some failures with a normal response. Facades wrap the payload one
/// level deep, so look at the response and its direct children, never at data a
/// page or program returned further down.
fn reported_failure(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    std::iter::once(object)
        .chain(object.values().filter_map(Value::as_object))
        .find_map(|fields| {
            let is = |key: &str, expected: bool| {
                fields.get(key).and_then(Value::as_bool) == Some(expected)
            };
            if is("ok", false) {
                let detail = ["/error/message", "/result/error/message"]
                    .iter()
                    .find_map(|path| nested_text(fields, path));
                Some(detail.unwrap_or("ok=false").to_owned())
            } else if is("condition_met", false) {
                Some("the wait condition was not met".to_owned())
            } else if let Some(outside) = fields
                .get("outside")
                .and_then(Value::as_array)
                .filter(|outside| !outside.is_empty() && fields.contains_key("files_watched"))
            {
                Some(format!(
                    "{} change(s) outside what the command may change",
                    outside.len()
                ))
            } else if is("timed_out", true) {
                Some("it timed out".to_owned())
            } else {
                fields
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .filter(|code| *code != 0)
                    .map(|code| format!("exit code {code}"))
            }
        })
}

fn nested_text<'a>(fields: &'a JsonObject, path: &str) -> Option<&'a str> {
    let mut keys = path.split('/').skip(1);
    let first = fields.get(keys.next()?)?;
    keys.try_fold(first, |value, key| value.get(key))?.as_str()
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
