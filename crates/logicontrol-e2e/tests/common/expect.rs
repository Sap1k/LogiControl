// SPDX-License-Identifier: GPL-3.0-or-later

//! What the wheel should receive, computed independently of the broker:
//!
//! - the protocol encoder ([`Wheel`]) formats commands into 8-byte reports;
//! - the legacy golden vectors (`fixtures/legacy/golden_reports.json`, bytes
//!   captured from the .NET implementation that was verified on a physical
//!   Driving Force GT) pin those encodings, except that the constant-force
//!   sign is mirrored (see [`golden_constant_report`]);
//! - a [`Mirror`] — a private `Coordinator` fed the same definitions at the
//!   same broker times — gives the software force and firmware condition
//!   changes the engine must produce.

use logicontrol_common::{Micros, SessionId};
use logicontrol_engine::{ConditionChangeKind, ConditionSlotChange, Coordinator, Mixer};
use logicontrol_hid::report::format_command;
use logicontrol_protocol::catalog::definition;
use logicontrol_protocol::{
    ClassicWheelProtocol, EffectDefinition, EffectUpdateMask, FirmwareSlot, FirmwareSlotOperation,
    LogitechCommand, RuntimeSettings, WheelModel,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

/// The encoder for one wheel model, producing whole output reports.
#[derive(Copy, Clone, Debug)]
pub struct Wheel {
    pub model: WheelModel,
    pub protocol: ClassicWheelProtocol,
}

impl Wheel {
    pub fn new(model: WheelModel) -> Self {
        Self {
            model,
            protocol: ClassicWheelProtocol::new(definition(model)).expect("supported model"),
        }
    }

    /// A command formatted as this wheel's output report.
    pub fn report(&self, command: LogitechCommand) -> Vec<u8> {
        format_command(
            &command,
            self.protocol.report_id(),
            self.protocol.report_len(),
        )
        .expect("formattable command")
    }

    pub fn stop_all(&self) -> Vec<u8> {
        self.report(self.protocol.stop_all())
    }

    pub fn disable_autocenter(&self) -> Vec<u8> {
        self.report(self.protocol.disable_autocenter())
    }

    pub fn autocenter(&self, magnitude: i32) -> Vec<u8> {
        self.report(self.protocol.autocenter_parameters(magnitude))
    }

    pub fn slot0_stop(&self) -> Vec<u8> {
        self.report(self.protocol.slot_stop(FirmwareSlot::CONSTANT))
    }

    pub fn range(&self, degrees: i32) -> Vec<Vec<u8>> {
        self.protocol
            .range(degrees)
            .expect("supported range")
            .as_slice()
            .iter()
            .map(|command| self.report(*command))
            .collect()
    }

    /// Slot-0 constant force.
    pub fn constant(&self, operation: FirmwareSlotOperation, force: i32) -> Vec<u8> {
        self.report(
            self.protocol
                .constant(FirmwareSlot::CONSTANT, operation, force),
        )
    }

    /// The report the output stage sends for a firmware condition change.
    pub fn condition(&self, change: &ConditionSlotChange) -> Vec<u8> {
        let slot = FirmwareSlot::new(change.slot + 1).expect("condition slot");
        match (change.change, change.parameters) {
            (ConditionChangeKind::Stop, _) | (_, None) => {
                self.report(self.protocol.slot_stop(slot))
            }
            (ConditionChangeKind::Start, Some(parameters)) => self.report(self.protocol.condition(
                slot,
                FirmwareSlotOperation::Start,
                &parameters,
            )),
            (ConditionChangeKind::Update, Some(parameters)) => self.report(
                self.protocol
                    .condition(slot, FirmwareSlotOperation::Update, &parameters),
            ),
        }
    }

    /// What the broker writes when it attaches a native wheel, before the
    /// wheel is reported ready, in order:
    ///
    /// 1. the device layer's initialisation on the fresh transport (the
    ///    recorded DFGT order): StopAll, autocenter off, the range, idle
    ///    autocenter strength 0;
    /// 2. the 500 Hz runtime's output-policy reset on attach (it re-sends
    ///    what it has not applied to this output yet): the range, idle
    ///    autocenter strength 0, autocenter off;
    /// 3. the device layer's ready barrier: autocenter off.
    ///
    /// Steps 1 and 2 overlap (the range and the autocenter commands go out
    /// twice). That is redundant but harmless, and it is what the composed
    /// broker does, so it is pinned here exactly.
    pub fn attach_sequence(&self, range: i32) -> Vec<Vec<u8>> {
        let mut sequence = vec![self.stop_all(), self.disable_autocenter()];
        sequence.extend(self.range(range));
        sequence.push(self.autocenter(0));
        sequence.extend(self.range(range));
        sequence.push(self.autocenter(0));
        sequence.push(self.disable_autocenter());
        sequence.push(self.disable_autocenter());
        sequence
    }
}

/// Whether `report` is a slot-0 constant force (start or update).
pub fn is_slot0_force(report: &[u8]) -> bool {
    report.len() > 3 && (report[1] == 0x11 || report[1] == 0x1C)
}

pub fn is_stop_all(report: &[u8]) -> bool {
    report.len() > 1 && report[1] == 0xF3
}

/// Slot-0 force reports in `writes`.
pub fn slot0_forces(writes: &[Vec<u8>]) -> Vec<Vec<u8>> {
    writes
        .iter()
        .filter(|r| is_slot0_force(r))
        .cloned()
        .collect()
}

/// The last slot-0 force report in `writes`.
pub fn last_slot0(writes: &[Vec<u8>]) -> Option<&Vec<u8>> {
    writes.iter().rev().find(|r| is_slot0_force(r))
}

/// The slot-0 force byte the wheel is applying after `writes`: `None` while
/// slot 0 is stopped (never started, or since a StopAll `F3` or a slot-0 stop
/// `13`), otherwise the magnitude byte of the last start/update.
pub fn wire_force(writes: &[Vec<u8>]) -> Option<u8> {
    let mut current = None;
    for report in writes {
        if is_slot0_force(report) {
            current = Some(report[3]);
        } else if report.len() > 1 && (report[1] == 0xF3 || report[1] == 0x13) {
            current = None;
        }
    }
    current
}

/// Whether the wire state matches a software force whose report byte is
/// `expected` (`0x80` is zero force, which a stopped slot also applies).
pub fn wire_force_is(writes: &[Vec<u8>], expected: u8) -> bool {
    match wire_force(writes) {
        Some(byte) => byte == expected,
        None => expected == 0x80,
    }
}

/// The writes at index `mark` and later that change what the wheel does.
///
/// The output stage re-sends the current slot-0 force after every broker
/// render, and the broker renders after every provider request, including
/// the DLL's real-time heartbeat. Those repeats (a slot-0 update whose
/// magnitude equals the force already applied) change nothing on the wheel
/// and arrive at unpredictable times, so exact-sequence assertions compare
/// this view instead of the raw log.
///
/// Also dropped: a zero-force slot-0 update immediately followed by a slot-0
/// stop or StopAll. The runtime publishes the zero force before the stop
/// barrier in the same render, so whether the pump writes the zero update
/// first depends on thread timing; either way the wheel ends stopped.
pub fn effective_since(writes: &[Vec<u8>], mark: usize) -> Vec<Vec<u8>> {
    let is_stop = |report: &Vec<u8>| report.len() > 1 && (report[1] == 0xF3 || report[1] == 0x13);
    let mut current = None;
    let mut out = Vec::new();
    for (index, report) in writes.iter().enumerate() {
        let zero_before_stop = report.len() > 3
            && report[1] == 0x1C
            && report[3] == 0x80
            && writes.get(index + 1).is_some_and(is_stop);
        let repeat =
            zero_before_stop || report.len() > 3 && report[1] == 0x1C && current == Some(report[3]);
        if is_slot0_force(report) {
            current = Some(report[3]);
        } else if report.len() > 1 && (report[1] == 0xF3 || report[1] == 0x13) {
            current = None;
        }
        if index >= mark && !repeat {
            out.push(report.clone());
        }
    }
    out
}

/// Index of the first StopAll at or after `from`.
pub fn stop_all_after(writes: &[Vec<u8>], from: usize) -> Option<usize> {
    writes
        .iter()
        .skip(from)
        .position(|r| is_stop_all(r))
        .map(|i| i + from)
}

/// Whether `haystack` contains `needle` as a contiguous run.
pub fn contains_run(haystack: &[Vec<u8>], needle: &[Vec<u8>]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Lowercase hex of a report (golden vector form).
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn golden_fixture() -> &'static serde_json::Value {
    static GOLDEN: OnceLock<serde_json::Value> = OnceLock::new();
    GOLDEN.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/legacy/golden_reports.json");
        let text =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    })
}

/// The golden vector named `name` (its `bytes`, as hex strings).
pub fn golden(name: &str) -> Vec<String> {
    let vectors = golden_fixture()["vectors"]
        .as_array()
        .expect("vectors array");
    let vector = vectors
        .iter()
        .find(|v| v["name"] == name)
        .unwrap_or_else(|| panic!("golden vector {name} not found"));
    vector["bytes"]
        .as_array()
        .unwrap_or_else(|| panic!("golden vector {name} has no bytes"))
        .iter()
        .map(|b| b.as_str().expect("hex string").to_owned())
        .collect()
}

/// The single report of golden vector `name`.
pub fn golden_report(name: &str) -> String {
    let bytes = golden(name);
    assert_eq!(bytes.len(), 1, "{name} has {} reports", bytes.len());
    bytes[0].clone()
}

/// The legacy golden slot-0 constant-force report that the wheel must now
/// receive for `force` (`operation` is `start` or `update`).
///
/// Recorded deviation: the legacy encoder had the constant-force sign
/// reversed (on a physical wheel a "left" force turned it right; hardware
/// observation 2026-11-29). The fixture byte for magnitude m is now expected
/// for -m, so this returns the vector recorded for `-force`.
pub fn golden_constant_report(model: WheelModel, operation: &str, force: i32) -> String {
    golden_report(&format!(
        "{}_constant_slot0_{operation}_{}",
        golden_model(model),
        -force
    ))
}

/// The golden-vector name prefix of a model.
pub fn golden_model(model: WheelModel) -> &'static str {
    match model {
        WheelModel::DrivingForceGT => "driving_force_g_t",
        WheelModel::G27 => "g27",
        WheelModel::G25 => "g25",
        WheelModel::DrivingForcePro => "driving_force_pro",
    }
}

/// A private coordinator that replays what the game does, at the same broker
/// times, to compute the force and condition changes the broker must emit.
pub struct Mirror {
    pub coordinator: Coordinator,
    session: SessionId,
    handles: HashMap<u32, u32>,
}

impl Mirror {
    pub fn new(now: Micros) -> Self {
        Self::with_settings(now, RuntimeSettings::DEFAULT)
    }

    pub fn with_settings(now: Micros, settings: RuntimeSettings) -> Self {
        let mut coordinator = Coordinator::default();
        coordinator.set_device_ready(now, true);
        coordinator
            .set_runtime_settings(now, settings)
            .expect("valid settings");
        let session = coordinator.open_session(now, None).expect("session");
        Self {
            coordinator,
            session,
            handles: HashMap::new(),
        }
    }

    /// Stores `definition` under the game's handle.
    pub fn upsert(&mut self, now: Micros, game_handle: u32, definition: &EffectDefinition) {
        let existing = self.handles.get(&game_handle).copied().unwrap_or(0);
        let handle = self
            .coordinator
            .upsert_effect(
                now,
                self.session,
                existing,
                EffectUpdateMask::ALL,
                definition,
                false,
            )
            .expect("mirror upsert");
        self.handles.insert(game_handle, handle);
    }

    fn handle(&self, game_handle: u32) -> u32 {
        *self
            .handles
            .get(&game_handle)
            .unwrap_or_else(|| panic!("mirror has no effect {game_handle}"))
    }

    /// `StartEffect` as the DLL sends it (restart always set).
    pub fn start(&mut self, now: Micros, game_handle: u32, iterations: u32, solo: bool) {
        let handle = self.handle(game_handle);
        self.coordinator
            .start_effect(now, self.session, handle, iterations, solo, true)
            .expect("mirror start");
    }

    pub fn stop(&mut self, now: Micros, game_handle: u32) {
        let handle = self.handle(game_handle);
        self.coordinator
            .stop_effect(now, self.session, handle)
            .expect("mirror stop");
    }

    pub fn set_gain(&mut self, now: Micros, gain: i32) {
        self.coordinator
            .set_gain(now, self.session, gain)
            .expect("mirror gain");
    }

    pub fn command(&mut self, now: Micros, command: logicontrol_protocol::ProviderDeviceCommand) {
        self.coordinator
            .device_command(now, self.session, command)
            .expect("mirror command");
    }

    /// The software force at `now` (renews the mirror's lease, as the game's
    /// keep-alive calls renew the broker's).
    pub fn force(&mut self, now: Micros) -> i32 {
        let _ = self.coordinator.heartbeat(now, self.session);
        self.coordinator.render(now).software_force
    }

    /// Firmware condition changes queued since the last call.
    pub fn conditions(&mut self) -> Vec<ConditionSlotChange> {
        let mut changes = Vec::new();
        while let Some(change) = self.coordinator.pop_condition_change() {
            changes.push(change);
        }
        changes
    }
}
