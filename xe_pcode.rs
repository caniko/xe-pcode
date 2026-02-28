// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU PCODE mailbox probe + fan/thermal readout.
//!
//! Phase 5b: Forcewake + proper MMIO write experiment.
//!
//! Phase 5 showed MMIO writes to fan registers (0x138xxx) silently dropped.
//! The DG2 forcewake table says 0x40000-0x1bffff needs no forcewake, but
//! we try it anyway (all domains). We also switch to kernel `writel`/`readl`
//! for proper memory barriers, and try writing the STATUS register.
//!
//! This module does NOT bind the PCI device.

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
const FAN_OFF_IRQ: usize = 0x20;

const REG_0x1984: usize = 0x1984;

// ---------------------------------------------------------------------------
// Forcewake registers (DG2 / Xe_HPG)
// ---------------------------------------------------------------------------

/// GT forcewake request (masked write: upper 16 = mask, lower 16 = value)
const FORCEWAKE_GT: usize = 0xA188;
/// GT forcewake acknowledge — poll bit 0
const FORCEWAKE_ACK_GT: usize = 0x13_0044;

/// Render forcewake
const FORCEWAKE_RENDER: usize = 0xA278;
const FORCEWAKE_ACK_RENDER: usize = 0xD84;

/// Media VDBOX0 forcewake
const FORCEWAKE_MEDIA_VDBOX0: usize = 0xA540;
const FORCEWAKE_ACK_MEDIA_VDBOX0: usize = 0xD50;

/// Masked-bit enable: sets bit 0 with mask
const MASKED_BIT_ENABLE: u32 = 0x0001_0001;
/// Masked-bit disable: clears bit 0 with mask
const MASKED_BIT_DISABLE: u32 = 0x0001_0000;

const FW_POLL_LIMIT: u32 = 5_000;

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
    description: "Intel Arc GPU fan probe (Phase 5b — forcewake + writel)",
    license: "GPL",
}

// ---------------------------------------------------------------------------
// MMIO helpers — using kernel writel/readl for proper barriers
// ---------------------------------------------------------------------------

/// Read 32-bit MMIO register using kernel `readl` (includes rmb).
///
/// # Safety
/// `base` must be a valid ioremap'd pointer, `offset` within mapped region.
unsafe fn mmio_read32(base: *mut core::ffi::c_void, offset: usize) -> u32 {
    let ptr = unsafe { base.byte_add(offset) };
    unsafe { bindings::readl(ptr) }
}

/// Write 32-bit MMIO register using kernel `writel` (includes wmb).
///
/// # Safety
/// Same as `mmio_read32`.
unsafe fn mmio_write32(base: *mut core::ffi::c_void, offset: usize, val: u32) {
    let ptr = unsafe { base.byte_add(offset) };
    unsafe { bindings::writel(val, ptr) };
}

/// Read-modify-write: OR bits into register.
unsafe fn mmio_or32(base: *mut core::ffi::c_void, offset: usize, bits: u32) {
    let val = unsafe { mmio_read32(base, offset) };
    unsafe { mmio_write32(base, offset, val | bits) };
}

// ---------------------------------------------------------------------------
// Forcewake helpers
// ---------------------------------------------------------------------------

/// Acquire a forcewake domain.
/// Returns true if ack was received, false on timeout.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn fw_get(
    base: *mut core::ffi::c_void,
    req_reg: usize,
    ack_reg: usize,
    name: &str,
) -> bool {
    // Wait for any prior release to clear
    for _ in 0..FW_POLL_LIMIT {
        let ack = unsafe { mmio_read32(base, ack_reg) };
        if ack & 1 == 0 {
            break;
        }
        core::hint::spin_loop();
    }

    // Request forcewake
    unsafe { mmio_write32(base, req_reg, MASKED_BIT_ENABLE) };

    // Poll for ack
    for i in 0..FW_POLL_LIMIT {
        let ack = unsafe { mmio_read32(base, ack_reg) };
        if ack & 1 != 0 {
            pr_info!("  {} acquired (polls={})\n", name, i);
            return true;
        }
        core::hint::spin_loop();
    }

    pr_info!("  {} TIMEOUT (not acquired)\n", name);
    false
}

/// Release a forcewake domain.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn fw_put(base: *mut core::ffi::c_void, req_reg: usize, name: &str) {
    unsafe { mmio_write32(base, req_reg, MASKED_BIT_DISABLE) };
    pr_info!("  {} released\n", name);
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
// Phase 5b probes
// ---------------------------------------------------------------------------

/// Read fan RPM.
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

/// Read thermals.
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

/// Probe key PCODE 0x7D sub-commands.
unsafe fn probe_pcode_fan(base: *mut core::ffi::c_void, label: &str) {
    pr_info!("--- PCODE 0x7D {} ---\n", label);

    let probes: [(u32, u32, &str); 6] = [
        (FSC_READ_FAN_COUNT, 0, "fan_count p2=0"),
        (FSC_READ_FAN_COUNT, 1, "fan_count p2=1"),
        (FSC_READ_CONFIG, 0, "config p2=0"),
        (FSC_READ_TABLE_SIZE, 0, "table_size p2=0"),
        (FSC_READ_FAN_SPEED, 0, "fan_speed p2=0"),
        (FSC_READ_FAN_SPEED, 1, "fan_speed p2=1"),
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

/// Read all fan block registers for one fan.
unsafe fn dump_fan_regs(base: *mut core::ffi::c_void, block_base: usize, name: &str) {
    let pulse = unsafe { mmio_read32(base, block_base + FAN_OFF_PULSE) };
    let status = unsafe { mmio_read32(base, block_base + FAN_OFF_STATUS) };
    let fw_08 = unsafe { mmio_read32(base, block_base + 0x08) };
    let fw_0c = unsafe { mmio_read32(base, block_base + 0x0C) };
    let config = unsafe { mmio_read32(base, block_base + FAN_OFF_CONFIG) };
    let fw_1c = unsafe { mmio_read32(base, block_base + 0x1C) };
    let irq = unsafe { mmio_read32(base, block_base + FAN_OFF_IRQ) };
    let fw_2c = unsafe { mmio_read32(base, block_base + 0x2C) };

    pr_info!("  [{}] +00={:#010x} +04={:#010x} +08={:#010x} +0C={:#010x}\n",
        name, pulse, status, fw_08, fw_0c);
    pr_info!("  [{}] +18={:#010x} +1C={:#010x} +20={:#010x} +2C={:#010x}\n",
        name, config, fw_1c, irq, fw_2c);
}

/// Test writing a specific value to a specific register and report result.
/// Returns true if the write "stuck" (readback matches written value).
unsafe fn test_write(
    base: *mut core::ffi::c_void,
    offset: usize,
    value: u32,
    label: &str,
) -> bool {
    let before = unsafe { mmio_read32(base, offset) };
    unsafe { mmio_write32(base, offset, value) };
    // Read back immediately as a fence
    let after = unsafe { mmio_read32(base, offset) };

    let stuck = (after & value) == value; // at least the bits we wrote are set
    let tag = if after != before { "CHANGED" } else { "NO_EFFECT" };
    pr_info!(
        "  {}: wrote {:#010x} to {:#08x}: {:#010x} -> {:#010x} [{}]\n",
        label, value, offset, before, after, tag
    );
    stuck
}

/// Test writing with OR semantics (read-modify-write).
unsafe fn test_write_or(
    base: *mut core::ffi::c_void,
    offset: usize,
    bits: u32,
    label: &str,
) -> bool {
    let before = unsafe { mmio_read32(base, offset) };
    unsafe { mmio_or32(base, offset, bits) };
    let after = unsafe { mmio_read32(base, offset) };

    let stuck = (after & bits) == bits;
    let tag = if after != before { "CHANGED" } else { "NO_EFFECT" };
    pr_info!(
        "  {}: OR {:#010x} at {:#08x}: {:#010x} -> {:#010x} [{}]\n",
        label, bits, offset, before, after, tag
    );
    stuck
}

/// Main experiment: try register writes with and without forcewake.
unsafe fn run_probes(base: *mut core::ffi::c_void) {
    pr_info!("=== Phase 5b probe begin ===\n");

    // Baseline
    unsafe { read_fan_rpm(base, "(baseline)") };
    unsafe { read_thermals(base) };

    pr_info!("--- Baseline fan registers ---\n");
    unsafe { dump_fan_regs(base, FAN_1_BASE, "Fan1") };
    unsafe { dump_fan_regs(base, FAN_2_BASE, "Fan2") };

    unsafe { probe_pcode_fan(base, "(baseline)") };

    // =====================================================================
    // Experiment 1: Write with writel (no forcewake)
    // Already uses writel via our mmio_write32.
    // =====================================================================
    pr_info!("--- Exp 1: writel without forcewake ---\n");

    // Test a known-writable register first as control
    unsafe { test_write_or(base, REG_0x1984, 0x1, "0x1984 (control)") };

    // Fan 1 registers
    unsafe { test_write(base, FAN_1_BASE + FAN_OFF_CONFIG, 0x8000_8000, "Fan1 CONFIG") };
    unsafe { test_write(base, FAN_1_BASE + FAN_OFF_IRQ, 0x10, "Fan1 IRQ") };
    unsafe { test_write_or(base, FAN_1_BASE + FAN_OFF_STATUS, 0x1, "Fan1 STATUS") };
    unsafe { test_write_or(base, FAN_1_BASE + FAN_OFF_PULSE, 0x1, "Fan1 PULSE bit0") };

    // Fan 2 registers
    unsafe { test_write(base, FAN_2_BASE + FAN_OFF_CONFIG, 0x8000_8000, "Fan2 CONFIG") };
    unsafe { test_write(base, FAN_2_BASE + FAN_OFF_IRQ, 0x10, "Fan2 IRQ") };
    unsafe { test_write_or(base, FAN_2_BASE + FAN_OFF_STATUS, 0x1, "Fan2 STATUS") };

    // =====================================================================
    // Experiment 2: Acquire ALL forcewake domains, then retry writes
    // =====================================================================
    pr_info!("--- Exp 2: Acquiring forcewake domains ---\n");

    let gt_ok = unsafe { fw_get(base, FORCEWAKE_GT, FORCEWAKE_ACK_GT, "FW_GT") };
    let render_ok = unsafe {
        fw_get(base, FORCEWAKE_RENDER, FORCEWAKE_ACK_RENDER, "FW_RENDER")
    };
    let media_ok = unsafe {
        fw_get(base, FORCEWAKE_MEDIA_VDBOX0, FORCEWAKE_ACK_MEDIA_VDBOX0, "FW_MEDIA0")
    };

    pr_info!(
        "  Forcewake: GT={} RENDER={} MEDIA0={}\n",
        gt_ok, render_ok, media_ok
    );

    if gt_ok || render_ok || media_ok {
        pr_info!("--- Exp 2: Writes WITH forcewake ---\n");

        // Retry all fan register writes
        unsafe { test_write(base, FAN_1_BASE + FAN_OFF_CONFIG, 0x8000_8000, "Fan1 CONFIG+FW") };
        unsafe { test_write(base, FAN_1_BASE + FAN_OFF_IRQ, 0x10, "Fan1 IRQ+FW") };
        unsafe { test_write_or(base, FAN_1_BASE + FAN_OFF_STATUS, 0x1, "Fan1 STATUS+FW") };
        unsafe { test_write(base, FAN_2_BASE + FAN_OFF_CONFIG, 0x8000_8000, "Fan2 CONFIG+FW") };
        unsafe { test_write(base, FAN_2_BASE + FAN_OFF_IRQ, 0x10, "Fan2 IRQ+FW") };
        unsafe { test_write_or(base, FAN_2_BASE + FAN_OFF_STATUS, 0x1, "Fan2 STATUS+FW") };

        // Check if PCODE changed after forcewake + writes
        unsafe { probe_pcode_fan(base, "(with forcewake)") };

        // Read registers after writes
        pr_info!("--- Fan registers after forcewake writes ---\n");
        unsafe { dump_fan_regs(base, FAN_1_BASE, "Fan1") };
        unsafe { dump_fan_regs(base, FAN_2_BASE, "Fan2") };
    }

    // =====================================================================
    // Experiment 3: Try writing to ALL 12 DWORDs in fan 1 block
    // to find any writable register we might have missed.
    // =====================================================================
    pr_info!("--- Exp 3: Brute-force write test (all fan1 DWORDs) ---\n");
    for i in 0..12_usize {
        let offset = FAN_1_BASE + i * 4;
        let before = unsafe { mmio_read32(base, offset) };
        // Write a distinctive pattern (won't corrupt if read-only)
        let test_val = 0xDEAD_0000 | (i as u32);
        unsafe { mmio_write32(base, offset, test_val) };
        let after = unsafe { mmio_read32(base, offset) };
        let tag = if after != before { "WRITABLE" } else { "READ-ONLY" };
        pr_info!(
            "  +{:#04x} [{:#08x}]: wrote {:#010x}, {:#010x} -> {:#010x} [{}]\n",
            i * 4, offset, test_val, before, after, tag
        );
    }

    // =====================================================================
    // Experiment 4: Try masked writes (like forcewake protocol)
    // Some Intel registers use upper-16-bit mask protocol
    // =====================================================================
    pr_info!("--- Exp 4: Masked writes to fan registers ---\n");
    // Try writing CONFIG with masked protocol: mask=upper16, value=lower16
    let masked_val: u32 = 0x8000_8000; // both mask and value bits set
    unsafe { test_write(base, FAN_1_BASE + FAN_OFF_CONFIG, masked_val, "Fan1 CONFIG masked") };

    // Try just setting bit 0 with mask
    let masked_bit0: u32 = 0x0001_0001;
    unsafe { test_write(base, FAN_1_BASE + FAN_OFF_STATUS, masked_bit0, "Fan1 STATUS masked") };
    unsafe { test_write(base, FAN_1_BASE + FAN_OFF_CONFIG, masked_bit0, "Fan1 CONFIG bit0 masked") };

    // =====================================================================
    // Experiment 5: Scan nearby PCU registers for enable/control bits
    // Maybe there's an enable gate register we haven't found
    // =====================================================================
    pr_info!("--- Exp 5: PCU register scan (0x138100-0x138140) ---\n");
    for offset in (0x13_8100..=0x13_8140).step_by(4) {
        let val = unsafe { mmio_read32(base, offset) };
        if val != 0 {
            pr_info!("  {:#08x}: {:#010x}\n", offset, val);
        }
    }

    pr_info!("--- Exp 5b: PCU register scan (0x1381A0-0x138300) ---\n");
    for offset in (0x13_81A0..=0x13_8300).step_by(4) {
        let val = unsafe { mmio_read32(base, offset) };
        if val != 0 {
            pr_info!("  {:#08x}: {:#010x}\n", offset, val);
        }
    }

    // =====================================================================
    // Cleanup
    // =====================================================================
    pr_info!("--- Cleanup ---\n");

    // Release forcewake
    if gt_ok {
        unsafe { fw_put(base, FORCEWAKE_GT, "FW_GT") };
    }
    if render_ok {
        unsafe { fw_put(base, FORCEWAKE_RENDER, "FW_RENDER") };
    }
    if media_ok {
        unsafe { fw_put(base, FORCEWAKE_MEDIA_VDBOX0, "FW_MEDIA0") };
    }

    // Reset PCODE to auto
    let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_RESET_AUTO, 0);
    let _ = unsafe { pcode_cmd(base, cmd, 0, 0) };

    // Clear 0x1984 bit 0
    let r1984 = unsafe { mmio_read32(base, REG_0x1984) };
    unsafe { mmio_write32(base, REG_0x1984, r1984 & !1) };

    // Final RPM check
    unsafe { read_fan_rpm(base, "(final)") };

    pr_info!("=== Phase 5b probe end ===\n");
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
        pr_info!("loading — Phase 5b forcewake + writel experiment\n");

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
