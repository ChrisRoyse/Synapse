//! The daemon's tool surface, computed once.
//!
//! The registered tools and the per-profile visibility rules are fixed for the life
//! of the process, but schema sanitizing and hashing every tool costs tens of
//! milliseconds. Every call needs the names and hashes, so they are built on first
//! use and shared.

use std::sync::OnceLock;

use rmcp::{ErrorData, model::Tool};
use sha2::{Digest as _, Sha256};
use synapse_core::error_codes;

use super::{
    SynapseService,
    health::canonical_json_bytes,
    mcp_error,
    tool_profiles::{
        FacadeContractSnapshot, PublicToolRegistrySnapshot, ToolProfileKind,
        denied_break_glass_tools, facade_contract_snapshot_for, hex_lower,
        public_tool_registry_snapshot_for, sha256_json_hex, sort_tools_for_profile,
        visible_tool_names_for_profile,
    },
};

/// What one kind of caller is served.
pub(crate) struct SurfaceView {
    /// Tools in the order `tools/list` returns them.
    pub tools: Vec<Tool>,
    pub names: Vec<String>,
    pub names_sha256: String,
    pub denied_break_glass_tools: Vec<String>,
    fingerprint: OnceLock<Result<String, ErrorData>>,
}

pub(crate) struct ToolSurface {
    /// Every registered implementation route, sorted.
    pub full_names: Vec<String>,
    pub public_registry: Result<PublicToolRegistrySnapshot, ErrorData>,
    pub facade_contract: Result<FacadeContractSnapshot, ErrorData>,
    /// The stdio/admin caller, which has no session and is served every route.
    unscoped: SurfaceView,
    profiles: Vec<(ToolProfileKind, SurfaceView)>,
}

impl ToolSurface {
    fn build(service: &SynapseService) -> Result<Self, ErrorData> {
        let tools = super::schema_sanitize::sanitize_tools(service.tool_router.list_all());
        let mut full_names = tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>();
        full_names.sort();
        let public_registry = public_tool_registry_snapshot_for(&full_names);
        let facade_contract = public_registry
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|registry| facade_contract_snapshot_for(&registry.public_tool_names));
        let profiles = ToolProfileKind::ALL
            .into_iter()
            .map(|profile| {
                let mut visible = tools
                    .iter()
                    .filter(|tool| profile.is_visible(tool.name.as_ref()))
                    .cloned()
                    .collect::<Vec<_>>();
                sort_tools_for_profile(&mut visible, profile);
                let names = visible_tool_names_for_profile(profile, &full_names);
                Ok((profile, SurfaceView::new(visible, names)?))
            })
            .collect::<Result<Vec<_>, ErrorData>>()?;
        let mut unscoped_tools = tools;
        sort_tools_for_profile(&mut unscoped_tools, ToolProfileKind::BreakGlass);
        Ok(Self {
            unscoped: SurfaceView::new(unscoped_tools, full_names.clone())?,
            full_names,
            public_registry,
            facade_contract,
            profiles,
        })
    }

    /// The view for a session's profile, or the unscoped view when there is none.
    pub(crate) fn view(&self, profile: Option<ToolProfileKind>) -> Result<&SurfaceView, ErrorData> {
        let Some(profile) = profile else {
            return Ok(&self.unscoped);
        };
        self.profiles
            .iter()
            .find_map(|(kind, view)| (*kind == profile).then_some(view))
            .ok_or_else(|| {
                mcp_error(
                    error_codes::TOOL_INTERNAL_ERROR,
                    format!("tool profile {} has no tool surface", profile.as_str()),
                )
            })
    }
}

impl SurfaceView {
    fn new(tools: Vec<Tool>, names: Vec<String>) -> Result<Self, ErrorData> {
        Ok(Self {
            tools,
            names_sha256: sha256_json_hex(&names)?,
            denied_break_glass_tools: denied_break_glass_tools(&names),
            names,
            fingerprint: OnceLock::new(),
        })
    }

    /// Hash of the exact tools served, schemas included, as reported by health.
    pub(crate) fn fingerprint(&self) -> Result<String, ErrorData> {
        self.fingerprint
            .get_or_init(|| {
                let mut tools = self.tools.clone();
                tools.sort_by(|left, right| left.name.cmp(&right.name));
                let bytes = canonical_json_bytes(serde_json::json!({
                    "mcp_surface": "tools/list",
                    "tools": tools,
                }))
                .map_err(|error| {
                    mcp_error(
                        error_codes::TOOL_INTERNAL_ERROR,
                        format!("serialize MCP tool surface for fingerprinting failed: {error}"),
                    )
                })?;
                Ok(hex_lower(&Sha256::digest(bytes)))
            })
            .clone()
    }
}

impl SynapseService {
    /// Shared by every session: each service instance registers the same routes.
    pub(crate) fn tool_surface(&self) -> Result<&'static ToolSurface, ErrorData> {
        static SURFACE: OnceLock<Result<ToolSurface, ErrorData>> = OnceLock::new();
        SURFACE
            .get_or_init(|| ToolSurface::build(self))
            .as_ref()
            .map_err(Clone::clone)
    }
}
