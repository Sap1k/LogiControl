# Architecture

This document describes how the Rust implementation works. Everything here
is automated-test-only: the Rust stack has not yet run on a physical wheel
(see [the hardware matrix](hardware-matrix.md)). [IPC v2](ipc-v2.md) is the
normative description of the pipes and messages; this document does not
repeat it.

## Components and processes

```text
 game process (untrusted)            per-user broker process             kernel
+-----------------------------+     +--------------------------------+
| DirectInput                 |     | LogiControl.Broker.exe         |
|   -> logicontrol-ffb (DLL)  |====>|  provider pipe                 |
+-----------------------------+     |  service -> runtime (500 Hz)   |
                                    |          -> HID output pump    |---> hidclass.sys -> wheel
+-----------------------------+     |  devices (lifecycle)           |
| LogiControl.exe (UI)        |====>|  control pipe                  |
| LogiControl.Broker.exe CLI  |     |  store (profiles.v2.json, log) |
+-----------------------------+     +--------------------------------+

LogiControl.Setup.exe: run on demand, elevated, writes the provider registration.
```

| Process | Built from | Role |
|---|---|---|
| Game with the provider DLL | `logicontrol-ffb` (`LogiControl.Ffb.x64.dll`, `LogiControl.Ffb.x86.dll`) | DirectInput loads it as the wheel's effect driver. It translates `IDirectInputEffectDriver` calls into provider-pipe requests. |
| Broker | `logicontrol-broker` (`LogiControl.Broker.exe`) | The only process that opens the wheel. Owns effects, mixing, timing, profiles, safety policy, device lifecycle and HID output. One per user; a second one exits with code 3. |
| Control panel | `logicontrol-ui` (`LogiControl.exe`) | A control-pipe client. Never opens a HID device. |
| Command-line client | `logicontrol-broker` subcommands | Control-pipe client for `status`, `devices`, `settings`, `emergency-stop` and so on. |
| Setup | `logicontrol-setup` (`LogiControl.Setup.exe`) | Registers and unregisters the provider DLL. Not running otherwise. |

The packaged file names are those in a release zip (see
[releasing](releasing.md)); development builds keep cargo's names
(`logicontrol-broker.exe`, `logicontrol_ffb.dll`, ...).

## The life of an effect

A game downloads and starts a constant force. Each step names the crate and
the thread it runs on.

1. **Download.** The game calls `IDirectInputEffect::Download`. DirectInput
   calls `IDirectInputEffectDriver::DownloadEffect` on the provider DLL
   (`logicontrol-ffb`, the game's calling thread). `marshal::marshal_effect`
   checks every `dwSize` and pointer it reads, copies the `DIEFFECT` and its
   type-specific data into an `EffectDefinition`, and
   `logicontrol_protocol::validate` clamps and checks it.
2. **Send.** `pipe::PipeBackend` connects on first use (Hello, then
   `BindDevice` with the HID interface path DirectInput supplied) and sends
   `UpsertEffect` over the provider pipe (`logicontrol-ipc`
   `ClientConnection`, same game thread, 250 ms deadline). Once bound, a
   heartbeat thread (`logicontrol-ffb-heartbeat`) sends a heartbeat whenever
   no other request was sent for 100 ms. A failed connect is remembered for
   1 s, during which calls fail at once without waiting for the pipe.
3. **Receive.** In the broker, the provider accept thread hands the
   connection to its own connection thread (`logicontrol-service`
   `provider.rs`). The thread decodes the frame, checks the values the
   protocol leaves to the broker, checks the device binding, validates the
   definition again, and only then runs the request on the runtime thread
   through `RuntimeHandle::invoke` (250 ms timeout).
4. **Start.** `StartEffect` reaches `Coordinator::start_effect`
   (`logicontrol-engine`, runtime thread). The first session to start an
   effect claims the wheel; its game profile, if any, is applied at that
   moment.
5. **Render.** The runtime thread (`LogiControl 500 Hz effect engine`,
   `logicontrol-runtime`) ticks every 2 ms while effects are active.
   `RuntimeCore::step` asks the mixer for the software force (firmware slot 0)
   and for condition changes (slots 1 to 3), applies range, autocenter and
   Emergency Stop policy, and publishes to the output sink. It never blocks
   on HID.
6. **Encode and write.** The HID output pump (`LogiControl HID output`
   thread, `logicontrol-runtime` `pump.rs`) keeps one write in flight. Slot-0
   force coalesces to the latest value; condition changes and barriers
   (StopAll, range, autocenter) go through one bounded FIFO and are never
   dropped or reordered. `ClassicWheelProtocol` (`logicontrol-protocol`)
   encodes each command; `logicontrol-hid` frames it to the exact output
   report length and writes it with `HidTransport::write_output_report`
   (overlapped `WriteFile` in the Win32 backend) with a 100 ms timeout.
7. **Device.** `hidclass.sys` sends the report to the wheel.

Stopping, destroying and the game's exit run the same path in reverse. When
the owning session ends, the coordinator resets its effects and publishes a
StopAll barrier.

## Threads and ownership in the broker

| Thread | Owner crate | Owns |
|---|---|---|
| main | `logicontrol-broker` | Starts the host, waits for a shutdown trigger, runs the ordered shutdown |
| `LogiControl 500 Hz effect engine` | `logicontrol-runtime` | `RuntimeCore`, the `Coordinator` (all session, effect and slot state) and the attached output sink. Raised to `THREAD_PRIORITY_HIGHEST` and the MMCSS "Games" task |
| `LogiControl HID output` | `logicontrol-runtime` | The output transport while a wheel is attached (above-normal priority) |
| `logicontrol-devices` | `logicontrol-devices` | `DeviceMachine`, its timers, the device snapshot |
| `logicontrol-devices-hid` | `logicontrol-devices` | Runs one HID operation at a time: enumerate, calibrate, mode switch, open and initialize, detach |
| `logicontrol-devices-notify` | `logicontrol-devices` | Forwards device-change notifications |
| accept threads (one per pipe) | `logicontrol-service` | The listening pipe instance |
| one connection thread per client | `logicontrol-service` | That connection's session |
| `logicontrol-events` | `logicontrol-service` | Consumes runtime and coordinator events (faults, ownership, profile changes) |
| input monitor, steering feed | `logicontrol-service` | An input handle for the selected wheel, only while needed |
| `logicontrol-diagnostic-log` | `logicontrol-store` | Appends to `broker.log` |
| `logicontrol-session-window` | `logicontrol-broker` | A hidden window that receives `WM_QUERYENDSESSION`/`WM_ENDSESSION` |

Rules:

- Only the runtime thread touches the coordinator. Other threads send it
  commands with `RuntimeHandle::invoke`; attach, detach, StopAll and shutdown
  are commands too, so they are totally ordered with rendering.
- Only the device layer opens a transport. On attach it hands the transport
  to a new `HidOutputPump` and the pump to the runtime (`OutputLink`, which
  `logicontrol-service` implements).
- The device machine runs at most one HID operation at a time, so two HID
  transitions never overlap.
- `logicontrol-service` counts every thread it spawns; the test
  `every_thread_is_joined_after_shutdown` proves that shutdown joins them all.

Start order (`logicontrol_service::host::start`): bind the provider pipe and
then the control pipe as first instances (a failure here means another
broker is running, and nothing else has been touched); create the data and
log directories and start the diagnostic buffer; open the profile store;
start the runtime; start the event thread; start the device manager, whose
first scan may attach a wheel; start the accept threads.

Shutdown order (`HostHandle::shutdown`): stop accepting; cancel every
connection and join its thread (each provider session closes, with StopAll
if it owned the wheel); StopAll and wait until it is written; stop the input
monitor and steering feed; shut the device manager down (the runtime's
StopAll barrier, the pump's final StopAll, then the transport is closed);
stop the runtime thread; stop the event thread; flush the log.

## Device lifecycle

`DeviceMachine` (`logicontrol-devices`) decides which wheel is used and
moves it from its compatibility presentation to its native one. It takes
`now` and events and returns actions; it never touches HID itself.

| State | Lifecycle reason | Meaning |
|---|---|---|
| `Absent` | `initial`, `no-supported-wheel`, `selected-device-absent` | No usable wheel |
| `Observed` | `selection-required`, `ambiguous-physical-correlation`, `compatibility-device-observed` | Several wheels in automatic mode, conflicting evidence, or a compatibility wheel seen |
| `Identified` | `revision-identified-classic-wheel` | A compatibility wheel whose revision matched the catalog |
| `Calibrating` | `waiting-for-power-on-calibration` | Waiting for the wheel's power-on steering sweep (15 s timeout) |
| `WaitingForPower` | `waiting-for-wheel-power` | Calibration timed out; it is tried again after 1 s |
| `Switching` | `sending-preferred-mode-sequence` | Sending the mode-switch reports with `HidD_SetOutputReport` |
| `AwaitingNativeMode` | `waiting-for-C29A` and similar | Polling every 200 ms for the native presentation (10 s timeout) |
| `NativeModeReady` | `already-preferred`, `container-id`, `location-path`, `parent-instance` | Native presentation found and correlated; open after a 250 ms settle delay |
| `Attached` | `managed-broker-output-ready` | Initialized and owned by the runtime |
| `Faulted` | `native-mode-timeout`, `mode-switch-failed:<error>`, `continuous-output-fault`, ... | Any failure; the next scan or selection starts over |

The rules the machine enforces:

- A model is identified only by `logicontrol_protocol::try_identify`, which
  needs a matching `bcdDevice` revision. An unknown `C294` revision never
  becomes a candidate and is never opened (test
  `unknown_compatibility_revision_is_strictly_read_only`).
- The mode switch is committed before the first report is sent, so it is
  never sent twice for one attempt. Only the final step of a plan may fail
  with "device gone", because the wheel detaches after it.
- Re-enumerated presentations are correlated with the original wheel by
  container ID, USB location path or parent instance. Ambiguous evidence
  leaves the wheel read-only.
- Attaching writes StopAll, autocenter off, the range report(s) and the
  autocenter parameters, then waits for an output barrier before the wheel
  is reported ready.
- With one supported wheel present, it is used automatically. With several,
  the user must select one (`SelectWheel`); a selection is sticky across
  removal. Changing the selection detaches the old wheel (StopAll last)
  before the new one is touched.
- Device timeouts run on the injected clock; tests drive them with
  `InlineDriver` on manual time.

The four catalog wheels and their switch plans are in
`crates/logicontrol-protocol/src/catalog.rs`.

## Sessions, ownership and the heartbeat lease

- Every pipe connection is a session. Provider sessions (up to 32) can own
  the wheel; control sessions (up to 8) cannot submit effects.
- The first provider session to start an effect owns the wheel. Another
  provider's start fails with `OtherApplicationHasPriority` until the owner
  goes idle or ends.
- The owner must be heard from at least every 350 ms. Every valid provider
  request renews the lease, and the DLL sends a heartbeat after 100 ms
  without another request. When
  the lease expires, the coordinator resets that session's effects,
  publishes StopAll and releases ownership. This covers a hung game; a game
  that crashes or exits closes the pipe, which ends the session at once.
- A provider's `StopAll` or `Reset` device command affects only its own
  effects; a non-owner's command does not touch the wheel.

## Profiles and the store

`logicontrol-store` keeps one file per user: `profiles.v2.json` in the data
directory (`%LOCALAPPDATA%\LogiControl` by default, `--data-dir` to
override). It holds saved wheel configurations, each with its default
settings and game profiles keyed by exact executable path, and the recent
applications list.

- Saves are atomic (`ReplaceFileW`) and keep the previous file as
  `profiles.v2.json.bak`. If the main file cannot be loaded the backup is
  tried. A file that cannot be loaded is moved aside as
  `<name>.corrupt-<UTC stamp>` and reported, never overwritten; when neither
  file loads, the store starts empty.
- The format is the serde form of the store document with a schema version.
  It is a clean break: nothing is read from or written to the .NET broker's
  `profiles.v1.json`, so wheels and profiles saved by the .NET broker are not
  carried over.
- The broker resolves a provider's executable from the pipe client's process
  ID. When that session claims the wheel, the matching game profile's
  settings are applied; when ownership ends, the wheel default returns
  (test `a_profile_applies_on_claim_and_the_default_returns_on_release`). A
  profile's settings are never remembered as the wheel's own.
- Diagnostics go to a 256-entry ring buffer and to `logs\broker.log` in the
  data directory (JSON lines, rotated at 1 MiB, three files kept).

## Control plane and the UI

The control pipe carries JSON requests (see [IPC v2](ipc-v2.md)).
`logicontrol-client` wraps them in the `ControlApi` trait;
`PipeControlClient` is the pipe implementation used by the broker's
command-line client.

The UI (`logicontrol-ui`) is built around one state value and one reducer:

- `state`: the whole control-panel state as plain data.
- `reduce`: `reduce(&mut AppState, UiEvent) -> Vec<Effect>` is the only
  place state changes. Effects are requests, timers and host actions.
- `present`: a pure mapping from the state to the Slint globals; lists are
  updated in place by key (`keyed_model`).
- `worker`: a request thread (`logicontrol-ui-requests`) and a separate
  safety thread (`logicontrol-ui-safety`) for Emergency Stop and the force
  test, each with its own `ControlApi`, so a safety request never waits
  behind a slow save.
- Timers: overview poll every 1 s (with `ifChangedSince`, paused while the
  window is hidden), input snapshots about every 16 ms while the input
  monitor runs, force-test renewal every 100 ms.
- `fake`: an in-memory broker used by tests and by `--mock`.

State of the UI in this tree: the window, reducer, workers, mock broker,
support-bundle builder and preference model exist and are tested. The
connection to a running broker, broker launching, the tray icon,
file dialogs, persistence of preferences and launch at sign-in are not yet
implemented: without `--mock` the window shows the "broker stopped" state,
and the corresponding actions report "not available in this build".

## Provider registration

DirectInput finds the provider through the registry. `logicontrol-setup`
writes, for CLSID `{32FC17A4-0050-419A-BB41-59B228B5CFF4}`:

- the COM class with `InprocServer32` pointing at the x64 DLL in the 64-bit
  registry view and at the x86 DLL in the 32-bit view
  (`ThreadingModel=Both`);
- for each native product ID (`C29A`, `C29B`, `C299`, `C298`), in `HKLM` and
  in the elevated account's `HKCU`: the `OEMForceFeedback` key naming the
  CLSID, its effect list, and the steering axis's `Axes\0` force-feedback
  attributes.

`logicontrol-setup plan` prints every key and value.

The tool is backup-first and manifest-owned:

- Before writing, it records the prior data (or absence) of every value it
  will write, whether each key existed, and any other provider's effect
  subkeys. It writes the backup and a manifest to its state directory,
  `%ProgramFiles%\LogiControl\Setup` (writable only by administrators, so
  `uninstall` can trust what it reads).
- A registration it did not make (for example one left by the old
  development script) is a conflict: it refuses with exit code 4 unless
  `--replace-existing-provider` is given after the user agrees, and puts the
  old entries back on uninstall.
- If a write fails, every write of the run is undone (exit code 6).
- `uninstall` removes only what the manifest says it wrote, restores the
  backed-up values, and removes keys it created once they are empty.
- `install`, `repair` and `uninstall` need an elevated process (exit code 3
  otherwise). `status` and `plan` are read-only and need no elevation.
- All registry access goes through the `Registry` trait; the tests use
  `MemoryRegistry` and never touch the real registry.

The control panel is meant to use the read-only `status` in-process and to
launch `LogiControl.Setup.exe` elevated for install, repair and uninstall,
reading its `--result-file`. That integration is not in this tree yet (see
the previous section).

## Trust boundaries

| Boundary | What is untrusted | Validated where |
|---|---|---|
| DirectInput to the DLL | Every pointer, `dwSize`, count and value a game passes | `logicontrol-ffb` `marshal.rs` and `driver.rs` (sizes and pointers), then `logicontrol_protocol::validate` |
| Provider pipe | The DLL runs inside an arbitrary game | `logicontrol-ipc` (frame header, payload length before reading, request IDs, three errors and the connection closes); `logicontrol-service` `provider.rs` (mask bits, flags, iterations, gain, device command, device binding); `validate` again before the engine sees an effect |
| Control pipe | Any process of the same user | `logicontrol-ipc` (framing, 4 MiB limit); JSON decoding; the control service and the store check every field (`ErrorKind` with the field name) |
| Pipe access | Other users and machines | Explicit DACL granting only the broker's user, `PIPE_REJECT_REMOTE_CLIENTS`, first-instance guard; clients check that the pipe's owner is their own user |
| Broker to wheel | Game-controlled values | Clamped again in the engine and at the output pump (`MAX_FORCE`), report length checked against the catalog |
| Files | `profiles.v2.json` and setup state may be damaged | Bounded reads, schema and rule validation, quarantine; setup checks the manifest's backup hash and refuses entries it would never have written |

Effects cross the provider pipe in a fixed binary encoding; no native
pointer layout such as `DIEFFECT` is ever sent.

## Failure handling: every StopAll path

Every path that can leave force applied ends in a firmware StopAll. The
tests run against the fake transport's ordered output log.

| Path | Mechanism | Proven by |
|---|---|---|
| Normal shutdown | Ordered shutdown: StopAll and drain, detach (runtime StopAll barrier, then the pump's final StopAll), close | `logicontrol-service` `normal_shutdown_writes_stop_all_last_and_closes_the_transport`, `shutdown_while_idle_still_ends_with_stop_all`; `logicontrol-devices` `shutdown_from_attached_writes_stop_all_last_and_closes_everything` |
| Control `Shutdown` | StopAll barrier drained, reply, then the ordered shutdown | `control_shutdown_drains_and_stops_the_host`; broker `serve_and_every_client_command` |
| Console close, Ctrl+C, Ctrl+Break, logoff, system shutdown | Console handler and hidden session window signal the main thread, which runs the ordered shutdown (terminating events wait up to 4.5 s) | broker `ctrl_break_shuts_down_cleanly`, `window_close_shuts_down_cleanly`; unit tests `terminating_events_wait_for_the_shutdown_to_finish`, `window_messages_map_to_triggers` |
| IPC loss, client crash | The connection ends; a guard closes the session on the runtime thread, which resets its effects and publishes StopAll if it owned the wheel | `provider_disconnect_mid_effect_stops_the_wheel`; engine `close_session_resets_effects_and_requests_barrier_only_for_the_owner` |
| Client hang | The 350 ms owner lease expires: reset, StopAll, release | `provider_hang_expires_the_lease`; engine `lease_expiry_resets_owner_requests_barrier_and_releases_ownership` |
| Invalid input | Rejected before the engine; never changes output; three protocol errors close the connection (and so end the session) | `invalid_input_never_changes_output_and_three_violations_close`, `oversize_frame_is_refused_without_reading_it`; `logicontrol-ffb` `marshaller.rs` tests |
| Device removal | Effects reset, StopAll attempted, transport closed; the wheel is attached again when it returns | `device_removal_resets_effects_and_reattach_works`; devices `removal_while_attached_resets_effects_and_recovery_reattaches` |
| Output fault (write error, timeout, full queue) | The pump stops, attempts one StopAll, drops the transport and reports the fault; the device layer faults and rescans | `output_write_fault_resets_and_recovers_on_rescan`; runtime `hid_write_failure_attempts_stop_all_closes_transport_and_signals_fault`, `write_timeout_faults_the_pump`, `full_queue_faults_safe_instead_of_dropping_a_barrier` |
| Internal failure, panic | A panic on the runtime thread takes the fail-safe StopAll path and faults the runtime (new provider sessions refused, control still works); a pump thread panic is an output fault; a panic in `serve` still runs the ordered shutdown and exits with code 1 | `runtime_fault_stops_output_refuses_sessions_and_keeps_control`; runtime `mixer_panic_takes_the_fault_path`, `pump_thread_panic_reaches_the_runtime_as_an_output_fault`, `writer_thread_panic_faults_safe`; broker `a_panic_runs_the_ordered_shutdown_and_exits_1` |
| Dropping the output | Dropping a pump writes a final StopAll; a stuck write is canceled after a grace period | runtime `drop_writes_a_final_stop_all_and_closes_the_transport`, `drop_cancels_a_stuck_write_after_the_grace_period`, `dropping_the_last_handle_shuts_down_with_stop_all` |
| Emergency Stop | A latch: output held at zero, every effect stopped, idle autocenter off, provider Hello and StartEffect refused until a confirmed reset | `emergency_stop_latches_until_confirmed_reset`; runtime `emergency_stop_disables_idle_autocenter_until_manual_reset`; devices `reattach_while_emergency_stop_is_latched_never_enables_idle_autocenter` |
| Force test end | Stop request, lease expiry (350 ms), the owning connection closing, a provider connecting, removal, Emergency Stop, shutdown; each ends with StopAll | `force_test_start_renew_and_stop`, `force_test_lease_expires_on_the_clock`, `force_test_ends_when_its_connection_closes`, `force_test_ends_when_a_provider_connects`, `force_test_ends_on_wheel_removal`, `force_test_ends_on_emergency_stop`; engine `force_test_ends_with_barrier_on_every_end_condition` |

Test names without a crate are in `crates/logicontrol-service/tests`
(`stop_all.rs`, `control.rs`). Broker tests are in
`crates/logicontrol-broker/tests/process.rs`; they start the real executable
with `--fake-hid` on a unique instance.

Other failure rules:

- An unknown model or revision is never switched and never driven.
- A broker that starts finds no wheel state from a previous run: it
  discovers afresh and initializes the wheel (StopAll first) before any
  force is accepted.
- An unreadable profile store is moved aside and the broker starts with an
  empty store. Only when the file cannot be preserved does the broker stop
  (exit code 4) instead of risking an overwrite.

## Soft stop (experimental, off by default)

The soft stop (in code: the range lock) pushes the wheel back when it is
turned past the configured steering range, using the "boundary force"
setting. The .NET broker computed this force but never fed it a steering
position, so the setting had no effect there.

- It is enabled only with `serve --enable-soft-stop` or
  `LOGICONTROL_ENABLE_SOFT_STOP=1` (exactly `1`; other values leave it off
  with a warning). With it off, no input handle is opened for it and no
  boundary force is ever produced (test
  `disabled_soft_stop_opens_no_input_and_never_enables_the_lock`).
- When enabled, a steering-feed thread reads the attached wheel's input
  reports, takes the Generic Desktop X axis, scales it to `0..=16383` and
  publishes each sample to the runtime's `SteeringInput` mailbox. The lock
  engages at or below 256 and at or above 16127, and releases at 1024 and
  15359 (constants in `logicontrol-engine` `engine.rs`).
- Staleness: an engaged lock releases when no sample has arrived for more
  than 100 ms (`Coordinator::RANGE_LOCK_STALE_AFTER`). A wheel held still may
  send no reports, so while the input handle is healthy the feed re-publishes
  the last position after every 25 ms read timeout. A read error, detach,
  selection change or stop clears the mailbox and stops publishing; a reader
  that hangs publishes nothing, so the lock goes stale and releases.
- It also releases on Emergency Stop, StopAll and device removal, and
  produces no force with actuators off.
- It is off by default because its sign, thresholds and feel can only be
  confirmed on a physical wheel. It is listed in the deferred
  hardware-validation list.
