# HTTP clients keep Synapse through a deploy

Windows host, 2026-12-30, times in UTC. Read from the OS process and TCP
tables, `%LOCALAPPDATA%\synapse\logs\synapse.log.2026-12-30`, the RocksDB `LOG`
and the setup logs. Follows `connect-bridge-survives-deploy-20261230.md`, which
covered only clients behind the stdio bridge.

## The failure

Setup stopped the daemon, then installed the binary, deployed profiles,
re-registered the task and started the new daemon. Nothing listened on
`127.0.0.1:7700` meanwhile. Before that, the draining daemon answered `/mcp`
with 503 for 2 s.

Sessions were not the problem. They are stored in CF_KV, and an existing
`Mcp-Session-Id` already worked on the next daemon.

## What was measured before choosing

Small socket experiments on this host:

| Question | Result |
|---|---|
| Connect to a closed loopback port | refused after 2.04 s; Windows retries first. A listener that appeared within 1.5 s was reached |
| Second socket with `SO_REUSEADDR` on a port bound normally | refused, WSAEACCES, as Microsoft documents |
| Listening socket passed to another process with `WSADuplicateSocket` | works, but the TCP table keeps the dead creator's PID as owner |
| New process binds while the old listener's accepted connections stay open | works, 4-18 ms after close |
| Closing a listener under load, 4 runs each | 12 connections reset per run; 0 with `SO_PAUSE_ACCEPT` and a backlog drain first |

Rejected: `SO_REUSEADDR` on both daemons (delivery is documented as
indeterminate and any process could take the port); a duplicated socket (setup's
exact-PID checks read the owner PID); a permanent front proxy (another process
to deploy, secure and keep alive, for a gap that rebinding already closes).

## Changes

- `http/handoff.rs`: a daemon started while `<db>/daemon.handoff.json` names the
  running daemon stands by. It retries a normal bind every 5 ms, then holds new
  connections in its backlog until the old process has exited. The request is
  deleted when read, expires after 180 s, and is ignored if it does not name the
  current lock holder.
- `http/transport.rs`: `POST /shutdown?successor_pid=N` pauses accepts, takes
  the backlog, closes the listener, and finishes accepted MCP calls (up to 10 s)
  before the ordinary drain. Plain `/shutdown` is unchanged.
- `synapse-setup.ps1`: with one healthy daemon that owns the listener, setup
  renames the running image, installs and verifies the new one, deploys
  profiles, starts the replacement, checks its PID, path and arguments, and only
  then asks the old daemon to stop. A failure before that point stops the
  replacement and restores the binary. Afterwards the existing rollback applies.
  Bind release is verified as "exactly one listener, owned by the replacement".
  With no such daemon, setup logs `SYNAPSE_HANDOFF_NOT_POSSIBLE` and uses the old
  order.
- `Get-SynapseTcpClientSnapshot` read the process table once per TCP row. With
  thousands of TIME_WAIT rows the restart guard ran over 9 minutes. It now reads
  it once: 63 rows took 1.0 s instead of 23.7 s, with identical output.

## Verification

Clients never retried: one sequential HTTP client calling `health` once a
second, two parallel ones every 0.5 s, each keeping its first session ID.

| Deploy | Listener closed | Listener bound | Gap | HTTP calls | Failed | Longest call |
|---|---|---|---|---|---|---|
| Control, setup from 1959d62a | 19:02:19.007 | 19:02:40.853 | 21.8 s | 2,999 | 40 | - |
| A, handoff | 19:07:25.806 | 19:07:25.812 | 6 ms | 2,936 | 0 | 11.4 s |
| C, handoff | 19:26:55.589 | 19:26:55.596 | 7 ms | 3,034 | 0 | 6.8 s |

- Control: 10 calls got 503 and 30 got connection refused. Daemon 41384 to 29764.
- A: 11 minutes, daemon 29764 to 37032. In the same run the stdio bridge made
  621 of 621 calls, and a headless `claude -p` made 7 of 7 `mcp__synapse__health`
  calls, reporting 29764 three times and then 37032.
- C: 11 minutes, daemon 37032 to 40040.
- `calls_cut_off` was 0 in both handoffs.
- The running Codex app-server (pid 25340) held connections before A and was
  connected again after A and after C, same process.
- Afterwards: one `--mode http` process (40040), which owns the only listener;
  no handoff, standby or retired files left.

Injected fault, deploy B, during the 11 minutes of A: another process held
`daemon.standby.json` open, so the replacement could not report standby. Setup
failed with `SYNAPSE_HANDOFF_STANDBY_FAILED`, stopped nothing, restored the
previous binary (sha256 11BD33BD… read back) and exited 1. Daemon 37032 served
throughout.

## What did not work

- The first control was abandoned: four clients at 0.1 s made enough TIME_WAIT
  rows to stall the old restart guard. That exposed the snapshot cost above.
- A second control stopped in preflight because the extracted old script lacked
  its `extensions` directory. Neither touched the daemon.

## Limits

- Callers wait instead of failing: 6-11 s here. A client with a shorter request
  timeout still fails. About 4-5 s of that is RocksDB opening, against 0.5 s in
  the control. RocksDB's log puts the time in table writes in A and file opens
  in C. The cause is not known; a probe during C showed normal fsync times
  (median about 20 ms).
- The backlog was empty at both releases, so taking it over was exercised only
  in the socket experiment. No call longer than the quiesce window was tested;
  one still running after 10 s is cut off, as every call was after 2 s before.
- Open event streams (GET) close with the old daemon; clients must reopen them.
- The rollback after the old daemon has stopped was not triggered. It still has
  the old gap, as do crashes, reboots and the first deploy from an older build.
- After an undone handoff the scheduled task shows Ready while the daemon runs.
  The next deploy (C) set it back to Running.
