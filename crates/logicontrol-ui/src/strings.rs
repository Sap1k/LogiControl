// SPDX-License-Identifier: GPL-3.0-or-later

//! Every user-visible string that originates in Rust.
//!
//! Strings written in `.slint` files go through `@tr`; strings the Rust side
//! formats (status lines, broker states, validation messages, counters) live
//! here so translation can later be added in one place. Nothing else in the
//! crate may build user-visible text.

use logicontrol_client::ClientError;
use logicontrol_common::Severity;
use logicontrol_protocol::ipc::ErrorKind;
use logicontrol_protocol::model::{DeviceLifecycleState, WheelModel};

use crate::document::ImportFileError;
use crate::reduce::Feature;

pub const APP_NAME: &str = "LogiControl";

// ---- Header and Overview ----------------------------------------------------

pub const STATUS_STARTING: &str = "Starting broker…";
pub const STATUS_STARTING_DETAIL: &str = "Connecting to the per-user force-feedback broker.";
pub const STATUS_STOPPED: &str = "Broker stopped";
pub const STATUS_STOPPED_DETAIL: &str = "Start the broker to manage the wheel.";
pub const STATUS_LAUNCH_FAILED: &str = "Broker could not start";
pub const STATUS_LAUNCH_FAILED_DETAIL: &str = "LogiControl tried to start the broker, but the process exited. Check the details below and try again.";
pub const STATUS_CONNECTION_LOST: &str = "Broker connection lost";
pub const STATUS_EMERGENCY_STOP: &str = "Emergency Stop active";
pub const STATUS_EMERGENCY_STOP_DETAIL: &str =
    "Force output is locked. Inspect the wheel, then use Reset Emergency Stop to recover manually.";
pub const STATUS_CHOOSE_WHEEL: &str = "Choose a wheel";
pub const STATUS_CHOOSE_WHEEL_DETAIL: &str =
    "Several wheels are available. Select the one LogiControl should own.";
pub const STATUS_NO_WHEEL: &str = "No supported wheel found";
pub const STATUS_NO_WHEEL_DETAIL: &str = "Connect a supported classic Logitech wheel.";
pub const STATUS_READY_DETAIL: &str =
    "The Microsoft HID stack is active and LogiControl can accept force feedback.";
pub const NO_GAME: &str = "No game is using force feedback";
pub const WHEEL_DEFAULT: &str = "Wheel default";

/// Header status for a ready wheel, e.g. "Driving Force GT is ready".
pub fn wheel_ready(display_name: &str) -> String {
    format!("{display_name} is ready")
}

/// "Active profile: …" line under the header status.
pub fn active_profile(profile: &str) -> String {
    format!("Active profile: {profile}")
}

pub fn degrees(value: i32) -> String {
    format!("{value}°")
}

pub fn percent(value: i32) -> String {
    format!("{value}%")
}

/// One decimal place, e.g. "48.7%".
pub fn percent_1(normalized: f64) -> String {
    format!("{:.1}%", normalized * 100.0)
}

/// Signed angle with one decimal place, e.g. "-123.4°".
pub fn angle_1(value: f64) -> String {
    format!("{value:.1}°")
}

pub fn of_range(range_degrees: i32) -> String {
    format!("of {range_degrees}° steering range")
}

pub fn selection_automatic(wheel: &str) -> String {
    format!("LogiControl drives the first ready supported wheel. Now: {wheel}.")
}

pub fn selection_manual(wheel: &str) -> String {
    format!("LogiControl drives only the wheel you chose: {wheel}.")
}

// ---- Wheel lifecycle (ported from MainViewModel.LifecycleText/FriendlyReason) ----

/// Short status for a wheel that is not ready yet.
pub fn lifecycle_text(state: DeviceLifecycleState) -> &'static str {
    match state {
        DeviceLifecycleState::Absent => "Wheel disconnected",
        DeviceLifecycleState::Observed => "Checking wheel",
        DeviceLifecycleState::Identified => "Wheel identified",
        DeviceLifecycleState::Calibrating => "Center the wheel",
        DeviceLifecycleState::Switching => "Switching wheel mode",
        DeviceLifecycleState::AwaitingNativeMode => "Waiting for native mode",
        DeviceLifecycleState::NativeModeReady => "Preparing wheel",
        DeviceLifecycleState::Attached => "Wheel attached",
        DeviceLifecycleState::Faulted => "Wheel needs attention",
        DeviceLifecycleState::WaitingForPower => "Waiting for wheel power",
    }
}

/// Explanation for a broker lifecycle reason code.
pub fn friendly_reason(reason: &str) -> &'static str {
    match reason {
        "selection-required" => "Choose which wheel LogiControl should use.",
        "no-supported-wheel" => "Connect a supported classic Logitech wheel.",
        "selected-device-absent" => "The selected wheel is not connected.",
        "compatibility-device-observed" => {
            "Turn the wheel, then return it to center so setup can continue."
        }
        "ambiguous-physical-correlation" => {
            "The wheel could not be identified unambiguously. Review the Wheel page."
        }
        "waiting-for-wheel-power" => {
            "Waiting for the wheel's power-on calibration. Check its power supply; LogiControl will retry automatically."
        }
        _ if reason.to_ascii_lowercase().contains("fault") => {
            "The wheel connection failed. Reconnect it and review Diagnostics."
        }
        _ => "LogiControl is preparing the selected wheel.",
    }
}

pub fn model_name(model: WheelModel) -> &'static str {
    match model {
        WheelModel::DrivingForcePro => "Driving Force Pro",
        WheelModel::G25 => "G25",
        WheelModel::DrivingForceGT => "Driving Force GT",
        WheelModel::G27 => "G27",
    }
}

pub const WHEEL_CONNECTED_READY: &str = "Connected, ready";
pub const WHEEL_SAVED_DISCONNECTED: &str = "Saved, not connected";
pub const WHEEL_CONFLICT: &str = "Identity conflict, output disabled";
pub const IDENTITY_WARNING: &str = "This connection matches more than one saved wheel. Output is disabled; keep both profiles and remove only the stale disconnected entry after identifying it.";

pub const REMOVE_HINT_CONNECTED: &str = "Disconnect this wheel before removing its saved settings.";
pub const REMOVE_HINT_DISCONNECTED: &str = "Removes this wheel's saved defaults and game profiles.";
pub const REMOVE_HINT_BROKER: &str = "Start the broker to remove a saved wheel.";

pub const PROFILE_WHEEL_DETAIL: &str =
    "Each profile applies to a game on this wheel. Other wheels keep their own profiles.";
pub const PROFILE_WHEEL_DISCONNECTED: &str =
    "This wheel is disconnected. Changes are saved for its next connection.";

/// Formats a USB ID as four upper-case hex digits with a prefix, e.g. "0xC29A".
pub fn hex_id(value: u16) -> String {
    format!("0x{value:04X}")
}

/// Formats a BCD revision, e.g. 0x1326 -> "1326".
pub fn revision(value: u16) -> String {
    format!("{value:04X}")
}

pub fn report_bytes(len: u16) -> String {
    if len == 0 {
        NOT_AVAILABLE.to_owned()
    } else {
        format!("{len} bytes")
    }
}

pub const NOT_AVAILABLE: &str = "Not available";

/// Identity line shown on the force test card; the broker refuses a test
/// whose echoed identity does not match.
pub fn force_target(model: WheelModel, vendor_id: u16, product_id: u16, revision: u16) -> String {
    format!(
        "{}, VID {vendor_id:04X}, PID {product_id:04X}, revision {revision:04X}",
        model_name(model)
    )
}

// ---- Tuning editor -------------------------------------------------------------

/// Inline message for a rejected numeric entry.
pub fn entry_range_error(minimum: i32, maximum: i32) -> String {
    format!("Enter a whole number from {minimum} to {maximum}.")
}

pub fn saved_at(time: &str) -> String {
    format!("Saved at {time}")
}

pub const NAME_TOO_LONG: &str = "Use at most 128 characters.";
pub const NAME_REQUIRED: &str = "Enter a profile name.";
pub const EXECUTABLE_TAKEN: &str =
    "Another profile on this wheel already uses this executable. Edit that profile instead.";

// ---- Input test -------------------------------------------------------------------

pub const INPUT_HINT: &str =
    "Move each control through its full travel. Observations reset when this page closes.";
pub const NO_SAMPLES: &str = "No samples yet";
pub const FORCE_DISABLED_GAME: &str = "Testing is unavailable while a game is connected.";
pub const FORCE_DISABLED_ESTOP: &str = "Testing is unavailable while Emergency Stop is latched.";
pub const FORCE_HOLDING_LEFT: &str = "Applying force to the left";
pub const FORCE_HOLDING_RIGHT: &str = "Applying force to the right";

pub fn observed_steering(min: i32, max: i32, center_offset: f64, spread: f64) -> String {
    format!(
        "Observed steering: {min} to {max}. Current center offset: {:.1}%. Center stability: {:.1}%.",
        center_offset * 100.0,
        spread * 100.0
    )
}

// ---- Diagnostics --------------------------------------------------------------------

pub fn severity(severity: Severity) -> &'static str {
    match severity {
        Severity::Trace => "Trace",
        Severity::Info => "Info",
        Severity::Warning => "Warning",
        Severity::Error => "Error",
    }
}

pub fn events_summary(shown: usize, total: usize) -> String {
    format!(
        "Showing {shown} of the newest {total} events. The support bundle includes up to 256 recent events."
    )
}

pub const MEMORY_INTEGRITY_ON: &str = "On";
pub const MEMORY_INTEGRITY_OFF: &str = "Off";
pub const MEMORY_INTEGRITY_UNKNOWN: &str = "Unknown";

pub const LABEL_BROKER_VERSION: &str = "Broker version";
pub const LABEL_OS: &str = "Windows";
pub const LABEL_MEMORY_INTEGRITY: &str = "Memory Integrity";
pub const LABEL_PROTOCOL: &str = "Control protocol";
pub const LABEL_TICKS: &str = "Mixer ticks";
pub const LABEL_MISSED: &str = "Missed deadlines";
pub const LABEL_OVERRUNS: &str = "Overruns";
pub const LABEL_COMMANDS: &str = "Commands";
pub const LABEL_HID_SUBMISSIONS: &str = "HID submissions";
pub const LABEL_HID_COMPLETIONS: &str = "HID completions";
pub const LABEL_WRITE_FAILURES: &str = "Write failures";
pub const LABEL_QUEUE_DEPTH: &str = "Maximum queue depth";

/// Thousands separators for counters ("1,234,567"). Locale-neutral for now.
pub fn count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

// ---- Settings and dialogs ---------------------------------------------------------------

pub fn version(version: &str) -> String {
    format!("LogiControl {version}")
}

pub const LICENSE: &str = "GPL-3.0-or-later";
pub const PROJECT_URL: &str = "https://github.com/Sap1k/LogiControl";
pub const ISSUES_URL: &str = "https://github.com/Sap1k/LogiControl/issues";
pub const BROKER_RUNNING_DETAIL: &str =
    "Runs per user and owns force feedback for the selected wheel.";
pub const BROKER_STOPPED_DETAIL: &str = "Not running. Games fall back to no force feedback.";

pub const CONFIRM_RESET_TITLE: &str = "Reset Emergency Stop";
pub const CONFIRM_RESET_MESSAGE: &str = "Reset Emergency Stop and allow force output again? Check the wheel and clear the area around it first.";
pub const CONFIRM_RESET_ACCEPT: &str = "Reset Emergency Stop";
pub const CONFIRM_RESET_CANCEL: &str = "Keep stopped";
pub const CONFIRM_DELETE_TITLE: &str = "Delete profile";
pub const CONFIRM_REMOVE_TITLE: &str = "Remove saved wheel";
pub const CANCEL: &str = "Cancel";
pub const DELETE: &str = "Delete";
pub const REMOVE: &str = "Remove";

pub fn confirm_delete_profile(name: &str) -> String {
    format!("Delete the profile ‘{name}’? This cannot be undone.")
}

pub fn confirm_remove_wheel(name: &str) -> String {
    format!(
        "Remove {name} from your saved wheels? This removes its wheel default, all game profiles, and any unsaved edits for this wheel. Reconnecting it creates a new configuration with default settings."
    )
}

pub const MSG_COPIED: &str = "Copied to the clipboard.";
pub const MSG_EMERGENCY_TITLE: &str = "Emergency Stop latched";
pub const MSG_EMERGENCY_TEXT: &str = "Force output stays disabled until you reset it manually.";
pub const MSG_PROFILE_SAVED: &str = "Profile saved and applied where active.";
pub const DEMO_LAUNCH_ERROR: &str = "The broker exited during startup (STATUS_DLL_NOT_FOUND). Reinstall LogiControl or check that the installation folder is complete.";
pub const MSG_MOCK_TITLE: &str = "Preview data";
pub const MSG_MOCK_TEXT: &str =
    "This window shows mock data. It is not connected to a broker or a wheel.";

pub fn import_summary(add: usize, replace: usize, skip: usize, reject: usize) -> String {
    let mut parts = Vec::new();
    if add > 0 {
        parts.push(format!("{add} to add"));
    }
    if replace > 0 {
        parts.push(format!("{replace} to replace"));
    }
    if skip > 0 {
        parts.push(format!("{skip} to skip"));
    }
    if reject > 0 {
        parts.push(format!("{reject} rejected, nothing will be imported"));
    }
    if parts.is_empty() {
        "Nothing to import".to_owned()
    } else {
        parts.join(", ")
    }
}

// ---- Connection, errors and messages ------------------------------------------------

pub const STATUS_LOADING: &str = "Loading wheel information…";
pub const STATUS_VERSION_MISMATCH: &str = "Broker version mismatch";
pub const STATUS_NOT_OWNED: &str = "Broker belongs to another user";
pub const STATUS_NOT_OWNED_DETAIL: &str = "A broker pipe exists but is owned by another Windows account. LogiControl refuses to talk to it. Sign out other sessions or restart Windows.";
pub const MSG_BUILD_NOTE_TITLE: &str = "No broker connection in this build";
pub const BUILD_NOTE_NO_BROKER: &str = "This build cannot connect to a real broker yet; that arrives with the next work package. Run with --mock to try the control panel against a simulated broker.";
pub const MSG_RECONNECTED: &str = "Connected to the broker again.";
pub const RETRY: &str = "Retry";
pub const START_BROKER: &str = "Start broker";
pub const OPEN_DIAGNOSTICS: &str = "Open Diagnostics";
pub const NONE_YET: &str = "none yet";
pub const SAVED: &str = "Saved";
pub const SAVE: &str = "Save";
pub const DISCARD: &str = "Discard";

pub fn version_mismatch(major: u16, minor: u16) -> String {
    format!(
        "The broker speaks protocol {major}.{minor}, which this control panel does not support. Install matching versions of LogiControl."
    )
}

/// Detail line for a lost connection.
pub fn connection_lost_detail(error: &ClientError) -> String {
    format!(
        "{} LogiControl keeps trying to reconnect.",
        client_error(error)
    )
}

/// Process exit code, hexadecimal for NTSTATUS-style values.
pub fn exit_code(code: i64) -> String {
    if !(-0xFFFF..=0xFFFF).contains(&code) {
        format!("0x{:08X}", code as u32)
    } else {
        code.to_string()
    }
}

/// User-facing sentence for every broker error kind.
pub fn error_kind_text(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Unspecified => "The broker refused the request.",
        ErrorKind::Internal => "The broker hit an internal error. Details are in Diagnostics.",
        ErrorKind::MalformedRequest => {
            "The broker could not read the request. Install matching versions of LogiControl."
        }
        ErrorKind::UnsupportedOperation => "This broker does not support that operation.",
        ErrorKind::RangeUnsupported => "This wheel does not support that steering range.",
        ErrorKind::PercentOutOfRange => "Percentages must be between 0 and 100.",
        ErrorKind::NameRequired => "Enter a profile name.",
        ErrorKind::TextTooLong => "This text is too long.",
        ErrorKind::PathRequired => "Choose the game's executable.",
        ErrorKind::PathNotExecutable => "Choose a program file ending in .exe.",
        ErrorKind::PathTooLong => "The executable path is too long.",
        ErrorKind::DuplicateExecutable => {
            "Another profile on this wheel already uses this executable. Edit that profile instead."
        }
        ErrorKind::ProfileLimit => "This wheel already has the maximum of 256 profiles.",
        ErrorKind::ProfileNotFound => {
            "This profile no longer exists. It may have been deleted elsewhere."
        }
        ErrorKind::WheelLimit => "The maximum number of saved wheels has been reached.",
        ErrorKind::WheelNotFound => "This wheel is no longer known to the broker.",
        ErrorKind::WheelNotReady => "The wheel is not ready yet.",
        ErrorKind::WheelConnected => "Disconnect this wheel before removing its saved settings.",
        ErrorKind::AmbiguousWheel => {
            "The wheel could not be identified unambiguously. Review the Wheel page."
        }
        ErrorKind::IdentityConflict => "This connection matches more than one saved wheel.",
        ErrorKind::ProviderActive => "A game is using force feedback, so the test is unavailable.",
        ErrorKind::EmergencyStopLatched => {
            "Emergency Stop is latched. Reset it before using force output."
        }
        ErrorKind::ForceTestIdentityMismatch => {
            "The selected wheel changed. Check the wheel shown and press again."
        }
        ErrorKind::ConfirmationRequired => {
            "The broker needs an explicit confirmation for this action."
        }
        ErrorKind::InputMonitorBusy => "Another LogiControl window is already monitoring input.",
        ErrorKind::StoreWriteFailed => {
            "The profile store could not be written. Check free disk space and permissions."
        }
        ErrorKind::StoreSchemaUnsupported => {
            "The profile store was written by a newer LogiControl."
        }
        ErrorKind::StoreCorrupt => {
            "The profile store is damaged. A copy was kept; see Diagnostics."
        }
        ErrorKind::ImportModelMismatch => "This file was exported for a different wheel model.",
        ErrorKind::ImportSchemaUnsupported => "This profile file version is not supported.",
        ErrorKind::ImportTooLarge => "This profile file is larger than 4 MB.",
    }
}

/// User-facing sentence for a failed request. Never shows a raw result code.
pub fn client_error(error: &ClientError) -> &'static str {
    match error {
        ClientError::NotRunning => "The broker is not running.",
        ClientError::ServerNotOwnedByUser => STATUS_NOT_OWNED_DETAIL,
        ClientError::VersionMismatch { .. } => {
            "The broker speaks a protocol version this control panel does not support."
        }
        ClientError::Timeout => "The broker did not answer in time.",
        ClientError::Disconnected => "The connection to the broker was lost.",
        ClientError::Broker { kind, .. } => error_kind_text(*kind),
        ClientError::Protocol(_) => {
            "The broker sent a reply this control panel does not understand."
        }
    }
}

pub fn not_available(feature: Feature) -> String {
    let what = match feature {
        Feature::FilePicker => "Choosing files",
        Feature::FileSave => "Saving files",
        Feature::Clipboard => "Copying to the clipboard",
        Feature::OpenLink => "Opening links",
        Feature::BrokerLaunch => "Starting the broker",
        Feature::BrokerStop => "Stopping the broker",
        Feature::LaunchAtSignIn => "Changing launch at sign-in",
        Feature::Persistence => "Saving preferences",
        Feature::WindowControl => "Hiding the window",
    };
    format!("{what} is not available in this build.")
}

pub const MSG_PROFILE_DELETED: &str = "Profile deleted.";
pub const MSG_WHEEL_REMOVED: &str = "Saved wheel removed.";
pub const MSG_WHEEL_GONE_DISCARDED: &str =
    "The wheel you were editing was removed. Its unsaved changes were discarded.";
pub const MSG_PROFILE_GONE_KEPT: &str =
    "The profile you were editing was deleted elsewhere. Your changes are kept as a new profile.";
pub const MSG_EMERGENCY_FAILED_TITLE: &str = "Emergency Stop could not be confirmed";
pub const NEW_PROFILE_NAME: &str = "New game profile";

pub fn emergency_failed(error: &ClientError) -> String {
    format!(
        "{} Unplug the wheel's power if it is still moving.",
        client_error(error)
    )
}

pub fn profile_saved(name: &str) -> String {
    format!("Saved ‘{name}’. It applies whenever that game takes force feedback.")
}

pub fn copy_name(name: &str) -> String {
    format!("{name} copy")
}

pub fn already_has_profile(name: &str) -> String {
    format!("This game already has the profile ‘{name}’. It is open for editing.")
}

pub fn file_failed(error: &str) -> String {
    format!("The file could not be used: {error}")
}

pub fn bundle_failed(error: &str) -> String {
    format!("The support bundle could not be built: {error}")
}

pub fn exported(count: usize, path: &str) -> String {
    format!("Exported {count} profile(s) to {path}.")
}

pub fn bundle_saved(events: usize, path: &str) -> String {
    format!("Support bundle with {events} recent event(s) saved to {path}.")
}

pub fn today_at(time: &str) -> String {
    format!("Today {time}")
}

// ---- Import ---------------------------------------------------------------------------

pub const IMPORT_FAILED_TITLE: &str = "Import not possible";
pub const IMPORT_DONE_TITLE: &str = "Profiles imported";
pub const IMPORT_NOT_COMMITTED: &str =
    "Nothing was imported because at least one profile was rejected. Review the list.";
pub const IMPORT_CHECKING: &str = "Checking the file…";
pub const IMPORT_REASON_KEEP: &str = "A profile for this executable already exists and is kept.";
pub const IMPORT_NEEDS_RELINK: &str = "No executable path in the file. Export again with local executable paths, or add this game manually.";

pub fn import_reason_replace(existing: &str) -> String {
    format!("Overwrites the existing profile ‘{existing}’.")
}

pub fn import_done(added: u32, replaced: u32, skipped: u32) -> String {
    format!("{added} added, {replaced} replaced, {skipped} skipped.")
}

pub fn import_file_error(error: &ImportFileError) -> String {
    match error {
        ImportFileError::Empty => "The file is empty.".to_owned(),
        ImportFileError::TooLarge { .. } => error_kind_text(ErrorKind::ImportTooLarge).to_owned(),
        ImportFileError::Malformed(_) => "The file is not a LogiControl profile export.".to_owned(),
        ImportFileError::SchemaUnsupported(_) => {
            error_kind_text(ErrorKind::ImportSchemaUnsupported).to_owned()
        }
        ImportFileError::TooManyProfiles(n) => {
            format!("The file holds {n} profiles; at most 256 can be imported.")
        }
        ImportFileError::ModelMismatch { file, wheel } => format!(
            "This file was exported for a {}; the selected wheel is a {}.",
            model_name(*file),
            model_name(*wheel)
        ),
    }
}

// ---- Input test and force test ----------------------------------------------------------

pub const AXIS_STEERING: &str = "Steering";
pub const AXIS_ACCELERATOR: &str = "Accelerator";
pub const AXIS_BRAKE: &str = "Brake";
pub const AXIS_CLUTCH: &str = "Clutch";
pub const AXIS_HAT: &str = "Hat switch";
pub const NO_WHEEL_SELECTED: &str = "No wheel selected";
pub const FORCE_DISABLED_BROKER: &str = "Testing needs a running broker.";
pub const FORCE_DISABLED_NO_WHEEL: &str = "Select a wheel to test force feedback.";
pub const FORCE_DISABLED_NOT_READY: &str = "Testing is available once the selected wheel is ready.";
pub const FORCE_DISABLED_CONFLICT: &str =
    "Testing is unavailable while the wheel's identity is ambiguous.";
pub const FORCE_STOPPED_NO_ANSWER: &str =
    "The test stopped because the broker did not confirm it in time. Press again to retry.";
pub const FORCE_STOPPED_LATE: &str =
    "The test stopped because a reply arrived late. Press again to retry.";

pub fn usage_generic(page: u16, usage: u16) -> String {
    format!("Usage {page:04X}:{usage:04X}")
}

pub fn input_error(error: &str) -> String {
    format!("Input monitoring stopped: {error}")
}

pub fn possibly_stuck(names: &str) -> String {
    format!("Possible stuck control: {names}. Move it through its full travel to verify.")
}

pub fn possibly_noisy(names: &str) -> String {
    format!("Possible noisy input: {names}.")
}

// ---- Confirmations ------------------------------------------------------------------------

pub const CONFIRM_STOP_TITLE: &str = "Stop broker";
pub const CONFIRM_STOP_MESSAGE: &str =
    "A game is currently using force feedback. Stop the broker and all force now?";
pub const CONFIRM_STOP_ACCEPT: &str = "Stop broker";
pub const CONFIRM_STOP_CANCEL: &str = "Keep running";
pub const CONFIRM_UNSAVED_TITLE: &str = "Unsaved changes";
pub const CONFIRM_UNSAVED_MESSAGE: &str = "Save your changes before continuing?";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_groups_thousands() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1_000), "1,000");
        assert_eq!(count(1_234_567), "1,234,567");
        assert_eq!(count(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn force_target_matches_documented_format() {
        assert_eq!(
            force_target(WheelModel::DrivingForceGT, 0x046D, 0xC29A, 0x1326),
            "Driving Force GT, VID 046D, PID C29A, revision 1326"
        );
    }

    #[test]
    fn friendly_reason_falls_back() {
        assert_eq!(
            friendly_reason("selection-required"),
            "Choose which wheel LogiControl should use."
        );
        assert_eq!(
            friendly_reason("hid-write-Fault"),
            "The wheel connection failed. Reconnect it and review Diagnostics."
        );
        assert_eq!(
            friendly_reason("anything"),
            "LogiControl is preparing the selected wheel."
        );
    }

    #[test]
    fn import_summary_lists_non_zero_parts() {
        assert_eq!(import_summary(0, 0, 0, 0), "Nothing to import");
        assert_eq!(import_summary(2, 1, 0, 0), "2 to add, 1 to replace");
        assert_eq!(
            import_summary(1, 0, 1, 1),
            "1 to add, 1 to skip, 1 rejected, nothing will be imported"
        );
    }
}
