# Protocol and architecture sources

This index says which outside projects LogiControl's behavior comes from,
and where in the Rust tree that provenance is recorded. Copied code, if any,
is also listed in [`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md); the
policy is in [licensing](licensing.md).

All source references below were inspected at the pinned commits during the
initial architecture investigation.

| Project | Commit | License | Use |
| --- | --- | --- | --- |
| [DFGT Control](https://github.com/tears-mysthrala/dfgt-control) | `426d7007a1d40e4d2de5c5873959620f9066ec1c` | MIT | DirectInput provider, COM/OEM registration, IPC and broker baseline of the first implementation; condition-report scaling; COM ABI smoke test |
| [new-lg4ff](https://github.com/berarma/new-lg4ff) | `2092db19f7b40854e0427a1b2e39eda9f8d0c3cd` | Relevant `hid-lg4ff.c`: GPL-2.0-or-later | Identity tables, modes, commands, capabilities, range, autocenter, mixer behavior |
| [lg4ff_userspace](https://github.com/Kethen/lg4ff_userspace) | `d81ccb5d23716fa859b5f72d7e26d4ac8e6ba67d` | Treat as GPL-2.0-only unless clarified | Conceptual userspace separation only; no direct copying |
| [OpenG27](https://github.com/Jabelius/OpenG27) | `12c9421d2c9e3de05c3ff543ed7748f8d6162994` | MIT | C# transport/lifecycle/testing patterns (reference only) |
| [WheelEmulator](https://github.com/Creator84/WheelEmulator) | `054558efb117d4f30f0fe2fac2e164779a854708` | MIT | Windows SetOutputReport and hotplug reference |
| [xinput-ffb-driver](https://github.com/mentalfoundry/xinput-ffb-driver) | `f79f0fa91ce5f56ea95ce2b64e6cdd9ace6f6429` | MIT | Additional DirectInput effect-driver and registry reference |

No code from lg4ff_userspace, OpenG27, WheelEmulator or xinput-ffb-driver
is in the Rust tree.

Microsoft references:

- [`IDirectInputEffectDriver`](https://learn.microsoft.com/en-us/windows/win32/api/dinputd/nn-dinputd-idirectinputeffectdriver)
- [`DownloadEffect`](https://learn.microsoft.com/en-us/windows/win32/api/dinputd/nf-dinputd-idirectinputeffectdriver-downloadeffect)
- [`DIFFDEVICEATTRIBUTES`](https://learn.microsoft.com/en-us/windows/win32/api/dinputd/ns-dinputd-diffdeviceattributes)
- [`DIEFFECTATTRIBUTES`](https://learn.microsoft.com/en-us/windows/win32/api/dinputd/ns-dinputd-dieffectattributes)
- [`HidD_SetOutputReport`](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/hidsdi/nf-hidsdi-hidd_setoutputreport)
- [HID report sending](https://learn.microsoft.com/en-us/windows-hardware/drivers/hid/sending-hid-reports)
- [`CM_Register_Notification`](https://learn.microsoft.com/en-us/windows/win32/api/cfgmgr32/nf-cfgmgr32-cm_register_notification)

DirectInput structure, mask and waveform semantics are normative from
Microsoft; upstream behavior is corrected where it conflicts with
DirectInput.

## Where the provenance lives in the Rust tree

The Rust crates were rewritten from the .NET/C++ implementation. Provenance
comments that the earlier source files carried were kept on the files that
replaced them.

| File | Header | What it records |
|---|---|---|
| `crates/logicontrol-protocol/src/encoder.rs` | GPL-3.0-or-later, with provenance comment | Protocol behavior independently expressed from new-lg4ff at the pinned commit (GPL-2.0-or-later); condition scaling preserves behavior translated from DFGT Control at the pinned commit (MIT) |
| `crates/logicontrol-protocol/src/catalog.rs` | GPL-3.0-or-later, with provenance comment | Protocol behavior independently expressed from new-lg4ff at the pinned commit |
| `crates/logicontrol-ffb/logicontrol_ffb.def` | `SPDX-License-Identifier: MIT`, "Adapted from DFGT Control" | The provider DLL's export list |
| `crates/logicontrol-e2e/tests/loader.rs` | `SPDX-License-Identifier: MIT`, "Adapted from DFGT Control" | The COM ABI smoke test (load the DLL, resolve the exports, create the effect driver, run a lifecycle, unload) |
| `crates/logicontrol-e2e/tests/it/common/dll.rs` | `SPDX-License-Identifier: MIT`, "Adapted from DFGT Control" | The end-to-end tests' DLL loader (the same steps, shared by every end-to-end test) |

Every other source file carries `SPDX-License-Identifier: GPL-3.0-or-later`.

## Behavior by source

From new-lg4ff (independently expressed, no Linux driver code or structures
copied):

- the Driving Force GT, G27, G25 and Driving Force Pro revision matchers,
  presentations and preferred-mode switch commands (`catalog.rs`);
- the range commands: the shared `F8 81` command, and the Driving Force
  Pro's discrete 200°/900° sequence (`encoder.rs`). Intermediate Driving
  Force Pro ranges are deliberately not offered, because the Linux driver
  couples them to input-axis rescaling, which a non-interposing userspace
  design cannot perform;
- classic autocenter commands, native friction capability and the
  inertia-to-damper mapping (`encoder.rs`);
- the family-wide direct constant-force command `0x00` with the force byte
  in the selected slot's field (`encoder.rs`). There is no DFGT Control
  `0x08` variable-force encoder or fallback;
- the four-slot division (slot 0 software mix, slots 1 to 3 firmware
  conditions), class gains, effect timing and output backpressure, as
  expressed in `logicontrol-engine` and `logicontrol-runtime`. Condition
  class gain reduces saturation without changing coefficient slope.

From DFGT Control (MIT):

- the constant, spring, damper and friction report scaling and bit packing,
  translated into `encoder.rs` and checked against the shared golden vectors
  (`fixtures/legacy/golden_reports.json`, test
  `crates/logicontrol-protocol/tests/it/golden_reports.rs`);
- the DirectInput provider and COM/OEM registration design of the first
  implementation, from which the current provider (`logicontrol-ffb`) and
  registration data (`logicontrol-protocol` `provider_registry.rs`,
  `logicontrol-setup`) descend through the C++ provider and its
  development registration script;
- the export list and the COM ABI smoke test listed above.

The report bytes the Rust encoders produce are the bytes the .NET/C++
encoders produced; `fixtures/legacy/golden_reports.json` pins them.

When implementation is adapted closely from upstream code, add source-file
headers and `THIRD_PARTY_NOTICES.md` entries rather than relying on this
index alone.
