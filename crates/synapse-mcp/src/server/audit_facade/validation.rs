use rmcp::model::ErrorCode;
use serde_json::json;
use synapse_core::error_codes;

use crate::server::ErrorData;

use super::{
    AUDIT_SOT, AUDIT_TOOL, MAX_LIFECYCLE_LIMIT, MAX_LINE_BYTES,
    errors::params_error,
    types::{AuditLifecycleTailParams, AuditOperation, AuditParams},
};
pub(super) fn validate_audit_params(params: &AuditParams) -> Result<AuditOperation, ErrorData> {
    let operation = AuditOperation::parse(params.operation.as_str())?;
    validate_exact_spec(
        AUDIT_TOOL,
        operation.as_str(),
        &[
            ("command_query", params.command_query.is_some()),
            ("verify_log", params.verify_log.is_some()),
            ("lifecycle_events", params.lifecycle_events.is_some()),
            ("lifecycle_exits", params.lifecycle_exits.is_some()),
            (
                "profile_intelligence",
                params.profile_intelligence.is_some(),
            ),
            ("export_bundle", params.export_bundle.is_some()),
        ],
        AUDIT_SOT,
    )?;
    Ok(operation)
}

fn validate_exact_spec(
    tool: &'static str,
    operation: &'static str,
    specs: &[(&'static str, bool)],
    source_of_truth: &'static str,
) -> Result<(), ErrorData> {
    let matching_present = specs
        .iter()
        .any(|(name, present)| *name == operation && *present);
    let extra = specs
        .iter()
        .filter_map(|(name, present)| (*present && *name != operation).then_some(*name))
        .collect::<Vec<_>>();
    if matching_present && extra.is_empty() {
        return Ok(());
    }
    Err(ErrorData::new(
        ErrorCode(-32602),
        format!("{tool} operation={operation} requires exactly one matching operation payload"),
        Some(json!({
            "code": error_codes::TOOL_PARAMS_INVALID,
            "tool": tool,
            "operation": operation,
            "source_of_truth": source_of_truth,
            "source_id": operation,
            "matching_payload_present": matching_present,
            "extra_payloads": extra,
            "remediation": "pass exactly one payload object whose key matches operation",
        })),
    ))
}

pub(super) fn validate_lifecycle_params(
    params: &AuditLifecycleTailParams,
) -> Result<(), ErrorData> {
    if params.limit == 0 || params.limit > MAX_LIFECYCLE_LIMIT {
        return Err(params_error(
            AUDIT_TOOL,
            "lifecycle_tail",
            "limit",
            AUDIT_SOT,
            format!("limit must be 1..={MAX_LIFECYCLE_LIMIT}"),
        ));
    }
    if params.max_line_bytes == 0 || params.max_line_bytes > MAX_LINE_BYTES {
        return Err(params_error(
            AUDIT_TOOL,
            "lifecycle_tail",
            "max_line_bytes",
            AUDIT_SOT,
            format!("max_line_bytes must be 1..={MAX_LINE_BYTES}"),
        ));
    }
    Ok(())
}
