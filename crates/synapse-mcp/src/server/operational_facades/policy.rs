use rmcp::{RoleServer, service::RequestContext};

use crate::server::{ErrorData, SynapseService, tool_profiles::ToolProfileKind};

use super::errors::facade_policy_error;
pub(super) fn require_maintenance_profile(
    service: &SynapseService,
    request_context: &RequestContext<RoleServer>,
    tool: &'static str,
    operation: &'static str,
    source_id: &str,
    source_of_truth: &'static str,
) -> Result<(), ErrorData> {
    let session_id = crate::server::context::mcp_session_id_from_request_context(request_context)?;
    let profile = service.session_tool_profile(session_id.as_deref())?;
    if matches!(
        profile,
        ToolProfileKind::BreakGlass | ToolProfileKind::FullCapability
    ) {
        return Ok(());
    }
    Err(facade_policy_error(
        tool,
        operation,
        source_id,
        profile,
        source_of_truth,
        "switch to an explicit maintenance profile with operator intent before running this mutating operation; normal_agent may use the read-only operation first",
    ))
}
