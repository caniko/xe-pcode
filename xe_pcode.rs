// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU fan control — Phase 6b: PCODE verification after kernel patch.
//!
//! The i915 kernel is patched to send HOST2GUC_SLPC_REQUEST(FAN_SERVICE)
//! during SLPC init.  This module verifies PCODE 0x7D has woken up,
//! probes all fan sub-commands, and tests duty cycle writes.
//!
//! This module does NOT bind the PCI device — it ioremaps BAR0 directly.

use kernel::bindings;
use kernel::prelude::*;

// ---------------------------------------------------------------------------
// PCODE mailbox registers
// ---------------------------------------------------------------------------

const PCODE_MAILBOX: usize = 0x13_8124;
const PCODE_DATA0: usize = 0x13_8128;
const PCODE_DATA1: usize = 0x13_812C;

const PCODE_READY: u32 = 1 << 31;
const PCODE_POLL_LIMIT: u32 = 10_000;

// ---------------------------------------------------------------------------
// PCODE error codes
// ---------------------------------------------------------------------------

const PCODE_OK: u32 = 0x0;
const PCODE_ILLEGAL_CMD: u32 = 0x1;
#[allow(dead_code)]
const PCODE_TIMEOUT_ERR: u32 = 0x2;
const PCODE_ILLEGAL_DATA: u32 = 0x3;
const PCODE_ILLEGAL_SUBCMD: u32 = 0x4;
const PCODE_LOCKED: u32 = 0x6;
const PCODE_GT_RATIO_OOR: u32 = 0x10;
const PCODE_REJECTED: u32 = 0x11;

// ---------------------------------------------------------------------------
// PCODE commands & sub-commands
// ---------------------------------------------------------------------------

const CMD_FAN_SPEED: u32 = 0x7D;

const FSC_WRITE_DUTY: u32 = 0x01;
const FSC_READ_CONFIG: u32 = 0x03;
const FSC_READ_FAN_COUNT: u32 = 0x04;
const FSC_READ_TABLE_SIZE: u32 = 0x05;
const FSC_READ_FAN_SPEED: u32 = 0x07;
const FSC_RESET_AUTO: u32 = 0xFF;

// ---------------------------------------------------------------------------
// Fan MMIO registers
// ---------------------------------------------------------------------------

const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;

const FAN_OFF_PULSE: usize = 0x00;
const FAN_OFF_STATUS: usize = 0x04;
const FAN_OFF_CONFIG: usize = 0x18;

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
    description: "Intel Arc GPU fan control (Phase 6b — PCODE verify after i915 patch)",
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
// PCODE mailbox I/O
// ---------------------------------------------------------------------------

unsafe fn pcode_cmd(
    base: *mut core::ffi::c_void,
    cmd_word: u32,
    data0_in: u32,
    data1_in: u32,
) -> Result<(u32, u32, u32)> {
    unsafe { mmio_write32(base, PCODE_DATA0, data0_in) };
    unsafe { mmio_write32(base, PCODE_DATA1, data1_in) };
    unsafe { mmio_write32(base, PCODE_MAILBOX, cmd_word | PCODE_READY) };

    for _ in 0..PCODE_POLL_LIMIT {
        let mbox = unsafe { mmio_read32(base, PCODE_MAILBOX) };
        if mbox & PCODE_READY == 0 {
            let err_code = mbox & 0xFF;
            let d0 = unsafe { mmio_read32(base, PCODE_DATA0) };
            let d1 = unsafe { mmio_read32(base, PCODE_DATA1) };
            return Ok((err_code, d0, d1));
        }
        core::hint::spin_loop();
    }

    Err(ETIMEDOUT)
}

fn mbox_cmd(cmd: u32, subcmd: u32, param2: u32) -> u32 {
    (param2 << 16) | (subcmd << 8) | cmd
}

fn pcode_err_str(code: u32) -> &'static str {
    match code {
        PCODE_OK => "OK",
        PCODE_ILLEGAL_CMD => "ILLEGAL_CMD",
        PCODE_TIMEOUT_ERR => "TIMEOUT",
        PCODE_ILLEGAL_DATA => "ILLEGAL_DATA",
        PCODE_ILLEGAL_SUBCMD => "ILLEGAL_SUBCMD",
        PCODE_LOCKED => "LOCKED",
        PCODE_GT_RATIO_OOR => "GT_RATIO_OOR",
        PCODE_REJECTED => "REJECTED",
        _ => "UNKNOWN",
    }
}

// ---------------------------------------------------------------------------
// Probes
// ---------------------------------------------------------------------------

unsafe fn read_fan_rpm(base: *mut core::ffi::c_void) {
    pr_info!("--- Fan RPM ---\n");

    let fans: [(usize, &str); 2] = [(FAN_1_BASE, "Fan1"), (FAN_2_BASE, "Fan2")];

    let t1 = unsafe { bindings::ktime_get() };
    let mut s1 = [0u32; 2];
    for (i, &(reg, _)) in fans.iter().enumerate() {
        s1[i] = unsafe { mmio_read32(base, reg + FAN_OFF_PULSE) };
    }

    unsafe { bindings::msleep(200) };

    let t2 = unsafe { bindings::ktime_get() };
    let elapsed_ms = ((t2 - t1) / 1_000_000) as u64;

    for (i, &(reg, name)) in fans.iter().enumerate() {
        let s2 = unsafe { mmio_read32(base, reg + FAN_OFF_PULSE) };
        let delta = s2.wrapping_sub(s1[i]);
        let rpm = if elapsed_ms > 0 && delta > 0 {
            (delta as u64) * 60_000 / (2 * elapsed_ms)
        } else {
            0
        };
        let status = unsafe { mmio_read32(base, reg + FAN_OFF_STATUS) };
        pr_info!(
            "  {}: delta={} elapsed={}ms rpm={} status={:#x}\n",
            name, delta, elapsed_ms, rpm, status
        );
    }
}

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

unsafe fn dump_fan_regs(base: *mut core::ffi::c_void, block_base: usize, name: &str) {
    let pulse = unsafe { mmio_read32(base, block_base + FAN_OFF_PULSE) };
    let status = unsafe { mmio_read32(base, block_base + FAN_OFF_STATUS) };
    let r08 = unsafe { mmio_read32(base, block_base + 0x08) };
    let r0c = unsafe { mmio_read32(base, block_base + 0x0C) };
    let r10 = unsafe { mmio_read32(base, block_base + 0x10) };
    let r14 = unsafe { mmio_read32(base, block_base + 0x14) };
    let config = unsafe { mmio_read32(base, block_base + FAN_OFF_CONFIG) };
    let r1c = unsafe { mmio_read32(base, block_base + 0x1C) };
    let r20 = unsafe { mmio_read32(base, block_base + 0x20) };
    let r24 = unsafe { mmio_read32(base, block_base + 0x24) };
    let r28 = unsafe { mmio_read32(base, block_base + 0x28) };
    let r2c = unsafe { mmio_read32(base, block_base + 0x2C) };

    pr_info!(
        "  [{}] +00={:#010x} +04={:#010x} +08={:#010x} +0C={:#010x}\n",
        name, pulse, status, r08, r0c
    );
    pr_info!(
        "  [{}] +10={:#010x} +14={:#010x} +18={:#010x} +1C={:#010x}\n",
        name, r10, r14, config, r1c
    );
    pr_info!(
        "  [{}] +20={:#010x} +24={:#010x} +28={:#010x} +2C={:#010x}\n",
        name, r20, r24, r28, r2c
    );
}

/// Main Phase 6b experiment: verify PCODE 0x7D after i915 FAN_SERVICE patch.
unsafe fn run_phase6b(base: *mut core::ffi::c_void) {
    pr_info!("=== Phase 6b: PCODE verify after i915 FAN_SERVICE patch ===\n");

    unsafe { read_thermals(base) };

    // =====================================================================
    // Step 1: Fan register dump (look for changes from FAN_SERVICE init)
    // =====================================================================

    pr_info!("--- Fan registers ---\n");
    unsafe { dump_fan_regs(base, FAN_1_BASE, "Fan1") };
    unsafe { dump_fan_regs(base, FAN_2_BASE, "Fan2") };

    // =====================================================================
    // Step 2: Comprehensive PCODE 0x7D probe
    //
    // If FAN_SERVICE worked, these should now return REAL data instead
    // of all-zeros.
    // =====================================================================

    pr_info!("--- PCODE 0x7D comprehensive probe ---\n");

    let probes: [(u32, u32, u32, u32, &str); 14] = [
        (FSC_READ_FAN_COUNT, 0, 0, 0, "fan_count p2=0"),
        (FSC_READ_FAN_COUNT, 1, 0, 0, "fan_count p2=1"),
        (FSC_READ_CONFIG, 0, 0, 0, "config p2=0"),
        (FSC_READ_CONFIG, 1, 0, 0, "config p2=1"),
        (FSC_READ_TABLE_SIZE, 0, 0, 0, "table_size p2=0"),
        (FSC_READ_TABLE_SIZE, 1, 0, 0, "table_size p2=1"),
        (FSC_READ_FAN_SPEED, 0, 0, 0, "fan_speed p2=0"),
        (FSC_READ_FAN_SPEED, 1, 0, 0, "fan_speed p2=1"),
        (FSC_READ_FAN_SPEED, 0, 1, 0, "fan_speed p2=0 d0=1"),
        (FSC_READ_FAN_SPEED, 1, 1, 0, "fan_speed p2=1 d0=1"),
        // Try sub-commands 0x00, 0x02, 0x06 (unexplored)
        (0x00, 0, 0, 0, "sub=0x00 p2=0"),
        (0x02, 0, 0, 0, "sub=0x02 p2=0"),
        (0x06, 0, 0, 0, "sub=0x06 p2=0"),
        (FSC_RESET_AUTO, 0, 0, 0, "reset_auto (0xFF)"),
    ];

    for &(subcmd, param2, d0_in, d1_in, desc) in probes.iter() {
        let cmd = mbox_cmd(CMD_FAN_SPEED, subcmd, param2);
        match unsafe { pcode_cmd(base, cmd, d0_in, d1_in) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "  {}: {} d0={:#010x} d1={:#010x}\n",
                    desc, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("  {}: TIMEOUT\n", desc),
        }
    }

    // =====================================================================
    // Step 3: Full sub-command sweep (0x00-0x0F)
    //
    // Quick sweep of low sub-commands to find any new ones that respond.
    // =====================================================================

    pr_info!("--- PCODE 0x7D sub-command sweep (0x00-0x0F, p2=0) ---\n");
    for sub in 0..16u32 {
        let cmd = mbox_cmd(CMD_FAN_SPEED, sub, 0);
        match unsafe { pcode_cmd(base, cmd, 0, 0) } {
            Ok((err, d0, d1)) => {
                if err != PCODE_OK || d0 != 0 || d1 != 0 {
                    pr_info!(
                        "  sub={:#04x}: {} d0={:#010x} d1={:#010x} ***\n",
                        sub, pcode_err_str(err), d0, d1
                    );
                } else {
                    pr_info!("  sub={:#04x}: OK d0=0 d1=0\n", sub);
                }
            }
            Err(_) => pr_info!("  sub={:#04x}: TIMEOUT\n", sub),
        }
    }

    // =====================================================================
    // Step 4: Duty cycle write test (only if PCODE seems alive)
    // =====================================================================

    pr_info!("--- PCODE 0x7D duty write test ---\n");

    let duty_tests: [(u32, u32, u32, &str); 4] = [
        (0, 128, 0, "sub=01 p2=0 d0=128"),
        (0, 200, 0, "sub=01 p2=0 d0=200"),
        (1, 128, 0, "sub=01 p2=1 d0=128"),
        (1, 200, 0, "sub=01 p2=1 d0=200"),
    ];

    for &(param2, d0_in, d1_in, desc) in duty_tests.iter() {
        let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_WRITE_DUTY, param2);
        match unsafe { pcode_cmd(base, cmd, d0_in, d1_in) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "  {}: {} d0={:#010x} d1={:#010x}\n",
                    desc, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("  {}: TIMEOUT\n", desc),
        }
    }

    // Read back fan speed after duty writes
    pr_info!("--- Fan speed readback after duty writes ---\n");
    for fan_idx in 0..2u32 {
        let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_READ_FAN_SPEED, fan_idx);
        match unsafe { pcode_cmd(base, cmd, 0, 0) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "  fan{}: {} d0={:#010x} d1={:#010x}\n",
                    fan_idx, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("  fan{}: TIMEOUT\n", fan_idx),
        }
    }

    // =====================================================================
    // Step 5: Fan RPM measurement
    // =====================================================================

    unsafe { read_fan_rpm(base) };

    // =====================================================================
    // Step 6: Reset to auto
    // =====================================================================

    pr_info!("--- Cleanup: reset to auto ---\n");
    let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_RESET_AUTO, 0);
    match unsafe { pcode_cmd(base, cmd, 0, 0) } {
        Ok((err, d0, d1)) => {
            pr_info!(
                "  reset_auto: {} d0={:#010x} d1={:#010x}\n",
                pcode_err_str(err), d0, d1
            );
        }
        Err(_) => pr_info!("  reset_auto: TIMEOUT\n"),
    }

    pr_info!("=== Phase 6b probe end ===\n");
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
        pr_info!("loading — Phase 6b PCODE verify after i915 FAN_SERVICE patch\n");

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

        unsafe { run_phase6b(mmio_base) };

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
