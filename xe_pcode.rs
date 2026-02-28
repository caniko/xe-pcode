// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU PCODE mailbox probe + fan/thermal readout.
//!
//! Phase 4: Targeted PCODE 0x7D probing based on Windows KMD reverse
//! engineering. Tests discovered sub-commands (0x00-0x07, 0xFF), reads
//! undocumented fan block registers (status, config, interrupt), and
//! attempts fan table write path.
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
#[allow(dead_code)]
const PCODE_TIMEOUT_ERR: u32 = 0x2;
const PCODE_ILLEGAL_DATA: u32 = 0x3;
const PCODE_ILLEGAL_SUBCMD: u32 = 0x4;
const PCODE_LOCKED: u32 = 0x6;
const PCODE_GT_RATIO_OOR: u32 = 0x10;
const PCODE_REJECTED: u32 = 0x11;

// ---------------------------------------------------------------------------
// PCODE commands & sub-commands (from KMD RE)
// ---------------------------------------------------------------------------

const CMD_FAN_SPEED: u32 = 0x7D;
const CMD_THERMAL_INFO: u32 = 0x25;

/// KMD-discovered 0x7D sub-commands:
const FSC_COMMIT_TABLE: u32 = 0x00;
const FSC_WRITE_ENTRY: u32 = 0x01;
const FSC_READ_CONFIG: u32 = 0x03;
const FSC_READ_FAN_COUNT: u32 = 0x04;
const FSC_READ_TABLE_SIZE: u32 = 0x05;
const FSC_READ_FAN_SPEED: u32 = 0x07;
const FSC_RESET_AUTO: u32 = 0xFF;

// ---------------------------------------------------------------------------
// Fan / thermal MMIO registers
// ---------------------------------------------------------------------------

const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;
const FAN_BLOCK_SIZE: usize = 0x30;
const FAN_BLOCK_DWORDS: usize = FAN_BLOCK_SIZE / 4;

/// Newly discovered from KMD RE — per-fan offsets within each block:
const FAN_OFF_PULSE: usize = 0x00; // +0x00: Pulse counter (READ, shr 1 = rotations)
const FAN_OFF_STATUS: usize = 0x04; // +0x04: Fan status/enable, bit 0 = present
const FAN_OFF_CONFIG: usize = 0x18; // +0x18: Config register (KMD writes 0x80008000)
const FAN_OFF_IRQ: usize = 0x20; // +0x20: Interrupt status, bit 4 = fan event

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
    description: "Intel Arc GPU fan probe (Phase 4 — KMD-informed)",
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

/// Issue a PCODE mailbox command. Returns (err_code, data0_out, data1_out).
///
/// The KMD writes BOTH DATA0 and DATA1 before issuing the command, and
/// reads both back after completion.
///
/// Command word format: `READY | (param2 << 16) | (subcmd << 8) | cmd`
///
/// # Safety
/// `base` must cover PCODE registers.
unsafe fn pcode_cmd(
    base: *mut core::ffi::c_void,
    cmd_word: u32,
    data0_in: u32,
    data1_in: u32,
) -> Result<(u32, u32, u32)> {
    // Write DATA0 and DATA1 before issuing command (matches KMD protocol)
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

/// Convenience: build cmd word from components.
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
// Phase 4 probes
// ---------------------------------------------------------------------------

/// Read fan RPM using ktime for accurate timing.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn read_fan_rpm(base: *mut core::ffi::c_void) {
    pr_info!("--- Fan RPM (ktime + msleep) ---\n");

    let fans: [(usize, &str); 2] = [(FAN_1_BASE, "Fan 1"), (FAN_2_BASE, "Fan 2")];

    let t1 = unsafe { bindings::ktime_get() };
    let mut s1 = [0u32; 2];
    for (i, &(reg, _)) in fans.iter().enumerate() {
        s1[i] = unsafe { mmio_read32(base, reg) };
    }

    unsafe { bindings::msleep(200) };

    let t2 = unsafe { bindings::ktime_get() };
    let elapsed_ms = ((t2 - t1) / 1_000_000) as u64;

    for (i, &(reg, name)) in fans.iter().enumerate() {
        let s2 = unsafe { mmio_read32(base, reg) };
        let delta = s2.wrapping_sub(s1[i]);
        let rpm = if elapsed_ms > 0 && delta > 0 {
            (delta as u64) * 60_000 / (2 * elapsed_ms)
        } else {
            0
        };
        pr_info!(
            "  {}: cnt1={} cnt2={} delta={} elapsed={}ms rpm={}\n",
            name, s1[i], s2, delta, elapsed_ms, rpm
        );
    }
}

/// Read the KMD-discovered per-fan registers.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn read_fan_kmd_regs(base: *mut core::ffi::c_void) {
    pr_info!("--- Fan block registers (KMD-discovered) ---\n");

    let blocks: [(usize, &str); 2] = [(FAN_1_BASE, "Fan1"), (FAN_2_BASE, "Fan2")];

    for &(block_base, name) in blocks.iter() {
        let pulse = unsafe { mmio_read32(base, block_base + FAN_OFF_PULSE) };
        let status = unsafe { mmio_read32(base, block_base + FAN_OFF_STATUS) };
        let config = unsafe { mmio_read32(base, block_base + FAN_OFF_CONFIG) };
        let irq = unsafe { mmio_read32(base, block_base + FAN_OFF_IRQ) };

        // Also read the firmware-internal registers from Phase 3
        let fw_08 = unsafe { mmio_read32(base, block_base + 0x08) };
        let fw_0c = unsafe { mmio_read32(base, block_base + 0x0C) };
        let fw_1c = unsafe { mmio_read32(base, block_base + 0x1C) };
        let fw_2c = unsafe { mmio_read32(base, block_base + 0x2C) };

        pr_info!("  [{}] base={:#08x}\n", name, block_base);
        pr_info!(
            "    +0x00 PULSE:  {:#010x} (rotations = {})\n",
            pulse,
            pulse >> 1
        );
        pr_info!(
            "    +0x04 STATUS: {:#010x} (present={})\n",
            status,
            status & 1
        );
        pr_info!("    +0x08 FW_08:  {:#010x}\n", fw_08);
        pr_info!("    +0x0C FW_0C:  {:#010x}\n", fw_0c);
        pr_info!("    +0x18 CONFIG: {:#010x}\n", config);
        pr_info!(
            "    +0x1C FW_1C:  {:#010x}\n",
            fw_1c
        );
        pr_info!(
            "    +0x20 IRQ:    {:#010x} (fan_event={})\n",
            irq,
            (irq >> 4) & 1
        );
        pr_info!("    +0x2C FW_2C:  {:#010x}\n", fw_2c);
    }
}

/// Full fan block register dump with COUNTER/static classification.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn dump_fan_blocks(base: *mut core::ffi::c_void) {
    pr_info!("--- Per-fan block register dump (2 samples, 100ms apart) ---\n");

    let blocks: [(usize, &str); 2] = [(FAN_1_BASE, "Fan1"), (FAN_2_BASE, "Fan2")];

    for &(block_base, name) in blocks.iter() {
        let mut s1 = [0u32; 12];
        for j in 0..FAN_BLOCK_DWORDS {
            s1[j] = unsafe { mmio_read32(base, block_base + j * 4) };
        }

        unsafe { bindings::msleep(100) };

        pr_info!("  [{}] base={:#08x}\n", name, block_base);
        for j in 0..FAN_BLOCK_DWORDS {
            let s2 = unsafe { mmio_read32(base, block_base + j * 4) };
            let addr = block_base + j * 4;
            let delta = s2.wrapping_sub(s1[j]);
            if s1[j] != 0 || s2 != 0 {
                let tag = if delta != 0 { "COUNTER" } else { "static " };
                pr_info!(
                    "    +{:#04x} [{:#08x}] = {:#010x} -> {:#010x} d={} ({})\n",
                    j * 4, addr, s1[j], s2, delta, tag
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
    let vram = unsafe { mmio_read32(base, VRAM_TEMP) };
    let gt_perf = unsafe { mmio_read32(base, GT_PERF_STATUS) };

    pr_info!(
        "  PKG_TEMP (DG2 0x145978): {:#010x} = {} C\n",
        pkg_dg2, pkg_dg2
    );
    pr_info!("  VRAM_TEMP    (0x1382c0): {:#010x} = {} C\n", vram, vram);

    let voltage_raw = gt_perf & 0x7FF;
    let voltage_mv = voltage_raw * 25 / 10;
    pr_info!(
        "  GT_PERF_STATUS (0x1381b4): {:#010x} => voltage ~{} mV\n",
        gt_perf, voltage_mv
    );
}

/// Targeted PCODE 0x7D probing using KMD-discovered sub-commands.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn probe_fan_pcode_targeted(base: *mut core::ffi::c_void) {
    pr_info!("--- PCODE 0x7D targeted probe (KMD sub-commands) ---\n");

    // ---------------------------------------------------------------
    // Read-only sub-commands
    // ---------------------------------------------------------------

    // Sub 0x04: Read fan count (KMD uses POPCNT on result)
    pr_info!("  [sub 0x04] Read fan count:\n");
    for param2 in 0..=2_u32 {
        let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_READ_FAN_COUNT, param2);
        match unsafe { pcode_cmd(base, cmd, 0, 0) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "    p2={}: {} d0={:#010x} d1={:#010x}\n",
                    param2, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("    p2={}: TIMEOUT\n", param2),
        }
    }

    // Sub 0x03: Read fan config/capability
    pr_info!("  [sub 0x03] Read fan config:\n");
    for param2 in 0..=2_u32 {
        let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_READ_CONFIG, param2);
        // Try with various DATA0 values — config reads may need specific input
        for &d0_in in &[0u32, 1, 2, 0xFF] {
            match unsafe { pcode_cmd(base, cmd, d0_in, 0) } {
                Ok((err, d0, d1)) => {
                    if d0 != d0_in || d1 != 0 || err != PCODE_OK {
                        pr_info!(
                            "    p2={} d0_in={:#x}: {} d0={:#010x} d1={:#010x}\n",
                            param2, d0_in, pcode_err_str(err), d0, d1
                        );
                    }
                }
                Err(_) => pr_info!("    p2={} d0_in={:#x}: TIMEOUT\n", param2, d0_in),
            }
        }
    }

    // Sub 0x05: Read total fan table size
    pr_info!("  [sub 0x05] Read fan table size:\n");
    for param2 in 0..=2_u32 {
        let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_READ_TABLE_SIZE, param2);
        match unsafe { pcode_cmd(base, cmd, 0, 0) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "    p2={}: {} d0={:#010x} d1={:#010x}\n",
                    param2, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("    p2={}: TIMEOUT\n", param2),
        }
    }

    // Sub 0x07: Read fan speed (returns temp+speed pair in KMD)
    pr_info!("  [sub 0x07] Read fan speed:\n");
    for param2 in 0..=2_u32 {
        let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_READ_FAN_SPEED, param2);
        // Try different DATA0 inputs — might need fan index or table index
        for &d0_in in &[0u32, 1, 2, 0xFF] {
            match unsafe { pcode_cmd(base, cmd, d0_in, 0) } {
                Ok((err, d0, d1)) => {
                    if d0 != d0_in || d1 != 0 || err != PCODE_OK {
                        pr_info!(
                            "    p2={} d0_in={:#x}: {} d0={:#010x} d1={:#010x}\n",
                            param2, d0_in, pcode_err_str(err), d0, d1
                        );
                    }
                }
                Err(_) => pr_info!("    p2={} d0_in={:#x}: TIMEOUT\n", param2, d0_in),
            }
        }
    }

    // Sub 0x06: Not in KMD — probe to see if firmware has it
    pr_info!("  [sub 0x06] Unknown/probe:\n");
    for param2 in 0..=1_u32 {
        let cmd = mbox_cmd(CMD_FAN_SPEED, 0x06, param2);
        match unsafe { pcode_cmd(base, cmd, 0, 0) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "    p2={}: {} d0={:#010x} d1={:#010x}\n",
                    param2, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("    p2={}: TIMEOUT\n", param2),
        }
    }

    // Sub 0x02: Also not in KMD table — probe
    pr_info!("  [sub 0x02] Unknown/probe:\n");
    for param2 in 0..=1_u32 {
        let cmd = mbox_cmd(CMD_FAN_SPEED, 0x02, param2);
        match unsafe { pcode_cmd(base, cmd, 0, 0) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "    p2={}: {} d0={:#010x} d1={:#010x}\n",
                    param2, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("    p2={}: TIMEOUT\n", param2),
        }
    }

    // ---------------------------------------------------------------
    // Sub 0xFF: Reset to automatic (write, but safe — restores default)
    // ---------------------------------------------------------------
    pr_info!("  [sub 0xFF] Reset to auto:\n");
    for param2 in 0..=1_u32 {
        let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_RESET_AUTO, param2);
        match unsafe { pcode_cmd(base, cmd, 0, 0) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "    p2={}: {} d0={:#010x} d1={:#010x}\n",
                    param2, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("    p2={}: TIMEOUT\n", param2),
        }
    }

    // ---------------------------------------------------------------
    // Fan table write experiment (sub 0x01 + 0x00)
    // Safe: writes 100% at all temperatures (worst case: fans go full speed)
    // The KMD gates this to BMG, but PCODE firmware might still accept it.
    // ---------------------------------------------------------------
    pr_info!("  [sub 0x01+0x00] Fan table write experiment:\n");

    // KMD encoding for fan points: data = ((entry >> 8) & 0xFF00) | (entry & 0xFF)
    // FanPoint: bits[15:0]=temp_C, bits[31:16]=speed_percent
    // A safe entry: 40C -> 100%, packed = (100 << 16) | 40 = 0x00640028
    // Encoded: ((0x00640028 >> 8) & 0xFF00) | (0x00640028 & 0xFF) = 0x0000 | 0x28 = 0x28
    // Hmm, that loses the speed info. The param2 field is 16 bits (bits 31:16 of cmd).
    //
    // Alternative: maybe param2 holds the raw 16-bit packed (temp_8bit:speed_8bit)
    // Or maybe DATA0 holds the full 32-bit fan point.
    //
    // Let's try multiple encodings and see which the firmware accepts.

    // Encoding A: FanPoint in DATA0 (32-bit, temp:speed 16:16)
    let fan_points_a: [(u32, &str); 3] = [
        ((100 << 16) | 40, "40C->100%"),
        ((100 << 16) | 60, "60C->100%"),
        ((100 << 16) | 80, "80C->100%"),
    ];

    // curve_type: 0=default, 1=custom, 2=max
    for curve_type in 0..=2_u32 {
        pr_info!("    Encoding A (DATA0=fanpoint), curve_type={}:\n", curve_type);

        // Write 3 entries
        for (i, &(fan_point, label)) in fan_points_a.iter().enumerate() {
            let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_WRITE_ENTRY, curve_type);
            match unsafe { pcode_cmd(base, cmd, fan_point, i as u32) } {
                Ok((err, d0, d1)) => {
                    pr_info!(
                        "      entry[{}] {}: {} d0={:#010x} d1={:#010x}\n",
                        i, label, pcode_err_str(err), d0, d1
                    );
                }
                Err(_) => pr_info!("      entry[{}] {}: TIMEOUT\n", i, label),
            }
        }

        // Try commit
        let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_COMMIT_TABLE, curve_type);
        match unsafe { pcode_cmd(base, cmd, 3, 0) } {
            // data0=num_entries
            Ok((err, d0, d1)) => {
                pr_info!(
                    "      commit: {} d0={:#010x} d1={:#010x}\n",
                    pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("      commit: TIMEOUT\n"),
        }

        // If anything accepted, immediately reset to auto
        let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_RESET_AUTO, 0);
        let _ = unsafe { pcode_cmd(base, cmd, 0, 0) };
    }

    // Encoding B: KMD-style 16-bit packed in param2
    // pack: temp_byte | (speed_byte << 8)  in param2 (bits 31:16 of cmd)
    pr_info!("    Encoding B (param2=packed temp:speed):\n");
    let packed_points: [(u32, &str); 3] = [
        ((100 << 8) | 40, "40C->100%"),
        ((100 << 8) | 60, "60C->100%"),
        ((100 << 8) | 80, "80C->100%"),
    ];

    for (i, &(packed, label)) in packed_points.iter().enumerate() {
        let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_WRITE_ENTRY, packed);
        match unsafe { pcode_cmd(base, cmd, i as u32, 0) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "      entry[{}] {}: {} d0={:#010x} d1={:#010x}\n",
                    i, label, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("      entry[{}] {}: TIMEOUT\n", i, label),
        }
    }

    // Reset to auto after experiment
    let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_RESET_AUTO, 0);
    let _ = unsafe { pcode_cmd(base, cmd, 0, 0) };
}

/// Probe THERMAL_INFO (0x25) sub-commands with DATA0 inputs.
/// Phase 3 showed 0x4-0xF return ILLEGAL_DATA — meaning they want
/// specific DATA0 input. Try various values.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn probe_thermal_pcode(base: *mut core::ffi::c_void) {
    pr_info!("--- THERMAL_INFO PCODE (0x25) extended ---\n");

    // Sub-commands 0x0-0x3: returned OK+0 in Phase 3
    // Sub-commands 0x4-0xF: returned ILLEGAL_DATA — try with data
    for subcmd in 0x0..=0xF_u32 {
        let cmd = mbox_cmd(CMD_THERMAL_INFO, subcmd, 0);

        // First try with data0=0
        match unsafe { pcode_cmd(base, cmd, 0, 0) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "  sub={:#x} d0_in=0: {} d0={:#010x} d1={:#010x}\n",
                    subcmd, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => {
                pr_info!("  sub={:#x} d0_in=0: TIMEOUT\n", subcmd);
                continue;
            }
        }

        // For sub-commands that returned ILLEGAL_DATA, try non-zero data
        if subcmd >= 0x4 {
            for &d0_in in &[1u32, 2, 0xFF, 0xFFFF, 0x10000, 0x10001] {
                match unsafe { pcode_cmd(base, cmd, d0_in, 0) } {
                    Ok((err, d0, d1)) => {
                        // Only log if different from ILLEGAL_DATA or has data
                        if err != PCODE_ILLEGAL_DATA || d0 != d0_in || d1 != 0 {
                            pr_info!(
                                "  sub={:#x} d0_in={:#x}: {} d0={:#010x} d1={:#010x}\n",
                                subcmd, d0_in, pcode_err_str(err), d0, d1
                            );
                        }
                    }
                    Err(_) => {
                        pr_info!("  sub={:#x} d0_in={:#x}: TIMEOUT\n", subcmd, d0_in);
                    }
                }
            }
        }
    }
}

/// Broad sub-command sweep: test ALL 0x7D sub-commands 0x00-0xFF
/// with param2=0, data0=0, data1=0. Logs only non-trivial responses
/// (non-OK errors, or OK with non-zero data).
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn sweep_fan_subcmds(base: *mut core::ffi::c_void) {
    pr_info!("--- PCODE 0x7D full sub-command sweep (0x00-0xFF) ---\n");

    let mut ok_zero_count = 0u32;
    for subcmd in 0x00..=0xFF_u32 {
        let cmd = mbox_cmd(CMD_FAN_SPEED, subcmd, 0);
        match unsafe { pcode_cmd(base, cmd, 0, 0) } {
            Ok((err, d0, d1)) => {
                if err != PCODE_OK || d0 != 0 || d1 != 0 {
                    pr_info!(
                        "  sub={:#04x}: {} d0={:#010x} d1={:#010x}\n",
                        subcmd, pcode_err_str(err), d0, d1
                    );
                } else {
                    ok_zero_count += 1;
                }
            }
            Err(_) => pr_info!("  sub={:#04x}: TIMEOUT\n", subcmd),
        }
    }
    pr_info!(
        "  ({} sub-commands returned OK+d0=0+d1=0)\n",
        ok_zero_count
    );
}

/// Run all Phase 4 probes.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer covering all accessed registers.
unsafe fn run_probes(base: *mut core::ffi::c_void) {
    pr_info!("=== Phase 4 probe begin ===\n");

    unsafe { read_fan_rpm(base) };
    unsafe { read_fan_kmd_regs(base) };
    unsafe { dump_fan_blocks(base) };
    unsafe { read_thermals(base) };
    unsafe { probe_fan_pcode_targeted(base) };
    unsafe { probe_thermal_pcode(base) };
    unsafe { sweep_fan_subcmds(base) };

    pr_info!("=== Phase 4 probe end ===\n");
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
        pr_info!("loading — Phase 4 KMD-informed probe\n");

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
