# Physical hardware safety

A force-feedback wheel is a motor that can turn a rim against a person's
hands. This document states the rules that keep tests and development from
producing unexpected force, and how they are enforced. The rules themselves
are in `AGENTS.md`; this document explains the practice.

## Rule: automated tests never generate physical force

Builds, tests and CI may use fake HID transports, recorded input, golden
report vectors, fake clocks and fake IPC. They must not enumerate a real
device, open one, or send it a report. Several independent mechanisms make
this hold.

### The hardware guard

`LOGICONTROL_FORBID_HID` is checked by every entry point of the real HID
backend that would enumerate, open or subscribe to a device
(`logicontrol_hid::guard::check_hardware_access`). When it is set, the call
returns `HidError::Forbidden` before any device API is touched.

- An unset variable, an empty value and `0` allow access. Every other value,
  including `1`, `true` and typos, forbids it.
- `tools/build/check.ps1`, both CI workflows and the release packaging set
  `LOGICONTROL_FORBID_HID=1`. Set it yourself for every other cargo command.
- With the guard set, `LogiControl.Broker.exe serve` without `--fake-hid`
  refuses to start (exit code 6) instead of running a broker that can never
  see a wheel. `list` refuses the same way, with the same exit code.

### Feature gating of the Win32 HID backend

The real backend (`logicontrol-hid` module `win32`) is compiled only with
the crate feature `win32`, and only `logicontrol-broker` enables it. No test
executes it against a device; it is verified by compilation, clippy and
review only.

`tools/build/check.ps1` runs a "hardware access guard" step before clippy and
the tests. It fails when:

- any `Cargo.toml` other than those of `logicontrol-broker` and
  `logicontrol-hid` enables `logicontrol-hid/win32`, or
- any file under a `tests`, `examples` or `benches` folder (outside the HID
  crate's own backend) mentions `logicontrol_hid::win32` or `hid::win32::`.

### Fakes and instance names

- `logicontrol-hid` feature `testing` provides scripted fakes for every HID
  trait (enumerator, notifications, transports with one ordered output log,
  calibration, input). The broker's `--fake-hid` mode uses
  `FakeHid::synthetic_wheel`, a simulated Driving Force GT.
- `logicontrol-ipc` feature `testing` provides scripted pipe servers and
  `unique_instance()`. Tests never use the production pipe names: they pass
  a unique `--instance` to the broker or set `LOGICONTROL_IPC_INSTANCE` for
  clients and the provider DLL.
- `logicontrol-service` feature `testing` provides the in-process test
  broker (`logicontrol_service::testing`): the real service on the HID fakes,
  a unique instance, a temporary data directory and, by default, manual
  time. The service's own tests and the end-to-end suite both use it; no
  production crate enables the feature.
- Tests use temporary data directories, never the real
  `%LOCALAPPDATA%\LogiControl`.
- The broker process tests (`crates/logicontrol-broker/tests/process.rs`)
  start the real executable, always with `--fake-hid`, a unique instance and
  a temporary data directory.
- The end-to-end suite (`crates/logicontrol-e2e`) loads the real provider
  DLL and drives it through COM against that test broker on fake HID (the
  DLL loader smoke test, `tests/loader.rs`, uses a scripted provider-pipe
  server instead). Every test takes a process-wide lock, uses its own unique instance
  and temporary data directory, and refuses to run unless
  `LOGICONTROL_FORBID_HID=1` is set. It never touches the registry or real
  DirectInput.
- The control panel's tests use the in-memory fake broker, or host the real
  service in-process on fake HID with a unique instance and a temporary
  data directory (`crates/logicontrol-ui/tests/it/real_broker.rs`, on the
  shared `logicontrol_service::testing` broker). Its host
  pieces (broker process, setup runner, sign-in `Run` value, preferences)
  sit behind seams that tests replace with fakes and temp directories.
  `--mock` touches nothing real.
- `bench-runtime` uses the real runtime with a discarding output sink and
  never enumerates HID.

The control panel without `--mock` is the real application: it launches a
broker (with real HID unless `--fake-hid` is given) and uses the real
`%LOCALAPPDATA%\LogiControl`. Do not run it that way from tests or
automation.

### The setup tool's in-memory registry

Every registry operation of `logicontrol-setup` goes through its `Registry`
trait. The tests use `registry::memory::MemoryRegistry`. CI never runs
`install`, `repair` or `uninstall`. Only `status` and `plan`, which are
read-only, may be run against the real registry. The control panel's
provider flow is tested with a fake elevated runner
(`crates/logicontrol-ui/src/host/setup.rs` and
`crates/logicontrol-ui/tests/it/provider_flow.rs`); no test starts the setup
tool elevated.

### What a green run proves

A passing check proves the behavior against fakes. It says nothing about a
physical wheel. New or changed hardware behavior is automated-test-only and
goes into the deferred list in [the hardware matrix](hardware-matrix.md).

## Force test rules

The control panel's force test (and the control request `SetForceTest`
behind it) is the only way to produce force without a game. The broker, not
the client, enforces its limits:

- It needs a selected, ready, uniquely identified wheel, no provider session
  and no latched Emergency Stop. The request must repeat the wheel's model,
  vendor ID, product ID and revision as shown to the user; a mismatch is
  refused (`ForceTestIdentityMismatch`).
- The magnitude is fixed at 3000 of 10000 (30 %), ramped from zero over
  150 ms. These are broker constants; the request cannot change them.
- It is hold-to-run. The client renews it every 100 ms and the broker stops
  it when it is not renewed for more than 350 ms, so a stalled client cannot
  hold force.
- It ends with a StopAll on a stop request, lease expiry, the owning
  connection closing, a provider connecting, wheel removal, Emergency Stop
  and broker shutdown.

The UI also stops the test itself on release, direction change, navigation,
window deactivation, hide, close, exit, wheel change, Emergency Stop,
disconnect, any error reply, a provider session appearing, and unanswered
renewals (tests in `crates/logicontrol-ui/tests/it/force_test.rs`; window
deactivation through the real window hook in `tests/headless/ui_host.rs`). Those are
conveniences; the broker's lease is the authoritative stop.

## Emergency Stop latch

Emergency Stop is a latch, not a momentary StopAll:

- On `EmergencyStop` the broker holds output at zero, stops every provider
  effect, ends the force test and turns idle autocenter off.
- While latched it refuses provider Hello and StartEffect and the force
  test. A provider cannot latch or clear it.
- Reconnecting does not clear it. Only `ResetEmergencyStop` with explicit
  confirmation does (`reset-emergency-stop --confirm` on the command line; a
  confirmation dialog in the UI). A deliberate broker restart also starts
  unlatched.
- In the control panel, the **Emergency stop** button is in the header of
  every page and in the notification-area menu. It goes through the
  separate safety worker and its own connection, and pre-empts queued
  force-test requests.

## Manual hardware runs

Hardware runs are manual, interactive and deliberate. They are never part of
CI. Follow [the hardware-validation runbook](hardware-validation-runbook.md)
step by step; the rules below apply to every run.

Preconditions:

- The maintainer has said a wheel is available, and runs the session
  personally.
- The wheel is clamped to a desk, the rim is free to turn through its whole
  range, and nothing (cables, hands, cups) is in its path.
- The wheel's power supply is within reach so it can be unplugged at once.
- A second terminal is open with `LogiControl.Broker.exe emergency-stop`
  typed and ready.
- Only the wheel under test is connected, unless the step tests selection.

Low force first:

- Use the force test (30 %, hold-to-run) before any game.
- In a game, start with the game's force-feedback strength low, and the
  broker's master gain low (`settings --master`).
- Keep soft stop off unless the step tests it.

Identify the target device before enabling output:

- Run the read-only `list` first and confirm vendor ID `046D`, product ID,
  revision and model. A `C294` device whose revision LogiControl does not
  recognize must not be written to; the broker leaves it alone, and the run
  stops there.
- Start the broker and check `devices`: the wheel under test must be the
  selected one and the only one marked ready.

Record every result, pass or fail, in [the hardware matrix](hardware-matrix.md)
with the Windows build, Memory Integrity state, driver binding, revision,
report sizes, LogiControl commit and whether it repeated after a cold
reconnect. A result counts only for the exact hardware and software it was
recorded with.
