// SPDX-License-Identifier: GPL-3.0-or-later

use super::handles::{Event, OwnedHandle, last_error, open_device, wait_millis, win32_code};
use crate::api::{HidDeviceInfo, HidError, HidTransport, HidTransportFactory};
use crate::error::{AbortCause, map_aborted_io};
use crate::guard::check_hardware_access;
use crate::report::validate_output_report;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Devices::HumanInterfaceDevice::HidD_SetOutputReport;
use windows::Win32::Foundation::{
    ERROR_IO_PENDING, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, WriteFile};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// Opens output handles on real devices (port of `WindowsHidTransport.OpenForOutput`).
#[derive(Copy, Clone, Debug, Default)]
pub struct Win32HidTransportFactory;

impl Win32HidTransportFactory {
    /// Creates the factory. No device is touched until a transport is opened.
    pub fn new() -> Self {
        Self
    }

    /// Opens the concrete transport: `CreateFileW` with `GENERIC_WRITE`,
    /// shared read/write, `FILE_FLAG_OVERLAPPED`.
    pub fn open(&self, device: &HidDeviceInfo) -> Result<Win32HidTransport, HidError> {
        check_hardware_access()?;
        let file = open_device(&device.path, GENERIC_WRITE.0, FILE_FLAG_OVERLAPPED)?;
        let raw = RawHandle(file.raw());
        Ok(Win32HidTransport {
            device: device.clone(),
            raw,
            write_event: Event::manual_reset()?,
            shared: Arc::new(Shared {
                file: Mutex::new(Some(file)),
                cancel_generation: AtomicU64::new(0),
            }),
        })
    }
}

impl HidTransportFactory for Win32HidTransportFactory {
    fn open_for_output(&self, device: &HidDeviceInfo) -> Result<Box<dyn HidTransport>, HidError> {
        Ok(Box::new(self.open(device)?))
    }
}

/// State shared between a transport and its cancellers.
#[derive(Debug)]
struct Shared {
    /// The owned handle. `None` after the transport is dropped, so a canceller
    /// that outlives the transport never touches a closed (or reused) handle.
    file: Mutex<Option<OwnedHandle>>,
    /// Bumped by every canceller call; an operation that sees it change knows
    /// that an `ERROR_OPERATION_ABORTED` was caused by this process.
    cancel_generation: AtomicU64,
}

impl Shared {
    fn cancel_all(&self) {
        let file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = file.as_ref() {
            self.cancel_generation.fetch_add(1, Ordering::SeqCst);
            // SAFETY: the handle is valid while the lock holds it in `Some`;
            // CancelIoEx with no OVERLAPPED cancels every pending operation
            // this process issued on it.
            let _ = unsafe { CancelIoEx(file.raw(), None) };
        }
    }
}

/// A copy of the transport's handle for use without the lock. Only the
/// transport's own drop closes it, and drop needs `&mut self`, so it is valid
/// for every `&self`/`&mut self` method.
#[derive(Copy, Clone, Debug)]
struct RawHandle(HANDLE);

// SAFETY: a kernel handle value may be used from any thread.
unsafe impl Send for RawHandle {}

/// An open output handle (port of `WindowsHidTransport`).
///
/// Mode switching ([`set_output_report`](HidTransport::set_output_report))
/// uses `HidD_SetOutputReport`; force feedback
/// ([`write_output_report`](HidTransport::write_output_report)) uses an
/// overlapped `WriteFile` bounded by a timeout. The two paths are separate
/// functions and never substitute for one another. Dropping the transport
/// cancels in-flight I/O and closes the handle.
#[derive(Debug)]
pub struct Win32HidTransport {
    device: HidDeviceInfo,
    raw: RawHandle,
    write_event: Event,
    shared: Arc<Shared>,
}

impl Win32HidTransport {
    fn abort_cause(&self, generation: u64, timed_out: bool) -> AbortCause {
        if timed_out {
            AbortCause::TimedOut
        } else if self.shared.cancel_generation.load(Ordering::SeqCst) != generation {
            AbortCause::Cancelled
        } else {
            AbortCause::External
        }
    }
}

impl HidTransport for Win32HidTransport {
    fn device(&self) -> &HidDeviceInfo {
        &self.device
    }

    fn set_output_report(&mut self, report: &[u8]) -> Result<(), HidError> {
        validate_output_report(report, &self.device)?;
        let generation = self.shared.cancel_generation.load(Ordering::SeqCst);
        let length = u32::try_from(report.len())
            .map_err(|_| HidError::InvalidData("report too long".to_owned()))?;
        // SAFETY: the handle is valid (see RawHandle); `report` is readable for
        // `length` bytes for the duration of this synchronous call.
        let sent = unsafe { HidD_SetOutputReport(self.raw.0, report.as_ptr().cast(), length) };
        if sent {
            Ok(())
        } else {
            let code = last_error();
            Err(map_aborted_io(code, self.abort_cause(generation, false)))
        }
    }

    fn write_output_report(&mut self, report: &[u8], timeout: Duration) -> Result<(), HidError> {
        validate_output_report(report, &self.device)?;
        let generation = self.shared.cancel_generation.load(Ordering::SeqCst);
        let handle = self.raw.0;
        // The buffer and OVERLAPPED live on this stack frame; every path below
        // that follows a successful issue waits for completion before returning.
        let buffer = report.to_vec();
        self.write_event.reset();
        let mut overlapped = OVERLAPPED {
            hEvent: self.write_event.raw(),
            ..OVERLAPPED::default()
        };

        // SAFETY: `buffer` and `overlapped` outlive the I/O: we wait for its
        // completion with GetOverlappedResult(bwait = true) below.
        let issued = unsafe { WriteFile(handle, Some(&buffer), None, Some(&mut overlapped)) };
        if let Err(error) = issued {
            let code = win32_code(&error);
            if code != ERROR_IO_PENDING.0 {
                // The write was never started; nothing is pending.
                return Err(map_aborted_io(code, self.abort_cause(generation, false)));
            }
        }

        // A canceller that ran between reading the generation and issuing the
        // write would have missed it; cancel it here instead.
        if self.shared.cancel_generation.load(Ordering::SeqCst) != generation {
            // SAFETY: valid handle and the OVERLAPPED of our own pending write.
            let _ = unsafe { CancelIoEx(handle, Some(&overlapped)) };
        }

        // SAFETY: the event handle is valid for the lifetime of `self`.
        let wait = unsafe {
            windows::Win32::System::Threading::WaitForSingleObject(
                self.write_event.raw(),
                wait_millis(timeout),
            )
        };
        let mut timed_out = false;
        let mut wait_error = None;
        if wait == WAIT_TIMEOUT {
            timed_out = true;
            // SAFETY: valid handle and the OVERLAPPED of our own pending write.
            let _ = unsafe { CancelIoEx(handle, Some(&overlapped)) };
        } else if wait != WAIT_OBJECT_0 {
            wait_error = Some(last_error());
            // SAFETY: as above.
            let _ = unsafe { CancelIoEx(handle, Some(&overlapped)) };
        }

        let mut written = 0u32;
        // SAFETY: waits (bwait = true) until the kernel has finished with
        // `buffer` and `overlapped`, which are still alive.
        let completed = unsafe { GetOverlappedResult(handle, &overlapped, &mut written, true) };
        if let Some(code) = wait_error {
            return Err(HidError::Io(code));
        }
        match completed {
            Ok(()) if written as usize == buffer.len() => Ok(()),
            Ok(()) => Err(HidError::InvalidData(format!(
                "short HID write: {written} of {} bytes",
                buffer.len()
            ))),
            Err(error) => Err(map_aborted_io(
                win32_code(&error),
                self.abort_cause(generation, timed_out),
            )),
        }
    }

    fn canceller(&self) -> Box<dyn Fn() + Send + Sync> {
        let shared = Arc::clone(&self.shared);
        Box::new(move || shared.cancel_all())
    }
}

impl Drop for Win32HidTransport {
    fn drop(&mut self) {
        // No operation of this transport can be in flight here (both output
        // paths complete before returning and need `&mut self`), but cancel
        // anyway before closing, then take the handle out of the shared state
        // so that outliving cancellers become no-ops.
        self.shared.cancel_all();
        let file = self
            .shared
            .file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(file);
    }
}
