use super::super::{ErrorData, Json, Parameters, SynapseService, tool, tool_router};
use super::{assist, routine};

use rmcp::{RoleServer, service::RequestContext};

#[tool_router(router = routine_assist_facade_tool_router, vis = "pub(in crate::server)")]
impl SynapseService {
    #[tool(
        description = "Facade for routine mining, listing, inspection, lifecycle updates, feedback, labels, automation candidate generation, and armed routine ticks in the <=40 public MCP surface. operation is a strict enum; exactly one matching operation spec is accepted. Delegates to the existing routine_* implementation paths and returns CF_ROUTINES/CF_ROUTINE_STATE/CF_KV readback metadata."
    )]
    pub async fn routine(
        &self,
        params: Parameters<routine::RoutineParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<routine::RoutineResponse>, ErrorData> {
        routine::handle(self, params, request_context).await
    }

    #[tool(
        description = "Facade for intent and suggestion assist operations in the <=40 public MCP surface. operation is a strict enum; exactly one matching operation spec is accepted. Delegates to intent_current/intent_detect_tick/suggestion_tick/suggestion_list/suggestion_accept and returns CF_KV suggestion plus intent-tracker readback metadata."
    )]
    pub async fn assist(
        &self,
        params: Parameters<assist::AssistParams>,
        request_context: RequestContext<RoleServer>,
    ) -> Result<Json<assist::AssistResponse>, ErrorData> {
        assist::handle(self, params, request_context).await
    }
}
