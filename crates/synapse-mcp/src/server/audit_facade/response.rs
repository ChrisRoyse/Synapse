use super::{
    AUDIT_SOT,
    types::{AuditOperation, AuditResponse},
};
pub(super) fn audit_response(
    operation: AuditOperation,
    readback: String,
    fill: impl FnOnce(&mut AuditResponse),
) -> AuditResponse {
    let mut response = AuditResponse {
        operation,
        source_of_truth: AUDIT_SOT.to_owned(),
        readback_source_of_truth: readback,
        command_query: None,
        verify_log: None,
        lifecycle_events: None,
        lifecycle_exits: None,
        profile_intelligence: None,
        export_bundle: None,
    };
    fill(&mut response);
    response
}
