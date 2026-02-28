// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU PCODE mailbox probe + fan/thermal readout.
//!
//! Phase 3: Accurate fan RPM via ktime, per-fan register block analysis,
//! PCODE fan command probing with param2 encoding and DATA1 reads.
//!
//! This module does NOT bind the PCI device. It locates the GPU via
//! `pci_get_class`, reads BAR0, and maps the register region directly.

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
// Fan / thermal MMIO registers
// ---------------------------------------------------------------------------

/// Fan pulse counter base addresses (stride 0x30, 12 DWORDs per block).
const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;
const FAN_BLOCK_SIZE: usize = 0x30;
/// Number of DWORDs per fan block.
const FAN_BLOCK_DWORDS: usize = FAN_BLOCK_SIZE / 4;

/// GT_PERF_STATUS — bits [10:0] = voltage in units of 2.5 mV.
const GT_PERF_STATUS: usize = 0x13_81B4;

/// Package temperature (DG2: 0x145978, BMG: 0x138434).
const PKG_TEMP_DG2: usize = 0x14_5978;
const PKG_TEMP_BMG: usize = 0x13_8434;

/// VRAM temperature.
const VRAM_TEMP: usize = 0x13_82C0;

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
    description: "Intel Arc GPU fan/thermal probe (Phase 3)",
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

/// Issue a PCODE mailbox command and return (err_code, data0, data1).
///
/// # Safety
/// `base` must cover PCODE registers.
unsafe fn pcode_cmd(
    base: *mut core::ffi::c_void,
    cmd: u32,
    data0_in: u32,
) -> Result<(u32, u32, u32)> {
    unsafe { mmio_write32(base, PCODE_DATA0, data0_in) };
    unsafe { mmio_write32(base, PCODE_MAILBOX, cmd | PCODE_READY) };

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
// Phase 3 probes
// ---------------------------------------------------------------------------

/// Read fan RPM using ktime for accurate timing.
/// Takes two pulse counter readings 200ms apart via msleep.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn read_fan_rpm(base: *mut core::ffi::c_void) {
    pr_info!("--- Fan RPM (ktime + msleep) ---\n");

    let fans: [(usize, &str); 2] = [
        (FAN_1_BASE, "Fan 1"),
        (FAN_2_BASE, "Fan 2"),
    ];

    // First sample + timestamp (ktime_t is i64 nanoseconds)
    let t1 = unsafe { bindings::ktime_get() };
    let mut s1 = [0u32; 2];
    for (i, &(reg, _)) in fans.iter().enumerate() {
        s1[i] = unsafe { mmio_read32(base, reg) };
    }

    // Sleep 200ms for measurable delta
    unsafe { bindings::msleep(200) };

    // Second sample + timestamp
    let t2 = unsafe { bindings::ktime_get() };
    let elapsed_ms = ((t2 - t1) / 1_000_000) as u64;

    for (i, &(reg, name)) in fans.iter().enumerate() {
        let s2 = unsafe { mmio_read32(base, reg) };
        let delta = s2.wrapping_sub(s1[i]);
        // 2 pulses per rotation: rotations = delta / 2
        // RPM = rotations * 60000 / elapsed_ms
        let rpm = if elapsed_ms > 0 && delta > 0 {
            (delta as u64) * 60_000 / (2 * elapsed_ms)
        } else {
            0
        };
        pr_info!(
            "  {}: cnt1={} cnt2={} delta={} elapsed={}ms rpm={}\n",
            name,
            s1[i],
            s2,
            delta,
            elapsed_ms,
            rpm
        );
    }
}

/// Dump all 12 DWORDs in each fan block, twice with 100ms delay,
/// to identify counters (values that change) vs config (static).
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn dump_fan_blocks(base: *mut core::ffi::c_void) {
    pr_info!("--- Per-fan block register dump (2 samples, 100ms apart) ---\n");

    let blocks: [(usize, &str); 2] = [
        (FAN_1_BASE, "Fan1"),
        (FAN_2_BASE, "Fan2"),
    ];

    for &(block_base, name) in blocks.iter() {
        // First sample
        let mut s1 = [0u32; 12];
        for j in 0..FAN_BLOCK_DWORDS {
            s1[j] = unsafe { mmio_read32(base, block_base + j * 4) };
        }

        unsafe { bindings::msleep(100) };

        // Second sample + diff
        pr_info!("  [{}] base={:#08x}\n", name, block_base);
        for j in 0..FAN_BLOCK_DWORDS {
            let s2 = unsafe { mmio_read32(base, block_base + j * 4) };
            let addr = block_base + j * 4;
            let delta = s2.wrapping_sub(s1[j]);
            if s1[j] != 0 || s2 != 0 {
                let tag = if delta != 0 { "COUNTER" } else { "static " };
                pr_info!(
                    "    +{:#04x} [{:#08x}] = {:#010x} -> {:#010x} d={} ({})\n",
                    j * 4,
                    addr,
                    s1[j],
                    s2,
                    delta,
                    tag
                );
            }
        }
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

    pr_info!("  PKG_TEMP (DG2 0x145978): {:#010x} = {} C\n", pkg_dg2, pkg_dg2);
    pr_info!("  PKG_TEMP (BMG 0x138434): {:#010x}\n", pkg_bmg);
    pr_info!("  VRAM_TEMP    (0x1382c0): {:#010x} = {} C\n", vram, vram);

    let voltage_raw = gt_perf & 0x7FF;
    let voltage_mv = voltage_raw * 25 / 10;
    pr_info!(
        "  GT_PERF_STATUS (0x1381b4): {:#010x} => voltage ~{} mV\n",
        gt_perf,
        voltage_mv
    );
}

/// Probe PCODE 0x7D (FAN_SPEED_CONTROL) with multiple encodings:
///   1. Subcmds 0x0-0xF with fan_idx in DATA0 (Phase 2 style)
///   2. Subcmds 0x0-0xF with fan_idx in param2 (bits [23:16] of cmd)
///   3. Windows-style packed DATA0: (temp << 16) | speed_percent
/// Also reads DATA1 from every response.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn probe_fan_pcode(base: *mut core::ffi::c_void) {
    pr_info!("--- PCODE 0x7D experiments ---\n");

    // Experiment 1: subcmds with fan_idx in param2 (bits 23:16)
    pr_info!("  [exp1] fan_idx in param2 (cmd bits 23:16):\n");
    for subcmd in 0x0..=0xF_u32 {
        for fan_idx in 0..=1_u32 {
            let cmd = CMD_FAN_SPEED | (subcmd << 8) | (fan_idx << 16);
            match unsafe { pcode_cmd(base, cmd, 0) } {
                Ok((err, d0, d1)) => {
                    if (err == PCODE_OK && (d0 != 0 || d1 != 0)) || err != PCODE_OK {
                        pr_info!(
                            "    sub={:#x} p2={}: {} d0={:#010x} d1={:#010x}\n",
                            subcmd, fan_idx, pcode_err_str(err), d0, d1
                        );
                    }
                }
                Err(_) => {
                    pr_info!("    sub={:#x} p2={}: TIMEOUT\n", subcmd, fan_idx);
                }
            }
        }
    }

    // Experiment 2: subcmd 0x0-0x3 with Windows-style packed DATA0
    // Read-only probes: speed=0 should be safe (not setting anything)
    pr_info!("  [exp2] Windows-style packed DATA0 (temp:speed 16:16):\n");
    let temps: [u32; 3] = [0, 50, 80];
    for subcmd in 0x0..=0x5_u32 {
        for &temp in temps.iter() {
            // DATA0 = (temp << 16) | 0  (speed = 0, read-style)
            let packed = temp << 16;
            let cmd = CMD_FAN_SPEED | (subcmd << 8);
            match unsafe { pcode_cmd(base, cmd, packed) } {
                Ok((err, d0, d1)) => {
                    if (err == PCODE_OK && (d0 != packed || d1 != 0)) || err != PCODE_OK {
                        pr_info!(
                            "    sub={:#x} data={:#010x}: {} d0={:#010x} d1={:#010x}\n",
                            subcmd, packed, pcode_err_str(err), d0, d1
                        );
                    }
                }
                Err(_) => {
                    pr_info!("    sub={:#x} data={:#010x}: TIMEOUT\n", subcmd, packed);
                }
            }
        }
    }

    // Experiment 3: subcmds with both param2 AND data0 set
    pr_info!("  [exp3] param2=fan_idx + DATA0=subcmd-specific:\n");
    for subcmd in 0x0..=0x8_u32 {
        let cmd = CMD_FAN_SPEED | (subcmd << 8) | (0 << 16); // fan 0
        // Try data values 0, 1, 0xFF, 0xFFFF
        let data_vals: [u32; 4] = [0, 1, 0xFF, 0xFFFF];
        for &dv in data_vals.iter() {
            match unsafe { pcode_cmd(base, cmd, dv) } {
                Ok((err, d0, d1)) => {
                    if (err == PCODE_OK && (d0 != dv || d1 != 0)) || err != PCODE_OK {
                        pr_info!(
                            "    sub={:#x} data={:#x}: {} d0={:#010x} d1={:#010x}\n",
                            subcmd, dv, pcode_err_str(err), d0, d1
                        );
                    }
                }
                Err(_) => {
                    pr_info!("    sub={:#x} data={:#x}: TIMEOUT\n", subcmd, dv);
                }
            }
        }
    }
}

/// Probe THERMAL_INFO (0x25) subcommands.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn probe_thermal_pcode(base: *mut core::ffi::c_void) {
    pr_info!("--- THERMAL_INFO PCODE (0x25) ---\n");

    for subcmd in 0x0..=0xF_u32 {
        let cmd = CMD_THERMAL_INFO | (subcmd << 8);
        match unsafe { pcode_cmd(base, cmd, 0) } {
            Ok((err, d0, d1)) => {
                if err == PCODE_OK && (d0 != 0 || d1 != 0) {
                    pr_info!(
                        "  sub={:#x}: OK d0={:#010x} d1={:#010x}\n",
                        subcmd, d0, d1
                    );
                } else if err != PCODE_OK {
                    pr_info!(
                        "  sub={:#x}: {} (err={:#x})\n",
                        subcmd, pcode_err_str(err), err
                    );
                }
            }
            Err(_) => {
                pr_info!("  sub={:#x}: TIMEOUT\n", subcmd);
            }
        }
    }
}

/// Run all Phase 3 probes.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer covering all accessed registers.
unsafe fn run_probes(base: *mut core::ffi::c_void) {
    pr_info!("=== Phase 3 probe begin ===\n");

    unsafe { read_fan_rpm(base) };
    unsafe { dump_fan_blocks(base) };
    unsafe { read_thermals(base) };
    unsafe { probe_fan_pcode(base) };
    unsafe { probe_thermal_pcode(base) };

    pr_info!("=== Phase 3 probe end ===\n");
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
        pr_info!("loading — Phase 3 fan/thermal probe\n");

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
