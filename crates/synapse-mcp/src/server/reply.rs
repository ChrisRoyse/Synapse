//! What an agent reads. Tools build full JSON results; this module turns each one into
//! dense plain text (#2285): everything the agent can act on, each fact once, no empty
//! fields, no provenance, and no length limit.
//!
//! Element ids are replaced by short refs (`bq12`). A ref is stable for the session and
//! is accepted wherever an element id is.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    sync::{Mutex, MutexGuard, OnceLock, PoisonError},
};

use rmcp::model::{CallToolResult, Content, JsonObject};
use serde_json::{Map, Value};
use synapse_core::error_codes;

use super::{ErrorData, mcp_error};

type Object = Map<String, Value>;

// ---------------------------------------------------------------------------
// Element refs

#[derive(Default)]
struct SessionRefs {
    ids: Vec<String>,
    index: HashMap<String, usize>,
}

static REFS: Mutex<BTreeMap<String, SessionRefs>> = Mutex::new(BTreeMap::new());

fn refs() -> MutexGuard<'static, BTreeMap<String, SessionRefs>> {
    REFS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Two letters that differ between daemon runs, so that a ref from before a restart is
/// refused instead of naming some other element.
fn ref_prefix() -> &'static str {
    static PREFIX: OnceLock<String> = OnceLock::new();
    PREFIX.get_or_init(|| {
        const LETTERS: &[u8; 20] = b"bcdfghjklmnpqrstvwxz";
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let letter = |value: u64| {
            let index = usize::try_from(value % 20).unwrap_or(0);
            char::from(LETTERS[index])
        };
        [letter(seed / 20), letter(seed)].iter().collect()
    })
}

fn is_ref(text: &str) -> bool {
    text.len() > 2
        && text.is_char_boundary(2)
        && text[..2].bytes().all(|byte| byte.is_ascii_lowercase())
        && text[2..].bytes().all(|byte| byte.is_ascii_digit())
}

fn is_element_id(text: &str) -> bool {
    (text.starts_with("chrome-tab:") && text.contains(":path:"))
        || text.strip_prefix("0x").is_some_and(|rest| {
            rest.split_once(':').is_some_and(|(hwnd, runtime)| {
                !hwnd.is_empty()
                    && !runtime.is_empty()
                    && hwnd.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && runtime.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        })
}

fn is_element_key(key: &str) -> bool {
    key.contains("element_id") || matches!(key, "subtree_root" | "anchor" | "parent")
}

/// Replaces refs in the arguments of a call by the element ids they stand for.
pub(super) fn expand_refs(session: Option<&str>, args: &mut JsonObject) -> Result<(), ErrorData> {
    fn walk(session: Option<&str>, value: &mut Value, element: bool) -> Result<(), ErrorData> {
        match value {
            Value::String(text) if element && is_ref(text) => {
                let known = session.and_then(|session| {
                    let position = text
                        .strip_prefix(ref_prefix())?
                        .parse::<usize>()
                        .ok()?
                        .checked_sub(1)?;
                    refs().get(session)?.ids.get(position).cloned()
                });
                let Some(id) = known else {
                    return Err(mcp_error(
                        error_codes::ACTION_TARGET_INVALID,
                        format!(
                            "unknown element ref {text}: refs belong to one session and end when Synapse restarts. Read the window or page again and use a new ref"
                        ),
                    ));
                };
                *text = id;
                Ok(())
            }
            Value::Array(items) => items
                .iter_mut()
                .try_for_each(|item| walk(session, item, element)),
            Value::Object(fields) => fields
                .iter_mut()
                .try_for_each(|(key, item)| walk(session, item, is_element_key(key))),
            _ => Ok(()),
        }
    }
    args.iter_mut()
        .try_for_each(|(key, value)| walk(session, value, is_element_key(key)))
}

/// Forgets the refs of a session that has ended.
pub(super) fn forget_session(session: &str) {
    refs().remove(session);
}

// ---------------------------------------------------------------------------
// Entry points

struct Reply<'a> {
    session: Option<&'a str>,
}

/// The compact form of a tool's outcome, failures included: a client shows an agent the
/// text of a failed result, but only the message of a protocol error.
pub(super) fn compact(
    tool: &str,
    session: Option<&str>,
    outcome: Result<CallToolResult, ErrorData>,
) -> CallToolResult {
    let reply = Reply { session };
    let mut result = match outcome {
        Ok(result) => result,
        Err(error) => return CallToolResult::error(vec![Content::text(reply.error(&error))]),
    };
    if let Some(value) = result.structured_content.take() {
        let mut text = reply.tool(tool, &value);
        if text.trim().is_empty() {
            "nothing to report".clone_into(&mut text);
        }
        let mut content = vec![Content::text(text)];
        content.extend(
            result
                .content
                .into_iter()
                .filter(|part| part.as_text().is_none()),
        );
        result.content = content;
    }
    result
}

/// Fields that say how a result was obtained, repeat the request, or repeat a sibling.
const NOISE: &[&str] = &[
    "activation_event",
    "after_signature",
    "args_original_count",
    "attached_frame_target_count",
    "auto_wait",
    "auto_wait_poll_count",
    "auto_wait_readback",
    "backend_tier_used",
    "backend_used",
    "before_signature",
    "capture_backend",
    "cf_name",
    "chrome_window_candidate_count",
    "chrome_window_id",
    "chrome_window_non_focused_count",
    "chrome_window_selection_reason",
    "command_metadata_policy",
    "daemon_lifecycle",
    "debugger_protocol_version",
    "delegated_tool",
    "detail_hint",
    "dispatched_events",
    "document_id",
    "double_click_window_ms",
    "endpoint",
    "events_dispatched",
    "extension_id",
    "facade_contract_sha256",
    "foreground_lane_capacity",
    "frame_document_id",
    "frame_result_count",
    "host_id",
    "inter_click_delay_ms",
    "is_dwm_composed",
    "key_hex",
    "keys_pressed",
    "method",
    "native_click_method",
    "now_unix_ms",
    "omitted_sections",
    "operation",
    "policy_row_key_hex",
    "press_hold_ms",
    "process_path",
    "profile_independent_of_grants_note",
    "readback_backend",
    "redaction_policy",
    "required_foreground",
    "resolved_by",
    "returned_by_value",
    "returned_count",
    "routing",
    "source_id",
    "synthetic_press_sequence",
    "target_attached",
    "target_candidate_count",
    "target_key",
    "target_selection_reason",
    "this_session_id",
    "tier_attempts",
    "transport",
    "used_human_os_foreground_window",
    "used_invoke_pattern",
    "value_len_bytes",
    "viewport_point",
];

fn is_noise(key: &str, value: &Value) -> bool {
    match value {
        Value::Null => return true,
        Value::String(text) if text.is_empty() => return true,
        Value::Array(items) if items.is_empty() => return true,
        Value::Object(fields) if fields.is_empty() => return true,
        Value::Bool(false)
            if key.ends_with("truncated")
                || key.ends_with("redacted")
                || key == "timed_out"
                || key == "partial"
                || key == "cancel_requested" =>
        {
            return true;
        }
        Value::Bool(true) if key == "ok" => return true,
        Value::String(state) if key == "ready_state" && state == "complete" => return true,
        Value::String(button) if key == "button" && button == "left" => return true,
        Value::Number(count)
            if (matches!(key, "click_count" | "match_count") && count.as_i64() == Some(1))
                || (key.starts_with("history_") && count.as_i64().is_some_and(|at| at <= 0)) =>
        {
            return true;
        }
        _ => {}
    }
    NOISE.contains(&key)
        || key.ends_with("source_of_truth")
        || key.ends_with("sha256")
        || key.ends_with("_original_bytes")
        || key.ends_with("readback_source")
        || key.starts_with("human_os_foreground_")
        || key.starts_with("restored_")
        || key.starts_with("in_page_")
        || key.starts_with("truncated_by_") && value == &Value::Bool(false)
}

impl Reply<'_> {
    fn tool(&self, tool: &str, value: &Value) -> String {
        let special = match tool {
            "observe" => self.observe(value),
            "find" => self.found(value),
            "read_text" => Self::read_text(value),
            "act" => self.act(value),
            "browser_tabs" => self.tabs(value),
            "browser_capture" => Self::page_picture(value),
            "browser_debugger" => Self::evaluated(value),
            "browser_dom" => self.dom(value),
            "browser_nav" => Self::navigated(value),
            "browser_storage" => self.stored(value),
            "shell" => self.shell(value),
            "health" => self.health(value),
            "steps" => self.steps(value),
            "target" => value
                .get("settle")
                .map(|settle| self.settle(settle))
                .or_else(|| self.windows(value)),
            _ => None,
        };
        special.unwrap_or_else(|| {
            if tool.starts_with("browser_") {
                self.any(&without_own_tab(value))
            } else {
                self.any(value)
            }
        })
    }

    /// Any result: pruned, with single-field wrappers removed.
    fn any(&self, value: &Value) -> String {
        let Some(pruned) = self.prune("", value) else {
            return "ok".to_owned();
        };
        let mut inner = &pruned;
        while let Value::Object(fields) = inner
            && fields.len() == 1
            && fields.values().all(|only| self.inline("", only).is_none())
            && let Some(only @ Value::Object(_)) = fields.values().next()
        {
            inner = only;
        }
        let mut out = String::new();
        self.block(&mut out, 0, inner);
        let out = out.trim_end();
        if out.is_empty() {
            "ok".to_owned()
        } else {
            out.to_owned()
        }
    }

    /// What is left of an object once the named fields have been told in another way.
    fn rest(&self, fields: &Object, told: &[&str]) -> String {
        let rest = fields
            .iter()
            .filter(|(key, _)| !told.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<Object>();
        match self.prune("", &Value::Object(rest)) {
            None => String::new(),
            Some(value) => {
                let mut out = String::new();
                self.block(&mut out, 0, &value);
                out.trim_end().to_owned()
            }
        }
    }

    fn prune(&self, key: &str, value: &Value) -> Option<Value> {
        if is_noise(key, value) {
            return None;
        }
        match value {
            Value::String(text) if self.session == Some(text.as_str()) => None,
            Value::Array(items) => {
                let items = items
                    .iter()
                    .filter_map(|item| self.prune("", item))
                    .collect::<Vec<_>>();
                (!items.is_empty()).then_some(Value::Array(items))
            }
            Value::Object(fields) => {
                let kept = fields
                    .iter()
                    .filter(|(key, _)| !repeats_sibling(key, fields))
                    .filter_map(|(key, value)| Some((key.clone(), self.prune(key, value)?)))
                    .collect::<Object>();
                (!kept.is_empty()).then_some(Value::Object(kept))
            }
            _ => Some(value.clone()),
        }
    }

    // -- generic layout -----------------------------------------------------

    /// One value on one line, or `None` if it needs lines of its own.
    fn inline(&self, key: &str, value: &Value) -> Option<String> {
        match value {
            Value::Null => Some("-".to_owned()),
            Value::Bool(flag) => Some(flag.to_string()),
            Value::Number(number) => Some(number_text(key, number)),
            Value::String(text) => {
                if text.trim_end().contains('\n') {
                    return None;
                }
                // Windows' long-path marker says nothing about where the file is.
                let text = text.strip_prefix(r"\\?\").unwrap_or(text);
                Some(if is_element_id(text) {
                    self.short(text)
                } else {
                    quoted(text)
                })
            }
            Value::Array(items) => {
                let parts = items
                    .iter()
                    .map(|item| match item {
                        Value::Array(_) | Value::Object(_) => None,
                        _ => self.inline(key, item),
                    })
                    .collect::<Option<Vec<_>>>()?;
                Some(format!("[{}]", parts.join(", ")))
            }
            Value::Object(fields) => geometry(fields).or_else(|| target_text(fields)),
        }
    }

    fn block(&self, out: &mut String, depth: usize, value: &Value) {
        match value {
            Value::Object(fields) => {
                let mut line = Vec::new();
                let mut blocks = Vec::new();
                for (key, value) in fields {
                    match self.inline(key, value) {
                        Some(text) => line.push(format!("{}={text}", key_text(key, value))),
                        None => blocks.push((key, value)),
                    }
                }
                if !line.is_empty() {
                    push_line(out, depth, &line.join(" "));
                }
                for (key, value) in blocks {
                    match value {
                        Value::String(text) => {
                            push_line(out, depth, &format!("{key}:"));
                            push_text(out, text);
                        }
                        _ => {
                            let mut inner = String::new();
                            self.block(&mut inner, depth + 1, value);
                            if inner.lines().count() == 1 {
                                push_line(out, depth, &format!("{key}: {}", inner.trim()));
                            } else {
                                push_line(out, depth, &format!("{key}:"));
                                out.push_str(&inner);
                            }
                        }
                    }
                }
            }
            Value::Array(items) => self.rows(out, depth, items),
            Value::String(text) => push_text(out, text),
            other => push_line(out, depth, &self.inline("", other).unwrap_or_default()),
        }
    }

    /// A list of records: values all share are said once, then one line per record.
    fn rows(&self, out: &mut String, depth: usize, items: &[Value]) {
        let records = items
            .iter()
            .filter_map(Value::as_object)
            .collect::<Vec<_>>();
        if records.len() != items.len() {
            for item in items {
                self.block(out, depth, item);
            }
            return;
        }
        let mut keys = Vec::<&String>::new();
        for record in &records {
            for key in record.keys() {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        let mut shared = Vec::new();
        if records.len() > 2 {
            keys.retain(|key| {
                let first = records[0].get(*key);
                let same = first.is_some_and(|value| self.inline(key, value).is_some())
                    && records.iter().all(|record| record.get(*key) == first);
                if same && let Some(value) = first {
                    let text = self.inline(key, value).unwrap_or_default();
                    shared.push(format!("{}={text}", key_text(key, value)));
                }
                !same
            });
        }
        if !shared.is_empty() {
            push_line(out, depth, &format!("all: {}", shared.join(" ")));
        }
        // Fields nearly every record has become columns; the others are named in place.
        let columns = keys
            .iter()
            .copied()
            .filter(|key| {
                let filled = records
                    .iter()
                    .filter(|record| {
                        record
                            .get(*key)
                            .is_some_and(|value| self.inline(key, value).is_some())
                    })
                    .count();
                records.len() > 2 && filled * 10 >= records.len() * 8
            })
            .collect::<Vec<_>>();
        if !columns.is_empty() {
            let names = columns
                .iter()
                .map(|key| {
                    let sample = records.iter().find_map(|record| record.get(*key));
                    key_text(key, sample.unwrap_or(&Value::Null)).to_owned()
                })
                .collect::<Vec<_>>();
            push_line(out, depth, &format!("({})", names.join(" ")));
        }
        for record in records {
            let mut line = columns
                .iter()
                .map(|key| {
                    record
                        .get(*key)
                        .and_then(|value| self.inline(key, value))
                        .unwrap_or_else(|| "-".to_owned())
                })
                .collect::<Vec<_>>();
            let mut nested = Object::new();
            for (key, value) in record {
                if columns.contains(&key) || !keys.contains(&key) {
                    continue;
                }
                match self.inline(key, value) {
                    Some(text) => line.push(format!("{}={text}", key_text(key, value))),
                    None => {
                        nested.insert(key.clone(), value.clone());
                    }
                }
            }
            push_line(out, depth, &line.join(" "));
            if !nested.is_empty() {
                self.block(out, depth + 1, &Value::Object(nested));
            }
        }
    }

    /// The ref of an element id, or the id itself outside a session.
    fn short(&self, id: &str) -> String {
        let Some(session) = self.session else {
            return id.to_owned();
        };
        let mut guard = refs();
        let entry = guard.entry(session.to_owned()).or_default();
        let position = *entry.index.entry(id.to_owned()).or_insert_with(|| {
            entry.ids.push(id.to_owned());
            entry.ids.len()
        });
        format!("{}{position}", ref_prefix())
    }

    /// Replaces the element ids inside a sentence by refs.
    fn with_refs(&self, text: &str) -> String {
        text.split_inclusive(char::is_whitespace)
            .map(|piece| {
                let id = piece.trim_end().trim_end_matches([',', ';', ')', '.']);
                if is_element_id(id) {
                    format!("{}{}", self.short(id), &piece[id.len()..])
                } else {
                    piece.to_owned()
                }
            })
            .collect()
    }

    // -- failures -----------------------------------------------------------

    fn error(&self, error: &ErrorData) -> String {
        let empty = Object::new();
        let data = error
            .data
            .as_ref()
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        self.failure(&error.message, data)
    }

    fn failure(&self, message: &str, data: &Object) -> String {
        let mut out = match text(data, "code") {
            Some(code) if !message.contains(code) => format!("{code}: "),
            _ => String::new(),
        };
        out.push_str(&self.with_refs(message));
        // The message already lists the accepted fields.
        let rest = self.rest(
            data,
            &[
                "accepted_fields",
                "code",
                "extra_payloads",
                "hint_kind",
                "did_you_mean",
                "matching_payload_present",
                "message",
                "tool",
                "unknown_field",
            ],
        );
        // A message about an unknown field already says which ones exist.
        let explained = message.contains("accepted fields are") || message.contains("did you mean");
        for line in rest.lines() {
            if !message.contains(line.trim()) && !(explained && line.starts_with("remediation=")) {
                out.push('\n');
                out.push_str(line);
            }
        }
        out
    }

    // -- windows and elements -------------------------------------------------

    fn observe(&self, value: &Value) -> Option<String> {
        let fields = value.as_object()?;
        let window = fields.get("foreground")?.as_object()?;
        let mut out = String::new();
        if number(window, "hwnd") != Some(0) {
            let _ = write!(
                out,
                "{} {} hwnd={} pid={}",
                text(window, "process_name").unwrap_or("?"),
                quoted_always(text(window, "window_title").unwrap_or_default()),
                number(window, "hwnd").unwrap_or_default(),
                number(window, "pid").unwrap_or_default(),
            );
            if let Some(bounds) = window.get("window_bounds").and_then(Value::as_object) {
                let _ = write!(out, " at {}", geometry(bounds).unwrap_or_default());
            }
            if flag(window, "is_fullscreen") {
                out.push_str(" fullscreen");
            }
            out.push('\n');
        }
        let elements = array(fields, "elements");
        self.elements(&mut out, elements, "parent");
        let empty = Object::new();
        let diagnostics = fields
            .get("diagnostics")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        if let Some(page) = diagnostics.get("elements_page").and_then(Value::as_object) {
            let offset = number(page, "offset").unwrap_or(0);
            let total = number(page, "total").unwrap_or(0);
            let shown = i64::try_from(elements.len()).unwrap_or(i64::MAX);
            if offset + shown < total {
                let _ = writeln!(
                    out,
                    "{} of {total} elements; next: element_offset={}",
                    elements.len(),
                    offset + shown
                );
            }
        }
        // The focused element is marked in the list, unless it lies outside it.
        if let Some(focused) = fields.get("focused").filter(|value| !value.is_null()) {
            let id = focused.get("element_id");
            if !elements.iter().any(|node| node.get("element_id") == id) {
                out.push_str("focused: ");
                self.elements(&mut out, std::slice::from_ref(focused), "parent");
            }
        }
        // Files, clipboard and sound are read without looking at any window.
        if number(window, "hwnd") != Some(0) {
            out.push_str(&observe_warnings(diagnostics));
        }
        let silent = fields
            .get("audio")
            .and_then(Value::as_object)
            .is_none_or(|audio| {
                array(audio, "recent_events").is_empty() && !flag(audio, "vad_speech_recent")
            });
        let mut told = vec![
            "at",
            "diagnostics",
            "elements",
            "focused",
            "foreground",
            "mode",
            "seq",
        ];
        if silent {
            told.push("audio");
        }
        if fields
            .get("hud")
            .and_then(|hud| hud.get("by_name"))
            .and_then(Value::as_object)
            .is_none_or(Map::is_empty)
        {
            told.push("hud");
        }
        out.push_str(&self.rest(fields, &told));
        Some(out.trim_end().to_owned())
    }

    /// An element tree, one line per element, indented by depth. Elements without a name,
    /// value or use of their own say nothing and are left out; their children stay.
    fn elements(&self, out: &mut String, nodes: &[Value], parent_key: &str) {
        let nodes = nodes
            .iter()
            .filter_map(Value::as_object)
            .collect::<Vec<_>>();
        let mut depth_of = HashMap::<&str, usize>::new();
        for node in nodes {
            let id = text(node, "element_id").unwrap_or_default();
            let depth = text(node, parent_key)
                .and_then(|parent| depth_of.get(parent))
                .copied()
                .unwrap_or(0);
            if says_nothing(node) {
                depth_of.insert(id, depth);
                continue;
            }
            depth_of.insert(id, depth + 1);
            push_line(out, depth, &self.element(node));
        }
    }

    fn element(&self, node: &Object) -> String {
        let role = text(node, "role").unwrap_or("element");
        let name = text(node, "name").unwrap_or_default();
        let mut line = self.short(text(node, "element_id").unwrap_or_default());
        let _ = write!(line, " {role}");
        if !name.is_empty() {
            let _ = write!(line, " {}", quoted_always(name));
        }
        if let Some(hint) = text(node, "hint").filter(|hint| !hint.is_empty()) {
            let _ = write!(line, " ({hint})");
        }
        if let Some(value) = text(node, "value").filter(|value| !value.is_empty() && *value != name)
        {
            let _ = write!(line, " ={}", quoted_always(value));
        }
        if let Some(id) = text(node, "automation_id").filter(|id| !id.is_empty() && *id != name) {
            let _ = write!(line, " #{id}");
        }
        if let Some(place) = node
            .get("bbox")
            .and_then(Value::as_object)
            .and_then(geometry)
        {
            let _ = write!(line, " {place}");
        }
        if node.get("enabled") == Some(&Value::Bool(false)) {
            line.push_str(" disabled");
        }
        if flag(node, "focused") {
            line.push_str(" focused");
        }
        for use_name in uses(node) {
            let _ = write!(line, " {use_name}");
        }
        for key in ["checked", "expanded", "selected", "level", "url"] {
            if let Some(value) = node.get(key).filter(|value| !value.is_null()) {
                let shown = self.inline(key, value).unwrap_or_default();
                let _ = write!(line, " {key}={shown}");
            }
        }
        line
    }

    fn found(&self, value: &Value) -> Option<String> {
        let fields = value.as_object()?;
        let results = array(fields, "results");
        let mut out = String::new();
        if results.is_empty() {
            out.push_str("nothing found\n");
        }
        for result in results.iter().filter_map(Value::as_object) {
            let mut line = if text(result, "kind") == Some("element") {
                self.element(result)
            } else {
                self.rest(result, &["score"]).replace('\n', " ")
            };
            if result
                .get("score")
                .and_then(Value::as_f64)
                .is_some_and(|score| score < 1.0)
            {
                line.push_str(" (partial match)");
            }
            push_line(&mut out, 0, &line);
        }
        out.push_str(&self.rest(fields, &["results"]));
        Some(out.trim_end().to_owned())
    }

    fn windows(&self, value: &Value) -> Option<String> {
        let fields = value.get("windows")?.as_object()?;
        let mut out = "(hwnd process title)\n".to_owned();
        for window in array(fields, "windows").iter().filter_map(Value::as_object) {
            let mut line = format!(
                "{} {} {}",
                number(window, "hwnd").unwrap_or_default(),
                text(window, "process_name").unwrap_or("?"),
                quoted_always(text(window, "window_title").unwrap_or_default())
            );
            for (key, word) in [
                ("is_foreground", " in front"),
                ("is_minimized", " minimized"),
                ("is_fullscreen", " fullscreen"),
            ] {
                if flag(window, key) {
                    line.push_str(word);
                }
            }
            if !flag(window, "is_minimized")
                && let Some(bounds) = window.get("window_bounds").and_then(Value::as_object)
            {
                let _ = write!(line, " {}", geometry(bounds).unwrap_or_default());
            }
            let rest = self.rest(
                window,
                &[
                    "dpi_scale",
                    "hwnd",
                    "is_chromium",
                    "is_foreground",
                    "is_fullscreen",
                    "is_minimized",
                    "monitor_index",
                    "pid",
                    "process_name",
                    "target",
                    "window_bounds",
                    "window_title",
                ],
            );
            if !rest.is_empty() {
                let _ = write!(line, " {}", rest.replace('\n', " "));
            }
            push_line(&mut out, 0, &line);
        }
        out.push_str(&self.rest(
            fields,
            &["human_os_foreground_hwnd", "window_count", "windows"],
        ));
        Some(out.trim_end().to_owned())
    }

    /// The recognized text in reading order, one line per row of text with the position of
    /// its first word, so that a line can be clicked.
    fn read_text(value: &Value) -> Option<String> {
        let fields = value.as_object()?;
        if flag(fields, "no_text") {
            return Some("no text".to_owned());
        }
        let words = array(fields, "words");
        let place = |word: &Object| -> Option<(f64, f64, f64)> {
            let bounds = word.get("bbox")?.as_object()?;
            Some((
                bounds.get("x")?.as_f64()?,
                bounds.get("y")?.as_f64()?,
                bounds.get("h")?.as_f64()?,
            ))
        };
        let mut lines: Vec<(f64, f64, f64, String)> = Vec::new();
        for word in words.iter().filter_map(Value::as_object) {
            let (x, y, h) = place(word)?;
            let shown = text(word, "text")?;
            match lines.last_mut() {
                Some((_, line_y, line_h, line))
                    if ((y + h / 2.0) - (*line_y + *line_h / 2.0)).abs() < line_h.max(h) * 0.5 =>
                {
                    line.push(' ');
                    line.push_str(shown);
                }
                _ => lines.push((x, y, h, shown.to_owned())),
            }
        }
        if lines.is_empty() {
            return None;
        }
        let mut out = String::new();
        for (x, y, _, line) in lines {
            let _ = writeln!(out, "{x:.0},{y:.0} {line}");
        }
        for key in ["perceived_text_notice", "suspected_injection"] {
            if let Some(warning) = fields.get(key).filter(|value| !is_noise(key, value)) {
                let _ = writeln!(out, "{key}: {warning}");
            }
        }
        Some(out.trim_end().to_owned())
    }

    // -- browser --------------------------------------------------------------

    fn tabs(&self, value: &Value) -> Option<String> {
        let fields = value.as_object()?;
        fields.get("tabs")?;
        let mut out = String::new();
        if let Some(change) = fields.get("mutation").and_then(Value::as_object) {
            if flag(change, "closed") {
                let id = text(change, "closed_cdp_target_id").unwrap_or("tab");
                let _ = writeln!(out, "closed {id}");
            } else if let Some(id) = text(change, "opened_cdp_target_id") {
                let _ = writeln!(out, "opened {id}, now this session's target");
            } else {
                let _ = writeln!(out, "{}", self.rest(change, &["requested_url", "previous"]));
            }
        }
        for tab in array(fields, "tabs").iter().filter_map(Value::as_object) {
            let mut line = text(tab, "cdp_target_id").unwrap_or_default().to_owned();
            for key in ["active", "pinned"] {
                if flag(tab, key) {
                    let _ = write!(line, " {key}");
                }
            }
            if let Some(state) = text(tab, "ready_state").filter(|state| *state != "complete") {
                let _ = write!(line, " {state}");
            }
            if let Some(title) = text(tab, "title").filter(|title| !title.is_empty()) {
                let _ = write!(line, " {}", quoted_always(title));
            }
            if let Some(url) = text(tab, "url") {
                let _ = write!(line, " {}", quoted(url));
            }
            push_line(&mut out, 0, &line);
        }
        let hwnd = number(fields, "window_hwnd").filter(|hwnd| *hwnd != 0);
        if let Some(hwnd) = hwnd {
            let _ = write!(out, "window {hwnd}");
            if let Some(state) = text(fields, "chrome_window_state") {
                let _ = write!(out, " {state}");
            }
            if let Some(more) = number(fields, "tabs_omitted").filter(|more| *more > 0) {
                let _ = write!(out, ", {more} other tabs");
            }
            out.push('\n');
        }
        out.push_str(&self.rest(
            fields,
            &[
                "active_tab_count",
                "chrome_window_focused",
                "chrome_window_state",
                "mutation",
                "tabs",
                "tabs_omitted",
                "target_count",
                "window_hwnd",
            ],
        ));
        Some(out.trim_end().to_owned())
    }

    fn dom(&self, value: &Value) -> Option<String> {
        if let Some(page) = value.get("aria_snapshot").and_then(Value::as_object) {
            let mut out = String::new();
            self.elements(&mut out, array(page, "nodes"), "parent_element_id");
            out.push_str(&self.rest(
                page,
                &[
                    "cdp_target_id",
                    "frame_tree_frame_count",
                    "snapshot",
                    "title",
                    "url",
                    "max_depth",
                    "max_nodes",
                    "node_count",
                    "nodes",
                    "total_ax_nodes",
                    "window_hwnd",
                ],
            ));
            return Some(out.trim_end().to_owned());
        }
        if let Some(found) = value.get("locate").and_then(Value::as_object) {
            let mut out = String::new();
            let elements = array(found, "elements");
            if elements.is_empty() {
                for id in array(found, "element_ids").iter().filter_map(Value::as_str) {
                    push_line(&mut out, 0, &self.short(id));
                }
            }
            for element in elements.iter().filter_map(Value::as_object) {
                let id = self.short(text(element, "element_id").unwrap_or_default());
                push_line(&mut out, 0, &format!("{id} {}", dom_element(element)));
            }
            if number(found, "match_count") == Some(0) {
                out.push_str("nothing matched\n");
            } else if flag(found, "truncated") {
                let total = number(found, "match_count").unwrap_or_default();
                let _ = writeln!(out, "{total} matched in all");
            }
            out.push_str(&self.rest(
                found,
                &[
                    "cdp_target_id",
                    "element_ids",
                    "elements",
                    "engine",
                    "match_count",
                    "query",
                    "title",
                    "truncated",
                    "url",
                    "window_hwnd",
                ],
            ));
            return Some(out.trim_end().to_owned());
        }
        for (part, key) in [("text", "text"), ("content", "html")] {
            if let Some(page) = value.get(part).and_then(Value::as_object)
                && let Some(body) = text(page, key)
            {
                let mut out = format!(
                    "{} {}\n",
                    quoted_always(text(page, "title").unwrap_or_default()),
                    quoted(text(page, "url").unwrap_or_default())
                );
                push_text(&mut out, body);
                out.push_str(&self.rest(
                    page,
                    &[
                        "cdp_target_id",
                        "html_len",
                        "max_bytes",
                        "offset",
                        "returned",
                        "text_len",
                        "title",
                        "url",
                        "window_hwnd",
                        key,
                    ],
                ));
                let end = number(page, "offset")
                    .zip(number(page, "returned"))
                    .map(|(offset, returned)| offset + returned);
                if let (Some(end), Some(length)) = (end, number(page, "text_len"))
                    && end < length
                {
                    let _ = write!(out, "\n{end} of {length} characters; next: offset={end}");
                }
                return Some(out.trim_end().to_owned());
            }
        }
        None
    }

    /// Where the picture is and which part of the page it shows.
    fn page_picture(value: &Value) -> Option<String> {
        let shot = value.get("screenshot")?.as_object()?;
        let size = |width: &str, height: &str| {
            let read = |key: &str| shot.get(key).and_then(Value::as_f64).unwrap_or_default();
            format!("{:.0}x{:.0}", read(width), read(height))
        };
        let mut out = format!(
            "saved {} {} px",
            text(shot, "path")?,
            size("width", "height")
        );
        if let Some(region) = shot
            .get("page_region")
            .and_then(Value::as_object)
            .and_then(geometry)
        {
            let _ = write!(
                out,
                "; shows {region} of the page's {}",
                size("scroll_width_css", "scroll_height_css")
            );
        }
        let _ = write!(
            out,
            "\n{} {}",
            quoted_always(text(shot, "title").unwrap_or_default()),
            quoted(text(shot, "url").unwrap_or_default())
        );
        if let Some(count) = number(shot, "mask_count").filter(|count| *count > 0) {
            let _ = write!(out, "\n{count} masked areas");
        }
        Some(out)
    }

    /// The value a script returned, exactly.
    fn evaluated(value: &Value) -> Option<String> {
        let run = value.get("evaluate")?.as_object()?;
        Some(match run.get("value") {
            None | Some(Value::Null) => match text(run, "result_type") {
                Some(kind) => format!("no value ({kind})"),
                None => "no value".to_owned(),
            },
            Some(Value::String(text)) => text.clone(),
            Some(value) => value.to_string(),
        })
    }

    /// What the page has stored, one item per line.
    fn stored(&self, value: &Value) -> Option<String> {
        if text(value.as_object()?, "operation") != Some("get") {
            return None;
        }
        let result = value.pointer("/readback/result")?.as_object()?;
        let mut out = String::new();
        for item in array(result, "items").iter().filter_map(Value::as_object) {
            let shown = self
                .inline("value", item.get("value")?)
                .or_else(|| item.get("value").and_then(Value::as_str).map(quoted_always));
            let name = quoted(text(item, "name").unwrap_or_default());
            let _ = writeln!(out, "{name} = {}", shown.unwrap_or_default());
        }
        if out.is_empty() {
            out.push_str("nothing stored");
        }
        Some(out.trim_end().to_owned())
    }

    fn navigated(value: &Value) -> Option<String> {
        let page = value.get("navigation")?.as_object()?;
        let mut out = text(page, "action").unwrap_or("navigate").to_owned();
        if let Some(state) = text(page, "ready_state") {
            let _ = write!(out, " {state}");
        }
        let _ = write!(
            out,
            " {} {}",
            quoted_always(text(page, "after_title").unwrap_or_default()),
            quoted(text(page, "after_url").unwrap_or_default())
        );
        Some(out)
    }

    fn act(&self, value: &Value) -> Option<String> {
        let action = value.get("action")?.as_object()?;
        let verb = text(action, "verb").unwrap_or("action");
        let result = action.get("result")?.as_object()?;
        if !flag(action, "ok") {
            let empty = Object::new();
            // An action made of several steps carries the reason in the step that failed.
            let error = result
                .get("error")
                .or_else(|| {
                    array(result, "steps")
                        .iter()
                        .find_map(|step| step.pointer("/result/error"))
                })
                .and_then(Value::as_object);
            let data = error
                .and_then(|error| error.get("data"))
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let message = error
                .and_then(|error| text(error, "message"))
                .unwrap_or("no reason given");
            // Not a failure: programs often react without any visible change.
            if text(data, "code") == Some("ACTION_NO_OBSERVED_DELTA") {
                return Some(format!(
                    "{verb} sent, but nothing visible changed, so its effect is not confirmed. It was not repeated; check the result before sending it again"
                ));
            }
            if text(data, "reason") == Some("background_action_changed_foreground") {
                let back = result
                    .get("error")
                    .and_then(|error| error.pointer("/data/foreground_restore/status"))
                    .and_then(Value::as_str)
                    == Some("restored");
                return Some(format!(
                    "{verb} was sent once, but the program then came to the front{}. Do not send it again; check the result",
                    if back { " and was put back" } else { "" }
                ));
            }
            if text(data, "code") == Some("ACTION_FOREGROUND_LOST") {
                return Some(format!(
                    "{verb} FAILED: its window is not in front, and real keys or clicks would have gone to the window that is. Pass element_id (from observe or find) to work on it in the background\n{}",
                    self.failure(message, data)
                ));
            }
            let sent = match text(action, "delivery_state") {
                Some("refused_before_delivery") => "not sent",
                Some(state) => state,
                None => "delivery unknown",
            };
            let mut out = format!("{verb} FAILED ({sent}): {}", self.failure(message, data));
            let rest = self.rest(result, &["error"]);
            if !rest.is_empty() {
                let _ = write!(out, "\n{rest}");
            }
            return Some(out);
        }
        let mut out = format!("{verb} ok");
        if let Some(state) =
            text(action, "delivery_state").filter(|state| !state.ends_with("verified"))
        {
            let _ = write!(out, " ({state})");
        }
        let element = |key: &str| result.get(key).and_then(Value::as_object);
        let (before, after) = (element("before_element"), element("after_element"));
        if let Some(element) = before.or(after) {
            let _ = write!(out, " {}", dom_element(element));
        }
        if let (Some(before), Some(after)) = (before, after) {
            for (key, now) in after {
                let was = before.get(key).unwrap_or(&Value::Null);
                if was != now && key != "text" && !(was.is_null() && now.is_null()) {
                    let show = |value: &Value| self.inline(key, value).unwrap_or_default();
                    let _ = write!(out, "\n{key} {} -> {}", show(was), show(now));
                }
            }
        }
        if let (Some(before), Some(after)) = (element("before_page"), element("after_page")) {
            for key in ["url", "title"] {
                if before.get(key) != after.get(key) {
                    let _ = write!(out, "\n{key} -> {}", text(after, key).unwrap_or_default());
                }
            }
            if let Some(state) = text(after, "ready_state").filter(|state| *state != "complete") {
                let _ = write!(out, "\npage is {state}");
            }
        }
        let address = |key: &str| {
            element(key)
                .and_then(|page| text(page, "url"))
                .map(|url| url.split('#').next().unwrap_or_default())
        };
        let opened = address("before_page") != address("after_page");
        out.push_str(&page_change(
            element("before_page_text"),
            element("after_page_text"),
            opened,
        ));
        let check = element("postcondition");
        match check.and_then(|check| check.get("observed_delta")?.as_bool()) {
            Some(true) => out.push_str("\nthe window changed"),
            Some(false) => out.push_str("\nno visible change"),
            None => {
                if let Some(detail) = check.and_then(|check| text(check, "detail")) {
                    let _ = write!(out, "\n{detail}");
                }
            }
        }
        let rest = self.rest(
            result,
            &[
                "postcondition",
                "action",
                "after_element",
                "after_page",
                "after_page_text",
                "auto_wait",
                "auto_wait_readback",
                "auto_wait_poll_count",
                "before_element",
                "before_page",
                "before_page_text",
                "dispatched_events",
                "elapsed_ms",
                "element_id",
                "frame_id",
                "frame_result_count",
                "frame_results",
                "matched_count",
                "method",
                "ok",
                "resolved_by",
                "tab_id",
                "target_id",
                "viewport_point",
            ],
        );
        if !rest.is_empty() {
            let _ = write!(out, "\n{rest}");
        }
        Some(out)
    }

    // -- the rest ---------------------------------------------------------------

    /// A background job: how it stands and where its output is.
    fn job(&self, value: &Value) -> Option<String> {
        let part = ["start", "status", "cancel"]
            .iter()
            .find_map(|key| value.get(key))?
            .as_object()?;
        let mut told = part.clone();
        if let Some(job) = part.get("job").and_then(Value::as_object) {
            let mut job = job.clone();
            for key in [
                "args",
                "command",
                "effective_working_dir",
                "local_process_identity",
                "matched_pattern",
                "remote_process_scope",
                "schema_version",
                "session_dir",
                "session_env_keys",
                "status_path",
                "working_dir",
            ] {
                job.remove(key);
            }
            told.insert("job".to_owned(), Value::Object(job));
        }
        Some(self.any(&Value::Object(told)))
    }

    fn shell(&self, value: &Value) -> Option<String> {
        let mut out = self.shell_outcome(value)?;
        if let Some(changes) = value.get("file_changes").and_then(Value::as_object) {
            out.push_str(&file_changes(changes));
        } else if value.get("file_changes_pending").is_some() {
            out.push_str("\nchanged files are still being listed; ask for the status again");
        }
        Some(out)
    }

    fn shell_outcome(&self, value: &Value) -> Option<String> {
        let Some(run) = value.get("run").and_then(Value::as_object) else {
            return self.job(value);
        };
        let mut out = if flag(run, "timed_out") {
            "timed out".to_owned()
        } else {
            match number(run, "exit_code") {
                Some(code) => format!("exit {code}"),
                None => "no exit code".to_owned(),
            }
        };
        let _ = write!(
            out,
            " in {} ms",
            number(run, "duration_ms").unwrap_or_default()
        );
        for (key, label) in [("stdout", ""), ("stderr", "stderr:\n")] {
            let printed = text(run, key).unwrap_or_default().replace("\r\n", "\n");
            if !printed.trim().is_empty() {
                let _ = write!(out, "\n{label}{}", printed.trim_end());
            }
        }
        let mut told = vec![
            "duration_ms",
            "effective_execution_mode",
            "exit_code",
            "requested_execution_mode",
            "stderr",
            "stdout",
            "timed_out",
        ];
        // The session's own scratch folder is where a command runs unless told otherwise.
        if text(run, "effective_working_dir").is_some_and(|dir| dir.contains("shell-sessions")) {
            told.push("effective_working_dir");
        }
        let rest = self.rest(run, &told);
        if !rest.is_empty() {
            let _ = write!(out, "\n{rest}");
        }
        Some(out)
    }

    fn health(&self, value: &Value) -> Option<String> {
        let fields = value.as_object()?;
        let subsystems = fields.get("subsystems")?.as_object()?;
        // With detail requested the prose fields are filled in; show everything then.
        if subsystems.values().any(|part| {
            part.get("status").and_then(Value::as_str) == Some("ok")
                && part
                    .get("detail")
                    .and_then(Value::as_str)
                    .is_some_and(|detail| !detail.is_empty())
        }) {
            return None;
        }
        let mut out = format!(
            "{} pid={} {} tools",
            if flag(fields, "ok") { "ok" } else { "NOT OK" },
            number(fields, "pid").unwrap_or_default(),
            number(fields, "tool_count").unwrap_or_default()
        );
        let good = |part: &Value| part.get("status").and_then(Value::as_str) == Some("ok");
        let working = subsystems
            .iter()
            .filter(|(_, part)| good(part))
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        let _ = write!(out, "\nok: {}", working.join(", "));
        for (name, part) in subsystems.iter().filter(|(_, part)| !good(part)) {
            let _ = write!(out, "\n{name}: {}", self.any(part).replace('\n', " "));
        }
        let rest = self.rest(
            fields,
            &["ok", "pid", "subsystems", "tool_count", "tool_names"],
        );
        if !rest.is_empty() {
            let _ = write!(out, "\n{rest}");
        }
        Some(out)
    }

    fn steps(&self, value: &Value) -> Option<String> {
        let fields = value.as_object()?;
        let mut out = String::new();
        for step in array(fields, "steps").iter().filter_map(Value::as_object) {
            let tool = text(step, "tool").unwrap_or("?");
            let status = text(step, "status").unwrap_or("?");
            let _ = write!(
                out,
                "[{}] {tool} {status}",
                number(step, "index").unwrap_or_default()
            );
            if let Some(ms) = number(step, "elapsed_ms") {
                let _ = write!(out, " {ms} ms");
            }
            out.push('\n');
            let shown = step
                .get("result")
                .filter(|result| !result.is_null())
                .map(|result| self.tool(tool, result));
            if let Some(shown) = &shown {
                let _ = writeln!(out, "{shown}");
            }
            if let Some(error) = step.get("error").and_then(Value::as_object) {
                let message = text(error, "message").unwrap_or_default();
                let reason = message
                    .split_once(": ")
                    .map_or(message, |(_, reason)| reason);
                let told = shown.is_some_and(|shown| shown.contains(&self.with_refs(reason)));
                if !told {
                    let empty = Object::new();
                    let data = error
                        .get("data")
                        .and_then(Value::as_object)
                        .unwrap_or(&empty);
                    let _ = writeln!(out, "{}", self.failure(message, data));
                }
            }
            if flag(step, "true_before") {
                out.push_str("PROVES NOTHING: this was already true before the step above ran\n");
            }
            if let Some(settle) = step.get("settle").filter(|settle| !settle.is_null()) {
                let _ = writeln!(out, "{}", self.settle(settle));
            }
        }
        Some(out.trim_end().to_owned())
    }

    fn settle(&self, value: &Value) -> String {
        let empty = Object::new();
        let fields = value.as_object().unwrap_or(&empty);
        let ms = number(fields, "elapsed_ms").unwrap_or_default();
        let mut out = if flag(fields, "settled") {
            format!("settled after {ms} ms")
        } else {
            format!("STILL CHANGING after {ms} ms")
        };
        if !flag(fields, "changed") {
            out.push_str(", nothing changed");
        }
        if fields.contains_key("url_before") {
            if let Some(url) = text(fields, "url") {
                let title = quoted_always(text(fields, "title").unwrap_or_default());
                let _ = write!(out, "\nnow at {title} {}", quoted(url));
            }
            let lines = array(fields, "added")
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>();
            out.push_str(&new_page(&lines));
        }
        for (key, mark) in [("removed", '-'), ("added", '+')] {
            if fields.contains_key("url_before") {
                break;
            }
            for line in array(fields, key).iter().filter_map(Value::as_str) {
                let _ = write!(out, "\n{mark} {line}");
            }
            let shown = i64::try_from(array(fields, key).len()).unwrap_or(i64::MAX);
            let total = number(fields, &format!("{key}_total")).unwrap_or(shown);
            if total > shown {
                let _ = write!(out, "\n{mark} {} more", total - shown);
            }
        }
        if flag(fields, "partial") {
            out.push_str("\n(only the first part of a long page was compared)");
        }
        let rest = self.rest(
            fields,
            &[
                "added",
                "added_total",
                "changed",
                "compared_with",
                "elapsed_ms",
                "partial",
                "quiet_ms",
                "reads",
                "removed",
                "removed_total",
                "settled",
                "timed_out",
                "title",
                "url",
                "url_before",
                if fields.contains_key("url_before") {
                    "title_before"
                } else {
                    ""
                },
            ],
        );
        if !rest.is_empty() {
            let _ = write!(out, "\n{rest}");
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Small readers and writers

fn text<'a>(fields: &'a Object, key: &str) -> Option<&'a str> {
    fields.get(key)?.as_str()
}

fn number(fields: &Object, key: &str) -> Option<i64> {
    fields.get(key)?.as_i64()
}

fn flag(fields: &Object, key: &str) -> bool {
    fields.get(key) == Some(&Value::Bool(true))
}

fn array<'a>(fields: &'a Object, key: &str) -> &'a [Value] {
    fields
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Page tools work on the session's own tab, so naming it again says nothing.
fn without_own_tab(value: &Value) -> Value {
    match value {
        Value::Object(fields) => fields
            .iter()
            .filter(|(key, _)| {
                !matches!(key.as_str(), "cdp_target_id" | "target_id" | "window_hwnd")
            })
            .map(|(key, value)| (key.clone(), without_own_tab(value)))
            .collect::<Object>()
            .into(),
        other => other.clone(),
    }
}

/// A field that another field of the same record already says.
fn repeats_sibling(key: &str, fields: &Object) -> bool {
    let equals = |other: &str| {
        fields
            .get(other)
            .is_some_and(|value| Some(value) == fields.get(key))
    };
    match key {
        "tab_id" => fields.contains_key("cdp_target_id") || fields.contains_key("target_id"),
        "name" => text(fields, "exe").is_some_and(|exe| {
            text(fields, "name").is_some_and(|name| exe.ends_with(&format!("\\{name}")))
        }),
        "native_width" => equals("width"),
        "native_height" => equals("height"),
        "requested_len" | "independent_readback_len" => equals("after_len"),
        _ => false,
    }
}

fn push_line(out: &mut String, depth: usize, line: &str) {
    for _ in 0..depth {
        out.push(' ');
    }
    out.push_str(line);
    out.push('\n');
}

fn push_text(out: &mut String, text: &str) {
    out.push_str(text.replace("\r\n", "\n").trim_end());
    out.push('\n');
}

fn quoted_always(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn quoted(text: &str) -> String {
    // A `data:` address contains the whole document; its start is enough to know it.
    if text.starts_with("data:") && text.len() > 200 {
        let start = text.chars().take(80).collect::<String>();
        return format!("{start}... ({} characters)", text.len());
    }
    if text.is_empty() || text.contains(char::is_whitespace) || text.contains('=') {
        quoted_always(text)
    } else {
        text.to_owned()
    }
}

/// Unix times are shown as local times, under a name without the unit.
fn key_text<'a>(key: &'a str, value: &Value) -> &'a str {
    if value.is_number() {
        key.strip_suffix("_unix_ms").unwrap_or(key)
    } else {
        key
    }
}

fn number_text(key: &str, number: &serde_json::Number) -> String {
    if let Some(whole) = number.as_i64() {
        let ms = if whole == 0 {
            None
        } else if key.ends_with("_unix_ms") {
            Some(whole)
        } else if key == "ts_ns" {
            Some(whole / 1_000_000)
        } else {
            None
        };
        if let Some(time) = ms.and_then(chrono::DateTime::from_timestamp_millis) {
            return time
                .with_timezone(&chrono::Local)
                .format("%m-%dT%H:%M:%S")
                .to_string();
        }
        return whole.to_string();
    }
    match number.as_f64() {
        Some(value) if value.fract() == 0.0 && value.abs() < 1e15 => format!("{value:.0}"),
        Some(value) if value.abs() >= 0.01 => {
            let shown = format!("{value:.2}");
            shown.trim_end_matches('0').trim_end_matches('.').to_owned()
        }
        _ => number.to_string(),
    }
}

/// `x,y`, `wxh`, or `x,y wxh`.
fn geometry(fields: &Object) -> Option<String> {
    let read = |short: &str, long: &str| {
        let value = fields.get(short).or_else(|| fields.get(long))?;
        value.as_f64().map(|value| format!("{value:.0}"))
    };
    let point = read("x", "x").zip(read("y", "y"));
    let size = read("w", "width").zip(read("h", "height"));
    match (point, size, fields.len()) {
        (Some((x, y)), Some((w, h)), 4) => Some(format!("{x},{y} {w}x{h}")),
        (Some((x, y)), None, 2) => Some(format!("{x},{y}")),
        (None, Some((w, h)), 2) => Some(format!("{w}x{h}")),
        _ => None,
    }
}

/// A session target: `chrome-tab:5 in window 7`, or `window 7`.
fn target_text(fields: &Object) -> Option<String> {
    let hwnd = number(fields, "window_hwnd")?;
    match text(fields, "kind")? {
        "cdp" => Some(format!(
            "{} in window {hwnd}",
            text(fields, "cdp_target_id")?
        )),
        "window" => Some(format!("window {hwnd}")),
        _ => None,
    }
}

/// What can be done with an element, unless its role already says so.
fn uses(node: &Object) -> Vec<&'static str> {
    const PRESSABLE: &[&str] = &[
        "button",
        "check box",
        "checkbox",
        "hyperlink",
        "link",
        "list item",
        "menu item",
        "menuitem",
        "radio button",
        "split button",
        "tab",
        "tab item",
        "tree item",
    ];
    let role = text(node, "role").unwrap_or_default();
    array(node, "patterns")
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|pattern| match pattern {
            "invoke" if !PRESSABLE.contains(&role) => Some("click"),
            "toggle" if !role.starts_with("check") => Some("toggle"),
            "value" => Some("set"),
            "expand_collapse" => Some("expand"),
            "selection_item" if !PRESSABLE.contains(&role) => Some("select"),
            "scroll" => Some("scroll"),
            "range_value" => Some("range"),
            _ => None,
        })
        .collect()
}

fn says_nothing(node: &Object) -> bool {
    let empty = |key: &str| text(node, key).is_none_or(|value| value.trim().is_empty());
    empty("name")
        && empty("value")
        && empty("automation_id")
        && !flag(node, "focused")
        && uses(node).is_empty()
        && !matches!(
            text(node, "role").unwrap_or_default(),
            "button"
                | "check box"
                | "checkbox"
                | "combo box"
                | "combobox"
                | "edit"
                | "image"
                | "link"
                | "radio"
                | "radio button"
                | "searchbox"
                | "slider"
                | "switch"
                | "tab"
                | "textbox"
        )
}

/// `textbox "Email" #mail name=email`: a page element as its own page describes it.
fn dom_element(element: &Object) -> String {
    let role = text(element, "role").filter(|role| !role.is_empty());
    let tag = text(element, "tag_name").unwrap_or("element");
    let mut out = role.unwrap_or(tag).to_owned();
    let name = ["accessible_name", "text"]
        .iter()
        .find_map(|key| text(element, key).filter(|name| !name.is_empty()));
    if let Some(name) = name {
        let _ = write!(out, " {}", quoted_always(name));
    }
    if let Some(id) = text(element, "id").filter(|id| !id.is_empty()) {
        let _ = write!(out, " #{id}");
    }
    if let Some(name) = text(element, "name_attr").filter(|name| !name.is_empty()) {
        let _ = write!(out, " name={name}");
    }
    if let Some(kind) = text(element, "type_attr")
        .filter(|kind| !matches!(*kind, "" | "text" | "button" | "checkbox" | "radio"))
    {
        let _ = write!(out, " type={kind}");
    }
    if let Some(link) = text(element, "href").filter(|link| !link.is_empty()) {
        let _ = write!(out, " -> {link}");
    }
    if let Some(value) =
        text(element, "value").filter(|value| !value.is_empty() && Some(*value) != name)
    {
        let _ = write!(out, " ={}", quoted_always(value));
    } else if let Some(length) = number(element, "value_len").filter(|length| *length > 0) {
        let _ = write!(out, " holds {length} characters");
    }
    for (key, shown, word) in [
        ("checked", true, "checked"),
        ("visible", false, "hidden"),
        ("enabled", false, "disabled"),
    ] {
        if element.get(key) == Some(&Value::Bool(shown)) {
            let _ = write!(out, " {word}");
        }
    }
    if let Some(place) = element
        .get("bbox")
        .and_then(Value::as_object)
        .and_then(geometry)
    {
        let _ = write!(out, " {place}");
    }
    out
}

/// The lines an action added to and removed from the page.
fn page_change(before: Option<&Object>, after: Option<&Object>, opened: bool) -> String {
    let (Some(before), Some(after)) = (before, after) else {
        return String::new();
    };
    let (Some(was), Some(now)) = (text(before, "text"), text(after, "text")) else {
        return String::new();
    };
    let cut = |fields: &Object| {
        flag(fields, "text_truncated")
            || number(fields, "text_len")
                .zip(number(fields, "max_chars"))
                .is_some_and(|(length, limit)| length > limit)
    };
    let cut = cut(before) || cut(after);
    let lines = |text: &str| {
        let mut lines = text
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        if cut {
            // The last line stops wherever the text was cut.
            lines.pop();
        }
        lines
    };
    let (was_lines, now_lines) = (lines(was), lines(now));
    if opened {
        return new_page(&now_lines);
    }
    let missing = |from: &[String], other: &[String]| {
        let mut count = HashMap::<&str, usize>::new();
        for line in other {
            *count.entry(line).or_default() += 1;
        }
        from.iter()
            .filter(|line| match count.get_mut(line.as_str()) {
                Some(left) if *left > 0 => {
                    *left -= 1;
                    false
                }
                _ => true,
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut out = String::new();
    let removed = missing(&was_lines, &now_lines);
    let added = missing(&now_lines, &was_lines);
    if removed.is_empty() && added.is_empty() {
        out.push_str("\npage text unchanged");
    }
    for (mark, lines) in [('-', removed), ('+', added)] {
        for line in lines {
            let _ = write!(out, "\n{mark} {line}");
        }
    }
    if cut {
        out.push_str("\n(only the start of this long page was compared)");
    }
    out
}

/// A page that replaced another one. That the old text is gone goes without saying; a
/// short page is shown, a long one is for the agent to read as it needs.
fn new_page(lines: &[String]) -> String {
    if lines.len() > 40 {
        return format!(
            "\nnew page with {} lines of text; read it with browser_dom",
            lines.len()
        );
    }
    let mut out = "\nnew page:".to_owned();
    for line in lines {
        let _ = write!(out, "\n{line}");
    }
    out
}

/// Why an observation may be incomplete. Silent when everything worked.
fn observe_warnings(diagnostics: &Object) -> String {
    let mut out = String::new();
    if let Some(status) = diagnostics
        .get("a11y_status")
        .filter(|status| status.as_str() != Some("healthy"))
    {
        let _ = writeln!(out, "window reading: {}", status_text(status));
    }
    for key in ["capture_status", "detection_status", "audio_status"] {
        if let Some(status) = diagnostics.get(key).filter(|status| status.is_object()) {
            let _ = writeln!(out, "{key}: {}", status_text(status));
        }
    }
    if flag(diagnostics, "entities_truncated") {
        out.push_str("more entities than shown\n");
    }
    if let Some(cdp) = diagnostics.get("cdp").and_then(Value::as_object)
        && text(cdp, "status").is_some_and(|status| status != "ok")
        && text(cdp, "reason_code").is_some()
    {
        out.push_str("page content is not included: open the page with browser_tabs and read it with browser_dom\n");
    }
    out
}

fn status_text(status: &Value) -> String {
    match status {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Changed files, one per line: + added, ~ edited, - deleted.
fn file_changes(changes: &Object) -> String {
    let lines = |key| array(changes, key).iter().filter_map(Value::as_str);
    let outside = lines("outside").collect::<std::collections::HashSet<_>>();
    let mut out = String::new();
    for (key, mark) in [("added", '+'), ("edited", '~'), ("deleted", '-')] {
        for path in lines(key) {
            let note = if outside.contains(path) {
                "  OUTSIDE what the command may change"
            } else {
                ""
            };
            let _ = write!(out, "\n{mark} {path}{note}");
        }
    }
    if out.is_empty() {
        out.push_str("\nno files changed");
    } else {
        out.insert_str(0, "\nfiles changed:");
    }
    for folder in lines("unreadable") {
        let _ = write!(
            out,
            "\ncould not read {folder}, so changes there are unknown"
        );
    }
    out
}
