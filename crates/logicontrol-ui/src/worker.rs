// SPDX-License-Identifier: GPL-3.0-or-later

//! Off-UI-thread execution of request effects.
//!
//! - [`RequestWorker`]: one thread, one `ControlApi`, requests in order.
//! - [`SafetyWorker`]: a separate thread with its own `ControlApi`, used only
//!   for Emergency Stop and the force test. Its mailbox keeps at most one
//!   queued start/renew (latest wins); a Stop or Emergency Stop discards any
//!   queued start/renew and is sent next, so safety requests never wait
//!   behind a slow save on the main connection.
//!
//! Both take an [`ApiFactory`], called once on the worker thread before the
//! first request, so the host can plug in the pipe client (whose reconnect
//! logic lives inside its `ControlApi` implementation). Results are handed to
//! a [`Sink`] as [`UiEvent`]s; the app posts them to the Slint event loop.

use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;

use logicontrol_client::{ClientError, ControlApi};

use crate::reduce::{Effect, Request, Response, SafetyRequest, UiEvent};
use crate::state::RequestId;

/// Creates the `ControlApi` a worker uses. Called on the worker thread.
pub type ApiFactory = Box<dyn FnOnce() -> Box<dyn ControlApi> + Send>;

/// Receives completion events from a worker thread.
pub type Sink = Arc<dyn Fn(UiEvent) + Send + Sync>;

/// Runs one main-worker request.
pub fn execute(api: &mut dyn ControlApi, request: &Request) -> Result<Response, ClientError> {
    Ok(match request {
        Request::Overview { if_changed_since } => {
            Response::Overview(api.overview(*if_changed_since)?)
        }
        Request::SelectWheel { device } => Response::SelectWheel(api.select_wheel(*device)?),
        Request::Profiles { wheel } => Response::Profiles(api.profiles(*wheel)?),
        Request::ValidateProfile(r) => Response::ValidateProfile(api.validate_profile(r)?),
        Request::UpsertProfile(r) => Response::UpsertProfile(api.upsert_profile(r)?),
        Request::DeleteProfile(r) => {
            api.delete_profile(r)?;
            Response::DeleteProfile
        }
        Request::SetWheelDefault(r) => Response::SetWheelDefault(api.set_wheel_default(r)?),
        Request::ImportProfiles(r) => Response::ImportProfiles(api.import_profiles(r)?),
        Request::RemoveWheelConfiguration { wheel } => {
            api.remove_wheel_configuration(*wheel)?;
            Response::RemoveWheelConfiguration
        }
        Request::RecentApplications => Response::RecentApplications(api.recent_applications()?),
        Request::StartInputMonitor => {
            api.start_input_monitor()?;
            Response::StartInputMonitor
        }
        Request::InputSnapshot { after_sequence } => {
            Response::InputSnapshot(api.input_snapshot(*after_sequence)?)
        }
        Request::StopInputMonitor => {
            api.stop_input_monitor()?;
            Response::StopInputMonitor
        }
        Request::Diagnostics => Response::Diagnostics(api.diagnostics()?),
        Request::DiagnosticEvents(r) => Response::DiagnosticEvents(api.diagnostic_events(r)?),
        Request::ResetEmergencyStop => {
            api.reset_emergency_stop()?;
            Response::ResetEmergencyStop
        }
        Request::BrokerInfo => Response::BrokerInfo(api.broker_info()?),
    })
}

/// Runs one safety request.
pub fn execute_safety(
    api: &mut dyn ControlApi,
    request: &SafetyRequest,
) -> Result<Response, ClientError> {
    Ok(match request {
        SafetyRequest::EmergencyStop => {
            api.emergency_stop()?;
            Response::EmergencyStop
        }
        SafetyRequest::ForceTest(r) => Response::ForceTest(api.set_force_test(r)?),
    })
}

/// Runs a request effect at once, on the calling thread: a
/// [`Effect::Request`] on `main`, a [`Effect::Safety`] request on `safety`.
/// Returns its completion; `None` for any other effect.
pub fn run_inline(
    main: &mut dyn ControlApi,
    safety: &mut dyn ControlApi,
    effect: &Effect,
) -> Option<UiEvent> {
    match effect {
        Effect::Request { id, request } => Some(UiEvent::Completed {
            id: *id,
            result: execute(main, request),
        }),
        Effect::Safety { id, request } => Some(UiEvent::Completed {
            id: *id,
            result: execute_safety(safety, request),
        }),
        _ => None,
    }
}

/// Executes main-worker requests in order on its own thread.
pub struct RequestWorker {
    sender: mpsc::Sender<(RequestId, Request)>,
}

impl RequestWorker {
    pub fn spawn(factory: ApiFactory, sink: Sink) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::channel::<(RequestId, Request)>();
        thread::Builder::new()
            .name("logicontrol-ui-requests".into())
            .spawn(move || {
                let mut api = factory();
                // Ends when the worker (sender) is dropped.
                while let Ok((id, request)) = receiver.recv() {
                    let result = execute(api.as_mut(), &request);
                    sink(UiEvent::Completed { id, result });
                }
            })?;
        Ok(Self { sender })
    }

    /// Queues a request. Returns `false` when the worker thread is gone and
    /// the request was not queued; the caller answers it itself (the app
    /// completes it with `Disconnected`).
    pub fn submit(&self, id: RequestId, request: Request) -> bool {
        self.sender.send((id, request)).is_ok()
    }
}

/// The safety mailbox: Emergency Stop, then Stop, then the latest start/renew.
#[derive(Default)]
pub struct Mailbox {
    emergency: VecDeque<RequestId>,
    stop: Option<(RequestId, SafetyRequest)>,
    latest: Option<(RequestId, SafetyRequest)>,
    shutdown: bool,
}

impl Mailbox {
    /// Adds a request; returns the IDs it supersedes (never sent).
    pub fn push(&mut self, id: RequestId, request: SafetyRequest) -> Vec<RequestId> {
        let mut superseded = Vec::new();
        match request {
            SafetyRequest::EmergencyStop => {
                self.emergency.push_back(id);
                superseded.extend(self.latest.take().map(|(old, _)| old));
            }
            r if r.is_stop() => {
                superseded.extend(self.latest.take().map(|(old, _)| old));
                if let Some((old, _)) = self.stop.replace((id, r)) {
                    superseded.push(old);
                }
            }
            r => {
                if let Some((old, _)) = self.latest.replace((id, r)) {
                    superseded.push(old);
                }
            }
        }
        superseded
    }

    /// Next request to send, in priority order.
    pub fn pop(&mut self) -> Option<(RequestId, SafetyRequest)> {
        if let Some(id) = self.emergency.pop_front() {
            return Some((id, SafetyRequest::EmergencyStop));
        }
        self.stop.take().or_else(|| self.latest.take())
    }
}

type Shared = Arc<(Mutex<Mailbox>, Condvar)>;

/// Executes safety requests on a dedicated thread and connection.
pub struct SafetyWorker {
    shared: Shared,
    sink: Sink,
}

impl SafetyWorker {
    pub fn spawn(factory: ApiFactory, sink: Sink) -> std::io::Result<Self> {
        let shared: Shared = Arc::new((Mutex::new(Mailbox::default()), Condvar::new()));
        let thread_shared = shared.clone();
        let thread_sink = sink.clone();
        thread::Builder::new()
            .name("logicontrol-ui-safety".into())
            .spawn(move || {
                let mut api = factory();
                let (lock, ready) = &*thread_shared;
                loop {
                    let next = {
                        let mut mailbox = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        loop {
                            if let Some(next) = mailbox.pop() {
                                break Some(next);
                            }
                            if mailbox.shutdown {
                                break None;
                            }
                            mailbox = ready.wait(mailbox).unwrap_or_else(PoisonError::into_inner);
                        }
                    };
                    let Some((id, request)) = next else { return };
                    let result = execute_safety(api.as_mut(), &request);
                    thread_sink(UiEvent::Completed { id, result });
                }
            })?;
        Ok(Self { shared, sink })
    }

    pub fn submit(&self, id: RequestId, request: SafetyRequest) {
        let (lock, ready) = &*self.shared;
        let superseded = lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(id, request);
        ready.notify_one();
        for old in superseded {
            (self.sink)(UiEvent::Superseded { id: old });
        }
    }
}

impl Drop for SafetyWorker {
    fn drop(&mut self) {
        let (lock, ready) = &*self.shared;
        lock.lock().unwrap_or_else(PoisonError::into_inner).shutdown = true;
        ready.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_common::ConfigurationId;
    use logicontrol_protocol::control::ForceTestRequest;
    use logicontrol_protocol::model::{ForceTestDirection, WheelModel};
    use uuid::Uuid;

    fn force(direction: ForceTestDirection) -> SafetyRequest {
        SafetyRequest::ForceTest(ForceTestRequest {
            wheel_configuration_id: ConfigurationId(Uuid::nil()),
            direction,
            model: WheelModel::DrivingForceGT,
            vendor_id: 0x046D,
            product_id: 0xC29A,
            revision: 0x1326,
        })
    }

    #[test]
    fn latest_start_wins() {
        let mut m = Mailbox::default();
        assert!(m.push(1, force(ForceTestDirection::Left)).is_empty());
        assert_eq!(m.push(2, force(ForceTestDirection::Left)), vec![1]);
        assert_eq!(m.pop().map(|(id, _)| id), Some(2));
        assert!(m.pop().is_none());
    }

    #[test]
    fn stop_preempts_queued_start_and_runs_first() {
        let mut m = Mailbox::default();
        m.push(1, force(ForceTestDirection::Left));
        assert_eq!(m.push(2, force(ForceTestDirection::Stop)), vec![1]);
        // Direction change: stop then a new start, in that order.
        assert!(m.push(3, force(ForceTestDirection::Right)).is_empty());
        assert_eq!(m.pop().map(|(id, _)| id), Some(2));
        assert_eq!(m.pop().map(|(id, _)| id), Some(3));
    }

    #[test]
    fn emergency_stop_goes_first_and_drops_starts() {
        let mut m = Mailbox::default();
        m.push(1, force(ForceTestDirection::Stop));
        m.push(2, force(ForceTestDirection::Right));
        assert_eq!(m.push(3, SafetyRequest::EmergencyStop), vec![2]);
        assert_eq!(m.pop(), Some((3, SafetyRequest::EmergencyStop)));
        assert_eq!(m.pop().map(|(id, _)| id), Some(1));
        assert!(m.pop().is_none());
    }
}
