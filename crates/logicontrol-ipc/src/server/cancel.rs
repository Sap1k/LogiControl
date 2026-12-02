// SPDX-License-Identifier: GPL-3.0-or-later

//! The pipe handle shared between a [`super::ServerConnection`] and its
//! [`ConnectionCanceller`]s.

use crate::win::{OwnedHandle, RawHandleExt};
use logicontrol_common::lock;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::System::IO::CancelIoEx;

/// The pipe handle shared with [`ConnectionCanceller`]s. The handle is closed
/// under the lock, so a canceller never touches a closed (or reused) handle.
pub(super) struct SharedHandle {
    /// `None` once the connection has closed the handle.
    pub(super) handle: Mutex<Option<OwnedHandle>>,
    /// Sticky cancel flag, checked before and after every transfer.
    pub(super) cancelled: AtomicBool,
}

impl SharedHandle {
    /// Shares the open `handle`, not cancelled.
    pub(super) fn new(handle: OwnedHandle) -> Self {
        Self {
            handle: Mutex::new(Some(handle)),
            cancelled: AtomicBool::new(false),
        }
    }

    /// Closes the handle under the lock. Idempotent.
    pub(super) fn close(&self) {
        let mut guard = lock(&self.handle);
        // The handle is dropped (closed) here, while the lock is held.
        guard.take();
    }
}

/// Cancels a [`super::ServerConnection`]'s current and future I/O from
/// another thread.
///
/// Cancellation is sticky: every later read or write returns `Cancelled`.
#[derive(Clone)]
pub struct ConnectionCanceller(pub(super) Arc<SharedHandle>);

impl fmt::Debug for ConnectionCanceller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionCanceller")
            .field("cancelled", &self.0.cancelled.load(Ordering::SeqCst))
            .finish()
    }
}

impl ConnectionCanceller {
    /// Raises the flag and cancels any outstanding I/O. Idempotent.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
        let guard = lock(&self.0.handle);
        if let Some(handle) = guard.as_ref() {
            // SAFETY: the handle is open (it is closed only under this lock).
            unsafe {
                let _ = CancelIoEx(handle.raw(), None);
            }
        }
    }

    /// Whether [`Self::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }
}
