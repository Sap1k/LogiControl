# Third-party notices

LogiControl is licensed under GPL-3.0-or-later (see `LICENSE` and
`COPYING`). This file lists code and protocol behavior that come from other
projects. `docs/protocol-sources.md` gives the full index with the files
where each provenance is recorded.

The license texts of the Rust crates linked into the release binaries are
not listed here. They are generated into `THIRD_PARTY_LICENSES.html`, which
ships in every release zip.

## DFGT Control

Project: <https://github.com/tears-mysthrala/dfgt-control>, commit
`426d7007a1d40e4d2de5c5873959620f9066ec1c`. Licensed under the MIT License;
the license text, with its copyright notice, is reproduced in
`third_party/dfgt-control/LICENSE`.

Files in this repository adapted from DFGT Control, which keep
`SPDX-License-Identifier: MIT` and an "Adapted from DFGT Control" line:

- `crates/logicontrol-ffb/logicontrol_ffb.def`: the provider DLL's export
  list;
- `crates/logicontrol-e2e/tests/loader.rs`: the COM ABI smoke test;
- `crates/logicontrol-e2e/tests/it/common/dll.rs`: the end-to-end tests'
  DLL loader, which performs the same steps.

Behavior translated from DFGT Control, covered by this notice:

- the constant, spring, damper and friction report scaling and bit packing
  in `crates/logicontrol-protocol/src/encoder.rs`, checked against the shared
  golden vectors;
- the design of the DirectInput effect provider and its COM/OEM
  registration. LogiControl's first implementation adapted DFGT Control's
  provider; the Rust provider (`crates/logicontrol-ffb`) and the
  registration data (`crates/logicontrol-protocol/src/provider_registry.rs`,
  `crates/logicontrol-setup`) are rewrites of that implementation.

DFGT Control's native agent, UI, profiles, device discovery and driver-stack
migration scripts were never imported.

## new-lg4ff

Project: <https://github.com/berarma/new-lg4ff>, commit
`2092db19f7b40854e0427a1b2e39eda9f8d0c3cd`. `hid-lg4ff.c` is licensed
GPL-2.0-or-later.

No code or Linux driver structures were copied. The following behavior was
studied from that source and independently expressed:

- the Driving Force GT, G27, G25 and Driving Force Pro revision matchers,
  presentations, mode-switch commands, steering-range strategies,
  autocenter, friction capability and common four-slot report behavior
  (`crates/logicontrol-protocol/src/catalog.rs` and `encoder.rs`, whose
  headers record this provenance);
- the family-wide direct constant-force command `0x00`;
- the software/condition slot division, class gains, native friction,
  inertia mapping, effect timing and output backpressure expressed in
  `crates/logicontrol-engine` and `crates/logicontrol-runtime`.

## Other references

lg4ff_userspace, OpenG27, WheelEmulator and xinput-ffb-driver were consulted
as references (see `docs/protocol-sources.md`). No code from them is in this
repository.

When source is imported, this file must be updated in the same change with
the exact upstream project, commit, files, copyright notice, license, and
nature of the reuse.
