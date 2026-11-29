# Physical hardware safety

## Automated test boundary

Normal builds and CI may use fake HID transports, recorded input, golden output
vectors, fake clocks, and fake IPC. They must not enumerate a real device for
write access or send an output report.

Phase 2 lifecycle tests inject `IHidDeviceEnumerator`, notification,
calibration, transport-factory, and transport fakes. The broker's
`--fake-hid` mode explicitly bypasses physical enumeration and is the only mode
used by automated x86/x64 COM playback tests. The `profile-runtime` command
uses a null output sink and never enumerates HID.

## Interactive hardware tools

Any future tool capable of force must:

1. Require an explicit hardware flag and interactive confirmation.
2. Display VID, PID, revision, product name, and connection identity.
3. Refuse unknown revisions and ambiguous multiple-device selections.
4. Begin by sending StopAll and disabling autocenter.
5. Default to a short, low-magnitude pulse with a documented upper bound.
6. Maintain a heartbeat/lease and StopAll on timeout, Ctrl+C, exception, IPC
   loss, shutdown, and device removal.
7. Never run from CI.

The production broker may manage hardware only through its revision-gated
device manager. It marks semantic starts ready only after StopAll, autocenter
disable, range/profile initialization, and a completed output barrier. Removal,
write fault, broker shutdown, provider loss, and lease expiry all invalidate
force ownership and attempt StopAll before closing a valid transport.

Mode switching is non-force output but follows the same exact-device and
unknown-revision refusal rules.

The WPF Input Test force control is a production broker path but remains
automated-test-only until physical validation. It requires a ready, uniquely
identified selected wheel and zero provider sessions; displays model, VID, PID,
and revision; clamps magnitude to 3000/10000; ramps over 150 ms; renews every
100 ms; and expires after 350 ms. Mouse/touch/Space release, capture or focus
loss, direction change, navigation/hide, control disconnect, provider arrival,
Emergency Stop, removal, output fault, and shutdown all clear it through the
runtime StopAll path. Automated coverage uses only a null/fake output sink.

Emergency Stop is a persistent runtime latch rather than a momentary StopAll.
While latched, software force is held at zero, idle autocenter is disabled, and
provider starts, actuator-enable commands, new provider sessions, and diagnostic
force are rejected. Pipe reconnection does not clear it. Recovery requires the
separate Reset Emergency Stop control and an explicit confirmation after the
operator inspects the wheel; a deliberate broker restart also starts from a
fresh, non-latched process.

## Manual release evidence

Physical results belong in `docs/hardware-matrix.md`. A README claim requires a
repeatable result on the named hardware, not inference from a related PID or
another operating system.

## WPF visual and interaction checks

The preview tool uses inert fixtures to render the actual WPF views in light
and dark themes. It never enumerates hardware. Run it after a Release build:

```powershell
dotnet run --project tools/LogiControl.UiPreview -c Release --no-build -- artifacts/ui-preview --tray-check --broker-check
```

`--tray-check` briefly registers its own notification-area icon and asks Windows
for its bounds, then removes it. Windows may put new icons in the overflow menu.
`--broker-check` uses a uniquely named pipe, temporary profile store, null output
sink, and synthetic HID reports. It exercises the real view models without
connecting to a running broker or physical wheel. The tool opens temporary WPF
windows and saves page, chooser, tray-menu, and dialog PNGs for visual review.
Profiles checks cover the missing-wheel explanation, broker-off recovery,
command enablement after discovering a configuration, actual WPF button
invocation, and saving a disconnected wheel's profile without changing runtime
settings.
