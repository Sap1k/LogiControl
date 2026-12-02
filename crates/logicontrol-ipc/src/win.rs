// SPDX-License-Identifier: GPL-3.0-or-later

//! Glue between raw Win32 handles and the standard owners: std's
//! [`OwnedHandle`] for kernel handles and `windows::core::Owned<HLOCAL>` for
//! `LocalAlloc` memory.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use windows::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_HANDLE_EOF, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED, HANDLE, HLOCAL,
    INVALID_HANDLE_VALUE, WIN32_ERROR,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::{Owned, PCWSTR};

pub(crate) use std::os::windows::io::OwnedHandle;

/// The Win32 error code carried by a `windows` error (`HRESULT_FROM_WIN32`
/// is unwrapped; any other HRESULT is returned as its raw bits).
pub(crate) fn win32_code(error: &windows::core::Error) -> u32 {
    WIN32_ERROR::from_error(error).map_or(error.code().0 as u32, |code| code.0)
}

/// Converts a `windows` error into an `io::Error` with the plain Win32 code
/// (the crate's own `From` keeps the HRESULT, which `io::ErrorKind` cannot classify).
pub(crate) fn io_error(error: &windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(win32_code(error) as i32)
}

/// The Win32 code of an OS `io::Error`; `None` for any other error.
pub(crate) fn os_code(error: &io::Error) -> Option<WIN32_ERROR> {
    error.raw_os_error().map(|code| WIN32_ERROR(code as u32))
}

/// An `io::Error` for a bare Win32 code.
pub(crate) fn io_from_code(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

/// Whether `code` means the peer closed its end of the pipe.
pub(crate) fn is_disconnect(code: u32) -> bool {
    code == ERROR_BROKEN_PIPE.0
        || code == ERROR_NO_DATA.0
        || code == ERROR_PIPE_NOT_CONNECTED.0
        || code == ERROR_HANDLE_EOF.0
}

/// Takes ownership of `handle`; `None` for null or `INVALID_HANDLE_VALUE`.
///
/// # Safety
/// `handle` must be an open handle owned by nobody else (or null/invalid).
pub(crate) unsafe fn own(handle: HANDLE) -> Option<OwnedHandle> {
    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        None
    } else {
        // SAFETY: per the contract, the handle is open and exclusively ours.
        Some(unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }
}

/// The `windows` crate view of a std handle.
pub(crate) trait RawHandleExt {
    fn raw(&self) -> HANDLE;
}

impl RawHandleExt for OwnedHandle {
    fn raw(&self) -> HANDLE {
        HANDLE(self.as_raw_handle())
    }
}

/// `LocalAlloc` memory owned through `windows::core::Owned`.
pub(crate) struct LocalMemory(Owned<HLOCAL>);

// SAFETY: the allocation is owned exclusively and LocalFree may run on any
// thread; shared access only reads the pointer. (`Owned<HLOCAL>` is not Send
// only because HLOCAL wraps a raw pointer.)
unsafe impl Send for LocalMemory {}
// SAFETY: see above.
unsafe impl Sync for LocalMemory {}

impl LocalMemory {
    /// Takes ownership of `pointer` (which may be null).
    ///
    /// # Safety
    /// `pointer` must be null or a `LocalAlloc` allocation not owned elsewhere.
    pub(crate) unsafe fn from_raw(pointer: *mut core::ffi::c_void) -> Self {
        // SAFETY: per the contract; Owned frees it with LocalFree on drop.
        Self(unsafe { Owned::new(HLOCAL(pointer)) })
    }

    pub(crate) fn as_ptr(&self) -> *mut core::ffi::c_void {
        self.0.0
    }
}

/// A manual-reset, initially non-signalled, unnamed event.
#[derive(Debug)]
pub(crate) struct Event(OwnedHandle);

impl Event {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: no security attributes and no name.
        let handle =
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| io_error(&e))?;
        // SAFETY: CreateEventW returned a new handle that we own.
        unsafe { own(handle) }
            .map(Self)
            .ok_or_else(|| io::Error::other("CreateEventW returned an invalid handle"))
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0.raw()
    }
}

/// UTF-16, NUL-terminated copy of `text`.
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
