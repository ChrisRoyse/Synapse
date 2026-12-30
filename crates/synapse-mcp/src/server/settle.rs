//! Settle-waiting: return once a tab or window has stopped changing, and say what changed.
//!
//! A tab is read as its visible text plus its controls (role, name, value); a window as
//! its accessibility tree. The daemon polls and compares, so it survives page navigations.
//! Chrome slows the timers of a hidden tab to one a second, which would make a page look
//! finished between two updates, so a hidden tab is kept rendering while it is watched.
//! Nothing is activated.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use synapse_core::error_codes;

use super::{
    ErrorData, SessionTarget, SynapseService, mcp_error,
    url_redaction::redact_url_for_public_readback,
};
use crate::m1::SetTargetParam;

const DEFAULT_QUIET_MS: u64 = 500;
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const MIN_QUIET_MS: u64 = 100;
const MAX_QUIET_MS: u64 = 10_000;
const MAX_TIMEOUT_MS: u64 = 60_000;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Reads fail briefly while a page is being replaced; past this it is a real fault.
const READ_FAILURE_GRACE: Duration = Duration::from_secs(3);
const RENDER_START_TIMEOUT_MS: u64 = 2_000;
const WINDOW_TREE_DEPTH: u32 = 16;
const MAX_PAGE_CHARS: u32 = 50_000;
const MAX_REPORTED_LINES: usize = 40;
const MAX_REPORTED_LINE_CHARS: usize = 200;

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct SettleParams {
    /// Tab or window to watch. Defaults to this session's target.
    pub target: Option<SetTargetParam>,
    /// How long nothing may change before it counts as settled (100-10000, default 500).
    #[schemars(range(min = 100, max = 10_000))]
    pub quiet_ms: Option<u64>,
    /// Give up after this long (default 10000, max 60000).
    #[schemars(range(min = 100, max = 60_000))]
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettleReport {
    /// True when nothing changed for `quiet_ms` and the page was not loading.
    pub settled: bool,
    /// True when `timeout_ms` ran out while it was still changing or loading.
    pub timed_out: bool,
    pub elapsed_ms: u64,
    pub quiet_ms: u64,
    pub reads: u32,
    /// What `changed`, `added` and `removed` are measured from: `before_step` or `wait_start`.
    pub compared_with: &'static str,
    pub changed: bool,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url_before: Option<String>,
    /// Text and controls that are new, first 40.
    pub added: Vec<String>,
    /// Text and controls that are gone, first 40.
    pub removed: Vec<String>,
    pub added_total: usize,
    pub removed_total: usize,
    /// On timeout: what the last change was, so an endlessly updating part can be named.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub still_changing: Vec<String>,
    /// True when the content was too large to read completely, so changes may be missing.
    pub partial: bool,
    /// On timeout: why the last read failed, if it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_read_error: Option<String>,
}

/// One reading of a tab or window.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct TargetView {
    url: Option<String>,
    title: String,
    loading: bool,
    lines: Vec<String>,
    partial: bool,
}

/// Keeps a hidden Chrome tab rendering, so its timers run at normal speed. Switched off by
/// `stop`, or in the background if the wait is cancelled.
struct TabRendering {
    tab: Option<(i64, String)>,
}

impl TabRendering {
    async fn start(target: &SessionTarget) -> Result<Self, ErrorData> {
        let SessionTarget::Cdp {
            window_hwnd,
            cdp_target_id,
        } = target
        else {
            return Ok(Self { tab: None });
        };
        if !cdp_target_id.starts_with("chrome-tab:") {
            return Ok(Self { tab: None });
        }
        // Armed before the call, so a cancelled call is cleaned up too.
        let mut rendering = Self {
            tab: Some((*window_hwnd, cdp_target_id.clone())),
        };
        let readback = crate::chrome_debugger_bridge::background_render(
            *window_hwnd,
            cdp_target_id,
            "set_if_hidden",
            RENDER_START_TIMEOUT_MS,
        )
        .await;
        match readback {
            Ok(value) => {
                if value["turned_on"] != true {
                    rendering.tab = None;
                }
                Ok(rendering)
            }
            Err(error) => {
                rendering.tab = None;
                Err(mcp_error(
                    error.code(),
                    format!(
                        "settle could not make the hidden tab run at normal speed: {}",
                        error.detail()
                    ),
                ))
            }
        }
    }

    async fn stop(mut self) {
        if let Some((window_hwnd, cdp_target_id)) = self.tab.take() {
            stop_rendering(window_hwnd, &cdp_target_id).await;
        }
    }
}

impl Drop for TabRendering {
    fn drop(&mut self) {
        if let Some((window_hwnd, cdp_target_id)) = self.tab.take() {
            tokio::spawn(async move { stop_rendering(window_hwnd, &cdp_target_id).await });
        }
    }
}

async fn stop_rendering(window_hwnd: i64, cdp_target_id: &str) {
    if let Err(error) =
        crate::chrome_debugger_bridge::background_render(window_hwnd, cdp_target_id, "reset", 0)
            .await
    {
        tracing::warn!(
            code = "SETTLE_RENDER_RESET_FAILED",
            cdp_target_id,
            detail = %error.detail(),
            "a tab may keep rendering in the background until it closes"
        );
    }
}

struct Limits {
    quiet: Duration,
    timeout: Duration,
}

impl SettleParams {
    fn limits(&self) -> Result<Limits, ErrorData> {
        let quiet_ms = self.quiet_ms.unwrap_or(DEFAULT_QUIET_MS);
        let timeout_ms = self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        if !(MIN_QUIET_MS..=MAX_QUIET_MS).contains(&quiet_ms)
            || timeout_ms > MAX_TIMEOUT_MS
            || timeout_ms <= quiet_ms
        {
            return Err(mcp_error(
                error_codes::TOOL_PARAMS_INVALID,
                format!(
                    "settle needs quiet_ms {MIN_QUIET_MS}-{MAX_QUIET_MS} and a larger timeout_ms up to {MAX_TIMEOUT_MS}; got quiet_ms={quiet_ms} timeout_ms={timeout_ms}"
                ),
            ));
        }
        Ok(Limits {
            quiet: Duration::from_millis(quiet_ms),
            timeout: Duration::from_millis(timeout_ms),
        })
    }

    pub(super) fn validate(&self) -> Result<(), ErrorData> {
        self.limits().map(|_| ())
    }
}

impl SynapseService {
    /// The tab or window `params` names, else the session's target, if it has one.
    pub(super) async fn settle_target(
        &self,
        params: &SettleParams,
        session_id: &str,
    ) -> Result<Option<SessionTarget>, ErrorData> {
        let target = match &params.target {
            Some(SetTargetParam::Window { window_hwnd }) => {
                SessionTarget::Window { hwnd: *window_hwnd }
            }
            Some(SetTargetParam::Cdp {
                window_hwnd,
                cdp_target_id,
            }) => SessionTarget::Cdp {
                window_hwnd: *window_hwnd,
                cdp_target_id: cdp_target_id.clone(),
            },
            None => match self.session_target(Some(session_id))? {
                Some(target) => target,
                None => return Ok(None),
            },
        };
        let SessionTarget::Cdp {
            window_hwnd,
            cdp_target_id,
        } = target
        else {
            return Ok(Some(target));
        };
        // Reading a tab needs the same ownership as any other tab operation.
        let (window_hwnd, cdp_target_id) = self
            .resolve_cdp_tab_mutation_target_adopting(
                "target",
                session_id,
                Some(window_hwnd),
                Some(&cdp_target_id),
            )
            .await?;
        Ok(Some(SessionTarget::Cdp {
            window_hwnd,
            cdp_target_id,
        }))
    }

    /// Wait until the target stops changing. `before` is a reading taken before the action
    /// whose effect is wanted; without it, changes are measured from the first reading here.
    pub(super) async fn settle(
        &self,
        params: &SettleParams,
        session_id: &str,
        before: Option<(SessionTarget, TargetView)>,
    ) -> Result<SettleReport, ErrorData> {
        let limits = params.limits()?;
        let target = self
            .settle_target(params, session_id)
            .await?
            .ok_or_else(|| {
                mcp_error(
                    error_codes::TARGET_NOT_SET,
                    "settle has nothing to watch: pass `target`, or set this session's target first",
                )
            })?;
        let rendering = TabRendering::start(&target).await?;
        let report = self.watch(&limits, session_id, &target, before).await;
        rendering.stop().await;
        report
    }

    async fn watch(
        &self,
        limits: &Limits,
        session_id: &str,
        target: &SessionTarget,
        before: Option<(SessionTarget, TargetView)>,
    ) -> Result<SettleReport, ErrorData> {
        let started = Instant::now();
        let before = before.and_then(|(seen, view)| (seen == *target).then_some(view));
        let compared_with = if before.is_some() {
            "before_step"
        } else {
            "wait_start"
        };
        let mut baseline = before;
        let mut current: Option<TargetView> = None;
        let mut last_change = started;
        let mut failing_since: Option<Instant> = None;
        let mut last_read_error = None;
        let mut still_changing = Vec::new();
        let mut reads = 0_u32;
        let settled = loop {
            super::operator_panic_boundary::ensure_mcp_request_not_cancelled("settle_read")?;
            let read_at = Instant::now();
            let remaining = limits.timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break false;
            }
            reads = reads.saturating_add(1);
            match tokio::time::timeout(remaining, self.read_target_view(session_id, target)).await {
                Err(_elapsed) => {
                    last_read_error = Some("the last read did not finish in time".to_owned());
                    break false;
                }
                Ok(Err(error)) => {
                    let since = *failing_since.get_or_insert(read_at);
                    if since.elapsed() >= READ_FAILURE_GRACE {
                        return Err(error);
                    }
                    last_read_error = Some(error.message.to_string());
                    last_change = Instant::now();
                }
                Ok(Ok(view)) => {
                    failing_since = None;
                    last_read_error = None;
                    if current.as_ref() == Some(&view) {
                        if !view.loading && read_at.duration_since(last_change) >= limits.quiet {
                            break true;
                        }
                    } else {
                        if let Some(previous) = &current {
                            let (added, removed) = difference(&previous.lines, &view.lines);
                            still_changing = if added.is_empty() { removed } else { added };
                        }
                        last_change = Instant::now();
                        baseline.get_or_insert_with(|| view.clone());
                        current = Some(view);
                    }
                }
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        };
        let Some(current) = current else {
            return Err(mcp_error(
                error_codes::BROWSER_WAIT_TIMEOUT,
                format!(
                    "settle could not read the target within {} ms: {}",
                    limits.timeout.as_millis(),
                    last_read_error.unwrap_or_default()
                ),
            ));
        };
        let baseline = baseline.unwrap_or_else(|| current.clone());
        let (added, removed) = difference(&baseline.lines, &current.lines);
        let redact = |url: &Option<String>| url.as_deref().map(redact_url_for_public_readback);
        Ok(SettleReport {
            settled,
            timed_out: !settled,
            elapsed_ms: millis(started.elapsed()),
            quiet_ms: millis(limits.quiet),
            reads,
            compared_with,
            changed: baseline.lines != current.lines
                || baseline.url != current.url
                || baseline.title != current.title,
            title_before: (baseline.title != current.title).then(|| baseline.title.clone()),
            url_before: if baseline.url == current.url {
                None
            } else {
                redact(&baseline.url)
            },
            url: redact(&current.url),
            title: current.title,
            added_total: added.len(),
            removed_total: removed.len(),
            added: reported(added),
            removed: reported(removed),
            still_changing: if settled {
                Vec::new()
            } else {
                reported(still_changing)
            },
            partial: current.partial,
            last_read_error: if settled { None } else { last_read_error },
        })
    }

    /// Read the target as it is now.
    pub(super) async fn read_target_view(
        &self,
        session_id: &str,
        target: &SessionTarget,
    ) -> Result<TargetView, ErrorData> {
        match target {
            SessionTarget::Window { hwnd } => self.read_window_view(session_id, *hwnd).await,
            SessionTarget::Cdp {
                window_hwnd,
                cdp_target_id,
            } => {
                self.read_tab_view(session_id, *window_hwnd, cdp_target_id)
                    .await
            }
        }
    }

    async fn read_window_view(&self, session_id: &str, hwnd: i64) -> Result<TargetView, ErrorData> {
        let service = self.clone();
        let session_id = session_id.to_owned();
        let (tree, title) = tokio::task::spawn_blocking(move || {
            service.window_tree_for_settle(&session_id, hwnd, WINDOW_TREE_DEPTH)
        })
        .await
        .map_err(|error| {
            mcp_error(
                error_codes::TOOL_INTERNAL_ERROR,
                format!("settle window reader stopped unexpectedly: {error}"),
            )
        })??;
        let lines = tree
            .nodes
            .iter()
            .filter_map(|node| {
                control_line(&node.role, &node.name, node.value.as_deref(), node.enabled)
            })
            .collect();
        Ok(TargetView {
            url: None,
            title,
            loading: false,
            lines,
            partial: tree.truncated,
        })
    }

    async fn read_tab_view(
        &self,
        session_id: &str,
        window_hwnd: i64,
        cdp_target_id: &str,
    ) -> Result<TargetView, ErrorData> {
        let (text, controls) = tokio::try_join!(
            read_tab_text(window_hwnd, cdp_target_id),
            self.tab_controls(session_id, window_hwnd, cdp_target_id),
        )?;
        let mut lines = text
            .text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        lines.extend(controls.nodes.iter().filter_map(|node| {
            control_line(&node.role, &node.name, node.value.as_deref(), node.enabled)
        }));
        Ok(TargetView {
            url: Some(text.url),
            title: text.title,
            loading: !text.ready_state.is_empty() && text.ready_state != "complete",
            lines,
            partial: text.truncated
                || controls.truncated_by_max_nodes
                || controls.truncated_by_depth,
        })
    }
}

struct TabText {
    url: String,
    title: String,
    ready_state: String,
    text: String,
    truncated: bool,
}

#[cfg(windows)]
async fn read_tab_text(window_hwnd: i64, cdp_target_id: &str) -> Result<TabText, ErrorData> {
    if !cdp_target_id.starts_with("chrome-tab:") {
        let endpoint = synapse_a11y::endpoint_for_window(window_hwnd).ok_or_else(|| {
            mcp_error(
                error_codes::A11Y_NOT_AVAILABLE,
                format!("settle found no browser connection for window {window_hwnd:#x}"),
            )
        })?;
        let page = synapse_a11y::cdp_page_text_target(
            &endpoint,
            cdp_target_id,
            usize::try_from(MAX_PAGE_CHARS).unwrap_or(usize::MAX),
        )
        .await
        .map_err(|error| mcp_error(error.code(), format!("settle page read failed: {error}")))?;
        return Ok(TabText {
            url: page.url,
            title: page.title,
            ready_state: page.ready_state,
            text: page.text,
            truncated: page.text_truncated,
        });
    }
    #[derive(Deserialize)]
    struct PageText {
        url: String,
        title: String,
        ready_state: String,
        text: String,
        next_offset: Option<u64>,
    }
    let value = crate::chrome_debugger_bridge::page_text(
        window_hwnd,
        cdp_target_id,
        None,
        0,
        MAX_PAGE_CHARS,
    )
    .await
    .map_err(|error| {
        mcp_error(
            error.code(),
            format!("settle page read failed: {}", error.detail()),
        )
    })?;
    let page = serde_json::from_value::<PageText>(value).map_err(|error| {
        mcp_error(
            error_codes::OBSERVE_INTERNAL,
            format!("settle page read could not be decoded: {error}"),
        )
    })?;
    Ok(TabText {
        url: page.url,
        title: page.title,
        ready_state: page.ready_state,
        text: page.text,
        truncated: page.next_offset.is_some(),
    })
}

#[cfg(not(windows))]
async fn read_tab_text(_window_hwnd: i64, _cdp_target_id: &str) -> Result<TabText, ErrorData> {
    Err(mcp_error(
        error_codes::A11Y_NOT_AVAILABLE,
        "settle is only available on Windows in this build",
    ))
}

/// `button "Save"`, `textbox "Name" = "Ada"`; nothing for unnamed layout elements.
fn control_line(role: &str, name: &str, value: Option<&str>, enabled: bool) -> Option<String> {
    let name = name.trim();
    let value = value.map(str::trim).filter(|value| !value.is_empty());
    if name.is_empty() && value.is_none() {
        return None;
    }
    let mut line = format!("{role} {name:?}");
    if let Some(value) = value {
        line.push_str(&format!(" = {value:?}"));
    }
    if !enabled {
        line.push_str(" (disabled)");
    }
    Some(line)
}

/// Lines only in `after` and lines only in `before`, counting repeats, in reading order.
fn difference(before: &[String], after: &[String]) -> (Vec<String>, Vec<String>) {
    fn only_in(lines: &[String], other: &[String]) -> Vec<String> {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for line in other {
            *counts.entry(line).or_default() += 1;
        }
        lines
            .iter()
            .filter(|line| match counts.get_mut(line.as_str()) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    false
                }
                _ => true,
            })
            .cloned()
            .collect()
    }
    (only_in(after, before), only_in(before, after))
}

fn reported(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .take(MAX_REPORTED_LINES)
        .map(|line| {
            if line.chars().count() <= MAX_REPORTED_LINE_CHARS {
                line
            } else {
                line.chars()
                    .take(MAX_REPORTED_LINE_CHARS)
                    .chain(std::iter::once('…'))
                    .collect()
            }
        })
        .collect()
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
