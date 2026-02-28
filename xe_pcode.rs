// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU fan control — Phase 7: PCU fan register mapping.
//!
//! PCODE 0x7D and GuC FAN_SERVICE are both dead ends on DG2.  The xe driver
//! confirms PCODE 0x7D doesn't return useful data on DG2 (special-casing).
//! GuC firmware v70.53.0 rejects event_id=7 with error 0x60.
//!
//! i915 hwmon reads fan speed via direct MMIO tach counter at PCU_PWM_FAN_SPEED
//! (0x138140).  Fan register blocks are 0x30 bytes apart per the xe driver:
//!   Fan 1: 0x138140   Fan 2: 0x138170   Fan 3: 0x1381a0
//!
//! This module maps the complete fan register blocks and broader PCU area
//! to identify duty/control registers for direct fan control.

use kernel::bindings;
use kernel::prelude::*;

// ---------------------------------------------------------------------------
// Fan MMIO registers (PCU area)
// ---------------------------------------------------------------------------

const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;
const FAN_3_BASE: usize = 0x13_81A0;
const FAN_BLOCK_SIZE: usize = 0x30;

// Broader PCU scan range (covers fan blocks + surrounding registers)
const PCU_SCAN_START: usize = 0x13_8100;
const PCU_SCAN_END: usize = 0x13_8200;

// ---------------------------------------------------------------------------
// Thermal / voltage
// ---------------------------------------------------------------------------

const GT_PERF_STATUS: usize = 0x13_81B4;
const PKG_TEMP_DG2: usize = 0x14_5978;
const VRAM_TEMP: usize = 0x13_82C0;
const MMIO_MAP_SIZE: usize = 0x14_6000;

// ---------------------------------------------------------------------------
// PCI
// ---------------------------------------------------------------------------

const PCI_VENDOR_INTEL: u16 = 0x8086;
const PCI_CLASS_VGA: u32 = 0x03_0000;

// ---------------------------------------------------------------------------
// Module declaration
// ---------------------------------------------------------------------------

module! {
    type: XePcode,
    name: "xe_pcode",
    authors: ["caniko"],
    description: "Intel Arc GPU fan control (Phase 7 — PCU fan register mapping)",
    license: "GPL",
}

// ---------------------------------------------------------------------------
// MMIO helpers
// ---------------------------------------------------------------------------

unsafe fn mmio_read32(base: *mut core::ffi::c_void, offset: usize) -> u32 {
    let ptr = unsafe { base.byte_add(offset) };
    unsafe { bindings::readl(ptr) }
}

#[allow(dead_code)]
unsafe fn mmio_write32(base: *mut core::ffi::c_void, offset: usize, val: u32) {
    let ptr = unsafe { base.byte_add(offset) };
    unsafe { bindings::writel(val, ptr) };
}

// ---------------------------------------------------------------------------
// Probes
// ---------------------------------------------------------------------------

unsafe fn read_thermals(base: *mut core::ffi::c_void) {
    let pkg_dg2 = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
    let vram = unsafe { mmio_read32(base, VRAM_TEMP) };
    let gt_perf = unsafe { mmio_read32(base, GT_PERF_STATUS) };
    let voltage_mv = (gt_perf & 0x7FF) * 25 / 10;
    pr_info!(
        "  GPU: {} C  VRAM: {} C  Voltage: {} mV\n",
        pkg_dg2, vram, voltage_mv
    );
}

unsafe fn dump_fan_block(base: *mut core::ffi::c_void, fan_base: usize, name: &str) {
    pr_info!("  [{}] base={:#08x}\n", name, fan_base);
    for off in (0..FAN_BLOCK_SIZE).step_by(4) {
        let addr = fan_base + off;
        let val = unsafe { mmio_read32(base, addr) };
        if val != 0 {
            pr_info!("    +{:#04x} ({:#08x}) = {:#010x}  ({})\n", off, addr, val, val);
        } else {
            pr_info!("    +{:#04x} ({:#08x}) = 0\n", off, addr);
        }
    }
}

unsafe fn pcu_area_scan(base: *mut core::ffi::c_void) {
    pr_info!("--- PCU area scan {:#08x}-{:#08x} ---\n", PCU_SCAN_START, PCU_SCAN_END);
    pr_info!("  (only showing non-zero registers)\n");

    for addr in (PCU_SCAN_START..PCU_SCAN_END).step_by(4) {
        let val = unsafe { mmio_read32(base, addr) };
        if val != 0 {
            // Annotate known registers
            let note = match addr {
                0x13_8124 => " [PCODE_MAILBOX]",
                0x13_8128 => " [PCODE_DATA0]",
                0x13_812C => " [PCODE_DATA1]",
                0x13_8140 => " [FAN1_TACH]",
                0x13_8170 => " [FAN2_TACH]",
                0x13_81A0 => " [FAN3_TACH]",
                0x13_81B4 => " [GT_PERF_STATUS]",
                _ => "",
            };
            pr_info!("  {:#08x} = {:#010x}  ({}){}\n", addr, val, val, note);
        }
    }
}

unsafe fn read_fan_rpm(base: *mut core::ffi::c_void) {
    pr_info!("--- Fan RPM measurement ---\n");

    let fans: [(usize, &str); 2] = [(FAN_1_BASE, "Fan1"), (FAN_2_BASE, "Fan2")];

    let t1 = unsafe { bindings::ktime_get() };
    let mut s1 = [0u32; 2];
    for (i, &(reg, _)) in fans.iter().enumerate() {
        s1[i] = unsafe { mmio_read32(base, reg) };
    }

    unsafe { bindings::msleep(200) };

    let t2 = unsafe { bindings::ktime_get() };
    let elapsed_ms = ((t2 - t1) / 1_000_000) as u64;

    for (i, &(_, name)) in fans.iter().enumerate() {
        let s2 = unsafe { mmio_read32(base, fans[i].0) };
        let delta = s2.wrapping_sub(s1[i]);
        let rpm = if elapsed_ms > 0 && delta > 0 {
            (delta as u64) * 60_000 / (2 * elapsed_ms)
        } else {
            0
        };
        pr_info!("  {}: tach_delta={} elapsed={}ms rpm={}\n", name, delta, elapsed_ms, rpm);
    }
}

/// Phase 7: Map PCU fan register blocks.
unsafe fn run_phase7(base: *mut core::ffi::c_void) {
    pr_info!("=== Phase 7: PCU fan register mapping ===\n");

    unsafe { read_thermals(base) };

    // =====================================================================
    // Step 1: Dump complete fan register blocks (0x30 bytes each)
    // =====================================================================

    pr_info!("--- Fan register blocks (0x30 bytes each) ---\n");
    unsafe { dump_fan_block(base, FAN_1_BASE, "Fan1") };
    unsafe { dump_fan_block(base, FAN_2_BASE, "Fan2") };
    unsafe { dump_fan_block(base, FAN_3_BASE, "Fan3") };

    // =====================================================================
    // Step 2: Broader PCU area scan
    //
    // Scan the PCU register range around the fan blocks to find any
    // other registers that might be relevant (duty control, config, etc.)
    // =====================================================================

    unsafe { pcu_area_scan(base) };

    // =====================================================================
    // Step 3: Fan RPM measurement (baseline before any writes)
    // =====================================================================

    unsafe { read_fan_rpm(base) };

    // =====================================================================
    // Step 4: Fan1 register +08 write test
    //
    // Fan1 +08 = 0xFF, Fan2 +08 = 0x00.  If this is a duty register,
    // writing a lower value (e.g. 0x80 = ~50%) to Fan1 should slow it.
    //
    // Safety: Read the current value, write 0x80, measure RPM, restore.
    // =====================================================================

    pr_info!("--- Fan1 +08 write test (potential duty register) ---\n");

    let orig_08 = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    pr_info!("  Fan1 +08 original = {:#010x}\n", orig_08);

    // Write 0x80 (~50% if this is an 8-bit duty)
    unsafe { mmio_write32(base, FAN_1_BASE + 0x08, 0x80) };
    let readback = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    pr_info!("  Fan1 +08 after write 0x80: readback = {:#010x}\n", readback);

    // Wait and measure RPM
    unsafe { bindings::msleep(2000) };

    let s1 = unsafe { mmio_read32(base, FAN_1_BASE) };
    let t1 = unsafe { bindings::ktime_get() };
    unsafe { bindings::msleep(500) };
    let s2 = unsafe { mmio_read32(base, FAN_1_BASE) };
    let t2 = unsafe { bindings::ktime_get() };
    let elapsed = ((t2 - t1) / 1_000_000) as u64;
    let delta = s2.wrapping_sub(s1);
    let rpm = if elapsed > 0 && delta > 0 {
        (delta as u64) * 60_000 / (2 * elapsed)
    } else {
        0
    };
    pr_info!("  Fan1 RPM after +08=0x80: {} (delta={} elapsed={}ms)\n", rpm, delta, elapsed);

    // Restore original value
    unsafe { mmio_write32(base, FAN_1_BASE + 0x08, orig_08) };
    let restored = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    pr_info!("  Fan1 +08 restored = {:#010x}\n", restored);

    // =====================================================================
    // Step 5: Try register +0C as duty (another candidate)
    //
    // Fan1 +0C = 0x300C.  Bits [7:0] = 0x0C = 12.
    // If lower bits control duty, try changing them.
    // =====================================================================

    pr_info!("--- Fan1 +0C write test (potential config/duty register) ---\n");

    let orig_0c = unsafe { mmio_read32(base, FAN_1_BASE + 0x0C) };
    pr_info!("  Fan1 +0C original = {:#010x} (bits: [{:#06x}|{:#04x}|{:#04x}])\n",
        orig_0c, (orig_0c >> 16) & 0xFFFF, (orig_0c >> 8) & 0xFF, orig_0c & 0xFF);

    // Don't write to config register — just analyze for now
    // Instead, dump it in detail and compare fan1 vs fan2

    let fan2_0c = unsafe { mmio_read32(base, FAN_2_BASE + 0x0C) };
    pr_info!("  Fan2 +0C = {:#010x}\n", fan2_0c);

    // =====================================================================
    // Step 6: Read fan blocks AGAIN to see if anything changed
    // =====================================================================

    pr_info!("--- Fan blocks after tests ---\n");
    unsafe { dump_fan_block(base, FAN_1_BASE, "Fan1-after") };
    unsafe { dump_fan_block(base, FAN_2_BASE, "Fan2-after") };

    // Final RPM
    unsafe { read_fan_rpm(base) };

    pr_info!("=== Phase 7 end ===\n");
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
        pr_info!("loading — Phase 7 PCU fan register mapping\n");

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
        pr_info!(
            "Intel GPU {:#06x}:{:#06x}\n",
            PCI_VENDOR_INTEL,
            device_id
        );

        let bar0_start = unsafe { (*found_dev).resource[0].start };
        let bar0_end = unsafe { (*found_dev).resource[0].end };
        let bar0_len = (bar0_end - bar0_start + 1) as usize;

        if bar0_len < MMIO_MAP_SIZE {
            pr_err!(
                "BAR0 too small ({:#x} < {:#x})\n",
                bar0_len, MMIO_MAP_SIZE
            );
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

        unsafe { run_phase7(mmio_base) };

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
