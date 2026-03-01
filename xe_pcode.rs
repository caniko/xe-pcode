// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU fan control — Phase 10: Comprehensive PCODE discovery.
//!
//! Key finding: Intel Arc Control fan curves WORK on A770 on Windows via
//! IGCL → Level Zero → KmdSysman (D3DKMTEscape) → PCODE 0x7D.
//! The KmdSysman protocol sends fan table points as packed {temp:16, speed%:16}.
//! We only probed subcmds 0x00-0x08 before — need to scan ALL 256.
//!
//! Experiment 10A: Full PCODE 0x7D subcmd scan (0x00-0xFF)
//! Experiment 10B: Reproduce Phase 8 ramp-up (positive control)
//! Experiment 10C: Isolate +18/+20 register writes
//! Experiment 10D: KmdSysman-style fan table programming via PCODE

use kernel::bindings;
use kernel::prelude::*;

// ---------------------------------------------------------------------------
// PCODE mailbox registers
// ---------------------------------------------------------------------------

const PCODE_MAILBOX: usize = 0x13_8124;
const PCODE_DATA0: usize = 0x13_8128;
const PCODE_DATA1: usize = 0x13_812C;

// PCODE commands
const FAN_SPEED_CONTROL: u8 = 0x7D;
const THERMAL_INFO: u8 = 0x07;

// ---------------------------------------------------------------------------
// Fan MMIO registers (PCU area)
// ---------------------------------------------------------------------------

const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;

// Thermal
const PKG_TEMP_DG2: usize = 0x14_5978;
const MMIO_MAP_SIZE: usize = 0x14_6000;

// PCI
const PCI_VENDOR_INTEL: u16 = 0x8086;
const PCI_CLASS_VGA: u32 = 0x03_0000;

module! {
    type: XePcode,
    name: "xe_pcode",
    authors: ["caniko"],
    description: "Intel Arc GPU fan control (Phase 10 — comprehensive PCODE discovery)",
    license: "GPL",
}

// ---------------------------------------------------------------------------
// MMIO helpers
// ---------------------------------------------------------------------------

unsafe fn mmio_read32(base: *mut core::ffi::c_void, offset: usize) -> u32 {
    let ptr = unsafe { base.byte_add(offset) };
    unsafe { bindings::readl(ptr) }
}

unsafe fn mmio_write32(base: *mut core::ffi::c_void, offset: usize, val: u32) {
    let ptr = unsafe { base.byte_add(offset) };
    unsafe { bindings::writel(val, ptr) };
}

// ---------------------------------------------------------------------------
// PCODE mailbox helper
// ---------------------------------------------------------------------------

/// Send PCODE command. Returns (DATA0, DATA1, mailbox_status_byte).
/// status_byte: 0 = success, non-zero = error code.
unsafe fn pcode_send(
    base: *mut core::ffi::c_void,
    cmd: u8,
    subcmd: u8,
    param2: u16,
    data0: u32,
    data1: u32,
) -> (u32, u32, u8) {
    let command = 0x8000_0000u32
        | ((param2 as u32) << 16)
        | ((subcmd as u32) << 8)
        | (cmd as u32);

    unsafe { mmio_write32(base, PCODE_DATA0, data0) };
    unsafe { mmio_write32(base, PCODE_DATA1, data1) };
    unsafe { mmio_write32(base, PCODE_MAILBOX, command) };

    // Poll for completion (bit 31 clears), timeout ~10ms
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
    // Timeout
    (0, 0, 0xFF)
}

// ---------------------------------------------------------------------------
// Measurement
// ---------------------------------------------------------------------------

unsafe fn measure_fans(base: *mut core::ffi::c_void, label: &str) -> (u64, u64) {
    let s1_f1 = unsafe { mmio_read32(base, FAN_1_BASE) };
    let s1_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
    let t1 = unsafe { bindings::ktime_get() };

    unsafe { bindings::msleep(500) };

    let s2_f1 = unsafe { mmio_read32(base, FAN_1_BASE) };
    let s2_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
    let t2 = unsafe { bindings::ktime_get() };
    let elapsed = ((t2 - t1) / 1_000_000) as u64;

    let d_f1 = s2_f1.wrapping_sub(s1_f1);
    let d_f2 = s2_f2.wrapping_sub(s1_f2);
    let rpm_f1 = if elapsed > 0 && d_f1 > 0 { (d_f1 as u64) * 60_000 / (2 * elapsed) } else { 0 };
    let rpm_f2 = if elapsed > 0 && d_f2 > 0 { (d_f2 as u64) * 60_000 / (2 * elapsed) } else { 0 };

    let temp = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
    pr_info!("  [{}] Fan1={} RPM  Fan2={} RPM  GPU={}C\n", label, rpm_f1, rpm_f2, temp);
    (rpm_f1, rpm_f2)
}

// ---------------------------------------------------------------------------
// Experiment 10A: Full PCODE 0x7D subcmd scan (0x00-0xFF)
// ---------------------------------------------------------------------------

unsafe fn experiment_10a(base: *mut core::ffi::c_void) {
    pr_info!("=== 10A: Full PCODE 0x7D subcmd scan (0x00-0xFF) ===\n");

    // Scan all 256 subcmds with DATA0=0, DATA1=0
    // Log: subcmd, status, d0, d1
    // Group results: which return ok(0), which return errors, which timeout
    let mut ok_count = 0u32;
    let mut err_count = 0u32;
    let mut timeout_count = 0u32;

    for subcmd in 0x00u16..=0xFF {
        let (d0, d1, status) = unsafe {
            pcode_send(base, FAN_SPEED_CONTROL, subcmd as u8, 0, 0, 0)
        };

        if status == 0xFF {
            timeout_count += 1;
            pr_info!("  sub={:#04x} TIMEOUT\n", subcmd);
        } else if status != 0 {
            err_count += 1;
            pr_info!("  sub={:#04x} ERR={:#04x} d0={:#010x} d1={:#010x}\n",
                     subcmd, status, d0, d1);
        } else if d0 != 0 || d1 != 0 {
            ok_count += 1;
            pr_info!("  sub={:#04x} OK d0={:#010x} d1={:#010x} *** NON-ZERO ***\n",
                     subcmd, d0, d1);
        } else {
            ok_count += 1;
            // Don't log zero-return OK (too verbose) — just count
        }
    }

    pr_info!("  Summary: ok={} (all returned zero data)  err={}  timeout={}\n",
             ok_count, err_count, timeout_count);

    // Now scan with DATA0=1 for any subcmds that returned errors
    // (errors might mean "needs specific input")
    pr_info!("--- Retry error subcmds with DATA0=1 ---\n");
    for subcmd in 0x00u16..=0xFF {
        let (_, _, status) = unsafe {
            pcode_send(base, FAN_SPEED_CONTROL, subcmd as u8, 0, 0, 0)
        };
        if status != 0 && status != 0xFF {
            let (d0, d1, s2) = unsafe {
                pcode_send(base, FAN_SPEED_CONTROL, subcmd as u8, 0, 1, 0)
            };
            pr_info!("  sub={:#04x} DATA0=1 → status={:#04x} d0={:#010x} d1={:#010x}\n",
                     subcmd, s2, d0, d1);
        }
    }

    pr_info!("=== 10A end ===\n");
}

// ---------------------------------------------------------------------------
// Experiment 10B: Reproduce Phase 8 ramp-up
// ---------------------------------------------------------------------------

unsafe fn experiment_10b(base: *mut core::ffi::c_void) {
    pr_info!("=== 10B: Reproduce Phase 8 ramp-up (positive control) ===\n");

    unsafe { measure_fans(base, "10B-baseline") };

    // Replay Phase 8 Experiment A: rapid-fire PCODE scan
    pr_info!("--- Rapid-fire THERMAL_INFO scan ---\n");
    for subcmd in 0x04u8..=0x0F {
        for data0 in [0u32, 1, 2] {
            unsafe { pcode_send(base, THERMAL_INFO, subcmd, 0, data0, 0) };
        }
    }

    pr_info!("--- Rapid-fire FSC scan ---\n");
    let data0_vals: [u32; 6] = [1, 2, 0x100, 0x200, 0x1000000, 0x2000000];
    for subcmd in 0x00u8..=0x08 {
        for &d0 in &data0_vals {
            unsafe { pcode_send(base, FAN_SPEED_CONTROL, subcmd, 0, d0, 0) };
        }
    }
    for param2 in [1u16, 2, 0x100, 0x200] {
        for subcmd in 0x00u8..=0x08 {
            unsafe { pcode_send(base, FAN_SPEED_CONTROL, subcmd, param2, 0, 0) };
        }
    }

    // Replay Phase 8 Experiment B: KMD init writes
    pr_info!("--- KMD init writes (+18/+20) ---\n");
    for fan_base in [FAN_1_BASE, FAN_2_BASE] {
        unsafe { mmio_write32(base, fan_base + 0x18, 0x8000_8000) };
        unsafe { mmio_write32(base, fan_base + 0x20, 0x10) };
    }

    // Monitor fans every 2s for 30s
    for i in 1..=15u32 {
        unsafe { bindings::msleep(2000) };
        let s1_f1 = unsafe { mmio_read32(base, FAN_1_BASE) };
        let s1_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
        unsafe { bindings::msleep(200) };
        let s2_f1 = unsafe { mmio_read32(base, FAN_1_BASE) };
        let s2_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
        let d1 = s2_f1.wrapping_sub(s1_f1) as u64;
        let d2 = s2_f2.wrapping_sub(s1_f2) as u64;
        let rpm1 = d1 * 60_000 / (2 * 200);
        let rpm2 = d2 * 60_000 / (2 * 200);
        let temp = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
        pr_info!("  [10B @{}s] Fan1={} Fan2={} GPU={}C\n", i * 2, rpm1, rpm2, temp);
    }

    pr_info!("=== 10B end ===\n");
}

// ---------------------------------------------------------------------------
// Experiment 10C: Isolate +18/+20 writes only
// ---------------------------------------------------------------------------

unsafe fn experiment_10c(base: *mut core::ffi::c_void) {
    pr_info!("=== 10C: Isolate +18/+20 register writes ===\n");

    // Wait for cooldown from 10B
    pr_info!("--- Cooldown 30s ---\n");
    unsafe { bindings::msleep(30_000) };
    unsafe { measure_fans(base, "10C-baseline") };

    // ONLY write +18 and +20, no PCODE at all
    pr_info!("--- Writing +18=0x80008000, +20=0x10 (both fans) ---\n");
    for fan_base in [FAN_1_BASE, FAN_2_BASE] {
        unsafe { mmio_write32(base, fan_base + 0x18, 0x8000_8000) };
        unsafe { mmio_write32(base, fan_base + 0x20, 0x10) };
    }

    // Monitor every 2s for 30s
    for i in 1..=15u32 {
        unsafe { bindings::msleep(2000) };
        let s1_f1 = unsafe { mmio_read32(base, FAN_1_BASE) };
        let s1_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
        unsafe { bindings::msleep(200) };
        let s2_f1 = unsafe { mmio_read32(base, FAN_1_BASE) };
        let s2_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
        let d1 = s2_f1.wrapping_sub(s1_f1) as u64;
        let d2 = s2_f2.wrapping_sub(s1_f2) as u64;
        let rpm1 = d1 * 60_000 / (2 * 200);
        let rpm2 = d2 * 60_000 / (2 * 200);
        let temp = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
        pr_info!("  [10C @{}s] Fan1={} Fan2={} GPU={}C\n", i * 2, rpm1, rpm2, temp);
    }

    pr_info!("=== 10C end ===\n");
}

// ---------------------------------------------------------------------------
// Experiment 10D: KmdSysman-style fan table programming
// ---------------------------------------------------------------------------

unsafe fn experiment_10d(base: *mut core::ffi::c_void) {
    pr_info!("=== 10D: KmdSysman-style fan table programming via PCODE ===\n");

    // Wait for cooldown
    pr_info!("--- Cooldown 30s ---\n");
    unsafe { bindings::msleep(30_000) };
    unsafe { measure_fans(base, "10D-baseline") };

    // The KmdSysman protocol for fan curve:
    //   1. Set fan mode (single fan)
    //   2. Set fan index (which fan)
    //   3. Set num control points
    //   4. Set each point as packed {speed%:16 | temp:16}
    //
    // KmdSysman Requests::Fans enum values are NOT necessarily PCODE subcmds,
    // but let's try them as subcmds anyway since FSC_READ_NUM_FANS=0x4 is known.
    //
    // KmdSysman enum:
    //   NumFanDomains = 0
    //   MaxFanControlPointsSupported = 1
    //   MaxFanSpeedSupported = 2
    //   CurrentNumOfControlPoints = 3
    //   CurrentFanPoint = 4 (but 0x4 = FSC_READ_NUM_FANS in kernel... conflict?)
    //   CurrentFanSpeed = 5
    //   SupportedFanModeCapabilities = 6
    //   CurrentFanMode = 7
    //   CurrentFanIndex = 8

    // Strategy A: Try KmdSysman enum values as PCODE subcmds directly
    pr_info!("--- Strategy A: KmdSysman enum as PCODE subcmds ---\n");

    // Read current state first
    pr_info!("  Reading current state...\n");
    for subcmd in 0u8..=8 {
        let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, subcmd, 0, 0, 0) };
        pr_info!("  GET sub={} → s={:#04x} d0={:#010x} d1={:#010x}\n", subcmd, s, d0, d1);
    }

    // Try setting fan index to 0 (subcmd 8?)
    pr_info!("  Setting fan index=0 (sub=8, DATA0=0)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 8, 0, 0, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Try setting num control points to 2 (subcmd 3?)
    pr_info!("  Setting num_points=2 (sub=3, DATA0=2)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 3, 0, 2, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Try setting fan point 1: 30°C → 100% = (100 << 16) | 30 = 0x0064001E
    pr_info!("  Setting point1: 30C/100%% (sub=4, DATA0=0x0064001E)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 4, 0, 0x0064_001E, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Try setting fan point 2: 80°C → 100% = (100 << 16) | 80 = 0x00640050
    pr_info!("  Setting point2: 80C/100%% (sub=4, DATA0=0x00640050)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 4, 0, 0x0064_0050, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Monitor for any change
    pr_info!("  Monitoring after Strategy A...\n");
    for i in 1..=5u32 {
        unsafe { bindings::msleep(5000) };
        unsafe { measure_fans(base, "10D-A") };
    }

    // Strategy B: Maybe the subcmd byte encodes both request_id and get/set bit
    // Perhaps bit 7 of subcmd = set (0x80+requestId)
    pr_info!("--- Strategy B: subcmd = 0x80 | request_id (set bit) ---\n");

    // Set fan index=0: subcmd = 0x80|8 = 0x88, DATA0=0
    pr_info!("  Set fan_index=0 (sub=0x88)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 0x88, 0, 0, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Set num_points=2: subcmd = 0x80|3 = 0x83, DATA0=2
    pr_info!("  Set num_points=2 (sub=0x83)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 0x83, 0, 2, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Set point1: 30C/100%: subcmd = 0x80|4 = 0x84
    pr_info!("  Set point1 30C/100%% (sub=0x84)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 0x84, 0, 0x0064_001E, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Set point2: 80C/100%: subcmd = 0x84 again
    pr_info!("  Set point2 80C/100%% (sub=0x84)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 0x84, 0, 0x0064_0050, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Monitor
    pr_info!("  Monitoring after Strategy B...\n");
    for i in 1..=5u32 {
        unsafe { bindings::msleep(5000) };
        unsafe { measure_fans(base, "10D-B") };
    }

    // Strategy C: Maybe param2 encodes the request_id for SET operations
    // and subcmd stays 0x00 or uses a fixed "set" value
    pr_info!("--- Strategy C: param2 = request_id for SET ---\n");

    // Set fan index=0: cmd=0x7D, subcmd=0, param2=8, DATA0=0
    pr_info!("  Set fan_index=0 (p2=8)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 0, 8, 0, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Set num_points=2: param2=3, DATA0=2
    pr_info!("  Set num_points=2 (p2=3)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 0, 3, 2, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Set point1: param2=4, DATA0=0x0064001E
    pr_info!("  Set point1 30C/100%% (p2=4)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 0, 4, 0x0064_001E, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Set point2: param2=4, DATA0=0x00640050
    pr_info!("  Set point2 80C/100%% (p2=4)...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 0, 4, 0x0064_0050, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Monitor
    pr_info!("  Monitoring after Strategy C...\n");
    for i in 1..=5u32 {
        unsafe { bindings::msleep(5000) };
        unsafe { measure_fans(base, "10D-C") };
    }

    // Strategy D: Maybe the Windows KMD doesn't use PCODE 0x7D for writes at all.
    // Maybe it writes the fan table to a different PCODE command or directly
    // to PCU SRAM/config registers. Try PCODE cmd 0x5C (LATE_BINDING)
    // even though it's "BMG-only" — maybe DG2 PCU accepts it too.
    pr_info!("--- Strategy D: PCODE 0x5C (LATE_BINDING) probe ---\n");
    for subcmd in 0x00u8..=0x10 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x5C, subcmd, 0, 0, 0) };
        if s != 0 || d0 != 0 || d1 != 0 {
            pr_info!("  LB sub={:#04x} → s={:#04x} d0={:#010x} d1={:#010x}\n",
                     subcmd, s, d0, d1);
        }
    }

    // Strategy E: Try PCODE commands near 0x7D that might be fan-related
    pr_info!("--- Strategy E: Probe PCODE cmds 0x70-0x8F ---\n");
    for cmd in 0x70u8..=0x8F {
        for subcmd in [0u8, 1, 2, 3, 4] {
            let (d0, d1, s) = unsafe { pcode_send(base, cmd, subcmd, 0, 0, 0) };
            if s != 0 {
                pr_info!("  cmd={:#04x} sub={:#04x} → ERR={:#04x}\n", cmd, subcmd, s);
            } else if d0 != 0 || d1 != 0 {
                pr_info!("  cmd={:#04x} sub={:#04x} → d0={:#010x} d1={:#010x} *** NON-ZERO ***\n",
                         cmd, subcmd, d0, d1);
            }
        }
    }

    // Reset: try setting num_points=0 to restore default fan curve
    pr_info!("--- Reset: num_points=0 ---\n");
    unsafe { pcode_send(base, FAN_SPEED_CONTROL, 3, 0, 0, 0) };
    unsafe { pcode_send(base, FAN_SPEED_CONTROL, 0x83, 0, 0, 0) };
    let _ = unsafe { pcode_send(base, FAN_SPEED_CONTROL, 0, 3, 0, 0) };

    unsafe { measure_fans(base, "10D-final") };

    pr_info!("=== 10D end ===\n");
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
        pr_info!("loading — Phase 10: comprehensive PCODE discovery\n");

        let pdev = unsafe { bindings::pci_get_class(PCI_CLASS_VGA, core::ptr::null_mut()) };

        let mut dev = pdev;
        let mut found_dev: *mut bindings::pci_dev = core::ptr::null_mut();

        while !dev.is_null() {
            let vendor = unsafe { (*dev).vendor };
            if vendor == PCI_VENDOR_INTEL {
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
            pr_err!("BAR0 too small ({:#x} < {:#x})\n", bar0_len, MMIO_MAP_SIZE);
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

        // Baseline
        unsafe { measure_fans(mmio_base, "baseline") };

        unsafe { experiment_10a(mmio_base) };
        unsafe { experiment_10b(mmio_base) };
        unsafe { experiment_10c(mmio_base) };
        unsafe { experiment_10d(mmio_base) };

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
