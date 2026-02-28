// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU fan control — Phase 7b: Extended fan register write test.
//!
//! Phase 7 confirmed Fan1 +08 (0x138148) is writable but 2s was too short
//! to observe RPM changes.  This phase tests extreme values (0x00, 0x40, 0xFF)
//! with 10s waits between measurements.  Also tries Fan1 +0C and other
//! candidate control registers.

use kernel::bindings;
use kernel::prelude::*;

// ---------------------------------------------------------------------------
// Fan MMIO registers (PCU area)
// ---------------------------------------------------------------------------

const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;

// Thermal / voltage
const PKG_TEMP_DG2: usize = 0x14_5978;
const VRAM_TEMP: usize = 0x13_82C0;
const MMIO_MAP_SIZE: usize = 0x14_6000;

// PCI
const PCI_VENDOR_INTEL: u16 = 0x8086;
const PCI_CLASS_VGA: u32 = 0x03_0000;

module! {
    type: XePcode,
    name: "xe_pcode",
    authors: ["caniko"],
    description: "Intel Arc GPU fan control (Phase 7b — extended fan register write test)",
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
// Measurement helpers
// ---------------------------------------------------------------------------

unsafe fn measure_rpm(base: *mut core::ffi::c_void, fan_base: usize, duration_ms: u32) -> (u32, u64) {
    let s1 = unsafe { mmio_read32(base, fan_base) };
    let t1 = unsafe { bindings::ktime_get() };
    unsafe { bindings::msleep(duration_ms) };
    let s2 = unsafe { mmio_read32(base, fan_base) };
    let t2 = unsafe { bindings::ktime_get() };
    let elapsed = ((t2 - t1) / 1_000_000) as u64;
    let delta = s2.wrapping_sub(s1);
    let rpm = if elapsed > 0 && delta > 0 {
        (delta as u64) * 60_000 / (2 * elapsed)
    } else {
        0
    };
    (delta, rpm)
}

unsafe fn measure_both_fans(base: *mut core::ffi::c_void, label: &str) {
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
}

/// Phase 7b: Extended fan register write tests.
unsafe fn run_phase7b(base: *mut core::ffi::c_void) {
    pr_info!("=== Phase 7b: Extended fan register write test ===\n");

    let temp = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
    let vram = unsafe { mmio_read32(base, VRAM_TEMP) };
    pr_info!("  GPU: {} C  VRAM: {} C\n", temp, vram);

    // =====================================================================
    // Step 1: Baseline RPM
    // =====================================================================

    pr_info!("--- Step 1: Baseline ---\n");
    unsafe { measure_both_fans(base, "baseline") };

    let orig_08 = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    let orig_0c = unsafe { mmio_read32(base, FAN_1_BASE + 0x0C) };
    pr_info!("  Fan1 +08 = {:#010x}  +0C = {:#010x}\n", orig_08, orig_0c);

    // =====================================================================
    // Step 2: Write 0x00 to Fan1 +08, wait 10s, measure
    //
    // If +08 is duty, 0x00 should stop/slow the fan significantly.
    // =====================================================================

    pr_info!("--- Step 2: Fan1 +08 = 0x00 (10s wait) ---\n");
    unsafe { mmio_write32(base, FAN_1_BASE + 0x08, 0x00) };
    let rb = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    pr_info!("  wrote 0x00, readback = {:#010x}\n", rb);

    // Measure at 2s, 5s, 10s to see trend
    unsafe { bindings::msleep(2000) };
    unsafe { measure_both_fans(base, "+08=0x00 @2s") };

    unsafe { bindings::msleep(3000) };
    unsafe { measure_both_fans(base, "+08=0x00 @5s") };

    unsafe { bindings::msleep(5000) };
    unsafe { measure_both_fans(base, "+08=0x00 @10s") };

    // =====================================================================
    // Step 3: Write 0x40 to Fan1 +08 (~25%), wait 10s, measure
    // =====================================================================

    pr_info!("--- Step 3: Fan1 +08 = 0x40 (10s wait) ---\n");
    unsafe { mmio_write32(base, FAN_1_BASE + 0x08, 0x40) };
    let rb = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    pr_info!("  wrote 0x40, readback = {:#010x}\n", rb);

    unsafe { bindings::msleep(10_000) };
    unsafe { measure_both_fans(base, "+08=0x40 @10s") };

    // =====================================================================
    // Step 4: Restore Fan1 +08 to original, wait 10s, measure
    // =====================================================================

    pr_info!("--- Step 4: Restore Fan1 +08 = {:#010x} (10s wait) ---\n", orig_08);
    unsafe { mmio_write32(base, FAN_1_BASE + 0x08, orig_08) };

    unsafe { bindings::msleep(10_000) };
    unsafe { measure_both_fans(base, "restored @10s") };

    // =====================================================================
    // Step 5: Try Fan1 +0C register (0x300C → 0x30FF, i.e. change low byte)
    //
    // +0C bits: [0x0000|0x30|0x0C]
    // Maybe low byte (0x0C) is a mode/speed selector?
    // =====================================================================

    pr_info!("--- Step 5: Fan1 +0C test ---\n");
    pr_info!("  Fan1 +0C original = {:#010x}\n", orig_0c);

    // Try setting low byte to 0xFF (max)
    let new_0c = (orig_0c & 0xFFFFFF00) | 0xFF;
    unsafe { mmio_write32(base, FAN_1_BASE + 0x0C, new_0c) };
    let rb = unsafe { mmio_read32(base, FAN_1_BASE + 0x0C) };
    pr_info!("  wrote {:#010x}, readback = {:#010x}\n", new_0c, rb);

    unsafe { bindings::msleep(5000) };
    unsafe { measure_both_fans(base, "+0C low=0xFF @5s") };

    // Restore +0C
    unsafe { mmio_write32(base, FAN_1_BASE + 0x0C, orig_0c) };
    let rb = unsafe { mmio_read32(base, FAN_1_BASE + 0x0C) };
    pr_info!("  restored +0C = {:#010x}\n", rb);

    // =====================================================================
    // Step 6: Try Fan1 +1C register (currently 0x10 = 16)
    // =====================================================================

    pr_info!("--- Step 6: Fan1 +1C test ---\n");
    let orig_1c = unsafe { mmio_read32(base, FAN_1_BASE + 0x1C) };
    pr_info!("  Fan1 +1C original = {:#010x}\n", orig_1c);

    unsafe { mmio_write32(base, FAN_1_BASE + 0x1C, 0x80) };
    let rb = unsafe { mmio_read32(base, FAN_1_BASE + 0x1C) };
    pr_info!("  wrote 0x80, readback = {:#010x}\n", rb);

    unsafe { bindings::msleep(5000) };
    unsafe { measure_both_fans(base, "+1C=0x80 @5s") };

    // Restore
    unsafe { mmio_write32(base, FAN_1_BASE + 0x1C, orig_1c) };

    // =====================================================================
    // Step 7: Try writing to Fan2 +08 (currently 0x00)
    //
    // Fan2 +08 = 0 but Fan2 spins at ~1900 RPM.
    // If we write 0xFF, does it change anything?
    // =====================================================================

    pr_info!("--- Step 7: Fan2 +08 test ---\n");
    let f2_orig_08 = unsafe { mmio_read32(base, FAN_2_BASE + 0x08) };
    pr_info!("  Fan2 +08 original = {:#010x}\n", f2_orig_08);

    unsafe { mmio_write32(base, FAN_2_BASE + 0x08, 0xFF) };
    let rb = unsafe { mmio_read32(base, FAN_2_BASE + 0x08) };
    pr_info!("  wrote 0xFF, readback = {:#010x}\n", rb);

    unsafe { bindings::msleep(5000) };
    unsafe { measure_both_fans(base, "F2+08=0xFF @5s") };

    // Restore
    unsafe { mmio_write32(base, FAN_2_BASE + 0x08, f2_orig_08) };

    // =====================================================================
    // Step 8: Final state dump
    // =====================================================================

    pr_info!("--- Step 8: Final state ---\n");
    unsafe { bindings::msleep(5000) };
    unsafe { measure_both_fans(base, "final") };

    let f1_08 = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    let f1_0c = unsafe { mmio_read32(base, FAN_1_BASE + 0x0C) };
    let f1_1c = unsafe { mmio_read32(base, FAN_1_BASE + 0x1C) };
    let f2_08 = unsafe { mmio_read32(base, FAN_2_BASE + 0x08) };
    pr_info!("  Fan1: +08={:#010x} +0C={:#010x} +1C={:#010x}\n", f1_08, f1_0c, f1_1c);
    pr_info!("  Fan2: +08={:#010x}\n", f2_08);

    pr_info!("=== Phase 7b end ===\n");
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
        pr_info!("loading — Phase 7b extended fan register write test\n");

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

        unsafe { run_phase7b(mmio_base) };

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
