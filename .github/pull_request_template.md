<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

## What and why

## Checklist

- [ ] `tools/build/check.ps1` passes locally (CI runs the same script).
- [ ] No physical hardware was enumerated, opened or driven; tests use fakes (`AGENTS.md`).
- [ ] New or changed hardware behaviour is marked automated-test-only and listed in `docs/hardware-matrix.md`.
- [ ] New source files carry an SPDX identifier; borrowed code or protocol behaviour is recorded in `THIRD_PARTY_NOTICES.md` and `docs/protocol-sources.md`.
- [ ] New dependencies pass `cargo deny check` (licence compatible with GPL-3.0-or-later).
