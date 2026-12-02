// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded overlapped reads and writes on a pipe handle.
//!
//! Every operation is waited for before the buffer borrow ends: on a deadline
//! or cancellation the I/O is cancelled with `CancelIoEx` and its completion is
//! awaited, so the kernel never writes into memory that has gone away. The
//! listener's `ConnectNamedPipe` uses the same [`IoState`] steps.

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

/// An OVERLAPPED block at a stable address plus its manual-reset event.
///
/// The one implementation of the overlapped sequence: [`Self::arm`] before
/// issuing an operation, [`Self::wait`] for it, [`Self::cancel`] it, and
/// [`Self::reap`] its result. Whoever issues an operation keeps its buffer
/// alive until `reap` has reported completion (`reap(handle, true)` always
/// does), so the kernel never writes into memory that has gone away.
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

    /// Resets the block for a new operation and returns the pointer to pass
    /// to it. The pointer stays valid (the block is boxed) while `self` lives.
    pub(crate) fn arm(&mut self) -> *mut OVERLAPPED {
        *self.overlapped = OVERLAPPED {
            hEvent: self.event.raw(),
            ..Default::default()
        };
        &mut *self.overlapped
    }

    /// Waits up to `ms` milliseconds ([`INFINITE`] for no bound) for the
    /// armed operation to complete. True when it has.
    pub(crate) fn wait(&self, ms: u32) -> bool {
        // SAFETY: the event handle is owned by `self` and valid.
        unsafe { WaitForSingleObject(self.event.raw(), ms) == WAIT_OBJECT_0 }
    }

    /// Asks the kernel to cancel the armed operation on `handle`. It may
    /// still complete normally; [`Self::reap`] reports which.
    pub(crate) fn cancel(&mut self, handle: HANDLE) {
        let overlapped: *mut OVERLAPPED = &mut *self.overlapped;
        // SAFETY: cancels only the operation issued on `handle` with this block.
        unsafe {
            let _ = CancelIoEx(handle, Some(overlapped));
        }
    }

    /// The result of the armed operation on `handle`: the bytes transferred.
    /// With `block` it waits until the operation has completed, after which
    /// the kernel no longer references the buffer or the block; without, it
    /// is only called once [`Self::wait`] reported completion.
    pub(crate) fn reap(&mut self, handle: HANDLE, block: bool) -> windows::core::Result<u32> {
        let overlapped: *mut OVERLAPPED = &mut *self.overlapped;
        let mut transferred = 0u32;
        // SAFETY: the operation was issued on `handle` with this block; with
        // `block` (bWait = TRUE) the call returns once it has completed.
        unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, block) }?;
        Ok(transferred)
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

        let overlapped = self.arm();
        // SAFETY: `handle` is an open pipe handle opened for overlapped I/O; the
        // buffer and the OVERLAPPED block stay alive and unmoved until the
        // operation has completed, which this function waits for below on every
        // path (including timeout and cancellation) with a blocking `reap`.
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
            self.cancel(handle);
        } else if !self.wait(wait_ms) {
            timed_out = true;
            // Completion is awaited by the blocking reap below.
            self.cancel(handle);
        }
        match self.reap(handle, true) {
            // A completion that raced with the deadline or cancel still counts.
            Ok(0) => Err(IoFailure::Disconnected),
            Ok(transferred) => Ok(transferred as usize),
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
