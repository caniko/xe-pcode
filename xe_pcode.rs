// SPDX-License-Identifier: GPL-2.0

//! Phase 13: Isolate the exact PCODE 0x7D subcmd that stops/starts fans.
//! Phase 12 showed fans going to 0 RPM during command sequences and
//! restarting with DATA0=0xFFFF. Test each subcmd individually.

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
    description: "Phase 13 — isolate fan stop/start command",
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
        pr_info!("=== Phase 13: Isolate fan stop/start ===\n");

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

        // Test each subcmd ONE AT A TIME with DATA0=0, wait 5s, measure
        for subcmd in 0u8..=8 {
            let (d0, d1, s) = unsafe { pcode_send(mmio_base, 0x7D, subcmd, 0, 0, 0) };
            pr_info!("sub={} d0in=0 → s={:#04x} d0={:#010x}\n", subcmd, s, d0);
            unsafe { bindings::msleep(5000) };
            let s1 = unsafe { mmio_read32(mmio_base, FAN_1_BASE) };
            unsafe { bindings::msleep(1000) };
            let s2 = unsafe { mmio_read32(mmio_base, FAN_1_BASE) };
            let delta = s2.wrapping_sub(s1) as u64;
            let rpm = if delta > 0 { delta * 60_000 / (2 * 1000) } else { 0 };
            let temp = unsafe { mmio_read32(mmio_base, PKG_TEMP_DG2) };
            pr_info!("  after sub={}: Fan1={} GPU={}C\n", subcmd, rpm, temp);
        }

        // Now try to restart with 0xFFFF on subcmd 0 only
        pr_info!("--- Restart: subcmd 0, DATA0=0xFFFF ---\n");
        unsafe { pcode_send(mmio_base, 0x7D, 0, 0, 0xFFFF, 0) };
        unsafe { bindings::msleep(5000) };
        unsafe { measure_fans(mmio_base, "after restart 0xFFFF") };

        // Try different duty values on subcmd 0
        let duties: [u32; 6] = [0, 25, 50, 75, 100, 0xFFFF];
        for &duty in &duties {
            pr_info!("--- subcmd 0, DATA0={} ---\n", duty);
            unsafe { pcode_send(mmio_base, 0x7D, 0, 0, duty, 0) };
            unsafe { bindings::msleep(5000) };
            let s1 = unsafe { mmio_read32(mmio_base, FAN_1_BASE) };
            unsafe { bindings::msleep(1000) };
            let s2 = unsafe { mmio_read32(mmio_base, FAN_1_BASE) };
            let delta = s2.wrapping_sub(s1) as u64;
            let rpm = if delta > 0 { delta * 60_000 / (2 * 1000) } else { 0 };
            let temp = unsafe { mmio_read32(mmio_base, PKG_TEMP_DG2) };
            pr_info!("  d0={}: Fan1={} GPU={}C\n", duty, rpm, temp);
        }

        pr_info!("=== Phase 13 end ===\n");

        Ok(XePcode { mmio_base })
    }
}

impl Drop for XePcode {
    fn drop(&mut self) {
        // Always restore fans before unloading
        if !self.mmio_base.is_null() {
            pr_info!("restoring fans with 0xFFFF...\n");
            unsafe { pcode_send(self.mmio_base, 0x7D, 0, 0, 0xFFFF, 0) };
            unsafe { bindings::iounmap(self.mmio_base) };
        }
        pr_info!("unloaded\n");
    }
}
