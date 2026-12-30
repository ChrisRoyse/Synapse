use super::{
    ErrorData, Json, Parameters, SynapseService, tool, tool_profiles::ToolProfileKind, tool_router,
};

use crate::m3::timeline::{TimelinePurgeParams, TimelinePurgeResponse};
use rmcp::{RoleServer, model::ErrorCode, schemars::JsonSchema, service::RequestContext};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use synapse_core::error_codes;

const PRIVACY_TOOL: &str = "privacy";
const PRIVACY_SOURCE_OF_TRUTH: &str = "CF_TIMELINE rows + purge audit rows";

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyOperation {
    Purge,
}

impl PrivacyOperation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Purge => "purge",
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrivacyParams {
    pub operation: PrivacyOperation,
    #[serde(default)]
    pub purge: Option<TimelinePurgeParams>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrivacyResponse {
    pub operation: PrivacyOperation,
    pub source_of_truth: String,
    pub readback_source_of_truth: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purge: Option<TimelinePurgeResponse>,
}

#[tool_router(router = privacy_facade_tool_router, vis = "pub(super)")]
impl SynapseService {
    #[tool(
        description = "Permanently delete activity rows recorded by earlier Synapse versions. Synapse no longer records activity. operation=purge takes a purge spec: at least one filter (start_ts_ns, end_ts_ns, apps, text, kinds, actor) or all=true; dry_run=true counts matches without deleting. Requires a break_glass or full_capability profile, compacts the deleted range, and writes one audit row with counts only."
    )]
    pub async fn privacy(
        &self,
        params: Parameters<PrivacyParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<PrivacyResponse>, ErrorData> {
        validate_privacy_facade_params(&params.0)?;
        let operation = params.0.operation;
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = PRIVACY_TOOL,
            operation = operation.as_str(),
            "tool.invocation kind=privacy"
        );
        match operation {
            PrivacyOperation::Purge => {
                let spec = params
                    .0
                    .purge
                    .ok_or_else(|| missing_privacy_spec("purge"))?;
                let source_id = purge_source_id(&spec);
                self.require_privacy_mutation_profile(operation, &source_id, &request_context)?;
                let response = self
                    .timeline_purge(Parameters(spec), request_context)
                    .await
                    .map_err(|error| {
                        privacy_delegate_error(
                            operation,
                            source_id,
                            error,
                            "escalate to an explicit privacy/admin profile, fix purge filters, and inspect CF_TIMELINE rows plus purge audit row",
                        )
                    })?
                    .0;
                Ok(Json(privacy_response(
                    operation,
                    format!(
                        "CF_TIMELINE purge matched={} deleted={} dry_run={} audit_key={} next_cursor={}",
                        response.matched_rows,
                        response.deleted_rows,
                        response.dry_run,
                        response.audit_key_hex.as_deref().unwrap_or("<none>"),
                        cursor_state(&response.next_cursor)
                    ),
                    |out| out.purge = Some(response),
                )))
            }
        }
    }
}

impl SynapseService {
    fn require_privacy_mutation_profile(
        &self,
        operation: PrivacyOperation,
        source_id: &str,
        request_context: &RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        let session_id = super::context::mcp_session_id_from_request_context(request_context)?;
        let profile = self.session_tool_profile(session_id.as_deref())?;
        if matches!(
            profile,
            ToolProfileKind::BreakGlass | ToolProfileKind::FullCapability
        ) {
            return Ok(());
        }
        let snapshot = self.tool_profile_snapshot(session_id.as_deref())?;
        Err(ErrorData::new(
            ErrorCode(-32099),
            format!(
                "privacy operation={} requires an explicit privacy/admin tool profile",
                operation.as_str()
            ),
            Some(json!({
                "code": error_codes::TOOL_PROFILE_POLICY_DENIED,
                "tool": PRIVACY_TOOL,
                "operation": operation.as_str(),
                "source_id": source_id,
                "source_of_truth": "CF_SESSIONS mcp/tool-profile/v1/<session_id>",
                "session_id": session_id,
                "profile": profile.as_str(),
                "profile_label": snapshot.profile_label,
                "policy_row": snapshot.policy_row,
                "remediation": "call profile operation=set profile=break_glass confirm_break_glass=true reason=<privacy mutation reason> after acquiring any required lease, or run from the trusted full_capability local-agent/admin profile",
            })),
        ))
    }
}

fn validate_privacy_facade_params(params: &PrivacyParams) -> Result<(), ErrorData> {
    validate_exact_operation_spec(
        PRIVACY_TOOL,
        params.operation.as_str(),
        &[("purge", params.purge.is_some())],
    )
}

fn validate_exact_operation_spec(
    tool: &'static str,
    operation: &'static str,
    specs: &[(&'static str, bool)],
) -> Result<(), ErrorData> {
    let present = specs
        .iter()
        .filter_map(|(name, is_present)| is_present.then_some(*name))
        .collect::<Vec<_>>();
    if !present.contains(&operation) {
        return Err(facade_params_error(
            tool,
            operation,
            format!("{tool} operation={operation} requires a matching {operation} spec"),
            format!("pass {operation}={{...}} and no other operation spec"),
        ));
    }
    if present.len() != 1 {
        return Err(facade_params_error(
            tool,
            operation,
            format!("{tool} operation={operation} received invalid operation specs {present:?}"),
            format!("pass exactly one operation-specific spec matching {operation}"),
        ));
    }
    Ok(())
}

fn missing_privacy_spec(operation: &'static str) -> ErrorData {
    facade_params_error(
        PRIVACY_TOOL,
        operation,
        format!("privacy operation={operation} requires a {operation} spec"),
        format!("pass {operation}={{...}} and no other operation spec"),
    )
}

fn facade_params_error(
    tool: &'static str,
    operation: &'static str,
    message: impl Into<String>,
    remediation: impl Into<String>,
) -> ErrorData {
    ErrorData::new(
        ErrorCode(-32099),
        message.into(),
        Some(json!({
            "code": error_codes::TOOL_PARAMS_INVALID,
            "tool": tool,
            "operation": operation,
            "source_of_truth": "typed facade params before delegated operation",
            "remediation": remediation.into(),
        })),
    )
}

fn privacy_delegate_error(
    operation: PrivacyOperation,
    source_id: impl Into<String>,
    error: ErrorData,
    remediation: &'static str,
) -> ErrorData {
    delegate_error(
        PRIVACY_TOOL,
        operation.as_str(),
        PRIVACY_SOURCE_OF_TRUTH,
        source_id,
        error,
        remediation,
    )
}

fn delegate_error(
    tool: &'static str,
    operation: &'static str,
    source_of_truth: &'static str,
    source_id: impl Into<String>,
    error: ErrorData,
    remediation: &'static str,
) -> ErrorData {
    let cause_code = error
        .data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or(error_codes::TOOL_INTERNAL_ERROR)
        .to_owned();
    let cause_data = error.data.clone().unwrap_or(Value::Null);
    ErrorData::new(
        error.code,
        error.message.to_string(),
        Some(json!({
            "code": cause_code,
            "tool": tool,
            "operation": operation,
            "source_of_truth": source_of_truth,
            "source_id": source_id.into(),
            "remediation": remediation,
            "cause": cause_data,
        })),
    )
}

fn privacy_response(
    operation: PrivacyOperation,
    readback_source_of_truth: String,
    populate: impl FnOnce(&mut PrivacyResponse),
) -> PrivacyResponse {
    let mut response = PrivacyResponse {
        operation,
        source_of_truth: format!(
            "{PRIVACY_SOURCE_OF_TRUTH} + delegated privacy operation={}",
            operation.as_str()
        ),
        readback_source_of_truth,
        purge: None,
    };
    populate(&mut response);
    response
}

fn cursor_state(cursor: &Option<String>) -> &'static str {
    if cursor.is_some() {
        "present"
    } else {
        "absent"
    }
}

fn timeline_range_source_id(start_ts_ns: Option<u64>, end_ts_ns: Option<u64>) -> String {
    format!(
        "range:{}..{}",
        start_ts_ns
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unbounded".to_owned()),
        end_ts_ns
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unbounded".to_owned())
    )
}

fn purge_source_id(params: &TimelinePurgeParams) -> String {
    if params.all {
        return "all".to_owned();
    }
    timeline_range_source_id(params.start_ts_ns, params.end_ts_ns)
}
