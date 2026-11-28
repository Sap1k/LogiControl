# Rust rewrite: working agreement

This file governs the rewrite of LogiControl from .NET/C++ to Rust on the
`rewrite/rust` branch. It is temporary: when the legacy tree is deleted its
lasting content moves into `AGENTS.md` and `docs/architecture.md`.

`AGENTS.md` still applies in full. In particular: no kernel driver, no virtual
controller, no weakened pipe ACLs, mode switching only through
`HidD_SetOutputReport`, unknown `C294` revisions are read-only, and **no
physical hardware is available**. Nothing done under this document may
enumerate, open, switch or drive a real wheel.

## Decisions

| Topic | Decision |
|---|---|
| Scope | Everything becomes Rust: protocol, HID, broker, client, UI, and the x86/x64 DirectInput COM provider |
| UI | Slint with the Fluent style: follows system light/dark, navigation rail, card sections |
| IPC | Protocol v2, a clean break from v1.3. Normative text: `docs/ipc-v2.md` |
| Async | None. Threads and channels only; no tokio or other async runtime anywhere |
| Win32 | The `windows` crate. No hand-declared prototypes where `windows` has the binding |
| Legacy tree | `src/`, `native/`, `tests/` stay as the reference until parity, then they are deleted |
| UI scope | Feature parity plus the usability fixes listed below. Not in scope: live-preview tuning, push updates, new live force meters, translations (but every user-visible string goes through one place so translation can be added later) |

## Architecture

```text
Game -> DirectInput -> logicontrol-ffb (cdylib, x86 + x64)
     -> IPC v2 provider pipe -> logicontrol-broker (per-user process)
        = service + runtime (500 Hz) + engine + devices + store
     -> logicontrol-protocol encoders -> logicontrol-hid -> hidclass.sys -> wheel

logicontrol-ui (Slint) -> logicontrol-client -> IPC v2 control pipe -> broker
```

The UI never opens a HID device. The provider DLL contains only COM/DirectInput
ABI translation, validation, deep serialisation and IPC. The broker owns effect
state, mixing, time, profiles, safety policy, device lifecycle and HID output.

| Crate | Role | Ported from |
|---|---|---|
| `logicontrol-common` | `Micros`, `Clock`, `CancelToken`, IDs, `DiagnosticSink` | new |
| `logicontrol-protocol` | Wheel catalog, report encoders, effect models and validator, effect codec, IPC v2 frames and messages, control records (feature `control`), provider registration table | `src/LogiControl.Protocol` |
| `logicontrol-hid` | HID traits, Win32 implementation (feature `win32`), fakes (feature `testing`), calibration tracker | `src/LogiControl.Hid` |
| `logicontrol-engine` | Effect engine and session coordinator; pure, time passed in | `EffectEngine.cs`, `BrokerSessionCoordinator.cs` |
| `logicontrol-runtime` | 500 Hz tick core and thread driver, command marshalling, HID output pump, telemetry | `EffectRuntime.cs`, `ForceFeedbackOutput.cs`, `RuntimeTelemetry.cs`, `IMonotonicClock.cs` |
| `logicontrol-devices` | Device lifecycle state machine and driver | `BrokerDeviceManager.cs` |
| `logicontrol-store` | Profile store, diagnostic buffer and log | `BrokerProfileStore.cs`, `DiagnosticBuffer.cs` |
| `logicontrol-ipc` | Named-pipe framing, secure listener, blocking client | `IpcFrameStream.cs`, `SemanticClient.cpp`, `SemanticPipeServer.cs`, `ClientProcessIdentity.cs` |
| `logicontrol-client` | `ControlApi` and its pipe implementation | `BrokerControlClient.cs` |
| `logicontrol-service` | Request dispatch, control service, input monitor, `host` wiring | `BrokerRequestDispatcher.cs`, `BrokerControlService.cs`, `BrokerInputMonitor.cs`, `Program.cs` |
| `logicontrol-broker` | Broker executable and CLI | `Program.cs`, `BrokerCliCommand.cs`, `RuntimeProfile*.cs` |
| `logicontrol-ffb` | DirectInput effect-driver COM DLL | `native/LogiControl.Ffb`, `native/LogiControl.SemanticIpc` |
| `logicontrol-ui` | Control panel | `src/LogiControl.UI` |
| `logicontrol-setup` | Provider registration tool | `tools/install/*.ps1` |
| `logicontrol-e2e` | End-to-end tests with fake HID | `tests/LogiControl.IntegrationTests` |

Design rules that every crate follows:

- **Pure cores, thin drivers.** Logic that depends on time or I/O is written as
  a state machine that takes `now: Micros` and events and returns actions
  (`RuntimeCore::step`, `DeviceMachine::handle`, `Coordinator` methods). A thin
  driver owns the thread, the clock and the handles. Tests drive the core
  directly on fake time. Tests that sleep on real time are a last resort and
  must use loose bounds.
- **Consumer-defined traits.** A crate that needs something from a crate it
  does not depend on declares a small trait for it (for example `devices`
  declares the resolver it needs from the store). `service` implements those
  traits and wires everything together.
- **Bounded everything.** Every length, count, duration and magnitude that
  crosses a trust boundary is checked against a named constant.
- **Every HID-output owner has StopAll paths** for normal shutdown, IPC loss,
  client crash, invalid input, device removal and internal failure (including
  a panic), each with a test.
- **No panics across FFI.** Every COM method and exported function in
  `logicontrol-ffb` catches unwinding and returns an HRESULT.

## Frozen contracts

These were written before parallel work started. Extend them freely; do not
change or remove what is there without the workspace owner agreeing, because
other work packages are being built against them at the same time.

- `crates/logicontrol-common/src/lib.rs`
- `crates/logicontrol-protocol/src/{model,validate,ipc,control}.rs`
- `crates/logicontrol-hid/src/api.rs`
- `crates/logicontrol-engine/src/api.rs`
- `crates/logicontrol-client/src/api.rs`
- `docs/ipc-v2.md`

If a contract is wrong or insufficient, say so in your report with the exact
change you need. If you cannot proceed without it, make the smallest additive
change inside your own crate (for example an extension trait) and report it.

## Rules for a work package

1. **Ownership.** Edit only the crate directory (or directories) assigned to
   you. Do not edit the workspace `Cargo.toml`, `.cargo/`, `docs/`,
   `AGENTS.md`, `THIRD_PARTY_NOTICES.md`, `tools/`, `fixtures/`, the legacy
   tree, or another crate. Read anything.
2. **Dependencies.** Prefer what `[workspace.dependencies]` already lists; you
   may enable more features of those crates in your own `Cargo.toml`. If you
   need a crate that is not listed, add it to your own `Cargo.toml` with an
   explicit version, justify it in your report, and keep it small. No async
   runtimes. No crates that download prebuilt binaries at build time.
3. **Git.** Work only in the working tree you were started in. Commit your work
   there when you are done (`git add -A` restricted to your crate plus
   `Cargo.lock`, then `git commit`). Never push, rebase, reset, stash, or
   switch branches.
4. **Hardware and system state.** Never enumerate, open or write a physical
   HID device. Never write the real registry. Never write under the real
   `%LOCALAPPDATA%\LogiControl`. Never use the production pipe names in tests:
   use a unique `LOGICONTROL_IPC_INSTANCE`. Tests use fakes, temp directories
   and in-memory registries. Set `LOGICONTROL_FORBID_HID=1` for every cargo
   command you run.
5. **Licensing.** Every new source file starts with
   `// SPDX-License-Identifier: GPL-3.0-or-later` (`#` in TOML and PowerShell).
   Code adapted from DFGT Control (the COM ABI smoke test) keeps
   `SPDX-License-Identifier: MIT` and its "Adapted from DFGT Control" notice.
   Protocol encoders keep the new-lg4ff behavioural-provenance comments from
   the files they are ported from. Do not copy from `lg4ff_userspace`.
6. **Rewrite, do not transliterate.** This is a rewrite, not a 1:1 port. The
   legacy code and `fixtures/legacy/` are the reference for *intended*
   behaviour, not a specification.
   - Write idiomatic Rust: model state with enums and ownership, make invalid
     states unrepresentable, prefer the design that fits the problem over the
     shape of the C# or C++ it replaces.
   - Use what the ecosystem provides instead of hand-rolling it. COM objects
     are implemented with the `windows` crate's `#[implement]` macro and its
     generated `_Impl` traits, not with hand-written vtables. If a standard
     facility seems unsuitable, say why in your report and ask before
     replacing it with bespoke code.
   - Fix bugs you find in the legacy behaviour instead of reproducing them.
     Describe each fix in your report (what legacy did, what the Rust code
     does, why).
   - When a fix makes output differ from a legacy fixture, keep the fixture
     comparison and record the deviation explicitly in the test: which entry
     or step, the legacy value, the new value, and the reason. Never weaken a
     comparison wholesale to make a fix pass.
   - HID report bytes stay as the legacy encoders produce them: that is the
     wheel's protocol, verified on a physical Driving Force GT. A change to
     what is sent to a wheel must be listed for hardware validation.
   - There is no backward compatibility with data written by the .NET broker.
     Profiles, saved wheel identities, export files and log lines use new
     formats that fall naturally out of serde. The legacy `profiles.v1.json`
     is ignored, never read and never modified.
   - Numeric results that reach the wheel (mixing, scaling, rounding) keep the
     legacy arithmetic unless the arithmetic itself is the bug.
7. **Tests.** Port every legacy test named in your brief, plus tests for the
   new behaviour. Tests must be deterministic and must not depend on test
   order, wall-clock time, the network, or machine state.
8. **Quality bar.** `unsafe` only where Win32 or COM requires it, each block
   with a `// SAFETY:` comment. No `unwrap`/`expect` on values derived from
   input, I/O or other processes. No `todo!()` or `unimplemented!()` left
   behind. Public items have doc comments that state units and invariants.

## Definition of done

Run from your working tree with `LOGICONTROL_FORBID_HID=1`:

```powershell
cargo fmt -p <crate> --check
cargo clippy -p <crate> --all-targets --locked -- -D warnings
cargo test -p <crate> --locked
```

Crates linked into the provider DLL (`logicontrol-common`,
`logicontrol-protocol`, `logicontrol-ipc`, `logicontrol-ffb`) must also pass
clippy and tests with `--target i686-pc-windows-msvc`.

If you added a dependency and `--locked` fails, run once without `--locked`,
commit the updated `Cargo.lock`, and say so.

Then report: what you built, which legacy tests you ported (and any you did
not, with the reason), what you changed deliberately, every assumption you
could not verify, dependency requests, and contract changes you need. Report
failures plainly; a partial result that is honestly described is more useful
than a claim of completion.

## Legacy fixtures

`fixtures/legacy/` holds data captured from the .NET/C++ implementation:
golden HID reports, effect-codec vectors, the engine's sine table and scripted
engine/coordinator traces, percent conversions, alias hashes, path
normalisation pairs, a profile store written by the legacy store, control JSON
samples, DirectInput struct layouts for x86 and x64, the registration plan, and
the provider's mapping tables. `fixtures/legacy/README.md` describes each
schema. Tests load them with paths relative to `CARGO_MANIFEST_DIR`
(`../../fixtures/legacy/...`).

## Deliberate behaviour changes

Everything here is automated-test-only and is listed for hardware validation in
`docs/hardware-matrix.md`.

- IPC v2 (see `docs/ipc-v2.md`): two role pipes, explicit DACL, error bodies,
  merged overview, `ValidateProfile`, `ImportProfiles`.
- A provider can no longer latch Emergency Stop or see other sessions.
- The broker refuses to start a second instance.
- The provider DLL remembers a failed connect for 1 s instead of waiting 50 ms
  on every DirectInput call while the broker is absent.
- The profile store is a clean break: a new `profiles.v2.json` with a
  serde-native schema. Nothing is migrated from `profiles.v1.json`, so wheels
  and profiles saved by the .NET broker are not carried over. An unreadable
  v2 file is moved aside as `.corrupt-<timestamp>` and reported instead of
  being overwritten.
- Device-manager timeouts run on the injected clock.
- **Soft stop is wired up, behind a flag that is off by default.** The legacy
  broker computed a boundary force but nothing ever fed it the steering
  position, so the "soft stop" setting had no effect. The Rust broker can
  read the attached wheel's steering axis and feed it to the coordinator's
  range lock, but only when started with `--enable-soft-stop` (or
  `LOGICONTROL_ENABLE_SOFT_STOP=1`). With the flag off, no input handle is
  opened for this purpose and no boundary force is ever produced. A boundary
  force never stays latched on stale data: it releases when samples stop
  arriving, on detach, on Emergency Stop and with actuators off. The sign,
  thresholds and feel can only be confirmed on a physical wheel; until then
  the flag stays off by default.

## UI usability fixes in scope

- Broker errors reach the user as specific inline messages (`ErrorKind` and
  field), not "request failed with InvalidArgument".
- Validation is inline (name length, duplicate executable before saving); save
  confirmation is visible next to the editor, not only in a footer or a modal.
- The mouse wheel does not change a slider while the page scrolls. The Driving
  Force Pro range is a two-option segmented control. Typed range and slider
  agree.
- The steering angle on the Input Test page uses the active range.
- The Wheel page has real empty states; "wheel being edited" is separate from
  "active wheel"; automatic versus manual selection is shown.
- A broker that fails to launch is its own state with path, exit code, error
  and Retry. Exiting the UI can leave an externally started broker running.
- New profiles start from the wheel default and are marked unsaved. Duplicate
  opens the executable picker. Import is previewed, model-checked,
  all-or-nothing and ends with a summary.
- File dialogs, icon extraction and version lookups run off the UI thread.
  Refresh is single-flight. Lists update by key instead of being rebuilt every
  second. Polling pauses while the window is hidden.
- Diagnostics show severity. The two "include private paths" options are
  separate. UI preferences and window placement persist. The system accent
  colour, per-monitor DPI and the correct tray icon size are used.

## Installing the provider from the UI

The control panel must let a non-developer get from "just unzipped" to
"force feedback works" without a terminal. It shows whether the DirectInput
provider is installed (using `logicontrol-setup`'s read-only status), and
offers Install, Repair and Uninstall. Those launch `LogiControl.Setup.exe`
elevated through the normal Windows consent prompt and read its result file.
Messages are plain sentences: what will change, what was done, what was put
back on uninstall. A provider registered by something else is explained and
replaced only after the user confirms; it is backed up and restored on
uninstall. The first-run experience leads with this step when the provider
is not installed.

Packaged file names, all in one folder: `LogiControl.exe` (UI),
`LogiControl.Broker.exe`, `LogiControl.Setup.exe`, `LogiControl.Ffb.x64.dll`,
`LogiControl.Ffb.x86.dll`. Development builds use cargo's own names; lookups
try the packaged names first.

## Physical safety in the UI

The force test is hold-to-run. It is renewed every 100 ms and the broker's
350 ms lease is the authoritative stop, so a stalled UI cannot hold force. The
UI must also stop it on pointer release or cancel, key release, focus loss,
window deactivation, hide, close, exit, navigation, wheel change, Emergency
Stop, disconnect, any error reply, and when a provider session appears.
Emergency Stop is always reachable and its reset needs explicit confirmation.
