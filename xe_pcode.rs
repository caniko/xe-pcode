// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU PCODE mailbox probe + fan/thermal readout.
//!
//! Phase 2: Reads fan RPM from MMIO pulse counter registers, GPU/VRAM
//! temperatures, voltage, and probes PCODE fan commands with data inputs.
//!
//! This module does NOT bind the PCI device (xe already owns it). Instead it
//! locates the GPU via `pci_get_class`, reads BAR0, and maps the register
//! region directly.

use kernel::bindings;
use kernel::prelude::*;

// ---------------------------------------------------------------------------
// PCODE mailbox registers
// ---------------------------------------------------------------------------

const PCODE_MAILBOX: usize = 0x13_8124;
const PCODE_DATA0: usize = 0x13_8128;
#[allow(dead_code)]
const PCODE_DATA1: usize = 0x13_812C;

const PCODE_READY: u32 = 1 << 31;
const PCODE_POLL_LIMIT: u32 = 10_000;

// ---------------------------------------------------------------------------
// PCODE error codes
// ---------------------------------------------------------------------------

const PCODE_OK: u32 = 0x0;
const PCODE_ILLEGAL_CMD: u32 = 0x1;
const PCODE_TIMEOUT_ERR: u32 = 0x2;
const PCODE_ILLEGAL_DATA: u32 = 0x3;
const PCODE_ILLEGAL_SUBCMD: u32 = 0x4;
const PCODE_LOCKED: u32 = 0x6;
const PCODE_GT_RATIO_OOR: u32 = 0x10;
const PCODE_REJECTED: u32 = 0x11;

// ---------------------------------------------------------------------------
// PCODE commands
// ---------------------------------------------------------------------------

const CMD_FAN_SPEED: u32 = 0x7D;
const CMD_THERMAL_INFO: u32 = 0x25;

// ---------------------------------------------------------------------------
// Fan / thermal MMIO registers (from xe_pcode_regs.h, xe_hwmon.c)
// ---------------------------------------------------------------------------

/// Fan 1 pulse counter (2 pulses per rotation, monotonically increasing).
const FAN_1_SPEED: usize = 0x13_8140;
/// Fan 2 pulse counter.
const FAN_2_SPEED: usize = 0x13_8170;
/// Fan 3 pulse counter.
const FAN_3_SPEED: usize = 0x13_81A0;

/// GT_PERF_STATUS — bits [10:0] = voltage in units of 2.5 mV.
const GT_PERF_STATUS: usize = 0x13_81B4;

/// Package temperature (DG2: 0x145978, BMG: 0x138434).
/// We read both and report whichever is non-zero.
const PKG_TEMP_DG2: usize = 0x14_5978;
const PKG_TEMP_BMG: usize = 0x13_8434;

/// VRAM temperature (BMG).
const VRAM_TEMP: usize = 0x13_82C0;

/// We scan the register neighborhood around the fan pulse counters
/// looking for any PWM duty-cycle or fan-control registers.
/// Range: 0x138130 – 0x1381D0 (stride 4).
const FAN_REGION_START: usize = 0x13_8130;
const FAN_REGION_END: usize = 0x13_81D0;

/// MMIO map size — must cover highest register (0x145978 for DG2 pkg temp).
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
    description: "Intel Arc GPU fan/thermal probe (Phase 2)",
    license: "GPL",
}

// ---------------------------------------------------------------------------
// MMIO helpers
// ---------------------------------------------------------------------------

/// # Safety
/// `base` must be a valid ioremap'd pointer, `offset` within mapped region.
unsafe fn mmio_read32(base: *mut core::ffi::c_void, offset: usize) -> u32 {
    let ptr = unsafe { base.byte_add(offset) as *const u32 };
    unsafe { core::ptr::read_volatile(ptr) }
}

/// # Safety
/// Same as `mmio_read32`.
unsafe fn mmio_write32(base: *mut core::ffi::c_void, offset: usize, val: u32) {
    let ptr = unsafe { base.byte_add(offset) as *mut u32 };
    unsafe { core::ptr::write_volatile(ptr, val) };
}

// ---------------------------------------------------------------------------
// PCODE mailbox I/O
// ---------------------------------------------------------------------------

/// # Safety
/// `base` must cover PCODE registers.
unsafe fn pcode_read(
    base: *mut core::ffi::c_void,
    cmd: u32,
    data: u32,
) -> Result<(u32, u32)> {
    unsafe { mmio_write32(base, PCODE_DATA0, data) };
    unsafe { mmio_write32(base, PCODE_MAILBOX, cmd | PCODE_READY) };

    for _ in 0..PCODE_POLL_LIMIT {
        let mbox = unsafe { mmio_read32(base, PCODE_MAILBOX) };
        if mbox & PCODE_READY == 0 {
            let err_code = mbox & 0xFF;
            let data0 = unsafe { mmio_read32(base, PCODE_DATA0) };
            return Ok((err_code, data0));
        }
        core::hint::spin_loop();
    }

    Err(ETIMEDOUT)
}

fn pcode_err_str(code: u32) -> &'static str {
    match code {
        PCODE_OK => "OK",
        PCODE_ILLEGAL_CMD => "ILLEGAL_CMD",
        PCODE_TIMEOUT_ERR => "TIMEOUT",
        PCODE_ILLEGAL_DATA => "ILLEGAL_DATA",
        PCODE_ILLEGAL_SUBCMD => "ILLEGAL_SUBCMD",
        PCODE_LOCKED => "LOCKED",
        PCODE_GT_RATIO_OOR => "GT_RATIO_OUT_OF_RANGE",
        PCODE_REJECTED => "REJECTED",
        _ => "UNKNOWN",
    }
}

// ---------------------------------------------------------------------------
// Probe logic
// ---------------------------------------------------------------------------

/// Read fan pulse counter registers and compute approximate RPM.
/// Takes two readings ~10ms apart (busy-wait with spin_loop).
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn read_fan_rpm(base: *mut core::ffi::c_void) {
    pr_info!("--- Fan RPM (pulse counter delta) ---\n");

    let regs: [(usize, &str); 3] = [
        (FAN_1_SPEED, "Fan 1"),
        (FAN_2_SPEED, "Fan 2"),
        (FAN_3_SPEED, "Fan 3"),
    ];

    // First sample
    let mut sample1 = [0u32; 3];
    for (i, &(reg, _)) in regs.iter().enumerate() {
        sample1[i] = unsafe { mmio_read32(base, reg) };
    }

    // Busy-wait ~10ms (10_000 iterations of spin_loop ~ a few ms on modern x86).
    // This is coarse but sufficient for a one-shot probe.
    for _ in 0..100_000_u32 {
        core::hint::spin_loop();
    }

    // Second sample
    for (i, &(reg, name)) in regs.iter().enumerate() {
        let s2 = unsafe { mmio_read32(base, reg) };
        let delta = s2.wrapping_sub(sample1[i]);
        pr_info!(
            "  {}: count1={} count2={} delta={}\n",
            name,
            sample1[i],
            s2,
            delta
        );
        // Each delta unit = 0.5 rotations over our sample period.
        // Proper RPM calc needs known time delta — for now just log raw counts.
        // The xe driver uses jiffies; we just report the counter values.
    }
}

/// Read thermal/voltage registers.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn read_thermals(base: *mut core::ffi::c_void) {
    pr_info!("--- Thermal / Voltage ---\n");

    let pkg_dg2 = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
    let pkg_bmg = unsafe { mmio_read32(base, PKG_TEMP_BMG) };
    let vram = unsafe { mmio_read32(base, VRAM_TEMP) };
    let gt_perf = unsafe { mmio_read32(base, GT_PERF_STATUS) };

    pr_info!("  PKG_TEMP (DG2 0x145978): {:#010x}\n", pkg_dg2);
    pr_info!("  PKG_TEMP (BMG 0x138434): {:#010x}\n", pkg_bmg);
    pr_info!("  VRAM_TEMP    (0x1382c0): {:#010x}\n", vram);

    let voltage_raw = gt_perf & 0x7FF;
    // voltage in mV = raw * 2.5
    let voltage_mv = voltage_raw * 25 / 10;
    pr_info!(
        "  GT_PERF_STATUS (0x1381b4): {:#010x} => voltage ~{} mV\n",
        gt_perf,
        voltage_mv
    );
}

/// Dump the register neighborhood around fan pulse counters.
/// Looking for PWM duty, fan mode, or other control registers.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn scan_fan_region(base: *mut core::ffi::c_void) {
    pr_info!("--- Fan region register scan (0x138130-0x1381D0) ---\n");

    let mut offset = FAN_REGION_START;
    while offset <= FAN_REGION_END {
        let val = unsafe { mmio_read32(base, offset) };
        if val != 0 {
            pr_info!("  [{:#08x}] = {:#010x}\n", offset, val);
        }
        offset += 4;
    }
}

/// Probe FAN_SPEED_CONTROL (0x7D) subcommands with various DATA0 inputs.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn probe_fan_pcode(base: *mut core::ffi::c_void) {
    pr_info!("--- FAN_SPEED_CONTROL PCODE (0x7D) ---\n");

    // Subcmd 0x4 = READ_NUM_FANS (known, broken on DG2 but try anyway)
    let cmd = CMD_FAN_SPEED | (0x4 << 8);
    match unsafe { pcode_read(base, cmd, 0) } {
        Ok((err, data)) => {
            pr_info!(
                "  READ_NUM_FANS: {} (err={:#x}) data={:#010x}\n",
                pcode_err_str(err),
                err,
                data
            );
        }
        Err(_) => {
            pr_info!("  READ_NUM_FANS: POLL_TIMEOUT\n");
        }
    }

    // Probe subcmds 0x0-0xF with DATA0 = fan_index (0, 1)
    // to see if any return meaningful data when given a fan index.
    for subcmd in 0x0..=0xF_u32 {
        for fan_idx in 0..=1_u32 {
            let cmd_enc = CMD_FAN_SPEED | (subcmd << 8);
            match unsafe { pcode_read(base, cmd_enc, fan_idx) } {
                Ok((err, data)) => {
                    if err == PCODE_OK && data != 0 {
                        pr_info!(
                            "  subcmd={:#x} fan={}: OK data={:#010x}\n",
                            subcmd,
                            fan_idx,
                            data
                        );
                    } else if err != PCODE_OK {
                        pr_info!(
                            "  subcmd={:#x} fan={}: {} (err={:#x})\n",
                            subcmd,
                            fan_idx,
                            pcode_err_str(err),
                            err
                        );
                    }
                    // Skip logging OK+data=0 (uninteresting)
                }
                Err(_) => {
                    pr_info!(
                        "  subcmd={:#x} fan={}: POLL_TIMEOUT\n",
                        subcmd,
                        fan_idx
                    );
                }
            }
        }
    }
}

/// Probe THERMAL_INFO (0x25) with data inputs.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn probe_thermal_pcode(base: *mut core::ffi::c_void) {
    pr_info!("--- THERMAL_INFO PCODE (0x25) ---\n");

    let subcmds: [(&str, u32); 3] = [
        ("LIMITS", 0x0),
        ("CONFIG", 0x1),
        ("DATA", 0x2),
    ];

    for &(name, subcmd) in subcmds.iter() {
        let cmd = CMD_THERMAL_INFO | (subcmd << 8);
        match unsafe { pcode_read(base, cmd, 0) } {
            Ok((err, data)) => {
                pr_info!(
                    "  {}: {} (err={:#x}) data={:#010x}\n",
                    name,
                    pcode_err_str(err),
                    err,
                    data
                );
            }
            Err(_) => {
                pr_info!("  {}: POLL_TIMEOUT\n", name);
            }
        }
    }
}

/// Run all Phase 2 probes.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer covering all accessed registers.
unsafe fn run_probes(base: *mut core::ffi::c_void) {
    pr_info!("=== Phase 2 probe begin ===\n");

    unsafe { read_fan_rpm(base) };
    unsafe { read_thermals(base) };
    unsafe { scan_fan_region(base) };
    unsafe { probe_fan_pcode(base) };
    unsafe { probe_thermal_pcode(base) };

    pr_info!("=== Phase 2 probe end ===\n");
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
        pr_info!("loading — Phase 2 fan/thermal probe\n");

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
                bar0_len,
                MMIO_MAP_SIZE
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

        unsafe { run_probes(mmio_base) };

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
