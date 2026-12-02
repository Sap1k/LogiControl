# LogiControl implementation plan

Status: plan of record as of 2026-11-29, after the Rust rewrite and before
any hardware validation of it.

## Goal and constraints

LogiControl restores Logitech-specific control and generic DirectInput force
feedback for classic Logitech wheels (Driving Force Pro, G25, Driving Force
GT, G27) while using only Microsoft's standard HID stack. It contains no
kernel driver, needs no legacy Logitech driver, does not require Memory
Integrity or another security feature to be turned off, and does not use a
virtual controller. `AGENTS.md` states these as absolute constraints.

## History

- **Phase 1 (August 2026), .NET/C++.** A C++ DirectInput provider adapted
  from DFGT Control, a native legacy broker and a .NET device agent. On
  2026-08-30 this vertical slice worked on a physical Driving Force GT:
  `C294` identification by revision, mode switch to `C29A`, location-path
  correlation, the 900° range, x86/x64 DirectInput enumeration, low-force
  constant/sine/spring/damper effects, and force feedback in The Bus.
- **Phases 2 to 4 (September 2026), .NET/C++.** A thin semantic provider
  and an authoritative .NET broker with a 500 Hz engine; catalog-driven
  support for all four wheels; exact-executable profiles and a WPF control
  panel. All of it automated-test-only; the wheel was no longer available
  from 2026-08-30.
- **Rust rewrite (November 2026).** Everything, including the x86/x64
  DirectInput provider, was rewritten as a Rust Cargo workspace. The .NET/C++
  tree served as the reference and is removed once the rewrite is merged.

[The hardware matrix](hardware-matrix.md) keeps the physical evidence from
Phase 1 and attributes it to that implementation.

## Architectural decisions of the rewrite

| Decision | Reason |
|---|---|
| Userspace only, on the inbox HID stack | The project's absolute constraint: no kernel driver, no disabled security features, no virtual controller. |
| Everything in Rust, including the provider DLL | One workspace, one toolchain and one set of rules (`AGENTS.md`) for every component; `unsafe` is confined to Win32/COM calls, each with a safety comment. |
| IPC v2 is a clean break from v1.3 | Two role pipes with the user SID in the name, an explicit DACL and a client-side owner check replace one pipe relying on .NET's current-user option. Providers can no longer latch Emergency Stop or see other sessions. Errors carry a kind and a field. See [IPC v2](ipc-v2.md). |
| No async runtime | The broker's work is a fixed set of long-lived activities (a 500 Hz thread, a HID writer, a device thread, one thread per connection). Threads and channels express that directly, keep the DLL free of a runtime inside game processes, and keep timing predictable. |
| Pure cores, thin drivers | Time- and I/O-dependent logic (runtime, device lifecycle, coordinator) is written as state machines on explicit time, so every safety path can be tested deterministically without hardware. |
| Clean break from legacy configuration | Profiles move to `profiles.v2.json`, a serde-native format. Nothing is read from `profiles.v1.json`; wheels and profiles saved by the .NET broker are not carried over. Formats fall out of serde instead of reproducing the .NET shapes, and an unreadable file is moved aside rather than overwritten. |
| HID reports and arithmetic unchanged | The encoders produce the legacy bytes, and numeric results that reach the wheel keep the legacy arithmetic unless it was a bug, so the Phase 1 evidence stays as relevant as possible. Legacy fixtures pin both. |
| Slint for the control panel | A native Rust UI toolkit with a Fluent style that follows the system theme; used under its GPL-3.0 option (see [licensing](licensing.md)). |
| Soft stop behind a flag, off by default | The .NET broker never fed the soft stop a steering position, so it never worked. The Rust broker can, but the sign, thresholds and feel can only be confirmed on a wheel. |
| Provider installation through a separate tool | `logicontrol-setup` is backup-first and removes only what its manifest records, so it can coexist with and restore other providers. It runs elevated only when installing, repairing or uninstalling. |

## Decisions of the cleanup (December 2026)

A cleanup pass after the rewrite removed duplication and settled these
conventions:

- Shared primitives live in `logicontrol-common`: `Worker` (a background
  thread with a bounded stop), `lock` (poison-tolerant locking),
  `MonotonicClock` (std `Instant`), and IDs that cannot be zero (`SessionId`,
  `DeviceId`; `Option` where there may be none).
- Control-pipe operations are defined once, as typed requests in
  `logicontrol_protocol::control` (`ControlRequest`, `AnyControlRequest`);
  the broker and the client both go through them.
- `thiserror` for error types, `num_enum` for enum/integer conversions and
  `bitflags` for flag words are the standard everywhere, the provider DLL
  included.
- Test-only helpers sit behind `testing` cargo features (for example the
  in-process test broker in `logicontrol_service::testing`), never in
  production builds.
- Each crate has one integration-test binary, `tests/it/main.rs`. A test
  file stays a binary of its own only when it needs its own process (a
  counting global allocator, or counts of the process's threads, handles or
  COM objects).

## Done

All automated-test-only. The stack ran end to end on a wheel once,
informally (2026-11-29), but nothing below has been through a recorded
validation run.

- The workspace and its crates (listed in `AGENTS.md`): protocol, HID with
  the Win32 backend and fakes, engine, runtime, device lifecycle, store,
  IPC transport, control client, service, broker executable with its
  command-line client, provider DLL for x86 and x64, setup tool.
- Every StopAll path with tests ([architecture](architecture.md#failure-handling-every-stopall-path)).
- Legacy defects found during the port were fixed and the fixes tested
  (for example: per-slot coalescing of condition changes, a non-owner's
  StopAll no longer touching the wheel, effects started during pause
  beginning on continue).
- The control panel: state model, reducer, workers, pages, mock broker, and
  its Windows integration (real broker connection and launch, tray icon,
  single instance, preferences and window placement, file dialogs, launch
  at sign-in, provider installation through the elevated setup tool, the
  soft-stop switch).
- End-to-end tests (`logicontrol-e2e`): the real provider DLL driven through
  COM against the real service on fake HID, on x64 and x86.
- The provider DLL owns its effect handles, so a stale handle after a
  broker restart can never address a new effect.
- `tools/build/check.ps1`, the CI and release workflows, packaging with
  generated license texts.
- The cleanup pass (December 2026): shared primitives in
  `logicontrol-common`, typed control requests, one test broker and one
  integration-test binary per crate (see the decisions above).

## In progress

- The first run of the GitHub workflows.

## Next

1. **Hardware validation of the Rust stack**, following the
   [runbook](hardware-validation-runbook.md) and the deferred list in the
   [hardware matrix](hardware-matrix.md). The Driving Force GT comes first,
   as the only model with prior evidence.
2. **Corrections that follow from it**: hardware-specific fixes found in
   that session, each with a regression test on fakes where possible, and
   the matrix updated with what was verified.
3. **Decisions that depend on it**: whether the soft stop can be turned on
   by default, and which of the G25, G27 and Driving Force Pro can be
   called supported once tested.
4. **A first release** with notes that state exactly which hardware it was
   tested on.

There is no roadmap beyond these steps until the hardware results are in.
