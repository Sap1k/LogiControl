// SPDX-License-Identifier: GPL-3.0-or-later

//! The event thread: the single consumer of `RuntimeHandle::events()` and of
//! the service's internal events.
//!
//! - `OutputFaulted` → `DeviceManagerHandle::report_output_fault` for the
//!   attach whose pump faulted (the device layer then detaches, resetting
//!   effects, without writing StopAll to the failed transport, and rescans).
//! - `RuntimeFaulted` → the host is marked faulted (new provider sessions are
//!   refused, control queries keep working), open provider connections are
//!   ended, and the device layer is told to detach so the pump is shut down
//!   (its final StopAll) and the transport closed.
//! - Coordinator events → `mark_used` for a claimed profile, diagnostics, and
//!   a refresh of the cached runtime status (after each batch).
//! - `ProviderOpened` (internal) → version-resource lookup and the recent
//!   applications list (file I/O, so never on a connection or runtime thread).
//!
//! It exits when the runtime reports `Stopped` or `RuntimeFaulted` and the
//! stop token is raised, or when the stop token is raised and the queue is empty.

use crate::service::{InternalEvent, Service};
use logicontrol_common::lock;
use logicontrol_common::{CancelToken, Severity};
use logicontrol_engine::CoordinatorEvent;
use logicontrol_runtime::{EventReceiver, RuntimeEvent};
use logicontrol_store::file_name;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(20);

pub(crate) fn run(
    service: Arc<Service>,
    events: EventReceiver,
    internal: Receiver<InternalEvent>,
    stop: CancelToken,
) {
    loop {
        let first = events.recv_timeout(POLL);
        let mut batch: Vec<RuntimeEvent> = first.into_iter().collect();
        batch.extend(events.drain());
        let mut refresh = false;
        for event in batch {
            refresh |= handle(&service, event);
        }
        while let Ok(event) = internal.try_recv() {
            handle_internal(&service, event);
        }
        if refresh && !service.is_faulted() {
            let _ = service.runtime.refresh(service.options.cleanup_timeout);
        }
        if stop.is_cancelled() {
            // Drain what is left, then exit.
            for event in events.drain() {
                handle(&service, event);
            }
            return;
        }
    }
}

/// Handles one runtime event; returns whether the status cache needs a refresh.
fn handle(service: &Service, event: RuntimeEvent) -> bool {
    match event {
        RuntimeEvent::Coordinator(event) => {
            coordinator_event(service, event);
            true
        }
        RuntimeEvent::OutputFaulted { output } => {
            service.log(
                Severity::Error,
                "output",
                format!("the HID output faulted ({output}); effects were stopped and the wheel is being reset"),
            );
            match (
                service.link.attach_for_output(output),
                service.devices.get(),
            ) {
                (Some(attach), Some(devices)) => devices.report_output_fault(attach),
                _ => service.log(
                    Severity::Warning,
                    "output",
                    format!("the faulted output {output} is no longer attached"),
                ),
            }
            true
        }
        RuntimeEvent::UnsupportedRange { degrees } => {
            service.log(
                Severity::Warning,
                "output",
                format!(
                    "the attached wheel cannot be set to {degrees} degrees; the range was not sent"
                ),
            );
            false
        }
        RuntimeEvent::PriorityUnavailable { detail } => {
            service.log(
                Severity::Info,
                "runtime",
                format!("the effect runtime runs without MMCSS: {detail}"),
            );
            false
        }
        RuntimeEvent::RuntimeFaulted { reason } => {
            service.faulted.store(true, Ordering::SeqCst);
            *lock(&service.fault_reason) = Some(reason.clone());
            service.log(
                Severity::Error,
                "runtime",
                format!("the effect runtime failed and stopped all output: {reason}. Restart the broker to recover."),
            );
            // Provider sessions died with the coordinator.
            service.connections.cancel_all_providers();
            if let (Some(attach), Some(devices)) =
                (service.link.current_attach(), service.devices.get())
            {
                devices.report_output_fault(attach);
            }
            false
        }
        RuntimeEvent::Stopped => false,
    }
}

fn coordinator_event(service: &Service, event: CoordinatorEvent) {
    match event {
        CoordinatorEvent::OwnerChanged {
            session: Some(session),
            executable_path,
        } => {
            let name = executable_path.as_deref().map(file_name).unwrap_or("unknown executable");
            let snapshot = service.devices.snapshot();
            let profile = match (snapshot.selected(), executable_path.as_deref()) {
                (Some(wheel), Some(path)) => service
                    .store
                    .resolve_for_executable(wheel.configuration_id, path)
                    .map(|(info, _)| (wheel.configuration_id, info)),
                _ => None,
            };
            match profile {
                Some((configuration, info)) => {
                    service.log(
                        Severity::Info,
                        "sessions",
                        format!("provider session {} ({name}) owns the wheel with profile \"{}\"", session.get(), info.name),
                    );
                    if let Err(error) =
                        service
                            .store
                            .mark_used(configuration, info.id, service.wall_clock.now())
                    {
                        service.log(
                            Severity::Warning,
                            "profiles",
                            format!("the profile could not be marked as used: {}", error.message),
                        );
                    }
                }
                None => service.log(
                    Severity::Info,
                    "sessions",
                    format!("provider session {} ({name}) owns the wheel with the wheel default", session.get()),
                ),
            }
        }
        CoordinatorEvent::OwnerChanged { session: None, .. } => {
            service.log(Severity::Info, "sessions", "the wheel is no longer owned");
        }
        CoordinatorEvent::LeaseExpired { session } => service.log(
            Severity::Warning,
            "sessions",
            format!(
                "provider session {} stopped responding; its effects were reset and the wheel was stopped",
                session.get()
            ),
        ),
        CoordinatorEvent::ForceTestEnded => {
            service.log(Severity::Info, "force-test", "the force test ended (StopAll sent)");
        }
        CoordinatorEvent::EmergencyStopChanged { latched } => {
            if latched {
                service.log(Severity::Warning, "safety", "Emergency Stop latched; output is held at zero");
            } else {
                service.log(Severity::Warning, "safety", "Emergency Stop was reset");
            }
        }
        CoordinatorEvent::ProfileSettingsApplied { settings } => service.log(
            Severity::Info,
            "profiles",
            format!(
                "settings applied: range {} degrees, master gain {}",
                settings.range_degrees, settings.master_gain
            ),
        ),
    }
}

fn handle_internal(service: &Service, event: InternalEvent) {
    match event {
        InternalEvent::ProviderOpened { executable_path } => {
            let info = service.version_info.lookup(&executable_path);
            lock(&service.application_names)
                .insert(executable_path.clone(), info.product_name.clone());
            if let Err(error) = service.store.record_application(
                &executable_path,
                &info.product_name,
                &info.company_name,
            ) {
                service.log(
                    Severity::Warning,
                    "profiles",
                    format!("the application could not be recorded: {}", error.message),
                );
            }
        }
    }
}
