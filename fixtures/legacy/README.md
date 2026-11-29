<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Legacy behaviour fixtures

Machine-readable fixtures captured from the legacy .NET broker / C++ DirectInput provider
(commit `1a4b6ec`, branch `rewrite/rust`) so the Rust port can be checked for exact behavioural
equality. Everything except `provider_mapping.json` is produced by calling the real legacy code.
No fixture was produced by touching HID devices or the registry.

## Regenerating

These fixtures can no longer be regenerated: the .NET/C++ implementation and
the generators that produced them were removed from the tree after the Rust
rewrite reached parity. They are kept as the reference for the report
encoders, the effect codec, the engine arithmetic and the provider's
registration data. The generators are in the git history at commit `f162cb9`
(`tools/legacy-fixtures/`).

Fixtures that only pinned compatibility with the .NET profile store and JSON
shapes (`alias_hashes.json`, `path_normalization.json`,
`profiles.v1.sample.expected.json`, `control_json/`) were deleted with the
clean break from legacy configuration. `profiles.v1.sample.json` remains only
as realistic bytes for the test that proves a legacy file is ignored.

## Conventions

* JSON keys are `snake_case` (except where a fixture is the literal output of legacy code:
  `control_json/*`, `profiles.v1.sample.json`, `registration_plan.json` → `plan`).
* Byte strings are lowercase hex without separators. Binary files are little-endian.
* Enum values appear either as a `snake_case` string, or as `{"name": "<snake_case>", "value": <int>}`.
* Exceptions/errors are `{"type": "<.NET exception full name>", "message": "<.NET message>"}`.
  The type is the contract; messages are informational.
* Time is microseconds (`*_us`) of a fake monotonic clock unless stated otherwise.
* Force/gain units are DirectInput units: magnitudes/coefficients ±10000, gains 0..10000.
* `4294967295` (`u32::MAX`) is `EffectCommon.InfiniteDuration`.

### Effect definition object (used in traces and `effect_codec.json`)

```json
{
  "kind": "constant|ramp|square|sine|triangle|sawtooth_up|sawtooth_down|spring|damper|friction|inertia|custom",
  "kind_id": 1,                      // ForceEffectKind wire byte (1..12, same order as above)
  "common": {
    "duration_us": 4294967295, "start_delay_us": 0, "sample_period_us": 0,
    "gain": 10000, "direction": 10000, "axis_identifier": 0,
    "envelope": null | {"attack_level", "attack_time_us", "fade_level", "fade_time_us"}
  },
  // kind-specific fields:
  "magnitude": 0                                   // constant
  "start": 0, "end": 0                             // ramp
  "magnitude", "offset", "phase_hundredths_deg", "period_us"   // periodic kinds
  "offset", "positive_coefficient", "negative_coefficient",
  "positive_saturation", "negative_saturation", "dead_band"    // condition kinds
  "samples": [int, ...]                            // custom
}
```

`RuntimeSettings` object: `range_degrees, master_gain, periodic_gain, spring_gain, damper_gain,
friction_gain, boundary_force, idle_autocenter`. `WheelTuningSettings` object: `range_degrees,
master_percent, periodic_percent, spring_percent, damper_percent, friction_percent,
idle_autocenter_percent, soft_stop_enabled, soft_stop_percent`.

## Files

### `sine_table.bin`
4096 × `i16` little-endian (8192 bytes): `EffectEngine.SineTable`, read by reflection from the
real engine and cross-checked against `(short)Math.Round(Math.Sin(2π·i/4096)·32767)`
(`Math.Round` = round-half-to-even). Indexed by `turn >> 20` where `turn` is the 32-bit phase.

### `engine_traces/*.json` (26 traces)
Scripted scenarios driven through the real `EffectEngine` or `BrokerSessionCoordinator` with a fake
clock.

```json
{ "name": "...", "description": "...",
  "target": "effect_engine" | "broker_session_coordinator",
  "config": { ... },     // e.g. runtime_settings_resolver for coordinator_profile_resolver
  "steps": [ { "index": 0, "t_us": 0, "op": "...", "args": {...}, "result": {...} } ] }
```

The clock is set before a step and never moves inside a step; `t_us` is the clock value for that
step. A step has either `result`/`output` or `exception` (none were thrown in the current set).
All state is fresh per file (new engine/coordinator at t=0; handles start at 1, session ids at 1).

Engine ops (`target = effect_engine`) and results (`engine_result` ∈ `ok, invalid_argument,
not_found, device_full, stale_handle`):

| op | args | result |
|---|---|---|
| `upsert` | `handle` (0 = new), `definition`, `validate_only` | `engine_result`, `assigned_handle` |
| `start` | `handle`, `iterations`, `solo`, `restart` | `engine_result` |
| `stop` / `destroy` | `handle` | `engine_result` |
| `stop_all`, `reset`, `pause`, `continue` | – | `{}` |
| `set_actuators_enabled` | `enabled` | `{}` |
| `set_game_gain` | `gain` | `engine_result` |
| `set_runtime_settings` | `settings` | `engine_result` |
| `observe_steering_position` | `raw_position` | `engine_result` |
| `query` | `handle` | `found, state, definition, downloaded_effect_count, is_paused, actuators_enabled` |

Coordinator ops (`target = broker_session_coordinator`); every result carries `broker_result`
(`BrokerResult` in snake_case: `ok, invalid_argument, unsupported, device_full,
other_application_has_priority, input_lost, not_found, device_not_ready, protocol_error,
internal_error`) and `owner_session_id` read immediately after the call:

| op | args | extra result fields |
|---|---|---|
| `open_session` | `executable_path` | `session_id` |
| `heartbeat`, `close_session` | `session_id` | – |
| `upsert_effect` | `session_id, handle, update_mask {value, bits[], unknown_bits}, definition, validate_only` | `assigned_handle` |
| `start_effect` | `session_id, handle, iterations, solo, restart` | – |
| `stop_effect`, `destroy_effect` | `session_id, handle` | – |
| `query_effect` | `session_id, handle` | `state`, `state_value`, `definition` |
| `set_gain` | `session_id, gain` | – |
| `query_device_state` | `session_id` | `state {paused, actuators_enabled, has_active_effects, downloaded_effect_count}` |
| `device_command` | `session_id, command {name, value}` (`DeviceForceCommand`: pause 0, continue 1, actuators_on 2, actuators_off 3, stop_all 4, reset 5, emergency_stop 6) | – |
| `set_runtime_settings` | `settings` | `runtime_settings` (after the call) |
| `observe_steering_position` | `raw_position` | – |
| `set_force_test` | `control_session_id, direction {name, value}` (left −1, stop 0, right 1) | – |
| `stop_all`, `device_removed`, `emergency_stop`, `reset_emergency_stop` | – | – |
| `query_global_status` | – | `owner_session_id, session_count, downloaded_effect_count, has_active_effects, emergency_stop_latched, owner_executable_path` |

`update_mask` bits: duration 1, start_delay 2, sample_period 4, gain 8, direction 16, envelope 32,
type_specific 64, axis 128 (All = 255).

`render` steps mirror `EffectRuntime.RenderAndPublish` ordering: `Render()`, then
`TryConsumeStopAllBarrier()`, then `IsOutputInhibited`, then every `TryDequeueConditionChange()`:

```json
"output": {
  "snapshot": { "timestamp_us", "software_force", "active_effect_count",
                "condition_slot_mask",    // bit n set = firmware slot n owned (slots 1..3)
                "unclamped_peak", "clipped_ticks", "rendered_ticks" },   // cumulative counters
  "stop_all_barrier": bool,
  "output_inhibited": bool,               // coordinator: emergency stop latched; engine: always false
  "condition_changes": [ { "change": "start|update|stop", "slot": 1..3, "handle": u32,
                           "definition": <prepared condition definition> | null } ],
  "has_active_effects": bool,             // read after draining
  "runtime_settings": { ... }             // mixer.RuntimeSettings after the render
}
```

The `definition` in a condition change is the *prepared* definition the runtime encodes: common
gain/direction forced to 10000, coefficients scaled by `direction·gain·gameGain·masterGain`
(each step `v*g/10000`, truncating), saturations by `|that| · classGain` (spring → SpringGain,
friction → FrictionGain, damper and inertia → DamperGain).

### `percent_conversion.json`
`WheelTuningSettings` ↔ `RuntimeSettings` (`src/LogiControl.Protocol/ControlModels.cs`).
* `percent_to_gain[]`: `{percent, gain | null, error | null}` — `checked(percent*100)` (overflow → `System.OverflowException`). All seven percent fields share this function.
* `gain_to_percent[]`: `{gain, percent}` — `clamp((int)Math.Round(gain/100.0), 0, 100)`, round half to **even** (50→0, 150→2, 250→2, 350→4). Every 50 from 0..10000 plus bounds/out-of-range.
* `soft_stop_from_boundary_force[]`: `{boundary_force, remembered_soft_stop_percent, soft_stop_enabled, soft_stop_percent}` (`enabled = boundary_force > 0`; percent = ToPercent(boundary) if enabled else clamp(remembered, 0, 100)).
* `default_remembered_soft_stop_percent`: the default argument (30).
* `tuning_to_runtime[]`, `runtime_to_tuning[]`: full objects both ways (with remembered 30 / input / 77).
* `tuning_validation[]`: `WheelTuningSettings.TryValidate(definition)` per model: `{model, tuning, valid, error}`.

### `alias_hashes.json`
* `pairs[]`: `{alias, alias_utf8_hex, hashed_text, hashed_text_utf8_hex, hash}`. `hash` = uppercase hex
  SHA-256 of UTF-8(`alias.Trim().ToUpperInvariant()`) from the real private `BrokerProfileStore.HashAlias`
  (called by reflection). `hashed_text` is the exact string hashed. .NET `Trim()` strips all
  `char.IsWhiteSpace` code units (incl. U+00A0); `ToUpperInvariant` is simple per-code-unit mapping
  (ß unchanged, ı unchanged, İ unchanged, ǅ/ǆ→Ǆ, astral characters unchanged).
* `resolve_wheel_configuration[]`: how `ResolveWheelConfiguration` filters (drop null/whitespace,
  first 32), hashes and de-duplicates aliases, cross-checked against the real store file.

### `path_normalization.json`
`BrokerProfileStore.NormalizeExecutablePath` (`ClientProcessIdentity` calls the same function on
`QueryFullProcessImageNameW` output, so there is no separate behaviour).
* `cases[]`: `{input, note, cwd_dependent, normalized | null, error | null}`. Steps: reject
  null/whitespace (`ArgumentException`), `Path.GetFullPath(input.Trim())`, extension must equal
  `.exe` ignoring case (`ArgumentException`), then trimmed length ≤ 1024
  (`ArgumentOutOfRangeException`). Relative inputs are resolved against the process current
  directory: in `cwd_dependent` cases it was `{BASE}\cwd\work`, written as `{CWD}`; `{CWD_DRIVE}` is its drive.
  `GetFullPath` expands 8.3 components that exist on disk, so only non-existent synthetic paths are used.
* `case_insensitive_equal[]`: `{a, b, normalized_a, normalized_b, same_executable, ordinal_ignore_case_equal}`.
  `same_executable` comes from the real store (`Upsert(a)` then `Resolve(b, markUsed:false)`);
  the store compares normalised paths with `StringComparison.OrdinalIgnoreCase`.

### `profiles.v1.sample.json` / `profiles.v1.sample.expected.json`
`profiles.v1.sample.json` is the exact byte output of the real `BrokerProfileStore.Save()`
(System.Text.Json Web defaults, indented, **CRLF** line endings, no BOM): 2 wheels (DFGT rev 0x1301
with 3 profiles, DFP rev 0x1001 with 1 profile), non-default wheel defaults, 3 recent applications.
Schema: `{schemaVersion: 1, wheels: [{configurationId, model (WheelModel int: DFP 0, G25 1, DFGT 2,
G27 3), versionNumber, displayName, aliasHashes[], defaultSettings, profiles: [{id, name,
executablePath, productName, publisher, settings, createdAt, updatedAt, lastUsedAt|null}]}],
recentApplications: [{executablePath, productName, publisher, lastSeenAt}]}`. Timestamps are
`DateTimeOffset` ISO-8601 with `+00:00` and 0–7 fractional digits.

The store has no clock/GUID injection, so the generator builds a store through the public API,
replaces only wheel ids and timestamps in that file with fixed values, loads the result with a new
real store (whose loader validates it) and triggers a real `Save()` via an unchanged `SetDefault`;
the bytes written by that save are the fixture.

`profiles.v1.sample.expected.json` is the neutral semantic content: wheels (id, model, version,
display name, conflict flag, source aliases + hashes, default settings in percent and as runtime
gains, profiles in file order and the name-sorted order `GetProfiles` returns) and recent
applications newest first; timestamps as RFC 3339 UTC (`Z`, trailing fractional zeros trimmed).

### `control_json/<Record>[.<variant>].json` (29 files)
Exact wire bytes (compact UTF-8, no BOM, no trailing newline) of each control-plane record in
`ControlModels.cs` serialised with the real `ControlJson.Options` (= `new JsonSerializerOptions(JsonSerializerDefaults.Web)`):
camelCase names, enums as integers, `Guid` as lowercase `D` format, `DateTimeOffset` as ISO-8601
with offset and trimmed fraction, doubles shortest round-trip, nulls written, and the default
encoder (non-ASCII and `" & < > ' +` escaped as `\uXXXX` upper-case hex). Computed get-only
properties are serialised too (`WheelControlInfo.connectionStatus`,
`RecentApplicationInfo.executableName`). Web defaults also read case-insensitively and accept
numbers in strings (not exercised here).

### `golden_reports.json`
```json
{ "existing_test_vectors_verified": 33,
  "vectors": [ { "group", "name", "call", "inputs": {...}, "source"?: "file:line",
                 "bytes": ["<hex report or command>", ...] | null, "error": null | {...} } ],
  "identity_matrix": [ { "vendor_id", "product_id", "version_number", "identified",
                         "model" | null, "presentation_mode" | null, "is_preferred_mode" | null,
                         "preferred_product_id" | null } ] }
```
`bytes` is always a list (one element per HID report/command, send order). Groups:
`existing_test` (every byte vector asserted in `ProtocolTests.cs`/`HidContractTests.cs`, with
`source`; the generator fails if any disagrees), `mode_switch` (per model: steps, matchers,
presentations, formatted 8-byte reports), `range`, `autocenter`, `stop_all`, `constant` (all slots
× start/update × magnitudes incl. out-of-range), `slot_command` (stop and spring start/stop/update
on every slot; command byte = `(0x10 << slot) | op`, op start 1, stop 3, update 12), `condition`
(DFGT, slot 1, start; `WriteCondition` grid incl. friction with native friction unsupported) and
`condition_raw` (raw `WriteSpring/WriteDamper/WriteFriction` with extreme/out-of-range ints).
`WriteCondition` maps negative → left and positive → right parameters. All wheels currently share
one protocol profile; per-model rows are included to pin that.

**Constant-force sign.** The `constant` vectors (and the constant-force rows of `existing_test`)
pin the legacy sign, which was reversed: a positive magnitude produced a byte above `0x80`, and
on a physical wheel that turned it left (hardware observation, 2026-11-29). The Rust encoder
mirrors the byte about `0x80`, so a positive force (turning right) is below `0x80`. The fixture
is unchanged; the tests that consume it (`logicontrol-protocol` `tests/golden_reports.rs`,
`logicontrol-e2e` `golden_constant_report`) apply the rule "the fixture byte for magnitude m is
expected for −m", and `constant_force_sign_deviation_still_applies` fails if that rule ever
becomes unnecessary. The same correction flips the range-lock boundary force recorded in
`engine_traces/coordinator_range_lock.json` and `engine_traces/engine_pause_actuators_range_lock.json`;
those differences are listed in the deviation table of `logicontrol-engine`
`tests/legacy_traces.rs`.

### `effect_codec.json`
`EffectDefinitionCodec` (layout in the file's `description`). `encoded[]`: `{name, definition,
encoded_length, bytes, round_trips}`; `encode_rejected[]`: definitions for which `TryWrite` returns
false; `decode_rejected[]`: `{name, reason, bytes, try_read_validate_true, try_read_validate_false,
decoded_without_validation}`. `TryRead` only returns a bool: `reason` is a generator annotation,
and `try_read_validate_false = true` marks payloads that are structurally valid but fail
`EffectDefinitionValidator` (the broker accepts those only as partial-mask updates and then
re-validates the merged result).

### `di_layout.x86.json`, `di_layout.x64.json`
Output of `tools/legacy-fixtures/di_layout/di_layout.cpp` compiled by MSVC (`DIRECTINPUT_VERSION
0x0800`, `<dinput.h>` + `<dinputd.h>`): `{arch, msc_ver, directinput_version, pointer_size,
structs: {Name: {size, align, fields: [{name, offset, size}]}}, constants: {NAME: u32},
hresults: {NAME: {hex, i32}}, guids: {NAME: "{...}"}}`.

### `registration_plan.json`
`pwsh -NoProfile -NonInteractive -File tools/install/Register-Development.ps1 -PlanOnly` (exactly
as `RegistrationPlanTests` runs it). `plan_stdout` is the verbatim stdout (LF), `plan` the parsed
object. The plan contains no DLL paths; `{REPO}`, `{X64_DLL}`, `{X86_DLL}` placeholders are applied
defensively and used in `registry_values`. `registry_values` are the values the non-plan path
writes, recovered by parsing the script's AST and evaluating only its literal assignments and
`New-EffectAttributes` (no registry access): COM class default/InprocServer32/ThreadingModel,
OEMForceFeedback `Attributes` and `CLSID`, every effect key (GUID, name, `DIEFFECTATTRIBUTES` bytes),
and `Axes\0` `Attributes`/`FFAttributes`.

### `provider_mapping.json` (`"source": "manual-extraction"`)
Hand-extracted from `EffectMarshaller.cpp`, `LogiControlFfb.cpp` and `SemanticProtocol.h`, with
`file:line` for every entry: effect id → kind, defaults sent for unmasked fields, `DIEP_*` → update
mask bit and validation, download control flags, `DISFFC_*` → device command, `MapResult`,
`GetVersions`, `GetForceFeedbackState` (flag composition, load formula), `GetEffectStatus`,
`StartEffect` and the remaining callbacks.
