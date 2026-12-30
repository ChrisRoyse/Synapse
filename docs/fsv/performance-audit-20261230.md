# Performance audit and fixes, 2026-12-30

Windows host, live daemon, times in ms. Measured on tabs the check opened itself; "page
saw" is a timestamp taken by the page's own event listener. Research lane: none needed
beyond measuring; the causes were found by timing each stage.

## Before and after (median of 6)

| Call | Before | After |
|---|---|---|
| click in a hidden tab | 691 | 108 |
| hover | 720 | 96 |
| set field | 339 | 67 |
| press a key | 353 | 89 |
| evaluate `1+1` | 302 | 31 |
| list tabs | 296 | 32 |
| set target | 295 | 24 |
| observe the Chrome window | 1217 | 297 (partly a different page) |

## Causes

1. `endpoint_for_window` connected to 127.0.0.1:9222 with a 250 ms timeout. Windows
   retries a refused loopback connection: a plain connect took 2,075 ms. The listener
   table answers in 0.1-0.4 ms: own port found, other process and closed port refused,
   checked against a real Chrome on port 19333.
2. Chrome draws a hidden tab about once a second even under focus emulation, and a mouse
   move is delivered with the next frame: 575-923 ms, plus 100 ms for a two-frame check
   that always ran into its fallback timer. With a 16x16 screencast: 17 ms and 30 ms.
   A session allows one screencast, so the screenshot path must not start this one: the
   first deploy failed every hidden-tab screenshot (98 of 98) until that was fixed.
3. Object detection on ordinary apps: 19.8 s for the first call, about 240 ms for each
   later one, 650 MB, and "laptop 0.75" as the only finding.

## Other readbacks

- Stranger listening on 9222: commands still reached the right Chrome, the stranger got
  no connection.
- `subscribe`: opened, read after 1.5 s, second read had only new events, third none;
  another agent got "subscription not found"; cancelled.
- `CF_AGENT_TRANSCRIPTS`: 868 files to 1. Rows counted by an offline scan before: 34,117;
  RocksDB read 34,117 and wrote 34,117; exact count after: 34,117. The storage summary
  said 323,373 before; it shows estimates.
- Setup removed 323 finished run directories, 2,084 MB.
- Call journal: no `health` lines, window recorded once.
- Linux build (Ubuntu host, own port, database and browser): health, session and shell
  work; browser tools answer `A11Y_NOT_AVAILABLE`, as in the original port.

## Found by the final check: browser commands refused while Chrome saves

Two agents could not open a tab: `CHROME_BRIDGE_EXTENSION_STALE`,
`active_profile_extension_path_missing`. Chrome had replaced its `Local State` file
26 ms before the first refusal. With that file unreadable and the extension in two
profiles, the scan could not tell which profile was active, and kept that answer for 5 s.

Reproduced on isolated daemons with the file blocked for 0.1 s at a time: the old program
lost the extension in 19 of 19 readings, the fixed one in 0 of 40. Blocking `Secure
Preferences` instead did not cause it.
