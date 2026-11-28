// SPDX-License-Identifier: GPL-3.0-or-later

//! Replays every scripted trace in `fixtures/legacy/engine_traces` against the
//! Rust engine/coordinator and compares every recorded output.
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
    ConditionChangeKind, ConditionSlotChange, Coordinator, EffectEngine, FixedSettingsPolicy,
    Mixer, MixerSnapshot, SettingsPolicy,
};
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

struct Ctx<'a> {
    trace: &'a str,
    index: i64,
    fields: usize,
}

impl Ctx<'_> {
    fn eq<T: PartialEq + std::fmt::Debug>(&mut self, field: &str, actual: T, expected: T) {
        assert_eq!(
            actual, expected,
            "{} step {}: field `{field}` differs",
            self.trace, self.index
        );
        self.fields += 1;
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
    ctx.eq("condition_changes.len", changes.len(), expected.len());
    for (change, expected) in changes.iter().zip(expected) {
        let kind = match change.change {
            ConditionChangeKind::Start => "start",
            ConditionChangeKind::Update => "update",
            ConditionChangeKind::Stop => "stop",
        };
        ctx.eq("change", kind, s(&expected["change"]));
        ctx.eq("slot", i64::from(change.slot) + 1, i(&expected["slot"]));
        ctx.eq("handle", i64::from(change.handle), i(&expected["handle"]));
        match (&change.parameters, &expected["definition"]) {
            (None, Value::Null) => ctx.eq("definition", true, true),
            (Some(parameters), definition) if !definition.is_null() => {
                ctx.eq("prepared", *parameters, parse_condition(definition));
                ctx.eq(
                    "prepared.common.gain",
                    i(&definition["common"]["gain"]),
                    10_000,
                );
                ctx.eq(
                    "prepared.common.direction",
                    i(&definition["common"]["direction"]),
                    10_000,
                );
            }
            (actual, expected) => panic!(
                "{} step {}: condition definition {actual:?} vs {expected}",
                ctx.trace, ctx.index
            ),
        }
    }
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

fn play_engine(name: &str, trace: &Value) -> usize {
    let mut engine = EffectEngine::new();
    let mut fields = 0;
    for step in trace["steps"].as_array().expect("steps") {
        assert!(
            step.get("exception").is_none(),
            "{name}: exceptions not expected"
        );
        let mut ctx = Ctx {
            trace: name,
            index: i(&step["index"]),
            fields: 0,
        };
        let now = us(i(&step["t_us"]));
        let args = &step["args"];
        let result = &step["result"];
        match s(&step["op"]) {
            "upsert" => {
                let actual = engine.upsert(
                    u32v(&args["handle"]),
                    parse_definition(&args["definition"]),
                    b(&args["validate_only"]),
                );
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
                    b(&args["solo"]),
                    b(&args["restart"]),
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
            "continue" => engine.continue_playback(now).expect("continue"),
            "set_actuators_enabled" => engine
                .set_actuators_enabled(b(&args["enabled"]))
                .expect("actuators"),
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
        fields += ctx.fields;
    }
    fields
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

fn session(value: &Value) -> SessionId {
    SessionId(i(value) as u64)
}

fn play_coordinator(name: &str, trace: &Value) -> usize {
    let policy: Box<dyn SettingsPolicy> = match trace["config"].get("runtime_settings_resolver") {
        Some(resolver) => Box::new(TracePolicy {
            mapped_path: s(&resolver["mapped_path"]).to_owned(),
            profile: parse_settings(&resolver["profile"]),
            defaults: parse_settings(&resolver["defaults"]),
        }),
        None => Box::new(FixedSettingsPolicy),
    };
    let mut coordinator = Coordinator::new(policy);
    coordinator.set_device_ready(Micros::ZERO, true);
    let mut fields = 0;

    for step in trace["steps"].as_array().expect("steps") {
        assert!(
            step.get("exception").is_none(),
            "{name}: exceptions not expected"
        );
        let mut ctx = Ctx {
            trace: name,
            index: i(&step["index"]),
            fields: 0,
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
                    actual.map(|id| id.0 as i64).unwrap_or(0),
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
                    Some(mask) => coordinator.upsert_effect(
                        now,
                        session(&args["session_id"]),
                        u32v(&args["handle"]),
                        mask,
                        &definition,
                        b(&args["validate_only"]),
                    ),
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
                    b(&args["solo"]),
                    b(&args["restart"]),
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
                    coordinator.emergency_stop(now);
                    Ok(())
                } else {
                    match u8::try_from(value)
                        .ok()
                        .and_then(ProviderDeviceCommand::from_u8)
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
                let actual =
                    coordinator.set_runtime_settings(now, parse_settings(&args["settings"]));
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
                let actual = match direction {
                    Some(direction) => coordinator.set_force_test(
                        now,
                        session(&args["control_session_id"]),
                        direction,
                    ),
                    // Undecodable direction: rejected while decoding in the service.
                    None => Err(ResultCode::InvalidArgument),
                };
                ctx.result(&actual, expected());
            }
            "stop_all" => Mixer::stop_all(&mut coordinator, now),
            "device_removed" => coordinator.device_removed(now),
            "emergency_stop" => coordinator.emergency_stop(now),
            "reset_emergency_stop" => coordinator.reset_emergency_stop(now),
            "query_global_status" => {
                let status = coordinator.global_status();
                ctx.eq(
                    "owner_session_id",
                    status.owner.map_or(0, |id| id.0 as i64),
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
                coordinator.owner_session().map_or(0, |id| id.0 as i64),
                i(&result["owner_session_id"]),
            );
            if matches!(
                op,
                "stop_all" | "device_removed" | "emergency_stop" | "reset_emergency_stop"
            ) {
                ctx.eq("result", s(&result["broker_result"]), "ok");
            }
        }
        fields += ctx.fields;
    }
    fields
}

#[test]
fn every_legacy_engine_trace_replays_exactly() {
    let traces = load_traces();
    assert_eq!(traces.len(), 26, "expected 26 legacy traces");
    let mut steps = 0;
    let mut fields = 0;
    for (name, trace) in &traces {
        let count = trace["steps"].as_array().expect("steps").len();
        fields += match s(&trace["target"]) {
            "effect_engine" => play_engine(name, trace),
            "broker_session_coordinator" => play_coordinator(name, trace),
            other => panic!("{name}: unknown target {other}"),
        };
        steps += count;
    }
    assert_eq!(steps, 1066, "expected 1066 legacy steps");
    eprintln!("replayed 26 traces, {steps} steps, {fields} compared fields");
}
