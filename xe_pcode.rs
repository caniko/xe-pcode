// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU fan control — Phase 8: Long-shot experiments.
//!
//! Experiment A: PCODE THERMAL_INFO subcmds 0x4-0xF with non-zero DATA0.
//!   Previous phases showed ILLEGAL_DATA — they're implemented but want
//!   specific input values.  We try common thermal/fan parameters.
//!
//! Experiment B: Windows KMD fan init sequence — write 0x80008000 to +0x18,
//!   0x10 to +0x20, then re-probe PCODE 0x7D and check for behavior changes.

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
const VRAM_TEMP: usize = 0x13_82C0;
const MMIO_MAP_SIZE: usize = 0x14_6000;

// PCI
const PCI_VENDOR_INTEL: u16 = 0x8086;
const PCI_CLASS_VGA: u32 = 0x03_0000;

module! {
    type: XePcode,
    name: "xe_pcode",
    authors: ["caniko"],
    description: "Intel Arc GPU fan control (Phase 8 — long-shot experiments)",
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

/// Send a PCODE command and return (DATA0, DATA1, success).
/// command word = 0x80000000 | (param2 << 16) | (subcmd << 8) | cmd
unsafe fn pcode_send(
    base: *mut core::ffi::c_void,
    cmd: u8,
    subcmd: u8,
    param2: u16,
    data0: u32,
    data1: u32,
) -> (u32, u32, bool) {
    let command = 0x8000_0000u32
        | ((param2 as u32) << 16)
        | ((subcmd as u32) << 8)
        | (cmd as u32);

    // Write data registers first
    unsafe { mmio_write32(base, PCODE_DATA0, data0) };
    unsafe { mmio_write32(base, PCODE_DATA1, data1) };

    // Write command (bit 31 = GO)
    unsafe { mmio_write32(base, PCODE_MAILBOX, command) };

    // Poll for completion (bit 31 clears when done), timeout ~10ms
    let mut timeout = 1000u32;
    loop {
        unsafe { bindings::udelay(10) };
        let status = unsafe { mmio_read32(base, PCODE_MAILBOX) };
        if status & 0x8000_0000 == 0 {
            // Done — check error bits [7:0] of status
            let err = status & 0xFF;
            let d0 = unsafe { mmio_read32(base, PCODE_DATA0) };
            let d1 = unsafe { mmio_read32(base, PCODE_DATA1) };
            return (d0, d1, err == 0);
        }
        timeout -= 1;
        if timeout == 0 {
            return (0, 0, false);
        }
    }
}

// ---------------------------------------------------------------------------
// Measurement helpers
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Experiment A: THERMAL_INFO PCODE subcmds with non-zero DATA0
// ---------------------------------------------------------------------------

unsafe fn experiment_a(base: *mut core::ffi::c_void) {
    pr_info!("=== Experiment A: THERMAL_INFO (0x07) subcmds 0x4-0xF with non-zero DATA0 ===\n");

    // First, re-check current THERMAL_INFO subcmds with DATA0=0 as baseline
    pr_info!("--- Baseline: DATA0=0 ---\n");
    for subcmd in 0x04u8..=0x0F {
        let (d0, d1, ok) = unsafe { pcode_send(base, THERMAL_INFO, subcmd, 0, 0, 0) };
        pr_info!("  THERMAL_INFO sub={:#04x} DATA0=0 → d0={:#010x} d1={:#010x} ok={}\n",
                 subcmd, d0, d1, ok);
    }

    // Try with DATA0 = 1 (fan index? thermal zone index?)
    pr_info!("--- DATA0=1 ---\n");
    for subcmd in 0x04u8..=0x0F {
        let (d0, d1, ok) = unsafe { pcode_send(base, THERMAL_INFO, subcmd, 0, 1, 0) };
        pr_info!("  THERMAL_INFO sub={:#04x} DATA0=1 → d0={:#010x} d1={:#010x} ok={}\n",
                 subcmd, d0, d1, ok);
    }

    // Try with DATA0 = 2 (second fan?)
    pr_info!("--- DATA0=2 ---\n");
    for subcmd in 0x04u8..=0x0F {
        let (d0, d1, ok) = unsafe { pcode_send(base, THERMAL_INFO, subcmd, 0, 2, 0) };
        pr_info!("  THERMAL_INFO sub={:#04x} DATA0=2 → d0={:#010x} d1={:#010x} ok={}\n",
                 subcmd, d0, d1, ok);
    }

    // Try FAN_SPEED_CONTROL (0x7D) subcmds with various DATA0 values
    pr_info!("--- FAN_SPEED_CONTROL (0x7D) with non-zero DATA0 ---\n");
    let data0_vals: [u32; 6] = [1, 2, 0x100, 0x200, 0x1000000, 0x2000000];
    for subcmd in 0x00u8..=0x08 {
        for &d0_in in &data0_vals {
            let (d0, d1, ok) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, subcmd, 0, d0_in, 0) };
            if ok || d0 != 0 || d1 != 0 {
                pr_info!("  FSC sub={:#04x} DATA0={:#010x} → d0={:#010x} d1={:#010x} ok={}\n",
                         subcmd, d0_in, d0, d1, ok);
            }
        }
    }

    // Also try FAN_SPEED_CONTROL with param2 (upper 16 bits of command word)
    pr_info!("--- FAN_SPEED_CONTROL (0x7D) with param2 ---\n");
    for param2 in [1u16, 2, 0x100, 0x200] {
        for subcmd in 0x00u8..=0x08 {
            let (d0, d1, ok) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, subcmd, param2, 0, 0) };
            if ok || d0 != 0 || d1 != 0 {
                pr_info!("  FSC sub={:#04x} p2={:#06x} → d0={:#010x} d1={:#010x} ok={}\n",
                         subcmd, param2, d0, d1, ok);
            }
        }
    }

    pr_info!("=== Experiment A end ===\n");
}

// ---------------------------------------------------------------------------
// Experiment B: Windows KMD fan init sequence
// ---------------------------------------------------------------------------

unsafe fn experiment_b(base: *mut core::ffi::c_void) {
    pr_info!("=== Experiment B: Windows KMD fan init sequence ===\n");

    // Baseline
    pr_info!("--- Pre-init state ---\n");
    unsafe { measure_both_fans(base, "pre-init") };

    // Dump current register state
    for (name, fan_base) in [("Fan1", FAN_1_BASE), ("Fan2", FAN_2_BASE)] {
        let r04 = unsafe { mmio_read32(base, fan_base + 0x04) };
        let r08 = unsafe { mmio_read32(base, fan_base + 0x08) };
        let r0c = unsafe { mmio_read32(base, fan_base + 0x0C) };
        let r18 = unsafe { mmio_read32(base, fan_base + 0x18) };
        let r20 = unsafe { mmio_read32(base, fan_base + 0x20) };
        pr_info!("  {} pre:  +04={:#010x} +08={:#010x} +0C={:#010x} +18={:#010x} +20={:#010x}\n",
                 name, r04, r08, r0c, r18, r20);
    }

    // Windows KMD init writes (for both fans):
    // 1. Write 0x80008000 to +0x18 (config register: bits 31+15 set)
    // 2. Write 0x10 to +0x20 (interrupt/status acknowledge: bit 4)
    pr_info!("--- Performing KMD init writes ---\n");
    for (name, fan_base) in [("Fan1", FAN_1_BASE), ("Fan2", FAN_2_BASE)] {
        unsafe { mmio_write32(base, fan_base + 0x18, 0x8000_8000) };
        let rb18 = unsafe { mmio_read32(base, fan_base + 0x18) };
        unsafe { mmio_write32(base, fan_base + 0x20, 0x10) };
        let rb20 = unsafe { mmio_read32(base, fan_base + 0x20) };
        pr_info!("  {} wrote +18=0x80008000 rb={:#010x}  +20=0x10 rb={:#010x}\n",
                 name, rb18, rb20);
    }

    // Also write to the "unrelated" registers the KMD touches:
    // 0x1984, 0x9424, 0xC068, 0xC064, 0xA178, 0xB00
    // Read them first to see what's there
    pr_info!("--- KMD init auxiliary registers (read-only check) ---\n");
    let aux_regs: [(usize, &str); 6] = [
        (0x1984, "0x1984"),
        (0x9424, "0x9424"),
        (0xC068, "0xC068"),
        (0xC064, "0xC064"),
        (0xA178, "0xA178"),
        (0x0B00, "0x0B00"),
    ];
    for (offset, name) in aux_regs {
        let val = unsafe { mmio_read32(base, offset) };
        pr_info!("  {} = {:#010x}\n", name, val);
    }

    // Wait 5s for any init effects
    pr_info!("--- Waiting 5s for init effects ---\n");
    unsafe { bindings::msleep(5000) };

    // Check post-init register state
    for (name, fan_base) in [("Fan1", FAN_1_BASE), ("Fan2", FAN_2_BASE)] {
        let r04 = unsafe { mmio_read32(base, fan_base + 0x04) };
        let r08 = unsafe { mmio_read32(base, fan_base + 0x08) };
        let r0c = unsafe { mmio_read32(base, fan_base + 0x0C) };
        let r18 = unsafe { mmio_read32(base, fan_base + 0x18) };
        let r20 = unsafe { mmio_read32(base, fan_base + 0x20) };
        pr_info!("  {} post: +04={:#010x} +08={:#010x} +0C={:#010x} +18={:#010x} +20={:#010x}\n",
                 name, r04, r08, r0c, r18, r20);
    }

    unsafe { measure_both_fans(base, "post-init") };

    // NOW re-probe PCODE 0x7D — maybe the init writes "wake up" the fan service
    pr_info!("--- Re-probe PCODE 0x7D after KMD init ---\n");
    for subcmd in 0x00u8..=0x08 {
        let (d0, d1, ok) = unsafe { pcode_send(base, FAN_SPEED_CONTROL, subcmd, 0, 0, 0) };
        pr_info!("  FSC sub={:#04x} → d0={:#010x} d1={:#010x} ok={}\n",
                 subcmd, d0, d1, ok);
    }

    // Try writing a duty cycle value AFTER init
    // Maybe +0x18 config enables PWM control mode, and then +0x08 becomes a duty register
    pr_info!("--- Post-init: Try Fan1 +08 as duty cycle ---\n");
    let orig_08 = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    pr_info!("  Fan1 +08 = {:#010x}\n", orig_08);

    // Write 0xFF (max duty)
    unsafe { mmio_write32(base, FAN_1_BASE + 0x08, 0xFF) };
    let rb = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    pr_info!("  wrote 0xFF, readback = {:#010x}\n", rb);

    unsafe { bindings::msleep(10_000) };
    unsafe { measure_both_fans(base, "+08=0xFF post-init @10s") };

    // Write 0x00 (min duty)
    unsafe { mmio_write32(base, FAN_1_BASE + 0x08, 0x00) };
    let rb = unsafe { mmio_read32(base, FAN_1_BASE + 0x08) };
    pr_info!("  wrote 0x00, readback = {:#010x}\n", rb);

    unsafe { bindings::msleep(10_000) };
    unsafe { measure_both_fans(base, "+08=0x00 post-init @10s") };

    // Restore
    unsafe { mmio_write32(base, FAN_1_BASE + 0x08, orig_08) };

    // Also try: the capability bits the KMD checks (0x1000000 for fan 0, 0x2000000 for fan 1)
    // Maybe we need to set those somewhere to enable software control?
    pr_info!("--- Check capability registers ---\n");
    // Scan around PCU for capability-like registers
    let cap_offsets: [usize; 8] = [
        0x13_8100, 0x13_8104, 0x13_8108, 0x13_810C,
        0x13_8110, 0x13_8114, 0x13_8118, 0x13_811C,
    ];
    for offset in cap_offsets {
        let val = unsafe { mmio_read32(base, offset) };
        if val != 0 {
            pr_info!("  {:#08x} = {:#010x}\n", offset, val);
        }
    }

    // Check for capability bits 0x1000000/0x2000000 specifically
    for offset in (0x13_8100..=0x13_8200).step_by(4) {
        let val = unsafe { mmio_read32(base, offset) };
        if val & 0x0300_0000 != 0 {
            pr_info!("  {:#08x} has cap bits: {:#010x}\n", offset, val);
        }
    }

    pr_info!("=== Experiment B end ===\n");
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
        pr_info!("loading — Phase 8: long-shot experiments\n");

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

        unsafe { experiment_a(mmio_base) };
        unsafe { experiment_b(mmio_base) };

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
