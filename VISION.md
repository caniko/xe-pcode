# xe-pcode vision

`xe-pcode` is a research repository for Intel Arc fan control, not a fan driver.
It records what was learned probing PCODE and fan registers on a DG2-class card,
keeps that experimental code as archived evidence, and maintains an inert Rust
kernel module that builds and logs but never touches a GPU. The intended reader
is someone continuing the investigation: a kernel or driver developer deciding
where fan control should actually live.

## Problem

An Arc card's fan behaviour is not exposed in a way a user can control, and the
obvious experiments are dangerous: writing fan registers from a sidecar module
crosses driver power-management, reset and locking boundaries, and a kernel
readback cannot prove a physical fan moved. The temptation is to keep a
write-on-load probe around because it once produced a number. This repository
exists to keep the findings without keeping the hazard: the history stays
readable, the loadable module stays inert, and the claims stay separated from
the capabilities of the hardware.

## Principles

- **Inert by default.** The module logs one line, does no discovery, maps no
  BAR, sends no mailbox command and changes no fan policy. The NixOS module
  installs the artifact without autoloading it.
- **History is evidence, not code.** `archive/phase15.rs.txt` preserves the
  Phase 15 source byte-for-byte outside the Kbuild source tree;
  `kmd-reverse.txt` is kept as historical evidence even though later findings
  contradict its claim that DG2 software fan control is impossible.
- **Claims are bounded by what was measured.** A kernel readback value cannot
  establish physical actuation; representation limits and caller-supplied reset
  epochs are not board capabilities; Windows IPC request IDs and its 16:16
  fan-point layout are not the candidate PCODE 8:8 layout.
- **Ownership follows the driver boundary.** Missing transport belongs inside
  the owning DRM driver's PM, lifetime, reset and locking model, not in a
  sidecar module; a maintained applicable hwmon interface is preferred first.
- **Distinct things stay distinct.** Physical fans, tachometer channels and
  control domains are modelled separately, and DG2 OEM shared-tach wiring is
  treated as a documented case where an input can read zero while a fan spins.
- **Tests run offline.** `research/protocol.rs` holds native tests for the two
  representations, signed bounds and reset-aware tach arithmetic, deliberately
  outside Kbuild; a mock module evaluation is never treated as kernel-build
  evidence.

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

- Being a usable fan-control driver, or shipping fan curves.
- Sending mailbox commands, mapping device BARs, or writing registers at load.
- Replacing work in the Xe DRM driver or the i915 hwmon interface.
- Treating a protocol model, a kernel readback, or a mock Nix evaluation as
  proof of physical actuation or of board support.
- Autoloading the module on any host.

## Direction

The repository records fifteen experiment phases, from the first PCODE mailbox
probe through fan RPM and thermal analysis, KMD-informed probing, forcewake and
writel tests, GuC SLPC diagnostics, PCU fan register mapping, the PCODE `0x7D`
fan command, THERMAL_INFO and a full command map, ending with a fan config
register exploration. The current direction is the opposite of another probe
phase: write-on-load probes are archived, research is build-only, and the next
step named by the README is to resolve the exact PCI device/subsystem, firmware,
running kernel and bound driver, prefer a maintained hwmon interface, and
implement any missing transport inside the owning DRM driver. The July v2
fan-table proposal is tracked as a source-review lead, not a released fix.

## Place in the fleet

The README documents evaluating `tests/no-autoload.nix` through canix's guarded
`canix repo eval` route, and canix tracks the repository in the atlas Simit
updater list; no canix module imports it, and the flake exposes only
`nixosModules.default` for build-only installation.
