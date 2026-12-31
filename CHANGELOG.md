# Changelog

## 0.1.1 — 2026-12-28

- An unbound `browser_tabs` list now returns `window_choices` when there are
  multiple ambiguous background Chromium windows. Repeat the list with the
  desired numeric `window_hwnd`. No target is bound by discovery.
- Chrome Bridge 0.1.2 reads paragraph boundaries in rich-text editors without
  counting visual paragraph spacing. Exact content verification still applies.
- Direct uploads support explicitly addressed hidden file controls. Disabled
  controls and ambiguous selectors are rejected.

## Unreleased

- **Linux support.** Desktop programs (X11 and AT-SPI), Chrome tabs, screenshots, OCR,
  program launch, the emergency-stop key, shell and storage work on Linux. Chrome also
  works on servers without a screen. Install with `scripts/synapse-linux.sh`. The README
  lists what Wayland and Linux in general cannot do.
- `screenshot` works on a Chrome tab, hidden or not, and `region` crops its visible
  part. It used to refuse (#2292).
- `shell` accepts `watch_files`: the reply lists the files the command added, edited and
  deleted, and marks those outside `may_change`. In `steps`, an outside change fails the
  step. Background jobs report with their status.
- `steps` marks a wait whose condition was already true before the step in front of it:
  such a wait proves nothing about that step.
- Action log rows are linked by hashes. `audit operation=verify_log` finds rows that were
  changed, removed or added; with `known_head_hash` it also finds a rebuilt log.
- A click is sent once. One without a visible effect used to be sent up to three times,
  which could submit or pay twice. The reply now says it was sent but not confirmed.
- Clicking a control in a background program on Windows no longer takes the user's focus.
  UI Automation used to focus the control first, for up to 0.7 s (#2299).
- A running reflex no longer keeps a CPU core busy at real-time priority, above mouse and
  keyboard input. Its tick is about 1.5 ms instead of 1 ms.
- `act` verb `scroll` scrolls the given element, or the agent's own window or tab. It
  used to ignore `element_id`, treat 120 as 120 notches and turn the user's real mouse
  wheel. 120 is one notch and positive is down.
- `insert_text` and `append_text` without an element are only typed while the agent's own
  window is in front; the refusal names the background alternative.
- Browser commands no longer lose 250 ms each waiting for a debugging port that Chrome
  does not have open; Windows is asked who owns the port instead. The port must belong
  to that browser, so another program on 9222 is never mistaken for it (#2286).
- Chrome Bridge build: clicks and hovers in hidden tabs no longer wait
  0.4-1 s for Chrome to draw the page (#2291).
- Browser commands are no longer refused as "extension is stale" for a few seconds when
  Chrome happens to be saving its settings file.
- `subscribe` with a `subscription_id` reads the events since the last read. `wait_ms`
  waits for one, `cancel` ends the subscription (#2290).
- Object detection runs for pixel-only profiles such as games, and elsewhere only when
  `observe` includes `entities` (#2287).
- Quick successful `health` calls are no longer written to the call journal, where a day
  of polling pushed out everything else. Failed or slow ones still are (#2288).
- A database table that has broken up into many tiny files is merged, and setup deletes
  the staging folders of finished runs (#2289).
- Agents see full page addresses and titles, file paths, clipboard text, stored page
  data and form values. They used to be hidden or cut to `https://site/redacted`.
  Password, one-time-code and card fields and login cookie values stay hidden.
- Replies are compact plain text instead of JSON (#2285): everything an agent can act
  on, each fact once, no empty or provenance fields, and no length cap. An action
  reports what it changed on the page instead of the whole page before and after; an
  ambiguous selector names the elements it matched; `browser_dom` `locate` says what
  each match is. Failures arrive as tool results, so agents see the reason and the
  remedy. Clients whose name starts with `synapse-` still get the full JSON.
- Elements appear as short refs such as `bq12`, the same in every tool. A ref works
  wherever an element id does, for one session, until Synapse restarts.
- The tool list no longer carries output schemas, which were 72% of it.
- Actions compare up to 400,000 characters of page text (was 4,096), and settle lists
  every changed line (was 40).
- Agents read desktop windows in parallel (`observe`, `find`, settle, element
  actions). They used to take turns: a slow window delayed everyone. Now each read
  runs on its own thread, one at a time per window, and a frozen window only delays
  the agent that asked for it (#2282).
- An agent can close a tab left by an agent that has ended or been idle for 10
  minutes, whatever kind of agent it was. Your own tabs and tabs of active agents
  are still refused.
- The daemon no longer freezes when the laptop runs on battery. Its scheduled task
  used Windows' default priority, which Windows starves on battery (no answer for
  10-30 s at a time); setup now registers it at normal priority.
- Chrome Bridge 0.1.6: agents no longer switch Chrome's visible tab to click, tap,
  type or drag, and input to different tabs runs in parallel. Key presses
  (`act` verbs `key` and `press`) now work in ordinary Chrome tabs; the page must
  confirm it received them, and Enter submits forms. A click that starts a slow
  page load is reported as delivered instead of failed.
- Settle-waiting keeps a hidden tab running at normal speed while it watches.
  Chrome slows a hidden page's timers to one a second, so a page that was still
  updating could look finished.
- Screenshots of hidden tabs are taken in place and take about 0.2 s. The tab used to
  be moved into an extra window for a moment. When other windows covered Chrome they
  also took 1-4 s or timed out, because the old capture waited for a frame to reach
  the screen.
- A page action in a hidden tab keeps the page drawing from start to finish, so a
  button's own hover or press effect no longer blocks the next click.
- The daemon opts out of Windows' battery slowdown for background programs.
- Chrome Bridge 0.1.5: clicks, hover, taps and drags work in tabs that are not
  being drawn (inactive tab, covered or minimized window). They used to time out
  after 5 s. The extension also stopped reporting tab navigation.
- New tool `steps`: up to 50 tool calls in one request, run in order, stopping at the
  first failure. Any public tool can be a step; every step is checked before the
  first one runs, and permissions, ownership and audit are the same as for a
  standalone call. It replaces the internal `browser_batch`. 26 tools in total.
- New settle-waiting: `target operation=settle`, or `settle` on a step, returns when
  a tab or window has stopped changing and reports what changed. If it never
  settles, the answer says so and names what kept changing. Windows are compared
  by their controls and text, not by pixels.
- Simple calls take about 5 ms in the daemon instead of about 115 ms, and agents
  calling at the same time no longer wait for each other. The tool list is built
  once instead of several times per call; browser commands and `health` share one
  process table instead of rescanning it. The call log is still written before a
  call returns, so a crash loses nothing, but it is forced to disk in the
  background within about 0.3 s: a power cut can lose that much of the log.
  `daemon-tool-last.json` is gone; the log itself is used after a crash.
- Removed the unused scripts `run-daemon-with-secrets.ps1`,
  `local-model-openai-chat.py` and `start-local-model-endpoint.ps1`.
- Removed the agent fleet: `agent`, `task`, `workspace`, `approval`, `escalation`,
  `cost` and `model`, local-model agents, transcripts, notifications and terminal
  capture, plus `--mode local-agent` and `--mode approval-protocol`. The emergency
  stop hotkey still releases input, disables reflexes and drains every browser
  mutation. Sessions no longer get `full_capability` from their client name.
  25 tools remain. Stored rows are left in place.
- Removed activity tracking: the `timeline`, `episode`, `routine` and `assist`
  tools, the activity recorder and its input hook, routine mining, intent
  detection, armed routines, demo recording, and the tray pause control. The
  daemon no longer records window, browser, clipboard or typing activity. Rows
  already on disk stay; `privacy operation=purge` deletes them.
- Removed the `reality`, `verification`, `hygiene` and `replay` tools, the
  `profile` reality-write grant, and `privacy` redaction by hygiene flag. Stored
  rows are left in place. `observe`, `find`, `read_text` and page text still
  flag suspected prompt injection.
- Removed obsolete launcher scripts, their startup-task installer and outdated
  reports.
- Removed the browser dashboard and every `/dashboard/*` route. The tray app now
  uses `/tray/state.json` and `/tray/timeline/{pause,resume}`; it and the daemon
  must be updated together.
- Deploy builds are incremental, and a new checkout reuses compiled dependencies
  instead of rebuilding them.
- Faster startup: the lifecycle ledger is rewritten only when it needs repair,
  and small storage writes are made durable by a synced WAL write instead of
  forcing one SST file and one WAL file each.
- `browser_debugger` emulate accepts `background_render=true`: an inactive tab
  renders and lazy-loads as if visible, without being activated, until reset.
- `browser_dom` gained `text` (rendered text of a page or selector, in pages)
  and `scroll_until_stable` (scrolls the real container until content stops
  growing, with counts and a stop reason).
- `browser_debugger` evaluate accepts `output_path` to write a large result to a
  file with byte count and SHA-256. Bridge results over 2 MB no longer drop the
  extension connection.
- Chrome Bridge 0.1.3 runs commands for different tabs concurrently. A slow
  `browser_debugger` evaluate no longer makes navigation, tab listing or
  evaluates on other tabs time out. Order within one tab is unchanged.
- Time spent queued has its own deadline and error
  (`CHROME_COMMAND_QUEUE_TIMEOUT`, never executed). Execution timeouts name the
  deadline that fired and say when the outcome is unknown.
  `BROWSER_EVALUATE_TIMEOUT` now only means the caller's `timeout_ms` elapsed.
- `browser_tabs` select/activate/new/close return only the affected tab row,
  the counts and `tabs_omitted`. Pass `include_all_tabs=true` for every row.
- The `browser_debugger` schema documents the `evaluate` fields, including the
  5000 ms default and 120000 ms maximum of `timeout_ms`.
- Added the shared-daemon architecture so many agents can use Synapse at once
  against one RocksDB without leaked/duplicate instances: a single `--mode http`
  daemon owns the DB; stdio-only clients connect through a new `--mode connect`
  bridge (auto-spawns the daemon, parent-death watchdog); a single-instance
  guard (`<db>/daemon.lock` + `daemon.pid`) makes a duplicate daemon exit 3;
  storage opens eagerly at startup (fail-fast `STORAGE_LOCK_CONTENDED`/
  `STORAGE_OPEN_FAILED`, exit 4); `/health` reports `pid`; and a new
  `--mode doctor [--kill-stray]` enumerates/classifies synapse-mcp processes and
  cleans matching strays only after identifying the live lock-holder daemon. See
  `docs/shared-daemon.md`. (#661)
- Added the repository agent doctrine: manual FSV must be performed by the
  agent with direct source-of-truth readback; automated tests, scripts,
  benchmarks, GitHub Actions, and CI are supporting evidence only.
- Retired the physical hardware-HID path after the software-only input decision
  in #588. The active documented action backend is now `software`; the legacy
  `hardware` token remains only as a fail-closed compatibility value that
  returns `ACTION_BACKEND_UNAVAILABLE`.

## v0.1.0-m4 - 2026-05-28

M4 adds the hardware-HID profile surface for the configured Windows host, with
manual configured-host FSV remaining the release gate rather than GitHub
Actions/CI.

- Added the three M4 MCP tools: `act_combo`, `act_run_shell`, and
  `act_launch`, bringing the M4 baseline to 33 tools before later
  profile-registry and audit-data work expanded the live surface.
- Wired the hardware HID runtime path: `Backend::Hardware`,
  `synapse-hid-host` serial framing, RP2040 CDC auto-detect through
  `--hardware-hid auto`, IDENTIFY/version checks, reconnect handling, hardware
  release-all, and fail-closed software fallback when no hardware path is
  configured.
- Added `synapse-mcp hid identify` and `synapse-mcp hid flash` plus the bundled
  release firmware asset `scripts/release/firmware/pico-hid-0.1.0-m4.uf2`.
- Added hardware-HID consent state in `%APPDATA%/synapse/agreement.json`,
  including supported-use scopes and the explicit
  `I AUTHORIZE HARDWARE INPUT` acknowledgement.
- Added the M4 HID and safety error families:
  `HID_PORT_NOT_FOUND`, `HID_PORT_OPEN_FAILED`,
  `HID_PROTOCOL_HANDSHAKE_FAILED`, `HID_FIRMWARE_VERSION_MISMATCH`,
  `HID_COMMAND_REJECTED`, `HID_LINK_TIMEOUT`,
  `SAFETY_SHELL_DENIED_BY_POLICY`, and `SAFETY_LAUNCH_DENIED_BY_POLICY`.
- Recorded ADR-0008 through ADR-0012 for Synapse Pico VID/PID, default
  detection model, aim-track EMA smoothing, and hardware action coalescing.
## v0.1.0-m3 - 2026-05-25

M3 adds the reflex, storage, profile, audio, replay, and HTTP/SSE runtime
surface for Synapse, shipping from manual configured-host FSV rather than CI.

- Added the M3 MCP tools: `subscribe`, `subscribe_cancel`,
  `reflex_register`, `reflex_cancel`, `reflex_list`, `reflex_history`,
  `profile_list`, `profile_activate`, `replay_record`, `audio_tail`,
  `audio_transcribe`, `storage_inspect`, `storage_put_probe_rows`,
  `storage_gc_once`, and `storage_pressure_sample`.
- Filled the M3 crates `synapse-reflex`, `synapse-storage`,
  `synapse-profiles`, and `synapse-audio` with the runtime implementations
  used by the daemon.
- Added streamable HTTP transport and manual SSE event routes with bearer-token
  auth plus Origin and Host enforcement.
- Added the M3 error families `REFLEX_RECURSION_LIMIT`, `HTTP_*`,
  `STORAGE_DISK_PRESSURE_LEVEL_1` through `STORAGE_DISK_PRESSURE_LEVEL_4`, and
  `REPLAY_*`.
- Carried forward M2 fixes for #244, #234, #233, #231, and #239, including the
  LoC splits needed to keep M2 action modules maintainable.
- Recorded the M3 operating doctrine: manual FSV must use the real Synapse
  runtime surface where available, then separately inspect the physical SoT.

## v0.1.0-m2 - 2026-05-24

M2 adds the action MVP for the configured Windows host with manual FSV as the
release gate.

- Added the M2 MCP action tools: `act_click`, `act_type`, `act_press`,
  `act_aim`, `act_drag`, `act_scroll`, `act_clipboard`, and `release_all`.
- Wired real Windows input paths for keyboard, mouse, and UIA InvokePattern.
- Added ReleaseAll safety coverage for explicit cleanup, shutdown, SIGINT,
  stdio disconnect, and panic paths.
- Clarified that M2 ships from manual configured-host FSV, not GitHub
  Actions/CI or missing-dependency portability tests.

## v0.1.0-m0 - 2026-05-23

M0 bootstraps Synapse as a Rust MCP server with a single `health` tool over stdio.

- Added the Rust workspace, crate skeletons, dual license files, cargo-deny configuration, CI workflow, and helper scripts.
- Implemented `synapse-core` shared types, schema version, and M0 error-code constants.
- Implemented `synapse-telemetry` JSON file logging, console logging, and log-dir validation.
- Implemented `synapse-mcp` stdio startup, CLI flags, graceful shutdown logging, and the `health` MCP tool.
- Implemented `synapse-test-utils` raw stdio JSON-RPC client and M0 end-to-end health demo tests.
- Added root README quick start, current Rust/dependency ADR, documentation link checking, and WSL-global Codex/Claude Code MCP configuration guidance.
