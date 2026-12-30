use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rmcp::transport::streamable_http_server::session::SessionState;
use schemars::JsonSchema;
use serde::Serialize;

const DEFAULT_STALE_AFTER_MS: u64 = 5 * 60 * 1000;

pub(crate) type SharedSessionRegistry = Arc<Mutex<SessionRegistry>>;

#[derive(Debug)]
pub(crate) struct SessionRegistry {
    stale_after_ms: u64,
    entries: BTreeMap<String, SessionRegistryEntry>,
}

#[derive(Clone, Debug)]
pub(crate) struct SessionRegistryEntry {
    pub session_id: String,
    pub transport: String,
    pub client_name: Option<String>,
    pub client_version: Option<String>,
    pub protocol_version: Option<String>,
    pub agent_kind: String,
    pub started_at_unix_ms: u64,
    pub last_seen_unix_ms: u64,
    pub closed_at_unix_ms: Option<u64>,
    pub last_action: Option<String>,
    pub last_reason_code: Option<String>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionRegistryRead {
    pub session_id: String,
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    pub agent_kind: String,
    pub lifecycle: String,
    pub started_at_unix_ms: u64,
    pub last_seen_unix_ms: u64,
    pub last_seen_ms_ago: u64,
    pub stale_after_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reason_code: Option<String>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self {
            stale_after_ms: DEFAULT_STALE_AFTER_MS,
            entries: BTreeMap::new(),
        }
    }
}

impl SessionRegistry {
    pub(crate) fn set_stale_after(&mut self, ttl: Option<Duration>) {
        self.stale_after_ms = ttl
            .map(duration_millis_u64)
            .unwrap_or(DEFAULT_STALE_AFTER_MS)
            .max(1);
    }

    pub(crate) const fn stale_after_ms(&self) -> u64 {
        self.stale_after_ms
    }

    /// Records (or refreshes) a session as initialized. Returns `true` when
    /// the session became newly visible — the entry was created or was
    /// previously closed — so callers journal exactly one lifecycle event
    /// per live transition (#897).
    pub(crate) fn record_initialized(
        &mut self,
        session_id: &str,
        state: &SessionState,
        transport: &str,
        now_unix_ms: u64,
    ) -> bool {
        let client_name = state.initialize_params.client_info.name.clone();
        let client_version = state.initialize_params.client_info.version.clone();
        let protocol_version = Some(format!("{:?}", state.initialize_params.protocol_version));
        let mut newly_visible = false;
        let entry = self
            .entries
            .entry(session_id.to_owned())
            .or_insert_with(|| {
                newly_visible = true;
                SessionRegistryEntry {
                    session_id: session_id.to_owned(),
                    transport: transport.to_owned(),
                    client_name: None,
                    client_version: None,
                    protocol_version: None,
                    agent_kind: "unknown".to_owned(),
                    started_at_unix_ms: now_unix_ms,
                    last_seen_unix_ms: now_unix_ms,
                    closed_at_unix_ms: None,
                    last_action: None,
                    last_reason_code: None,
                }
            });
        newly_visible |= entry.closed_at_unix_ms.is_some();
        entry.transport = transport.to_owned();
        entry.client_name = Some(client_name.clone());
        entry.client_version = Some(client_version);
        entry.protocol_version = protocol_version;
        entry.agent_kind = infer_agent_kind(&client_name);
        entry.last_seen_unix_ms = entry.last_seen_unix_ms.max(now_unix_ms);
        entry.closed_at_unix_ms = None;
        newly_visible
    }

    pub(crate) fn record_seen(
        &mut self,
        session_id: &str,
        action: Option<String>,
        now_unix_ms: u64,
    ) {
        let entry = self
            .entries
            .entry(session_id.to_owned())
            .or_insert_with(|| SessionRegistryEntry {
                session_id: session_id.to_owned(),
                transport: "http".to_owned(),
                client_name: None,
                client_version: None,
                protocol_version: None,
                agent_kind: "unknown".to_owned(),
                started_at_unix_ms: now_unix_ms,
                last_seen_unix_ms: now_unix_ms,
                closed_at_unix_ms: None,
                last_action: None,
                last_reason_code: None,
            });
        entry.last_seen_unix_ms = now_unix_ms;
        if let Some(action) = action {
            entry.last_action = Some(action);
            entry.last_reason_code = None;
        }
    }

    pub(crate) fn record_closed(&mut self, session_id: &str, now_unix_ms: u64) -> bool {
        self.record_closed_with_reason(session_id, now_unix_ms, None)
    }

    /// Records a session as closed. Returns `true` when this call actually
    /// transitioned the entry to closed (it was open or unknown before), so
    /// callers journal exactly one `exited` event per session (#897).
    pub(crate) fn record_closed_with_reason(
        &mut self,
        session_id: &str,
        now_unix_ms: u64,
        reason_code: Option<&str>,
    ) -> bool {
        let entry = self
            .entries
            .entry(session_id.to_owned())
            .or_insert_with(|| SessionRegistryEntry {
                session_id: session_id.to_owned(),
                transport: "http".to_owned(),
                client_name: None,
                client_version: None,
                protocol_version: None,
                agent_kind: "unknown".to_owned(),
                started_at_unix_ms: now_unix_ms,
                last_seen_unix_ms: now_unix_ms,
                closed_at_unix_ms: None,
                last_action: None,
                last_reason_code: None,
            });
        let transitioned = entry.closed_at_unix_ms.is_none();
        entry.last_seen_unix_ms = now_unix_ms;
        entry.closed_at_unix_ms = Some(now_unix_ms);
        entry.last_reason_code = reason_code.map(ToOwned::to_owned);
        transitioned
    }

    pub(crate) fn client_name(&self, session_id: &str) -> Option<String> {
        self.entries.get(session_id)?.client_name.clone()
    }

    pub(crate) fn reads(&self, now_unix_ms: u64) -> Vec<SessionRegistryRead> {
        self.entries
            .values()
            .map(|entry| self.entry_read(entry, now_unix_ms))
            .collect()
    }

    pub(crate) fn entry_read(
        &self,
        entry: &SessionRegistryEntry,
        now_unix_ms: u64,
    ) -> SessionRegistryRead {
        let last_seen_ms_ago = now_unix_ms.saturating_sub(entry.last_seen_unix_ms);
        let lifecycle = if entry.closed_at_unix_ms.is_some() {
            "closed"
        } else if last_seen_ms_ago > self.stale_after_ms {
            "stale"
        } else {
            "live"
        };
        SessionRegistryRead {
            session_id: entry.session_id.clone(),
            transport: entry.transport.clone(),
            client_name: entry.client_name.clone(),
            client_version: entry.client_version.clone(),
            protocol_version: entry.protocol_version.clone(),
            agent_kind: entry.agent_kind.clone(),
            lifecycle: lifecycle.to_owned(),
            started_at_unix_ms: entry.started_at_unix_ms,
            last_seen_unix_ms: entry.last_seen_unix_ms,
            last_seen_ms_ago,
            stale_after_ms: self.stale_after_ms,
            closed_at_unix_ms: entry.closed_at_unix_ms,
            last_action: entry.last_action.clone(),
            last_reason_code: entry.last_reason_code.clone(),
        }
    }
}

pub(crate) fn unix_time_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(duration_millis_u64)
        .unwrap_or_default()
}

fn duration_millis_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn infer_agent_kind(client_name: &str) -> String {
    let lower = client_name.to_ascii_lowercase();
    if lower.contains("codex") {
        "codex".to_owned()
    } else if lower.contains("claude") {
        "claude".to_owned()
    } else {
        "unknown".to_owned()
    }
}
