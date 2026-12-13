# xe-pcode vision

`xe-pcode` is a research repository for Intel Arc fan control, not a fan driver.
Its target state is to document PCODE and fan register experiments on a
DG2-class card, archive the experimental probe source as evidence, and keep an
inert Rust kernel module that builds and logs without touching a GPU. It's for
kernel and driver developers continuing the investigation and deciding where fan
control belongs.

Today, the tracked `xe_pcode.rs` is still the Phase 15 write-on-load probe
(mapping BAR0 of the first Intel VGA device it finds and writing fan registers
during init), and both `flake.nix` and `module.nix` still configure
`boot.kernelModules = ["xe_pcode"]`. The sections below describe the intended
target design and distinguish tracked files from planned files not yet landed
on `trunk`.

## Problem

Users have no exposed fan controls on the Arc card. Writing fan registers from
a sidecar module is dangerous: it crosses the driver's power-management, reset
and locking boundaries, and kernel readback cannot prove a fan moved. A
write-on-load probe that returns a number is still a hazard: keep the findings
readable, move the loadable module to an inert build-only scaffold, and keep
claims separate from hardware capabilities.

## Principles

- **Inert by default (target state).** Once transitioned off the Phase 15 probe,
  the module should log one line, do no discovery, map no BAR, send no mailbox
  command and change no fan policy, and the NixOS module should install the
  artifact without autoloading it.
- **History is evidence, not code.** Preserve `kmd-reverse.txt` as evidence even
  though later findings contradict its claim that DG2 software fan control is
  impossible, and move the Phase 15 source into a non-built archive file
  (planned: `archive/phase15.rs.txt`) outside Kbuild once the inert scaffold
  lands.
- **Claims are bounded by what was measured.** A kernel readback value cannot
  establish physical actuation; representation limits and caller-supplied reset
  epochs are not board capabilities; Windows IPC request IDs and its 16:16
  fan-point layout are not the candidate PCODE 8:8 layout.
- **Ownership follows the driver boundary.** Prefer a maintained, applicable
  hwmon interface. Put missing transport inside the owning DRM driver's PM,
  lifetime, reset and locking model, not in a sidecar module.
- **Distinct things stay distinct.** Physical fans, tachometer channels and
  control domains have separate models. DG2 OEM shared-tach wiring is a
  documented case where an input can read zero while a fan spins.
- **Tests run offline.** Keep native tests for the two representations, signed
  bounds and reset-aware tach arithmetic outside Kbuild (planned:
  `research/protocol.rs`). Mock module evaluation is not kernel-build evidence.

## Scope

Tracked on `trunk`:

- `xe_pcode.rs`: currently the Phase 15 fan config register probe (target: an
  inert Rust-for-Linux module scaffold).
- `module.nix` and `flake.nix`: build and install through RustKernelix (currently
  configuring `boot.kernelModules = ["xe_pcode"]`; target: build-only
  installation with no autoload and no hardware action).
- `kmd-reverse.txt`: preserved experiment history.
- `Kbuild`/`Makefile`: out-of-tree build against an intended kernel's
  configuration.

Planned (not yet tracked):

- `archive/phase15.rs.txt`: byte-for-byte archive of the Phase 15 source outside
  Kbuild.
- `research/protocol.rs`: offline protocol models and tests for Windows IPC and
  candidate Xe fan-point representations.
- `tests/no-autoload.nix`: mock evaluation verifying both module entrypoints
  remain build-only without autoload.
- `README.md`: operator and contributor entry guide.

## Non-goals

- Providing a usable fan-control driver or shipping fan curves.
- Keeping mailbox commands, device BAR mappings, or register writes at load once
  the inert scaffold lands.
- Replacing work in the Xe DRM driver or the i915 hwmon interface.
- Treating a protocol model, a kernel readback, or a mock Nix evaluation as
  proof of physical actuation or of board support.
- Autoloading the module on any host in the target build-only state.

## Direction

Fifteen experiment phases cover the initial PCODE mailbox probe, fan RPM and
thermal analysis, KMD-informed probing, forcewake and writel tests, GuC SLPC
diagnostics, PCU fan register mapping, the PCODE `0x7D` fan command, THERMAL_INFO
and a full command map, then fan config register exploration.

The goal is to archive the write-on-load probes and keep this repository
build-only. Rather than starting another probe phase, identify the exact PCI
device/subsystem, firmware, running kernel and bound driver, prefer a maintained
hwmon interface, and implement missing transport inside the owning DRM driver.
The July v2 fan-table proposal is tracked as a source-review lead, not a
released fix.

## Place in the fleet

Canix tracks the repo in the atlas Simit updater list, and no canix module
imports it. The flake exposes `nixosModules.default` (which currently enables
autoload via `boot.kernelModules` until the planned build-only/no-autoload
transition lands).
