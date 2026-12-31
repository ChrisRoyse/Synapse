# Linux support, file-change reports, linked action log, Windows recheck

Linux host: Ubuntu, 32 cores, Xvfb screen `:77`, openbox, Chrome with the bundled
extension, test home of its own. Every effect below was read from the program or page
that received it (each writes a log of what really reached it), from files or from the
process table, not from tool replies.

## Linux desktop programs

A GTK program was operated while another window covered it and had the keyboard.

| Done | What the program logged | What the covering window logged |
|---|---|---|
| click a button | `save clicked`, once | nothing |
| check, toggle, slider, expander | the new state, once | nothing |
| set and append text, accents and emoji | the exact text | nothing |
| scroll by 1 and 3 notches | matching positions | nothing |
| move and resize | exact bounds | nothing |
| screenshot and OCR | picture shows the covered window | nothing |

With permission and its window in front, typed text, `ctrl+a` and `Tab` arrived.

## Chrome on Linux

Click, fill in, check, select, key, scroll, screenshot and region screenshot each reached
the page once, in a tab that was never shown. Two agents typed into tabs of two Chrome
windows while a third worked in the GTK program and a fourth ran shell commands: no
failure, no mix-up, 55-66 ms per tab action alone and 80 ms together.

Without any screen (`DISPLAY` unset, headless Chrome) the same page actions pass.

## Found and fixed during these checks

| Problem | Seen | After |
|---|---|---|
| text for a background window typed into the front one (#2295) | cover window logged `bg` | refused; cover logs nothing |
| launched programs had only `PATH` (#2296) | GTK "couldn't be initialized" | starts; `HOME`, `DISPLAY` present |
| a launched program took the front (#2296) | cover logged `focus-out` | cover has it back about 15 ms later |
| Chrome without a window could not open tabs (#2296) | "window mapping refused" | opens |
| one click delivered three times (#2293) | three `save clicked` | one |

## Emergency stop

The chord was pressed on the test screen. The held input lease and the next `shell` call
were refused with `SAFETY_OPERATOR_HOTKEY_FIRED`; about 5 s later calls worked again.
Shell jobs already running continue, as on Windows.

## Service

`synapse-linux.sh` in a separate user systemd: started and enabled; a program opened by an
agent survived a service restart; after `kill -9` the service came back with
`NRestarts=1`; `--remove` left the data and no listener.

## File changes

One command appended to `src/a.txt`, deleted `src/b.txt`, made `src/new/` with two files
and wrote `other/oops.txt`; only `src` was allowed. The reply listed all four, with
`other/oops.txt` marked outside. An edit with the same size and the old time put back was
still reported on Linux. In `steps` the outside change failed the step and the next one
did not run (its file did not exist). A background job reported the same with its status.

## Linked action log

Copies of a database with 1388 rows, each damaged directly in RocksDB:

| Damage | `verify_log` |
|---|---|
| none | `intact=true`, 1388 rows match |
| one row edited | `rows_changed` names that key |
| one row deleted | `rows_removed` names that key |
| one row slipped in | `rows_added` names that key |
| one link deleted | `broken_links=[11]` |
| last 4 rows and links cut off | looks intact alone; `known_head_present=false` with the head saved before |

## The same on Windows, with the deployed daemon

The user's front window, pointer position and last-input time were sampled every 15 ms
while an agent worked in a WinForms window and a hidden Chrome tab.

| Done | What the program or page logged |
|---|---|
| click a button | `save clicked`, once |
| scroll by 2 notches | `top row 6` |
| insert and set text | the exact text |
| click a list row | `picked row 2` |
| text without an element, window not in front | refused, nothing arrived anywhere |
| page click, field, order twice, scroll 600 | each once; the second wait marked "PROVES NOTHING" |
| `screenshot` of the hidden tab, whole and region | correct picture |
| `watch_files` with a change outside | marked, next step skipped |
| `verify_log` | intact; 7938 rows from before linking counted apart |

The first run found that a click took the front from the user's terminal for 0.7 s
(#2299): UI Automation focuses an element before acting unless
[`AutoSetFocus`](https://learn.microsoft.com/en-us/windows/win32/api/uiautomationclient/nf-uiautomationclient-iuiautomation2-put_autosetfocus)
is off. With it off, the front window, the pointer and the last-input time did not change
during any of these actions.

## Not checked

A real Wayland session: the checks used the same path without a screen instead.
