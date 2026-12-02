# LogiControl

LogiControl brings force feedback back to classic Logitech racing wheels on
current Windows, replacing the old Logitech Gaming Software driver stack. It
runs entirely in user mode on top of Windows' own HID driver: a small
background program (the broker) drives the wheel, and a DirectInput plug-in
(the provider) lets games talk to it. A control panel shows the wheel and
lets you change its range, strength and per-game profiles.

Supported wheels: Driving Force Pro, G25, Driving Force GT and G27.

## Status

LogiControl is experimental.

- This version is a rewrite in Rust. The maintainer has run it on a physical
  wheel and it works end to end, including force feedback in games, but
  **it has not yet been through a recorded validation run.** One fault found
  in that first run, a reversed force direction, has been corrected and not
  yet re-checked on hardware. Everything else that touches a wheel is covered
  by automated tests against simulated devices.
- The earlier .NET/C++ implementation was tested on a Driving Force GT:
  mode switching, the 900° range, reconnecting, and force feedback in
  DirectInput games worked. That evidence does not carry over automatically
  to the rewrite. See [the hardware matrix](docs/hardware-matrix.md) for
  exactly what has and has not been verified.
- The G25, G27 and Driving Force Pro have never been tested on hardware.

If you try it, expect problems and keep Emergency Stop at hand.

## What it does not do

- It does not install a kernel driver.
- It does not create a virtual controller: games see your real wheel.
- It does not need Memory Integrity, Secure Boot or any other Windows
  security feature turned off.

## Using LogiControl

### Get it

Releases are published as a zip file on the project's
[GitHub Releases](https://github.com/Sap1k/LogiControl/releases) page:
`LogiControl-<version>-windows-x64.zip`, with a `.sha256` file next to it.
LogiControl runs on 64-bit Windows; the provider also works in 32-bit
games.

The programs are not code-signed. On first start, Windows SmartScreen shows
"Windows protected your PC"; choose **More info**, then **Run anyway**. Some
anti-cheat and antivirus products may distrust the unsigned DirectInput
provider.

To check that the zip is the one the project built, compare its checksum
and, if you have the GitHub CLI, verify its build attestation:

```powershell
(Get-FileHash LogiControl-0.3.0-windows-x64.zip -Algorithm SHA256).Hash
Get-Content LogiControl-0.3.0-windows-x64.zip.sha256
gh attestation verify LogiControl-0.3.0-windows-x64.zip --repo Sap1k/LogiControl
```

[Releasing](docs/releasing.md#verifying-a-release) explains both checks.

### First run

1. Unzip the archive to a folder you keep, for example
   `C:\Tools\LogiControl`. Do not run it from inside the zip.
2. Close Logitech Gaming Software or any other tool that drives the wheel.
3. Start `LogiControl.exe`. It starts the broker in the background (or
   connects to one that is already running) and puts its icon in the
   notification area.
4. On the Overview page, choose **Install** on the force-feedback provider
   card. Windows asks for administrator permission; if you decline, nothing
   is changed. The installer registers LogiControl's DLLs in the registry as
   the DirectInput force-feedback driver for the four wheels, after backing
   up whatever was registered there before. If another provider is
   registered, the card explains it and offers **Replace** instead; the old
   entries are put back when you uninstall. You can undo the installation
   from **Settings** at any time.

   Without the app, the same is done from an administrator PowerShell in
   the LogiControl folder:

   ```powershell
   .\LogiControl.Setup.exe install
   ```

5. Plug in the wheel and its power supply. Leave the rim alone while it
   calibrates. If the wheel starts in its compatibility mode, LogiControl
   then switches it to its native mode, which makes it disconnect and
   reconnect once.
6. Start a game that uses DirectInput force feedback.

Closing the window keeps LogiControl running in the notification area.
Click the icon to open it again; choose **Exit** in its menu to quit. Only
one copy runs at a time: starting it again opens the existing window.
**Settings** has **Launch at sign-in**, which starts LogiControl hidden in
the notification area when you sign in.

### Settings and data

- Your wheel settings and game profiles are stored in
  `%LOCALAPPDATA%\LogiControl\profiles.v2.json`. The broker is the only
  program that writes this file. Profiles from the earlier .NET version
  (`profiles.v1.json`) are not read or converted.
- The control panel's own preferences and window position are in
  `%LOCALAPPDATA%\LogiControl\ui.v1.json`.
- The broker's log is in `%LOCALAPPDATA%\LogiControl\logs\broker.log`.
- The provider installer keeps its record and backup in
  `C:\Program Files\LogiControl\Setup`.

### Upgrading

Earlier versions, including the .NET version, sent force feedback in the
reversed direction; if you turned on a game's "reverse force feedback" (or
"invert FFB") option to compensate, turn it off after upgrading.

### Emergency Stop

Emergency Stop cuts all force immediately and keeps it off: games cannot
drive the wheel again until you reset it and confirm that the wheel is
safe. The **Emergency stop** button is in the header of every page of the
control panel, and in the notification-area menu. From a terminal:

```powershell
.\LogiControl.Broker.exe emergency-stop
.\LogiControl.Broker.exe reset-emergency-stop --confirm
```

Unplugging the wheel's power supply also stops all force.

### Soft stop (experimental)

**Settings → Enable experimental soft stop** makes the broker push the rim
back when it is turned past the configured steering range. It is off by
default because it has never been tried on a physical wheel. The setting
applies the next time LogiControl starts the broker; if LogiControl started
the running broker, it offers to restart it.

### Uninstall

1. In the control panel, choose **Uninstall** on the provider card in
   **Settings**, or run this in an administrator PowerShell in the
   LogiControl folder:

   ```powershell
   .\LogiControl.Setup.exe uninstall
   ```

   This removes only the registry entries LogiControl wrote and puts back
   what was there before.
2. Turn off **Launch at sign-in** in **Settings** if you turned it on.
3. Choose **Exit** in the notification-area menu. This stops the broker if
   LogiControl started it (or always, if you changed that in **Settings**).
   If a broker is still running, stop it with
   `.\LogiControl.Broker.exe shutdown`.
4. Delete the LogiControl folder.
5. Optionally delete `%LOCALAPPDATA%\LogiControl` (your profiles, logs and
   preferences) and `C:\Program Files\LogiControl` (the installer's backup).

### Reporting problems

Open an issue at <https://github.com/Sap1k/LogiControl/issues>. Include:

- your wheel model, Windows version and the game;
- what you did, what you expected and what happened;
- a support bundle: **Diagnostics → Export support bundle…** in the
  control panel. Unless you tick "Include private executable and device
  paths", it replaces your user name, file paths and device identifiers
  with placeholders.

If the control panel cannot reach the broker, attach the output of these
commands instead. They are not redacted, so check them for personal
information first:

```powershell
.\LogiControl.Broker.exe status
.\LogiControl.Broker.exe devices
.\LogiControl.Broker.exe diagnostics --events 256
.\LogiControl.Setup.exe status
```

## Building and contributing

Read [`AGENTS.md`](AGENTS.md) first: it holds the rules every change must
follow, in particular the [physical safety rules](docs/safety-testing.md).
[Architecture](docs/architecture.md) explains how the parts fit together.

Prerequisites:

- the Rust toolchain named in `rust-toolchain.toml` (stable, with the
  `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc` targets; `rustup`
  installs them automatically);
- Visual Studio Build Tools with the "Desktop development with C++"
  workload (the MSVC linker and Windows SDK).

Format, lint and test the whole workspace on x64, and the crates linked
into the provider DLL (with the end-to-end tests, which load the 32-bit DLL)
on x86:

```powershell
.\tools\build\check.ps1
.\tools\build\check.ps1 -Package logicontrol-engine -SkipX86   # one crate, x64 only
```

The script sets `LOGICONTROL_FORBID_HID=1`, which stops every part of
LogiControl from touching a real HID device. Set it in your own shell too
before running cargo:

```powershell
$env:LOGICONTROL_FORBID_HID = '1'
```

Run the control panel against a simulated broker:

```powershell
cargo run -p logicontrol-ui -- --mock
cargo run -p logicontrol-ui -- --mock --scenario dfp --page wheel --theme dark
cargo run -p logicontrol-ui -- --help
```

`--mock` touches nothing real: no broker, no registry, no files. Without
it, the control panel is the real application: `--fake-hid` makes the
broker it launches use the simulated wheel, and `LOGICONTROL_IPC_INSTANCE`
selects a private pipe name, but the panel and that broker still use your
real `%LOCALAPPDATA%\LogiControl` for preferences, profiles and logs.

Run the broker with a simulated Driving Force GT on a private pipe name and
data folder, and talk to it from a second terminal:

```powershell
cargo run -p logicontrol-broker -- serve --fake-hid --instance dev-1 --data-dir $env:TEMP\logicontrol-dev
cargo run -p logicontrol-broker -- status --instance dev-1
cargo run -p logicontrol-broker -- shutdown --instance dev-1
```

`cargo run -p logicontrol-broker -- --help` lists every command and exit
code. Never start `serve` without `--fake-hid` during development, and never
run the setup tool's `install` or `uninstall` from tests.

Other documents:

- [IPC v2](docs/ipc-v2.md): the pipe protocol between the parts.
- [Hardware matrix](docs/hardware-matrix.md) and
  [hardware-validation runbook](docs/hardware-validation-runbook.md).
- [Runtime profiling](docs/runtime-profiling.md).
- [Releasing](docs/releasing.md).
- [Implementation plan](docs/implementation-plan.md).
- [Protocol sources](docs/protocol-sources.md) and
  [licensing](docs/licensing.md).

## License

LogiControl is free software under the GNU General Public License, version
3 or later (GPL-3.0-or-later). See [LICENSE](LICENSE) and the full text in
[COPYING](COPYING). Third-party code and protocol sources are listed in
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
