// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU fan control — Phase 11: Full PCODE command map +
//! real THERMAL_INFO (0x25) probing.
//!
//! Discovery: We used PCODE 0x07 for THERMAL_INFO, but xe driver defines
//! PCODE_THERMAL_INFO = 0x25.  0x07 is SKL_PCODE_CDCLK_CONTROL in i915.
//!
//! Also: scan ALL 256 PCODE commands to find every living command on DG2.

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
    description: "Intel Arc GPU fan control (Phase 11 — full PCODE map + real THERMAL_INFO)",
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
// Phase 11A: Full PCODE command map (all 256 cmds, subcmd 0)
// ---------------------------------------------------------------------------

unsafe fn phase_11a(base: *mut core::ffi::c_void) {
    pr_info!("=== 11A: Full PCODE command map (0x00-0xFF, sub=0) ===\n");

    for cmd in 0x00u16..=0xFF {
        let (d0, d1, s) = unsafe { pcode_send(base, cmd as u8, 0, 0, 0, 0) };
        if s == 0xFF {
            // Timeout — skip silently
        } else if s != 0 {
            pr_info!("  cmd={:#04x} ERR={:#04x}\n", cmd, s);
        } else if d0 != 0 || d1 != 0 {
            pr_info!("  cmd={:#04x} d0={:#010x} d1={:#010x} *** DATA ***\n", cmd, d0, d1);
        }
        // Skip ok+zeros silently
    }
    pr_info!("=== 11A end ===\n");
}

// ---------------------------------------------------------------------------
// Phase 11B: PCODE 0x25 (real THERMAL_INFO from xe driver)
// ---------------------------------------------------------------------------

unsafe fn phase_11b(base: *mut core::ffi::c_void) {
    pr_info!("=== 11B: PCODE 0x25 (THERMAL_INFO) — the REAL one ===\n");

    // Documented subcmds from xe:
    //   0x0 = READ_THERMAL_LIMITS
    //   0x1 = READ_THERMAL_CONFIG
    //   0x2 = READ_THERMAL_DATA (param2 = sensor group)
    // But let's scan 0x00-0x1F for completeness

    pr_info!("--- Subcmd scan (0x00-0x1F) ---\n");
    for subcmd in 0x00u8..=0x1F {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x25, subcmd, 0, 0, 0) };
        if s != 0 {
            pr_info!("  0x25 sub={:#04x} ERR={:#04x}\n", subcmd, s);
        } else if d0 != 0 || d1 != 0 {
            pr_info!("  0x25 sub={:#04x} d0={:#010x} d1={:#010x} *** DATA ***\n", subcmd, d0, d1);
        } else {
            pr_info!("  0x25 sub={:#04x} d0=0 d1=0 (empty)\n", subcmd);
        }
    }

    // READ_THERMAL_DATA (subcmd 2) with different param2 (sensor groups)
    pr_info!("--- THERMAL_DATA (sub=2) with sensor groups (param2 0-15) ---\n");
    for p2 in 0u16..=15 {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x25, 2, p2, 0, 0) };
        if d0 != 0 || d1 != 0 || s != 0 {
            pr_info!("  0x25 sub=2 p2={} → s={:#04x} d0={:#010x} d1={:#010x}\n", p2, s, d0, d1);
        }
    }

    // Try WRITE to THERMAL_INFO — maybe we can set thermal limits
    // which would indirectly affect fan curve
    pr_info!("--- Write tests: set thermal limit via 0x25 ---\n");

    // Read current thermal limit first
    let (cur_limit, _, _) = unsafe { pcode_send(base, 0x25, 0, 0, 0, 0) };
    pr_info!("  Current thermal limit (sub=0): {:#010x} ({}C?)\n", cur_limit, cur_limit);

    // Try writing a lower temp limit (e.g., 50°C) — this would force fans to ramp
    // Use subcmd 0 (thermal limits) with DATA0 = target temp
    pr_info!("  Trying to set thermal limit to 50C...\n");
    let (d0, d1, s) = unsafe { pcode_send(base, 0x25, 0, 0, 50, 0) };
    pr_info!("  → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);

    // Check if limit changed
    let (new_limit, _, _) = unsafe { pcode_send(base, 0x25, 0, 0, 0, 0) };
    pr_info!("  Thermal limit after write: {:#010x}\n", new_limit);

    // Measure fans — did they ramp?
    unsafe { bindings::msleep(5000) };
    unsafe { measure_fans(base, "after thermal limit write") };

    // Restore original limit
    if cur_limit != new_limit && cur_limit != 0 {
        pr_info!("  Restoring original limit: {:#010x}\n", cur_limit);
        unsafe { pcode_send(base, 0x25, 0, 0, cur_limit, 0) };
    }

    pr_info!("=== 11B end ===\n");
}

// ---------------------------------------------------------------------------
// Phase 11C: Deep scan of active PCODE commands found in 10/11A
// For each living command, probe subcmds 0-31
// ---------------------------------------------------------------------------

unsafe fn phase_11c(base: *mut core::ffi::c_void) {
    pr_info!("=== 11C: Deep scan of active PCODE commands ===\n");

    // Commands that returned data or specific errors in our scans
    let active_cmds: [u8; 16] = [
        0x06, 0x08, 0x09, 0x0D, 0x25,
        0x6E, 0x70, 0x71, 0x72, 0x73,
        0x75, 0x76, 0x79, 0x7A, 0x7C, 0x7E,
    ];

    for &cmd in &active_cmds {
        pr_info!("--- cmd {:#04x} subcmds 0-31 ---\n", cmd);
        for subcmd in 0u8..=31 {
            let (d0, d1, s) = unsafe { pcode_send(base, cmd, subcmd, 0, 0, 0) };
            if s == 0xFF {
                pr_info!("  {:#04x}:{:#04x} TIMEOUT\n", cmd, subcmd);
            } else if s != 0 {
                pr_info!("  {:#04x}:{:#04x} ERR={:#04x}\n", cmd, subcmd, s);
            } else if d0 != 0 || d1 != 0 {
                pr_info!("  {:#04x}:{:#04x} d0={:#010x} d1={:#010x}\n", cmd, subcmd, d0, d1);
            }
            // Skip ok+zeros
        }
    }

    pr_info!("=== 11C end ===\n");
}

// ---------------------------------------------------------------------------
// Phase 11D: Try writing to power/thermal PCODE commands that might
// indirectly control fan behavior
// ---------------------------------------------------------------------------

unsafe fn phase_11d(base: *mut core::ffi::c_void) {
    pr_info!("=== 11D: Write to power/thermal PCODE commands ===\n");

    unsafe { measure_fans(base, "11D-baseline") };

    // PCODE 0x7C = POWER_SETUP — we know subcmds:
    //   0x4 = READ_I1 (current limit)
    //   0x5 = WRITE_I1
    //   0x6 = READ_PSYSGPU_POWER_LIMIT (xe) / G8_ENABLE (i915)
    //   0x7 = WRITE_PSYSGPU_POWER_LIMIT
    //   0x8 = READ_PACKAGE_POWER_LIMIT
    //   0x9 = WRITE_PACKAGE_POWER_LIMIT

    // Read current power limits
    pr_info!("--- Current power limits (0x7C) ---\n");
    for subcmd in 0u8..=0x0F {
        let (d0, d1, s) = unsafe { pcode_send(base, 0x7C, subcmd, 0, 0, 0) };
        if d0 != 0 || d1 != 0 || s != 0 {
            pr_info!("  0x7C sub={:#04x} → s={:#04x} d0={:#010x} d1={:#010x}\n",
                     subcmd, s, d0, d1);
        }
    }

    // PCODE 0x73 returned 0x5A (90) for all subcmds — that's 90°C temp limit
    // What if we can WRITE to 0x73 to lower the temp limit, forcing fan ramp?
    pr_info!("--- Try writing to 0x73 (temp limit? returned 90) ---\n");
    let (orig, _, _) = unsafe { pcode_send(base, 0x73, 0, 0, 0, 0) };
    pr_info!("  0x73 sub=0 current = {:#010x} ({})\n", orig, orig);

    // Try setting to 40 (40°C — below current GPU temp of 41°C)
    // If this is a writable temp limit, fans should ramp hard
    let (d0, d1, s) = unsafe { pcode_send(base, 0x73, 0, 0, 40, 0) };
    pr_info!("  wrote 40 → s={:#04x} d0={:#010x} d1={:#010x}\n", s, d0, d1);
    let (check, _, _) = unsafe { pcode_send(base, 0x73, 0, 0, 0, 0) };
    pr_info!("  readback = {:#010x} ({})\n", check, check);

    unsafe { bindings::msleep(10_000) };
    unsafe { measure_fans(base, "after 0x73=40 @10s") };

    // Restore
    if check != orig {
        pr_info!("  Restoring 0x73 to {}\n", orig);
        unsafe { pcode_send(base, 0x73, 0, 0, orig, 0) };
    }

    unsafe { bindings::msleep(10_000) };
    unsafe { measure_fans(base, "after restore @10s") };

    pr_info!("=== 11D end ===\n");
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
        pr_info!("loading — Phase 11: full PCODE map + real THERMAL_INFO\n");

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

        unsafe { phase_11a(mmio_base) };
        unsafe { phase_11b(mmio_base) };
        unsafe { phase_11c(mmio_base) };
        unsafe { phase_11d(mmio_base) };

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
