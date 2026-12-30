mod errors;
mod policy;
mod response;
mod routing;
mod setup;
mod storage;
mod telemetry;
mod types;
mod validation;

const STORAGE_TOOL: &str = "storage";
const SETUP_TOOL: &str = "setup";
const TELEMETRY_TOOL: &str = "telemetry";
const STORAGE_SOT: &str = "RocksDB CF metadata + exact row readbacks";
const SETUP_SOT: &str = "%APPDATA%\\synapse\\token.txt + active daemon lifecycle run-current file + %LOCALAPPDATA%\\synapse\\db-daemon\\daemon-run-current.json shared installed-daemon readback + repo source checkout/setup script readback + Codex MCP config";
const TELEMETRY_SOT: &str = "CF_TELEMETRY + CF_AGENT_EVENTS + daemon profile/tool counters";
