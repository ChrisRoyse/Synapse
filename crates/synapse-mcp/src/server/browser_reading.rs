//! `browser_dom` operations `text` and `scroll_until_stable` (#2279).

use super::{
    ErrorData, SynapseService,
    m1_tools::{cdp_target_id_audit_ref, require_target_session_id, validate_cdp_target_id},
};
use crate::chrome_debugger_bridge::ChromeDebuggerBridgeError;
use crate::m1::mcp_error;
use crate::server::url_redaction::redact_url_for_public_readback;
use rmcp::{RoleServer, schemars::JsonSchema, service::RequestContext};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use synapse_core::error_codes;

const TEXT_TOOL: &str = "browser_text";
const SCROLL_TOOL: &str = "browser_scroll_until_stable";
const CHROME_TAB_PREFIX: &str = "chrome-tab:";
const DEFAULT_TEXT_CHARS: u32 = 20_000;
const MAX_TEXT_CHARS: u32 = 200_000;

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserTextParams {
    #[serde(default)]
    pub cdp_target_id: Option<String>,
    #[serde(default)]
    #[schemars(range(min = 1, max = 4_294_967_295_u64))]
    pub window_hwnd: Option<i64>,
    /// CSS selector in the top frame; the first match is read. Omit for the page.
    #[serde(default)]
    pub selector: Option<String>,
    /// Characters to skip. Pass the previous `next_offset` to continue.
    #[serde(default)]
    pub offset: u64,
    /// Characters to return. Defaults to 20000, max 200000.
    #[serde(default)]
    #[schemars(range(min = 1, max = 200_000))]
    pub max_chars: Option<u32>,
}

/// Rendered text with script, style and hidden content left out and blank runs
/// collapsed. It is untrusted page content.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct BrowserTextResponse {
    #[serde(alias = "target_id")]
    pub cdp_target_id: String,
    pub url: String,
    pub title: String,
    pub ready_state: String,
    /// Elements the selector matched; only the first was read.
    pub match_count: u64,
    pub text: String,
    /// Length of the whole text in characters.
    pub text_len: u64,
    pub offset: u64,
    pub returned: u64,
    /// Offset of the next page; absent at the end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u64>,
    pub readback_backend: String,
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserScrollUntilStableParams {
    #[serde(default)]
    pub cdp_target_id: Option<String>,
    #[serde(default)]
    #[schemars(range(min = 1, max = 4_294_967_295_u64))]
    pub window_hwnd: Option<i64>,
    /// CSS selector for the scroll container, or for something inside or around
    /// it. Omit to use the largest visible scroll container.
    #[serde(default)]
    pub selector: Option<String>,
    /// CSS selector counted inside the container to measure growth. Omit to
    /// count all of its elements.
    #[serde(default)]
    pub item_selector: Option<String>,
    /// Stop after this many arrivals at the end without growth. Defaults to 3.
    #[serde(default)]
    #[schemars(range(min = 1, max = 20))]
    pub stable_rounds: Option<u32>,
    /// Stop after this many arrivals at the end. Defaults to 20.
    #[serde(default)]
    #[schemars(range(min = 1, max = 200))]
    pub max_rounds: Option<u32>,
    /// Longest wait for growth at the end, per round. Defaults to 1000 ms.
    #[serde(default)]
    #[schemars(range(min = 50, max = 10_000))]
    pub settle_ms: Option<u32>,
    /// Overall budget. Defaults to 30000 ms.
    #[serde(default)]
    #[schemars(range(min = 1_000, max = 120_000))]
    pub timeout_ms: Option<u32>,
    /// Render an inactive tab as visible while scrolling, then restore it.
    /// Without it, content behind an IntersectionObserver does not load in an
    /// inactive tab; see `visibility_state` in the response. Defaults to false.
    #[serde(default)]
    pub background_render: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserScrollStopReason {
    /// `stable_rounds` arrivals at the end brought nothing new.
    Stable,
    MaxRounds,
    Timeout,
    /// The document was replaced while scrolling.
    Navigated,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct BrowserScrollUntilStableResponse {
    #[serde(alias = "target_id")]
    pub cdp_target_id: String,
    pub url: String,
    pub title: String,
    pub ready_state: String,
    pub stop_reason: BrowserScrollStopReason,
    pub rounds: u32,
    pub scroll_steps: u32,
    /// Trailing arrivals at the end without growth.
    pub stable_rounds: u32,
    /// Tag and id of the element that was scrolled.
    pub container: String,
    pub container_scrollable: bool,
    pub at_end: bool,
    pub scroll_height_before: f64,
    pub scroll_height_after: f64,
    pub item_count_before: u64,
    pub item_count_after: u64,
    /// Page visibility while scrolling. `hidden` means lazy content may not
    /// have loaded; retry with `background_render=true`.
    pub visibility_state: String,
    pub background_render_used: bool,
    pub elapsed_ms: u64,
    pub readback_backend: String,
}

impl SynapseService {
    pub(super) async fn browser_text(
        &self,
        params: &BrowserTextParams,
        request_context: &RequestContext<RoleServer>,
    ) -> Result<BrowserTextResponse, ErrorData> {
        let max_chars = params.max_chars.unwrap_or(DEFAULT_TEXT_CHARS);
        require_range(TEXT_TOOL, "max_chars", max_chars, 1, MAX_TEXT_CHARS)?;
        let details = json!({
            "selector": params.selector,
            "offset": params.offset,
            "max_chars": max_chars,
        });
        let mut response: BrowserTextResponse = self
            .run_reading_command(
                TEXT_TOOL,
                request_context,
                params.window_hwnd,
                params.cdp_target_id.as_deref(),
                details,
                async |hwnd, target_id: String| {
                    crate::chrome_debugger_bridge::page_text(
                        hwnd,
                        &target_id,
                        params.selector.as_deref(),
                        params.offset,
                        max_chars,
                    )
                    .await
                },
            )
            .await?;
        response.url = redact_url_for_public_readback(&response.url);
        Ok(response)
    }

    pub(super) async fn browser_scroll_until_stable(
        &self,
        params: &BrowserScrollUntilStableParams,
        request_context: &RequestContext<RoleServer>,
    ) -> Result<BrowserScrollUntilStableResponse, ErrorData> {
        for (name, value, min, max) in [
            ("stable_rounds", params.stable_rounds, 1, 20),
            ("max_rounds", params.max_rounds, 1, 200),
            ("settle_ms", params.settle_ms, 50, 10_000),
            ("timeout_ms", params.timeout_ms, 1_000, 120_000),
        ] {
            if let Some(value) = value {
                require_range(SCROLL_TOOL, name, value, min, max)?;
            }
        }
        // The bridge derives its execution deadline from timeoutMs, so send it
        // even when the caller left the default.
        let command = json!({
            "selector": params.selector,
            "itemSelector": params.item_selector,
            "stableRounds": params.stable_rounds,
            "maxRounds": params.max_rounds,
            "settleMs": params.settle_ms,
            "timeoutMs": params.timeout_ms.unwrap_or(30_000),
            "backgroundRender": params.background_render,
        });
        // Scrolling makes the page load content, so operator panic must stop it.
        super::operator_panic_boundary::ensure_mcp_mutation("browser_scroll_before_bridge")?;
        let mut response: BrowserScrollUntilStableResponse = self
            .run_reading_command(
                SCROLL_TOOL,
                request_context,
                params.window_hwnd,
                params.cdp_target_id.as_deref(),
                command.clone(),
                async |hwnd, target_id: String| {
                    crate::chrome_debugger_bridge::scroll_until_stable(hwnd, &target_id, command)
                        .await
                },
            )
            .await?;
        response.url = redact_url_for_public_readback(&response.url);
        Ok(response)
    }

    /// Resolves the target with the same ownership rules as `browser_content`,
    /// audits the call and decodes the bridge result.
    async fn run_reading_command<T: DeserializeOwned + Serialize>(
        &self,
        tool: &'static str,
        request_context: &RequestContext<RoleServer>,
        window_hwnd: Option<i64>,
        cdp_target_id: Option<&str>,
        details: Value,
        dispatch: impl AsyncFnOnce(i64, String) -> Result<Value, ChromeDebuggerBridgeError>,
    ) -> Result<T, ErrorData> {
        let session_id = require_target_session_id(request_context)?;
        if let Some(target_id) = cdp_target_id {
            validate_cdp_target_id(target_id)?;
        }
        let resolution = self
            .resolve_cdp_tab_mutation_target_adopting(tool, &session_id, window_hwnd, cdp_target_id)
            .await;
        let (window_hwnd, cdp_target_id) = self.audit_cdp_target_resolution_result(
            tool,
            &session_id,
            &json!({
                "session_id": &session_id,
                "window_hwnd": window_hwnd,
                "requested_cdp_target": cdp_target_id_audit_ref(cdp_target_id),
                "params": &details,
                "required_foreground": false,
                "phase": "target_resolution",
            }),
            resolution,
        )?;
        if !cdp_target_id.starts_with(CHROME_TAB_PREFIX) {
            return Err(browser_bridge_tab_required_error(tool, &cdp_target_id));
        }
        self.audit_action_started_with_details_for_session(
            tool,
            &json!({
                "session_id": &session_id,
                "window_hwnd": window_hwnd,
                "cdp_target_id": &cdp_target_id,
                "params": &details,
                "required_foreground": false,
            }),
            &session_id,
        )?;
        let result = dispatch(window_hwnd, cdp_target_id)
            .await
            .map_err(|error| {
                mcp_error(
                    error.code(),
                    format!(
                        "{tool} normal Chrome bridge command failed: {}",
                        error.detail()
                    ),
                )
            })
            .and_then(|value| {
                serde_json::from_value::<T>(value).map_err(|error| {
                    mcp_error(
                        error_codes::OBSERVE_INTERNAL,
                        format!("{tool} could not decode the bridge result: {error}"),
                    )
                })
            });
        self.audit_action_result_for_session(tool, &result, &session_id)?;
        result
    }
}

fn browser_bridge_tab_required_error(tool: &str, cdp_target_id: &str) -> ErrorData {
    mcp_error(
        error_codes::ACTION_TARGET_INVALID,
        format!(
            "{tool} requires a normal Chrome bridge target shaped like chrome-tab:<id>; got {cdp_target_id:?}"
        ),
    )
}

fn require_range(tool: &str, name: &str, value: u32, min: u32, max: u32) -> Result<(), ErrorData> {
    if (min..=max).contains(&value) {
        return Ok(());
    }
    Err(mcp_error(
        error_codes::TOOL_PARAMS_INVALID,
        format!("{tool} {name} must be {min}..={max}; got {value}"),
    ))
}
