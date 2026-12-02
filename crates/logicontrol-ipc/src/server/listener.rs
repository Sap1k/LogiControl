// SPDX-License-Identifier: GPL-3.0-or-later

//! The secure listener: per-role pipe sizing and the accept state machine.

use super::cancel::SharedHandle;
use super::connection::ServerConnection;
use super::error::{AcceptError, BindError};
use crate::io::IoState;
use crate::name::PipeName;
use crate::security::{PipeSecurity, SecurityReport, inspect};
use crate::sid::UserSid;
use crate::win::{RawHandleExt, io_error, io_from_code, is_disconnect, os_code, own, win32_code};
use logicontrol_common::CancelToken;
use logicontrol_protocol::ipc::Role;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES,
    PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};

/// How often a blocked [`Listener::accept`] re-checks its cancel token and
/// retries creating a listening instance when all instances were in use.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// `nDefaultTimeOut` passed to `CreateNamedPipeW` (used by `WaitNamedPipeW`
/// callers that ask for the default wait).
const PIPE_DEFAULT_WAIT_MS: u32 = logicontrol_protocol::ipc::limits::CONNECT_WAIT_MS;

/// Pipe instances per role: the connection cap plus one, so one instance can
/// always be listening. A client accepted on that extra instance is refused
/// with `DeviceFull` by [`crate::ServerSession::handshake`].
const fn max_instances(role: Role) -> u32 {
    role.max_connections() + 1
}

/// Advisory in/out buffer quota per instance, in bytes.
const fn buffer_size(role: Role) -> u32 {
    match role {
        Role::Provider => 32 * 1024,
        Role::Control => 64 * 1024,
    }
}

/// One pipe instance: listening (with its ConnectNamedPipe state) until a
/// client connects, then owned by its [`ServerConnection`].
pub(super) struct Instance {
    /// Owns the handle; shared with the connection's cancellers.
    pub(super) shared: Arc<SharedHandle>,
    /// A copy of the handle kept open by `shared`.
    pub(super) raw: HANDLE,
    /// The overlapped state for ConnectNamedPipe, then for the connection's I/O.
    pub(super) io: IoState,
    /// A ConnectNamedPipe is outstanding on `io`.
    connecting: bool,
}

// SAFETY: `IoState` is Send (no I/O outstanding between calls, and Drop waits
// for an outstanding ConnectNamedPipe), and `raw` is a copy of the handle kept
// open by `shared`.
unsafe impl Send for Instance {}

impl Instance {
    /// Cancels an outstanding ConnectNamedPipe and waits for it to finish so the
    /// OVERLAPPED block can be freed.
    fn cancel_pending(&mut self) {
        if self.connecting {
            self.io.cancel(self.raw);
            let _ = self.io.reap(self.raw, true);
            self.connecting = false;
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.cancel_pending();
    }
}

enum ConnectProgress {
    Connected,
    Pending,
    /// The client connected and left before we saw it; recreate the instance.
    Vanished,
}

/// The server end of one role's pipe.
///
/// Holds one listening instance at all times (except while every instance is
/// connected). Dropping the listener closes the listening instance; accepted
/// [`ServerConnection`]s stay open until they are dropped.
pub struct Listener {
    name: PipeName,
    security: PipeSecurity,
    pending: Option<Instance>,
    /// Connections accepted and not yet dropped.
    live: Arc<AtomicU32>,
}

impl fmt::Debug for Listener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listener")
            .field("name", &self.name.as_str())
            .field("live", &self.live.load(Ordering::SeqCst))
            .finish()
    }
}

impl Listener {
    /// Creates the first instance of `name` with `FILE_FLAG_FIRST_PIPE_INSTANCE`
    /// and the current-user-only security descriptor.
    ///
    /// Returns [`BindError::AlreadyRunning`] when the name already exists.
    pub fn bind_first(name: &PipeName) -> Result<Self, BindError> {
        let user = UserSid::current().map_err(BindError::Io)?;
        let security = PipeSecurity::for_user(&user).map_err(BindError::Io)?;
        let mut listener = Self {
            name: name.clone(),
            security,
            pending: None,
            live: Arc::new(AtomicU32::new(0)),
        };
        match listener.create_instance(true) {
            Ok(instance) => {
                listener.pending = Some(instance);
                Ok(listener)
            }
            Err(error)
                if matches!(os_code(&error), Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY)) =>
            {
                Err(BindError::AlreadyRunning)
            }
            Err(error) => Err(BindError::Io(error)),
        }
    }

    /// The pipe this listener serves.
    pub fn name(&self) -> &PipeName {
        &self.name
    }

    /// The pipe's role.
    pub fn role(&self) -> Role {
        self.name.role()
    }

    /// The security descriptor of the pipe as the kernel holds it, read back
    /// through the listening instance. `None` while no instance is listening.
    pub fn security_report(&self) -> Option<io::Result<SecurityReport>> {
        self.pending.as_ref().map(|i| inspect(i.raw))
    }

    /// Blocks until a client connects or `cancel` is raised.
    ///
    /// The next listening instance is created before the connected one is
    /// returned, so the pipe name stays owned. When every instance is in use
    /// the listener retries every 20 ms. Cancellation leaves the listening
    /// instance in place; `accept` may be called again.
    pub fn accept(&mut self, cancel: &CancelToken) -> Result<ServerConnection, AcceptError> {
        loop {
            if cancel.is_cancelled() {
                return Err(AcceptError::Cancelled);
            }
            let Some(instance) = self.pending.as_mut() else {
                match self.create_instance(false) {
                    Ok(instance) => self.pending = Some(instance),
                    Err(error) if os_code(&error) == Some(ERROR_PIPE_BUSY) => {
                        cancel.wait_timeout(ACCEPT_POLL_INTERVAL);
                    }
                    Err(error) => return Err(AcceptError::Io(error)),
                }
                continue;
            };
            match Self::progress(instance) {
                Ok(ConnectProgress::Pending) => {
                    if !instance.io.wait(ACCEPT_POLL_INTERVAL.as_millis() as u32) {
                        continue;
                    }
                    // The event is signalled, so the operation is complete.
                    let done = instance.io.reap(instance.raw, false);
                    instance.connecting = false;
                    match done {
                        Ok(_) => return self.hand_over(),
                        Err(error) => {
                            let code = win32_code(&error);
                            self.pending = None;
                            if !is_disconnect(code) {
                                return Err(AcceptError::Io(io_from_code(code)));
                            }
                        }
                    }
                }
                Ok(ConnectProgress::Connected) => return self.hand_over(),
                Ok(ConnectProgress::Vanished) => self.pending = None,
                Err(error) => {
                    self.pending = None;
                    return Err(AcceptError::Io(error));
                }
            }
        }
    }

    /// Issues ConnectNamedPipe if needed.
    fn progress(instance: &mut Instance) -> io::Result<ConnectProgress> {
        if instance.connecting {
            return Ok(ConnectProgress::Pending);
        }
        let overlapped = instance.io.arm();
        // SAFETY: the handle is a listening overlapped pipe instance; the
        // OVERLAPPED block is boxed inside the instance and outlives the
        // operation (Instance::drop cancels and waits for it).
        match unsafe { ConnectNamedPipe(instance.raw, Some(overlapped)) } {
            Ok(()) => Ok(ConnectProgress::Connected),
            Err(error) => {
                let code = win32_code(&error);
                if code == ERROR_IO_PENDING.0 {
                    instance.connecting = true;
                    Ok(ConnectProgress::Pending)
                } else if code == ERROR_PIPE_CONNECTED.0 {
                    Ok(ConnectProgress::Connected)
                } else if is_disconnect(code) {
                    Ok(ConnectProgress::Vanished)
                } else {
                    Err(io_error(&error))
                }
            }
        }
    }

    /// Turns the connected pending instance into a connection after creating
    /// the next listening instance.
    fn hand_over(&mut self) -> Result<ServerConnection, AcceptError> {
        let next = self.create_instance(false).ok();
        let Some(instance) = std::mem::replace(&mut self.pending, next) else {
            return Err(AcceptError::Io(io::Error::other("no connected instance")));
        };
        let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
        let over_capacity = live > self.role().max_connections();
        Ok(ServerConnection::new(
            instance,
            self.role(),
            Arc::clone(&self.live),
            over_capacity,
        ))
    }

    /// Creates one listening instance; the error carries the Win32 code.
    fn create_instance(&self, first: bool) -> io::Result<Instance> {
        let role = self.role();
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let attributes = self.security.attributes();
        // SAFETY: the name is NUL-terminated and alive; `attributes` points to a
        // descriptor owned by `self.security`, alive for the call.
        let handle = unsafe {
            CreateNamedPipeW(
                self.name.as_pcwstr(),
                FILE_FLAGS_AND_ATTRIBUTES(open_mode.0),
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                max_instances(role),
                buffer_size(role),
                buffer_size(role),
                PIPE_DEFAULT_WAIT_MS,
                Some(&attributes),
            )
        };
        // SAFETY: CreateNamedPipeW returned a new handle (or an invalid one) that we own.
        let Some(handle) = (unsafe { own(handle) }) else {
            return Err(io::Error::last_os_error());
        };
        let io = IoState::new()?;
        Ok(Instance {
            raw: handle.raw(),
            shared: Arc::new(SharedHandle::new(handle)),
            io,
            connecting: false,
        })
    }
}
