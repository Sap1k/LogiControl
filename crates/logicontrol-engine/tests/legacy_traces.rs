// SPDX-License-Identifier: GPL-3.0-or-later

//! Replays every scripted trace in `fixtures/legacy/engine_traces` against the
//! Rust engine/coordinator and compares every recorded output.
//!
//! The traces record the legacy implementation, bugs included. Where a
//! deliberate fix changes a recorded value, the difference is listed in
//! [`DEVIATIONS`] (trace, step, field, legacy value, new value, reason). The
//! player fails on any unlisted difference and on any listed deviation that no
//! longer occurs. Every difference is collected and printed as a ready-made
//! table row, so a failing run shows all of them at once. Condition changes
//! are compared as two whole-list fields per render: `condition_changes`
//! (`kind@firmware_slot#handle`) and `condition_changes.parameters`.
//!
//! Fixes visible in the traces: 1 (a failed claim restores the settings),
//! 8 (an update cannot change an effect's kind) and 10 (an engaged range lock
//! keeps the mixer active). No software-force arithmetic differs: the only
//! force values that change are the 2 500 constant that no longer exists after
//! the rejected kind change in `condition_slots.json`, and the sign of every
//! range-lock boundary force. The legacy end-stop pushed the wheel further
//! into the stop once the constant-force wire sign was corrected (hardware
//! observation, 2026-11-29: a positive force turns the wheel right), so the
//! low (left) raw end now produces `+boundary_force` and the high end
//! `-boundary_force`, pushing back towards centre.
//!
//! The range lock is off by default in the Rust coordinator (the legacy
//! coordinator had no switch); the player turns it on for
//! `coordinator_range_lock.json`. All of that trace's steps happen at t = 0, so
//! the staleness timeout never applies.
//!
//! Result mapping (legacy name -> Rust):
//!
//! | legacy `engine_result` / `broker_result` | Rust |
//! |---|---|
//! | `ok` | `Ok(..)` |
//! | `invalid_argument` | `InvalidArgument` |
//! | `unsupported` | `Unsupported` |
//! | `device_full` | `DeviceFull` |
//! | `other_application_has_priority` | `OtherApplicationHasPriority`; for `set_force_test` while a provider session is open: `Conflict` (IPC v2 `ProviderActive`) |
//! | `input_lost` | `SessionLost` |
//! | `not_found`, `stale_handle` | `NotFound` |
//! | `device_not_ready` | `EmergencyStopLatched` when Emergency Stop was latched before the step (the only reason the legacy coordinator returned it), else `DeviceNotReady` |
//! | `protocol_error` | `ProtocolError` |
//! | `internal_error` | `InternalError` |
//!
//! Deliberate v2 differences handled here:
//!
//! - `device_command` with value 6 (legacy provider Emergency Stop) is replayed
//!   as `Coordinator::emergency_stop`: v2 has no provider path to the latch.
//! - Values that the Rust types cannot represent (device command 99, force-test
//!   direction 2, update-mask bit 0x100) are rejected by decoding in the
//!   service; the player checks that decoding fails and that the legacy result
//!   is the one the service returns (`InvalidArgument`, or `input_lost` for an
//!   unknown session where the legacy coordinator checked the session first).
//! - The force test needs a ready device in v2; the player marks the device
//!   ready when the trace starts (the legacy coordinator had no such notion).
//!
//! Not compared: in a condition change, the legacy prepared definition also
//! carried the effect's `common` block (with gain and direction forced to
//! 10 000). `ConditionParameters` has no common block and the output stage never
//! used it; the player checks that gain and direction are 10 000 and compares
//! the kind and every condition parameter.

mod common;

use common::*;
use logicontrol_common::{Micros, SessionId};
use logicontrol_engine::{
    ConditionSlotChange, Coordinator, EffectEngine, FixedSettingsPolicy, Mixer, MixerSnapshot,
    SettingsPolicy,
};
use logicontrol_protocol::FirmwareSlotOperation;
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::{
    EffectUpdateMask, ForceTestDirection, ProviderDeviceCommand, RuntimeSettings,
};
use serde_json::Value;
use std::path::PathBuf;

fn traces_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/legacy/engine_traces")
}

fn load_traces() -> Vec<(String, Value)> {
    let mut traces: Vec<(String, Value)> = std::fs::read_dir(traces_dir())
        .expect("trace directory")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("trace readable");
            let value: Value = serde_json::from_str(&text).expect("trace json");
            (
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_owned(),
                value,
            )
        })
        .collect();
    traces.sort_by(|a, b| a.0.cmp(&b.0));
    traces
}

/// Maps a legacy result name onto the Rust result code (`None` = success).
fn map_result(
    name: &str,
    latched_before: bool,
    provider_open: bool,
    op: &str,
) -> Option<ResultCode> {
    Some(match name {
        "ok" => return None,
        "invalid_argument" => ResultCode::InvalidArgument,
        "unsupported" => ResultCode::Unsupported,
        "device_full" => ResultCode::DeviceFull,
        "other_application_has_priority" if op == "set_force_test" && provider_open => {
            ResultCode::Conflict
        }
        "other_application_has_priority" => ResultCode::OtherApplicationHasPriority,
        "input_lost" => ResultCode::SessionLost,
        "not_found" | "stale_handle" => ResultCode::NotFound,
        "device_not_ready" if latched_before => ResultCode::EmergencyStopLatched,
        "device_not_ready" => ResultCode::DeviceNotReady,
        "protocol_error" => ResultCode::ProtocolError,
        "internal_error" => ResultCode::InternalError,
        other => panic!("unknown legacy result {other}"),
    })
}

/// One deliberate difference from a legacy trace: at `step` of `trace`, field
/// `field` (as named by the player) recorded `legacy` and the Rust code
/// produces `new`. Values are the `Debug` rendering of the compared values.
struct Deviation {
    trace: &'static str,
    step: i64,
    field: &'static str,
    legacy: &'static str,
    new: &'static str,
    reason: &'static str,
}

/// Compares fields, applies [`DEVIATIONS`], and collects every difference so
/// that one run reports all of them.
struct Checker {
    used: Vec<bool>,
    mismatches: Vec<String>,
    fields: usize,
}

impl Checker {
    fn new() -> Self {
        Self {
            used: vec![false; DEVIATIONS.len()],
            mismatches: Vec::new(),
            fields: 0,
        }
    }
}

struct Ctx<'a> {
    trace: &'a str,
    index: i64,
    checker: &'a mut Checker,
}

impl Ctx<'_> {
    fn eq<T: PartialEq + std::fmt::Debug>(&mut self, field: &str, actual: T, expected: T) {
        self.checker.fields += 1;
        let deviation = DEVIATIONS
            .iter()
            .position(|d| d.trace == self.trace && d.step == self.index && d.field == field);
        let (actual_text, expected_text) = (format!("{actual:?}"), format!("{expected:?}"));
        match deviation {
            Some(position) => {
                let d = &DEVIATIONS[position];
                if expected_text != d.legacy || actual_text != d.new {
                    self.checker.mismatches.push(format!(
                        "{} step {}: deviation for `{field}` no longer holds: legacy {expected_text} (listed {}), new {actual_text} (listed {})",
                        self.trace, self.index, d.legacy, d.new
                    ));
                }
                self.checker.used[position] = true;
            }
            None if actual != expected => self.checker.mismatches.push(format!(
                "    dev(\"{}\", {}, \"{field}\", {expected_text:?}, {actual_text:?}, \"?\"),",
                self.trace, self.index
            )),
            None => {}
        }
    }

    fn result<T>(&mut self, actual: &Result<T, ResultCode>, expected: Option<ResultCode>) {
        let actual = actual.as_ref().err().copied();
        self.eq("result", actual, expected);
    }
}
fn compare_snapshot(ctx: &mut Ctx, snapshot: &MixerSnapshot, expected: &Value) {
    ctx.eq(
        "timestamp_us",
        snapshot.timestamp.as_micros(),
        i(&expected["timestamp_us"]),
    );
    ctx.eq(
        "software_force",
        i64::from(snapshot.software_force),
        i(&expected["software_force"]),
    );
    ctx.eq(
        "active_effect_count",
        i64::from(snapshot.active_effect_count),
        i(&expected["active_effect_count"]),
    );
    // Legacy bit n = firmware slot n (1..=3); Rust bit n = zero-based slot n.
    ctx.eq(
        "condition_slot_mask",
        i64::from(snapshot.condition_slot_mask) << 1,
        i(&expected["condition_slot_mask"]),
    );
    ctx.eq(
        "unclamped_peak",
        snapshot.unclamped_peak,
        i(&expected["unclamped_peak"]),
    );
    ctx.eq(
        "clipped_ticks",
        snapshot.clipped_ticks as i64,
        i(&expected["clipped_ticks"]),
    );
    ctx.eq(
        "rendered_ticks",
        snapshot.rendered_ticks as i64,
        i(&expected["rendered_ticks"]),
    );
}

fn compare_changes(ctx: &mut Ctx, changes: &[ConditionSlotChange], expected: &Value) {
    let expected = expected.as_array().expect("condition_changes");
    let describe = |kind: &str, slot: i64, handle: i64| format!("{kind}@{slot}#{handle}");
    let actual_list: Vec<String> = changes
        .iter()
        .map(|change| {
            let kind = match change.change.operation() {
                FirmwareSlotOperation::Start => "start",
                FirmwareSlotOperation::Update => "update",
                FirmwareSlotOperation::Stop => "stop",
            };
            describe(kind, i64::from(change.slot) + 1, i64::from(change.handle))
        })
        .collect();
    let expected_list: Vec<String> = expected
        .iter()
        .map(|e| describe(s(&e["change"]), i(&e["slot"]), i(&e["handle"])))
        .collect();
    ctx.eq("condition_changes", actual_list, expected_list);

    let actual_parameters: Vec<_> = changes
        .iter()
        .map(|change| change.change.parameters())
        .collect();
    let expected_parameters: Vec<_> = expected
        .iter()
        .map(|e| {
            let definition = &e["definition"];
            if definition.is_null() {
                return None;
            }
            // The legacy prepared definition carried a common block with gain
            // and direction forced to 10 000; check that, then drop it.
            assert_eq!(i(&definition["common"]["gain"]), 10_000);
            assert_eq!(i(&definition["common"]["direction"]), 10_000);
            Some(parse_condition(definition))
        })
        .collect();
    ctx.eq(
        "condition_changes.parameters",
        actual_parameters,
        expected_parameters,
    );
}
fn compare_render(ctx: &mut Ctx, mixer: &mut dyn Mixer, now: Micros, expected: &Value) {
    let snapshot = mixer.render(now);
    let barrier = mixer.take_stop_all_barrier();
    let inhibited = mixer.is_output_inhibited();
    let changes = drain_changes(mixer);
    compare_snapshot(ctx, &snapshot, &expected["snapshot"]);
    ctx.eq(
        "stop_all_barrier",
        barrier,
        b(&expected["stop_all_barrier"]),
    );
    ctx.eq(
        "output_inhibited",
        inhibited,
        b(&expected["output_inhibited"]),
    );
    compare_changes(ctx, &changes, &expected["condition_changes"]);
    ctx.eq(
        "has_active_effects",
        mixer.has_active_effects(),
        b(&expected["has_active_effects"]),
    );
    ctx.eq(
        "runtime_settings",
        mixer.runtime_settings(),
        parse_settings(&expected["runtime_settings"]),
    );
}

fn engine_result(ctx: &mut Ctx, actual: &Result<impl Sized, ResultCode>, result: &Value) {
    let expected = map_result(s(&result["engine_result"]), false, false, "");
    ctx.result(actual, expected);
}

fn play_engine(name: &str, trace: &Value, checker: &mut Checker) {
    let mut engine = EffectEngine::new();
    for step in trace["steps"].as_array().expect("steps") {
        assert!(
            step.get("exception").is_none(),
            "{name}: exceptions not expected"
        );
        let mut ctx = Ctx {
            trace: name,
            index: i(&step["index"]),
            checker,
        };
        let now = us(i(&step["t_us"]));
        let args = &step["args"];
        let result = &step["result"];
        match s(&step["op"]) {
            "upsert" => {
                let handle = u32v(&args["handle"]);
                let definition = parse_definition(&args["definition"]);
                let actual = if b(&args["validate_only"]) {
                    engine.validate(&definition).map(|()| handle)
                } else {
                    engine.upsert(handle, definition)
                };
                engine_result(&mut ctx, &actual, result);
                ctx.eq(
                    "assigned_handle",
                    i64::from(actual.unwrap_or(0)),
                    i(&result["assigned_handle"]),
                );
            }
            "start" => {
                let actual = engine.start(
                    now,
                    u32v(&args["handle"]),
                    u32v(&args["iterations"]),
                    start_flags(b(&args["solo"]), b(&args["restart"])),
                );
                engine_result(&mut ctx, &actual, result);
            }
            "stop" => {
                let actual = engine.stop(u32v(&args["handle"]));
                engine_result(&mut ctx, &actual, result);
            }
            "destroy" => {
                let actual = engine.destroy(u32v(&args["handle"]));
                engine_result(&mut ctx, &actual, result);
            }
            "stop_all" => engine.stop_all(),
            "reset" => engine.reset(),
            "pause" => engine.pause(now),
            "continue" => engine.continue_playback(now),
            "set_actuators_enabled" => engine.set_actuators_enabled(b(&args["enabled"])),
            "set_game_gain" => {
                let actual = engine.set_game_gain(i32v(&args["gain"]));
                engine_result(&mut ctx, &actual, result);
            }
            "set_runtime_settings" => {
                let actual = engine.set_runtime_settings(parse_settings(&args["settings"]));
                engine_result(&mut ctx, &actual, result);
            }
            "observe_steering_position" => {
                let actual = engine.observe_steering_position(i32v(&args["raw_position"]));
                engine_result(&mut ctx, &actual, result);
            }
            "query" => {
                let handle = u32v(&args["handle"]);
                let state = engine.state(handle);
                let definition = engine.definition(handle);
                ctx.eq("found", state.is_some(), b(&result["found"]));
                ctx.eq("state", state.map(state_name), result["state"].as_str());
                let expected_definition = match &result["definition"] {
                    Value::Null => None,
                    value => Some(parse_definition(value)),
                };
                ctx.eq("definition", definition.cloned(), expected_definition);
                ctx.eq(
                    "downloaded_effect_count",
                    i64::from(engine.downloaded_effect_count()),
                    i(&result["downloaded_effect_count"]),
                );
                ctx.eq("is_paused", engine.is_paused(), b(&result["is_paused"]));
                ctx.eq(
                    "actuators_enabled",
                    engine.actuators_enabled(),
                    b(&result["actuators_enabled"]),
                );
            }
            "render" => compare_render(&mut ctx, &mut engine, now, &step["output"]),
            other => panic!("{name}: unknown engine op {other}"),
        }
    }
}

/// The `coordinator_profile_resolver` trace's resolver: the mapped path gets
/// the profile, `None` gets the defaults, any other path keeps the settings.
struct TracePolicy {
    mapped_path: String,
    profile: RuntimeSettings,
    defaults: RuntimeSettings,
}

impl SettingsPolicy for TracePolicy {
    fn settings_for_owner(&mut self, executable_path: Option<&str>) -> Option<RuntimeSettings> {
        match executable_path {
            None => Some(self.defaults),
            Some(path) if path == self.mapped_path => Some(self.profile),
            Some(_) => None,
        }
    }

    fn settings_when_unowned(&mut self) -> Option<RuntimeSettings> {
        Some(self.defaults)
    }
}

/// A session number the coordinator never issues (it fails `open_session`
/// before reaching it).
const NEVER_ISSUED: SessionId = SessionId::new(u64::MAX).unwrap();

/// The trace's provider session. The legacy coordinator treated session 0 as
/// unknown; 0 is unrepresentable now, so a never-issued number stands in.
fn session(value: &Value) -> SessionId {
    SessionId::new(i(value) as u64).unwrap_or(NEVER_ISSUED)
}

fn play_coordinator(name: &str, trace: &Value, checker: &mut Checker) {
    let policy: Box<dyn SettingsPolicy> = match trace["config"].get("runtime_settings_resolver") {
        Some(resolver) => Box::new(TracePolicy {
            mapped_path: s(&resolver["mapped_path"]).to_owned(),
            profile: parse_settings(&resolver["profile"]),
            defaults: parse_settings(&resolver["defaults"]),
        }),
        None => Box::new(FixedSettingsPolicy),
    };
    let mut coordinator = Coordinator::new(policy);
    coordinator.set_device_ready(true);
    // The range lock (soft stop) is off by default in the Rust coordinator;
    // the legacy coordinator had no switch.
    if name == "coordinator_range_lock.json" {
        coordinator.set_range_lock_enabled(true);
    }

    for step in trace["steps"].as_array().expect("steps") {
        assert!(
            step.get("exception").is_none(),
            "{name}: exceptions not expected"
        );
        let mut ctx = Ctx {
            trace: name,
            index: i(&step["index"]),
            checker,
        };
        let now = us(i(&step["t_us"]));
        let args = &step["args"];
        let result = &step["result"];
        let op = s(&step["op"]);
        let latched_before = coordinator.is_emergency_stop_latched();
        let provider_open = coordinator.session_count() > 0;
        let expected = || {
            map_result(
                s(&result["broker_result"]),
                latched_before,
                provider_open,
                op,
            )
        };

        match op {
            "open_session" => {
                let actual = coordinator.open_session(now, args["executable_path"].as_str());
                ctx.result(&actual, expected());
                ctx.eq(
                    "session_id",
                    actual.map(|id| id.get() as i64).unwrap_or(0),
                    i(&result["session_id"]),
                );
            }
            "heartbeat" => {
                let actual = coordinator.heartbeat(now, session(&args["session_id"]));
                ctx.result(&actual, expected());
            }
            "close_session" => {
                let actual = coordinator.close_session(now, session(&args["session_id"]));
                ctx.result(&actual, expected());
            }
            "upsert_effect" => {
                let mask_bits = u16::try_from(i(&args["update_mask"]["value"])).expect("mask");
                let definition = parse_definition(&args["definition"]);
                let actual = match EffectUpdateMask::from_bits(mask_bits) {
                    Some(mask) => {
                        let session = session(&args["session_id"]);
                        let handle = u32v(&args["handle"]);
                        if b(&args["validate_only"]) {
                            coordinator
                                .validate_effect(now, session, handle, mask, &definition)
                                .map(|()| handle)
                        } else {
                            coordinator.upsert_effect(now, session, handle, mask, &definition)
                        }
                    }
                    // Unknown mask bits: rejected while decoding in the service.
                    None => Err(ResultCode::InvalidArgument),
                };
                ctx.result(&actual, expected());
                ctx.eq(
                    "assigned_handle",
                    i64::from(actual.unwrap_or(0)),
                    i(&result["assigned_handle"]),
                );
            }
            "start_effect" => {
                let actual = coordinator.start_effect(
                    now,
                    session(&args["session_id"]),
                    u32v(&args["handle"]),
                    u32v(&args["iterations"]),
                    start_flags(b(&args["solo"]), b(&args["restart"])),
                );
                ctx.result(&actual, expected());
            }
            "stop_effect" => {
                let actual = coordinator.stop_effect(
                    now,
                    session(&args["session_id"]),
                    u32v(&args["handle"]),
                );
                ctx.result(&actual, expected());
            }
            "destroy_effect" => {
                let actual = coordinator.destroy_effect(
                    now,
                    session(&args["session_id"]),
                    u32v(&args["handle"]),
                );
                ctx.result(&actual, expected());
            }
            "query_effect" => {
                let id = session(&args["session_id"]);
                let handle = u32v(&args["handle"]);
                let status = coordinator.effect_status(id, handle);
                let definition = coordinator.effect_definition(id, handle);
                ctx.result(&status, expected());
                ctx.eq(
                    "definition.result",
                    definition.as_ref().err().copied(),
                    status.as_ref().err().copied(),
                );
                // On failure the legacy out-parameters were defaults (Downloaded, null).
                let state = status.unwrap_or(logicontrol_protocol::EffectPlaybackState::Downloaded);
                ctx.eq("state", state_name(state), s(&result["state"]));
                ctx.eq("state_value", state as i64, i(&result["state_value"]));
                let expected_definition = match &result["definition"] {
                    Value::Null => None,
                    value => Some(parse_definition(value)),
                };
                ctx.eq("definition", definition.ok().cloned(), expected_definition);
            }
            "set_gain" => {
                let actual =
                    coordinator.set_gain(now, session(&args["session_id"]), i32v(&args["gain"]));
                ctx.result(&actual, expected());
            }
            "query_device_state" => {
                let actual = coordinator.device_state(session(&args["session_id"]));
                ctx.result(&actual, expected());
                let state = actual.unwrap_or_default();
                let legacy = &result["state"];
                ctx.eq("paused", state.paused, b(&legacy["paused"]));
                ctx.eq(
                    "actuators_enabled",
                    state.actuators_enabled,
                    b(&legacy["actuators_enabled"]),
                );
                ctx.eq(
                    "has_active_effects",
                    state.has_active_effects,
                    b(&legacy["has_active_effects"]),
                );
                ctx.eq(
                    "downloaded_effect_count",
                    i64::from(state.downloaded_effect_count),
                    i(&legacy["downloaded_effect_count"]),
                );
            }
            "device_command" => {
                let id = session(&args["session_id"]);
                let value = i(&args["command"]["value"]);
                let actual = if value == 6 {
                    // Legacy provider Emergency Stop: control-role only in v2.
                    coordinator.emergency_stop();
                    Ok(())
                } else {
                    match u8::try_from(value)
                        .ok()
                        .and_then(|value| ProviderDeviceCommand::try_from(value).ok())
                    {
                        Some(command) => coordinator.device_command(now, id, command),
                        // Undecodable command: the service rejects it; the legacy
                        // coordinator checked the session first.
                        None => coordinator
                            .device_state(id)
                            .and(Err(ResultCode::InvalidArgument)),
                    }
                };
                ctx.result(&actual, expected());
            }
            "set_runtime_settings" => {
                let actual = coordinator.set_runtime_settings(parse_settings(&args["settings"]));
                ctx.result(&actual, expected());
                ctx.eq(
                    "runtime_settings",
                    coordinator.runtime_settings(),
                    parse_settings(&result["runtime_settings"]),
                );
            }
            "observe_steering_position" => {
                let actual =
                    coordinator.observe_steering_position(now, i32v(&args["raw_position"]));
                ctx.result(&actual, expected());
            }
            "set_force_test" => {
                let direction = match i(&args["direction"]["value"]) {
                    -1 => Some(ForceTestDirection::Left),
                    0 => Some(ForceTestDirection::Stop),
                    1 => Some(ForceTestDirection::Right),
                    _ => None,
                };
                let control = SessionId::new(i(&args["control_session_id"]) as u64);
                let actual = match (direction, control) {
                    (Some(direction), Some(control)) => {
                        coordinator.set_force_test(now, control, direction)
                    }
                    // Undecodable direction: rejected while decoding in the
                    // service. Control session 0: unrepresentable; the legacy
                    // coordinator refused it with InvalidArgument.
                    _ => Err(ResultCode::InvalidArgument),
                };
                ctx.result(&actual, expected());
            }
            "stop_all" => Mixer::stop_all(&mut coordinator),
            "device_removed" => coordinator.device_removed(),
            "emergency_stop" => coordinator.emergency_stop(),
            "reset_emergency_stop" => coordinator.reset_emergency_stop(),
            "query_global_status" => {
                let status = coordinator.global_status();
                ctx.eq(
                    "owner_session_id",
                    status.owner.map_or(0, |id| id.get() as i64),
                    i(&result["owner_session_id"]),
                );
                ctx.eq(
                    "session_count",
                    i64::from(status.session_count),
                    i(&result["session_count"]),
                );
                ctx.eq(
                    "downloaded_effect_count",
                    i64::from(status.downloaded_effect_count),
                    i(&result["downloaded_effect_count"]),
                );
                ctx.eq(
                    "has_active_effects",
                    status.has_active_effects,
                    b(&result["has_active_effects"]),
                );
                ctx.eq(
                    "emergency_stop_latched",
                    status.emergency_stop_latched,
                    b(&result["emergency_stop_latched"]),
                );
                ctx.eq(
                    "owner_executable_path",
                    coordinator.owner_executable_path(),
                    result["owner_executable_path"].as_str(),
                );
            }
            "render" => compare_render(&mut ctx, &mut coordinator, now, &step["output"]),
            other => panic!("{name}: unknown coordinator op {other}"),
        }

        if op != "render" && op != "query_global_status" {
            ctx.eq(
                "broker_result_present",
                result["broker_result"].is_string(),
                true,
            );
            ctx.eq(
                "owner_session_id",
                coordinator.owner_session().map_or(0, |id| id.get() as i64),
                i(&result["owner_session_id"]),
            );
            if matches!(
                op,
                "stop_all" | "device_removed" | "emergency_stop" | "reset_emergency_stop"
            ) {
                ctx.eq("result", s(&result["broker_result"]), "ok");
            }
        }
    }
}

#[test]
fn every_legacy_engine_trace_replays_exactly_apart_from_listed_deviations() {
    let traces = load_traces();
    assert_eq!(traces.len(), 26, "expected 26 legacy traces");
    let mut checker = Checker::new();
    let mut steps = 0;
    for (name, trace) in &traces {
        steps += trace["steps"].as_array().expect("steps").len();
        match s(&trace["target"]) {
            "effect_engine" => play_engine(name, trace, &mut checker),
            "broker_session_coordinator" => play_coordinator(name, trace, &mut checker),
            other => panic!("{name}: unknown target {other}"),
        }
    }
    assert_eq!(steps, 1066, "expected 1066 legacy steps");

    let stale: Vec<String> = DEVIATIONS
        .iter()
        .zip(&checker.used)
        .filter(|(_, used)| !**used)
        .map(|(d, _)| format!("{} step {} `{}` ({})", d.trace, d.step, d.field, d.reason))
        .collect();
    assert!(
        checker.mismatches.is_empty() && stale.is_empty(),
        "unlisted differences (as table rows) or broken deviations:\n{}\nlisted deviations that no longer occur:\n{}",
        checker.mismatches.join("\n"),
        stale.join("\n")
    );
    eprintln!(
        "replayed 26 traces, {steps} steps, {} compared fields, {} listed deviations",
        checker.fields,
        DEVIATIONS.len()
    );
}

const fn dev(
    trace: &'static str,
    step: i64,
    field: &'static str,
    legacy: &'static str,
    new: &'static str,
    reason: &'static str,
) -> Deviation {
    Deviation {
        trace,
        step,
        field,
        legacy,
        new,
        reason,
    }
}

const K8: &str = "fix 8: an update may not change an effect's kind (a DirectInput effect's type is fixed); handle 4 stays a damper playing in slot 2";
const K10: &str = "fix 10: the unowned wheel needs rendering while the boundary force applies";
const SS: &str = "soft-stop sign: the boundary force pushes back towards centre under the corrected force convention (positive turns right; hardware observation 2026-11-29)";
const CD: &str = "condition direction: a negative effect direction no longer flips a condition's coefficient signs (that turned a centring spring into a repelling one); only the direction's magnitude scales it, as in new-lg4ff";

/// Every deliberate difference from the legacy traces. See the module
/// documentation for the fix each reason names.
#[rustfmt::skip]
const DEVIATIONS: &[Deviation] = &[
    // Fix 8 (engine): the kind-changing upsert at step 16 is rejected, so
    // handle 4 remains a playing damper in slot 2 instead of becoming a
    // constant force. Every later difference in this trace follows from that:
    // no 2 500 constant in the mix, slot 2 stays occupied, the spring started
    // at step 22 gets slot 3, and stop_all stops three slots.
    dev("condition_slots.json", 16, "result", "None", "Some(InvalidArgument)", K8),
    dev("condition_slots.json", 16, "assigned_handle", "4", "0", K8),
    dev("condition_slots.json", 17, "software_force", "2500", "0", K8),
    dev("condition_slots.json", 17, "condition_slot_mask", "2", "6", K8),
    dev("condition_slots.json", 17, "unclamped_peak", "2500", "0", K8),
    dev("condition_slots.json", 17, "condition_changes", "[\"stop@2#4\"]", "[]", K8),
    dev("condition_slots.json", 17, "condition_changes.parameters", "[None]", "[]", K8),
    dev("condition_slots.json", 18, "definition", "Some(EffectDefinition { common: EffectCommon { duration_us: 4294967295, start_delay_us: 0, sample_period_us: 0, gain: 10000, direction: 10000, envelope: None, axis: 0 }, parameters: Constant { magnitude: 2500 } })", "Some(EffectDefinition { common: EffectCommon { duration_us: 4294967295, start_delay_us: 0, sample_period_us: 0, gain: 10000, direction: 10000, envelope: None, axis: 0 }, parameters: Condition(ConditionParameters { kind: Inertia, offset: 0, positive_coefficient: 5000, negative_coefficient: -5000, positive_saturation: 10000, negative_saturation: 10000, dead_band: 0 }) })", K8),
    dev("condition_slots.json", 20, "software_force", "2500", "0", K8),
    dev("condition_slots.json", 20, "condition_slot_mask", "2", "6", K8),
    dev("condition_slots.json", 20, "unclamped_peak", "2500", "0", K8),
    dev("condition_slots.json", 23, "software_force", "2500", "0", K8),
    dev("condition_slots.json", 23, "condition_slot_mask", "6", "14", K8),
    dev("condition_slots.json", 23, "unclamped_peak", "2500", "0", K8),
    dev("condition_slots.json", 24, "software_force", "2500", "0", K8),
    dev("condition_slots.json", 24, "condition_slot_mask", "6", "14", K8),
    dev("condition_slots.json", 24, "unclamped_peak", "2500", "0", K8),
    dev("condition_slots.json", 24, "condition_changes", "[\"start@2#5\"]", "[\"start@3#5\"]", K8),
    dev("condition_slots.json", 28, "unclamped_peak", "2500", "0", K8),
    dev("condition_slots.json", 28, "condition_changes", "[\"stop@1#1\", \"stop@2#5\"]", "[\"stop@1#1\", \"stop@2#4\", \"stop@3#5\"]", K8),
    dev("condition_slots.json", 28, "condition_changes.parameters", "[None, None]", "[None, None, None]", K8),
    // Fix 1: the claim at step 13 fails (NotFound), so the profile applied
    // during the attempt is undone and the defaults stay in force.
    dev("coordinator_profile_resolver.json", 14, "runtime_settings", "RuntimeSettings { range_degrees: 540, master_gain: 5000, periodic_gain: 10000, spring_gain: 10000, damper_gain: 10000, friction_gain: 10000, boundary_force: 2000, idle_autocenter: 0 }", "RuntimeSettings { range_degrees: 900, master_gain: 9000, periodic_gain: 10000, spring_gain: 10000, damper_gain: 10000, friction_gain: 10000, boundary_force: 3000, idle_autocenter: 1500 }", "fix 1: a failed claim restores the previous runtime settings"),
    // Fix 10: an engaged range lock with a non-zero boundary force must keep
    // the runtime rendering, owner or not.
    dev("coordinator_range_lock.json", 8, "has_active_effects", "false", "true", K10),
    dev("coordinator_range_lock.json", 10, "has_active_effects", "false", "true", K10),
    dev("coordinator_range_lock.json", 12, "has_active_effects", "false", "true", K10),
    dev("coordinator_range_lock.json", 18, "has_active_effects", "false", "true", K10),
    dev("coordinator_range_lock.json", 20, "has_active_effects", "false", "true", K10),
    dev("coordinator_range_lock.json", 22, "has_active_effects", "false", "true", K10),
    dev("coordinator_range_lock.json", 48, "has_active_effects", "false", "true", K10),
    // Soft-stop sign: every engaged boundary force is negated (low raw end
    // positive, high raw end negative). The game's own force is unchanged.
    dev("coordinator_range_lock.json", 8, "software_force", "-3000", "3000", SS),
    dev("coordinator_range_lock.json", 10, "software_force", "-3000", "3000", SS),
    dev("coordinator_range_lock.json", 12, "software_force", "-3000", "3000", SS),
    dev("coordinator_range_lock.json", 18, "software_force", "3000", "-3000", SS),
    dev("coordinator_range_lock.json", 20, "software_force", "3000", "-3000", SS),
    dev("coordinator_range_lock.json", 22, "software_force", "3000", "-3000", SS),
    dev("coordinator_range_lock.json", 32, "software_force", "-3000", "3000", SS),
    dev("coordinator_range_lock.json", 36, "software_force", "-10000", "10000", SS),
    dev("coordinator_range_lock.json", 43, "software_force", "1500", "-1500", SS),
    dev("coordinator_range_lock.json", 48, "software_force", "1500", "-1500", SS),
    dev("engine_pause_actuators_range_lock.json", 32, "software_force", "-2500", "2500", SS),
    dev("engine_pause_actuators_range_lock.json", 34, "software_force", "-2500", "2500", SS),
    dev("engine_pause_actuators_range_lock.json", 36, "software_force", "-2500", "2500", SS),
    dev("engine_pause_actuators_range_lock.json", 42, "software_force", "2500", "-2500", SS),
    dev("engine_pause_actuators_range_lock.json", 44, "software_force", "2500", "-2500", SS),
    // Condition direction: these traces start conditions with a negative
    // direction. The legacy engine multiplied the coefficients by the signed
    // direction; the coefficients now keep their own signs.
    dev("coordinator_partial_updates.json", 46, "condition_changes.parameters", "[Some(ConditionParameters { kind: Spring, offset: 0, positive_coefficient: -500, negative_coefficient: 500, positive_saturation: 1000, negative_saturation: 1500, dead_band: 0 })]", "[Some(ConditionParameters { kind: Spring, offset: 0, positive_coefficient: 500, negative_coefficient: -500, positive_saturation: 1000, negative_saturation: 1500, dead_band: 0 })]", CD),
    dev("runtime_class_gains.json", 12, "condition_changes.parameters", "[Some(ConditionParameters { kind: Spring, offset: 1000, positive_coefficient: -3840, negative_coefficient: 1920, positive_saturation: 1440, negative_saturation: 1120, dead_band: 500 }), Some(ConditionParameters { kind: Damper, offset: 0, positive_coefficient: 3360, negative_coefficient: 3360, positive_saturation: 3600, negative_saturation: 3600, dead_band: 0 }), Some(ConditionParameters { kind: Friction, offset: 0, positive_coefficient: -960, negative_coefficient: 480, positive_saturation: 480, negative_saturation: 960, dead_band: 0 })]", "[Some(ConditionParameters { kind: Spring, offset: 1000, positive_coefficient: 3840, negative_coefficient: -1920, positive_saturation: 1440, negative_saturation: 1120, dead_band: 500 }), Some(ConditionParameters { kind: Damper, offset: 0, positive_coefficient: 3360, negative_coefficient: 3360, positive_saturation: 3600, negative_saturation: 3600, dead_band: 0 }), Some(ConditionParameters { kind: Friction, offset: 0, positive_coefficient: -960, negative_coefficient: 480, positive_saturation: 480, negative_saturation: 960, dead_band: 0 })]", CD),
    dev("runtime_class_gains.json", 14, "condition_changes.parameters", "[Some(ConditionParameters { kind: Spring, offset: 1000, positive_coefficient: -1920, negative_coefficient: 960, positive_saturation: 720, negative_saturation: 560, dead_band: 500 }), Some(ConditionParameters { kind: Damper, offset: 0, positive_coefficient: 1680, negative_coefficient: 1680, positive_saturation: 1800, negative_saturation: 1800, dead_band: 0 }), Some(ConditionParameters { kind: Friction, offset: 0, positive_coefficient: -480, negative_coefficient: 240, positive_saturation: 240, negative_saturation: 480, dead_band: 0 })]", "[Some(ConditionParameters { kind: Spring, offset: 1000, positive_coefficient: 1920, negative_coefficient: -960, positive_saturation: 720, negative_saturation: 560, dead_band: 500 }), Some(ConditionParameters { kind: Damper, offset: 0, positive_coefficient: 1680, negative_coefficient: 1680, positive_saturation: 1800, negative_saturation: 1800, dead_band: 0 }), Some(ConditionParameters { kind: Friction, offset: 0, positive_coefficient: -480, negative_coefficient: 240, positive_saturation: 240, negative_saturation: 480, dead_band: 0 })]", CD),
    dev("runtime_class_gains.json", 16, "condition_changes.parameters", "[Some(ConditionParameters { kind: Spring, offset: 1000, positive_coefficient: -2400, negative_coefficient: 1200, positive_saturation: 3600, negative_saturation: 2800, dead_band: 500 }), Some(ConditionParameters { kind: Damper, offset: 0, positive_coefficient: 2100, negative_coefficient: 2100, positive_saturation: 0, negative_saturation: 0, dead_band: 0 }), Some(ConditionParameters { kind: Friction, offset: 0, positive_coefficient: -600, negative_coefficient: 300, positive_saturation: 750, negative_saturation: 1500, dead_band: 0 })]", "[Some(ConditionParameters { kind: Spring, offset: 1000, positive_coefficient: 2400, negative_coefficient: -1200, positive_saturation: 3600, negative_saturation: 2800, dead_band: 500 }), Some(ConditionParameters { kind: Damper, offset: 0, positive_coefficient: 2100, negative_coefficient: 2100, positive_saturation: 0, negative_saturation: 0, dead_band: 0 }), Some(ConditionParameters { kind: Friction, offset: 0, positive_coefficient: -600, negative_coefficient: 300, positive_saturation: 750, negative_saturation: 1500, dead_band: 0 })]", CD),
    dev("runtime_class_gains.json", 22, "condition_changes.parameters", "[Some(ConditionParameters { kind: Spring, offset: 1000, positive_coefficient: -1920, negative_coefficient: 960, positive_saturation: 720, negative_saturation: 560, dead_band: 500 }), Some(ConditionParameters { kind: Friction, offset: 0, positive_coefficient: -480, negative_coefficient: 240, positive_saturation: 240, negative_saturation: 480, dead_band: 0 }), Some(ConditionParameters { kind: Inertia, offset: 0, positive_coefficient: 3998, negative_coefficient: -3998, positive_saturation: 399, negative_saturation: 799, dead_band: 0 })]", "[Some(ConditionParameters { kind: Spring, offset: 1000, positive_coefficient: 1920, negative_coefficient: -960, positive_saturation: 720, negative_saturation: 560, dead_band: 500 }), Some(ConditionParameters { kind: Friction, offset: 0, positive_coefficient: -480, negative_coefficient: 240, positive_saturation: 240, negative_saturation: 480, dead_band: 0 }), Some(ConditionParameters { kind: Inertia, offset: 0, positive_coefficient: 3998, negative_coefficient: -3998, positive_saturation: 399, negative_saturation: 799, dead_band: 0 })]", CD),
];
