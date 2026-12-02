# LogiControl IPC v2

Status: normative for the Rust implementation. Automated-test-only: the Rust
stack has run end to end on a physical wheel once, informally (2026-11-29),
but no recorded validation run covers this protocol (see the
[hardware matrix](hardware-matrix.md)).

IPC v2 replaces the v1.3 protocol (`LCFF`, pipe `LogiControl.Broker.v1`). It is
a clean break: v1 and v2 components cannot talk to each other, and a v1
provider DLL left running inside a game simply finds no pipe and reports
`DIERR_INPUTLOST`.

The numeric contract (opcodes, result codes, error kinds, limits) lives in
`crates/logicontrol-protocol/src/ipc.rs`; its submodules in `src/ipc/` encode
the header (`frame.rs`), Hello (`hello.rs`), the provider payloads
(`provider.rs`) and the error body (`error_body.rs`). Control-plane record
shapes live in `crates/logicontrol-protocol/src/control.rs` (with
`LifecycleReason` in `lifecycle.rs` and `RuntimeSettings` and the shared enums
in `model.rs`). `control.rs` also defines every control operation once, as a
typed request (`ControlRequest`, one type per opcode, and `AnyControlRequest`),
which fixes its opcode, request body and reply; the broker and the client both
encode and decode through those types. This document describes framing,
handshake, security and message semantics.

## Roles and pipes

There are two roles, each with its own pipe:

| Role | Client | Pipe | Payload encoding | Max payload | Max connections |
|---|---|---|---|---|---|
| Provider | DirectInput provider DLL inside a game | `\\.\pipe\LogiControl.v2.{UserSID}.provider` | fixed little-endian binary | 20 KiB | 32 |
| Control | UI or CLI | `\\.\pipe\LogiControl.v2.{UserSID}.control` | UTF-8 JSON | 4 MiB | 8 |

`{UserSID}` is the string SID of the user the broker runs as
(`S-1-5-21-...`). The role is fixed by the pipe a client connects to and is
repeated in Hello; a mismatch is refused with `WrongRole`.

For tests, an instance name can be inserted:
`LogiControl.v2.{UserSID}.{instance}.{role}`, where `instance` matches
`[a-z0-9-]{1,32}`. Clients read it from the `LOGICONTROL_IPC_INSTANCE`
environment variable; the broker takes `--instance`. Production never sets it.

### Server side

- `CreateNamedPipeW` with `PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED`,
  `PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS`.
- An explicit security descriptor: owner = the broker's user SID, protected
  DACL granting `GENERIC_ALL` to that SID only (SDDL
  `O:{sid}D:P(A;;GA;;;{sid})`). No other principal, no remote clients.
- The first instance of each pipe is created with
  `FILE_FLAG_FIRST_PIPE_INSTANCE`. If that fails because the name exists,
  another broker is running: the new broker exits with code 3. This is the
  broker's single-instance guard.
- The next listening instance is created before a connected instance is handed
  to its handler, so the name is never unowned while the broker runs.

### Client side

- `CreateFileW` with `FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT |
  SECURITY_IDENTIFICATION`, so the server cannot impersonate the client beyond
  identification.
- After connecting, the client reads the pipe's owner
  (`GetSecurityInfo(SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION)`) and
  disconnects with `ServerNotOwnedByUser` unless it equals the client's own
  token user SID. This defeats a pipe squatted by another account.
- The provider DLL performs no I/O at load time. It connects lazily on the
  first call that needs the broker, waits at most 50 ms for the pipe, and
  remembers a failed connect for 1 s so that DirectInput calls do not stall
  while the broker is absent.

The broker resolves a provider's executable path for profile matching with
`GetNamedPipeClientProcessId` -> `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`
-> `QueryFullProcessImageNameW`. This is used for profile selection and the
recent-applications list only; it is not an authorization check.

## Frames

Every message is one frame: a 32-byte header followed by `payload_len` bytes.
All integers are little-endian. A connection carries strictly one request at a
time: the client sends a request frame and reads exactly one response frame.
There are no unsolicited frames in v2.0.

| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | 4 | magic | ASCII `LCv2` (`4C 43 76 32`) |
| 4 | 2 | major | 2 |
| 6 | 2 | minor | 0 in this version |
| 8 | 2 | opcode | see below |
| 10 | 2 | flags | bit 0 `RESPONSE`, bit 1 `ERROR`; all other bits zero |
| 12 | 4 | payload_len | at most the role's maximum |
| 16 | 8 | request_id | non-zero, strictly increasing per connection, echoed in the response |
| 24 | 4 | status | `ResultCode` as i32; zero in requests |
| 28 | 4 | reserved | zero |

Bytes 0..8 (magic, major, minor) keep this layout in every future major
version, so any version can detect a mismatch.

Receiver rules, applied in this order:

1. Wrong magic: close the connection without replying.
2. `major != 2`: reply `VersionMismatch` (with an error body) and close.
3. `payload_len` above the role's maximum: reply `ProtocolError` and close.
   The receiver never allocates or reads more than the maximum.
4. Request with non-zero flags, zero `request_id`, a `request_id` that does not
   increase, non-zero `status` or non-zero `reserved`: reply `ProtocolError`.
5. Opcode not valid for the pipe's role: reply `WrongRole`. Unknown opcode:
   reply `Unsupported`.
6. A payload that does not decode exactly (wrong length, trailing bytes,
   non-zero reserved fields, invalid UTF-8, invalid JSON): reply
   `ProtocolError` (binary) or `InvalidArgument` with kind `MalformedRequest`
   (JSON).

After three protocol errors on one connection the broker closes it. Protocol
errors never change effect or device state.

A `request_id` is consumed as soon as a header passes rules 1 to 4, even when
the request is then refused under rule 5 or 6, so the next request must still
use a larger ID. A `VersionMismatch` reply is written with the broker's own
major version (2) in its header.

Replies under rule 5 (`WrongRole`, `Unsupported`) count towards the limit of
three, like the other protocol errors. A violation on the very first frame is
answered where the rules require an answer and the connection is then closed,
because Hello was not first. There is no idle timeout after Hello: a connection
may stay silent indefinitely (a provider that owns the wheel is policed by its
lease instead). Once a header has arrived, the rest of the frame must follow
within 5 s, and a reply must be accepted by the peer within 5 s; otherwise the
connection is closed.

Each pipe allows one instance more than its connection limit. A client that
connects when the limit is reached gets `DeviceFull` in reply to Hello; beyond
that the pipe is simply busy and the client's connect wait expires.

Shape versus value: a payload whose *shape* is wrong (length, reserved bytes,
encoding) is a `ProtocolError` and counts towards the limit of three. A payload
that decodes but carries an unacceptable *value* (unknown update-mask bits,
unknown StartEffect flags, `iterations == 0`, a gain above 10000, a device
command above 5, an effect that fails validation) is `InvalidArgument` and does
not count as a protocol error.

A response echoes the request's opcode and `request_id`, sets `RESPONSE`, and
carries the result in `status`. When `status != Ok` it also sets `ERROR` and
its payload is an error body. When `status == Ok` its payload is the
opcode-specific response (possibly empty).

### Error body

Present exactly when the `ERROR` flag is set. Same layout on both pipes.

| Offset | Size | Field |
|---|---|---|
| 0 | 2 | kind (`ErrorKind` as u16) |
| 2 | 2 | field_len, at most 64 |
| 4 | 2 | message_len, at most 1024 |
| 6 | 2 | reserved, zero |
| 8 | field_len | field: UTF-8 name of the offending request field, may be empty |
| 8 + field_len | message_len | message: UTF-8 English detail |

`kind` is the stable, machine-readable reason. The UI maps it to its own
text and shows `message` only as supporting detail (and in support bundles).
Unknown kinds decode as `Unspecified`. The broker truncates over-long field and
message text at a UTF-8 character boundary. The provider DLL ignores the body
and maps `status` to an HRESULT.

## Handshake

### Hello (0x0001)

Hello must be the first frame on a connection and must arrive within 1000 ms,
otherwise the broker closes the connection.

Request payload, 40 bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 2 | proto_major (2) |
| 2 | 2 | proto_minor (highest minor the client speaks) |
| 4 | 1 | role: 1 provider, 2 control |
| 5 | 1 | arch: 1 x86, 2 x64, 3 arm64 |
| 6 | 2 | reserved, zero |
| 8 | 8 | capabilities (bit set; none defined in 2.0; unknown bits ignored) |
| 16 | 4 | client_version: `major << 24 | minor << 16 | patch` |
| 20 | 20 | build_id: git commit SHA-1 bytes, or zeros when unknown |

Response payload, 40 bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 2 | negotiated_minor: `min(client minor, broker minor)` |
| 2 | 2 | reserved, zero |
| 4 | 4 | max_payload for this connection |
| 8 | 8 | session_id: non-zero, unique for the broker's lifetime (diagnostics only) |
| 16 | 8 | broker capabilities |
| 24 | 2 | heartbeat_ms (100) |
| 26 | 2 | lease_ms (350) |
| 28 | 4 | broker_version |
| 32 | 8 | reserved, zero |

The connection is the session; no session ID is repeated in later frames. A
client must not send an opcode that requires a higher minor than the negotiated
one. The broker reads `proto_major`, `role` and `arch` as raw values so that it
can answer `VersionMismatch` and `WrongRole` precisely; an unknown `arch` is
accepted (it is diagnostic only). A client rejects a Hello response whose
`session_id` is zero.

Hello fails with:

- `VersionMismatch` when `proto_major != 2`. A provider that receives this
  becomes sticky-incompatible: for the lifetime of the COM object every call
  returns `DIERR_INPUTLOST` and it does not reconnect.
- `WrongRole` when `role` does not match the pipe.
- `DeviceFull` when the role's connection limit is reached.
- `EmergencyStopLatched` for a provider while Emergency Stop is latched.

A second Hello on a connection is a protocol error.

### Goodbye (0x0002)

Empty request and response. The broker closes the session (stopping and
destroying its effects, releasing wheel ownership, the force test and the input
monitor as applicable) and then closes the pipe. Dropping the connection
without Goodbye has the same effect.

### Heartbeat (0x0003), provider only

Empty request and response. A provider that owns the wheel must be heard from
at least every 350 ms; the DLL sends a heartbeat every 100 ms from a timer
thread, and every valid provider request also renews the lease. When the lease
expires the broker resets that session's effects, issues a firmware StopAll and
releases ownership. This covers a hung game; a crashed game is caught sooner by
the pipe closing.

## Provider messages

Binary payloads. Reserved fields must be zero and lengths must match exactly.
"Effect" below is the effect definition encoding described in the next
section. Unless stated, the response payload is empty.

| Opcode | Name | Request payload | Response payload |
|---|---|---|---|
| 0x0010 | BindDevice | `len: u16`, `reserved: u16`, `path: [u8; len]` (UTF-8, 1..=512 bytes) | |
| 0x0011 | ValidateEffect | `handle: u32`, `mask: u16`, `reserved: u16`, Effect | |
| 0x0012 | UpsertEffect | `handle: u32` (0 = create), `mask: u16`, `reserved: u16`, Effect | `handle: u32` |
| 0x0013 | StartEffect | `handle: u32`, `iterations: u32` (>= 1), `flags: u32` (bit 0 solo, bit 1 restart) | |
| 0x0014 | StopEffect | `handle: u32` | |
| 0x0015 | DestroyEffect | `handle: u32` | |
| 0x0016 | QueryEffectStatus | `handle: u32` | `state: u8` (`EffectPlaybackState`), `reserved: [u8; 3]` |
| 0x0017 | SetGain | `gain: u32` (0..=10000) | |
| 0x0018 | DeviceCommand | `command: u8` (`ProviderDeviceCommand`, 0..=5), `reserved: [u8; 3]` | |
| 0x0019 | QueryDeviceState | empty | `flags: u32`, `downloaded: u32` |

Semantics:

- **BindDevice** names the HID device interface DirectInput handed the DLL. It
  must be the selected, ready wheel's native-mode interface path
  (case-insensitive compare); otherwise `DeviceNotReady`. A path length of 0
  or above 512 bytes is a shape error (`ProtocolError`). Effect and device
  operations before a successful bind fail with `DeviceNotReady`.
- **ValidateEffect / UpsertEffect**: `mask` is an `EffectUpdateMask`. With
  `handle == 0` or `mask == ALL` the definition is validated in full; with a
  partial mask the masked fields are merged into the stored effect and the
  merged result is validated. `UpsertEffect` with `handle == 0` allocates a
  handle (`DeviceFull` after 16 effects). ValidateEffect never changes state.
- **StartEffect**: the first session to start an effect claims the wheel; a
  different session's start then fails with `OtherApplicationHasPriority`.
  Unknown flag bits or `iterations == 0` are `InvalidArgument`. While Emergency
  Stop is latched the result is `EmergencyStopLatched`.
- **DeviceCommand**: Pause, Continue, ActuatorsOn, ActuatorsOff, StopAll,
  Reset. Value 6 and above is `InvalidArgument`: a provider cannot latch
  Emergency Stop (in v1 it could).
- **QueryDeviceState** flags: bit 0 paused, bit 1 actuators enabled, bit 2
  effects active, bit 3 device ready, bit 4 Emergency Stop latched. It reveals
  nothing about other sessions. The broker sets no other bit at minor 0, and a
  client treats an unknown bit as a protocol error; new bits require a minor
  version bump.

Result codes map to DirectInput results in the DLL as the legacy provider did
(`SessionLost` and `DeviceNotReady` -> `DIERR_INPUTLOST`, `DeviceFull` ->
`DIERR_DEVICEFULL`, `NotFound` -> `DIERR_NOTDOWNLOADED`,
`OtherApplicationHasPriority` ->
`DIERR_OTHERAPPHASPRIO`, `InvalidArgument` -> `DIERR_INVALIDPARAM`,
`Unsupported` -> `DIERR_UNSUPPORTED`, anything else -> `DIERR_INPUTLOST` or
`E_FAIL`; the exact table is pinned by `fixtures/legacy/provider_mapping.json`).
On any transport error or deadline (250 ms per request) the DLL closes the
pipe, returns `DIERR_INPUTLOST` and reconnects on a later call.

### Effect definition encoding

Unchanged from v1 (`EffectDefinitionCodec`), so the legacy golden vectors still
apply.

Common block, 28 bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | kind (`ForceEffectKind`, 1..=12) |
| 1 | 1 | flags: bit 0 = envelope present; other bits zero |
| 2 | 2 | reserved, zero |
| 4 | 4 | duration_us (`0xFFFFFFFF` = infinite) |
| 8 | 4 | start_delay_us |
| 12 | 4 | sample_period_us |
| 16 | 4 | gain (i32) |
| 20 | 4 | direction (i32) |
| 24 | 4 | axis (u32) |

Then, if flagged, the envelope, 16 bytes: `attack_level: i32`,
`attack_time_us: u32`, `fade_level: i32`, `fade_time_us: u32`.

Then the type-specific tail:

| Kind | Tail |
|---|---|
| Constant | `magnitude: i32` (4 bytes) |
| Ramp | `start: i32`, `end: i32` (8 bytes) |
| Square, Sine, Triangle, SawtoothUp, SawtoothDown | `magnitude: i32`, `offset: i32`, `phase: u32` (1/100 degree), `period_us: u32` (16 bytes) |
| Spring, Damper, Friction, Inertia | `offset`, `positive_coefficient`, `negative_coefficient`, `positive_saturation`, `negative_saturation`, `dead_band` (six i32), `reserved: i32` zero (28 bytes) |
| Custom | `count: u32` (1..=4096), then `count` i32 samples |

The payload must end exactly at the end of the tail. Decoding only checks
shape; value ranges are checked by `logicontrol_protocol::validate` on both
sides of the pipe.

## Control messages

Request and response payloads are UTF-8 JSON documents (camelCase names;
shapes in `control.rs`). "empty" means a zero-length payload. Readers ignore
unknown fields. A zero-length response to GetOverview or GetInputSnapshot means
"not modified". A payload on a request listed as empty, or JSON that does not
decode into the request's record, is `InvalidArgument` / `MalformedRequest` and
counts as a protocol error (EmergencyStop is the exception: it ignores any
payload unread, so a stop never waits on a parse).

| Opcode | Name | Request | Response |
|---|---|---|---|
| 0x0100 | GetOverview | `OverviewRequest` or empty | `Overview`, or empty when `ifChangedSince` matches |
| 0x0101 | SelectWheel | `SelectWheelRequest` | `Overview` |
| 0x0102 | GetProfiles | `WheelConfigurationRequest` | `WheelProfileSet` |
| 0x0103 | ValidateProfile | `UpsertProfileRequest` | `ValidationReport` |
| 0x0104 | UpsertProfile | `UpsertProfileRequest` | `GameProfileInfo` |
| 0x0105 | DeleteProfile | `DeleteProfileRequest` | empty |
| 0x0106 | SetWheelDefault | `SetWheelDefaultRequest` | `WheelProfileSet` |
| 0x0107 | ImportProfiles | `ImportRequest` | `ImportSummary` |
| 0x0108 | RemoveWheelConfiguration | `WheelConfigurationRequest` | empty |
| 0x0109 | GetRecentApplications | empty | array of `RecentApplicationInfo` |
| 0x010A | StartInputMonitor | empty | empty |
| 0x010B | GetInputSnapshot | `InputSnapshotRequest` or empty | `InputSnapshot`, or empty when nothing is newer |
| 0x010C | StopInputMonitor | empty | empty |
| 0x010D | GetDiagnostics | empty | `DiagnosticSnapshot` |
| 0x010E | GetDiagnosticEvents | `DiagnosticPageRequest` | `DiagnosticEventPage` |
| 0x010F | GetTelemetry | empty | `BrokerTelemetryStatus` |
| 0x0110 | GetRuntimeSettings | empty | `RuntimeSettings` |
| 0x0111 | SetRuntimeSettings | `RuntimeSettings` | empty |
| 0x0112 | EmergencyStop | empty (any payload ignored) | empty |
| 0x0113 | ResetEmergencyStop | `ResetEmergencyStopRequest` or empty (`confirm: false`) | empty |
| 0x0114 | SetForceTest | `ForceTestRequest` | `ForceTestLease` |
| 0x0115 | Shutdown | `ShutdownRequest` or empty | empty |
| 0x0116 | GetBrokerInfo | empty | `BrokerInfo` |

Semantics:

- **GetOverview** replaces v1's QueryStatus, QueryControlSnapshot and
  QueryWheelCandidates. `revision` increases whenever any other field of the
  overview changes, so a polling client that passes `ifChangedSince` gets an
  empty reply while nothing changed and does not rebuild its lists. Every wheel
  entry carries its `configurationId` (v1's binary candidate list dropped it).
  `lifecycleReason` (on the overview and on each wheel entry) is a
  `LifecycleReason` (`logicontrol_protocol::lifecycle`): a camelCase string
  for a reason without data (`"selectionRequired"`, `"outputReady"`), an object
  with one camelCase key for a reason with data
  (`{"modeSwitchFailed": "notConnected"}`, `{"waitingForNativeMode": 49818}`,
  `{"nativeModeCorrelated": "containerId"}`). A saved wheel that is not
  connected has `"saved"`. The kebab-case texts in logs and diagnostics
  (`mode-switch-failed:NotConnected`) are its `Display` form.
- **Device IDs** are positive integers, valid for the broker process's
  lifetime; `0` is refused. `null` means "none": a wheel entry's `deviceId`
  is `null` for a saved wheel that is not connected, and the overview's
  `pinnedDeviceId` is the wheel chosen with SelectWheel, `null` for automatic
  selection (the wheel in use is the entry with `isSelected`).
- **SelectWheel** pins `deviceId`; `"deviceId": null` (or no `deviceId`)
  returns to automatic selection. An ID that is not connected fails with
  `NotFound` / `WheelNotFound`.
- **ValidateProfile** runs exactly the checks UpsertProfile would run and
  reports all problems (each with `field` and `kind`) without saving. A
  request that could be saved yields an empty `issues` list.
- **UpsertProfile / SetWheelDefault / DeleteProfile** fail with
  `InvalidArgument`, `NotFound`, `Conflict` or `StorageError` and a specific
  `ErrorKind` (`DuplicateExecutable`, `NameRequired`, `TextTooLong`,
  `PathNotExecutable`, `RangeUnsupported`, `PercentOutOfRange`,
  `ProfileLimit`, `StoreWriteFailed`, ...). Saving a profile or default that is
  currently in effect applies it immediately.
- **ImportProfiles** validates every entry first. With `dryRun` it only
  reports. Without it, the import is all-or-nothing: if any entry is rejected
  nothing is written and `committed` is false. An entry with an empty
  `executablePath` is rejected with `PathRequired` (the UI asks the user to
  relink it before importing). `ImportModelMismatch` is reported when the
  document's wheel model differs from the target wheel's.
- **RemoveWheelConfiguration** only removes a wheel that is not connected
  (`Conflict` / `WheelConnected` otherwise).
- **StartInputMonitor** gives the calling connection ownership of the input
  monitor for the selected wheel; another connection gets `Conflict` /
  `InputMonitorBusy`. Ownership ends on StopInputMonitor, Goodbye or
  disconnect.
- **GetDiagnosticEvents**: `offset` 0 is the newest event; `count` 1..=256.
- **GetRuntimeSettings / SetRuntimeSettings** read and set the live tuning,
  `RuntimeSettings` (`logicontrol_protocol::model`): `rangeDegrees`,
  `masterGain`, `periodicGain`, `springGain`, `damperGain`, `frictionGain`,
  `boundaryForce` and `idleAutocenter`, every field required. Gains and forces
  are `0..=10000`; the range is `40..=900` degrees. A value outside those bounds
  is `InvalidArgument` with `field` naming the first offending setting:
  `RangeUnsupported` for `rangeDegrees`, `GainOutOfRange` for a gain or force.
  A range the selected wheel does not support is also `InvalidArgument` /
  `RangeUnsupported`. Accepted settings take effect at once.
- **EmergencyStop** latches: output is forced to zero, every provider effect is
  stopped, and provider Hello and StartEffect are refused until
  **ResetEmergencyStop** with `confirm: true` (`ConfirmationRequired`
  otherwise). The latch survives client reconnects.
- **SetForceTest** starts, renews or stops the low-force direction test. It
  requires a selected, ready, uniquely identified wheel, no provider session
  (`Conflict` / `ProviderActive`), no latched Emergency Stop, and identity
  fields (`model`, `vendorId`, `productId`, `revision`) equal to the selected
  wheel's (`ForceTestIdentityMismatch`). Magnitude (30 %), ramp (150 ms) and
  lease (350 ms) are broker constants. The test ends on `direction: stop`,
  lease expiry, the owning connection closing, a provider connecting, device
  removal, Emergency Stop or broker shutdown, always with a firmware StopAll.
- **Shutdown** stops all output (StopAll barrier, drained), replies, and then
  exits the broker.

## Constants

| Constant | Value |
|---|---|
| Heartbeat interval / owner lease | 100 ms / 350 ms |
| Provider request deadline | 250 ms |
| Provider connect wait / negative cache | 50 ms / 1 s |
| Hello deadline | 1 s |
| Control request deadline (client default) | 5 s |
| Broker runtime invoke timeout | 250 ms |
| Protocol errors tolerated per connection | 3 |
| Effects per session | 16 |
| Custom samples | 1..=4096 |
| Device path | 1..=512 UTF-8 bytes |
| Force test renew / lease / ramp / magnitude | 100 ms / 350 ms / 150 ms / 3000 |

## Versioning

- A new optional JSON field, a new `ErrorKind`, or a new capability bit does
  not change the version.
- A new opcode or a new required field bumps the minor version. Peers
  negotiate `min(client, broker)` in Hello and must not use anything newer.
- Any change to the header past byte 8, to an existing binary payload, or to
  the meaning of an existing opcode bumps the major version and renames the
  pipes (`LogiControl.v3...`).

## Differences from v1.3

- Two role-specific pipes with the user SID in the name, an explicit DACL,
  `PIPE_REJECT_REMOTE_CLIENTS`, a first-instance guard and a client-side owner
  check, instead of one pipe relying on .NET's `CurrentUserOnly`.
- The session ID left the header; `status` moved into it; errors carry a kind,
  a field name and a message.
- Providers can no longer latch Emergency Stop and cannot see other sessions.
- QueryEffect no longer returns the definition (the provider never used it).
- Control payload limit raised from 64 KiB to 4 MiB (large profile sets failed
  in v1).
- One overview query with change detection replaces three polling queries;
  wheel entries always include the configuration ID.
- New control operations: ValidateProfile, ImportProfiles (dry run,
  all-or-nothing), GetBrokerInfo. The force test request echoes the wheel
  identity shown to the user.
