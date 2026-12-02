# LogiControl contributor instructions

## Project purpose

LogiControl is a Windows-only, user-mode replacement for the legacy Logitech
Gaming Software / WingMan force-feedback stack for classic Logitech wheels.
It uses Microsoft's inbox HID stack for input and device access.

These constraints are absolute:

- Do not add, port, install, or require a custom kernel driver.
- Do not require disabling Memory Integrity/HVCI, Secure Boot, or another
  Windows security feature.
- Do not introduce a virtual controller unless the project scope is explicitly
  changed in a reviewed design document.
- Keep Logitech-specific control and force-feedback behavior in userspace.

## Architecture

The repository is a Rust Cargo workspace. There is no .NET or C++ code.

```text
Game
  -> DirectInput
  -> logicontrol-ffb (x86/x64 COM DLL inside the game)
  -> IPC v2 provider pipe
  -> logicontrol-broker (per-user process)
       = logicontrol-service + runtime (500 Hz) + engine + devices + store
  -> logicontrol-protocol encoders
  -> logicontrol-hid / Microsoft hidclass.sys
  -> physical wheel

logicontrol-ui -> logicontrol-client -> IPC v2 control pipe -> broker
```

IPC v2 has two pipes per user, one per role: the provider pipe (binary
payloads, used by the DLL) and the control pipe (JSON payloads, used by the UI
and the broker's command-line client). `docs/ipc-v2.md` is normative.

The provider DLL contains only COM/DirectInput ABI translation,
validation/deep serialization, and IPC. The broker owns effect state, mixing,
time, profiles, safety policy, device lifecycle, and HID output. The UI never
opens a HID device. `docs/architecture.md` describes the threads, lifecycles
and every StopAll path.

## Device identity and mode switching

- A USB PID describes the wheel's current presentation mode, not necessarily
  its physical model.
- Never identify `VID_046D&PID_C294` as a particular wheel without checking the
  `HIDD_ATTRIBUTES.VersionNumber`/USB `bcdDevice` matcher.
- Unknown C294 revisions are read-only: log them and send no mode command.
- Mode switches use `HidD_SetOutputReport` with the exact report length from
  `HIDP_CAPS.OutputReportByteLength`. Do not silently replace this with
  `WriteFile`.
- Treat detach/re-enumeration as an asynchronous state transition. Close stale
  handles and correlate the resulting native device by connection evidence.

## Physical safety

- Automated tests must never generate physical force.
- Hardware tests must be explicitly selected, interactive, and low-force by
  default. They must identify the target device before enabling output.
- Every HID-output owner must have `StopAll` paths for normal shutdown, IPC
  loss, client crash, invalid input, device removal, and internal failure.
- Clamp all game-controlled magnitudes, coefficients, gains, ranges, durations,
  sample counts, and payload lengths at the trust boundary.
- Do not weaken named-pipe ACLs or allow remote clients.

`docs/safety-testing.md` explains how these rules are enforced.

## Current hardware availability

Until the project maintainer explicitly says otherwise, no physical wheel is
available for further development or validation.

- Continue implementation against unit tests, fake HID/IPC transports, golden
  Logitech report vectors, and the recorded DFGT traces in
  `docs/hardware-matrix.md`.
- Preserve the behavior of the verified DFGT vertical slice while refactoring;
  encode captured behavior as regression tests before replacing it.
- Do not attempt to enumerate, open, switch, or generate force on physical
  hardware, and do not wait for a wheel to be connected.
- Clearly label new or changed hardware behavior as automated-test-only and add
  it to the deferred hardware-validation list. Do not promote it to physically
  verified until the maintainer supplies a new run.
- Lack of hardware is not a blocker for architecture work that can be validated
  deterministically. Small hardware-specific corrections may be made in a
  later validation pass when the wheel becomes available again.

The Rust stack has run on the maintainer's physical wheel once (2026-11-29,
informally: it works end to end; the force direction was found reversed and
has since been corrected in code). It has not been through a recorded
validation run, so nothing is promoted to physically verified. The recorded
DFGT evidence was produced by the earlier .NET/C++ implementation.

## Repository boundaries

| Crate | Role |
|---|---|
| `logicontrol-common` | `Micros` and its clocks (`Clock`, `ManualClock`, `MonotonicClock`), `CancelToken`, `Worker` (background thread with bounded stop), `lock`/`ignore_poison`, `panic_text`, IDs (`SessionId`, `DeviceId`, `ConfigurationId`), `DiagnosticSink`; no files, devices or handles |
| `logicontrol-protocol` | Wheel catalog, report encoders, effect model and validator, effect codec, IPC v2 frames and messages, control records and the typed control requests (feature `control`), lifecycle reasons, provider registry data; deterministic, no I/O |
| `logicontrol-hid` | HID traits, Win32 backend (feature `win32`), fakes (feature `testing`), calibration tracker, input parsing |
| `logicontrol-engine` | Effect engine and session coordinator; pure, time passed in |
| `logicontrol-runtime` | 500 Hz tick core and its thread, HID output pump, steering mailbox, telemetry; `RecordingSink` and `ManualTimer` (feature `testing`) |
| `logicontrol-devices` | Device lifecycle state machine and its threaded driver; `InlineDriver` (feature `testing`) |
| `logicontrol-store` | Profile store (`profiles.v2.json`), diagnostic ring buffer and `broker.log` |
| `logicontrol-ipc` | Named-pipe framing, secure listener, blocking client; scripted servers and `unique_instance` (feature `testing`) |
| `logicontrol-client` | `ControlApi` and its control-pipe implementation |
| `logicontrol-service` | Request dispatch, control service, input monitor, soft-stop feed, `host` wiring; the in-process test broker (feature `testing`) |
| `logicontrol-broker` | Broker executable and command-line client |
| `logicontrol-ffb` | DirectInput effect-driver COM DLL (`cdylib`, x86 and x64) |
| `logicontrol-ui` | Slint control panel (generated Slint code in `logicontrol_ui::ui`); a broker client that never writes HID; the reducer `Harness` (feature `testing`) |
| `logicontrol-setup` | Provider registration tool and library |
| `logicontrol-e2e` | End-to-end tests: the real provider DLL driven through COM against the real service on fake HID |

Other folders: `fixtures/legacy` holds data captured from the .NET/C++
implementation; `tools/build`, `tools/release` hold the check and packaging
scripts; `docs/hardware-captures` holds raw logs of the recorded DFGT run.

Dependency rules:

- Only `logicontrol-broker` may enable `logicontrol-hid/win32`.
  `tools/build/check.ps1` fails the build if any other manifest does, and if
  any test, example or benchmark names the Win32 backend.
- The provider DLL depends only on `logicontrol-common`,
  `logicontrol-protocol` (default features: no serde, no `control`),
  `logicontrol-ipc`, `windows`, `windows-core`, `thiserror`, `num_enum` and
  `bitflags`. `tools/build/check.ps1` fails the build if serde, serde_json or
  time enters the DLL's dependency closure. These three workspace crates,
  `logicontrol-ffb` itself and `logicontrol-e2e` (which loads the 32-bit
  DLL) must build and pass their tests on `i686-pc-windows-msvc` as well
  (the x86 set in `tools/build/check.ps1`).
- Keep cores pure. Logic that depends on time or I/O is a state machine that
  takes `now: Micros` and events and returns actions (`RuntimeCore::step`,
  `DeviceMachine::handle`, the `Coordinator` methods). A thin driver owns the
  thread, the clock and the handles.
- Use consumer-defined traits. A crate that needs something from a crate it
  does not depend on declares a small trait (`devices` declares `OutputLink`
  and `WheelConfigResolver`; `engine` declares `SettingsPolicy`).
  `logicontrol-service` implements them and wires everything together.
- `logicontrol-ui` and `logicontrol-setup` do not depend on `logicontrol-hid`,
  not even as a dev-dependency (the ui's tests reach fake HID only through
  `logicontrol_service::testing`).

Keep protocol code deterministic and testable with fake time and fake
transports. Keep Windows handles behind RAII owners. Avoid placing
device/model branches in the DirectInput DLL; model differences live in the
catalog's strategies.

## How we write Rust here

- Write idiomatic Rust. Model state with enums and ownership and make invalid
  states unrepresentable. Do not transliterate C# or C++.
- Use std and ecosystem facilities instead of hand-rolling them: COM objects
  use the `windows` crate's `#[implement]` macro, formats use serde, Win32
  calls use the `windows` crate's bindings. Ask before replacing a standard
  facility with bespoke code.
- No async runtime anywhere: threads and channels only. `deny.toml` bans
  `tokio`, `async-std` and `smol`.
- Errors are `thiserror` enums, enum/integer conversions use `num_enum` and
  flag words `bitflags`, in every crate including the provider DLL.
- Use the shared primitives in `logicontrol-common` instead of writing your
  own: `Worker` for a background thread with a bounded stop, `lock` /
  `ignore_poison` for std locks, `MonotonicClock` / `ManualClock` for time,
  and the non-zero IDs. A control-pipe operation is added once, as a typed
  request in `logicontrol_protocol::control`.
- Bound everything at trust boundaries. Every length, count, duration and
  magnitude that crosses one is checked against a named constant.
- `unsafe` only where Win32 or COM requires it, and every block carries a
  `// SAFETY:` comment. No `unwrap`/`expect` on values derived from input,
  I/O or other processes. No `todo!()` or `unimplemented!()`.
- No panics across FFI. Every COM method and export in `logicontrol-ffb`
  catches unwinding and returns an HRESULT.
- Tests are deterministic: they run on fake time and do not depend on test
  order, wall-clock time, the network or machine state. A test that sleeps on
  real time is a last resort and uses loose bounds. A flaky test is a bug.
- Every HID-output owner has a test for each of its StopAll paths.
- Test-only helpers that other crates use sit behind the crate's `testing`
  cargo feature, which no production crate enables.
- Each crate has one integration-test binary: `tests/it/main.rs` declares
  `mod common;` and one module per test file. A file stays a binary of its
  own only when it needs its own process (a `#[global_allocator]`, counts of
  the process's threads, handles or COM objects); its `main.rs` says why.
  `logicontrol-ui` has two: `tests/it` (no Slint backend) and `tests/headless`
  (Slint's testing backend).
- `fixtures/legacy/` is the reference for the report encoders and the engine
  arithmetic. HID report bytes and numeric results that reach the wheel keep
  the legacy behavior unless that behavior is the bug; when a fix changes a
  fixture comparison, keep the comparison and record the deviation in the
  test.
- There is no compatibility with data written by the .NET broker.
- Public items have doc comments that state units and invariants.

## Build and verification

The toolchain comes from `rust-toolchain.toml` (stable, with both Windows
targets). Building needs Visual Studio Build Tools with the C++ workload.

```powershell
.\tools\build\check.ps1            # fmt, hardware and DLL-dependency guards, clippy -D warnings and tests (x64 workspace, x86 DLL set)
.\tools\build\check.ps1 -SkipX86   # x64 half only
.\tools\build\check.ps1 -Package logicontrol-engine -SkipX86   # one crate
```

The crates linked into the provider DLL (`logicontrol-common`,
`logicontrol-protocol`, `logicontrol-ipc`, `logicontrol-ffb`) and
`logicontrol-e2e` must also pass on x86; for them, run `-Package` without
`-SkipX86`.

The script sets `LOGICONTROL_FORBID_HID=1`. Set it yourself for every other
cargo command:

```powershell
$env:LOGICONTROL_FORBID_HID = '1'
```

- Never run the broker's `serve` without `--fake-hid`, and give it a unique
  `--instance` and a temporary `--data-dir`.
- Never use the production pipe names in tests; use a unique
  `LOGICONTROL_IPC_INSTANCE`.
- Never run `logicontrol-setup install`, `repair` or `uninstall` (or their
  aliases `register` and `unregister`) from tests or automation. Setup tests
  use the in-memory registry. `status` and `plan` are read-only.
- Never write under the real `%LOCALAPPDATA%\LogiControl`.

Do not mark hardware behavior as supported based only on unit tests or another
project's README. Record physical results in `docs/hardware-matrix.md`.

## Licensing and provenance

The project is licensed GPL-3.0-or-later. Add SPDX identifiers to new source
files (`// SPDX-License-Identifier: GPL-3.0-or-later`; `#` in TOML and
PowerShell).

- Preserve MIT notices for directly reused DFGT Control, OpenG27,
  WheelEmulator, or other permissively licensed code.
- `new-lg4ff/hid-lg4ff.c` is GPL-2.0-or-later. Prefer an independently expressed
  implementation from protocol behavior and retain attribution when code is
  derivative.
- Treat `lg4ff_userspace` as conceptual reference only unless its project-wide
  license grant is clarified. Do not copy it into this tree.
- Update `THIRD_PARTY_NOTICES.md` and `docs/protocol-sources.md` in the same
  change that introduces borrowed code or protocol behavior.
- A new crate dependency must have a license allowed by `deny.toml` and
  `about.toml`; check GPLv3 compatibility before adding a license to both.

## Change expectations

- Add or update golden report vectors for every protocol encoder change.
- Add state-machine tests for arrival, duplicate notifications, timeout,
  removal, and recovery.
- Keep IPC explicitly versioned and bounded; never transmit native pointer
  layouts such as `DIEFFECT` directly.
- Installation changes must be backup-first and uninstall only manifest-owned
  files and registry entries.
- Update `docs/implementation-plan.md` when a phase boundary or major
  architectural decision changes.
