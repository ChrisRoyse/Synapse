<p align="center">
  <img src="docs/assets/hero.png" alt="Synapse — give your AI agent a real body on your Windows PC" width="100%">
</p>

<h1 align="center">Synapse</h1>

<p align="center">
  <strong>Turn opportunity into a numbers game.</strong><br>
  Give any AI model a real body on your Windows or Linux PC — so it can find, chase, and win
  opportunities around the clock while you keep your mouse.
</p>

<p align="center">
  <img src="https://img.shields.io/badge/status-live-22c55e?style=for-the-badge" alt="Status: Live">
  <img src="https://img.shields.io/badge/platform-Windows%2010%20%2F%2011%20%7C%20Linux-0078D6?style=for-the-badge" alt="Windows and Linux">
  <img src="https://img.shields.io/badge/built%20with-Rust-CE412B?style=for-the-badge&logo=rust" alt="Rust">
  <img src="https://img.shields.io/badge/protocol-MCP-7C3AED?style=for-the-badge" alt="MCP">
  <img src="https://img.shields.io/badge/MCP%20tools-26-0ea5e9?style=for-the-badge" alt="26 MCP tools">
</p>

<p align="center">
  <a href="https://www.youtube.com/@Leapableai"><img src="https://img.shields.io/badge/YouTube-@Leapableai-FF0000?style=flat-square&logo=youtube&logoColor=white" alt="YouTube"></a>
  <a href="https://x.com/ChrisRoyseAI1"><img src="https://img.shields.io/badge/X-@ChrisRoyseAI1-000000?style=flat-square&logo=x&logoColor=white" alt="X / Twitter"></a>
  <a href="https://www.linkedin.com/in/christopher-royse-b624b596/"><img src="https://img.shields.io/badge/LinkedIn-Chris%20Royse-0A66C2?style=flat-square&logo=linkedin&logoColor=white" alt="LinkedIn"></a>
</p>

---

## Why Synapse

<p align="center">
  <img src="docs/assets/opportunity-engine.png" alt="Synapse turns a flood of raw opportunities into a small set of wins" width="100%">
</p>

**Every business's growth is capped by one thing: the opportunities in front of it.**
Grants. Clients. Contracts. Investors. Partnerships. Job leads. It doesn't matter
what you do — if you want to grow, you need *more* and *better* opportunities. Everyone
knows this. Almost nobody does the work, because the work is soul-crushing volume:
hundreds of applications, thousands of outreach messages, endless forms.

Synapse changes the math. It gives any AI model — Claude, Codex, whatever you run —
a real body on your Windows PC: eyes to see the screen, hands to click and type, and
the stamina to run **24/7**. So instead of a person hand-picking the five opportunities
they have time for, an agent goes after *all* of them and brings back what actually
qualified. **Opportunity stops being a qualitative bottleneck and becomes a quantitative
pipeline.**

### Flip the script

<img src="docs/assets/flip-the-script.png" alt="Old way: hand-pick a few. Synapse way: pursue them all, then choose the winners." align="right" width="42%">

The old way: you have 1,000 possible opportunities, so you rank them, rationalize your
way down to the "best" five, and let the other 995 die on the vine.

The Synapse way: you go after **all 1,000**. Then you sit back and choose from whatever
comes back — the meetings booked, the grants approved, the replies that landed. You were
only ever going to pursue the highest-payout few by hand. Now you can *also* pursue the
thousand smaller ones you'd have skipped — and staff, sell, or ignore the wins on your
own terms.

It's a complete inversion of how opportunity works: **apply to everything, then pick the
winners** — instead of picking first and applying to almost nothing.

<br clear="all">

### What one always-on agent has actually done

These are **real overnight runs** on a single Synapse-connected agent — the kind of work
no human would sit and do by hand, and no one would hire out:

- 🌱 **Found 270 startups** with over **$2M in seed funding** overnight — then went back
  and **auto-filled applications** to pitch each one.
- 📝 **Filed 40 grant applications** — the tedious, high-value paperwork that normally
  never gets done.
- 📬 **Messaged 300+ VCs and angel investors** — turning into real replies, meetings,
  and a live deal pipeline.

None of it required babysitting. You write one prompt; the agent works the list.

### The economics

<img src="docs/assets/always-on-agent.png" alt="A 24/7 agent generating opportunities overnight while you sleep" align="left" width="42%">

For roughly the cost of a **~$200/month** model subscription, you get an agent that runs
**24 hours a day, 7 days a week**, doing nothing but generating opportunities. It never
gets bored, never gets discouraged by rejection, and never skips the boring forms.

The most valuable thing here isn't removing work humans already do. It's unlocking
**entirely new workflows** — the ones a human would *never* do manually (apply to a
thousand grants, message every relevant investor, watch a channel around the clock) but
that you'd absolutely want done if something tireless could do them. Wake up to a full
inbox of opportunities and decide which ones are worth your time.

<br clear="all">

### It's the foot in the door

<img src="docs/assets/foot-in-the-door.png" alt="Synapse as the first high-value thing you deliver to a business" align="right" width="42%">

If you sell services — agency, consulting, automation, AI — the hardest barrier is
**trust**: trust in you, and trust in AI. The way past it is to hand someone *one thing*
that delivers obvious, immediate value. Once a business starts making money from that
first thing, they trust you on everything else.

Synapse is that first thing. Every business has the opportunity problem, and everyone
recognizes it the moment you name it. You don't even need to know their industry — walk
into an insurance office, a construction firm, a law practice, and the pitch is the same:
*"You have opportunities you're leaving on the table because chasing them isn't worth a
person's time. What if something chased all of them for you?"* Install is light (a Rust
runtime + Synapse, then you just prompt it), and you're in the door.

> 🎓 Want to learn how to pitch and deploy Synapse for real businesses? Follow along on
> **[YouTube @Leapableai](https://www.youtube.com/@Leapableai)**.

<br clear="all">

---

## The idea in one line

> **Your AI model is the brain. Synapse is the body.**

Large language models can reason brilliantly — but on their own they can't *see* your
screen, *move* your mouse, *press* a key, or *stay at it* for hours. Synapse is the
missing body: a fast, local **Rust** server that speaks the
[Model Context Protocol](https://modelcontextprotocol.io) and plugs straight into
**Claude Code, Codex, and the Claude Desktop app**, giving the connected model a real,
low-latency interface to your Windows or Linux machine. And not just *one* model — a whole
**team of agents** can share the same PC through one Synapse daemon, each in its own
isolated session, while you keep working.

<p align="center">
  <img src="docs/assets/brain-body.png" alt="The model is the brain; Synapse is the body that sees, acts, and reacts" width="92%">
</p>

Everything runs **on your machine**. No screen-scraping cloud service, no remote agent,
no data leaving your PC. Synapse talks to the system directly: on Windows through Win32
`SendInput`, UI Automation, Windows Graphics Capture / DXGI and optional debug-gated WASAPI
audio capture; on Linux through X11 and AT-SPI, the desktop's accessibility bus.

---

## What you can do with it

Synapse exposes **26 focused MCP tools** — a small, clean facade surface where every tool
takes an explicit `operation`, and every mutating action names the source of truth it
reads back from. (One tool, the raw browser debugger, is break-glass–gated behind an
explicit profile switch.) Here's what those 26 tools unlock.

### 👁️ It can see — structured perception

<img src="docs/assets/perception.png" alt="Synapse perceives the screen as structured data" align="right" width="42%">

Synapse hands the model the screen as **clean, low-token structured data**, not a giant
screenshot it has to squint at:

- **`observe`** — the focused window, the full UI Automation element tree (every button,
  field, and menu with its on-screen box), detected entities, and HUD.
- **`find`** — locate any element or on-screen entity by name, role, or free text.
- **`read_text`** — OCR any region or element. Reads pixels directly, so it works even
  where the accessibility API can't reach (canvases and custom UIs).
- **`screenshot`** — per-window Windows Graphics Capture (and GIF capture), so an agent
  can photograph *its own* window even when it's behind yours.
- **`subscribe`** — stream live events (focus changes, new windows, audio) instead of
  polling.
- **Browser DOM mode** — Synapse-launched Chromium browsers expose real page nodes
  through CDP; `observe` and `find` merge them in.

All of it is **window-targetable**: point a session at a specific window with
`target` (`operation=set`) and perception watches *that* window — focused or not.

<br clear="all">

### 🖱️ It can act — precise, human-like control

<img src="docs/assets/action.png" alt="Synapse moves the mouse, types, and draws" align="left" width="42%">

Real input, synthesized through Win32 — not brittle macros. Everything routes through the
one **`act`** facade (`operation=invoke`), which picks the right delivery path per verb:

- **click, stroke, scroll** — mouse control with timing profiles for point/element moves,
  optional-button drags, and explicit shaped paths.
- **type, press, keymap, combo** — type Unicode text with *human-like* keystroke dynamics,
  press chords, or fire profile-defined key aliases.
- **set_value** — set a field's value directly through UI Automation and read it back from
  the source of truth — no keystrokes needed.
- **clipboard, launch, focus** — clipboard round-trips, launching apps (including *hidden*
  launches that never flash a window), and explicit, lease-gated window focus via
  `act operation=foreground`.

Actions don't just *fire* — they **verify**. Every click, keystroke, and value write is
read back from a separate source of truth (UIA state, CDP DOM, even OCR of the pixels) so
the agent knows the action *actually landed*, not just that the input was sent.

**Several actions, one call.** `steps` runs a list of ordinary tool calls in order —
browser, desktop, shell and reads mixed — and stops at the first one that fails, so later
steps never run on a wrong assumption. Add `settle` to a step to wait until its tab or
window stops changing and get back exactly what the step changed:

```json
{ "steps": [
  { "tool": "browser_form", "arguments": { "operation": "set_value", "…": "…" } },
  { "tool": "act", "arguments": { "operation": "invoke", "action": { "verb": "click", "role": "button", "name": "Save" } },
    "settle": { "quiet_ms": 500, "timeout_ms": 10000 } }
] }
```

<br clear="all">

### 🎯 It moves like a human — wind-mouse motion

<img src="docs/assets/humanized-motion.png" alt="Humanized wind-mouse motion versus robotic linear movement" align="right" width="42%">

Robotic, perfectly-straight cursor teleports are a tell — and some UIs (canvases,
drag-and-drop) outright break on them. The `act` stroke path generates **physically
plausible motion**: a **wind-mouse model** with gravity and turbulence so every path bends
and wavers like a real hand, **velocity profiles** that accelerate out and decelerate in
along the *curve*, and **explicit shaped paths** to draw a star, trace a signature, or drag
a slider along an exact polyline. Every stroke is audited with its motion model and path ID.

<br clear="all">

### 🌐 It can browse — silent background web control

<img src="docs/assets/browser-control.png" alt="Synapse drives browser tabs as structured DOM data, silently, in the background" align="left" width="42%">

The web isn't pixels to Synapse — it's **structured DOM data**, and it can work it
*without ever touching your mouse or stealing a tab*:

- **`browser_tabs`** — open, select, and close **background tabs** that never become the
  active tab. The page you're reading stays exactly where it is.
- **`browser_nav`** — navigate, reload, back, and forward, all in the background.
- **`browser_dom`** — read page content, locate and inspect nodes, and pull ARIA
  snapshots straight from the DevTools accessibility tree.
- **`browser_form`** — set values and fill forms through CDP (`insertText`, dispatched
  events) instead of the cursor, so web forms fill while the browser sits behind your work.
- **`browser_wait` · `browser_capture` · `browser_storage`** — wait on conditions,
  screenshot pages and read downloads, and read/write cookies and storage.
- **Graceful fallback ladder** — raw CDP → bundled extension bridge → OCR over the rendered
  page → honest `uia_only`, with diagnostics that tell the agent *which* path it got.

This is the engine behind "message 300 investors" and "fill out 270 applications" — silent,
background, tab-by-tab.

<br clear="all">

### 🤖 It shares your PC — foreground-safe, multi-agent

<img src="docs/assets/multi-agent.png" alt="Many agents and one human share one machine without fighting over focus" align="left" width="42%">

Most computer-use stacks assume **one agent owns the whole desktop** — it hijacks your
mouse, steals focus, and you just watch. Synapse is built on the opposite premise: **many
agents and a human share one PC at the same time.**

- **Per-session targets** — `target operation=set` points each agent at *its own window*
  (or browser tab); `observe`, `find`, `read_text`, and `screenshot` all honor it.
- **Capability-preserving actions** — clicks, text, and values route through UI Automation
  patterns, CDP, direct window messages, and each session's logical foreground lane before
  ever considering the shared cursor. Most work never needs the human's real foreground.
- **Target claims** — `target operation=claim` gives a session exclusive ownership of a
  window; another agent that tries to mutate it **fails closed**. No two agents typing into
  the same field.
- **Explicit foreground** — the few genuinely-foreground actions (real cursor moves, global
  keystrokes, window focus) require an explicit reason via `act operation=foreground`. The
  human always wins: Synapse refuses implicit focus stealing.
- **Per-session clipboards** — each agent gets a virtual clipboard buffer; your real Win32
  clipboard is untouched.

The full per-tool background/lease audit is checked in as the
[Multi-Agent Capability Matrix](docs/multi-agent-capability-matrix.md).

<br clear="all">

### 🌙 It works the night shift — durable shell jobs

<img src="docs/assets/durable-shell.png" alt="Durable shell jobs keep running for hours with persisted logs while the agent checks in" align="left" width="42%">

The **`shell`** facade runs quick commands inline (`operation=run`) — but real work
(builds, training runs, data crunches, hours-long outreach loops) outlives any single
request:

- **`shell operation=start`** — launch a hidden, durable child process with **no lifetime
  cap by default**. It runs until *it* finishes, not until a timeout guesses wrong.
- **`shell operation=status`** — check in any time: persisted `status.json`, stdout/stderr
  log tails, and a live process-table read.
- **`shell operation=cancel`** — terminate only the job's recorded process tree; it never
  sweeps unrelated terminals, browsers, IDEs, or daemons.
- Jobs get complete Windows child environments, per-session isolation, and WSL reach
  (`wsl.exe`) — so "kick off the 6-hour job, check hourly, summarize at dawn" is a real,
  safe workflow. (`process` handles launches, history, and the live process list.)

<br clear="all">

### 🧠 It compounds — the profile + audit flywheel

<img src="docs/assets/learning-moat.png" alt="Synapse compounds knowledge through a profile and audit flywheel" align="right" width="42%">

Synapse ships **29 application profiles** that encode how to operate Notepad, Chrome, Excel,
Word, Outlook, Teams, Slack, Explorer, Terminal, and more — and it gets *better with use*:

- Every action is logged to a local **RocksDB** audit trail.
- **`profile`** activates and manages the right profile per app; **`audit`
  operation=profile_intelligence** turns real outcomes into quality signal per profile.
- **`audit`** also exposes command history, lifecycle events, and a consented export bundle.

The compounding loop: *profile used → outcome audited → quality learned → profile improved →
better profile distributed → more evidence.*

<br clear="all">

### 🔒 It stays yours — 100% local & private

<img src="docs/assets/local-private.png" alt="Everything runs locally and privately" align="left" width="42%">

- Runs entirely on your machine over **stdio** or **loopback HTTP** (bearer-auth,
  loopback-only by default).
- Synapse does not record your activity. **`privacy`** (`operation=purge`) deletes activity
  history that older versions stored.
- The action log is linked: `audit operation=verify_log` tells whether any row was changed,
  removed or slipped in. Keep a head hash elsewhere to also catch a rebuilt log.
- `shell` can report which files a command changed, and mark changes outside the files it
  was meant to touch.
- `steps` says so when a wait proves nothing because its condition was already true.
- Text read from windows and pages is checked for prompt injection, and suspicious passages
  are flagged to the agent.
- Sensitive fields are **hash-redacted** before they're ever persisted — raw clipboard text,
  window titles, chat bodies, and secrets never hit storage.
- Audit export is **off unless you consent**, with a redaction report.

<br clear="all">

---

## How it works

```mermaid
flowchart LR
    A["🧠 AI Agents<br/>(Claude / Codex — many at once)"] <-->|MCP over stdio<br/>or loopback HTTP| B
    subgraph B["⚙️ Synapse — one shared Rust daemon (local)"]
        SES["🪪 Sessions · targets · leases<br/>per-agent isolation"]
        P["👁️ Perception<br/>UIA · CDP · capture · OCR · audio"]
        ACT["🖱️ Action + verification<br/>UIA patterns · CDP · SendInput"]
        LRN["🧭 App profiles<br/>quality learned from audit"]
        ST["💾 Storage<br/>RocksDB audit"]
    end
    B <-->|sees & controls| W["🖥️ Your Windows desktop,<br/>apps, browsers, WSL"]
    SES --- P
    SES --- ACT
    P --- ST
    ACT --- ST
    LRN --- ST
```

The model stays the planner. Synapse owns the fast, native, stateful parts — perception
assembly, verified input, and a durable audit trail — so the agent gets
crisp senses, reliable hands, and a memory of what worked. One shared daemon serves **every
connected agent at once**, each in its own session with its own target, clipboard, and (when
needed) explicit foreground.

### The learning flywheel

```mermaid
flowchart LR
    U["Profile used"] --> O["Outcome audited<br/>(RocksDB)"]
    O --> Q["Quality &amp; compatibility<br/>learned"]
    Q --> I["Profile improved"]
    I --> D["Better profile<br/>distributed"]
    D --> E["More real evidence"]
    E --> U
```

---

## Install

On **Linux**, see [Linux](#linux) below. On **Windows**, open Claude Code, Codex, or any
coding agent on the machine you want Synapse to control, and paste this:

```text
Install Synapse for me and wire it into my AI tools.

1. Clone the repo: git clone https://github.com/ChrisRoyse/Synapse.git
   (cd into it; if it already exists, git pull instead).
2. Build and install the MCP server globally with cargo:
     cargo install --path crates/synapse-mcp --force
   This drops synapse-mcp.exe into my Cargo bin dir
   (%USERPROFILE%\.cargo\bin\synapse-mcp.exe). Find the absolute path to that
   binary and use it verbatim for the daemon and stdio-only Claude Desktop
   config below.
3. Start the Windows HTTP daemon once and read its bearer token from
   %APPDATA%\synapse\token.txt. Set SYNAPSE_BEARER_TOKEN in the Windows user
   environment to that exact token, and install the Synapse token loader into
   the standard Codex launchers so future Codex processes load the token before
   MCP starts.
4. Connect it to Claude Code (user scope) with Streamable HTTP:
     claude mcp add --scope user --transport http synapse http://127.0.0.1:7700/mcp --header "Authorization: Bearer <token>"
5. Connect it to Codex by adding this to ~/.codex/config.toml:
     [mcp_servers.synapse]
     url = "http://127.0.0.1:7700/mcp"
     bearer_token_env_var = "SYNAPSE_BEARER_TOKEN"
     required = true
     default_tools_approval_mode = "approve"
6. Connect it to the Claude Desktop app by adding a "synapse" server to
   %APPDATA%\Claude\claude_desktop_config.json under "mcpServers" with the same
   command and ["--mode","connect","--bind","127.0.0.1:7700"] args. Preserve any existing servers in that file.
7. Verify: restart each client, then call the Synapse `health` tool through the
   real MCP client and confirm it returns { "ok": true, ... }. If an
   already-running Codex session still says `Transport closed`, restart Codex
   through the patched launcher; Windows cannot update that process environment
   after it has started.

I'm on Windows. Use the real absolute Cargo bin path, don't invent one, and tell
me anything that needs my approval (e.g. installing the Rust toolchain).
```

You'll need a stable **Rust toolchain** (`rustup` / `cargo`). If `cargo` is missing, grab
it from <https://rustup.rs> first, or let the agent install it.

### Setup scripts (Windows **or** WSL — Windows always controls both)

Synapse has exactly **one controlling body**: the Windows-native `synapse-mcp.exe` HTTP
daemon. It is the only process that can perform real Win32 `SendInput`, UI Automation, and
WGC/DXGI capture — and it controls **both** Windows programs (native windows) **and** WSL
programs (WSLg GUI apps render as real Windows windows; `shell` / `process` reach WSL CLIs
via `wsl.exe`). Every MCP client — on Windows or in WSL — connects to that one daemon, so
*wherever you install from, the result is identical*: one Windows daemon driving both worlds.

**From WSL** (builds the Windows daemon through interop, then wires Claude Code and Codex on
the WSL side):

```bash
./scripts/synapse-install.sh
```

**From native Windows** (PowerShell):

```powershell
./scripts/synapse-setup.ps1 -SourceDir (Resolve-Path .)
```

Both are idempotent and fail loud — each prerequisite is checked and a failure stops with
the exact cause and fix (no silent fallbacks). They build the daemon from a **local** source
path into a persistent target (re-installs are incremental, not a fresh RocksDB build),
deploy the bundled profiles next to the binary, generate a loopback bearer token, register
the auto-start daemon (interactive desktop session, single-writer DB) with `--profile-dir`,
verify `health`, and wire detected MCP clients. Claude Code and Codex use Streamable HTTP;
Windows Codex launchers also get a Synapse token loader so new Codex processes do not depend
on a stale parent environment. Claude Desktop on Windows uses the `connect` bridge because it
is stdio-only. WSL clients must not launch the Windows `.exe` bridge directly.
Re-run any time to update; `-Remove` (PowerShell) uninstalls the daemon task.

### Linux

```bash
git clone https://github.com/ChrisRoyse/Synapse.git && cd Synapse
./scripts/synapse-linux.sh
```

This builds Synapse, installs it to `~/.local/bin`, starts it as a systemd user service,
prepares the Chrome extension and connects Claude Code and Codex. Run it again to update;
`--remove` uninstalls and keeps your data. It ends with the one step Chrome reserves for
you: loading the extension folder in `chrome://extensions`.

Run it inside your desktop session. You need a stable Rust toolchain, clang, `curl` and
`python3`; `at-spi2-core` to operate desktop programs (most desktops have it) and
`tesseract-ocr` for `read_text`.

| | Linux with X11 | Linux with Wayland | Linux without a screen |
|---|---|---|---|
| Chrome tabs: read, click, type, scroll, screenshot, in the background | yes | yes | yes, headless Chrome |
| Shell, jobs, processes, storage, action log | yes | yes | yes |
| Desktop programs: read, click, fill in, scroll, screenshot, OCR, in the background | yes | programs running through XWayland | no |
| Emergency-stop key | yes | unreliable; log in to an X11 session for it | no |

Different from Windows: Linux programs accept keys only from the real keyboard, so an agent
can press keys in a desktop program only after it was allowed to bring that window to the
front. Filling in fields and clicking controls work in the background. Audio, gamepads and
hidden desktops are Windows-only.

### Build it yourself

```bash
cargo build --release --workspace
cargo install --path crates/synapse-mcp --force   # -> %USERPROFILE%\.cargo\bin\synapse-mcp.exe
```

### Wire it up manually

<details>
<summary><strong>Claude Code, Codex, and Claude Desktop config</strong></summary>

Claude Code (user scope):

```bash
claude mcp add --scope user --transport http synapse http://127.0.0.1:7700/mcp --header "Authorization: Bearer <token>"
```

Codex (`~/.codex/config.toml`):

```toml
[mcp_servers.synapse]
url = "http://127.0.0.1:7700/mcp"
bearer_token_env_var = "SYNAPSE_BEARER_TOKEN"
required = true
default_tools_approval_mode = "approve"
```

Claude Desktop (`%APPDATA%\Claude\claude_desktop_config.json`):

```jsonc
{
  "mcpServers": {
    "synapse": {
      "command": "C:\\Users\\you\\.cargo\\bin\\synapse-mcp.exe",
      "args": ["--mode", "connect", "--bind", "127.0.0.1:7700"]
    }
  }
}
```

</details>

After the client loads the server, ask it to call the `health` tool — you should get back
`{ "ok": true, "version": "0.1.0", ... }` with each subsystem's status.

---

## See it in action

Once it's connected, just ask your agent in plain English. For example:

> *"Find every startup that raised over $2M in seed funding this year, then open background
> browser tabs and draft an application to each — don't touch my mouse or my active tab."*

> *"Open Notepad, type a short intro to Synapse, then select-all, copy, and read the
> clipboard back to prove the text landed."*

> *"Open three background browser tabs, pull the pricing tables from each, and drop a
> comparison in a file."*

> *"Kick off the full release build as a durable job and check on it every few minutes while
> we keep working on other things."*

Behind the scenes the agent calls `process` (launch), `act`, `browser_tabs`, `browser_dom`,
`observe`, `read_text`, and friends — and every action is
captured to the local audit trail.

---

## Push it to the extreme

<p align="center">
  <img src="docs/assets/extreme-banner.png" alt="One PC, a swarm of coordinated agents — Synapse at full power" width="100%">
</p>

Everything above composes. One brain, one body is the baseline — here's what the *ceiling*
looks like. These are real prompts you can give a Synapse-connected agent today:

**🐝 Several agents on one PC — while you keep working**

Connect as many agents as you like to the one daemon. Each gets its own session, window or
background tab (`target operation=claim`), and clipboard, so they work side by side without
colliding and without moving your cursor.

**🌙 The overnight shift**

> *"It's 11pm. Start the full build-and-test pipeline as a durable shell job. Check status
> every 15 minutes; if a dialog pops up, OCR it and decide. When tests pass, draft the
> release notes from the git log in Notepad and leave a summary in a file. If anything
> fails, capture a screenshot of the error and stop. I'll read it all at 7am."*

Durable jobs (`shell operation=start/status`), screenshot + OCR perception, and the audit
trail give you a *provable* record of what happened while you slept.

**🎧 Debug-only audio prototype**

> *"In a lab profile with debug tools and audio enabled, join the meeting, transcribe the
> system audio live, and while it runs, fill in the CRM form in the background window from
> yesterday's notes. When someone says my name in the transcript, ping me."*

Audio transcription is not on the default production surface. The lower-level
`audio_tail` and `audio_transcribe` tools are debug-surface tools, require
`SYNAPSE_DEBUG_TOOLS=1` and `--enable-audio`, and Whisper transcription requires a
verified local model side-loaded into the configured model path; Synapse does not download
that model automatically. Background form-fill through `browser_form` / `act` and event
subscriptions remain part of the production surface.

---

## The full tool surface

The default production surface is **facade-first**: 26 tools, each with a strict `operation`
enum. Call `tools/list` on the running `synapse-mcp` server for the live registry. At a
glance:

| Facade | Key operations |
|---|---|
| `health` | daemon + subsystem status |
| `steps` | run up to 50 tool calls in one request, stopping at the first failure |
| `profile` | `status` · `set` |
| `session` | `list` |
| `subscribe` | open with `kinds` or `filter`; read (`wait_ms`) or `cancel` with `subscription_id` |
| `observe` | `current` |
| `find` | `elements` |
| `read_text` | `text` |
| `screenshot` | `capture` · `gif` |
| `target` | `get` · `list` · `set` · `clear` · `claim` · `status` · `adopt` · `release` · `settle` |
| `act` | `invoke` · `foreground` |
| `shell` | `run` · `start` · `status` · `cancel` |
| `process` | `list` · `launch` · `history` |
| `browser_tabs` | `list` · `select` · `new` · `close` |
| `browser_nav` | `navigate` · `reload` · `back` · `forward` |
| `browser_dom` | `content` · `locate` · `inspect` · `aria_snapshot` |
| `browser_form` | `set_value` · `fill` |
| `browser_wait` | `for_condition` |
| `browser_capture` | `screenshot` · `downloads` |
| `browser_storage` | `read` · `write` |
| `browser_debugger` 🔒 | raw CDP: `evaluate` · `console_messages` · `network` · `route` · … (break-glass) |
| `storage` | `inspect` · `summary` · `gc_once` |
| `audit` | `command_query` · `lifecycle_events` · `profile_intelligence` · `export_bundle` |
| `privacy` | `purge` |
| `setup` | `status` · `doctor` · `repair` |
| `telemetry` | `status` |

Every mutating operation names the physical readback source of truth — a file path, RocksDB
CF/key, process id, tab id, target id, event cursor, or profile row — so "it worked" is
always backed by evidence. 

---

## Under the hood

| Layer | Technology |
|---|---|
| Language / runtime | **Rust** (edition 2024), `tokio` |
| Protocol | **MCP** via `rmcp` — stdio + streamable HTTP/SSE, one shared daemon, per-session state |
| Perception | Windows: UI Automation, Windows Graphics Capture / DXGI duplication, WinRT OCR. Linux: AT-SPI, X11, Tesseract |
| Browser | **Chrome DevTools Protocol** — DOM/AX-tree perception, background tabs, page input; bundled extension bridge for normal profiles |
| Action | Windows: Win32 `SendInput`, UIA control patterns. Linux: X11 test input, AT-SPI actions. CDP input and verified readback on both |
| Multi-agent | Per-session targets & clipboards, target-claim ownership |
| Learning | App profile quality from audit |
| Audio | Debug-gated WASAPI loopback; Whisper STT requires `--enable-audio` plus a side-loaded verified model |
| Storage | **RocksDB** (LZ4 + ZSTD), durable audit trail |
| Models | ONNX Runtime (`ort`) for optional detection |

The active documented input backend is **`software`**: keyboard and mouse via `SendInput`,
plus semantic UIA/CDP paths where the target supports them. Storage GC and disk-pressure handling run as background tasks inside the server.

---

## About the author

Synapse is designed and built by **Chris Royse** — solo developer, founder of
**Leapable AI**.

<p align="center">
  <a href="https://www.youtube.com/@Leapableai"><img src="https://img.shields.io/badge/YouTube-@Leapableai-FF0000?style=for-the-badge&logo=youtube&logoColor=white" alt="YouTube"></a>
  <a href="https://x.com/ChrisRoyseAI1"><img src="https://img.shields.io/badge/X-@ChrisRoyseAI1-000000?style=for-the-badge&logo=x&logoColor=white" alt="X / Twitter"></a>
  <a href="https://www.linkedin.com/in/christopher-royse-b624b596/"><img src="https://img.shields.io/badge/LinkedIn-Chris%20Royse-0A66C2?style=for-the-badge&logo=linkedin&logoColor=white" alt="LinkedIn"></a>
</p>

Follow along on **[YouTube @Leapableai](https://www.youtube.com/@Leapableai)** for demos,
deep dives, and how to pitch Synapse to real businesses — and on
**[X @ChrisRoyseAI1](https://x.com/ChrisRoyseAI1)** for updates.

---

## License

**Synapse is source-available, not open source.**

- ✅ **Free for noncommercial use** under the
  [PolyForm Noncommercial License 1.0.0](LICENSE.md).
- 💼 **Commercial or business use** — using Synapse inside a company, or building a product
  or service with it — requires a separate **paid commercial license**. See
  [COMMERCIAL-LICENSE.md](COMMERCIAL-LICENSE.md) or email **chrisroyseai@gmail.com**.

Copyright © 2026 Chris Royse. See [LICENSE.md](LICENSE.md) for full terms.

---

## 💛 Support Synapse

Synapse is built and maintained by one solo developer. If it's useful to you — or you'd like
to help fund new application profiles, features, and ongoing development — please consider
sending a donation or a message of support.

<p align="center">
  <a href="https://www.paypal.com/paypalme/ChrisRoyseAI"><img src="https://img.shields.io/badge/Donate-PayPal-00457C?style=for-the-badge&logo=paypal&logoColor=white" alt="Donate via PayPal"></a>
</p>

<p align="center">
  👉 <strong><a href="https://www.paypal.com/paypalme/ChrisRoyseAI">paypal.me/ChrisRoyseAI</a></strong> — donate or send a message to help support Synapse.
</p>

Every contribution directly funds buying applications to profile, token costs for testing,
and the time to keep shipping. Thank you! 🙏

---

<p align="center">
  <em>Your AI has a brain. Now give it a body — and turn opportunity into a numbers game.</em><br>
  <strong>⭐ Star the repo if Synapse is useful to you.</strong>
</p>

<p align="center">
  📫 <strong>Contact me:</strong> <a href="mailto:chrisroyseai@gmail.com">chrisroyseai@gmail.com</a>
</p>
