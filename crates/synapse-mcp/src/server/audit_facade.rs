mod command_query;
mod errors;
mod lifecycle;
mod response;
mod routing;
mod types;
mod util;
mod validation;

const AUDIT_TOOL: &str = "audit";
const AUDIT_SOT: &str =
    "CF_ACTION_LOG + daemon lifecycle JSONL ledgers + profile audit storage rows";
const DEFAULT_LIFECYCLE_LIMIT: usize = 20;
const MAX_LIFECYCLE_LIMIT: usize = 100;
const DEFAULT_MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 512 * 1024;
