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

The control panel steps were checked only with `--mock` and with the
panel's automated tests; its connection to a real broker, the tray and the
provider flow have never been seen working on a desktop with a wheel.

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

## 4. Control panel attach

With the broker from step 2 still running, start `LogiControl.exe` from the
package folder. It connects to the running broker instead of launching a
second one.

Expect: the Overview page shows the same wheel, state and settings as
`status`. The Wheel page shows the wheel with automatic selection. The
notification-area icon appears; its tooltip names the wheel's state.
Settings shows the broker as running; because the panel did not start this
broker, exiting the panel will leave it running (the default "only if
LogiControl started it").

Record: whether it connects, screenshots of Overview and Wheel, the tray
tooltip text.

Stop if: the panel shows a different wheel or state than the broker
reports, or `LogiControl.Broker.exe info` reports a process ID other than
the broker started in step 2.

## 5. Input test

Open the Input Test page. Turn the wheel, press each pedal, each button and
the hat switch. Open `joy.cpl` alongside for comparison.

Expect: steering follows the rim and the angle matches the active range;
pedals and buttons match `joy.cpl`. Closing the page stops the monitor.

Record: axis names and ranges per control (the DFGT reports its pedals on
generic axes), any control that does not show.

Stop if: input is missing or wrong in a way that would make the steering
position unreliable (this also blocks step 13).

## 6. Low-force direction test

On the Input Test page, hold "left" for about a second, release; then
"right". There is no command-line equivalent. Then hold "left" again and
press Alt+Tab while holding.

Expect: "left" must turn the rim left (counter-clockwise) and "right" must
turn it right, gently, at 30 % after a 150 ms ramp, stopping at once on
release. Alt+Tab (window deactivation) stops it too. `status` afterwards
shows no active effects. This re-checks the sign correction made after the
2026-11-29 observation, when "left" turned the wheel right.

Record: direction for each button (left turned left, right turned right),
ramp felt, stop on release and on Alt+Tab.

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
`--confirm` it reports the reset. Repeat from the control panel: the
**Emergency stop** button in the page header, then from the tray menu.
While latched, the header button becomes **Reset Emergency Stop**, the
force test is refused, and the reset asks for confirmation.

Record: the outputs; whether the wheel reacted (it should not, with no
force active).

Stop if: the latch does not hold, or the reset works without confirmation.

## 8. Install the provider

Check what is registered now, and what would be written:

```powershell
.\LogiControl.Setup.exe status
.\LogiControl.Setup.exe plan
```

Compare with the provider card on the control panel's Overview page; it
should say the same.

Install from the card: choose **Install** (or **Replace** if the card
reports another registration, for example one left by the old development
script), confirm, and first **decline** the Windows permission prompt.
Then do it again and accept.

The command-line equivalent, from an elevated PowerShell in the package
folder, is:

```powershell
.\LogiControl.Setup.exe install
```

It refuses with exit code 4 when another registration is in the way; re-run
with `--replace-existing-provider` (the old entries are backed up and put
back on uninstall).

Expect: declining shows a calm "nothing was changed" message and
`LogiControl.Setup.exe status` is unchanged. Accepting installs; the card
then reports the provider installed, and `status` agrees for both
architectures and every wheel mode. The manifest and backup are in
`C:\Program Files\LogiControl\Setup`. No `logicontrol-setup-*.json` file is
left in `%TEMP%`.

Record: the outputs of `status` before and after, the card's messages,
whether a result file was left behind.

Stop if: the card and `status` disagree, the decline changed anything, or
`status` does not report the provider installed afterwards.

## 9. A 64-bit DirectInput game

Lower the game's force-feedback strength first. Optionally lower the
broker's master gain for the session:

```powershell
.\LogiControl.Broker.exe settings --master 5000
```

Start a 64-bit game with DirectInput force feedback (The Bus was used for
the .NET evidence; OpenOMSI was used for the 2026-11-29 observation), drive,
then quit the game normally. Turn the game's "reverse force feedback" (or
"invert FFB") option OFF before driving: the earlier implementation needed
it on, and this step checks that it no longer does.

Expect: `status` while driving shows one provider session, the game as the
active application, effects active. With the game's reverse option OFF,
force feels consistent with the game: the wheel self-aligns towards
straight ahead and resists turning further into a corner, rather than
pulling into it.
After the game quits, `status` shows no provider sessions and the wheel is
at rest.

Record: game and version, the game's reverse-FFB setting (it must be off),
effects felt, `telemetry` after the session (write failures, coalesced
reports), any HRESULT errors the game reports.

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
While the broker is away, the DLL returns `DIERR_INPUTLOST`; after the
restart its old effect handles return `DIERR_NOTDOWNLOADED`. Watch whether the game downloads its effects again and force returns within a few seconds; that is what this step finds out.

Record: the game's behaviour while the broker was down (stutter, errors),
whether and when force returned.

Stop if: the game crashes. If force does not return, record it and go on.

## 13. Control panel on the desktop

No force is needed for this step; keep the wheel connected and idle. Close
the broker terminal's broker first (`shutdown`) so that the panel starts its
own.

1. **Tray.** Start `LogiControl.exe`. Check the icon, the tooltip, a left
   click (opens the window), each menu item (Open, status line, profile
   line when a game owns the wheel, Start/Stop broker, Emergency stop or
   its reset, Exit). Close the window: it hides to the tray. Restart
   Explorer (Task Manager → Windows Explorer → Restart) and check the icon
   comes back. Stop the broker from the terminal while the window is
   hidden: the tooltip and the menu's status line show the lost connection
   (there is no balloon notification). Exit, then start
   `LogiControl.exe --tray`: it starts hidden.
2. **Single instance.** With the panel running (window hidden), start
   `LogiControl.exe` again: the existing window comes forward and no second
   icon appears.
3. **Window placement.** Move and resize the window, exit, start again: the
   placement is restored. If a second monitor is available, exit with the
   window on it, disconnect that monitor, start again: the window appears on
   a remaining monitor.
4. **Dialogs.** On Profiles, browse for a game executable (its icon and
   name appear). Import a profile file; try a file larger than 4 MiB (it is
   refused). Export a profile. On Diagnostics, export a support bundle and
   check the zip's text for redaction with and without "Include private
   executable and device paths".
5. **Provider flow with the real tool.** Starting from an installed
   provider (step 8):
   - move the whole LogiControl folder elsewhere and start it from there:
     the card reports that the provider needs repair; **Repair** fixes it;
   - if another provider registration can be created (for example with
     the old development script on a test machine), check that the card
     names it and offers **Replace**; replace it, then **Uninstall** from
     Settings and confirm with `LogiControl.Setup.exe status` that the other
     provider's entries are back;
   - after each action, no `logicontrol-setup-*.json` remains in `%TEMP%`.
6. **Launch at sign-in.** Turn it on in Settings and check the value:

   ```powershell
   Get-ItemProperty HKCU:\Software\Microsoft\Windows\CurrentVersion\Run -Name LogiControl
   ```

   It holds the panel's path followed by `--tray`. Sign out and in: the
   panel starts hidden. Turn it off: the value is gone.
7. **Soft-stop switch.** Turn on Settings → "Enable experimental soft stop"
   while the panel's own broker runs: it offers to restart the broker.
   Accept, then `LogiControl.Broker.exe info` shows `Soft stop: enabled
   (experimental)`. Turn it off again the same way. (Do not test the force
   here; that is step 14.)
8. **Accessibility and scaling.** Turn on a high-contrast theme: the panel
   follows within a few seconds. Change the display scaling and move the
   window between monitors with different scaling. Switch Windows between
   light and dark mode with the window open. Go through the pages with
   Narrator and note controls without a useful label.

Record: each numbered item, pass or fail, with screenshots where useful.

Stop if: Exit leaves a broker the panel started running, or anything in
the provider flow changes the registry differently from what
`LogiControl.Setup.exe status` reports afterwards.

## 14. Soft stop (optional, last)

Only if steps 1 to 13 passed and step 5 showed a reliable steering axis.
Stop the broker (`shutdown`, or exit the panel) and start it with the soft
stop enabled:

```powershell
.\LogiControl.Broker.exe serve --verbose --data-dir C:\LogiControlTest\data --enable-soft-stop
.\LogiControl.Broker.exe settings --range 540 --boundary 1500
```

Turn the rim slowly towards each end of the 540° range, without a game.

Expect: past the left end the wheel pushes right; past the right end it
pushes left (back towards centre in both cases; the sign was flipped
together with the 2026-11-29 force-direction correction). The push starts near the range limit, holds while you hold the
rim still, and releases when you turn back. `emergency-stop` releases it.

Record: sign at each end, where it engages and releases, whether it holds
steady when the rim is still, feel at boundary 1500 and at the default
3000, interaction with idle autocenter if set.

Stop if: the push goes the wrong way, pulses, or does not release. Use
Emergency Stop and restart the broker without the flag.

## 15. Finish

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
