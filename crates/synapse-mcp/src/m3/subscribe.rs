use chrono::{DateTime, Utc};
use rmcp::{ErrorData, schemars::JsonSchema};
use serde::{Deserialize, Serialize};
use synapse_core::{Event, EventFilter, error_codes};

use crate::{
    http::sse::{SseCancelError, SseState},
    m1::mcp_error,
};

use super::{
    a11y_events,
    permissions::{Permission, RequiredPermissions, required},
};

const DEFAULT_BUFFER_SIZE: u32 = 4096;

const fn default_kinds() -> Vec<String> {
    Vec::new()
}

const fn default_snapshot_first() -> bool {
    false
}

const fn default_buffer_size() -> u32 {
    DEFAULT_BUFFER_SIZE
}

const fn default_filter() -> Option<EventFilter> {
    None
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeParams {
    #[serde(default = "default_kinds")]
    #[schemars(default = "default_kinds")]
    pub kinds: Vec<String>,
    #[serde(default = "default_filter")]
    #[schemars(default = "default_filter")]
    pub filter: Option<EventFilter>,
    #[serde(default = "default_snapshot_first")]
    #[schemars(default = "default_snapshot_first")]
    pub snapshot_first: bool,
    #[serde(default = "default_buffer_size")]
    #[schemars(default = "default_buffer_size", range(min = 4096, max = 4096))]
    pub buffer_size: u32,
    /// Read this subscription's new events instead of opening another one.
    #[serde(default)]
    pub subscription_id: Option<String>,
    /// With `subscription_id`: how long to wait for an event when there is none yet.
    #[serde(default)]
    #[schemars(range(max = 30_000))]
    pub wait_ms: u32,
    /// With `subscription_id`: end the subscription.
    #[serde(default)]
    pub cancel: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeResponse {
    pub subscription_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// Events since the last read, oldest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<Event>>,
    /// Some events were dropped because they were not read in time.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub events_lost: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

const MAX_WAIT_MS: u32 = 30_000;

/// Reads or ends a subscription that this session opened.
pub async fn use_subscription(
    sse_state: &SseState,
    subscription_id: &str,
    params: &SubscribeParams,
    session_id: Option<&str>,
) -> Result<SubscribeResponse, ErrorData> {
    if params.wait_ms > MAX_WAIT_MS {
        return Err(mcp_error(
            error_codes::TOOL_PARAMS_INVALID,
            format!(
                "subscribe wait_ms must be 0..={MAX_WAIT_MS}; got {}",
                params.wait_ms
            ),
        ));
    }
    if !params.kinds.is_empty() || params.filter.is_some() || params.snapshot_first {
        return Err(mcp_error(
            error_codes::TOOL_PARAMS_INVALID,
            "subscribe with subscription_id reads or cancels an open subscription; kinds, filter and snapshot_first belong to the call that opens one",
        ));
    }
    let failed = |error: SseCancelError| mcp_error(error.code(), error.message(subscription_id));
    let owned = session_id
        .map(|session_id| sse_state.subscription_ids_for_session(session_id))
        .transpose()
        .map_err(failed)?
        .is_some_and(|ids| ids.iter().any(|id| id == subscription_id));
    if !owned {
        return Err(failed(SseCancelError::NotFound));
    }
    let wait = std::time::Duration::from_millis(u64::from(params.wait_ms));
    let (events, events_lost) = sse_state
        .next_events(subscription_id, wait)
        .await
        .map_err(failed)?;
    if params.cancel {
        sse_state.cancel(subscription_id).map_err(failed)?;
    }
    Ok(SubscribeResponse {
        subscription_id: subscription_id.to_owned(),
        started_at: None,
        events: Some(events),
        events_lost,
        cancelled: params.cancel,
    })
}

#[must_use]
pub fn required_permissions(_params: &SubscribeParams) -> RequiredPermissions {
    required([Permission::ReadEvents])
}

#[must_use]
pub fn requires_a11y_event_bridge(params: &SubscribeParams) -> bool {
    a11y_events::kinds_require_a11y_bridge(&params.kinds)
        || params
            .filter
            .as_ref()
            .is_some_and(a11y_events::event_filter_requires_a11y_bridge)
}

pub fn subscribe_to_events(
    sse_state: &SseState,
    params: &SubscribeParams,
    owner_session_id: Option<String>,
) -> Result<SubscribeResponse, ErrorData> {
    if params.buffer_size != DEFAULT_BUFFER_SIZE {
        return Err(mcp_error(
            error_codes::TOOL_PARAMS_INVALID,
            format!(
                "subscribe buffer_size must be {DEFAULT_BUFFER_SIZE}; got {}",
                params.buffer_size
            ),
        ));
    }
    if params.cancel || params.wait_ms != 0 {
        return Err(mcp_error(
            error_codes::TOOL_PARAMS_INVALID,
            "subscribe wait_ms and cancel need the subscription_id of an open subscription",
        ));
    }
    let filter = params.filter.clone().unwrap_or(EventFilter::All);
    let subscription_id = sse_state
        .subscribe(
            filter,
            params.kinds.clone(),
            params.snapshot_first,
            owner_session_id,
        )
        .map_err(|error| mcp_error(error.code(), error.message()))?;
    Ok(SubscribeResponse {
        subscription_id,
        started_at: Some(Utc::now()),
        events: None,
        events_lost: false,
        cancelled: false,
    })
}
