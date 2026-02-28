// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU PCODE mailbox probe + fan/thermal readout.
//!
//! Phase 5: Replicate Windows KMD fan init sequence, then re-probe PCODE.
//!
//! The Windows KMD (igdkmdn64.sys) initializes fan control registers during
//! driver startup. Linux i915/xe never does this. Phase 4 showed all PCODE
//! 0x7D sub-commands return OK+0 (stub) and CONFIG/STATUS registers are
//! uninitialized (0x00). This phase writes the KMD init values and tests
//! whether the PCODE fan interface wakes up.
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

const FSC_COMMIT_TABLE: u32 = 0x00;
const FSC_WRITE_ENTRY: u32 = 0x01;
const FSC_READ_CONFIG: u32 = 0x03;
const FSC_READ_FAN_COUNT: u32 = 0x04;
const FSC_READ_TABLE_SIZE: u32 = 0x05;
const FSC_READ_FAN_SPEED: u32 = 0x07;
const FSC_RESET_AUTO: u32 = 0xFF;

// ---------------------------------------------------------------------------
// Fan MMIO registers (from KMD RE)
// ---------------------------------------------------------------------------

const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;

/// Per-fan block offsets (from KMD disassembly):
const FAN_OFF_PULSE: usize = 0x00; // Pulse counter; KMD ORs bit 0 to enable
const FAN_OFF_STATUS: usize = 0x04; // Bit 0 = fan present
const FAN_OFF_CONFIG: usize = 0x18; // KMD writes 0x80008000
const FAN_OFF_IRQ: usize = 0x20; // KMD writes 0x10 to ack; bit 4 = event

/// KMD init also writes to this register before fan init:
const REG_0x1984: usize = 0x1984;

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
    description: "Intel Arc GPU fan probe (Phase 5 — KMD init experiment)",
    license: "GPL",
}

// ---------------------------------------------------------------------------
// MMIO helpers
// ---------------------------------------------------------------------------

unsafe fn mmio_read32(base: *mut core::ffi::c_void, offset: usize) -> u32 {
    let ptr = unsafe { base.byte_add(offset) as *const u32 };
    unsafe { core::ptr::read_volatile(ptr) }
}

unsafe fn mmio_write32(base: *mut core::ffi::c_void, offset: usize, val: u32) {
    let ptr = unsafe { base.byte_add(offset) as *mut u32 };
    unsafe { core::ptr::write_volatile(ptr, val) };
}

/// Read-modify-write: OR bits into register (like KMD's MMIO_WRITE_OR).
unsafe fn mmio_or32(base: *mut core::ffi::c_void, offset: usize, bits: u32) {
    let val = unsafe { mmio_read32(base, offset) };
    unsafe { mmio_write32(base, offset, val | bits) };
}

/// Read-modify-write: AND mask register (like KMD's MMIO_WRITE_AND).
unsafe fn mmio_and32(base: *mut core::ffi::c_void, offset: usize, mask: u32) {
    let val = unsafe { mmio_read32(base, offset) };
    unsafe { mmio_write32(base, offset, val & mask) };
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
// Register snapshot for before/after comparison
// ---------------------------------------------------------------------------

struct FanBlockSnapshot {
    pulse: u32,
    status: u32,
    fw_08: u32,
    fw_0c: u32,
    config: u32,
    fw_1c: u32,
    irq: u32,
    fw_2c: u32,
}

unsafe fn snapshot_fan_block(base: *mut core::ffi::c_void, block_base: usize) -> FanBlockSnapshot {
    FanBlockSnapshot {
        pulse: unsafe { mmio_read32(base, block_base + FAN_OFF_PULSE) },
        status: unsafe { mmio_read32(base, block_base + FAN_OFF_STATUS) },
        fw_08: unsafe { mmio_read32(base, block_base + 0x08) },
        fw_0c: unsafe { mmio_read32(base, block_base + 0x0C) },
        config: unsafe { mmio_read32(base, block_base + FAN_OFF_CONFIG) },
        fw_1c: unsafe { mmio_read32(base, block_base + 0x1C) },
        irq: unsafe { mmio_read32(base, block_base + FAN_OFF_IRQ) },
        fw_2c: unsafe { mmio_read32(base, block_base + 0x2C) },
    }
}

fn print_fan_snapshot(name: &str, block_base: usize, snap: &FanBlockSnapshot) {
    pr_info!("  [{}] base={:#08x}\n", name, block_base);
    pr_info!("    +0x00 PULSE:  {:#010x}\n", snap.pulse);
    pr_info!(
        "    +0x04 STATUS: {:#010x} (present={})\n",
        snap.status,
        snap.status & 1
    );
    pr_info!("    +0x08 FW_08:  {:#010x}\n", snap.fw_08);
    pr_info!("    +0x0C FW_0C:  {:#010x}\n", snap.fw_0c);
    pr_info!("    +0x18 CONFIG: {:#010x}\n", snap.config);
    pr_info!("    +0x1C FW_1C:  {:#010x}\n", snap.fw_1c);
    pr_info!(
        "    +0x20 IRQ:    {:#010x} (fan_event={})\n",
        snap.irq,
        (snap.irq >> 4) & 1
    );
    pr_info!("    +0x2C FW_2C:  {:#010x}\n", snap.fw_2c);
}

fn print_fan_diff(name: &str, before: &FanBlockSnapshot, after: &FanBlockSnapshot) {
    pr_info!("  [{}] changes:\n", name);
    let fields: [(&str, u32, u32); 8] = [
        ("PULSE  +0x00", before.pulse, after.pulse),
        ("STATUS +0x04", before.status, after.status),
        ("FW_08  +0x08", before.fw_08, after.fw_08),
        ("FW_0C  +0x0C", before.fw_0c, after.fw_0c),
        ("CONFIG +0x18", before.config, after.config),
        ("FW_1C  +0x1C", before.fw_1c, after.fw_1c),
        ("IRQ    +0x20", before.irq, after.irq),
        ("FW_2C  +0x2C", before.fw_2c, after.fw_2c),
    ];
    let mut any_change = false;
    for &(label, b, a) in fields.iter() {
        if b != a {
            pr_info!(
                "    {} : {:#010x} -> {:#010x}\n",
                label, b, a
            );
            any_change = true;
        }
    }
    if !any_change {
        pr_info!("    (no changes)\n");
    }
}

// ---------------------------------------------------------------------------
// Phase 5 probes
// ---------------------------------------------------------------------------

/// Read fan RPM using ktime for accurate timing.
unsafe fn read_fan_rpm(base: *mut core::ffi::c_void, label: &str) {
    pr_info!("--- Fan RPM {} ---\n", label);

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
            "  {}: delta={} elapsed={}ms rpm={}\n",
            name, delta, elapsed_ms, rpm
        );
    }
}

/// Probe key PCODE 0x7D sub-commands and log all results.
unsafe fn probe_pcode_fan(base: *mut core::ffi::c_void, label: &str) {
    pr_info!("--- PCODE 0x7D probe {} ---\n", label);

    let probes: [(u32, u32, &str); 10] = [
        (FSC_READ_FAN_COUNT, 0, "read_fan_count p2=0"),
        (FSC_READ_FAN_COUNT, 1, "read_fan_count p2=1"),
        (FSC_READ_CONFIG, 0, "read_config p2=0"),
        (FSC_READ_CONFIG, 1, "read_config p2=1"),
        (FSC_READ_TABLE_SIZE, 0, "read_table_size p2=0"),
        (FSC_READ_TABLE_SIZE, 1, "read_table_size p2=1"),
        (FSC_READ_FAN_SPEED, 0, "read_fan_speed p2=0"),
        (FSC_READ_FAN_SPEED, 1, "read_fan_speed p2=1"),
        (0x02, 0, "sub_0x02 p2=0"),
        (0x06, 0, "sub_0x06 p2=0"),
    ];

    for &(subcmd, param2, desc) in probes.iter() {
        let cmd = mbox_cmd(CMD_FAN_SPEED, subcmd, param2);
        match unsafe { pcode_cmd(base, cmd, 0, 0) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "  {}: {} d0={:#010x} d1={:#010x}\n",
                    desc, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("  {}: TIMEOUT\n", desc),
        }
    }
}

/// Perform the Windows KMD fan init sequence.
///
/// From KMD disassembly at 0x140421a30:
///   1. MMIO_WRITE_OR(0x1984, 0x1)   — enable something (pre-fan)
///   2. MMIO_WRITE_OR(fan+0x00, 0x1) — set enable bit on pulse counter
///   3. MMIO_WRITE(fan+0x18, 0x80008000) — config register
///   4. MMIO_WRITE(fan+0x20, 0x10)   — ack/clear fan interrupt
///
/// # Safety
/// `base` must be valid. Writes to GPU MMIO registers.
unsafe fn kmd_fan_init(base: *mut core::ffi::c_void) {
    pr_info!("--- KMD fan init sequence ---\n");

    // Step 1: Pre-fan enable register
    let reg_1984_before = unsafe { mmio_read32(base, REG_0x1984) };
    unsafe { mmio_or32(base, REG_0x1984, 0x1) };
    let reg_1984_after = unsafe { mmio_read32(base, REG_0x1984) };
    pr_info!(
        "  0x1984: {:#010x} -> {:#010x} (OR 0x1)\n",
        reg_1984_before, reg_1984_after
    );

    // Step 2-4 for each fan
    let fans: [(usize, &str); 2] = [(FAN_1_BASE, "Fan1"), (FAN_2_BASE, "Fan2")];

    for &(block_base, name) in fans.iter() {
        pr_info!("  [{}] init:\n", name);

        // OR bit 0 into pulse counter register (fan enable)
        let pulse_before = unsafe { mmio_read32(base, block_base + FAN_OFF_PULSE) };
        unsafe { mmio_or32(base, block_base + FAN_OFF_PULSE, 0x1) };
        let pulse_after = unsafe { mmio_read32(base, block_base + FAN_OFF_PULSE) };
        pr_info!(
            "    +0x00 PULSE:  {:#010x} -> {:#010x} (OR 0x1)\n",
            pulse_before, pulse_after
        );

        // Write config register
        let config_before = unsafe { mmio_read32(base, block_base + FAN_OFF_CONFIG) };
        unsafe { mmio_write32(base, block_base + FAN_OFF_CONFIG, 0x8000_8000) };
        let config_after = unsafe { mmio_read32(base, block_base + FAN_OFF_CONFIG) };
        pr_info!(
            "    +0x18 CONFIG: {:#010x} -> {:#010x} (wrote 0x80008000)\n",
            config_before, config_after
        );

        // Write IRQ ack
        let irq_before = unsafe { mmio_read32(base, block_base + FAN_OFF_IRQ) };
        unsafe { mmio_write32(base, block_base + FAN_OFF_IRQ, 0x10) };
        let irq_after = unsafe { mmio_read32(base, block_base + FAN_OFF_IRQ) };
        pr_info!(
            "    +0x20 IRQ:    {:#010x} -> {:#010x} (wrote 0x10)\n",
            irq_before, irq_after
        );
    }

    // Give firmware a moment to react
    unsafe { bindings::msleep(50) };
}

/// Undo the KMD init: clear enable bit, zero config, clear IRQ.
///
/// # Safety
/// `base` must be valid. Writes to GPU MMIO registers.
unsafe fn kmd_fan_deinit(base: *mut core::ffi::c_void) {
    pr_info!("--- KMD fan de-init (restore) ---\n");

    let fans: [(usize, &str); 2] = [(FAN_1_BASE, "Fan1"), (FAN_2_BASE, "Fan2")];

    for &(block_base, name) in fans.iter() {
        // Clear enable bit (AND ~1)
        unsafe { mmio_and32(base, block_base + FAN_OFF_PULSE, !1u32) };
        // Zero config
        unsafe { mmio_write32(base, block_base + FAN_OFF_CONFIG, 0) };
        // Clear IRQ
        unsafe { mmio_write32(base, block_base + FAN_OFF_IRQ, 0) };
        pr_info!("  [{}] restored\n", name);
    }

    // Clear 0x1984 bit 0
    unsafe { mmio_and32(base, REG_0x1984, !1u32) };
    pr_info!("  0x1984 bit 0 cleared\n");

    // Reset PCODE to auto just in case
    let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_RESET_AUTO, 0);
    let _ = unsafe { pcode_cmd(base, cmd, 0, 0) };
    pr_info!("  PCODE 0x7D reset-to-auto sent\n");
}

/// After init, try a simple fan table write + commit, then read back.
///
/// # Safety
/// `base` must be valid.
unsafe fn try_fan_table_after_init(base: *mut core::ffi::c_void) {
    pr_info!("--- Fan table write after init ---\n");

    // Write a safe 100% fan curve: one entry at 30C->100%
    // Encoding: FanPoint in DATA0 as (speed% << 16 | temp_C)
    let fan_point: u32 = (100 << 16) | 30;

    // Try with curve_type=1 (custom) in param2
    let cmd_write = mbox_cmd(CMD_FAN_SPEED, FSC_WRITE_ENTRY, 1);
    match unsafe { pcode_cmd(base, cmd_write, fan_point, 0) } {
        Ok((err, d0, d1)) => {
            pr_info!(
                "  write entry (30C->100%): {} d0={:#010x} d1={:#010x}\n",
                pcode_err_str(err), d0, d1
            );
        }
        Err(_) => pr_info!("  write entry: TIMEOUT\n"),
    }

    // Commit with 1 entry
    let cmd_commit = mbox_cmd(CMD_FAN_SPEED, FSC_COMMIT_TABLE, 1);
    match unsafe { pcode_cmd(base, cmd_commit, 1, 0) } {
        Ok((err, d0, d1)) => {
            pr_info!(
                "  commit (1 entry): {} d0={:#010x} d1={:#010x}\n",
                pcode_err_str(err), d0, d1
            );
        }
        Err(_) => pr_info!("  commit: TIMEOUT\n"),
    }

    // Wait and check if fan speed changed
    unsafe { bindings::msleep(500) };

    // Read back with sub 0x07
    for fan_idx in 0..=1_u32 {
        let cmd_read = mbox_cmd(CMD_FAN_SPEED, FSC_READ_FAN_SPEED, fan_idx);
        match unsafe { pcode_cmd(base, cmd_read, 0, 0) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "  read_fan_speed fan={}: {} d0={:#010x} d1={:#010x}\n",
                    fan_idx, pcode_err_str(err), d0, d1
                );
            }
            Err(_) => pr_info!("  read_fan_speed fan={}: TIMEOUT\n", fan_idx),
        }
    }

    // Reset to auto
    let cmd_reset = mbox_cmd(CMD_FAN_SPEED, FSC_RESET_AUTO, 0);
    match unsafe { pcode_cmd(base, cmd_reset, 0, 0) } {
        Ok((err, d0, d1)) => {
            pr_info!(
                "  reset to auto: {} d0={:#010x} d1={:#010x}\n",
                pcode_err_str(err), d0, d1
            );
        }
        Err(_) => pr_info!("  reset to auto: TIMEOUT\n"),
    }
}

/// Read thermals for context.
unsafe fn read_thermals(base: *mut core::ffi::c_void) {
    pr_info!("--- Thermal / Voltage ---\n");

    let pkg_dg2 = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
    let vram = unsafe { mmio_read32(base, VRAM_TEMP) };
    let gt_perf = unsafe { mmio_read32(base, GT_PERF_STATUS) };

    let voltage_mv = (gt_perf & 0x7FF) * 25 / 10;
    pr_info!(
        "  GPU: {} C  VRAM: {} C  Voltage: {} mV\n",
        pkg_dg2, vram, voltage_mv
    );
}

/// Run all Phase 5 probes.
unsafe fn run_probes(base: *mut core::ffi::c_void) {
    pr_info!("=== Phase 5 probe begin ===\n");

    // 1. Baseline: RPM, registers, PCODE before init
    unsafe { read_fan_rpm(base, "(before init)") };
    unsafe { read_thermals(base) };

    pr_info!("--- Fan registers BEFORE init ---\n");
    let pre_1984 = unsafe { mmio_read32(base, REG_0x1984) };
    pr_info!("  0x1984: {:#010x}\n", pre_1984);
    let pre_fan1 = unsafe { snapshot_fan_block(base, FAN_1_BASE) };
    let pre_fan2 = unsafe { snapshot_fan_block(base, FAN_2_BASE) };
    print_fan_snapshot("Fan1", FAN_1_BASE, &pre_fan1);
    print_fan_snapshot("Fan2", FAN_2_BASE, &pre_fan2);

    unsafe { probe_pcode_fan(base, "(before init)") };

    // 2. Perform KMD init sequence
    unsafe { kmd_fan_init(base) };

    // 3. Read registers AFTER init
    pr_info!("--- Fan registers AFTER init ---\n");
    let post_1984 = unsafe { mmio_read32(base, REG_0x1984) };
    pr_info!("  0x1984: {:#010x}\n", post_1984);
    let post_fan1 = unsafe { snapshot_fan_block(base, FAN_1_BASE) };
    let post_fan2 = unsafe { snapshot_fan_block(base, FAN_2_BASE) };
    print_fan_snapshot("Fan1", FAN_1_BASE, &post_fan1);
    print_fan_snapshot("Fan2", FAN_2_BASE, &post_fan2);

    // 4. Diff
    pr_info!("--- Register diff (before -> after init) ---\n");
    if pre_1984 != post_1984 {
        pr_info!(
            "  0x1984: {:#010x} -> {:#010x}\n",
            pre_1984, post_1984
        );
    }
    print_fan_diff("Fan1", &pre_fan1, &post_fan1);
    print_fan_diff("Fan2", &pre_fan2, &post_fan2);

    // 5. Re-probe PCODE after init
    unsafe { probe_pcode_fan(base, "(after init)") };

    // 6. Try fan table write now that init is done
    unsafe { try_fan_table_after_init(base) };

    // 7. Check fan RPM after all experiments
    unsafe { read_fan_rpm(base, "(after experiments)") };

    // 8. Restore original state
    unsafe { kmd_fan_deinit(base) };

    // 9. Final register state
    pr_info!("--- Fan registers AFTER de-init ---\n");
    let final_fan1 = unsafe { snapshot_fan_block(base, FAN_1_BASE) };
    let final_fan2 = unsafe { snapshot_fan_block(base, FAN_2_BASE) };
    print_fan_snapshot("Fan1", FAN_1_BASE, &final_fan1);
    print_fan_snapshot("Fan2", FAN_2_BASE, &final_fan2);

    pr_info!("=== Phase 5 probe end ===\n");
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
        pr_info!("loading — Phase 5 KMD init experiment\n");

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
