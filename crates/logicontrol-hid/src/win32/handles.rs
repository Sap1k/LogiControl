// SPDX-License-Identifier: GPL-3.0-or-later

//! RAII owners for Win32 handles and the overlapped reader shared by the input
//! stream and the calibration monitor.

use crate::api::HidError;
use crate::error::{AbortCause, hid_error_from_win32, map_aborted_io};
use std::time::Duration;
use windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO;
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetPreparsedData, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{
    ERROR_IO_PENDING, GetLastError, HANDLE, STATUS_PENDING, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    ReadFile,
};
use windows::Win32::System::IO::{
    CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::core::{HSTRING, Owned, PCWSTR};

/// How long to wait for an overlapped I/O to finish after `CancelIoEx`.
///
/// A well-behaved HID driver completes a cancelled request almost at once.
/// If one does not within this (generous) time, the request is assumed stuck:
/// its buffer and `OVERLAPPED` are leaked deliberately (the kernel may still
/// write to them) instead of being freed, and the owner reports an error.
pub(crate) const CANCELLED_IO_WAIT: Duration = Duration::from_secs(5);

/// What happened to an overlapped I/O after [`cancel_and_wait`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum CancelOutcome {
    /// The I/O finished: bytes transferred, or its Win32 completion code.
    Completed(Result<u32, u32>),
    /// The I/O had still not finished after [`CANCELLED_IO_WAIT`].
    StillPending,
}

/// True once the kernel has finished with an `OVERLAPPED` (the
/// `HasOverlappedIoCompleted` macro: `Internal != STATUS_PENDING`).
///
/// # Safety
/// `overlapped` must point to a live `OVERLAPPED`.
pub(crate) unsafe fn has_completed(overlapped: *const OVERLAPPED) -> bool {
    // SAFETY: readable per the caller; volatile because the kernel writes it.
    let internal = unsafe { std::ptr::addr_of!((*overlapped).Internal).read_volatile() };
    internal != STATUS_PENDING.0 as u32 as usize
}

/// The result of an overlapped I/O whose completion has been signalled:
/// bytes transferred or the Win32 completion code. Does not wait.
///
/// # Safety
/// `overlapped` must describe an I/O issued on `file` and still be live.
pub(crate) unsafe fn overlapped_result(
    file: HANDLE,
    overlapped: *const OVERLAPPED,
) -> Result<u32, u32> {
    let mut transferred = 0u32;
    // SAFETY: per the caller; bWait = false never blocks.
    unsafe { GetOverlappedResult(file, overlapped, &mut transferred, false) }
        .map(|()| transferred)
        .map_err(|error| win32_code(&error))
}

/// Cancels one overlapped I/O and waits up to [`CANCELLED_IO_WAIT`] for it to
/// finish. Unlike `GetOverlappedResult(bWait = true)` this cannot hang on a
/// driver that never completes the cancelled request.
///
/// # Safety
/// `overlapped` must describe an I/O issued on `file` that has not been
/// reaped, and must stay valid until this returns. If the result is
/// [`CancelOutcome::StillPending`] the `OVERLAPPED` and the I/O buffer must
/// never be freed or reused.
pub(crate) unsafe fn cancel_and_wait(file: HANDLE, overlapped: *const OVERLAPPED) -> CancelOutcome {
    // SAFETY: valid handle and the OVERLAPPED of our own pending I/O.
    let _ = unsafe { CancelIoEx(file, Some(overlapped)) };
    let mut transferred = 0u32;
    // SAFETY: as above; the wait is bounded and not alertable.
    let waited = unsafe {
        GetOverlappedResultEx(
            file,
            overlapped,
            &mut transferred,
            wait_millis(CANCELLED_IO_WAIT),
            false,
        )
    };
    // Decide by the OVERLAPPED itself, not by the wait's error code: a failed
    // wait (rather than a failed I/O) must never let the memory be freed.
    // SAFETY: still live per the caller.
    if !unsafe { has_completed(overlapped) } {
        return CancelOutcome::StillPending;
    }
    CancelOutcome::Completed(match waited {
        Ok(()) => Ok(transferred),
        // SAFETY: completed, so this does not wait.
        Err(_) => unsafe { overlapped_result(file, overlapped) },
    })
}

/// The calling thread's last Win32 error code.
pub(crate) fn last_error() -> u32 {
    // SAFETY: GetLastError has no preconditions.
    unsafe { GetLastError() }.0
}

/// Extracts the Win32 error code from a `windows` error: `HRESULT_FROM_WIN32`
/// values yield their low 16 bits, anything else (for example SetupAPI's
/// `0xE000xxxx` codes) is returned unchanged.
pub(crate) fn win32_code(error: &windows::core::Error) -> u32 {
    let hresult = error.code().0 as u32;
    if hresult & 0xFFFF_0000 == 0x8007_0000 {
        hresult & 0xFFFF
    } else {
        hresult
    }
}

/// Converts a timeout to a `WaitForSingleObject` argument: milliseconds,
/// rounded up so that a non-zero timeout never becomes a zero-length poll,
/// and capped below `INFINITE`.
pub(crate) fn wait_millis(timeout: Duration) -> u32 {
    let millis = timeout.as_nanos().div_ceil(1_000_000);
    u32::try_from(millis)
        .unwrap_or(u32::MAX - 1)
        .min(u32::MAX - 1)
}

/// An owned kernel handle, closed on drop (by the `windows` crate's
/// [`Owned`], which calls `CloseHandle`).
#[derive(Debug)]
pub(crate) struct OwnedHandle(Owned<HANDLE>);

// SAFETY: a kernel handle is a process-wide value; any thread may use or close
// it. (`HANDLE` wraps a raw pointer, so `Owned<HANDLE>` is not `Send` itself.)
unsafe impl Send for OwnedHandle {}
// SAFETY: every operation this crate performs through a shared reference
// (I/O, CancelIoEx, waits) is thread-safe on the kernel object.
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    /// Takes ownership of `handle`.
    ///
    /// # Safety
    /// `handle` must be a valid handle owned by the caller and not closed elsewhere.
    pub(crate) unsafe fn from_raw(handle: HANDLE) -> Self {
        // SAFETY: forwarded from the caller.
        Self(unsafe { Owned::new(handle) })
    }

    pub(crate) fn raw(&self) -> HANDLE {
        *self.0
    }
}
/// Opens a HID interface path with `CreateFileW`, sharing read and write.
///
/// `desired_access` zero opens for attributes/caps only (enumeration).
pub(crate) fn open_device(
    path: &str,
    desired_access: u32,
    flags: FILE_FLAGS_AND_ATTRIBUTES,
) -> Result<OwnedHandle, HidError> {
    if path.is_empty() || path.contains('\0') {
        return Err(HidError::InvalidData(
            "the device path is empty or contains NUL".to_owned(),
        ));
    }
    let wide = HSTRING::from(path);
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call;
    // no security attributes or template handle are passed.
    let handle = unsafe {
        CreateFileW(
            &wide,
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    }
    .map_err(|error| hid_error_from_win32(win32_code(&error)))?;
    // SAFETY: CreateFileW succeeded, so `handle` is valid and owned by us.
    Ok(unsafe { OwnedHandle::from_raw(handle) })
}

/// A manual-reset, initially non-signalled event.
#[derive(Debug)]
pub(crate) struct Event(OwnedHandle);

impl Event {
    pub(crate) fn manual_reset() -> Result<Self, HidError> {
        // SAFETY: unnamed event with default security; no pointers are retained.
        let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|error| HidError::Io(win32_code(&error)))?;
        // SAFETY: CreateEventW succeeded, so `handle` is valid and owned by us.
        Ok(Self(unsafe { OwnedHandle::from_raw(handle) }))
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0.raw()
    }

    pub(crate) fn reset(&self) {
        // SAFETY: the event handle is valid for the lifetime of `self`.
        let _ = unsafe { ResetEvent(self.raw()) };
    }
}

/// HID preparsed data, freed on drop.
#[derive(Debug)]
pub(crate) struct PreparsedData(PHIDP_PREPARSED_DATA);

impl PreparsedData {
    pub(crate) fn from_handle(file: &OwnedHandle) -> Result<Self, HidError> {
        let mut preparsed = PHIDP_PREPARSED_DATA::default();
        // SAFETY: `file` is a valid HID handle and `preparsed` a valid out pointer.
        if unsafe { HidD_GetPreparsedData(file.raw(), &mut preparsed) } {
            Ok(Self(preparsed))
        } else {
            Err(hid_error_from_win32(last_error()))
        }
    }

    pub(crate) fn raw(&self) -> PHIDP_PREPARSED_DATA {
        self.0
    }
}

impl Drop for PreparsedData {
    fn drop(&mut self) {
        // SAFETY: the pointer came from HidD_GetPreparsedData and is freed exactly once.
        let _ = unsafe { HidD_FreePreparsedData(self.0) };
    }
}

/// A SetupAPI device information set, destroyed on drop
/// (`SetupDiDestroyDeviceInfoList`, via the `windows` crate's [`Owned`]).
pub(crate) type DeviceInfoSet = Owned<HDEVINFO>;
/// Reads fixed-length input reports with overlapped `ReadFile`.
///
/// A read that does not complete within the caller's timeout stays pending and
/// is continued by the next call, so no report is lost to a timeout. The
/// buffer and `OVERLAPPED` are boxed so that their addresses stay fixed while
/// the kernel owns them; drop cancels a pending read and waits (bounded by
/// [`CANCELLED_IO_WAIT`]) for it to complete before freeing them and closing
/// the handle, and leaks them if the driver never completes it.
pub(crate) struct OverlappedReader {
    file: OwnedHandle,
    event: Event,
    overlapped: Box<OVERLAPPED>,
    buffer: Box<[u8]>,
    pending: bool,
}

// SAFETY: the reader exclusively owns its handle, event, OVERLAPPED and buffer;
// overlapped I/O completion does not depend on the issuing thread (no APCs are
// used), so the whole reader may move between threads.
unsafe impl Send for OverlappedReader {}

impl OverlappedReader {
    /// `file` must have been opened with `GENERIC_READ` and `FILE_FLAG_OVERLAPPED`.
    pub(crate) fn new(file: OwnedHandle, report_len: usize) -> Result<Self, HidError> {
        if report_len == 0 {
            return Err(HidError::InvalidData(
                "the HID collection has no input report".to_owned(),
            ));
        }
        Ok(Self {
            file,
            event: Event::manual_reset()?,
            overlapped: Box::default(),
            buffer: vec![0u8; report_len].into_boxed_slice(),
            pending: false,
        })
    }

    /// Waits up to `timeout` for the next complete report.
    pub(crate) fn read(&mut self, timeout: Duration) -> Result<Option<&mut [u8]>, HidError> {
        let mut completed_synchronously = false;
        if !self.pending {
            self.event.reset();
            *self.overlapped = OVERLAPPED {
                hEvent: self.event.raw(),
                ..OVERLAPPED::default()
            };
            // SAFETY: the buffer and OVERLAPPED are heap allocations owned by
            // `self` that stay at fixed addresses until the read completes:
            // `pending` is set below, and Drop either sees the read complete
            // or leaks both.
            let issued = unsafe {
                ReadFile(
                    self.file.raw(),
                    Some(&mut self.buffer),
                    None,
                    Some(&mut *self.overlapped),
                )
            };
            match issued {
                // Completed at once: reap it below without relying on the
                // event having been signalled.
                Ok(()) => completed_synchronously = true,
                Err(error) if win32_code(&error) == ERROR_IO_PENDING.0 => {}
                Err(error) => {
                    return Err(map_aborted_io(win32_code(&error), AbortCause::External));
                }
            }
            self.pending = true;
        }

        if !completed_synchronously {
            // SAFETY: the event handle is valid for the lifetime of `self`.
            let wait = unsafe { WaitForSingleObject(self.event.raw(), wait_millis(timeout)) };
            if wait == WAIT_TIMEOUT {
                return Ok(None);
            }
            if wait != WAIT_OBJECT_0 {
                // The read stays pending; the next call or Drop deals with it.
                return Err(HidError::Io(last_error()));
            }
        }

        // SAFETY: the OVERLAPPED belongs to the read issued on this handle,
        // which has completed (synchronously, or its event is signalled).
        let completed = unsafe { overlapped_result(self.file.raw(), &*self.overlapped) };
        self.pending = false;
        let transferred = completed.map_err(|code| map_aborted_io(code, AbortCause::External))?;
        if transferred as usize != self.buffer.len() {
            return Err(HidError::InvalidData(format!(
                "input report length {transferred} did not match {}",
                self.buffer.len()
            )));
        }
        Ok(Some(&mut self.buffer))
    }
}

impl Drop for OverlappedReader {
    fn drop(&mut self) {
        if !self.pending {
            return;
        }

        // SAFETY: the OVERLAPPED identifies our pending read on this handle.
        let outcome = unsafe { cancel_and_wait(self.file.raw(), &*self.overlapped) };
        if outcome == CancelOutcome::StillPending {
            // The driver never completed the cancelled read: the kernel may
            // still write into the buffer and OVERLAPPED, so they must never
            // be freed. Leak them deliberately (a few dozen bytes per stuck
            // read). Closing the event and file handles is safe: the I/O
            // manager holds its own references to both objects.
            std::mem::forget(std::mem::take(&mut self.buffer));
            std::mem::forget(std::mem::take(&mut self.overlapped));
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_millis_rounds_up_and_avoids_infinite() {
        assert_eq!(wait_millis(Duration::ZERO), 0);
        assert_eq!(wait_millis(Duration::from_micros(1)), 1);
        assert_eq!(wait_millis(Duration::from_millis(5)), 5);
        assert_eq!(wait_millis(Duration::from_micros(5_001)), 6);
        assert_eq!(wait_millis(Duration::MAX), u32::MAX - 1);
    }

    #[test]
    fn win32_code_unwraps_hresults() {
        let error = windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(1167));
        assert_eq!(win32_code(&error), 1167);
        let error =
            windows::core::Error::from_hresult(windows::core::HRESULT(0xE000_020Bu32 as i32));
        assert_eq!(win32_code(&error), 0xE000_020B);
    }
}
