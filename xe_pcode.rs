// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU fan control — Phase 12: PCODE 0x7D with non-zero DATA0.
//!
//! Discovery: xe driver defines FAN_SPEED_CONTROL = 0x7D with FSC_READ_NUM_FANS = 0x4.
//! DG2's PCODE doesn't even return correct fan count (driver hardcodes 2).
//! But the Windows KMD uses UNDOCUMENTED write subcmds with DATA0 payloads!
//!
//! KmdSysman Requests::Fans enum (abstract IPC request IDs):
//!   0 = NumFanDomains, 1 = MaxFanControlPointsSupported,
//!   2 = MaxFanSpeedSupported, 3 = CurrentNumOfControlPoints,
//!   4 = CurrentFanPoint, 5 = CurrentFanSpeed,
//!   6 = SupportedFanModeCapabilities, 7 = CurrentFanMode,
//!   8 = CurrentFanIndex
//!
//! Fan points packed as: DATA0 = (speed_percent << 16) | temp_celsius
//!
//! Previous scans sent DATA0=0 for all subcmds, which may have been treated as
//! no-op reads returning zeros. This time we send REAL data.

use kernel::bindings;
use kernel::prelude::*;

const PCODE_MAILBOX: usize = 0x13_8124;
const PCODE_DATA0: usize = 0x13_8128;
const PCODE_DATA1: usize = 0x13_812C;

const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;
const PKG_TEMP_DG2: usize = 0x14_5978;
const MMIO_MAP_SIZE: usize = 0x14_6000;

const PCI_VENDOR_INTEL: u16 = 0x8086;
const PCI_CLASS_VGA: u32 = 0x03_0000;

module! {
    type: XePcode,
    name: "xe_pcode",
    authors: ["caniko"],
    description: "Intel Arc GPU fan control (Phase 12 — PCODE 0x7D with DATA0 payloads)",
    license: "GPL",
}

unsafe fn mmio_read32(base: *mut core::ffi::c_void, offset: usize) -> u32 {
    unsafe { bindings::readl(base.byte_add(offset)) }
}

unsafe fn mmio_write32(base: *mut core::ffi::c_void, offset: usize, val: u32) {
    unsafe { bindings::writel(val, base.byte_add(offset)) };
}

unsafe fn pcode_send(
    base: *mut core::ffi::c_void,
    cmd: u8, subcmd: u8, param2: u16,
    data0: u32, data1: u32,
) -> (u32, u32, u8) {
    let command = 0x8000_0000u32
        | ((param2 as u32) << 16)
        | ((subcmd as u32) << 8)
        | (cmd as u32);
    unsafe {
        mmio_write32(base, PCODE_DATA0, data0);
        mmio_write32(base, PCODE_DATA1, data1);
        mmio_write32(base, PCODE_MAILBOX, command);
    }
    for _ in 0..1000 {
        unsafe { bindings::udelay(10) };
        let status = unsafe { mmio_read32(base, PCODE_MAILBOX) };
        if status & 0x8000_0000 == 0 {
            let err = (status & 0xFF) as u8;
            let d0 = unsafe { mmio_read32(base, PCODE_DATA0) };
            let d1 = unsafe { mmio_read32(base, PCODE_DATA1) };
            return (d0, d1, err);
        }
    }
    (0, 0, 0xFF)
}

unsafe fn measure_fans(base: *mut core::ffi::c_void, label: &str) {
    let s1_f1 = unsafe { mmio_read32(base, FAN_1_BASE) };
    let s1_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
    unsafe { bindings::msleep(500) };
    let s2_f1 = unsafe { mmio_read32(base, FAN_1_BASE) };
    let s2_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
    let d_f1 = s2_f1.wrapping_sub(s1_f1) as u64;
    let d_f2 = s2_f2.wrapping_sub(s1_f2) as u64;
    let rpm_f1 = if d_f1 > 0 { d_f1 * 60_000 / (2 * 500) } else { 0 };
    let rpm_f2 = if d_f2 > 0 { d_f2 * 60_000 / (2 * 500) } else { 0 };
    let temp = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
    pr_info!("  [{}] Fan1={} Fan2={} GPU={}C\n", label, rpm_f1, rpm_f2, temp);
}

// ---------------------------------------------------------------------------
// Phase 12A: PCODE 0x7D read queries with DATA0=0 (re-verify baseline)
// Also try subcmds 0-15 — previous scan showed all ok+zeros
// ---------------------------------------------------------------------------

unsafe fn phase_12a(base: *mut core::ffi::c_void) {
    pr_info!("=== 12A: PCODE 0x7D baseline reads (subcmds 0-15, DATA0=0) ===\n");

    for subcmd in 0u8..=15 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, subcmd, 0, 0, 0) };
        pr_info!("  0x7D sub={:#04x} p2=0 d0in=0 → s={:#04x} d0={:#010x} d1={:#010x}\n",
                 subcmd, s, d0, d1);
    }

    // Also try with param2 (fan index) = 1
    pr_info!("--- Same with param2=1 (fan index 1) ---\n");
    for subcmd in 0u8..=15 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, subcmd, 1, 0, 0) };
        if s != 0 || d0 != 0 || d1 != 0 {
            pr_info!("  0x7D sub={:#04x} p2=1 → s={:#04x} d0={:#010x} d1={:#010x}\n",
                     subcmd, s, d0, d1);
        }
    }

    pr_info!("=== 12A end ===\n");
}

// ---------------------------------------------------------------------------
// Phase 12B: PCODE 0x7D with non-zero DATA0 — try to SET fan speed
// Try subcmds 0-15 with DATA0 = 100 (100% speed or 100 as raw value)
// ---------------------------------------------------------------------------

unsafe fn phase_12b(base: *mut core::ffi::c_void) {
    pr_info!("=== 12B: PCODE 0x7D with DATA0 payloads (fan speed writes) ===\n");
    unsafe { measure_fans(base, "12B-baseline") };

    // Strategy 1: Simple percentage values
    // Try each subcmd with DATA0 = 100 (could mean 100% fan speed)
    pr_info!("--- Strategy 1: subcmds 0-15 with DATA0=100 ---\n");
    for subcmd in 0u8..=15 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, subcmd, 0, 100, 0) };
        pr_info!("  0x7D sub={:#04x} d0in=100 → s={:#04x} d0={:#010x} d1={:#010x}\n",
                 subcmd, s, d0, d1);
    }
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after strat1") };

    // Strategy 2: Packed fan point format {speed%:16, temp:16}
    // DATA0 = (100 << 16) | 30 = 0x0064001E = 100% at 30°C
    let fan_point_100 = (100u32 << 16) | 30;
    pr_info!("--- Strategy 2: packed fan point DATA0={:#010x} (100%@30C) ---\n", fan_point_100);
    for subcmd in 0u8..=15 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, subcmd, 0, fan_point_100, 0) };
        if s != 0 || d0 != 0 || d1 != 0 {
            pr_info!("  0x7D sub={:#04x} → s={:#04x} d0={:#010x} d1={:#010x}\n",
                     subcmd, s, d0, d1);
        }
    }
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after strat2") };

    // Strategy 3: Reversed packing {temp:16, speed%:16}
    // DATA0 = (30 << 16) | 100 = 0x001E0064
    let fan_point_rev = (30u32 << 16) | 100;
    pr_info!("--- Strategy 3: reversed fan point DATA0={:#010x} (30C@100%) ---\n", fan_point_rev);
    for subcmd in 0u8..=15 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, subcmd, 0, fan_point_rev, 0) };
        if s != 0 || d0 != 0 || d1 != 0 {
            pr_info!("  0x7D sub={:#04x} → s={:#04x} d0={:#010x} d1={:#010x}\n",
                     subcmd, s, d0, d1);
        }
    }
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after strat3") };

    pr_info!("=== 12B end ===\n");
}

// ---------------------------------------------------------------------------
// Phase 12C: KmdSysman protocol simulation
// Replicate the exact sequence the Windows driver uses to set a fan curve
// ---------------------------------------------------------------------------

unsafe fn phase_12c(base: *mut core::ffi::c_void) {
    pr_info!("=== 12C: KmdSysman fan protocol simulation ===\n");
    unsafe { measure_fans(base, "12C-baseline") };

    // The Windows Level Zero code does this sequence for setSpeedTableMode:
    //   1. Set CurrentFanIndex = 0 (select fan 0)       → subcmd=8, DATA0=0
    //   2. Set CurrentNumOfControlPoints = N             → subcmd=3, DATA0=N
    //   3. For each point: Set CurrentFanPoint = packed  → subcmd=4, DATA0=packed
    //
    // For setFixedSpeedMode:
    //   1. Set CurrentFanMode = FIXED (1?)               → subcmd=7, DATA0=1
    //   2. Set CurrentFanSpeed = percent                 → subcmd=5, DATA0=percent

    // === Attempt A: Fixed speed mode to 100% ===
    pr_info!("--- Attempt A: Fixed speed mode (100%) ---\n");

    // Select fan 0
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 8, 0, 0, 0) };
    pr_info!("  SetFanIndex=0: s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Set mode to FIXED (try mode=1)
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 7, 0, 1, 0) };
    pr_info!("  SetFanMode=FIXED(1): s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Set speed to 100%
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 5, 0, 100, 0) };
    pr_info!("  SetFanSpeed=100: s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    unsafe { bindings::msleep(5000) };
    unsafe { measure_fans(base, "after fixed 100%") };

    // === Attempt B: Table mode — single point at 30°C=100% ===
    pr_info!("--- Attempt B: Table mode (1 point: 30C=100%) ---\n");

    // Select fan 0
    unsafe { pcode_send(base, 0x7D, 8, 0, 0, 0) };

    // Set num control points = 1
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 3, 0, 1, 0) };
    pr_info!("  SetNumPoints=1: s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Set fan point: 30°C = 100% — packed as (speed << 16) | temp
    let point = (100u32 << 16) | 30;
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 4, 0, point, 0) };
    pr_info!("  SetFanPoint({:#010x}): s={:#04x} d0={:#010x} d1={:#010x}\n", point, s, d0, d1);

    unsafe { bindings::msleep(5000) };
    unsafe { measure_fans(base, "after table 30C=100%") };

    // === Attempt C: Same but with param2 as fan index ===
    pr_info!("--- Attempt C: Using param2 as fan index ---\n");

    // Fan 0 via param2
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 7, 0, 1, 0) };
    pr_info!("  p2=0 SetMode=1: s={:#04x}\n", s);
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 5, 0, 100, 0) };
    pr_info!("  p2=0 SetSpeed=100: s={:#04x}\n", s);

    // Fan 1 via param2
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 7, 1, 1, 0) };
    pr_info!("  p2=1 SetMode=1: s={:#04x}\n", s);
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 5, 1, 100, 0) };
    pr_info!("  p2=1 SetSpeed=100: s={:#04x}\n", s);

    unsafe { bindings::msleep(5000) };
    unsafe { measure_fans(base, "after param2 fan control") };

    // === Attempt D: Reset to default ===
    pr_info!("--- Attempt D: Reset to default (0 control points) ---\n");

    // Windows code: setting CurrentNumOfControlPoints to 0 = revert to default
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 3, 0, 0, 0) };
    pr_info!("  SetNumPoints=0: s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Also try setting mode to DEFAULT (0)
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 7, 0, 0, 0) };
    pr_info!("  SetMode=DEFAULT(0): s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    unsafe { bindings::msleep(5000) };
    unsafe { measure_fans(base, "after default reset") };

    pr_info!("=== 12C end ===\n");
}

// ---------------------------------------------------------------------------
// Phase 12D: Scan fan block registers (0x30 bytes per fan)
// Read all offsets within each fan block, then try writing duty cycle
// ---------------------------------------------------------------------------

unsafe fn phase_12d(base: *mut core::ffi::c_void) {
    pr_info!("=== 12D: Fan block register dump + write tests ===\n");
    unsafe { measure_fans(base, "12D-baseline") };

    // Dump all 48 bytes (12 dwords) of each fan block
    pr_info!("--- Fan 1 block (0x138140-0x13816F) ---\n");
    for off in (0..0x30).step_by(4) {
        let addr = FAN_1_BASE + off;
        let val = unsafe { mmio_read32(base, addr) };
        pr_info!("  +{:#04x} ({:#08x}) = {:#010x}\n", off, addr, val);
    }

    pr_info!("--- Fan 2 block (0x138170-0x13819F) ---\n");
    for off in (0..0x30).step_by(4) {
        let addr = FAN_2_BASE + off;
        let val = unsafe { mmio_read32(base, addr) };
        pr_info!("  +{:#04x} ({:#08x}) = {:#010x}\n", off, addr, val);
    }

    // Also dump the gap between PCODE mailbox and fan block
    pr_info!("--- Gap registers (0x138130-0x13813F) ---\n");
    for off in (0x13_8130usize..=0x13_813C).step_by(4) {
        let val = unsafe { mmio_read32(base, off) };
        pr_info!("  {:#08x} = {:#010x}\n", off, val);
    }

    // Also check PCODE scratch registers — the PCODE firmware might store
    // fan configuration in scratch registers
    pr_info!("--- PCODE scratch registers (0x138320-0x13833C) ---\n");
    for i in 0u32..=7 {
        let addr = 0x13_8320 + (i as usize * 4);
        let val = unsafe { mmio_read32(base, addr) };
        if val != 0 {
            pr_info!("  SCRATCH[{}] ({:#08x}) = {:#010x}\n", i, addr, val);
        }
    }

    pr_info!("=== 12D end ===\n");
}

// ---------------------------------------------------------------------------
// Phase 12E: Try DATA0 with different bit patterns for 0x7D
// The PCODE firmware may expect a specific encoding we haven't tried
// ---------------------------------------------------------------------------

unsafe fn phase_12e(base: *mut core::ffi::c_void) {
    pr_info!("=== 12E: PCODE 0x7D exotic DATA0 patterns ===\n");
    unsafe { measure_fans(base, "12E-baseline") };

    // Pattern 1: PWM duty cycle as 8-bit (0-255 range, 255=100%)
    pr_info!("--- Pattern 1: 8-bit PWM duty (255=max) ---\n");
    for subcmd in 0u8..=15 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, subcmd, 0, 255, 0) };
        if s != 0 || d0 != 0 || d1 != 0 {
            pr_info!("  sub={:#04x} d0in=255 → s={:#04x} d0={:#010x} d1={:#010x}\n",
                     subcmd, s, d0, d1);
        }
    }
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after 8bit PWM 255") };

    // Pattern 2: 16-bit PWM (0-65535 range)
    pr_info!("--- Pattern 2: 16-bit PWM (0xFFFF=max) ---\n");
    for subcmd in 0u8..=3 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, subcmd, 0, 0xFFFF, 0) };
        pr_info!("  sub={:#04x} d0in=0xFFFF → s={:#04x} d0={:#010x} d1={:#010x}\n",
                 subcmd, s, d0, d1);
    }
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after 16bit PWM 0xFFFF") };

    // Pattern 3: DATA0 as RPM value (try 3000 RPM)
    pr_info!("--- Pattern 3: DATA0 as RPM (3000) ---\n");
    for subcmd in 0u8..=8 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, subcmd, 0, 3000, 0) };
        if s != 0 || d0 != 0 || d1 != 0 {
            pr_info!("  sub={:#04x} d0in=3000 → s={:#04x} d0={:#010x}\n", subcmd, s, d0);
        }
    }
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after RPM 3000") };

    // Pattern 4: Both DATA0 and DATA1 set
    pr_info!("--- Pattern 4: DATA0=100 DATA1=100 (both channels) ---\n");
    for subcmd in 0u8..=8 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, subcmd, 0, 100, 100) };
        if s != 0 || d0 != 0 || d1 != 0 {
            pr_info!("  sub={:#04x} d0/d1=100 → s={:#04x} d0={:#010x} d1={:#010x}\n",
                     subcmd, s, d0, d1);
        }
    }
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after dual channel") };

    // Pattern 5: Windows KMD init writes — 0x80008000 to fan config reg
    // This is what the KMD does during fan init (from reverse engineering)
    pr_info!("--- Pattern 5: KMD init config (0x80008000) ---\n");
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 0, 0, 0x8000_8000, 0) };
    pr_info!("  sub=0 d0in=0x80008000 → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);
    let (d0, d1, s) = unsafe { pcode_send(base, 0x7D, 1, 0, 0x8000_8000, 0) };
    pr_info!("  sub=1 d0in=0x80008000 → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after KMD init pattern") };

    pr_info!("=== 12E end ===\n");
}

// ---------------------------------------------------------------------------
// Phase 12F: Direct write to fan block internal registers
// The 0x30-byte fan block has undocumented registers at offsets +08, +0C, +10
// which might be PWM duty cycle registers managed by PCODE
// ---------------------------------------------------------------------------

unsafe fn phase_12f(base: *mut core::ffi::c_void) {
    pr_info!("=== 12F: Direct fan block register writes ===\n");
    unsafe { measure_fans(base, "12F-baseline") };

    // Save original values
    let orig_08 = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    let orig_0c = unsafe { mmio_read32(base, FAN_1_BASE + 0x0C) };
    let orig_10 = unsafe { mmio_read32(base, FAN_1_BASE + 0x10) };
    let orig_14 = unsafe { mmio_read32(base, FAN_1_BASE + 0x14) };
    pr_info!("  Fan1 originals: +08={:#010x} +0C={:#010x} +10={:#010x} +14={:#010x}\n",
             orig_08, orig_0c, orig_10, orig_14);

    // Try writing PWM duty cycle to +08 (was 0xFF in Phase 3)
    pr_info!("--- Write 0x00 to +08 (try to stop fan) ---\n");
    unsafe { mmio_write32(base, FAN_1_BASE + 0x08, 0x00) };
    let readback = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    pr_info!("  +08 readback: {:#010x}\n", readback);
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after +08=0x00") };

    // Try writing 0xFF to +08 (max duty)
    pr_info!("--- Write 0xFF to +08 (try max duty) ---\n");
    unsafe { mmio_write32(base, FAN_1_BASE + 0x08, 0xFF) };
    let readback = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    pr_info!("  +08 readback: {:#010x}\n", readback);
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after +08=0xFF") };

    // Try +10 as duty cycle register
    pr_info!("--- Write 0xFF to +10 ---\n");
    unsafe { mmio_write32(base, FAN_1_BASE + 0x10, 0xFF) };
    let readback = unsafe { mmio_read32(base, FAN_1_BASE + 0x10) };
    pr_info!("  +10 readback: {:#010x}\n", readback);
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after +10=0xFF") };

    // Try +14 as duty cycle register
    pr_info!("--- Write 0xFF to +14 ---\n");
    unsafe { mmio_write32(base, FAN_1_BASE + 0x14, 0xFF) };
    let readback = unsafe { mmio_read32(base, FAN_1_BASE + 0x14) };
    pr_info!("  +14 readback: {:#010x}\n", readback);
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after +14=0xFF") };

    // Try +1C as duty cycle register
    pr_info!("--- Write 0xFF to +1C ---\n");
    unsafe { mmio_write32(base, FAN_1_BASE + 0x1C, 0xFF) };
    let readback = unsafe { mmio_read32(base, FAN_1_BASE + 0x1C) };
    pr_info!("  +1C readback: {:#010x}\n", readback);
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after +1C=0xFF") };

    // Restore originals
    pr_info!("--- Restoring original values ---\n");
    unsafe {
        mmio_write32(base, FAN_1_BASE + 0x08, orig_08);
        mmio_write32(base, FAN_1_BASE + 0x0C, orig_0c);
        mmio_write32(base, FAN_1_BASE + 0x10, orig_10);
        mmio_write32(base, FAN_1_BASE + 0x14, orig_14);
        mmio_write32(base, FAN_1_BASE + 0x1C, 0);
    }
    unsafe { bindings::msleep(3000) };
    unsafe { measure_fans(base, "after restore") };

    pr_info!("=== 12F end ===\n");
}

// ---------------------------------------------------------------------------
// Module lifecycle
// ---------------------------------------------------------------------------

struct XePcode {
    mmio_base: *mut core::ffi::c_void,
}

unsafe impl Send for XePcode {}
unsafe impl Sync for XePcode {}

impl kernel::Module for XePcode {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        pr_info!("loading — Phase 12: PCODE 0x7D with DATA0 payloads\n");

        let pdev = unsafe { bindings::pci_get_class(PCI_CLASS_VGA, core::ptr::null_mut()) };
        let mut dev = pdev;
        let mut found_dev: *mut bindings::pci_dev = core::ptr::null_mut();
        while !dev.is_null() {
            if unsafe { (*dev).vendor } == PCI_VENDOR_INTEL {
                found_dev = dev;
                break;
            }
            dev = unsafe { bindings::pci_get_class(PCI_CLASS_VGA, dev) };
        }
        if found_dev.is_null() {
            pr_err!("no Intel VGA device found\n");
            return Err(ENODEV);
        }

        let device_id = unsafe { (*found_dev).device };
        pr_info!("Intel GPU {:#06x}:{:#06x}\n", PCI_VENDOR_INTEL, device_id);

        let bar0_start = unsafe { (*found_dev).resource[0].start };
        let bar0_end = unsafe { (*found_dev).resource[0].end };
        let bar0_len = (bar0_end - bar0_start + 1) as usize;
        if bar0_len < MMIO_MAP_SIZE {
            pr_err!("BAR0 too small\n");
            unsafe { bindings::pci_dev_put(found_dev) };
            return Err(ENOMEM);
        }
        unsafe { bindings::pci_dev_put(found_dev) };

        let mmio_base = unsafe { bindings::ioremap(bar0_start, MMIO_MAP_SIZE) };
        if mmio_base.is_null() {
            pr_err!("ioremap failed\n");
            return Err(ENOMEM);
        }

        pr_info!("MMIO mapped at {:p}\n", mmio_base);
        unsafe { measure_fans(mmio_base, "baseline") };

        unsafe { phase_12a(mmio_base) };
        unsafe { phase_12b(mmio_base) };
        unsafe { phase_12c(mmio_base) };
        unsafe { phase_12d(mmio_base) };
        unsafe { phase_12e(mmio_base) };
        unsafe { phase_12f(mmio_base) };

        Ok(XePcode { mmio_base })
    }
}

impl Drop for XePcode {
    fn drop(&mut self) {
        if !self.mmio_base.is_null() {
            unsafe { bindings::iounmap(self.mmio_base) };
        }
        pr_info!("unloaded\n");
    }
}
