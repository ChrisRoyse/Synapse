//! Tells Synapse when another window comes to the front or changes its title.

use std::{
    sync::atomic::{AtomicUsize, Ordering},
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tokio::sync::mpsc::UnboundedSender;
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, CreateWindowAux,
            EventMask, Window, WindowClass,
        },
    },
};

use super::windows::{self, Display};
use crate::{
    A11yError, A11yResult, AccessibleEvent, AccessibleEventKind, ComApartmentKind,
    UiaWorkerReadback, WinEventHookReadback, WinEventSubscriptionShutdownReport,
};

/// Watchers that did not end in time and are left to the end of the process.
static LEFT_RUNNING: AtomicUsize = AtomicUsize::new(0);

pub struct WinEventSubscription {
    readback: WinEventHookReadback,
    watcher: Option<JoinHandle<()>>,
    /// A message to this window wakes the watcher so it can end.
    mailbox: Window,
}

impl WinEventSubscription {
    pub const fn readback(&self) -> &WinEventHookReadback {
        &self.readback
    }

    pub fn shutdown_checked(
        mut self,
        timeout: Duration,
        reason: &'static str,
    ) -> WinEventSubscriptionShutdownReport {
        let mut failures = Vec::new();
        let wake_sent = match wake(self.mailbox) {
            Ok(()) => true,
            Err(error) => {
                failures.push(error.to_string());
                false
            }
        };
        let deadline = Instant::now() + timeout;
        let watcher = self.watcher.take();
        let ended = watcher.is_none_or(|watcher| {
            while !watcher.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            watcher.is_finished() && watcher.join().is_ok()
        });
        if !ended {
            LEFT_RUNNING.fetch_add(1, Ordering::Relaxed);
            failures.push(format!("the window watcher did not end within {timeout:?}"));
        }
        WinEventSubscriptionShutdownReport {
            reason,
            thread_id: 0,
            hook_count: 0,
            stop_requested: true,
            stop_wake_sent: wake_sent,
            sender_disconnected: ended,
            subscription_slot_released: ended,
            thread_owner_present: true,
            thread_terminal: ended,
            thread_joined: ended,
            thread_exit_report_received: ended,
            unregister_attempted: 0,
            unregister_succeeded: 0,
            unregister_failed_event_ids: Vec::new(),
            exact_owner_retained: !ended,
            failures,
        }
    }
}

pub fn retained_live_owner_count() -> usize {
    LEFT_RUNNING.load(Ordering::Relaxed)
}

fn wake(mailbox: Window) -> A11yResult<()> {
    let failed = |error: String| A11yError::internal(format!("wake the window watcher: {error}"));
    let display = windows::connect()?;
    let message = ClientMessageEvent::new(32, mailbox, display.atoms.WM_STATE, [0; 5]);
    display
        .x
        .send_event(false, mailbox, EventMask::NO_EVENT, message)
        .map_err(|error| failed(error.to_string()))?
        .check()
        .map_err(|error| failed(error.to_string()))
}

pub fn subscribe_win_events(
    sender: UnboundedSender<AccessibleEvent>,
) -> A11yResult<WinEventSubscription> {
    // Its own connection: waiting for events must not block other requests.
    let display = windows::connect()?;
    let failed = |error: String| A11yError::internal(format!("watch X11 windows: {error}"));
    let mailbox = display
        .x
        .generate_id()
        .map_err(|error| failed(error.to_string()))?;
    display
        .x
        .create_window(
            0,
            mailbox,
            display.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )
        .map_err(|error| failed(error.to_string()))?
        .check()
        .map_err(|error| failed(error.to_string()))?;
    listen(&display, display.root);
    display
        .x
        .flush()
        .map_err(|error| failed(error.to_string()))?;
    let watcher = std::thread::Builder::new()
        .name("synapse-window-watcher".to_owned())
        .spawn(move || watch(&display, mailbox, &sender))
        .map_err(|error| failed(error.to_string()))?;
    Ok(WinEventSubscription {
        readback: WinEventHookReadback {
            thread_id: 0,
            apartment: ComApartmentKind::Unsupported,
            hook_count: 0,
            event_ids: Vec::new(),
        },
        watcher: Some(watcher),
        mailbox,
    })
}

fn listen(display: &Display, window: Window) {
    let wanted = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
    // A window can close before this arrives; then there is nothing to watch.
    if let Ok(request) = display.x.change_window_attributes(window, &wanted) {
        request.ignore_error();
    }
}

fn watch(display: &Display, mailbox: Window, sender: &UnboundedSender<AccessibleEvent>) {
    let mut seq = 0;
    let mut front = None;
    while let Ok(event) = display.x.wait_for_event() {
        let kind = match event {
            Event::ClientMessage(message) if message.window == mailbox => return,
            Event::PropertyNotify(change)
                if change.window == display.root
                    && change.atom == display.atoms._NET_ACTIVE_WINDOW =>
            {
                AccessibleEventKind::ForegroundChanged
            }
            Event::PropertyNotify(change)
                if Some(i64::from(change.window)) == front
                    && change.atom == display.atoms._NET_WM_NAME =>
            {
                AccessibleEventKind::NameChanged
            }
            _ => continue,
        };
        let Ok(context) = windows::current_foreground_context() else {
            continue;
        };
        if kind == AccessibleEventKind::ForegroundChanged {
            if front == Some(context.hwnd) {
                continue;
            }
            front = Some(context.hwnd);
            if let Ok(window) = Window::try_from(context.hwnd)
                && window > 1
            {
                listen(display, window);
                let _ = display.x.flush();
            }
        }
        seq += 1;
        let sent = sender.send(AccessibleEvent {
            seq,
            at_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |now| u64::try_from(now.as_millis()).unwrap_or(u64::MAX)),
            window_id: context.hwnd,
            element_id: None,
            kind,
            name: Some(context.window_title),
            value: None,
        });
        if sent.is_err() {
            return;
        }
    }
    tracing::warn!(
        code = "X11_EVENTS_LOST",
        "the X11 connection ended; window changes are no longer noticed"
    );
}

pub fn uia_worker_readback() -> A11yResult<UiaWorkerReadback> {
    Err(A11yError::not_available(
        "Linux reads elements without a UI Automation worker",
    ))
}
