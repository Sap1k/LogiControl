// SPDX-License-Identifier: GPL-3.0-or-later

//! RAII owners for Win32 handles and the overlapped reader shared by the input
//! stream and the calibration monitor.

use crate::api::HidError;
use crate::error::{AbortCause, hid_error_from_win32, map_aborted_io};
use std::time::Duration;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    HDEVINFO, SetupDiDestroyDeviceInfoList,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetPreparsedData, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    ReadFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::core::{HSTRING, PCWSTR};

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

/// An owned kernel handle, closed on drop.
#[derive(Debug)]
pub(crate) struct OwnedHandle(HANDLE);

// SAFETY: a kernel handle is a process-wide value; any thread may use or close it.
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
        Self(handle)
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: we own the handle and close it exactly once.
            let _ = unsafe { CloseHandle(self.0) };
        }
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

/// A SetupAPI device information set, destroyed on drop.
#[derive(Debug)]
pub(crate) struct DeviceInfoSet(HDEVINFO);

impl DeviceInfoSet {
    /// # Safety
    /// `set` must be a valid device information set owned by the caller.
    pub(crate) unsafe fn from_raw(set: HDEVINFO) -> Self {
        Self(set)
    }

    pub(crate) fn raw(&self) -> HDEVINFO {
        self.0
    }
}

impl Drop for DeviceInfoSet {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: we own the set and destroy it exactly once.
            let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }
}

/// Reads fixed-length input reports with overlapped `ReadFile`.
///
/// A read that does not complete within the caller's timeout stays pending and
/// is continued by the next call, so no report is lost to a timeout. The
/// buffer and `OVERLAPPED` are boxed so that their addresses stay fixed while
/// the kernel owns them; drop cancels a pending read and waits for it to
/// complete before freeing them and closing the handle.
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
        if !self.pending {
            self.event.reset();
            *self.overlapped = OVERLAPPED {
                hEvent: self.event.raw(),
                ..OVERLAPPED::default()
            };
            // SAFETY: the buffer and OVERLAPPED are heap allocations owned by
            // `self` that stay at fixed addresses until the read completes:
            // `pending` is set below and Drop waits for completion.
            let issued = unsafe {
                ReadFile(
                    self.file.raw(),
                    Some(&mut self.buffer),
                    None,
                    Some(&mut *self.overlapped),
                )
            };
            if let Err(error) = issued {
                let code = win32_code(&error);
                if code != ERROR_IO_PENDING.0 {
                    return Err(map_aborted_io(code, AbortCause::External));
                }
            }
            // Synchronous and asynchronous completion both signal the event.
            self.pending = true;
        }

        // SAFETY: the event handle is valid for the lifetime of `self`.
        let wait = unsafe { WaitForSingleObject(self.event.raw(), wait_millis(timeout)) };
        if wait == WAIT_TIMEOUT {
            return Ok(None);
        }
        if wait != WAIT_OBJECT_0 {
            return Err(HidError::Io(last_error()));
        }

        let mut transferred = 0u32;
        // SAFETY: the OVERLAPPED belongs to the read issued on this handle,
        // and the event is signalled, so the call does not block.
        let completed = unsafe {
            GetOverlappedResult(self.file.raw(), &*self.overlapped, &mut transferred, false)
        };
        self.pending = false;
        if let Err(error) = completed {
            return Err(map_aborted_io(win32_code(&error), AbortCause::External));
        }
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
        if self.pending {
            let mut transferred = 0u32;
            // SAFETY: the OVERLAPPED identifies our pending read; waiting for
            // its completion guarantees the kernel no longer references the
            // buffer or OVERLAPPED when they are freed below.
            unsafe {
                let _ = CancelIoEx(self.file.raw(), Some(&*self.overlapped));
                let _ =
                    GetOverlappedResult(self.file.raw(), &*self.overlapped, &mut transferred, true);
            }
            self.pending = false;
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
