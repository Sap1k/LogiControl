// SPDX-License-Identifier: GPL-3.0-or-later

//! One provider-pipe connection (a DirectInput provider DLL inside a game).
//!
//! Hello opens a coordinator session for the client's executable (normalised
//! the way the profile store expects; an unknown path matches no profile).
//! It is refused while Emergency Stop is latched (`EmergencyStopLatched`) or
//! the runtime has faulted (`InternalError`).
//!
//! Each request is decoded with `ProviderRequest::decode` (a shape error is a
//! counted `ProtocolError`; the third closes the connection), then checked
//! for the values the protocol crate leaves to the broker (update-mask bits,
//! StartEffect flags and iterations, gain, device command; `InvalidArgument`,
//! not counted), checked against the bound device (`DeviceNotReady` unless a
//! successful `BindDevice` named the selected, ready wheel and that is still
//! true), validated with `logicontrol_protocol::validate` when the full
//! definition is given, and only then executed on the runtime thread with the
//! 250 ms timeout. Invalid input never reaches the engine and never changes
//! output.
//!
//! # Timeouts and lost sessions
//!
//! A request whose runtime command times out is answered `Timeout` and the
//! connection is then closed: the provider DLL closes the pipe on any missed
//! deadline anyway, and closing makes the session state known. The session is
//! closed by a clean-up command which the runtime executes after the
//! timed-out one (commands run in order), so a command that was still running
//! cannot outlive the close. The same applies to a runtime fault
//! (`InternalError`) and to `SessionLost` (the session expired).
//!
//! # Session end
//!
//! Whatever ends the connection (Goodbye, disconnect, violations, a
//! timeout, cancellation at shutdown, or a panic in this handler), a guard
//! runs `Coordinator::close_session` on the runtime thread, which resets the
//! session's effects and, if it owned the wheel, publishes StopAll and
//! releases ownership.

use crate::failure::Failure;
use crate::service::{InternalEvent, Service};
use logicontrol_common::{SessionId, Severity};
use logicontrol_ipc::{HelloAccept, HelloRefusal, ServerConnection, ServerSession, SessionEnd};
use logicontrol_protocol::ProviderDeviceCommand;
use logicontrol_protocol::ipc::hello::{HelloRequest, pack_version};
use logicontrol_protocol::ipc::provider::{EffectRequest, ProviderRequest, ProviderResponse};
use logicontrol_protocol::ipc::{ErrorKind, ResultCode, StartFlags};
use logicontrol_protocol::validate::validate_effect;
use logicontrol_store::{file_name, normalize_executable_path};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The broker's version packed for Hello.
pub(crate) fn broker_version() -> u32 {
    let part = |text: &str| text.parse::<u32>().unwrap_or(0);
    let major = part(env!("CARGO_PKG_VERSION_MAJOR")).min(255) as u8;
    let minor = part(env!("CARGO_PKG_VERSION_MINOR")).min(255) as u8;
    let patch = part(env!("CARGO_PKG_VERSION_PATCH")).min(u32::from(u16::MAX)) as u16;
    pack_version(major, minor, patch)
}

/// Closes the coordinator session (if one was opened) when dropped.
struct SessionGuard {
    service: Arc<Service>,
    /// The opened session's ID, written on the runtime thread; 0 = none.
    opened: Arc<AtomicU64>,
    label: String,
    reason: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let opened = Arc::clone(&self.opened);
        let id = self.opened.load(Ordering::SeqCst);
        if self.service.is_faulted() {
            return;
        }
        // The clean-up reads the slot on the runtime thread, after any
        // timed-out open that may still write it.
        self.service
            .cleanup("closing a provider session", move |c, now| {
                if let Some(id) = SessionId::new(opened.swap(0, Ordering::SeqCst)) {
                    let _ = c.close_session(now, id);
                }
            });
        if id != 0 {
            self.service.log(
                Severity::Info,
                "sessions",
                format!(
                    "provider session {id} ({}) closed: {}",
                    self.label, self.reason
                ),
            );
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Next {
    Continue,
    Close,
}

struct Provider<'a> {
    service: &'a Service,
    session: SessionId,
    bound: Option<String>,
}

type Outcome = (Result<Vec<u8>, Failure>, Next);

fn ok(response: ProviderResponse) -> Outcome {
    (Ok(response.encode().1), Next::Continue)
}

fn refuse(failure: Failure) -> Outcome {
    (Err(failure), Next::Continue)
}

fn not_ready() -> Outcome {
    refuse(Failure::new(
        ResultCode::DeviceNotReady,
        ErrorKind::WheelNotReady,
        "",
        "bind to the selected, ready wheel first",
    ))
}

impl Provider<'_> {
    /// Whether the bound path is (still) the selected, ready wheel.
    fn bound_ready(&self) -> bool {
        self.bound
            .as_deref()
            .is_some_and(|path| self.service.devices.can_bind(path))
    }

    /// Runs a coordinator call that returns a result code.
    fn run<R: Send + 'static>(
        &self,
        f: impl FnOnce(
            &mut logicontrol_engine::Coordinator,
            logicontrol_common::Micros,
            SessionId,
        ) -> Result<R, ResultCode>
        + Send
        + 'static,
        respond: impl FnOnce(R) -> ProviderResponse,
    ) -> Outcome {
        let session = self.session;
        match self.service.call(move |c, now| f(c, now, session)) {
            Ok(Ok(value)) => ok(respond(value)),
            Ok(Err(ResultCode::SessionLost)) => (
                Err(Failure::coordinator(ResultCode::SessionLost)),
                Next::Close,
            ),
            Ok(Err(code)) => refuse(Failure::coordinator(code)),
            Err(failure) => (Err(failure), Next::Close),
        }
    }

    fn effect(&self, request: EffectRequest, validate_only: bool) -> Outcome {
        let Some(mask) = request.update_mask() else {
            return refuse(Failure::invalid("mask", "unknown update-mask bits are set"));
        };
        if !validate_only && !self.bound_ready() {
            return not_ready();
        }
        if request.requires_full_validation()
            && let Err(error) = validate_effect(&request.definition)
        {
            return refuse(Failure::invalid("effect", error.message()));
        }
        let handle = request.handle;
        let definition = request.definition;
        self.run(
            move |c, now, session| {
                if validate_only {
                    c.validate_effect(now, session, handle, mask, &definition)
                        .map(|()| handle)
                } else {
                    c.upsert_effect(now, session, handle, mask, &definition)
                }
            },
            move |handle| {
                if validate_only {
                    ProviderResponse::ValidateEffect
                } else {
                    ProviderResponse::UpsertEffect { handle }
                }
            },
        )
    }

    fn handle(&mut self, request: ProviderRequest) -> Outcome {
        match request {
            ProviderRequest::Hello(_) => refuse(Failure::new(
                ResultCode::ProtocolError,
                ErrorKind::MalformedRequest,
                "",
                "a second Hello on a connection is a protocol error",
            )),
            ProviderRequest::Goodbye => (Ok(Vec::new()), Next::Close),
            ProviderRequest::Heartbeat => self.run(
                |c, now, s| c.heartbeat(now, s),
                |()| ProviderResponse::Heartbeat,
            ),
            ProviderRequest::BindDevice { path } => {
                // Renew the lease: every valid provider request does.
                let renewed = self.run(
                    |c, now, s| c.heartbeat(now, s),
                    |()| ProviderResponse::BindDevice,
                );
                if renewed.0.is_err() {
                    return renewed;
                }
                if self.service.devices.can_bind(&path) {
                    self.bound = Some(path);
                    renewed
                } else {
                    self.bound = None;
                    not_ready()
                }
            }
            ProviderRequest::ValidateEffect(request) => self.effect(request, true),
            ProviderRequest::UpsertEffect(request) => self.effect(request, false),
            ProviderRequest::StartEffect(start) => {
                if start.iterations == 0 {
                    return refuse(Failure::invalid(
                        "iterations",
                        "iterations must be at least 1",
                    ));
                }
                if !start.arguments_valid() {
                    return refuse(Failure::invalid(
                        "flags",
                        "unknown StartEffect flag bits are set",
                    ));
                }
                if !self.bound_ready() {
                    return not_ready();
                }
                if self.service.host_latched.load(Ordering::SeqCst) {
                    return refuse(Failure::coordinator(ResultCode::EmergencyStopLatched));
                }
                let flags = StartFlags::from_bits_truncate(start.flags);
                self.run(
                    move |c, now, s| c.start_effect(now, s, start.handle, start.iterations, flags),
                    |()| ProviderResponse::StartEffect,
                )
            }
            ProviderRequest::StopEffect { handle } => {
                if !self.bound_ready() {
                    return not_ready();
                }
                self.run(
                    move |c, now, s| c.stop_effect(now, s, handle),
                    |()| ProviderResponse::StopEffect,
                )
            }
            ProviderRequest::DestroyEffect { handle } => {
                if !self.bound_ready() {
                    return not_ready();
                }
                self.run(
                    move |c, now, s| c.destroy_effect(now, s, handle),
                    |()| ProviderResponse::DestroyEffect,
                )
            }
            ProviderRequest::QueryEffectStatus { handle } => self.run(
                move |c, now, s| {
                    c.heartbeat(now, s)?;
                    c.effect_status(s, handle)
                },
                |state| ProviderResponse::QueryEffectStatus { state },
            ),
            ProviderRequest::SetGain { gain } => {
                if !ProviderRequest::gain_valid(gain) {
                    return refuse(Failure::invalid("gain", "the gain must be 0..=10000"));
                }
                if !self.bound_ready() {
                    return not_ready();
                }
                // Bounded by gain_valid, so the conversion is exact.
                let gain = gain as i32;
                self.run(
                    move |c, now, s| c.set_gain(now, s, gain),
                    |()| ProviderResponse::SetGain,
                )
            }
            ProviderRequest::DeviceCommand { command } => {
                let Ok(command) = ProviderDeviceCommand::try_from(command) else {
                    return refuse(Failure::invalid(
                        "command",
                        "the device command must be 0..=5; providers cannot latch Emergency Stop",
                    ));
                };
                if !self.bound_ready() {
                    return not_ready();
                }
                self.run(
                    move |c, now, s| c.device_command(now, s, command),
                    |()| ProviderResponse::DeviceCommand,
                )
            }
            ProviderRequest::QueryDeviceState => self.run(
                |c, now, s| {
                    c.heartbeat(now, s)?;
                    c.device_state(s)
                },
                ProviderResponse::QueryDeviceState,
            ),
        }
    }
}

fn admit(
    service: &Service,
    hello: &HelloRequest,
    executable: Option<String>,
    opened: &Arc<AtomicU64>,
) -> Result<HelloAccept, HelloRefusal> {
    let refusal = |failure: Failure| HelloRefusal {
        status: failure.code,
        body: failure.body(),
    };
    let _ = hello;
    if service.is_faulted() {
        return Err(refusal(Failure::internal(
            "the effect runtime has failed; restart the broker",
        )));
    }
    if service.host_latched.load(Ordering::SeqCst) {
        return Err(refusal(Failure::coordinator(
            ResultCode::EmergencyStopLatched,
        )));
    }
    let slot = Arc::clone(opened);
    let result = service.call(move |c, now| {
        let id = c.open_session(now, executable.as_deref())?;
        slot.store(id.get(), Ordering::SeqCst);
        Ok::<SessionId, ResultCode>(id)
    });
    match result {
        Ok(Ok(id)) => Ok(HelloAccept {
            session_id: id.into(),
            broker_version: broker_version(),
            capabilities: 0,
        }),
        Ok(Err(code)) => Err(refusal(Failure::coordinator(code))),
        Err(failure) => Err(refusal(failure)),
    }
}

fn violation_text(end: &SessionEnd) -> Option<String> {
    match end {
        SessionEnd::HelloMissing
        | SessionEnd::Closed(_)
        | SessionEnd::TooManyProtocolErrors
        | SessionEnd::HelloTimeout => Some(end.to_string()),
        _ => None,
    }
}

/// Serves one provider connection until it ends. See the module docs.
pub(crate) fn run(service: &Arc<Service>, connection: ServerConnection) {
    let executable = connection
        .client_image_path()
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
        .and_then(|path| normalize_executable_path(&path).ok());
    let label = executable.as_deref().map_or_else(
        || "unknown executable".to_owned(),
        |path| file_name(path).to_owned(),
    );
    let opened = Arc::new(AtomicU64::new(0));
    let mut guard = SessionGuard {
        service: Arc::clone(service),
        opened: Arc::clone(&opened),
        label: label.clone(),
        reason: "disconnected".to_owned(),
    };
    let mut session = ServerSession::new(connection, service.options.session);
    let handshake = session.handshake(|hello| admit(service, hello, executable.clone(), &opened));
    let hello = match handshake {
        Ok((hello, _)) => hello,
        Err(end) => {
            if let Some(text) = violation_text(&end) {
                service.log_violation(format!("provider connection ({label}) refused: {text}"));
            } else if let SessionEnd::HelloRefused(status) = end {
                service.log(
                    Severity::Info,
                    "sessions",
                    format!("provider Hello from {label} refused: {status}"),
                );
            }
            guard.reason = end.to_string();
            return;
        }
    };
    // `admit` stores the session before accepting, so a completed handshake
    // always leaves one here.
    let Some(id) = SessionId::new(opened.load(Ordering::SeqCst)) else {
        guard.reason = "no session was opened".to_owned();
        return;
    };
    service.log(
        Severity::Info,
        "sessions",
        format!(
            "provider session {id} opened ({label}, arch {})",
            hello.arch
        ),
    );
    if let Some(path) = executable.clone() {
        service.post(InternalEvent::ProviderOpened {
            executable_path: path,
        });
    }

    let mut provider = Provider {
        service,
        session: id,
        bound: None,
    };
    loop {
        let frame = match session.next_request() {
            Ok(frame) => frame,
            Err(end) => {
                if let Some(text) = violation_text(&end) {
                    service.log_violation(format!("provider session {id} ({label}): {text}"));
                }
                guard.reason = end.to_string();
                break;
            }
        };
        let request = match ProviderRequest::decode(frame.header.opcode, &frame.payload) {
            Ok(request) => request,
            Err(error) => {
                service.log_violation(format!(
                    "provider session {} ({label}) sent a malformed {:#06x} payload: {error}",
                    id, frame.header.opcode
                ));
                let failure = Failure::new(
                    ResultCode::ProtocolError,
                    ErrorKind::MalformedRequest,
                    "",
                    format!("payload: {error}"),
                );
                if let Err(end) =
                    session.reply_malformed(&frame.header, failure.code, &failure.body())
                {
                    guard.reason = end.to_string();
                    break;
                }
                continue;
            }
        };
        let (result, next) = provider.handle(request);
        let sent = match &result {
            Ok(payload) => session.reply(&frame.header, payload),
            Err(failure) => session.reply_error(&frame.header, failure.code, &failure.body()),
        };
        if let Err(end) = sent {
            guard.reason = end.to_string();
            break;
        }
        if next == Next::Close {
            guard.reason = match result {
                Ok(_) => "Goodbye".to_owned(),
                Err(failure) => format!("closed after {}", failure.code),
            };
            break;
        }
    }
    drop(session);
    drop(guard);
}
