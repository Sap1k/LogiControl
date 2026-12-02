// SPDX-License-Identifier: GPL-3.0-or-later

//! One control-pipe connection (the UI or the CLI).
//!
//! Every connection gets its own control session ID (in a range separate from
//! provider sessions) that owns its force test and, if started, the input
//! monitor. When the connection ends for any reason a guard releases both
//! (`Coordinator::release_control_session` ends that connection's force test
//! with a StopAll).
//!
//! Each request is decoded once with [`AnyControlRequest::decode`] and
//! dispatched on its type; the reply is encoded by that type. A JSON payload
//! that does not decode is answered `InvalidArgument` / `MalformedRequest`
//! and counted as a protocol error, as is a payload on a request defined as
//! empty. Provider opcodes never reach this module: the transport answers
//! them with `WrongRole`.
//!
//! - `reply`: the reply forms and the codec-error refusals;
//! - `profiles`: profile and wheel-default edits and their identity check;
//! - `operations`: wheels, runtime settings, the input monitor, telemetry and
//!   broker facts;
//! - `safety`: Emergency Stop and the force test.

mod operations;
mod profiles;
mod reply;
mod safety;

use crate::overview;
use crate::service::Service;
use logicontrol_common::{DiagnosticSink, SessionId, Severity};
use logicontrol_ipc::{HelloAccept, ServerConnection, ServerSession, SessionEnd};
use logicontrol_protocol::control::{
    AnyControlRequest, DeleteProfile, EmergencyStop, GetBrokerInfo, GetDiagnosticEvents,
    GetDiagnostics, GetInputSnapshot, GetOverview, GetProfiles, GetRecentApplications,
    GetRuntimeSettings, GetTelemetry, ImportProfiles, RemoveWheelConfiguration, ResetEmergencyStop,
    SelectWheel, SetForceTest, SetRuntimeSettings, SetWheelDefault, Shutdown, StartInputMonitor,
    StopInputMonitor, UpsertProfile, ValidateProfile,
};
use logicontrol_protocol::ipc::hello;
use logicontrol_protocol::ipc::opcode;
use reply::{Reply, answer, refusal};
use std::sync::Arc;

/// Releases the connection's force test and input monitor when dropped.
struct ControlGuard {
    service: Arc<Service>,
    session: SessionId,
}

impl Drop for ControlGuard {
    fn drop(&mut self) {
        self.service.monitor.release(self.session.get());
        if !self.service.is_faulted() {
            let session = self.session;
            self.service
                .cleanup("releasing a control session", move |c, _| {
                    c.release_control_session(session)
                });
        }
    }
}

/// Answers one control request of the session `control`.
fn dispatch(service: &Service, control: SessionId, op: u16, payload: &[u8]) -> Reply {
    use AnyControlRequest as Request;
    let request = match AnyControlRequest::decode(op, payload) {
        Ok(request) => request,
        Err(error) => return refusal(error),
    };
    match request {
        Request::GetOverview(GetOverview(request)) => {
            let overview = overview::current(service);
            let changed = request.if_changed_since != Some(overview.revision);
            answer::<GetOverview>(Ok(changed.then_some(overview)))
        }
        Request::SelectWheel(SelectWheel(request)) => {
            answer::<SelectWheel>(operations::select_wheel(service, request))
        }
        Request::GetProfiles(GetProfiles(request)) => answer::<GetProfiles>(
            service
                .store
                .profiles(request.wheel_configuration_id)
                .map_err(Into::into),
        ),
        Request::ValidateProfile(ValidateProfile(request)) => {
            answer::<ValidateProfile>(Ok(profiles::validate_profile(service, &request)))
        }
        Request::UpsertProfile(UpsertProfile(request)) => answer::<UpsertProfile>(profiles::edit(
            service,
            request.wheel_configuration_id,
            |store| store.upsert_profile(&request),
            |profile| Some(format!("profile \"{}\" saved", profile.name)),
        )),
        Request::DeleteProfile(DeleteProfile(request)) => answer::<DeleteProfile>(
            profiles::edit(
                service,
                request.wheel_configuration_id,
                |store| store.delete_profile(&request),
                |profile| Some(format!("profile \"{}\" deleted", profile.name)),
            )
            .map(drop),
        ),
        Request::SetWheelDefault(SetWheelDefault(request)) => {
            answer::<SetWheelDefault>(profiles::edit(
                service,
                request.wheel_configuration_id,
                |store| store.set_wheel_default(&request),
                |_| Some("wheel default settings saved".to_owned()),
            ))
        }
        Request::ImportProfiles(ImportProfiles(request)) => {
            answer::<ImportProfiles>(profiles::edit(
                service,
                request.wheel_configuration_id,
                |store| store.import_profiles(&request),
                |summary| {
                    summary.committed.then(|| {
                        format!(
                            "imported profiles: {} added, {} replaced",
                            summary.added, summary.replaced
                        )
                    })
                },
            ))
        }
        Request::RemoveWheelConfiguration(RemoveWheelConfiguration(request)) => answer::<
            RemoveWheelConfiguration,
        >(
            operations::remove_wheel(service, request.wheel_configuration_id),
        ),
        Request::GetRecentApplications(GetRecentApplications) => {
            answer::<GetRecentApplications>(Ok(service.store.recent_applications()))
        }
        Request::StartInputMonitor(StartInputMonitor) => {
            answer::<StartInputMonitor>(operations::start_monitor(service, control))
        }
        Request::GetInputSnapshot(GetInputSnapshot(request)) => {
            answer::<GetInputSnapshot>(Ok(service.monitor.snapshot(request.after_sequence)))
        }
        Request::StopInputMonitor(StopInputMonitor) => {
            answer::<StopInputMonitor>(service.monitor.stop(control.get()))
        }
        Request::GetDiagnostics(GetDiagnostics) => {
            answer::<GetDiagnostics>(Ok(operations::diagnostics(service)))
        }
        Request::GetDiagnosticEvents(GetDiagnosticEvents(request)) => {
            answer::<GetDiagnosticEvents>(
                service
                    .diagnostics
                    .page(request.offset, request.count, request.min_severity)
                    .map_err(Into::into),
            )
        }
        Request::GetTelemetry(GetTelemetry) => {
            answer::<GetTelemetry>(Ok(operations::telemetry(service)))
        }
        Request::GetRuntimeSettings(GetRuntimeSettings) => {
            answer::<GetRuntimeSettings>(Ok(operations::runtime_settings(service)))
        }
        Request::SetRuntimeSettings(SetRuntimeSettings(settings)) => {
            answer::<SetRuntimeSettings>(operations::set_runtime_settings(service, settings))
        }
        Request::EmergencyStop(EmergencyStop) => {
            // Always succeeds; any payload was ignored rather than delaying the stop.
            safety::emergency_stop(service);
            answer::<EmergencyStop>(Ok(()))
        }
        Request::ResetEmergencyStop(ResetEmergencyStop(request)) => {
            answer::<ResetEmergencyStop>(safety::reset_emergency_stop(service, request))
        }
        Request::SetForceTest(SetForceTest(request)) => {
            answer::<SetForceTest>(safety::force_test(service, control, request))
        }
        Request::Shutdown(Shutdown(request)) => {
            let outcome = service
                .runtime
                .handle()
                .stop_all_and_drain(service.options.drain_timeout);
            service.log(
                Severity::Warning,
                "lifecycle",
                format!(
                    "shutdown requested by a control client ({}); output drained: {outcome:?}",
                    if request.reason.is_empty() {
                        "no reason given"
                    } else {
                        &request.reason
                    }
                ),
            );
            Reply::Shutdown(request.reason)
        }
        Request::GetBrokerInfo(GetBrokerInfo) => {
            answer::<GetBrokerInfo>(Ok(operations::broker_info(service)))
        }
    }
}

/// Serves one control connection until it ends.
pub(crate) fn run(service: &Arc<Service>, connection: ServerConnection) {
    let Some(session_id) = service.control_sessions.next() else {
        service.log_violation("control connection refused: no control session ID is left".into());
        return;
    };
    let _guard = ControlGuard {
        service: Arc::clone(service),
        session: session_id,
    };
    let mut session = ServerSession::new(connection, service.options.session);
    if let Err(end) = session.handshake(|_| {
        Ok(HelloAccept {
            session_id: session_id.into(),
            broker_version: hello::VERSION,
            capabilities: 0,
        })
    }) {
        service.log_violation(format!("control connection refused: {end}"));
        return;
    }
    loop {
        let frame = match session.next_request() {
            Ok(frame) => frame,
            Err(end) => {
                if matches!(
                    end,
                    SessionEnd::Closed(_) | SessionEnd::TooManyProtocolErrors
                ) {
                    service.log_violation(format!("control connection closed: {end}"));
                }
                break;
            }
        };
        if frame.header.opcode == opcode::GOODBYE {
            let _ = session.reply(&frame.header, &[]);
            break;
        }
        let sent = match dispatch(service, session_id, frame.header.opcode, &frame.payload) {
            Reply::Payload(payload) => session.reply(&frame.header, &payload),
            Reply::Error(failure) => {
                session.reply_error(&frame.header, failure.code, &failure.body())
            }
            Reply::Malformed(failure) => {
                service.log_violation(format!(
                    "control request {:#06x}: {}",
                    frame.header.opcode, failure.message
                ));
                session.reply_malformed(&frame.header, failure.code, &failure.body())
            }
            Reply::Shutdown(reason) => {
                let sent = session.reply(&frame.header, &[]);
                if let Some(hook) = service.shutdown_hook.get() {
                    hook(reason);
                }
                sent
            }
        };
        if sent.is_err() {
            break;
        }
    }
    service.diagnostics.record(
        Severity::Trace,
        "ipc",
        format!("control session {session_id} ended"),
    );
}
