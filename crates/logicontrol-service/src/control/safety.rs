// SPDX-License-Identifier: GPL-3.0-or-later

//! Emergency Stop, its confirmed reset, and the low-force direction test.

use crate::failure::Failure;
use crate::service::Service;
use logicontrol_common::{SessionId, Severity};
use logicontrol_protocol::ForceTestDirection;
use logicontrol_protocol::control::{ForceTestLease, ForceTestRequest, ResetEmergencyStopRequest};
use logicontrol_protocol::ipc::limits::FORCE_TEST_LEASE_MS;
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use std::sync::atomic::Ordering;

/// Emergency Stop: latch through the runtime with a short timeout; when the
/// runtime does not answer, stop the output directly (pump shutdown: final
/// StopAll, transport closed), tell the device layer to detach, keep a
/// host-side latch that refuses providers, and retry the coordinator latch.
pub(super) fn emergency_stop(service: &Service) {
    match service
        .runtime
        .call(service.options.emergency_stop_timeout, |c, _| {
            c.emergency_stop()
        }) {
        Ok(()) => service.log(
            Severity::Warning,
            "safety",
            "Emergency Stop requested by a control client",
        ),
        Err(error) => {
            service.host_latched.store(true, Ordering::SeqCst);
            service.log(
                Severity::Error,
                "safety",
                format!("Emergency Stop: the runtime did not answer ({error}); stopping the HID output directly"),
            );
            if let Some(attach) = service.link.force_output_stop()
                && let Some(devices) = service.devices.get()
            {
                devices.report_output_fault(attach);
            }
            if !service.is_faulted() {
                let _ = service
                    .runtime
                    .call(service.options.cleanup_timeout, |c, _| c.emergency_stop());
            }
        }
    }
}

/// `ResetEmergencyStop`: only with `confirm`.
pub(super) fn reset_emergency_stop(
    service: &Service,
    request: ResetEmergencyStopRequest,
) -> Result<(), Failure> {
    if !request.confirm {
        return Err(Failure::new(
            ResultCode::InvalidArgument,
            ErrorKind::ConfirmationRequired,
            "confirm",
            "confirm that the wheel is safe before resetting Emergency Stop",
        ));
    }
    service.call(|c, _| c.reset_emergency_stop())?;
    service.host_latched.store(false, Ordering::SeqCst);
    service.log(
        Severity::Warning,
        "safety",
        "Emergency Stop was reset by a control client after confirmation",
    );
    Ok(())
}

/// `SetForceTest` for the control session `control`: stop, or start/renew
/// after checking that the request names the selected, ready wheel.
pub(super) fn force_test(
    service: &Service,
    control: SessionId,
    request: ForceTestRequest,
) -> Result<ForceTestLease, Failure> {
    if request.direction == ForceTestDirection::Stop {
        let code =
            service.call(move |c, now| c.set_force_test(now, control, ForceTestDirection::Stop))?;
        code.map_err(Failure::force_test)?;
        return Ok(ForceTestLease { lease_ms: 0 });
    }
    let snapshot = service.devices.snapshot();
    let wheel_not_ready = || {
        Failure::new(
            ResultCode::DeviceNotReady,
            ErrorKind::WheelNotReady,
            "",
            "the selected wheel is not ready",
        )
    };
    let ambiguous = || {
        Failure::new(
            ResultCode::Conflict,
            ErrorKind::AmbiguousWheel,
            "",
            "select one uniquely identified wheel first",
        )
    };
    let Some(wheel) = snapshot.selected() else {
        return Err(if snapshot.candidates.len() > 1 {
            ambiguous()
        } else {
            wheel_not_ready()
        });
    };
    if wheel.has_identity_conflict {
        return Err(ambiguous());
    }
    if !wheel.is_ready || !snapshot.ready {
        return Err(wheel_not_ready());
    }
    let mismatch = if request.wheel_configuration_id != wheel.configuration_id {
        Some("wheelConfigurationId")
    } else if request.model != wheel.definition.model {
        Some("model")
    } else if request.vendor_id != wheel.vendor_id {
        Some("vendorId")
    } else if request.product_id != wheel.presented_product_id {
        Some("productId")
    } else if request.revision != wheel.version_number {
        Some("revision")
    } else {
        None
    };
    if let Some(field) = mismatch {
        return Err(Failure::new(
            ResultCode::InvalidArgument,
            ErrorKind::ForceTestIdentityMismatch,
            field,
            "the wheel shown does not match the selected wheel; refresh and try again",
        ));
    }
    if service.host_latched.load(Ordering::SeqCst) {
        return Err(Failure::force_test(ResultCode::EmergencyStopLatched));
    }
    let direction = request.direction;
    let code = service.call(move |c, now| {
        let was_active = c.is_force_test_active();
        c.set_force_test(now, control, direction)
            .map(|()| was_active)
    })?;
    let was_active = code.map_err(Failure::force_test)?;
    if !was_active {
        service.log(
            Severity::Info,
            "force-test",
            format!(
                "force test started ({direction:?}) on {}",
                wheel.definition.display_name
            ),
        );
    }
    Ok(ForceTestLease {
        lease_ms: FORCE_TEST_LEASE_MS,
    })
}
