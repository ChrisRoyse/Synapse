# Claude Code keeps Synapse through a deploy

Windows host, 2026-12-30. Every time and process ID below was read from the
OS process table, `%LOCALAPPDATA%\synapse\logs\synapse.log.2026-12-30` or the
setup logs, not from tool return values.

## The failure

Claude Code was wired straight to `http://127.0.0.1:7700/mcp`. A session
started at 16:51:26 UTC and created its MCP session. Another agent's
`synapse-setup.ps1 -ForceRestart` then stopped the daemon. Its listener
stopped at 16:53:35.06 and the new one bound at 16:53:56.31, a gap of 21.2 s.
Three other clients created new sessions at 16:53:59. Claude Code had already
marked synapse failed with ECONNREFUSED and did not retry for the rest of the
session. Setup ran eight times that day, and each run made the same gap.

The setup steps between stop and start accounted for the 21 s: backing up the
old binary, the post-stop Chrome bridge verifier, deploying profiles and
re-registering the scheduled task.

## A second failure found while testing

The existing `--mode connect` bridge was meant to cover restarts, but it did
not. With two bridges calling `health` once a second, both exited at 17:29:49
as soon as setup asked the old daemon to shut down. A draining daemon still
answers `/health` with 200 but answers MCP requests with 503. The bridge
therefore reconnected to the dying daemon, could not verify the DELETE of its
old session (503), and treated that as fatal (`MCP_CONNECT_FORWARDING_FAILED`
caused by `MCP_CONNECT_SESSION_DELETE_UNVERIFIED`).

## Changes

- `connect.rs`: a draining daemon (`subsystems.daemon_drain.status ==
  "draining"`) is not ready. While setup holds the maintenance lock, the bridge
  waits for the deployed daemon for up to 15 minutes instead of spawning one.
  Otherwise it waits 3 s for a restart before spawning. An unverified close of
  the prior session during a reconnect is logged as
  `MCP_CONNECT_PRIOR_TRANSPORT_CLOSE_UNVERIFIED` and does not end the bridge.
  If the bridge runs from a copy, it spawns the sibling `synapse-mcp.exe`.
- `synapse-setup.ps1`: back up the old binary before stopping the daemon. Run
  the Chrome bridge verifier after the new daemon is healthy, since it already
  passed before the handoff. Every deploy installs `synapse-connect.exe` next
  to `synapse-mcp.exe`, renaming a running copy aside. Setup only stops and
  replaces processes named `synapse-mcp.exe`, so a bridge started from the copy
  survives deploys. Client wiring now registers Claude Code as a stdio server
  on that bridge.

## Verification

Each trigger was a real `synapse-setup.ps1 -ForceRestart -SkipClientWiring`.

| Deploy | Listener stopped | Listener bound | Gap |
|---|---|---|---|
| before the change | 16:53:35.06 | 16:53:56.31 | 21.2 s |
| 1 | 17:23:45.26 | 17:23:54.96 | 9.7 s |
| 4 | 17:43:35.63 | 17:43:53.14 | 17.5 s |
| 5 | 17:49:04.32 | 17:49:18.52 | 14.2 s |

The reorder shortens the gap, but the gap varies and is never zero. The bridge
is what removes the outage for its clients.

Bridge, fixed build (sha256 2155EA39…), deploy 4. A driver spoke MCP over
stdio exactly as a client does and called `health` once a second for 11
minutes.

- Arm A, `synapse-connect.exe` (pid 42696): 620 of 620 calls succeeded. The
  answering daemon changed from pid 41616 to 22860. The one call issued during
  the restart took 19.83 s and succeeded. Log: `MCP_CONNECT_DAEMON_MAINTENANCE_WAIT`
  at 17:43:33.86, then `MCP_CONNECT_DAEMON_RETURNED` waited_ms=19732
  during_maintenance=true. The bridge was alive at the end.
- Arm B, the same build run as `synapse-mcp.exe`, as a bridge ran before this
  change: setup listed it as a stop target and stopped it. Its call at t=312.8 s
  failed and the client lost the server.
- The process table afterwards held exactly one `--mode http` daemon. No bridge
  spawned a competing daemon during maintenance.

Claude Code, deploy 5. After `claude mcp add --scope user synapse --
synapse-connect.exe --mode connect --bind 127.0.0.1:7700` (read back from
`~/.claude.json` as type stdio), a headless `claude -p` session called
`mcp__synapse__health` five times about 106 s apart while deploy 5 ran.
All five succeeded, reporting pid 22860, 22860, 22860, 41384 and 41384. The
process table showed daemon 41384 created at 11:49:18 local. The bridge under
Claude Code (pid 28160, parent `claude`) logged maintenance wait at 17:49:02
and returned after 16,827 ms. It exited with its client, leaving no stray
process.

## Limits

- Only clients wired through the bridge are covered. HTTP clients such as
  Codex still saw the gap; fixed in `http-clients-survive-deploy-20261230.md`.
- A Claude Code session that was already running keeps its old wiring until it
  is restarted.
- A call made during the restart waits for it, up to about 20 s here.
- The stdio replay of `initialize` after a reconnect was exercised only with
  these clients.
