// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded overlapped reads and writes on a pipe handle.
//!
//! Every operation is waited for before the buffer borrow ends: on a deadline
//! or cancellation the I/O is cancelled with `CancelIoEx` and its completion is
//! awaited, so the kernel never writes into memory that has gone away.

use crate::win::{Event, is_disconnect, win32_code};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use windows::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};

/// Why a transfer stopped.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum IoFailure {
    /// The peer closed its end (broken pipe, no data, end of file, zero-byte read).
    Disconnected,
    /// The deadline passed before the transfer completed.
    Timeout,
    /// The connection's cancel flag was raised.
    Cancelled,
    /// Any other Win32 error.
    Os(u32),
}

impl IoFailure {
    fn from_code(code: u32) -> Self {
        if is_disconnect(code) {
            Self::Disconnected
        } else {
            Self::Os(code)
        }
    }
}

enum Buffer<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

/// An OVERLAPPED block at a stable address plus its event.
pub(crate) struct IoState {
    overlapped: Box<OVERLAPPED>,
    event: Event,
}

// SAFETY: the OVERLAPPED block contains raw pointers only because of its C
// layout; no I/O is outstanding between calls (every method waits for
// completion), so moving the state to another thread is sound.
unsafe impl Send for IoState {}

impl IoState {
    pub(crate) fn new() -> std::io::Result<Self> {
        Ok(Self {
            overlapped: Box::default(),
            event: Event::new()?,
        })
    }

    /// Reads exactly `buf.len()` bytes.
    pub(crate) fn read_exact(
        &mut self,
        handle: HANDLE,
        mut buf: &mut [u8],
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), IoFailure> {
        while !buf.is_empty() {
            let n = self.transfer(handle, Buffer::Read(buf), deadline, cancel)?;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    /// Writes all of `buf`.
    pub(crate) fn write_all(
        &mut self,
        handle: HANDLE,
        mut buf: &[u8],
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), IoFailure> {
        while !buf.is_empty() {
            let n = self.transfer(handle, Buffer::Write(buf), deadline, cancel)?;
            buf = &buf[n..];
        }
        Ok(())
    }

    /// One ReadFile/WriteFile, waited for. Returns the bytes moved (at least 1).
    fn transfer(
        &mut self,
        handle: HANDLE,
        buffer: Buffer<'_>,
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize, IoFailure> {
        let cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::SeqCst));
        if cancelled() {
            return Err(IoFailure::Cancelled);
        }
        let wait_ms = match deadline {
            None => INFINITE,
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(IoFailure::Timeout);
                }
                let remaining = deadline - now;
                // Round up so a sub-millisecond remainder still waits.
                let ms = remaining.as_micros().div_ceil(1000);
                u32::try_from(ms).unwrap_or(INFINITE - 1).min(INFINITE - 1)
            }
        };
        // Cap a single request so the u32 length conversion cannot fail.
        const MAX_CHUNK: usize = 1 << 30;

        *self.overlapped = OVERLAPPED {
            hEvent: self.event.raw(),
            ..Default::default()
        };
        let overlapped: *mut OVERLAPPED = &mut *self.overlapped;
        // SAFETY: `handle` is an open pipe handle opened for overlapped I/O; the
        // buffer and the OVERLAPPED block stay alive and unmoved until the
        // operation has completed, which this function waits for below on every
        // path (including timeout and cancellation).
        let started = unsafe {
            match buffer {
                Buffer::Read(buf) => {
                    let len = buf.len().min(MAX_CHUNK);
                    ReadFile(handle, Some(&mut buf[..len]), None, Some(overlapped))
                }
                Buffer::Write(buf) => {
                    let len = buf.len().min(MAX_CHUNK);
                    WriteFile(handle, Some(&buf[..len]), None, Some(overlapped))
                }
            }
        };
        if let Err(error) = started {
            let code = win32_code(&error);
            if code != ERROR_IO_PENDING.0 {
                // The operation never started; nothing is outstanding.
                return Err(IoFailure::from_code(code));
            }
        }

        // The operation is in flight or already complete (event signalled).
        // A cancel raised before it was issued is caught here; one raised after
        // is delivered by the canceller's own CancelIoEx.
        let mut timed_out = false;
        if cancelled() {
            // SAFETY: cancels only this operation on this handle.
            unsafe {
                let _ = CancelIoEx(handle, Some(overlapped));
            }
        } else {
            // SAFETY: the event handle is owned by `self` and valid.
            let wait = unsafe { WaitForSingleObject(self.event.raw(), wait_ms) };
            if wait != WAIT_OBJECT_0 {
                timed_out = true;
                // SAFETY: cancels only this operation; completion is awaited below.
                unsafe {
                    let _ = CancelIoEx(handle, Some(overlapped));
                }
            }
        }
        let mut transferred = 0u32;
        // SAFETY: waits (bWait = TRUE) for the operation to complete, after which
        // the kernel no longer references the buffer or the OVERLAPPED block.
        let result = unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, true) };
        match result {
            // A completion that raced with the deadline or cancel still counts.
            Ok(()) if transferred == 0 => Err(IoFailure::Disconnected),
            Ok(()) => Ok(transferred as usize),
            Err(error) => {
                let code = win32_code(&error);
                if code == ERROR_OPERATION_ABORTED.0 {
                    if timed_out {
                        Err(IoFailure::Timeout)
                    } else if cancelled() {
                        Err(IoFailure::Cancelled)
                    } else {
                        Err(IoFailure::Os(code))
                    }
                } else {
                    Err(IoFailure::from_code(code))
                }
            }
        }
    }
}
