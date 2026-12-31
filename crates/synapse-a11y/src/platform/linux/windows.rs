use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

use synapse_core::{ForegroundContext, Rect};
use x11rb::{
    atom_manager,
    connection::Connection as _,
    errors::{ConnectError, ConnectionError, ReplyError},
    protocol::{
        screensaver::ConnectionExt as _,
        xproto::{
            Atom, AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask,
            MapState, PropMode, Window,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use crate::{
    A11yError, A11yResult, ForegroundActivationIntent, HumanNotificationState, UIElement,
    WindowRootIdentity,
};

atom_manager! {
    pub Atoms: AtomsCookie {
        _NET_CLIENT_LIST,
        _NET_ACTIVE_WINDOW,
        _NET_WM_PID,
        _NET_WM_NAME,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_FULLSCREEN,
        _NET_CLOSE_WINDOW,
        _NET_FRAME_EXTENTS,
        _NET_SUPPORTING_WM_CHECK,
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        WM_STATE,
        UTF8_STRING,
        _SYNAPSE_CHROME_WINDOW_ID,
    }
}

pub(super) struct Display {
    pub x: RustConnection,
    pub root: Window,
    pub atoms: Atoms,
}

static DISPLAY: Mutex<Option<Arc<Display>>> = Mutex::new(None);

/// Ids at or above this stand for a browser process without an X11 window. X11 ids
/// use only the low 29 bits, and process ids stay below 2^22, so they never meet.
const PROCESS_WINDOW: i64 = 0x8000_0000;

/// Id used while no window has the keyboard. No X11 window can have it.
const NOTHING_IN_FRONT: i64 = 1;

pub(super) fn connect() -> A11yResult<Display> {
    let failed = |error: String| A11yError::not_available(format!("X11 display: {error}"));
    let (x, screen) = x11rb::connect(None).map_err(|error| {
        failed(match error {
            ConnectError::DisplayParsingError(_) => {
                "DISPLAY is not set, so this Synapse has no desktop windows to work with; start it inside the desktop session or set DISPLAY".to_owned()
            }
            error => format!(
                "cannot connect to {:?}: {error}",
                std::env::var("DISPLAY").unwrap_or_default()
            ),
        })
    })?;
    let atoms = Atoms::new(&x)
        .map_err(|error| failed(error.to_string()))?
        .reply()
        .map_err(|error| failed(error.to_string()))?;
    let root = x.setup().roots[screen].root;
    Ok(Display { x, root, atoms })
}

/// The shared connection; a broken one (display server restarted) is replaced.
fn display() -> A11yResult<Arc<Display>> {
    let mut shared = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(display) = shared.as_ref() {
        let alive = display
            .x
            .get_input_focus()
            .is_ok_and(|cookie| cookie.reply().is_ok());
        if alive {
            return Ok(Arc::clone(display));
        }
        tracing::warn!(
            code = "X11_CONNECTION_LOST",
            "X11 connection lost; reconnecting"
        );
    }
    let display = Arc::new(connect()?);
    *shared = Some(Arc::clone(&display));
    Ok(display)
}

fn lost(error: ConnectionError) -> A11yError {
    A11yError::internal(format!("X11 connection: {error}"))
}

fn no_window(hwnd: i64, detail: impl std::fmt::Display) -> A11yError {
    A11yError::NoForeground {
        detail: format!("window {hwnd:#x} is not open: {detail}"),
    }
}

/// The process behind a made-up window id, if `hwnd` is one.
fn process_of(hwnd: i64) -> Option<u32> {
    u32::try_from(hwnd.checked_sub(PROCESS_WINDOW)?).ok()
}

fn x_window(hwnd: i64) -> A11yResult<Window> {
    if process_of(hwnd).is_some() {
        return Err(A11yError::not_available(format!(
            "window {hwnd:#x} is a browser without a desktop window (headless or Wayland); use the browser tools with it"
        )));
    }
    if hwnd == NOTHING_IN_FRONT {
        return Err(A11yError::NoForeground {
            detail: "no window is in front; name a window (target operation=list shows them)"
                .to_owned(),
        });
    }
    Window::try_from(hwnd)
        .ok()
        .filter(|window| *window != 0)
        .ok_or_else(|| no_window(hwnd, "not a window id"))
}

impl Display {
    fn numbers(
        &self,
        window: Window,
        property: Atom,
        kind: AtomEnum,
    ) -> Result<Vec<u32>, ReplyError> {
        let reply = self
            .x
            .get_property(false, window, property, kind, 0, 4096)?
            .reply()?;
        Ok(reply.value32().map(Iterator::collect).unwrap_or_default())
    }

    fn text(&self, window: Window, property: Atom, kind: Atom) -> Option<String> {
        let reply = self
            .x
            .get_property(false, window, property, kind, 0, 4096)
            .ok()?
            .reply()
            .ok()?;
        (!reply.value.is_empty()).then(|| String::from_utf8_lossy(&reply.value).into_owned())
    }

    fn title(&self, window: Window) -> String {
        self.text(window, self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING)
            .or_else(|| self.text(window, AtomEnum::WM_NAME.into(), AtomEnum::ANY.into()))
            .unwrap_or_default()
    }

    fn pid(&self, window: Window) -> Option<u32> {
        self.numbers(window, self.atoms._NET_WM_PID, AtomEnum::CARDINAL)
            .ok()?
            .first()
            .copied()
    }

    /// Application windows. Without a window manager nobody keeps the list, so any
    /// named top-level window counts.
    fn windows(&self) -> A11yResult<Vec<Window>> {
        let listed = self
            .numbers(self.root, self.atoms._NET_CLIENT_LIST, AtomEnum::WINDOW)
            .map_err(|error| A11yError::internal(format!("X11 window list: {error}")))?;
        if self.has_window_manager() {
            return Ok(listed);
        }
        let tree = self
            .x
            .query_tree(self.root)
            .map_err(lost)?
            .reply()
            .map_err(|error| A11yError::internal(format!("X11 window tree: {error}")))?;
        Ok(tree
            .children
            .into_iter()
            .filter(|window| self.is_shown(*window) && self.pid(*window).is_some())
            .collect())
    }

    /// The screen names a window of its manager, and that window names itself. The note
    /// on the screen alone stays behind when a manager crashes.
    fn has_window_manager(&self) -> bool {
        let named_by = |window| {
            self.numbers(
                window,
                self.atoms._NET_SUPPORTING_WM_CHECK,
                AtomEnum::WINDOW,
            )
            .ok()?
            .first()
            .copied()
        };
        named_by(self.root).is_some_and(|manager| named_by(manager) == Some(manager))
    }

    fn is_shown(&self, window: Window) -> bool {
        self.x
            .get_window_attributes(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|details| details.map_state == MapState::VIEWABLE)
    }

    fn has_state(&self, window: Window, state: Atom) -> bool {
        self.numbers(window, self.atoms._NET_WM_STATE, AtomEnum::ATOM)
            .is_ok_and(|states| states.contains(&state))
    }

    fn bounds(&self, window: Window) -> A11yResult<Rect> {
        let gone = |error: ReplyError| no_window(i64::from(window), error);
        let size = self
            .x
            .get_geometry(window)
            .map_err(lost)?
            .reply()
            .map_err(gone)?;
        let corner = self
            .x
            .translate_coordinates(window, self.root, 0, 0)
            .map_err(lost)?
            .reply()
            .map_err(gone)?;
        Ok(Rect {
            x: i32::from(corner.dst_x),
            y: i32::from(corner.dst_y),
            w: i32::from(size.width),
            h: i32::from(size.height),
        })
    }

    /// The application window that has the user's keyboard, if any.
    fn active(&self) -> Option<Window> {
        let named = self
            .numbers(self.root, self.atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW)
            .ok()
            .and_then(|active| active.first().copied())
            .filter(|window| *window != 0);
        if named.is_some() || self.has_window_manager() {
            return named;
        }
        let focus = self.x.get_input_focus().ok()?.reply().ok()?.focus;
        // 0 is "none" and 1 is "whatever the pointer is over".
        (focus > 1).then(|| self.top_level(focus)).flatten()
    }

    /// The application window `window` is part of.
    fn top_level(&self, window: Window) -> Option<Window> {
        let known = self.windows().ok()?;
        let mut current = window;
        loop {
            if known.contains(&current) {
                return Some(current);
            }
            let tree = self.x.query_tree(current).ok()?.reply().ok()?;
            if tree.parent == 0 || tree.parent == self.root {
                // A window manager's frame around the application window.
                return self.framed(current, &known);
            }
            current = tree.parent;
        }
    }

    fn framed(&self, frame: Window, known: &[Window]) -> Option<Window> {
        let mut waiting = vec![frame];
        while let Some(window) = waiting.pop() {
            let tree = self.x.query_tree(window).ok()?.reply().ok()?;
            for child in tree.children {
                if known.contains(&child) {
                    return Some(child);
                }
                waiting.push(child);
            }
        }
        None
    }

    fn context(&self, window: Window) -> A11yResult<ForegroundContext> {
        let window_bounds = self.bounds(window)?;
        let pid = self.pid(window).unwrap_or_default();
        let (process_name, process_path) = process_names(pid);
        Ok(ForegroundContext {
            hwnd: i64::from(window),
            pid,
            process_name,
            process_path,
            window_title: self.title(window),
            window_bounds,
            monitor_index: 0,
            dpi_scale: 1.0,
            profile_id: None,
            steam_appid: None,
            is_fullscreen: self.has_state(window, self.atoms._NET_WM_STATE_FULLSCREEN),
            is_dwm_composed: false,
        })
    }

    /// Asks the window manager to act on a window.
    fn ask(&self, window: Window, kind: Atom, data: [u32; 5]) -> A11yResult<()> {
        let message = ClientMessageEvent::new(32, window, kind, data);
        self.x
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                message,
            )
            .map_err(lost)?;
        self.x.sync().map_err(|error| {
            A11yError::internal(format!("X11 request for window {window:#x}: {error}"))
        })
    }
}

/// File name and full path of a process's program.
fn process_names(pid: u32) -> (String, String) {
    let path = fs::read_link(format!("/proc/{pid}/exe"))
        .map(|path| {
            path.to_string_lossy()
                .trim_end_matches(" (deleted)")
                .to_owned()
        })
        .unwrap_or_default();
    let name = Path::new(&path).file_name().map_or_else(
        // Another user's program hides its path but not its name.
        || {
            fs::read_to_string(format!("/proc/{pid}/comm"))
                .map_or_else(|_| format!("pid-{pid}"), |name| name.trim().to_owned())
        },
        |name| name.to_string_lossy().into_owned(),
    );
    (name, path)
}

/// This user's browsers, leaving out the helper processes each one starts.
fn browser_processes() -> Vec<u32> {
    use std::os::unix::fs::MetadataExt as _;
    let own_user = fs::metadata("/proc/self").map(|own| own.uid()).ok();
    let Ok(processes) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    processes
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            let folder = format!("/proc/{pid}");
            let same_user = fs::metadata(&folder).ok().map(|owner| owner.uid()) == own_user;
            same_user
                && crate::is_chromium_family(&process_names(*pid).0)
                && fs::read(format!("{folder}/cmdline")).is_ok_and(|line| {
                    // Chrome rewrites a helper's arguments into one text with spaces.
                    let line = String::from_utf8_lossy(&line).replace('\0', " ");
                    !line.trim().is_empty() && !line.contains(" --type=")
                })
        })
        .collect()
}

fn process_context(pid: u32) -> A11yResult<ForegroundContext> {
    let hwnd = PROCESS_WINDOW + i64::from(pid);
    if !Path::new(&format!("/proc/{pid}")).exists() {
        return Err(no_window(hwnd, format!("browser process {pid} has ended")));
    }
    let (process_name, process_path) = process_names(pid);
    Ok(ForegroundContext {
        hwnd,
        pid,
        window_title: format!("{process_name} without a desktop window"),
        process_name,
        process_path,
        window_bounds: Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
        monitor_index: 0,
        dpi_scale: 1.0,
        profile_id: None,
        steam_appid: None,
        is_fullscreen: false,
        is_dwm_composed: false,
    })
}

/// Stands for "nobody is in front": no desktop, or no window has the keyboard.
fn nothing_in_front(title: &str) -> A11yResult<ForegroundContext> {
    let process_path = std::env::current_exe()
        .map_err(|error| A11yError::not_available(format!("read the daemon's own path: {error}")))?
        .display()
        .to_string();
    Ok(ForegroundContext {
        hwnd: NOTHING_IN_FRONT,
        pid: std::process::id(),
        process_name: "linux-host".to_owned(),
        process_path,
        window_title: title.to_owned(),
        window_bounds: Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
        monitor_index: 0,
        dpi_scale: 1.0,
        profile_id: None,
        steam_appid: None,
        is_fullscreen: false,
        is_dwm_composed: false,
    })
}

pub fn current_foreground_context() -> A11yResult<ForegroundContext> {
    let Ok(display) = display() else {
        return nothing_in_front("no desktop on this Linux host");
    };
    match display.active() {
        Some(window) => display.context(window),
        None => nothing_in_front("no window is in front"),
    }
}

pub fn foreground_context(hwnd: i64) -> A11yResult<ForegroundContext> {
    match process_of(hwnd) {
        Some(pid) => process_context(pid),
        None => display()?.context(x_window(hwnd)?),
    }
}

pub fn visible_top_level_window_contexts() -> A11yResult<Vec<ForegroundContext>> {
    let mut contexts = match display() {
        Ok(display) => display
            .windows()?
            .into_iter()
            // A window closed while listing is simply left out.
            .filter_map(|window| display.context(window).ok())
            .filter(|context| !context.window_title.is_empty())
            .collect::<Vec<_>>(),
        Err(_) => Vec::new(),
    };
    for pid in browser_processes() {
        if !contexts.iter().any(|context| context.pid == pid) {
            contexts.extend(process_context(pid));
        }
    }
    Ok(contexts)
}

pub fn top_level_window_hwnd_by_name(name: String) -> A11yResult<Option<i64>> {
    Ok(visible_top_level_window_contexts()?
        .into_iter()
        .find(|context| !name.is_empty() && context.window_title == name)
        .map(|context| context.hwnd))
}

pub(super) fn window_of_process(pid: u32) -> A11yResult<ForegroundContext> {
    visible_top_level_window_contexts()?
        .into_iter()
        .find(|context| context.pid == pid)
        .ok_or_else(|| A11yError::NoForeground {
            detail: format!("process {pid} has no open window"),
        })
}

/// The human's focus only moves here, and only when the caller proved it may.
pub fn focus_window_with_intent(hwnd: i64, intent: ForegroundActivationIntent) -> A11yResult<()> {
    let window = x_window(hwnd)?;
    ensure_human_foreground_allows_focus_change(window_root_identity(hwnd)?, intent.caller())?;
    let display = display()?;
    tracing::info!(
        code = "FOREGROUND_ACTIVATION_INTENT_ACCEPTED",
        caller = intent.caller(),
        intent = intent.reason(),
        hwnd,
        "foreground activation entered explicit-intent guard"
    );
    // 2 = "a tool acting for the user"; window managers do not refuse it.
    display.ask(window, display.atoms._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0])?;
    if !display.has_window_manager() {
        display
            .x
            .set_input_focus(
                x11rb::protocol::xproto::InputFocus::PARENT,
                window,
                x11rb::CURRENT_TIME,
            )
            .map_err(lost)?
            .check()
            .map_err(|error| no_window(hwnd, error))?;
    }
    for _ in 0..50 {
        if display.active() == Some(window) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err(A11yError::internal(format!(
        "the window manager did not bring window {hwnd:#x} to the front within 500 ms"
    )))
}

pub fn is_window_minimized(hwnd: i64) -> A11yResult<bool> {
    if process_of(hwnd).is_some() {
        return foreground_context(hwnd).map(|_| false);
    }
    let window = x_window(hwnd)?;
    let display = display()?;
    display.bounds(window)?;
    Ok(display.has_state(window, display.atoms._NET_WM_STATE_HIDDEN))
}

pub fn is_window_visible(hwnd: i64) -> A11yResult<bool> {
    if process_of(hwnd).is_some() {
        return foreground_context(hwnd).map(|_| false);
    }
    let window = x_window(hwnd)?;
    let display = display()?;
    display.bounds(window)?;
    Ok(display.is_shown(window) || display.has_state(window, display.atoms._NET_WM_STATE_HIDDEN))
}

pub fn millis_since_last_input() -> A11yResult<u64> {
    let display = display()?;
    let info = display
        .x
        .screensaver_query_info(display.root)
        .map_err(lost)?
        .reply()
        .map_err(|error| A11yError::not_available(format!("X11 idle time: {error}")))?;
    Ok(u64::from(info.ms_since_user_input))
}

pub fn top_level_root_hwnd(hwnd: i64) -> A11yResult<i64> {
    if process_of(hwnd).is_some() {
        return foreground_context(hwnd).map(|context| context.hwnd);
    }
    let window = x_window(hwnd)?;
    let display = display()?;
    display.bounds(window)?;
    Ok(i64::from(display.top_level(window).unwrap_or(window)))
}

pub fn is_top_level_window(hwnd: i64) -> A11yResult<bool> {
    Ok(top_level_root_hwnd(hwnd)? == hwnd)
}

pub fn window_root_identity(hwnd: i64) -> A11yResult<WindowRootIdentity> {
    let root_hwnd = top_level_root_hwnd(hwnd)?;
    Ok(WindowRootIdentity {
        root_hwnd,
        pid: foreground_context(root_hwnd)?.pid,
    })
}

pub fn foreground_root_identity() -> A11yResult<WindowRootIdentity> {
    let context = current_foreground_context()?;
    Ok(WindowRootIdentity {
        root_hwnd: context.hwnd,
        pid: context.pid,
    })
}

pub fn window_root_identity_at_point(x: i32, y: i32) -> A11yResult<WindowRootIdentity> {
    let display = display()?;
    let nothing = || A11yError::NoForeground {
        detail: format!("no window at {x},{y}"),
    };
    // Children are listed from the bottom up, so the last hit is the one on top.
    let tree = display
        .x
        .query_tree(display.root)
        .map_err(lost)?
        .reply()
        .map_err(|error| A11yError::internal(format!("X11 window tree: {error}")))?;
    let top = tree
        .children
        .into_iter()
        .rev()
        .find(|window| {
            display.is_shown(*window)
                && display.bounds(*window).is_ok_and(|area| {
                    x >= area.x && y >= area.y && x < area.x + area.w && y < area.y + area.h
                })
        })
        .ok_or_else(nothing)?;
    let window = display.top_level(top).ok_or_else(nothing)?;
    window_root_identity(i64::from(window))
}

/// A fullscreen window in front is treated like a game or presentation on Windows.
pub fn human_notification_state() -> A11yResult<HumanNotificationState> {
    Ok(if current_foreground_context()?.is_fullscreen {
        HumanNotificationState::Busy
    } else {
        HumanNotificationState::AcceptsNotifications
    })
}

pub fn ensure_human_foreground_allows_focus_change(
    target: WindowRootIdentity,
    caller: &'static str,
) -> A11yResult<WindowRootIdentity> {
    let front = foreground_root_identity()?;
    if front != target && human_notification_state()?.protects_foreground() {
        return Err(A11yError::HumanFullscreenForeground {
            detail: format!(
                "code={} caller={caller} human_foreground_root_hwnd={:#x} target_root_hwnd={:#x}; Synapse never takes focus from a fullscreen app. Use a background route or wait until the human leaves it.",
                synapse_core::error_codes::ACTION_HUMAN_FULLSCREEN_FOREGROUND,
                front.root_hwnd,
                target.root_hwnd,
            ),
        });
    }
    Ok(front)
}

pub fn close_window(hwnd: i64) -> A11yResult<()> {
    let window = x_window(hwnd)?;
    let display = display()?;
    display.bounds(window)?;
    if display.has_window_manager() {
        return display.ask(window, display.atoms._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]);
    }
    let message = ClientMessageEvent::new(
        32,
        window,
        display.atoms.WM_PROTOCOLS,
        [display.atoms.WM_DELETE_WINDOW, 0, 0, 0, 0],
    );
    display
        .x
        .send_event(false, window, EventMask::NO_EVENT, message)
        .map_err(lost)?
        .check()
        .map_err(|error| no_window(hwnd, error))
}

/// Result of a background-safe window move or resize.
#[derive(Clone, Copy, Debug)]
pub struct WindowBoundsOutcome {
    /// Where the window ended up.
    pub actual: Rect,
    pub minimized: bool,
}

/// Moves or resizes a window without bringing it forward.
pub fn set_window_bounds(
    hwnd: i64,
    x: Option<i32>,
    y: Option<i32>,
    width: Option<i32>,
    height: Option<i32>,
) -> A11yResult<WindowBoundsOutcome> {
    let window = x_window(hwnd)?;
    let display = display()?;
    let size = |value: Option<i32>| {
        value
            .map(|value| {
                u32::try_from(value)
                    .ok()
                    .filter(|value| *value > 0)
                    .ok_or_else(|| {
                        A11yError::internal(format!(
                            "set_window_bounds: requested size must be positive, got {value}"
                        ))
                    })
            })
            .transpose()
    };
    // A window manager places the frame, while every position here is that of the
    // contents, so what is read back can be asked for again.
    let frame = display
        .numbers(window, display.atoms._NET_FRAME_EXTENTS, AtomEnum::CARDINAL)
        .unwrap_or_default();
    let side = |index: usize| {
        frame
            .get(index)
            .and_then(|side| i32::try_from(*side).ok())
            .unwrap_or_default()
    };
    let wanted = ConfigureWindowAux {
        x: x.map(|x| x - side(0)),
        y: y.map(|y| y - side(2)),
        width: size(width)?,
        height: size(height)?,
        ..ConfigureWindowAux::default()
    };
    display
        .x
        .configure_window(window, &wanted)
        .map_err(lost)?
        .check()
        .map_err(|error| no_window(hwnd, error))?;
    // A window manager applies the change in its own time: wait until it holds still.
    let mut actual = display.bounds(window)?;
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(25));
        let now = display.bounds(window)?;
        let done = [(x, now.x), (y, now.y), (width, now.w), (height, now.h)]
            .iter()
            .all(|(wanted, now)| wanted.is_none_or(|wanted| wanted == *now));
        if done {
            actual = now;
            break;
        }
        actual = now;
    }
    Ok(WindowBoundsOutcome {
        actual,
        minimized: display.has_state(window, display.atoms._NET_WM_STATE_HIDDEN),
    })
}

// The number lives on the window itself, so it goes away with the window and a later
// window that reuses the id starts clean.
pub fn chrome_window_id(hwnd: i64) -> A11yResult<Option<i64>> {
    foreground_context(hwnd)?;
    if process_of(hwnd).is_some() {
        return Ok(None);
    }
    let display = display()?;
    let window = x_window(hwnd)?;
    Ok(display
        .numbers(
            window,
            display.atoms._SYNAPSE_CHROME_WINDOW_ID,
            AtomEnum::CARDINAL,
        )
        .map_err(|error| no_window(hwnd, error))?
        .first()
        .map(|id| i64::from(*id)))
}

pub fn remember_chrome_window_id(hwnd: i64, id: i64) -> A11yResult<()> {
    let number = u32::try_from(id)
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| A11yError::internal("Chrome window identity must be a positive number"))?;
    match chrome_window_id(hwnd)? {
        Some(previous) if previous == id => return Ok(()),
        Some(previous) => {
            return Err(A11yError::internal(format!(
                "window {hwnd:#x} is already Chrome window {previous}, not {id}"
            )));
        }
        None => {}
    }
    // A windowless browser may hold several Chrome windows under its one id, so no
    // single number can be pinned to it.
    if process_of(hwnd).is_some() {
        return Ok(());
    }
    let display = display()?;
    display
        .x
        .change_property32(
            PropMode::REPLACE,
            x_window(hwnd)?,
            display.atoms._SYNAPSE_CHROME_WINDOW_ID,
            AtomEnum::CARDINAL,
            &[number],
        )
        .map_err(lost)?
        .check()
        .map_err(|error| no_window(hwnd, error))
}

pub fn forget_chrome_window_id(hwnd: i64, expected: i64) -> A11yResult<()> {
    if chrome_window_id(hwnd)? != Some(expected) {
        return Ok(());
    }
    let display = display()?;
    display
        .x
        .delete_property(x_window(hwnd)?, display.atoms._SYNAPSE_CHROME_WINDOW_ID)
        .map_err(lost)?
        .check()
        .map_err(|error| no_window(hwnd, error))
}

pub fn focused_window() -> A11yResult<UIElement> {
    Err(A11yError::internal(
        "windows have no element handle on Linux; use snapshot_focused_window",
    ))
}

pub fn window_from_hwnd(_hwnd: i64) -> A11yResult<UIElement> {
    Err(A11yError::internal(
        "windows have no element handle on Linux; use snapshot_window_from_hwnd",
    ))
}

pub fn window_for_process(_pid: u32) -> A11yResult<UIElement> {
    Err(A11yError::internal(
        "windows have no element handle on Linux; use snapshot_window_for_process",
    ))
}
