// SPDX-License-Identifier: GPL-2.0

//! Phase 14: Test param2 as speed carrier + active PCODE cmds with DATA0.
//!
//! PCODE command = 0x80000000 | (param2 << 16) | (subcmd << 8) | cmd
//! param2 is 16 bits — we've mostly used 0. What if speed goes in param2?
//!
//! Also: cmds 0x08, 0x09 returned ERR=0x10 (needs DATA0) in Phase 11.
//! Try them with fan-related DATA0 values.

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
    description: "Phase 14 — param2 as speed + active cmds with DATA0",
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
    unsafe { bindings::msleep(1000) };
    let s2_f1 = unsafe { mmio_read32(base, FAN_1_BASE) };
    let s2_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
    let d_f1 = s2_f1.wrapping_sub(s1_f1) as u64;
    let d_f2 = s2_f2.wrapping_sub(s1_f2) as u64;
    let rpm_f1 = if d_f1 > 0 { d_f1 * 60_000 / (2 * 1000) } else { 0 };
    let rpm_f2 = if d_f2 > 0 { d_f2 * 60_000 / (2 * 1000) } else { 0 };
    let temp = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
    pr_info!("  [{}] Fan1={} Fan2={} GPU={}C\n", label, rpm_f1, rpm_f2, temp);
}

struct XePcode {
    mmio_base: *mut core::ffi::c_void,
}

unsafe impl Send for XePcode {}
unsafe impl Sync for XePcode {}

impl kernel::Module for XePcode {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        pr_info!("=== Phase 14 ===\n");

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

        unsafe { measure_fans(mmio_base, "baseline") };

        // ---------------------------------------------------------------
        // 14A: param2 as fan speed (cmd=0x7D, subcmd=0, DATA0=0)
        // ---------------------------------------------------------------
        pr_info!("=== 14A: param2 as speed ===\n");

        // param2=1 (1% or lowest)
        pr_info!("--- 0x7D sub=0 param2=1 ---\n");
        let (d0, _, s) = unsafe { pcode_send(mmio_base, 0x7D, 0, 1, 0, 0) };
        pr_info!("  s={:#04x} d0={:#010x}\n", s, d0);
        unsafe { bindings::msleep(10_000) };
        unsafe { measure_fans(mmio_base, "p2=1") };

        // param2=100 (100%)
        pr_info!("--- 0x7D sub=0 param2=100 ---\n");
        let (d0, _, s) = unsafe { pcode_send(mmio_base, 0x7D, 0, 100, 0, 0) };
        pr_info!("  s={:#04x} d0={:#010x}\n", s, d0);
        unsafe { bindings::msleep(10_000) };
        unsafe { measure_fans(mmio_base, "p2=100") };

        // param2=1 again
        pr_info!("--- 0x7D sub=0 param2=1 again ---\n");
        unsafe { pcode_send(mmio_base, 0x7D, 0, 1, 0, 0) };
        unsafe { bindings::msleep(10_000) };
        unsafe { measure_fans(mmio_base, "p2=1 again") };

        // ---------------------------------------------------------------
        // 14B: param2 as speed with different subcmds
        // ---------------------------------------------------------------
        pr_info!("=== 14B: param2=100 with subcmds 0-8 ===\n");
        for subcmd in 0u8..=8 {
            let (d0, _, s) = unsafe { pcode_send(mmio_base, 0x7D, subcmd, 100, 0, 0) };
            pr_info!("  sub={} p2=100: s={:#04x} d0={:#010x}\n", subcmd, s, d0);
        }
        unsafe { bindings::msleep(10_000) };
        unsafe { measure_fans(mmio_base, "after p2=100 all subs") };

        // ---------------------------------------------------------------
        // 14C: Active PCODE cmds with non-zero DATA0
        // 0x08, 0x09 returned ERR=0x10 (ILLEGAL_DATA) with DATA0=0
        // Maybe they want specific input to function
        // ---------------------------------------------------------------
        pr_info!("=== 14C: cmds 0x08/0x09 with DATA0 ===\n");

        // cmd 0x08 with various DATA0
        let test_data: [u32; 5] = [1, 50, 100, 0x7D, 0xFFFF];
        for &d in &test_data {
            let (d0, d1, s) = unsafe { pcode_send(mmio_base, 0x08, 0, 0, d, 0) };
            pr_info!("  0x08 d0in={}: s={:#04x} d0={:#010x} d1={:#010x}\n", d, s, d0, d1);
        }

        // cmd 0x09 with various DATA0
        for &d in &test_data {
            let (d0, d1, s) = unsafe { pcode_send(mmio_base, 0x09, 0, 0, d, 0) };
            pr_info!("  0x09 d0in={}: s={:#04x} d0={:#010x} d1={:#010x}\n", d, s, d0, d1);
        }

        // ---------------------------------------------------------------
        // 14D: Scan ALL 256 PCODE commands with DATA0=100
        // We only scanned with DATA0=0 before. Some commands might
        // only activate when DATA0 is non-zero.
        // ---------------------------------------------------------------
        pr_info!("=== 14D: Full PCODE scan with DATA0=100 ===\n");
        unsafe { measure_fans(mmio_base, "14D-before") };

        for cmd in 0x00u16..=0xFF {
            // Skip 0x7D (already tested extensively)
            if cmd == 0x7D { continue; }
            let (d0, d1, s) = unsafe { pcode_send(mmio_base, cmd as u8, 0, 0, 100, 0) };
            if s == 0xFF {
                // timeout — skip
            } else if s != 0 {
                // Only log if different from DATA0=0 scan (most will be same errors)
                // Log all errors for commands that were ok+zeros before
                if cmd == 0x03 || cmd == 0x06 || cmd == 0x07 || cmd == 0x0C
                    || cmd == 0x0F || cmd == 0x1A || cmd == 0x1C || cmd == 0x1F
                    || cmd == 0x23 || cmd == 0x24 || cmd == 0x6F || cmd == 0x70
                    || cmd == 0x73 || cmd == 0x76 || cmd == 0x7E {
                    pr_info!("  cmd={:#04x} d0in=100 ERR={:#04x}\n", cmd, s);
                }
            } else if d0 != 0 || d1 != 0 {
                pr_info!("  cmd={:#04x} d0in=100 → d0={:#010x} d1={:#010x} ***\n", cmd, d0, d1);
            } else {
                // ok+zeros with DATA0=100 — was it also ok+zeros with DATA0=0?
                // Only log if it was NOT ok+zeros before (i.e., it returned data or error)
                if cmd == 0x08 || cmd == 0x09 || cmd == 0x0D {
                    pr_info!("  cmd={:#04x} d0in=100 → ok+zeros (was ERR before!)\n", cmd);
                }
            }
        }

        unsafe { measure_fans(mmio_base, "14D-after") };
        pr_info!("=== Phase 14 end ===\n");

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
