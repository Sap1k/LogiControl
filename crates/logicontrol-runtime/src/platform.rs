// SPDX-License-Identifier: GPL-3.0-or-later

//! Win32 pieces of the runtime: the performance counter, the high-resolution
//! waitable timer, and thread priority (MMCSS). Nothing here touches HID.

use crate::core::DEADLINE_GUARD;
use crate::timer::{TickTimer, TimerWaker, WaitOutcome};
use logicontrol_common::{Clock, Micros};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AVRT_PRIORITY_CRITICAL, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    AvSetMmThreadPriority, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer,
    CreateEventW, CreateWaitableTimerExW, GetCurrentThread, INFINITE, SetEvent, SetThreadPriority,
    SetWaitableTimer, THREAD_PRIORITY, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_HIGHEST,
    TIMER_ALL_ACCESS, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::w;

/// `QueryPerformanceFrequency`, ticks per second.
pub(crate) fn qpc_frequency() -> Option<i64> {
    let mut frequency = 0i64;
    // SAFETY: the out-pointer refers to a live, writable local.
    unsafe { QueryPerformanceFrequency(&mut frequency) }.ok()?;
    Some(frequency)
}

/// `QueryPerformanceCounter`, in ticks.
pub(crate) fn qpc_counter() -> Option<i64> {
    let mut counter = 0i64;
    // SAFETY: the out-pointer refers to a live, writable local.
    unsafe { QueryPerformanceCounter(&mut counter) }.ok()?;
    Some(counter)
}

/// Takes ownership of a handle returned by a `Create*` call. `std`'s
/// [`OwnedHandle`] closes it on drop and is `Send + Sync`.
fn own(handle: HANDLE) -> OwnedHandle {
    // SAFETY: `handle` was just returned by a successful Create* call, is not
    // owned by anything else, and is closed exactly once by `OwnedHandle`.
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// The production [`TickTimer`]: a high-resolution waitable timer armed
/// `deadline - DEADLINE_GUARD`, followed by a spin on the clock until the
/// deadline, as the legacy runtime did. Wakes come through an auto-reset event.
pub struct Win32TickTimer {
    timer: OwnedHandle,
    event: Arc<OwnedHandle>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for Win32TickTimer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Win32TickTimer").finish_non_exhaustive()
    }
}

impl Win32TickTimer {
    /// Creates the timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`, Windows 10
    /// 1803 or later) and the wake event.
    pub fn new(clock: Arc<dyn Clock>) -> windows::core::Result<Self> {
        // SAFETY: no attributes and no name; the returned handle is owned below.
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                windows::core::PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }?;
        let timer = own(timer);
        // SAFETY: an unnamed auto-reset event, initially non-signalled; owned below.
        let event = unsafe { CreateEventW(None, false, false, windows::core::PCWSTR::null()) }?;
        Ok(Self {
            timer,
            event: Arc::new(own(event)),
            clock,
        })
    }
}

impl TickTimer for Win32TickTimer {
    fn wait(&mut self, deadline: Option<Micros>) -> WaitOutcome {
        let Some(deadline) = deadline else {
            // SAFETY: the event handle is valid for the lifetime of `self`.
            let _ = unsafe { WaitForSingleObject(raw(&self.event), INFINITE) };
            return WaitOutcome::Woken;
        };
        let remaining = deadline.0.saturating_sub(self.clock.now().0);
        if remaining > 0 {
            let due_micros = (remaining - DEADLINE_GUARD.0).max(1);
            // Negative = relative, in 100 ns units.
            let due = due_micros.saturating_mul(-10);
            // SAFETY: valid timer handle; `due` outlives the call; no APC routine.
            let armed = unsafe { SetWaitableTimer(raw(&self.timer), &due, 0, None, None, false) };
            if armed.is_ok() {
                let handles = [raw(&self.event), raw(&self.timer)];
                // SAFETY: both handles are valid for the duration of the wait.
                let signalled = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                if signalled == WAIT_OBJECT_0 {
                    // SAFETY: valid timer handle.
                    let _ = unsafe { CancelWaitableTimer(raw(&self.timer)) };
                    return WaitOutcome::Woken;
                }
            }
            // If arming failed we fall through and spin: late is safer than early.
        }
        while self.clock.now() < deadline {
            for _ in 0..16 {
                std::hint::spin_loop();
            }
        }
        WaitOutcome::Elapsed
    }

    fn waker(&self) -> TimerWaker {
        let event = Arc::clone(&self.event);
        Arc::new(move || {
            // SAFETY: the Arc keeps the event handle open while any waker exists.
            let _ = unsafe { SetEvent(raw(&event)) };
        })
    }
}

/// Reverts the MMCSS registration when dropped.
#[derive(Debug)]
pub(crate) struct MmcssRegistration(HANDLE);

impl Drop for MmcssRegistration {
    fn drop(&mut self) {
        // SAFETY: the handle came from AvSetMmThreadCharacteristicsW on this thread
        // and is reverted once, on the same thread (the guard never leaves it).
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

fn set_current_thread_priority(priority: THREAD_PRIORITY) -> windows::core::Result<()> {
    // SAFETY: GetCurrentThread returns a pseudo-handle valid on the calling thread.
    unsafe { SetThreadPriority(GetCurrentThread(), priority) }
}

/// Raises the calling thread to `THREAD_PRIORITY_HIGHEST` and joins the MMCSS
/// "Games" task at critical priority (legacy runtime thread setup). MMCSS
/// failure is not fatal; its error text is returned for a one-time report.
pub(crate) fn raise_runtime_priority() -> (Option<MmcssRegistration>, Option<String>) {
    let _ = set_current_thread_priority(THREAD_PRIORITY_HIGHEST);
    let mut task_index = 0u32;
    // SAFETY: static wide string; the out-pointer refers to a live local.
    match unsafe { AvSetMmThreadCharacteristicsW(w!("Games"), &mut task_index) } {
        Ok(handle) => {
            // SAFETY: `handle` is the registration just returned for this thread.
            let _ = unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_CRITICAL) };
            (Some(MmcssRegistration(handle)), None)
        }
        Err(error) => (
            None,
            Some(format!("AvSetMmThreadCharacteristicsW failed: {error}")),
        ),
    }
}

/// Raises the calling thread to `THREAD_PRIORITY_ABOVE_NORMAL` (HID writer).
pub(crate) fn raise_writer_priority() {
    let _ = set_current_thread_priority(THREAD_PRIORITY_ABOVE_NORMAL);
}
