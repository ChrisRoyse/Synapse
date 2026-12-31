#!/usr/bin/env bash
# =============================================================================
# Synapse on native Linux: build, install, start as a user service, prepare the
# Chrome extension and connect Claude Code and Codex. Run it again to update.
#
#   ./scripts/synapse-linux.sh                 install or update
#   ./scripts/synapse-linux.sh --remove        stop and uninstall (keeps your data)
#
# Options:
#   --bind HOST:PORT   where Synapse listens (default 127.0.0.1:7700)
#   --skip-build       install the binary that is already built
#   --skip-clients     do not touch Claude Code or Codex
#   --skip-service     do not create or start the systemd user service
# =============================================================================
set -euo pipefail

say() { printf '\033[36m[synapse]\033[0m %s\n' "$*"; }
die() { printf '\033[31m[synapse] FATAL:\033[0m %s\n' "$*" >&2; exit 1; }

BIND="127.0.0.1:7700"
BUILD=1 CLIENTS=1 SERVICE=1 REMOVE=0
while [ $# -gt 0 ]; do
  case "$1" in
    --bind) BIND="${2:?--bind needs HOST:PORT}"; shift ;;
    --skip-build) BUILD=0 ;;
    --skip-clients) CLIENTS=0 ;;
    --skip-service) SERVICE=0 ;;
    --remove) REMOVE=1 ;;
    *) die "unknown option $1; see the top of $0" ;;
  esac
  shift
done

[ "$(uname -s)" = Linux ] || die "this script is for Linux; on Windows run scripts/synapse-setup.ps1"
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CONFIG="${XDG_CONFIG_HOME:-$HOME/.config}"
STATE="${XDG_STATE_HOME:-$HOME/.local/state}/synapse"
BIN="$HOME/.local/bin/synapse-mcp"
PROFILES="$STATE/profiles"
TOKEN_FILE="$CONFIG/synapse/token.txt"
EXTENSION="$STATE/chrome-extension/active"
UNIT="$CONFIG/systemd/user/synapse.service"

if [ "$REMOVE" = 1 ]; then
  if [ -f "$UNIT" ]; then
    systemctl --user disable --now synapse.service || die "could not stop synapse.service"
    rm "$UNIT"
    systemctl --user daemon-reload
  fi
  rm -f "$BIN"
  say "Removed the service and $BIN. Your data is still in $STATE and $CONFIG/synapse."
  say "Remove 'Synapse Chrome Bridge' yourself in chrome://extensions."
  exit 0
fi

# --- What this computer needs -------------------------------------------------
for tool in curl python3; do
  command -v "$tool" >/dev/null || die "$tool is missing; install it with your package manager"
done
command -v tesseract >/dev/null \
  || say "Note: read_text needs Tesseract, which is not installed (Debian/Ubuntu: sudo apt install tesseract-ocr)."
[ -x /usr/libexec/at-spi-bus-launcher ] || [ -x /usr/lib/at-spi-bus-launcher ] || [ -x /usr/lib/at-spi2-core/at-spi-bus-launcher ] \
  || say "Note: reading and operating desktop programs needs at-spi2-core, which was not found."
if [ -z "${DISPLAY:-}" ]; then
  say "Note: DISPLAY is not set. Browser, shell and storage tools will work; desktop windows will not."
elif [ -n "${WAYLAND_DISPLAY:-}" ]; then
  say "Note: this is a Wayland session. Synapse sees programs running through XWayland, plus every Chrome tab."
  say "      For all desktop programs and a reliable emergency-stop key, log in to an X11 (Xorg) session."
fi

# --- Build and install --------------------------------------------------------
if [ "$BUILD" = 1 ]; then
  command -v cargo >/dev/null || die "cargo is missing; install Rust from https://rustup.rs"
  say "Building (the first build takes a while)"
  cargo build --release --manifest-path "$REPO/Cargo.toml" -p synapse-mcp --bin synapse-mcp
fi
BUILT="${CARGO_TARGET_DIR:-$REPO/target}/release/synapse-mcp"
[ -x "$BUILT" ] || die "$BUILT does not exist; run without --skip-build"
mkdir -p "$(dirname "$BIN")" "$PROFILES" "$EXTENSION" "$CONFIG/synapse"
# Renaming replaces the file even while the old Synapse is still running from it.
install -m 755 "$BUILT" "$BIN.new" && mv "$BIN.new" "$BIN"
cp -r "$REPO/crates/synapse-profiles/profiles/." "$PROFILES/"

if [ ! -s "$TOKEN_FILE" ]; then
  (umask 077; python3 -c 'import secrets; print(secrets.token_hex(32))' > "$TOKEN_FILE")
fi
chmod 600 "$TOKEN_FILE"
TOKEN="$(tr -d '\r\n' < "$TOKEN_FILE")"

# --- Chrome extension, set up for this computer's token and address -----------
# The token goes through the environment, so it never shows in the process list.
SYNAPSE_TOKEN="$TOKEN" python3 - "$REPO/extensions/synapse-chrome-debugger" "$EXTENSION" "$BIND" <<'P'
import hashlib, os, pathlib, sys
source, target, bind = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), sys.argv[3]
worker = (source / "service_worker.js").read_text(encoding="utf-8")
key = hashlib.sha256(b"synapse.chrome_bridge.register.v1\0" + os.environ["SYNAPSE_TOKEN"].encode()).hexdigest()
for old, new in [
    ('const BRIDGE_REGISTER_TOKEN = "";', f'const BRIDGE_REGISTER_TOKEN = "{key}";'),
    ('const DAEMON_BASE_URL = "http://127.0.0.1:7700";', f'const DAEMON_BASE_URL = "http://{bind}";'),
    ('const DAEMON_WS_BASE_URL = "ws://127.0.0.1:7700";', f'const DAEMON_WS_BASE_URL = "ws://{bind}";'),
]:
    if worker.count(old) != 1:
        sys.exit(f"service_worker.js no longer contains exactly one: {old}")
    worker = worker.replace(old, new)
worker_file = target / "service_worker.js"
worker_file.touch(mode=0o600)
worker_file.write_text(worker, encoding="utf-8", newline="")
manifest = (source / "manifest.json").read_text(encoding="utf-8").replace("127.0.0.1:7700", bind)
(target / "manifest.json").write_text(manifest, encoding="utf-8")
P

# --- Service ------------------------------------------------------------------
if [ "$SERVICE" = 1 ]; then
  command -v systemctl >/dev/null || die "systemd is missing; use --skip-service and start this yourself: $BIN --mode http --bind $BIND --db $STATE/db-daemon --profile-dir $PROFILES"
  # A desktop service must start after the desktop, which provides DISPLAY.
  if [ -n "${DISPLAY:-}" ]; then WHEN=graphical-session.target; else WHEN=default.target; fi
  mkdir -p "$(dirname "$UNIT")"
  cat > "$UNIT" <<U
[Unit]
Description=Synapse: lets AI agents use this computer
After=$WHEN
PartOf=$WHEN

[Service]
# Commands that agents run find the same programs as in this terminal.
Environment="PATH=${PATH//%/%%}"
ExecStart="$BIN" --mode http --bind $BIND --db "$STATE/db-daemon" --profile-dir "$PROFILES"
# Programs that agents opened for the user stay open when Synapse restarts.
KillMode=process
Restart=on-failure
RestartSec=3

[Install]
WantedBy=$WHEN
U
  if [ -n "${DISPLAY:-}" ]; then
    systemctl --user import-environment DISPLAY ${XAUTHORITY:+XAUTHORITY} ${WAYLAND_DISPLAY:+WAYLAND_DISPLAY}
  fi
  systemctl --user daemon-reload
  systemctl --user enable synapse.service
  systemctl --user restart synapse.service
  for _ in $(seq 60); do
    curl -fsS -m 2 "http://$BIND/health" >/dev/null 2>&1 && break
    sleep 0.5
  done
  curl -fsS -m 5 "http://$BIND/health" >/dev/null \
    || die "Synapse did not start; see: journalctl --user -u synapse.service -n 50"
  say "Synapse is running on http://$BIND"
fi

# --- AI clients ---------------------------------------------------------------
if [ "$CLIENTS" = 1 ]; then
  if command -v claude >/dev/null; then
    claude mcp remove synapse -s user >/dev/null 2>&1 || true
    claude mcp add --scope user --transport http synapse "http://$BIND/mcp" --header "Authorization: Bearer $TOKEN" >/dev/null
    say "Connected Claude Code."
  fi
  if command -v codex >/dev/null; then
    codex mcp remove synapse >/dev/null 2>&1 || true
    codex mcp add synapse --url "http://$BIND/mcp" --bearer-token-env-var SYNAPSE_BEARER_TOKEN >/dev/null
    say "Connected Codex. Start it with: SYNAPSE_BEARER_TOKEN=\$(cat $TOKEN_FILE) codex"
  fi
fi

cat <<T

Last step, once per Chrome profile (Chrome does not let programs do this):
  1. Open chrome://extensions and switch on Developer mode.
  2. Click "Load unpacked" and choose: $EXTENSION
After an update, click the reload arrow on the Synapse Chrome Bridge card.

Then restart your AI client and ask it to call the synapse health tool.
T
