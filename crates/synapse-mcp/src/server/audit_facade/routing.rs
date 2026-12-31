use crate::{
    m3::{audit_export::export_audit_bundle, profile_registry::query_audit_intelligence},
    server::{ErrorData, Json, Parameters, SynapseService, tool, tool_router},
};

use super::{
    AUDIT_SOT, AUDIT_TOOL,
    command_query::summarize_command_query,
    errors::{delegate_error, missing_spec},
    lifecycle::{lifecycle_path, read_lifecycle_tail},
    response::audit_response,
    types::{AuditOperation, AuditParams, AuditResponse},
    validation::validate_audit_params,
};
#[tool_router(router = audit_facade_tool_router, vis = "pub(in crate::server)")]
impl SynapseService {
    #[tool(
        description = "Public audit facade for the <=40 MCP surface. operation=command_query reads bounded CF_ACTION_LOG metadata without raw payloads (default is newest-first: with no start_key_hex/start_ts_ns it returns the most recent matches as a complete page and reports has_older + oldest_returned_ts_ns; supplying start_ts_ns or start_key_hex switches to forward paging); verify_log checks every action log row against the linked hashes written with it and names rows changed, removed or added behind Synapse's back; save its head_hash elsewhere and pass it back later as known_head_hash to also catch a log rebuilt from scratch; lifecycle_events/lifecycle_exits read sanitized daemon JSONL ledgers; profile_intelligence summarizes profile-linked audit rows; export_bundle writes a redacted local bundle only with explicit consent."
    )]
    pub async fn audit(
        &self,
        params: Parameters<AuditParams>,
    ) -> Result<Json<AuditResponse>, ErrorData> {
        let operation = validate_audit_params(&params.0)?;
        tracing::info!(
            code = "MCP_TOOL_INVOCATION",
            kind = AUDIT_TOOL,
            operation = operation.as_str(),
            "tool.invocation kind=audit"
        );
        match operation {
            AuditOperation::CommandQuery => {
                let spec = params
                    .0
                    .command_query
                    .ok_or_else(|| missing_spec(AUDIT_TOOL, operation.as_str(), AUDIT_SOT))?;
                let response = self
                    .command_audit_query(spec.into())
                    .map_err(|error| delegate_error(AUDIT_TOOL, operation.as_str(), "CF_ACTION_LOG", AUDIT_SOT, error, "tighten the audit filters or repair CF_ACTION_LOG before retrying command_query"))?;
                let sanitized = summarize_command_query(response)?;
                Ok(Json(audit_response(
                    operation,
                    format!(
                        "CF_ACTION_LOG scanned_rows={} returned_count={}",
                        sanitized.scanned_rows, sanitized.returned_count
                    ),
                    |out| out.command_query = Some(sanitized),
                )))
            }
            AuditOperation::VerifyLog => {
                let spec = params
                    .0
                    .verify_log
                    .ok_or_else(|| missing_spec(AUDIT_TOOL, operation.as_str(), AUDIT_SOT))?;
                let runtime = self.reflex_runtime()?;
                let db = runtime
                    .lock()
                    .map_err(|_error| {
                        crate::m1::mcp_error(
                            synapse_core::error_codes::TOOL_INTERNAL_ERROR,
                            "reflex runtime lock poisoned while opening the action log",
                        )
                    })?
                    .storage_handle();
                // The whole log is read and hashed, so keep it off the async threads
                // and hold no lock that other agents need.
                let report = tokio::task::spawn_blocking(move || {
                    db.verify_action_log(spec.known_head_hash.as_deref())
                })
                .await
                .map_err(|error| {
                    crate::m1::mcp_error(
                        synapse_core::error_codes::TOOL_INTERNAL_ERROR,
                        format!("the action log check did not finish: {error}"),
                    )
                })?
                .map_err(|error| crate::m1::mcp_error(error.code(), error.to_string()))?;
                Ok(Json(audit_response(
                    operation,
                    "CF_ACTION_LOG rows + CF_ACTION_CHAIN links".to_owned(),
                    |out| out.verify_log = Some(report),
                )))
            }
            AuditOperation::LifecycleEvents => {
                let spec = params.0.lifecycle_events.unwrap_or_default();
                let path = lifecycle_path("tool_events_path")?;
                let response = read_lifecycle_tail(&path, &spec)?;
                Ok(Json(audit_response(
                    operation,
                    format!(
                        "{} lines_read={} returned_count={}",
                        path.display(),
                        response.total_lines_read,
                        response.returned_count
                    ),
                    |out| out.lifecycle_events = Some(response),
                )))
            }
            AuditOperation::LifecycleExits => {
                let spec = params.0.lifecycle_exits.unwrap_or_default();
                let path = lifecycle_path("exit_events_path")?;
                let response = read_lifecycle_tail(&path, &spec)?;
                Ok(Json(audit_response(
                    operation,
                    format!(
                        "{} lines_read={} returned_count={}",
                        path.display(),
                        response.total_lines_read,
                        response.returned_count
                    ),
                    |out| out.lifecycle_exits = Some(response),
                )))
            }
            AuditOperation::ProfileIntelligence => {
                let spec = params
                    .0
                    .profile_intelligence
                    .ok_or_else(|| missing_spec(AUDIT_TOOL, operation.as_str(), AUDIT_SOT))?;
                self.require_m3_permissions(
                    AUDIT_TOOL,
                    &crate::m3::profile_registry::required_permissions_audit(&spec),
                )?;
                let reflex_runtime = self.reflex_runtime().map_err(|error| {
                    delegate_error(
                        AUDIT_TOOL,
                        operation.as_str(),
                        "reflex_runtime",
                        AUDIT_SOT,
                        error,
                        "repair M3 storage initialization before retrying profile_intelligence",
                    )
                })?;
                let response = query_audit_intelligence(&reflex_runtime, &spec).map_err(|error| {
                    delegate_error(
                        AUDIT_TOOL,
                        operation.as_str(),
                        &spec.profile_id,
                        AUDIT_SOT,
                        error,
                        "inspect profile id and audit CF health before retrying profile_intelligence",
                    )
                })?;
                Ok(Json(audit_response(
                    operation,
                    format!(
                        "profile_id={} max_rows={}",
                        response.profile_id, response.max_rows
                    ),
                    |out| out.profile_intelligence = Some(response),
                )))
            }
            AuditOperation::ExportBundle => {
                let spec = params
                    .0
                    .export_bundle
                    .ok_or_else(|| missing_spec(AUDIT_TOOL, operation.as_str(), AUDIT_SOT))?;
                self.require_m3_permissions(
                    AUDIT_TOOL,
                    &crate::m3::audit_export::required_permissions_bundle(&spec),
                )?;
                let reflex_runtime = self.reflex_runtime().map_err(|error| {
                    delegate_error(
                        AUDIT_TOOL,
                        operation.as_str(),
                        "reflex_runtime",
                        AUDIT_SOT,
                        error,
                        "repair M3 storage initialization before retrying export_bundle",
                    )
                })?;
                let response = export_audit_bundle(&reflex_runtime, &spec).map_err(|error| {
                    delegate_error(
                        AUDIT_TOOL,
                        operation.as_str(),
                        &spec.profile_id,
                        AUDIT_SOT,
                        error,
                        "provide explicit enabled strict consent and inspect consent/output-file readbacks",
                    )
                })?;
                Ok(Json(audit_response(
                    operation,
                    format!(
                        "manifest={} rows={} redacted_fields={}",
                        response.manifest_path, response.rows_exported, response.redacted_fields
                    ),
                    |out| out.export_bundle = Some(response),
                )))
            }
        }
    }
}
