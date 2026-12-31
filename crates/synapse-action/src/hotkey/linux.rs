//! The emergency-stop key on Linux: a system-wide X11 key grab.

use std::{
    thread::JoinHandle,
    time::{Duration, Instant},
};

use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode,
            ModMask, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
};

use super::{
    OperatorHotkeyHookThreadReport, OperatorHotkeyKernelReport, OperatorHotkeyShutdownReport,
    OperatorHotkeyStopReport, OperatorHotkeyThreadOwnersReport, OperatorHotkeyWakeMessageReport,
    OperatorHotkeyWakeObservationReport, OperatorHotkeyWorkerThreadReport,
    OperatorPanicSafetyToken,
};
use crate::{ActionError, ActionResult};

pub struct OperatorHotkeyGuard {
    watcher: Option<JoinHandle<()>>,
    /// A message to this window ends the watcher.
    mailbox: Window,
}

fn failed(what: &str, error: impl std::fmt::Display) -> ActionError {
    ActionError::BackendUnavailable {
        detail: format!("emergency-stop key on Linux: {what}: {error}"),
    }
}

/// The key of `Ctrl+Alt+Shift+<A-Z|0-9>`, in lower case.
fn configured_key() -> ActionResult<(char, String)> {
    let configured = std::env::var(super::OPERATOR_HOTKEY_ENV)
        .or_else(|_| std::env::var(super::OPERATOR_HOTKEY_COMPAT_ENV))
        .unwrap_or_else(|_| super::DEFAULT_OPERATOR_HOTKEY.to_owned())
        .to_ascii_lowercase();
    let mut parts = configured.split('+').map(str::trim).collect::<Vec<_>>();
    let has_all = [&["ctrl", "control"][..], &["alt"], &["shift"]]
        .iter()
        .all(|names| {
            let found = parts.iter().position(|part| names.contains(part));
            found.map(|index| parts.remove(index)).is_some()
        });
    match parts.as_slice() {
        [key] if has_all && key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => {
            Ok((char::from(key.as_bytes()[0]), configured.clone()))
        }
        _ => Err(failed(
            super::OPERATOR_HOTKEY_ENV,
            format!("must be Ctrl+Alt+Shift+<A-Z|0-9>, got {configured:?}"),
        )),
    }
}

fn keycode(x: &RustConnection, key: char) -> ActionResult<u8> {
    let setup = x.setup();
    let (first, last) = (setup.min_keycode, setup.max_keycode);
    let map = x
        .get_keyboard_mapping(first, last - first + 1)
        .map_err(|error| failed("read the keyboard", error))?
        .reply()
        .map_err(|error| failed("read the keyboard", error))?;
    // For letters and digits the key symbol is the character itself.
    let wanted = u32::from(key);
    map.keysyms
        .chunks(usize::from(map.keysyms_per_keycode).max(1))
        .position(|symbols| symbols.contains(&wanted))
        .and_then(|index| u8::try_from(usize::from(first) + index).ok())
        .ok_or_else(|| failed("read the keyboard", format!("no key types {key:?}")))
}

/// # Errors
///
/// Returns an error when there is no X11 display or another program owns the key.
pub fn install_operator_hotkey<F>(handler: F) -> ActionResult<OperatorHotkeyGuard>
where
    F: Fn(OperatorPanicSafetyToken) + Send + 'static,
{
    let (key, label) = configured_key()?;
    let (x, screen) =
        x11rb::connect(None).map_err(|error| failed("no X11 display to listen on", error))?;
    let root = x.setup().roots[screen].root;
    let code = keycode(&x, key)?;
    let chord = ModMask::CONTROL | ModMask::SHIFT | ModMask::M1;
    // Caps Lock and Num Lock count as held keys, so each mix needs its own grab.
    for locks in [
        ModMask::from(0_u16),
        ModMask::LOCK,
        ModMask::M2,
        ModMask::LOCK | ModMask::M2,
    ] {
        x.grab_key(
            false,
            root,
            chord | locks,
            code,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .map_err(|error| failed("claim the key", error))?
        .check()
        .map_err(|error| {
            failed(
                "claim the key",
                format!("another program already uses {label}: {error}"),
            )
        })?;
    }
    let mailbox = x
        .generate_id()
        .map_err(|error| failed("create its window", error))?;
    x.create_window(
        0,
        mailbox,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new(),
    )
    .map_err(|error| failed("create its window", error))?
    .check()
    .map_err(|error| failed("create its window", error))?;
    let watcher = std::thread::Builder::new()
        .name("synapse-operator-hotkey".to_owned())
        .spawn(move || watch(&x, mailbox, &handler))
        .map_err(|error| failed("start its thread", error))?;
    tracing::info!(
        component = "operator_hotkey",
        hotkey = %label,
        "operator hotkey registered with X11"
    );
    Ok(OperatorHotkeyGuard {
        watcher: Some(watcher),
        mailbox,
    })
}

fn watch(x: &RustConnection, mailbox: Window, handler: &impl Fn(OperatorPanicSafetyToken)) {
    loop {
        match x.wait_for_event() {
            Ok(Event::KeyPress(_)) => {
                // Published before anything else, so running actions stop at once.
                let token = super::request_operator_panic_interrupt();
                let handled =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(token)));
                if handled.is_err() {
                    super::record_operator_panic_safety_incident();
                    tracing::error!(
                        code = synapse_core::error_codes::SAFETY_OPERATOR_HOTKEY_FIRED,
                        component = "operator_hotkey",
                        "operator hotkey handler panicked"
                    );
                }
            }
            Ok(Event::ClientMessage(message)) if message.window == mailbox => return,
            Ok(_) => {}
            Err(error) => {
                super::set_operator_hotkey_status(super::OperatorHotkeyStatus::Unavailable);
                tracing::error!(
                    component = "operator_hotkey",
                    %error,
                    "the X11 connection ended; the emergency-stop key no longer works"
                );
                return;
            }
        }
    }
}

fn wake(mailbox: Window) -> Result<(), String> {
    let (x, _) = x11rb::connect(None).map_err(|error| error.to_string())?;
    let message = ClientMessageEvent::new(32, mailbox, AtomEnum::STRING, [0; 5]);
    x.send_event(false, mailbox, EventMask::NO_EVENT, message)
        .map_err(|error| error.to_string())?
        .check()
        .map_err(|error| error.to_string())
}

impl OperatorHotkeyGuard {
    /// Releases the key and ends its thread.
    pub fn shutdown_checked(
        &mut self,
        timeout: Duration,
        reason: &'static str,
    ) -> OperatorHotkeyShutdownReport {
        let deadline = Instant::now() + timeout;
        let mut failures = Vec::new();
        let watcher = self.watcher.take();
        let before = watcher
            .as_ref()
            .is_some_and(|watcher| !watcher.is_finished());
        let sent = before
            && wake(self.mailbox)
                .map_err(|error| failures.push(format!("wake the hotkey thread: {error}")))
                .is_ok();
        let ended = watcher.is_none_or(|watcher| {
            while !watcher.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            watcher.is_finished() && watcher.join().is_ok()
        });
        if !ended {
            failures.push(format!("the hotkey thread did not end within {timeout:?}"));
        }
        OperatorHotkeyShutdownReport {
            reason,
            owner_id: 0,
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            stop: OperatorHotkeyStopReport {
                stop_requested: true,
                signal_sender_cleared: ended,
                install_slot_released: ended,
            },
            wake_observation: OperatorHotkeyWakeObservationReport {
                hook_owner_observed_live_before_wake: before,
                hook_owner_observed_live_after_wake: !ended,
            },
            wake_message: OperatorHotkeyWakeMessageReport {
                wake_message_attempted: before,
                wake_message_sent: sent,
            },
            // The grab belongs to the thread's connection and ends with it.
            kernel: OperatorHotkeyKernelReport {
                low_level_hook_was_installed: Some(false),
                low_level_hook_unregistered: None,
                register_hotkey_backup_was_registered: Some(true),
                register_hotkey_backup_unregistered: Some(ended),
                kernel_owners_released: ended,
            },
            threads: OperatorHotkeyThreadOwnersReport {
                hook: OperatorHotkeyHookThreadReport {
                    hook_thread_terminal: ended,
                    hook_thread_joined: ended,
                },
                worker: OperatorHotkeyWorkerThreadReport {
                    worker_thread_terminal: ended,
                    worker_thread_joined: ended,
                },
            },
            failures,
        }
    }
}

impl Drop for OperatorHotkeyGuard {
    fn drop(&mut self) {
        if self.watcher.is_some() {
            let _ = wake(self.mailbox);
        }
    }
}

pub const fn install_unwind_report() -> Option<OperatorHotkeyShutdownReport> {
    None
}

pub const fn install_unwind_retained_live_owner() -> bool {
    false
}
