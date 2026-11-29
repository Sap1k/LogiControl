# Hardware-validation runbook (Rust implementation)

**Status: untested.** This procedure has never been carried out. It was
written from the code, without a wheel. The commands were checked only
against the broker's fake HID backend (`--fake-hid`) and the setup tool's
read-only commands; expect corrections during the first session and fold
them back into this document.

It is the procedure for the maintainer's first hardware session with the
Rust stack. The steps go from least to most risk. Do them in order, and do
not skip ahead after a failure. Read [the safety rules](safety-testing.md)
first; their preconditions apply to every step.

For each step: do it, compare with "Expect", write the result into
[the hardware matrix](hardware-matrix.md) under a new "Rust run" heading, and
stop when "Stop if" applies. The items in the matrix's deferred list say what
to record in detail.

Steps marked **(UI pending)** need control-panel features that are not in
the tree this document was written against (connection to the real broker,
provider installation from the app). Where a command-line alternative
exists, it is given.

## 0. Prepare

Build a release package on the test machine (prerequisites in
[releasing](releasing.md#packaging-locally), including `cargo-about`), or
download one from a release, and unzip it to a folder of its own:

```powershell
.\tools\release\package.ps1
Expand-Archive target\dist\LogiControl-*-windows-x64.zip -DestinationPath C:\LogiControlTest
Set-Location C:\LogiControlTest\LogiControl-*
```

The commands below run in that folder. They need real HID access, so clear
the guard in this terminal only:

```powershell
Remove-Item Env:LOGICONTROL_FORBID_HID -ErrorAction SilentlyContinue
Remove-Item Env:LOGICONTROL_IPC_INSTANCE -ErrorAction SilentlyContinue
```

Record before you start:

- Windows build (`winver`) and Memory Integrity state (Windows Security →
  Device security → Core isolation).
- The LogiControl commit (`manifest.json` in the package, or
  `.\LogiControl.Broker.exe --version`).
- The wheel model, and which other HID devices are connected.

Make sure nothing else drives the wheel: no Logitech Gaming Software, no
.NET LogiControl broker or device agent, no other force-feedback tool.

Expect: the package exists; `--version` prints `LogiControl Broker
<version> (<commit>)`.

Stop if: another program that writes to the wheel is running and cannot be
closed.

## 1. Read-only enumeration

Connect only the wheel under test, with its power supply plugged in.

```powershell
.\LogiControl.Broker.exe list
.\LogiControl.Broker.exe list --json > list.json
```

`list` opens nothing for output and sends nothing.

Expect: one row per HID interface of the wheel, vendor `046D`, a product ID
from the catalog (`C294` at power-on, or the native `C29A`, `C29B`, `C299`,
`C298`), a revision, and the model LogiControl identifies. For the DFGT,
compare with the recorded `C294`/`C29A` identity and report sizes in the
hardware matrix.

Record: the whole output (attach `list.json`).

Stop if: the wheel is not listed, or a `C294` row has a revision that no
model matches (LogiControl will leave such a wheel alone; record the
revision and end the session), or the identified model is wrong.

## 2. Start the broker with the wheel

In a second terminal (guard cleared as in step 0), start the broker in the
foreground. A session folder keeps this run's profiles and logs separate:

```powershell
.\LogiControl.Broker.exe serve --verbose --data-dir C:\LogiControlTest\data
```

Do not touch the rim while the wheel calibrates after power-on.

Expect, in the log (each lifecycle change is a line
`[wheel-lifecycle] <from> -> <to>: <reason>`):

- for a wheel in `C294`: `Observed`, `Identified`
  (`revision-identified-classic-wheel`), `Calibrating`
  (`waiting-for-power-on-calibration`) until the power-on sweep ends,
  `Switching` (`sending-preferred-mode-sequence`), `AwaitingNativeMode`
  (`waiting-for-C29A` or the model's native PID), `NativeModeReady` with the
  correlation method (`container-id`, `location-path` or `parent-instance`);
- for a wheel already native: `NativeModeReady` (`already-preferred`);
- then `[output] <model> attached for output on <path>` and `Attached`
  (`managed-broker-output-ready`).

The wheel may move briefly when the range is applied; it must not produce
a sustained force.

Record: the full log (also in `C:\LogiControlTest\data\logs\broker.log`),
the time from start to `Attached`, the correlation method.

Stop if: any `Faulted` state, a mode switch is sent twice, the wheel turns
on its own, or the broker exits. Stop the broker with Ctrl+C (it sends
StopAll and exits) and record the log.

## 3. Status, devices and telemetry

In the first terminal:

```powershell
.\LogiControl.Broker.exe status
.\LogiControl.Broker.exe devices
.\LogiControl.Broker.exe telemetry
.\LogiControl.Broker.exe info
```

Expect: `status` shows the model "attached and ready", automatic selection,
Emergency Stop not latched, no provider sessions, 900 degrees (or 200/900
for the Driving Force Pro). `devices` lists one ready, selected wheel with
identity `confirmed`. `telemetry` shows HID submissions equal to completions
and zero write failures. `info` shows `HID backend:   Windows HID` and
`Soft stop:     disabled`.

Record: the outputs.

Stop if: write failures are counted, or the wheel shown is not the one
under test.

## 4. Control panel attach (UI pending)

Start `LogiControl.exe`. It should connect to the running broker.

Expect: the Overview page shows the same wheel, state and settings as
`status`. The Wheel page shows the wheel with automatic selection.

Record: whether it connects, and screenshots of Overview and Wheel.

Stop if: the panel shows a different wheel or state than the broker
reports.

## 5. Input test (UI pending)

Open the Input Test page. Turn the wheel, press each pedal, each button and
the hat switch. Open `joy.cpl` alongside for comparison.

Expect: steering follows the rim and the angle matches the active range;
pedals and buttons match `joy.cpl`. Closing the page stops the monitor.

Record: axis names and ranges per control (the DFGT reports its pedals on
generic axes), any control that does not show.

Stop if: input is missing or wrong in a way that would make the steering
position unreliable (this also blocks step 13).

## 6. Low-force direction test (UI pending)

On the Input Test page, hold "left" for about a second, release; then
"right". There is no command-line equivalent.

Expect: the rim turns gently left, then right, at 30 % after a 150 ms ramp,
and stops at once on release. `status` afterwards shows no active effects.

Record: direction correct for each button, ramp felt, stop on release.

Stop if: the direction is wrong, the force is strong, or it does not stop
on release. Use Emergency Stop (next step) if it does not stop.

## 7. Emergency Stop and reset

```powershell
.\LogiControl.Broker.exe emergency-stop
.\LogiControl.Broker.exe status
.\LogiControl.Broker.exe reset-emergency-stop
.\LogiControl.Broker.exe reset-emergency-stop --confirm
```

Expect: `emergency-stop` reports the latch; `status` shows "LATCHED"; the
reset without `--confirm` is refused (exit code 2) and changes nothing; with
`--confirm` it reports the reset. If the UI is available, repeat from the
Emergency Stop button, and try the force test while latched (it must be
refused).

Record: the outputs; whether the wheel reacted (it should not, with no
force active).

Stop if: the latch does not hold, or the reset works without confirmation.

## 8. Install the provider

Check what is registered now, and what would be written:

```powershell
.\LogiControl.Setup.exe status
.\LogiControl.Setup.exe plan
```

Install from the app (UI pending: Windows asks for permission) or from an
elevated PowerShell in the package folder:

```powershell
.\LogiControl.Setup.exe install
```

If `status` reported a registration made by the old development script,
`install` refuses with exit code 4 and explains; re-run with
`--replace-existing-provider` (the old entries are backed up and put back
on uninstall).

Expect: exit code 0; `status` then reports the provider installed for both
architectures and every wheel mode; the manifest and backup are in
`C:\Program Files\LogiControl\Setup`.

Record: the outputs of `status` before and after, and of `install`
(`--json` if anything is unexpected).

Stop if: any exit code other than 0 or 4, or `status` does not report
"installed" afterwards.

## 9. A 64-bit DirectInput game

Lower the game's force-feedback strength first. Optionally lower the
broker's master gain for the session:

```powershell
.\LogiControl.Broker.exe settings --master 5000
```

Start a 64-bit game with DirectInput force feedback (The Bus was used for
the .NET evidence), drive, then quit the game normally.

Expect: `status` while driving shows one provider session, the game as the
active application, effects active. Force feels consistent with the game.
After the game quits, `status` shows no provider sessions and the wheel is
at rest.

Record: game and version, effects felt, `telemetry` after the session
(write failures, coalesced reports), any HRESULT errors the game reports.

Stop if: force is unexpected in direction or strength, or remains after
the game quits. Use Emergency Stop.

## 10. A 32-bit DirectInput game

Repeat step 9 with a 32-bit game.

Expect: the same, with `LogiControl.Ffb.x86.dll` loaded (Process Explorer
or Resource Monitor shows it in the game process).

Record and stop as in step 9.

## 11. Unplug and replug

With a game running and force active, unplug the wheel's USB cable. Wait
five seconds, plug it back in, and wait for `Attached`.

Expect: the broker log shows removal, the session's effects reset, and
recovery to `Attached` after replug, with the range restored. The game
regains force (it may need to re-acquire the device).

Record: the log around the unplug, time to recovery, whether the range was
restored, whether the game recovered.

Stop if: the broker exits, does not re-attach, or force resumes before the
game asks for it.

## 12. Broker restart mid-game

With a game running and force active:

```powershell
.\LogiControl.Broker.exe shutdown --reason "runbook step 12"
```

Wait until the broker has exited, then start it again as in step 2.

Expect: force stops when the broker shuts down; the game keeps running.
After the restart, the game's next DirectInput calls download its effects
again and force returns within a few seconds.

Record: the game's behaviour while the broker was down (stutter, errors),
time until force returned.

Stop if: the game crashes or force does not return.

## 13. Soft stop (optional, last)

Only if steps 1 to 12 passed and step 5 showed a reliable steering axis.
Stop the broker (`shutdown`) and start it with the soft stop enabled:

```powershell
.\LogiControl.Broker.exe serve --verbose --data-dir C:\LogiControlTest\data --enable-soft-stop
.\LogiControl.Broker.exe settings --range 540 --boundary 1500
```

Turn the rim slowly towards each end of the 540° range, without a game.

Expect: past the left end the wheel pushes right; past the right end it
pushes left. The push starts near the range limit, holds while you hold the
rim still, and releases when you turn back. `emergency-stop` releases it.

Record: sign at each end, where it engages and releases, whether it holds
steady when the rim is still, feel at boundary 1500 and at the default
3000, interaction with idle autocenter if set.

Stop if: the push goes the wrong way, pulses, or does not release. Use
Emergency Stop and restart the broker without the flag.

## 14. Finish

```powershell
.\LogiControl.Broker.exe shutdown --reason "end of session"
```

To remove the provider afterwards, from an elevated PowerShell:

```powershell
.\LogiControl.Setup.exe uninstall
.\LogiControl.Setup.exe status
```

Expect: `status` reports not installed (or the previous provider restored).

Record: the outcome, then add the session to the hardware matrix with the
details listed there, and mark the deferred items it covered.
