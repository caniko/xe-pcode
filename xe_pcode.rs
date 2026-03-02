// SPDX-License-Identifier: GPL-2.0

//! Phase 15: Fan config register exploration.
//!
//! Register 0x138158 (Fan1 +0x18) is the config register Windows KMD writes
//! during init with value 0x80008000 (bits 31 + 15). What do other bit
//! patterns do? Could bit 15 = "auto mode" and clearing it = "manual mode"?
//!
//! Also explore all writable registers in the fan block.

use kernel::bindings;
use kernel::prelude::*;

const PCODE_MAILBOX: usize = 0x13_8124;
const PCODE_DATA0: usize = 0x13_8128;
const PCODE_DATA1: usize = 0x13_812C;

const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;
const PKG_TEMP_DG2: usize = 0x14_5978;
const MMIO_MAP_SIZE: usize = 0x14_6000;

// Fan block register offsets
const FAN_TACH: usize = 0x00;     // +0x00: pulse counter (read-only)
const FAN_STATUS: usize = 0x04;   // +0x04: present/enabled status
const FAN_REG08: usize = 0x08;    // +0x08: writable, unknown purpose
const FAN_REG0C: usize = 0x0C;    // +0x0C: reads 0x300C, firmware config
const FAN_REG10: usize = 0x10;    // +0x10: counter? (Fan2 had large value)
const FAN_REG14: usize = 0x14;    // +0x14: small value on Fan2
const FAN_CONFIG: usize = 0x18;   // +0x18: KMD writes 0x80008000
const FAN_REG1C: usize = 0x1C;    // +0x1C: 5 writable bits
const FAN_INTACK: usize = 0x20;   // +0x20: KMD writes 0x10 (interrupt ack)
const FAN_REG24: usize = 0x24;
const FAN_REG28: usize = 0x28;
const FAN_REG2C: usize = 0x2C;    // +0x2C: reads 1

const PCI_VENDOR_INTEL: u16 = 0x8086;
const PCI_CLASS_VGA: u32 = 0x03_0000;

module! {
    type: XePcode,
    name: "xe_pcode",
    authors: ["caniko"],
    description: "Phase 15 — fan config register exploration",
    license: "GPL",
}

unsafe fn mmio_read32(base: *mut core::ffi::c_void, offset: usize) -> u32 {
    unsafe { bindings::readl(base.byte_add(offset)) }
}

unsafe fn mmio_write32(base: *mut core::ffi::c_void, offset: usize, val: u32) {
    unsafe { bindings::writel(val, base.byte_add(offset)) };
}

unsafe fn measure_fans(base: *mut core::ffi::c_void, label: &str) {
    let s1_f1 = unsafe { mmio_read32(base, FAN_1_BASE + FAN_TACH) };
    let s1_f2 = unsafe { mmio_read32(base, FAN_2_BASE + FAN_TACH) };
    unsafe { bindings::msleep(1000) };
    let s2_f1 = unsafe { mmio_read32(base, FAN_1_BASE + FAN_TACH) };
    let s2_f2 = unsafe { mmio_read32(base, FAN_2_BASE + FAN_TACH) };
    let d_f1 = s2_f1.wrapping_sub(s1_f1) as u64;
    let d_f2 = s2_f2.wrapping_sub(s1_f2) as u64;
    let rpm_f1 = if d_f1 > 0 { d_f1 * 60_000 / (2 * 1000) } else { 0 };
    let rpm_f2 = if d_f2 > 0 { d_f2 * 60_000 / (2 * 1000) } else { 0 };
    let temp = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
    pr_info!("  [{}] Fan1={} Fan2={} GPU={}C\n", label, rpm_f1, rpm_f2, temp);
}

unsafe fn dump_fan_block(base: *mut core::ffi::c_void, fan_base: usize, fan_name: &str) {
    pr_info!("  {} block dump:\n", fan_name);
    let offsets: [(usize, &str); 12] = [
        (0x00, "tach"),
        (0x04, "status"),
        (0x08, "reg08"),
        (0x0C, "reg0C"),
        (0x10, "reg10"),
        (0x14, "reg14"),
        (0x18, "config"),
        (0x1C, "reg1C"),
        (0x20, "intack"),
        (0x24, "reg24"),
        (0x28, "reg28"),
        (0x2C, "reg2C"),
    ];
    for (off, name) in offsets {
        let val = unsafe { mmio_read32(base, fan_base + off) };
        pr_info!("    +{:#04x} ({}): {:#010x}\n", off, name, val);
    }
}

struct XePcode {
    mmio_base: *mut core::ffi::c_void,
}

unsafe impl Send for XePcode {}
unsafe impl Sync for XePcode {}

impl kernel::Module for XePcode {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        pr_info!("=== Phase 15 ===\n");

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
            return Err(ENODEV);
        }

        let bar0_start = unsafe { (*found_dev).resource[0].start };
        let bar0_end = unsafe { (*found_dev).resource[0].end };
        let bar0_len = (bar0_end - bar0_start + 1) as usize;
        if bar0_len < MMIO_MAP_SIZE {
            unsafe { bindings::pci_dev_put(found_dev) };
            return Err(ENOMEM);
        }
        unsafe { bindings::pci_dev_put(found_dev) };

        let mmio_base = unsafe { bindings::ioremap(bar0_start, MMIO_MAP_SIZE) };
        if mmio_base.is_null() {
            return Err(ENOMEM);
        }

        // ---------------------------------------------------------------
        // 15A: Full register dump — baseline state
        // ---------------------------------------------------------------
        pr_info!("=== 15A: baseline register dump ===\n");
        unsafe { dump_fan_block(mmio_base, FAN_1_BASE, "Fan1") };
        unsafe { dump_fan_block(mmio_base, FAN_2_BASE, "Fan2") };
        unsafe { measure_fans(mmio_base, "baseline") };

        // ---------------------------------------------------------------
        // 15B: Config register (0x138158) bit pattern tests
        // Read current → try patterns → measure → restore
        // ---------------------------------------------------------------
        pr_info!("=== 15B: config register bit patterns ===\n");

        let orig_f1_config = unsafe { mmio_read32(mmio_base, FAN_1_BASE + FAN_CONFIG) };
        let orig_f2_config = unsafe { mmio_read32(mmio_base, FAN_2_BASE + FAN_CONFIG) };
        pr_info!("  original: Fan1={:#010x} Fan2={:#010x}\n", orig_f1_config, orig_f2_config);

        // Test patterns for the config register
        // Theory: bit 31 = enable, bit 15 = auto mode
        // If we clear bit 15 but keep bit 31, maybe "manual mode"?
        // Lower bits might encode duty cycle or target RPM
        let patterns: [(u32, &str); 8] = [
            (0x0000_0000, "all-clear"),
            (0x8000_0000, "bit31-only"),
            (0x0000_8000, "bit15-only"),
            (0x8000_00FF, "bit31+lowbyte-FF"),
            (0x8000_80FF, "bit31+bit15+lowbyte-FF"),
            (0x8000_0064, "bit31+lowbyte-100"),
            (0x8000_8064, "KMD+lowbyte-100"),
            (0xFFFF_FFFF, "all-ones"),
        ];

        for (pattern, name) in patterns {
            pr_info!("--- config={:#010x} ({}) ---\n", pattern, name);
            // Write to BOTH fan config registers
            unsafe {
                mmio_write32(mmio_base, FAN_1_BASE + FAN_CONFIG, pattern);
                mmio_write32(mmio_base, FAN_2_BASE + FAN_CONFIG, pattern);
            }
            // Read back to confirm write
            let rb_f1 = unsafe { mmio_read32(mmio_base, FAN_1_BASE + FAN_CONFIG) };
            let rb_f2 = unsafe { mmio_read32(mmio_base, FAN_2_BASE + FAN_CONFIG) };
            pr_info!("  readback: Fan1={:#010x} Fan2={:#010x}\n", rb_f1, rb_f2);
            // Wait for EC to react
            unsafe { bindings::msleep(8_000) };
            unsafe { measure_fans(mmio_base, name) };
        }

        // Restore original config
        pr_info!("--- restoring original config ---\n");
        unsafe {
            mmio_write32(mmio_base, FAN_1_BASE + FAN_CONFIG, orig_f1_config);
            mmio_write32(mmio_base, FAN_2_BASE + FAN_CONFIG, orig_f2_config);
        }
        unsafe { bindings::msleep(8_000) };
        unsafe { measure_fans(mmio_base, "restored") };

        // ---------------------------------------------------------------
        // 15C: reg08 (+0x08) — writable register, unknown purpose
        // Could be duty cycle target? Try writing speed values
        // ---------------------------------------------------------------
        pr_info!("=== 15C: reg08 duty cycle test ===\n");
        let orig_f1_r08 = unsafe { mmio_read32(mmio_base, FAN_1_BASE + FAN_REG08) };
        let orig_f2_r08 = unsafe { mmio_read32(mmio_base, FAN_2_BASE + FAN_REG08) };
        pr_info!("  original reg08: Fan1={:#010x} Fan2={:#010x}\n", orig_f1_r08, orig_f2_r08);

        // Try duty cycle values in reg08 (0-255 or 0-100?)
        let duty_vals: [(u32, &str); 5] = [
            (0x00, "0%"),
            (0x32, "50dec"),
            (0x64, "100dec"),
            (0x80, "128dec"),
            (0xFF, "255dec"),
        ];

        for (val, name) in duty_vals {
            pr_info!("--- reg08={:#010x} ({}) ---\n", val, name);
            unsafe {
                mmio_write32(mmio_base, FAN_1_BASE + FAN_REG08, val);
                mmio_write32(mmio_base, FAN_2_BASE + FAN_REG08, val);
            }
            let rb_f1 = unsafe { mmio_read32(mmio_base, FAN_1_BASE + FAN_REG08) };
            let rb_f2 = unsafe { mmio_read32(mmio_base, FAN_2_BASE + FAN_REG08) };
            pr_info!("  readback: Fan1={:#010x} Fan2={:#010x}\n", rb_f1, rb_f2);
            unsafe { bindings::msleep(8_000) };
            unsafe { measure_fans(mmio_base, name) };
        }

        // Restore
        unsafe {
            mmio_write32(mmio_base, FAN_1_BASE + FAN_REG08, orig_f1_r08);
            mmio_write32(mmio_base, FAN_2_BASE + FAN_REG08, orig_f2_r08);
        }

        // ---------------------------------------------------------------
        // 15D: reg1C (+0x1C) — 5 writable bits, purpose unknown
        // ---------------------------------------------------------------
        pr_info!("=== 15D: reg1C bit test ===\n");
        let orig_f1_r1c = unsafe { mmio_read32(mmio_base, FAN_1_BASE + FAN_REG1C) };
        let orig_f2_r1c = unsafe { mmio_read32(mmio_base, FAN_2_BASE + FAN_REG1C) };
        pr_info!("  original reg1C: Fan1={:#010x} Fan2={:#010x}\n", orig_f1_r1c, orig_f2_r1c);

        let r1c_vals: [(u32, &str); 4] = [
            (0x00, "clear"),
            (0x1F, "all-5-bits"),
            (0x01, "bit0-only"),
            (0x10, "bit4-only"),
        ];

        for (val, name) in r1c_vals {
            pr_info!("--- reg1C={:#010x} ({}) ---\n", val, name);
            unsafe {
                mmio_write32(mmio_base, FAN_1_BASE + FAN_REG1C, val);
                mmio_write32(mmio_base, FAN_2_BASE + FAN_REG1C, val);
            }
            let rb_f1 = unsafe { mmio_read32(mmio_base, FAN_1_BASE + FAN_REG1C) };
            let rb_f2 = unsafe { mmio_read32(mmio_base, FAN_2_BASE + FAN_REG1C) };
            pr_info!("  readback: Fan1={:#010x} Fan2={:#010x}\n", rb_f1, rb_f2);
            unsafe { bindings::msleep(8_000) };
            unsafe { measure_fans(mmio_base, name) };
        }

        // Restore
        unsafe {
            mmio_write32(mmio_base, FAN_1_BASE + FAN_REG1C, orig_f1_r1c);
            mmio_write32(mmio_base, FAN_2_BASE + FAN_REG1C, orig_f2_r1c);
        }

        // ---------------------------------------------------------------
        // 15E: Combined — set "manual mode" then write duty to reg08
        // Theory: config bit15=0 disables auto, reg08=duty cycle
        // ---------------------------------------------------------------
        pr_info!("=== 15E: manual mode + duty cycle ===\n");
        // Set config to bit31 only (clear bit15 = disable auto?)
        unsafe {
            mmio_write32(mmio_base, FAN_1_BASE + FAN_CONFIG, 0x8000_0000);
            mmio_write32(mmio_base, FAN_2_BASE + FAN_CONFIG, 0x8000_0000);
        }
        unsafe { bindings::msleep(3_000) };

        // Now sweep duty cycle via reg08
        let sweep_vals: [(u32, &str); 4] = [
            (0x00, "manual-duty-0"),
            (0x40, "manual-duty-64"),
            (0xFF, "manual-duty-255"),
            (0xFFFF, "manual-duty-65535"),
        ];

        for (val, name) in sweep_vals {
            unsafe {
                mmio_write32(mmio_base, FAN_1_BASE + FAN_REG08, val);
                mmio_write32(mmio_base, FAN_2_BASE + FAN_REG08, val);
            }
            unsafe { bindings::msleep(8_000) };
            unsafe { measure_fans(mmio_base, name) };
        }

        // Restore everything to KMD defaults
        pr_info!("--- restoring KMD defaults ---\n");
        unsafe {
            mmio_write32(mmio_base, FAN_1_BASE + FAN_CONFIG, 0x8000_8000);
            mmio_write32(mmio_base, FAN_2_BASE + FAN_CONFIG, 0x8000_8000);
            mmio_write32(mmio_base, FAN_1_BASE + FAN_REG08, 0);
            mmio_write32(mmio_base, FAN_2_BASE + FAN_REG08, 0);
            mmio_write32(mmio_base, FAN_1_BASE + FAN_INTACK, 0x10);
            mmio_write32(mmio_base, FAN_2_BASE + FAN_INTACK, 0x10);
        }
        unsafe { bindings::msleep(8_000) };
        unsafe { measure_fans(mmio_base, "KMD-restored") };

        // Final dump to see if anything changed permanently
        pr_info!("=== final register dump ===\n");
        unsafe { dump_fan_block(mmio_base, FAN_1_BASE, "Fan1") };
        unsafe { dump_fan_block(mmio_base, FAN_2_BASE, "Fan2") };

        pr_info!("=== Phase 15 end ===\n");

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
