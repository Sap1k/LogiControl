# Hardware support matrix

This document records evidence; it is not a roadmap checkbox. A result counts
only for the hardware and the LogiControl implementation it was recorded
with.

## Hardware availability

As of 2026-08-30, the physical DFGT is no longer available for ongoing
development. Until the maintainer explicitly announces otherwise, development
continues using automated tests, fake transports, golden vectors, and the
captured traces below. Existing physical results remain valid evidence, but any
subsequent behavioral change is considered automated-test-only until it is
replayed on hardware. Deferred checks should be accumulated for the next
hardware-validation session rather than blocking testable implementation work.

## Rust implementation: automated-test-only

Until 2026-11-29 the Rust implementation (this repository) had never run on
a physical wheel. On that date the maintainer reported an informal
observation (see "Rust observation: 2026-11-29" below); it is not a
recorded run, so every part of the Rust code that touches a wheel is still
automated-test-only, including the parts that reproduce behavior the
.NET/C++ implementation had verified on the Driving Force GT. Nothing in the
.NET/C++ evidence section below verifies the Rust code.

| Physical wheel | Status with the Rust implementation |
| --- | --- |
| Driving Force GT | Automated-test-only (catalog, golden vectors, fake lifecycle) |
| G27 | Automated-test-only |
| G25 | Automated-test-only |
| Driving Force Pro | Automated-test-only |

The next hardware session follows the
[hardware-validation runbook](hardware-validation-runbook.md) and works
through the deferred list below.

For every physical run, record Windows build, HVCI state, driver binding,
`VersionNumber`, HID report sizes, connection evidence, LogiControl commit,
test tool/game, and whether the result was repeatable after a cold reconnect.

### Rust observation: 2026-11-29

Reported by the maintainer; no run log, Windows build, HVCI state or wheel
revision was recorded, so this is an observation and not a recorded run.

- Build: release build of commit `ab0d2bd`, whose force path (coordinator,
  runtime, encoder) is the same as `dbc1140`.
- The stack worked end to end on a physical wheel: the control panel's
  Input Test page and games (OpenOMSI was named) produced force feedback.
- Force direction was reversed. With no game running, the force test's
  "Hold to move left" turned the wheel right. In games, force felt correct
  only with the game's "reversed force feedback" option turned on. The
  .NET/C++ implementation had the same reversal.
- No effect type was isolated. Nothing suggested that firmware conditions
  (centred springs, dampers, friction) were wrong; a game's reverse option
  does not change symmetric conditions.

Corrected in the change after `dbc1140`: the slot-0 constant-force byte is
mirrored about `0x80` (a positive force, which turns the wheel right, is now
a byte below `0x80`), and the soft stop's boundary force sign is flipped so
that it still pushes back towards centre. The correction is
automated-test-only until the re-checks below are observed.

Cross-check against new-lg4ff (`hid-lg4ff.c` at the pinned commit): the
driver encodes the mixed level as `0x80 + level/256`, with no negation, and a
constant effect with a positive level and direction `0x4000` (the direction
Linux documents as "left") mixes to a positive level. So new-lg4ff sends a
byte above `0x80` for a leftward force. That agrees with the observation
above (a byte below `0x80` turned the wheel right) and with the corrected
encoding. new-lg4ff states nothing about which side is which in words, so
this is a consistency check, not independent proof.

The same reading showed that new-lg4ff does not use an effect's direction
for conditions (spring, damper, friction, inertia). The engine used to
multiply a condition's coefficients by the signed direction, so a spring
given a negative direction pushed away from centre. It now scales by the
direction's magnitude only. Its left/right coefficient order, dead-band
edges and centre offset match new-lg4ff (`k1` = negative/left side, `k2` =
positive/right side, edges at centre minus and plus half the dead band, no
mirroring). Automated-test-only.

## Deferred hardware-validation list (Rust implementation)

Each item is a concrete check and what to observe. Mark an item done only
with a recorded run (date, commit, wheel, result) added under a new
"Rust run" heading in this document.

### HID backend (the Win32 code has never executed)

- `list` on a machine with the wheel: the wheel appears with vendor
  `046D`, the expected product ID and revision, usage `0001:0004`, and the
  report sizes recorded below for the DFGT (C294 `8/8/9`, C29A `9/8/132`).
  This exercises SetupAPI enumeration, the interface-detail structure (whose
  `cbSize` differs between x86 and x64; the broker ships as x64 only, so
  only the x64 value is exercised) and the devnode property reads (container
  ID, location paths, parent instance, driver binding).
- Overlapped writes complete, including writes that complete synchronously:
  `telemetry` after a force test shows HID submissions equal to completions
  and no write failures.
- `HidD_SetOutputReport` works on the handle as the backend opens it: the
  mode switch from `C294` reaches the native presentation.
- Device-change notifications: plugging and unplugging the wheel produces a
  rescan within about 200 ms (lifecycle lines in `serve --verbose`), and
  shutting the broker down unregisters cleanly (no hang at exit).
- Stuck I/O: after unplugging during output, the pending write is canceled
  (`CancelIoEx`), the bounded wait returns, the transport is marked dead and
  the broker recovers when the wheel returns. Record how long the broker
  took to report the fault.
- Input parsing on real descriptors: the input test shows every button, the
  hat switch and every axis, matching `joy.cpl`.
- Steering-axis lookup in compatibility mode: calibration on `C294` finds
  the X axis and completes after the power-on sweep (calibration reaches
  `NativeModeReady`, not `WaitingForPower`, when the wheel is powered).
- Handles and calibration timing after the 2026-12 cleanup: the backend now
  holds its handles in std's `OwnedHandle` and times calibration with the
  shared `MonotonicClock`. Every handle is closed exactly once (`list`,
  attach, unplug and broker exit leave no handle behind and raise no error),
  and the 15 s calibration timeout still takes about 15 s. Automated-test-only:
  compile-checked only, since the Win32 backend cannot run without a wheel.
- Device notifications after the 2026-12 cleanup: the forwarder thread blocks
  on its channel instead of polling every 50 ms. Plugging and unplugging
  still starts a rescan within about 200 ms, and the broker still exits
  promptly with the wheel attached. Automated-test-only.

### Device lifecycle, per model

- Driving Force GT, regression of the recorded run: `C294` revision `13xx`
  is identified, calibrated, switched with `F8 0A` then `F8 09 03 01`
  through `HidD_SetOutputReport`, and `C29A` is correlated (by location path
  when the container ID changes, as recorded). The 250 ms settle delay
  passes before opening. Initialization order is StopAll, autocenter off,
  range, autocenter parameters, then ready. The 900° range is restored after
  unplug and replug. StopAll is the last report on shutdown and on unplug.
  After an output fault the broker faults, rescans and re-attaches.
- G27: two-step switch (`F8 0A`, then `F8 09 04 01`) from `C294`, and from
  the intermediate presentations `C298`/`C299` if the wheel offers them;
  arrives as `C29B`.
- G25: single-step switch (`F8 10`) to `C299`. Only the detaching (final)
  step may fail with "device gone" (`HidError::NotConnected`); record which
  error, if any, Windows actually returns on that step.
- Driving Force Pro: single-step switch (`F8 01`) to `C298`. Only 200° and
  900° are offered and set; any other range is refused without a report.
- Power-on calibration: connect USB with the wheel's power supply
  unplugged. Observe `waiting-for-power-on-calibration`, then after the 15 s
  timeout `waiting-for-wheel-power`, no report sent. Apply power without
  unplugging USB: the next calibration after the 1 s retry delay succeeds
  and exactly one mode switch is sent.
- Selection changes: with two wheels connected, change the selection while
  the first is calibrating and while it is waiting for its native
  presentation. The old wheel receives nothing further, and the new one is
  not touched until the old operation ended.
- Unknown revision: a `C294` device whose revision matches no catalog entry
  (if one can be obtained) is listed but never opened for output or
  switched.
- Correlation with mixed-case paths: device paths and instance IDs are now
  compared ASCII case-insensitively (2026-12 cleanup). After the mode switch
  the native presentation is still correlated with the switched wheel (by
  container ID, location path or parent instance as before), and a second
  wheel is never mistaken for it. Automated-test-only.

### Runtime and output

- Real cadence: `bench-runtime` (release build, idle machine) reports about
  500 Hz with no missed deadlines; record the jitter percentiles and whether
  MMCSS was active (see [runtime profiling](runtime-profiling.md)).
- During a game, `telemetry` shows coalesced reports while the interrupt
  pipe is busy and no write failures; force stays smooth.
- The 100 ms write timeout never fires during normal play; if the wheel is
  unplugged mid-write, the stuck write is canceled.
- The extra StopAll on detach and when a pump is dropped is harmless on the
  wheel (no click or jolt).
- Attach writes range and autocenter twice (device initialization, then
  the runtime's policy when it takes the output, then the ready barrier),
  as the .NET implementation did: harmless on the wheel (no visible jump of
  the rim or the centering spring).
- The output stage writes the slot-0 force report again after every render,
  even when it is identical to the last one: check that this costs nothing
  on the wheel (no audible or felt artefacts) and record USB load or write
  latency in `telemetry` during a long effect.
- Emergency Stop during output: force stops at once and stays off; record
  the report sequence if a USB capture is available.
- Fault path after a real device-gone error: unplug during a constant
  force. The broker logs `continuous-output-fault` or removal, attempts
  StopAll, and re-attaches on replug.
- Clocks after the 2026-12 cleanup: the runtime, the output pump and the
  device manager read std `Instant` through `MonotonicClock` (QueryPerformanceCounter
  underneath), and each clock starts at zero when it is created. Effect
  timing (durations, start delays, envelopes), the 350 ms owner lease and the
  device timeouts (15 s calibration, 10 s native mode, 250 ms settle) behave
  as before on the wheel. Automated-test-only.
- Output pump and runtime thread after the 2026-12 cleanup: both state
  machines were restructured. The tests show the same reports in the same
  order; on the wheel, attach, play, StopAll, Emergency Stop, unplug and
  shutdown produce the same report sequence (compare with a USB capture or the
  recorded DFGT run where one exists). Automated-test-only.

### Engine behavior that changed and reaches the wheel

- Condition changes are coalesced per firmware slot: rapid spring/damper
  updates in a game feel continuous, and a stop is never lost.
- A boundary force (soft stop) stays applied while the game pauses force
  feedback, and is never applied with actuators off.
- An effect started while paused begins when the game continues, and its
  start delay counts from then.
- Restarting an effect into its start delay stops the firmware condition
  for the delay and starts it again afterwards.
- A provider that does not own the wheel sending StopAll or Reset does not
  change the force the owner is producing.

### Force direction (re-check of the 2026-11-29 correction; test first)

- Force test: "Hold to move left" turns the wheel left (counter-clockwise)
  and "Hold to move right" turns it right. Before the correction left
  turned right.
- A game with its "reverse force feedback" option OFF: the wheel pulls
  towards the direction the car is being pushed (for example it resists
  turning out of a corner and self-aligns towards straight), and the
  option ON now feels wrong. Record the game and its setting.
- If a DirectInput test tool that sends a single constant force is
  available: a positive magnitude with a positive direction turns the wheel
  right.
- An off-centre spring (positive `lOffset`, for example +3000, from a test
  tool): the wheel settles right of centre. Reading the encoder, a positive
  offset moves the firmware dead-band window towards higher positions, which
  matches "the steering axis increases to the right" only if the firmware's
  position axis has the same orientation as the HID X axis. This is
  unverified; if the wheel settles left of centre, the condition position
  axis is mirrored too.
- A spring with different left and right strength (for example negative
  coefficient 8000, positive coefficient 2000): the stiffer side must be
  the left (turning left of the centre point is resisted more). The encoder
  sends `lNegativeCoefficient` as the "left" coefficient paired with the
  lower dead-band edge `d1` and `lPositiveCoefficient` as the "right" one
  paired with `d2`. If the stiff side is the right, the condition sides are
  mirrored.

### Soft stop (off by default; test last)

- Force sign at each end, re-checked after the 2026-11-29 correction:
  turning past the left end pushes right (back towards centre) and past the
  right end pushes left. Before the correction the code would have pushed
  further into the stop at both ends; if that is what you feel, stop and
  record it.
- Engage and release thresholds (256/1024 and 16127/15359 on the
  `0..=16383` scale) for each model at its range; the push begins near the
  configured range limit.
- Whether the wheel reports input continuously or only on change, and
  whether the end-stop force holds steady while the wheel is held still
  (the feed re-publishes the last position every 25 ms).
- The 100 ms staleness constant: unplugging input or a reader error
  releases the force promptly and does not cause pulsing during normal
  holds.
- Steering clear after the 2026-12 cleanup: a reader error, detach, selection
  change or stop now reaches the mixer as a clear of the steering position,
  not as a synthetic neutral sample. With the wheel held in an end stop,
  unplugging input or stopping the feed releases the boundary force at once
  and no centre-position push is felt. Automated-test-only.
- Interaction with idle autocenter.
- Feel and magnitude at the default boundary force (3000).

### Provider DLL under real DirectInput

- The registered CLSID loads `LogiControl.Ffb.x64.dll` in a 64-bit game and
  `LogiControl.Ffb.x86.dll` in a 32-bit game.
- Real call sequences and argument values from games: the effects games
  create are accepted and none is refused as invalid. The broker does not
  log individual refusals; watch for effects that do not play and for
  provider sessions closing unexpectedly in `serve --verbose`, and record
  any.
- Games react sensibly to the HRESULTs returned (`DIERR_INPUTLOST` when the
  broker is absent, `DIERR_OTHERAPPHASPRIO`, `DIERR_NOTDOWNLOADED`).
- The COM objects now also answer `IAgileObject` and `IMarshal` (free-threaded
  marshaler) and the DLL imports from `combase` and `oleaut32`: no game
  rejects or crashes on this.
- Unload: the DLL unloads when the game releases it, and no heartbeat
  thread remains.
- A game that exits without releasing its effects: the broker ends the
  session and sends StopAll.
- Broker restart mid-game: calls fail with `DIERR_INPUTLOST` while the
  broker is away; afterwards the DLL's old effect handles (which it owns and
  never reuses) fail with `DIERR_NOTDOWNLOADED`. Record whether real games
  then download their effects again and force returns, and how long it
  takes.
- Heartbeat and the 350 ms lease against the real broker: no spurious lease
  expiry during normal play; a game process suspended as a whole (in a
  debugger or with Resource Monitor) loses force within about 350 ms.
- A game whose main thread hangs while the DLL's heartbeat thread keeps
  running keeps its last force applied: the lease only catches a frozen
  process. Observe with a real game (for example by breaking only the
  game's main thread in a debugger) and record how the wheel behaves and
  that Emergency Stop clears it.
- The 1 s connect negative cache: with the broker stopped, games do not
  stutter; after starting the broker, force returns within about a second.
- Games that pass a DirectX 5-sized `DIEFFECT`: the DLL rejects it with
  `DIERR_INVALIDPARAM`, as the C++ provider did. Record any game that does
  this.

### Broker and service end to end

- Attach sequence on the wheel matches the lifecycle above in
  `serve --verbose`.
- A game profile's range is applied when the game claims the wheel and the
  wheel default returns when it releases it.
- Force test: the 150 ms ramp and the stop within about 350 ms when the
  client stalls (its direction is under "Force direction" above).
- Emergency Stop during a force test and during a game: force stops, the
  latch holds across reconnects, reset needs confirmation.
- Input monitor axis names per wheel: the DFGT reports its pedals on generic
  axes; record what each model reports.
- Console close, logoff and system shutdown with a wheel attached: StopAll
  is the last report, and the process exits cleanly.
- `list` against real devices, including a second non-wheel Logitech
  device if available.

### IPC security (needs a second account or special processes)

- A pipe created by another user under the same name is refused by clients
  (`ServerNotOwnedByUser`).
- A game running at low integrity or in an AppContainer: record whether the
  provider can connect at all, and what it returns if not.

### Setup tool on a real machine

- Elevation detection: `install` from a non-elevated prompt exits with 3 and
  changes nothing.
- The state directory `%ProgramFiles%\LogiControl\Setup` is writable only by
  administrators and SYSTEM.
- The x86 COM registration lands in the 32-bit registry view and a 32-bit
  game finds it.
- `uninstall` leaves no LogiControl registry entries behind and restores
  any previous provider's entries. It deletes the manifest and keeps the
  backup file in the state directory; record what is left there.
- Per-user (`HKCU`) entries when elevating with a different administrator
  account: record which account's hive receives them and whether
  DirectInput in the standard user's session still finds the provider.
- Replacing a registration left by the old development script: reported as
  a conflict, replaced with `--replace-existing-provider`, put back on
  uninstall.

### Control panel on a real desktop

The control panel's Windows integration is covered by tests with fakes
only. Steps for each item are in the runbook (step 13).

- Tray: the icon appears (its presence is trusted as Slint reports it;
  nothing else checks it), the tooltip and menu status follow the broker
  state, a left click opens the window, every menu item works, closing the
  window hides it to the tray, the icon survives an Explorer restart, and
  `--tray` starts hidden. A lost broker connection while hidden shows in the
  tooltip and menu status (there is no balloon notification).
- Single instance: a second start brings the first window forward and
  exits.
- Window placement is restored after restart, including on a monitor that
  has since been removed; a held force test stops on Alt-Tab.
- Dialogs: browse for an executable, import (a file over 4 MiB is refused),
  export, support bundle.
- Provider flow with the real tool: declined consent prompt (calm message,
  nothing changed), accepted install, a moved LogiControl folder reported as
  needing repair and fixed by Repair, another provider replaced with
  Replace and restored by Uninstall, and no `logicontrol-setup-*.json`
  result file left in `%TEMP%`.
- Launch at sign-in: the `LogiControl` value under
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` holds the panel's
  path with `--tray`, it starts hidden at sign-in, and turning the setting
  off removes the value.
- The soft-stop switch: the broker started afterwards reports soft stop
  enabled (`LogiControl.Broker.exe info`); the restart offer appears only
  for a broker the panel started.
- High contrast is picked up within a few seconds; per-monitor DPI changes
  when the window moves between monitors; live theme change (system
  light/dark) while the window is open.
- Screen reader labels on every control.

### CI and release

- The GitHub workflows (`ci.yml`, `release.yml`) have never run. Run them
  once (a pull request and a release dry run) and record the outcome.

## Evidence recorded with the .NET/C++ implementation

Everything in this section was recorded with the earlier .NET broker and
C++ provider, which have been removed from the repository. It is the
baseline the Rust implementation must reproduce; it does not verify the
Rust code.

Phases 2 and 3 changed the provider, broker, mixer cadence, report ownership,
condition-slot allocation, asynchronous output, autocenter, and lifecycle.
Those changes are **automated-test-only** as of 2026-09-01 even where the
corresponding Phase 1 behavior was physically verified. The next wheel session
tests only the new path; no Phase 2 behavior is promoted from this matrix based
on fakes or profiling alone.

| Physical wheel | Compatibility identity | Native PID | Mode switch | Input | Range | Autocenter | DirectInput FFB x86 | DirectInput FFB x64 | Game/crash/hotplug | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Driving Force GT | C294 / REV_1326 observed | C29A | Passed repeatedly; location-path correlated | 3 axes / 21 buttons / 1 POV | 900° passed at startup and after repeated reconnect | Disabled only | Enumeration passed | Constant, sine, spring, damper, and The Bus passed | The Bus performance/FFB plus calibrated reconnect and range restoration passed; crash lease pending | Experimental |
| G27 | Revision matcher and lower presentations covered by tests | C29B | Golden vectors only | Not tested | Golden vectors only | Golden vectors only | Not tested | Not tested | Not tested | Experimental / automated-test-only |
| G25 | Revision matcher and lower presentations covered by tests | C299 | Golden vectors only | Not tested | Golden vectors only | Golden vectors only | Not tested | Not tested | Not tested | Experimental / automated-test-only |
| Driving Force Pro | Revision matcher and lower presentations covered by tests | C298 | Golden vectors only | Not tested | 200°/900° golden vectors only; intermediate ranges rejected | Golden vectors only | Not tested | Not tested | Not tested | Experimental / automated-test-only |

### DFGT run: 2026-08-30

- Windows 11 build family 26200; VBS status `2`, HVCI service running.
- Driver binding before and after: Microsoft `HidUsb`, `input.inf`.
- C294: revision `1326`, usage `0001:0004`, reports input/output/feature
  `8/8/9`, container `4e5bbf91-a451-11f1-b40a-f068e3c9787d`.
- C29A: revision `1326`, usage `0001:0004`, reports `9/8/132`, container
  `1e9b4efe-a4ae-11f1-b40b-f068e3c9787d`.
- The container ID changed across re-enumeration; the USB location path
  `PCIROOT(0)#PCI(0803)#PCI(0000)#USBROOT(0)#USB(2)` remained stable and was
  used for correlation.
- Both mode reports succeeded. Native arrival occurred in approximately
  0.6 seconds. The repo-built broker attached, reported the desktop profile at
  900°, and shut down through EmergencyStop without applying a force effect.
- Source state: initial uncommitted LogiControl vertical-slice worktree.
- Development registration under LogiControl CLSID
  `{32FC17A4-0050-419A-BB41-59B228B5CFF4}` passed. Both x86 and x64
  DirectInput enumerated the wheel as force-feedback capable and advertised
  all twelve effects without generating force. With broker force writes
  suppressed, both provider architectures validated all twelve effect shapes,
  rejected malformed periodic/custom definitions, closed IPC, and unloaded.
- DirectInput required explicit `Axes\0` object and force attributes to mark
  Generic Desktop/X as the actuator. The x64 runtime then created effects by
  DirectInput object ID. Physical constant, 5 Hz sine-periodic, spring, and
  damper tests all passed at a 30% ceiling for one second each.
- The 900° steering range was physically verified.
- Phase 1 physical force playback used DFGT Control's `0x08` variable-force
  slot-zero packet. Phase 3 now uses the family-wide `0x00` direct-constant
  packet from the pinned `new-lg4ff` behavior. This change is covered by golden
  vectors but has not been replayed on the DFGT, so the old physical result does
  not verify the new packet.
- Observation in `joy.cpl` showed that HID exposes only the final
  left-to-center portion of the firmware sweep. The agent now gates the C294
  mode switch until its 10-bit X axis shows meaningful movement and then
  remains near center (approximately 512) for 350 ms. Two consecutive physical
  runs passed: calibration completed at `last=514` and `last=520`, location-path
  correlation found C29A, the broker reopened its HID handles, and the 900°
  profile was physically correct after reconnect.
- The Bus exposed a single-digit-frame-rate regression with the initial 2 ms,
  synchronous provider render path. Suppressing broker HID force writes did not
  change it, isolating the problem above the HID transport. Both Steam and The
  Bus loaded the provider while the temporary broker exposed only one FFB pipe
  instance. The provider now coalesces callbacks into an 8 ms mixer tick,
  executes broker IPC after releasing its effect-state lock, and opens the FFB
  pipe lazily only when an effect starts. The Bus subsequently loaded normally
  and produced force feedback with hardware writes enabled.
- Still required: ETS2, physical gain checks, x86 runtime effect playback, and
  explicit crash-lease timing. Unplug/replug recovery and range restoration
  now pass.

In the bullets above, "the agent" is the Phase 1 device agent and "the
broker" the Phase 1 native legacy broker; "now" refers to that
implementation at the time of the run.

Raw logs from this session (device agent and native legacy broker, run
`20260831-005102`, local time) are kept unmodified in
[`docs/hardware-captures/`](hardware-captures/):

- [device list](hardware-captures/20260831-005102-device-list.jsonl): the
  enumerated C29A interface with its identity, report sizes, container ID,
  location paths and driver binding;
- [agent stdout](hardware-captures/20260831-005102-agent.stdout.jsonl) and
  [agent stderr](hardware-captures/20260831-005102-agent.stderr.log),
  [broker stdout](hardware-captures/20260831-005102-broker.stdout.log) and
  [broker stderr](hardware-captures/20260831-005102-broker.stderr.log): a
  first attempt in which the broker could not create its pipe
  (`CreateNamedPipeW failed: 5`) and the agent's attach timed out;
- [clean agent stdout](hardware-captures/20260831-005102-clean-agent.stdout.jsonl),
  [clean agent stderr](hardware-captures/20260831-005102-clean-agent.stderr.log),
  [clean broker stdout](hardware-captures/20260831-005102-clean-broker.stdout.log)
  and [clean broker stderr](hardware-captures/20260831-005102-clean-broker.stderr.log):
  the repeated run, in which the broker accepted the agent's control
  commands.

### Later observation: 2026-09-03

The maintainer reported working input but no force feedback in ETS2 and The
Bus with the .NET/C++ Phase 2 implementation. Read-only x86/x64 DirectInput
enumeration showed the DFGT actuator and all twelve effects, and provider
diagnostics captured `DeviceID begin=1 externalId=0`: the C++ provider
rejected every callback for joystick ID 0 before connecting to the broker. The
fix was covered by automated tests only and was never replayed on the wheel.
The Rust provider accepts IDs 0, 1 and `MAXDWORD` (automated-test-only; part
of the provider DLL checks above).

The deferred acceptance lists written for the .NET/C++ Phases 2 to 4 were
superseded by the Rust list above; they remain in git history.
