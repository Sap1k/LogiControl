# Architecture

This document describes how the Rust implementation works. Everything here
is automated-test-only: the Rust stack has run end to end on the maintainer's
wheel once, informally (2026-11-29; the force direction was found reversed
then and has been corrected in code), but it has not been through a recorded
validation run, so nothing here is promoted to physically verified (see [the
hardware matrix](hardware-matrix.md)). [IPC v2](ipc-v2.md) is the normative
description of the pipes and messages; this document does not repeat it.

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

LogiControl.Setup.exe: started elevated by the UI (or by hand), writes the provider registration.
```

| Process | Built from | Role |
|---|---|---|
| Game with the provider DLL | `logicontrol-ffb` (`LogiControl.Ffb.x64.dll`, `LogiControl.Ffb.x86.dll`) | DirectInput loads it as the wheel's effect driver. It translates `IDirectInputEffectDriver` calls into provider-pipe requests. |
| Broker | `logicontrol-broker` (`LogiControl.Broker.exe`) | The only process that opens the wheel. Owns effects, mixing, timing, profiles, safety policy, device lifecycle and HID output. One per user; a second one exits with code 3. |
| Control panel | `logicontrol-ui` (`LogiControl.exe`) | A control-pipe client. Launches the broker when none runs and the setup tool (elevated) on request. Never opens a HID device. |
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

   The effect handle the game receives belongs to the DLL, not the broker:
   one counter per COM driver object issues 1, 2, 3, ... and never reuses a
   number, and each broker session maps those handles to its own. After a
   reconnect (for example a broker restart) the map is empty, so an old
   handle fails with `DIERR_NOTDOWNLOADED` without anything being sent and
   can never address an effect downloaded later; DirectInput then downloads
   the effect again. (E2E test
   `stale_handle_after_reconnect_never_addresses_a_new_effect`.)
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

   Force sign convention: a positive force turns the wheel to the right
   (clockwise, towards higher steering-axis values) and a negative force
   turns it to the left. This holds for the game's software mix, the force
   test (`Left` is negative) and the soft stop. On the wire the slot-0 byte
   is `0x80 - round(force / 10000 * 127)`: below `0x80` for a positive force,
   above it for a negative one, `0x80` for zero. It was established from a
   hardware observation on 2026-11-29 (the earlier implementation had the
   sign reversed); the corrected encoding is automated-test-only until it is
   re-observed on a wheel.
7. **Device.** `hidclass.sys` sends the report to the wheel.

Stopping, destroying and the game's exit run the same path in reverse. When
the owning session ends, the coordinator resets its effects and publishes a
StopAll barrier.

## Threads and ownership in the broker

| Thread | Owner crate | Owns |
|---|---|---|
| main | `logicontrol-broker` | Starts the host, waits for a shutdown trigger, starts the ordered shutdown and waits for it |
| `logicontrol-shutdown` | `logicontrol-service` | Runs the ordered shutdown (so a control `Shutdown` request, which arrives on a connection thread, can start it) |
| `LogiControl 500 Hz effect engine` | `logicontrol-runtime` | `RuntimeCore`, the `Coordinator` (all session, effect and slot state) and the attached output sink. Raised to `THREAD_PRIORITY_HIGHEST` and the MMCSS "Games" task |
| `LogiControl HID output` | `logicontrol-runtime` | The output transport while a wheel is attached (above-normal priority) |
| `logicontrol-devices` | `logicontrol-devices` | `DeviceMachine`, its timers, the device snapshot |
| `logicontrol-devices-hid` | `logicontrol-devices` | Runs one HID operation at a time: enumerate, calibrate, mode switch, open and initialize, detach |
| `logicontrol-devices-notify` | `logicontrol-devices` | Forwards device-change notifications into the driver's channel; blocks until one arrives, ends when the driver has stopped |
| `logicontrol-accept-provider`, `logicontrol-accept-control` | `logicontrol-service` | The listening pipe instance |
| `logicontrol-provider-<n>`, `logicontrol-control-<n>` (one per client) | `logicontrol-service` | That connection's session |
| `logicontrol-events` | `logicontrol-service` | Consumes runtime and coordinator events (faults, ownership, profile changes) |
| `logicontrol-input-monitor`, `logicontrol-steering-feed` | `logicontrol-service` | An input handle for the selected wheel, only while needed (control-panel input monitor; soft-stop steering feed) |
| `logicontrol-diagnostic-log` | `logicontrol-store` | Appends to `broker.log` |
| `logicontrol-session-window` | `logicontrol-broker` | A hidden window that receives `WM_QUERYENDSESSION`/`WM_ENDSESSION` |
| `logicontrol-control-shutdown` | `logicontrol-broker` | Turns a control `Shutdown` request into the main thread's shutdown trigger |
| `logicontrol-diagnostic-mirror` | `logicontrol-broker` | Copies new diagnostics to stderr every 250 ms |
| `logicontrol-shutdown-watchdog` | `logicontrol-broker` | Exits the process if the ordered shutdown has not finished within 20 s |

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
first scan may attach a wheel; start the accept threads. A failure undoes
what was already started: while the runtime, event thread or device manager
is starting, a guard shuts the runtime down (its final StopAll) and joins
the event thread; once the accept threads are starting the host exists, and
dropping its handle runs the ordered shutdown.

Shutdown order (`HostHandle::shutdown`): stop accepting; cancel every
connection and join its thread (each provider session closes, with StopAll
if it owned the wheel); StopAll and wait until it is written; stop the input
monitor and steering feed; shut the device manager down (the runtime's
StopAll barrier, the pump's final StopAll, then the transport is closed);
join the steering-feed threads a hung reader left behind; stop the runtime
thread; stop the event thread; flush the log. The steps run on the
`logicontrol-shutdown` thread; `shutdown` joins it and is idempotent.

## Device lifecycle

`DeviceMachine` (`logicontrol-devices`) decides which wheel is used and
moves it from its compatibility presentation to its native one. It takes
`now` and events and returns actions; it never touches HID itself.

The state is a `DeviceLifecycleState` and the reason a typed
`LifecycleReason` (both in `logicontrol-protocol`; reasons that carry data
hold a `FailureCause`, a product ID or a `CorrelationMethod`). The table lists
the reasons by their `Display` text, which is what logs and diagnostics show;
on the control pipe they travel as camelCase JSON (see [IPC v2](ipc-v2.md)).

| State | Lifecycle reason | Meaning |
|---|---|---|
| `Absent` | `initial`, `no-supported-wheel`, `selected-device-absent` | No usable wheel |
| `Observed` | `selection-required`, `ambiguous-physical-correlation`, `compatibility-device-observed` | Several wheels in automatic mode, conflicting evidence, or a compatibility wheel seen |
| `Identified` | `revision-identified-classic-wheel` | A compatibility wheel whose revision matched the catalog |
| `Calibrating` | `waiting-for-power-on-calibration` | Waiting for the wheel's power-on steering sweep (15 s timeout) |
| `WaitingForPower` | `waiting-for-wheel-power` | Calibration timed out; it is tried again after 1 s |
| `Switching` | `sending-preferred-mode-sequence` | Sending the mode-switch reports with `HidD_SetOutputReport` |
| `AwaitingNativeMode` | `waiting-for-<PID>`, for example `waiting-for-C29A` | Polling every 200 ms for the native presentation (10 s timeout) |
| `NativeModeReady` | `already-preferred`, `container-id`, `location-path`, `parent-instance` | Native presentation found and correlated; open after a 250 ms settle delay |
| `Attached` | `managed-broker-output-ready` | Initialized and owned by the runtime |
| `Faulted` | `native-mode-timeout`, `mode-switch-failed:<cause>`, `power-on-calibration-failed:<cause>`, `broker-attach-failed:<cause>`, `continuous-output-fault`, ... (`<cause>` is a `FailureCause` such as `NotConnected` or `Timeout`) | Any failure; the next scan or selection starts over |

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
  autocenter parameters, hands the transport to the runtime (whose policy
  publishes range and autocenter again), then waits for a ready barrier
  before the wheel is reported ready. Range and autocenter therefore reach
  the wheel twice on attach, as they did in the .NET implementation.
- A settings change sends no report from the device layer: the runtime
  republishes range and autocenter to an attached wheel itself (test
  `a_settings_change_sends_no_report_from_the_device_layer`).
- With one supported wheel present, it is used automatically. With several,
  the user must select one (`SelectWheel`); a selection is sticky across
  removal. Changing the selection detaches the old wheel (StopAll last)
  before the new one is touched.
- Device timeouts run on the injected clock; tests drive them with
  `InlineDriver` (feature `testing`) on manual time.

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
  publishes StopAll and releases ownership. This covers a game process that
  stops entirely (or whose DLL heartbeat thread stops); a game that crashes
  or exits closes the pipe, which ends the session at once. It does not
  cover a game whose own thread hangs while the DLL's heartbeat thread keeps
  running: the lease stays renewed and the last force stays applied until
  the game recovers, exits, or Emergency Stop is used.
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

The control pipe carries JSON requests (see [IPC v2](ipc-v2.md)). Each
operation is defined once, as a typed request in
`logicontrol_protocol::control`: a `ControlRequest` type per opcode fixes the
request body, the reply and their codecs, and `AnyControlRequest` is the union
of all of them. The broker's control service decodes each frame once into an
`AnyControlRequest` and dispatches on its variant; the client sends every call
through the same types. `logicontrol-client` wraps them in the
`ControlApi` trait; `PipeControlClient` is the pipe implementation used by
the broker's command-line client and by the control panel. It connects
lazily on the first request and, after a transport failure, makes exactly one connect
attempt on the next request (no retry loops).

The UI (`logicontrol-ui`) is built around one state value and one reducer.
The `.slint` sources under `ui/` are compiled by `build.rs`; the generated
components and globals live in `logicontrol_ui::ui` (`MainWindow` and
`AppTray` are re-exported at the crate root).

- `state`: the whole control-panel state as plain data.
- `reduce` (`src/reduce/`): `reduce(&mut AppState, UiEvent) -> Vec<Effect>`
  is the only place state changes. Effects are requests, timers and host
  actions.
- `present` (`src/present/`): a pure mapping from the state to the Slint
  globals, one module per page or surface; lists are updated in place by key
  (`keyed_model`).
- `app`: the glue between Slint, the reducer, the workers and the host.
- `worker`: a request thread (`logicontrol-ui-requests`) and a separate
  safety thread (`logicontrol-ui-safety`) for Emergency Stop and the force
  test, each with its own `ControlApi`, so a safety request never waits
  behind a slow save.
- Timers: overview poll every 1 s (with `ifChangedSince`, paused while the
  window is hidden), input snapshots about every 16 ms while the input
  monitor runs, force-test renewal every 100 ms.
- `fake`: an in-memory broker (`FakeBroker`) used by tests, screenshots
  and `--mock`; `scenario` scripts it into named demo situations.
- `mock`: `MockHost`, the host of `--mock`, screenshots and the headless
  window tests; it touches nothing real.
- `harness` (only with the crate's `testing` feature, which the crate's own
  tests enable): `Harness`, a deterministic driver that runs request effects
  inline against `FakeBroker` connections or, with `Harness::with_clients`,
  any `ControlApi`, and records every other effect. No production build
  contains it.
- `host`: performs every effect that is not a request or a timer, each
  concern behind a small seam so tests use fakes and temp directories.
  `RealHost` wires the Windows implementations together; slow work runs on
  background threads and comes back as events.

What the host does (`crates/logicontrol-ui/src/host`):

- **Broker process** (`broker.rs`). On start the panel connects to a
  running broker or launches one hidden: `LogiControl.Broker.exe` from its
  own folder (then cargo's `logicontrol-broker.exe`;
  `LOGICONTROL_BROKER_PATH` overrides), with `serve` plus `--fake-hid`,
  `--enable-soft-stop` and `--instance` as configured. Exit code 3 from the
  launched broker means another broker already runs, and the panel uses
  that one. A launch failure (path, exit code, the tail of its stderr) is
  its own state with Retry. On Exit the panel asks the broker to shut down
  when it started it, or always if the user chose that in Settings; it
  waits up to 5 s and terminates only a broker it started.
- **Window and tray.** The notification-area icon is Slint's
  `SystemTrayIcon` (`ui/tray.slint`), with a tooltip and a menu: open,
  status, active profile, start or stop the broker, Emergency Stop (or its
  reset), Exit. Closing the window hides it to the tray; if Slint reports
  that it could not create the icon, closing minimizes instead and the
  window explains why. Nothing else checks that the icon exists. There is
  no balloon notification: when the broker connection is lost while the
  window is hidden, the tooltip and the menu's status line show it.
  `--tray` starts hidden.
- **Single instance** (`shell.rs`): a per-user named mutex
  (`Local\LogiControl.UI.<SID>[.<instance>]`); a second launch signals the
  first to show its window and exits.
- **Preferences and window placement** (`prefs_store.rs`, `placement.rs`):
  `ui.v1.json` in `%LOCALAPPDATA%\LogiControl`; the saved placement is
  clamped to the current monitors' work areas.
- **Window events** (`window.rs`): activation, move and minimize are
  observed through Slint's winit accessor; deactivation stops a held force
  test.
- **Files and shell** (`files.rs`, `shell.rs`): the standard open and save
  dialogs, bounded import reads (4 MiB), executable version resources and
  icons (extracted off the UI thread), clipboard, links, high-contrast
  detection.
- **Launch at sign-in** (`signin.rs`): the value `LogiControl` under
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, holding the panel's
  own path with `--tray`.
- **Soft stop switch.** Settings → "Enable experimental soft stop" is a
  preference; it adds `--enable-soft-stop` the next time the panel launches
  the broker, and offers to restart a broker the panel started. A broker
  started by someone else keeps its own options.
- **Provider setup** (`setup.rs`): see the next section.

`--mock` replaces the broker with `fake::FakeBroker` and the host with
`mock::MockHost`; it touches no broker, registry or file. The command line is
clap's (`cli.rs`): `--version`, `--help` and usage errors are answered
before anything else (no window, no single-instance check), with exit code 0
for help and version and 2 for a usage error.

The control panel's integration tests are two binaries: `tests/it/` (the
reducer, scenarios, force test, provider flow, the worker and pipe paths
against a scripted server, and the reducer against the real in-process
broker from `logicontrol_service::testing`) and `tests/headless/` (the
window on Slint's headless testing backend with mock time, running the
real state machine against `FakeBroker` scenarios).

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

`logicontrol-setup plan` prints every key and value. The command line is
clap's: `logicontrol-setup --help` lists the commands (`install`, `repair`,
`uninstall`, `status`, `plan`; `register` and `unregister` are aliases) and
`logicontrol-setup <command> --help` their options.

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

The control panel shows the provider's state on a card (on Overview, at the
top while the provider is not installed, and in Settings). It reads the
status in process with `logicontrol_setup::system_status`, which only reads
the registry and the state directory. For Install, Repair, Replace (install
with `--replace-existing-provider`) and Uninstall it asks for confirmation,
then starts `LogiControl.Setup.exe` (or cargo's `logicontrol-setup.exe`)
from its own folder through `ShellExecuteExW` with the `runas` verb, so
Windows shows its consent prompt. It passes `--quiet` and `--result-file`
with a new `%TEMP%\logicontrol-setup-<uuid>.json`, waits up to five
minutes, reads the result document and deletes it. A declined prompt is
reported as "nothing was changed". Tests drive this procedure with a fake
runner (the unit tests in `crates/logicontrol-ui/src/host/setup.rs`) and
the reducer's side of it in `crates/logicontrol-ui/tests/it/provider_flow.rs`;
nothing is run elevated by a test.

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
| Normal shutdown | Ordered shutdown: StopAll and drain, detach (runtime StopAll barrier, then the pump's final StopAll), close | `logicontrol-service` `normal_shutdown_writes_stop_all_last_and_closes_the_transport`, `shutdown_while_idle_still_ends_with_stop_all`; `logicontrol-devices` `shutdown_from_attached_writes_stop_all_last_and_closes_everything`; e2e `broker_shutdown_and_restart_under_a_playing_game` |
| Control `Shutdown` | StopAll barrier drained, reply, then the ordered shutdown | `control_shutdown_drains_and_stops_the_host`; broker `serve_and_every_client_command` |
| Console close, Ctrl+C, Ctrl+Break, logoff, system shutdown | Console handler and hidden session window signal the main thread, which runs the ordered shutdown (terminating events wait up to 4.5 s) | broker `ctrl_break_shuts_down_cleanly`, `window_close_shuts_down_cleanly`; unit tests `terminating_events_wait_for_the_shutdown_to_finish`, `window_messages_map_to_triggers` |
| IPC loss, client crash | The connection ends; a guard closes the session on the runtime thread, which resets its effects and publishes StopAll if it owned the wheel | `provider_disconnect_mid_effect_stops_the_wheel`; engine `close_session_resets_effects_and_requests_barrier_only_for_the_owner`; e2e `game_process_crash_without_goodbye_stops_the_wheel` (a separate game process killed with `TerminateProcess`), `game_releases_the_driver_mid_effect`, `directinput_unbinding_mid_effect_stops_the_wheel` |
| Client hang (the DLL's heartbeat stops) | The 350 ms owner lease expires: reset, StopAll, release | `provider_hang_expires_the_lease`; engine `lease_expiry_resets_owner_requests_barrier_and_releases_ownership`; e2e `hung_game_loses_its_lease`, `dll_heartbeat_holds_the_lease_in_real_time` |
| Invalid input | Rejected before the engine; never changes output; three protocol errors close the connection (and so end the session) | `invalid_input_never_changes_output_and_three_violations_close`, `oversize_frame_is_refused_without_reading_it`; `logicontrol-ffb` `tests/it/marshaller.rs`; e2e `invalid_input_is_refused_and_never_changes_output` |
| Device removal | Effects reset, StopAll attempted, transport closed; the wheel is attached again when it returns | `device_removal_resets_effects_and_reattach_works`; devices `removal_while_attached_resets_effects_and_recovery_reattaches`; e2e `wheel_unplugged_and_replugged_while_playing` |
| Output fault (write error, timeout, full queue) | The pump stops, attempts one StopAll, drops the transport and reports the fault; the device layer faults and rescans | `output_write_fault_resets_and_recovers_on_rescan`; runtime `hid_write_failure_attempts_stop_all_closes_transport_and_signals_fault`, `write_timeout_faults_the_pump`, `full_queue_faults_safe_instead_of_dropping_a_barrier`; e2e `output_write_fault_mid_effect_recovers_on_rescan` |
| Internal failure, panic | A panic on the runtime thread takes the fail-safe StopAll path and faults the runtime (new provider sessions refused, control still works); a pump thread panic is an output fault; a panic in `serve` still runs the ordered shutdown and exits with code 1 | `runtime_fault_stops_output_refuses_sessions_and_keeps_control`; runtime `mixer_panic_takes_the_fault_path`, `pump_thread_panic_reaches_the_runtime_as_an_output_fault`, `writer_thread_panic_faults_safe`; broker `a_panic_runs_the_ordered_shutdown_and_exits_1` |
| Dropping the output | Dropping a pump writes a final StopAll; a stuck write is canceled after a grace period | runtime `drop_writes_a_final_stop_all_and_closes_the_transport`, `drop_cancels_a_stuck_write_after_the_grace_period`, `dropping_the_last_handle_shuts_down_with_stop_all` |
| Emergency Stop | A latch: output held at zero, every effect stopped, idle autocenter off, provider Hello and StartEffect refused until a confirmed reset | `emergency_stop_latches_until_confirmed_reset`; runtime `emergency_stop_disables_idle_autocenter_until_manual_reset`; devices `reattach_while_emergency_stop_is_latched_never_enables_idle_autocenter`; e2e `emergency_stop_from_the_control_client` |
| Force test end | Stop request, lease expiry (350 ms), the owning connection closing, a provider connecting, removal, Emergency Stop, shutdown; each ends with StopAll | `force_test_start_renew_and_stop`, `force_test_lease_expires_on_the_clock`, `force_test_ends_when_its_connection_closes`, `force_test_ends_when_a_provider_connects`, `force_test_ends_on_wheel_removal`, `force_test_ends_on_emergency_stop`; engine `force_test_ends_with_barrier_on_every_end_condition`; e2e `running_force_test_ends_when_a_game_connects` |

Test names without a crate are in `crates/logicontrol-service/tests/it`
(`stop_all.rs`, `control.rs`, `soft_stop.rs`). Broker tests are in
`crates/logicontrol-broker/tests/process.rs`; they start the real executable
with `--fake-hid` on a unique instance. End-to-end ("e2e") tests are in
`crates/logicontrol-e2e/tests` (described below).

## End-to-end tests

`logicontrol-e2e` holds 46 tests that run the whole chain except DirectInput
and the wheel: the real provider DLL, loaded with `LoadLibraryW` and driven
through its COM vtables the way DirectInput drives it, against the real
broker service hosted in-process on fake HID (`logicontrol_service::testing`,
the same test broker the service's own tests use). One of them,
`crash_child_entry`, is the game-process half of the crash test and does
nothing in a normal run. Expected HID bytes are
computed from the protocol encoder, the effect engine and the legacy golden
vectors, and compared with the fake transport's ordered output log. The
suite runs on x64 and x86 (`tools/build/check.ps1` includes the crate in its
x86 set, so the 32-bit DLL is exercised too).

| File (under `tests/`) | Covers |
|---|---|
| `it/happy_path.rs` | Each wheel model native and arriving in compatibility mode; an unknown `C294` revision stays read-only and the game is refused |
| `it/effects.rs` | Every effect type, envelopes, start delay, durations and iterations, pause/continue, actuators, StopAll and Reset, solo start |
| `it/sessions.rs` | Two games and ownership, profiles by executable, Driving Force Pro ranges, the force test against games |
| `it/safety.rs` | The StopAll paths in the table above, broker restart, stale effect handles |
| `it/soft_stop.rs` | Soft stop on and off |
| `lifecycle.rs` | Twenty full cycles without leaking threads or handles; the DLL stays unloadable |
| `loader.rs` | The COM ABI smoke test: the export table, 100 load/unload cycles with no broker and 50 against a scripted provider-pipe broker, no heartbeat thread left behind |

The files under `tests/it/` form one test binary; `lifecycle.rs` and
`loader.rs` are binaries of their own because they count the process's
threads and handles, which sibling tests would disturb. Each test takes one
process-wide lock (the DLL reads `LOGICONTROL_IPC_INSTANCE` from the shared
environment), uses its own unique instance, broker, fake HID and temporary
data directory, and refuses to run unless `LOGICONTROL_FORBID_HID=1` is set.
Nothing touches the registry, real DirectInput or a device.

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
  15359 (constants in `logicontrol-engine` `range_lock.rs`).
- Staleness: an engaged lock releases when no sample has arrived for more
  than 100 ms (`Coordinator::RANGE_LOCK_STALE_AFTER`). A wheel held still may
  send no reports, so while the input handle is healthy the feed re-publishes
  the last position after every 25 ms read timeout. A read error, detach,
  selection change or stop clears the mailbox and stops publishing; a reader
  that hangs publishes nothing, so the lock goes stale and releases.
- It also releases on Emergency Stop, StopAll and device removal, and
  produces no force with actuators off.
- Sign: the boundary force always pushes back towards centre. At the low
  raw end (wheel turned fully left) it is `+boundary_force`, at the high end
  `-boundary_force` (see the sign convention under "Encode and write"). The
  .NET code had the opposite sign, which matched its reversed encoding.
- It is off by default because its sign, thresholds and feel can only be
  confirmed on a physical wheel. It is listed in the deferred
  hardware-validation list.
