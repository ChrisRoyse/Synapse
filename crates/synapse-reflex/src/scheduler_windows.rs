//! Windows wake source for the reflex scheduler tick.
//!
//! A plain wait on a high-resolution timer, at normal priority. It used to spin on a
//! core at real-time priority, above mouse and keyboard input, for as long as a reflex
//! ran. Never buy a tighter wake that way: the user's pointer stutters. A 1 ms tick
//! arrives after about 1.5 ms instead.

use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE,
            SetWaitableTimerEx, TIMER_ALL_ACCESS, WaitForSingleObject,
        },
    },
    core::PCWSTR,
};

pub struct WindowsHighResolutionTimer {
    timer: HANDLE,
}

impl WindowsHighResolutionTimer {
    pub fn start(target_interval: Duration) -> Result<Self, String> {
        // SAFETY: Null security attributes/name create a private unnamed timer.
        // The returned handle is owned by this guard and closed in Drop.
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .map_err(|error| format!("CreateWaitableTimerExW high-resolution failed: {error}"))?;

        // Arm once at startup so a host that cannot honour the requested
        // interval fails here, on the constructor, rather than on the first
        // tick. `wait_until` re-arms per wait.
        if let Err(error) = arm_timer(timer, target_interval) {
            // SAFETY: `timer` is the handle created above and is owned here on
            // this path; nothing else can observe it.
            let _ = unsafe { CloseHandle(timer) };
            return Err(error);
        }

        Ok(Self { timer })
    }

    pub fn wait_until(&self, deadline: Instant) -> Result<(), String> {
        let wait = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or(Duration::ZERO);
        // At or past the deadline: the tick is late and runs now.
        if wait.is_zero() {
            return Ok(());
        }
        arm_timer(self.timer, wait)?;
        // SAFETY: self.timer is a live waitable timer handle owned by this guard.
        let result = unsafe { WaitForSingleObject(self.timer, INFINITE) };
        if result != WAIT_OBJECT_0 {
            return Err(format!(
                "WaitForSingleObject on scheduler timer returned {result:?}"
            ));
        }
        Ok(())
    }
}

impl Drop for WindowsHighResolutionTimer {
    fn drop(&mut self) {
        // SAFETY: the handle was acquired by this guard and is dropped once.
        let _ = unsafe { CloseHandle(self.timer) };
    }
}

fn duration_100ns(duration: Duration) -> i64 {
    let ticks = duration.as_nanos() / 100;
    i64::try_from(ticks).unwrap_or(i64::MAX)
}

fn arm_timer(timer: HANDLE, duration: Duration) -> Result<(), String> {
    let due_time = -duration_100ns(duration);
    // SAFETY: timer is a valid waitable timer handle, due_time points to a
    // live i64 for the duration of the call, and no APC callback is used.
    unsafe { SetWaitableTimerEx(timer, &raw const due_time, 0, None, None, None, 0) }
        .map_err(|error| format!("SetWaitableTimerEx one-shot failed: {error}"))
}
