// SPDX-License-Identifier: GPL-3.0-or-later

//! How the coordinator chooses runtime settings when wheel ownership changes.

use logicontrol_protocol::RuntimeSettings;
use logicontrol_protocol::ipc::ResultCode;

/// Profile selection hooks called synchronously while wheel ownership changes.
///
/// They are called at these points (the same as the legacy
/// `RuntimeSettingsResolver` / `RuntimeSettingsApplier` callbacks):
///
/// - When a session claims the wheel (its first `start_effect` while the
///   wheel is unowned), before the effect starts:
///   [`SettingsPolicy::settings_for_owner`] with that session's executable path,
///   then, if it returned settings, [`SettingsPolicy::admit`]. A rejected or
///   invalid profile makes the start fail with `InvalidArgument`. If the start
///   then fails for another reason, the previous settings are restored and no
///   [`CoordinatorEvent::ProfileSettingsApplied`](crate::CoordinatorEvent::ProfileSettingsApplied) is emitted: a failed claim
///   leaves the runtime settings exactly as they were.
/// - When ownership is released (the owner becomes idle, stops all, closes,
///   loses its lease, Emergency Stop, device removal):
///   [`SettingsPolicy::settings_when_unowned`], then [`SettingsPolicy::admit`];
///   failures are ignored.
///
/// Implementations run on the 500 Hz runtime thread inside the mix loop: they
/// must be fast and must not block, perform I/O, or wait on locks held by
/// other threads. Prepare the answers ahead of time (for example a snapshot of
/// the profile store refreshed by the service). React to the applied settings
/// outside the mix loop via [`CoordinatorEvent::ProfileSettingsApplied`](crate::CoordinatorEvent::ProfileSettingsApplied).
pub trait SettingsPolicy: Send {
    /// Settings for a session that is claiming the wheel. `None` path means the
    /// executable is unknown (the legacy resolver then returned the wheel
    /// default). Return `None` to keep the current settings.
    fn settings_for_owner(&mut self, executable_path: Option<&str>) -> Option<RuntimeSettings>;

    /// Settings for the unowned wheel (normally the wheel default). Return
    /// `None` to keep the current settings.
    fn settings_when_unowned(&mut self) -> Option<RuntimeSettings>;

    /// Final check before resolved settings are applied, for example whether
    /// the selected wheel supports `range_degrees`. The coordinator has already
    /// checked the protocol-wide bounds. The default accepts everything.
    fn admit(&mut self, settings: &RuntimeSettings) -> Result<(), ResultCode> {
        let _ = settings;
        Ok(())
    }
}

/// A [`SettingsPolicy`] without profiles: settings change only through
/// [`Coordinator::set_runtime_settings`](crate::Coordinator::set_runtime_settings).
#[derive(Copy, Clone, Debug, Default)]
pub struct FixedSettingsPolicy;

impl SettingsPolicy for FixedSettingsPolicy {
    fn settings_for_owner(&mut self, _executable_path: Option<&str>) -> Option<RuntimeSettings> {
        None
    }

    fn settings_when_unowned(&mut self) -> Option<RuntimeSettings> {
        None
    }
}
