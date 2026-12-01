# xe-pcode vision

`xe-pcode` is a research repository for Intel Arc fan control, not a fan driver.
It documents PCODE and fan register experiments on a DG2-class card, archives
the experimental code as evidence, and keeps an inert Rust kernel module that
builds and logs without touching a GPU. It's for kernel and driver developers
continuing the investigation and deciding where fan control belongs.

## Problem

Users have no exposed fan controls on the Arc card. Writing fan registers from
a sidecar module is dangerous: it crosses the driver's power-management, reset
and locking boundaries, and kernel readback cannot prove a fan moved. A
write-on-load probe that returns a number is still a hazard: keep the findings
readable, the loadable module inert, and the claims separate from hardware
capabilities.

## Principles

- **Inert by default.** The module logs one line, does no discovery, maps no
  BAR, sends no mailbox command and changes no fan policy. The NixOS module
  installs the artifact without autoloading it.
- **History is evidence, not code.** `archive/phase15.rs.txt` preserves the
  Phase 15 source byte-for-byte outside the Kbuild source tree. Keep
  `kmd-reverse.txt` as evidence even though later findings contradict its claim
  that DG2 software fan control is impossible.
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
- **Tests run offline.** `research/protocol.rs` holds native tests for the two
  representations, signed bounds and reset-aware tach arithmetic deliberately
  outside Kbuild. Mock module evaluation is not kernel-build evidence.

## Scope

- `xe_pcode.rs`: the inert Rust-for-Linux module scaffold.
- `module.nix` and `flake.nix`: build and install through RustKernelix, with no
  autoload and no hardware action.
- `archive/phase15.rs.txt` and `kmd-reverse.txt`: preserved experiment history.
- `research/protocol.rs`: offline protocol models and tests for Windows IPC and
  candidate Xe fan-point representations.
- `tests/no-autoload.nix`: evaluates both module entrypoints with a mock
  builder and requires build-only integration.
- `Kbuild`/`Makefile`: out-of-tree build against an intended kernel's
  configuration.

## Non-goals

- Providing a usable fan-control driver or shipping fan curves.
- Sending mailbox commands, mapping device BARs, or writing registers at load.
- Replacing work in the Xe DRM driver or the i915 hwmon interface.
- Treating a protocol model, a kernel readback, or a mock Nix evaluation as
  proof of physical actuation or of board support.
- Autoloading the module on any host.

## Direction

Fifteen experiment phases cover the initial PCODE mailbox probe, fan RPM and
thermal analysis, KMD-informed probing, forcewake and writel tests, GuC SLPC
diagnostics, PCU fan register mapping, the PCODE `0x7D` fan command, THERMAL_INFO
and a full command map, then fan config register exploration.

The write-on-load probes are archived; research is build-only. Rather than
start another probe phase, follow the README: identify the exact PCI
device/subsystem, firmware, running kernel and bound driver. Prefer a
maintained hwmon interface and implement missing transport inside the owning
DRM driver. The July v2 fan-table proposal is tracked as a source-review lead,
not a released fix.

## Place in the fleet

The README shows how to evaluate `tests/no-autoload.nix` using the guarded
`canix repo eval` route. Canix tracks the repo in the atlas Simit updater list,
but no canix module imports it. The flake exposes only `nixosModules.default`
for build-only installation.
