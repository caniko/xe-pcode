// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU fan control — Phase 9: Continuous-stream test.
//!
//! Hypothesis: fan control on DG2 may be a continuous-stream protocol —
//! keep sending PCODE commands to maintain a target speed, stop sending
//! and the PCU falls back to its autonomous fan curve.
//!
//! Test plan:
//!   1. Baseline RPM (30s, no writes)
//!   2. Stream PCODE FSC sub=0 DATA0=0xFF @10ms for 30s → measure
//!   3. Cooldown 30s → confirm return to baseline
//!   4. Stream PCODE FSC sub=0 DATA0=0x20 @10ms for 30s → measure
//!   5. Cooldown 30s
//!   6. Stream register writes to +08=0xFF @10ms for 30s → measure
//!   7. Cooldown 30s
//!   8. Stream register writes to +08=0x00 @10ms for 30s → measure
//!   9. Final cooldown
//!
//! If RPM differs between step 2 vs 4, or step 6 vs 8, we have
//! proportional control.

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

// ---------------------------------------------------------------------------
// Fan MMIO registers (PCU area)
// ---------------------------------------------------------------------------

const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;

// Thermal
const PKG_TEMP_DG2: usize = 0x14_5978;
const MMIO_MAP_SIZE: usize = 0x14_6000;

// PCI
const PCI_VENDOR_INTEL: u16 = 0x8086;
const PCI_CLASS_VGA: u32 = 0x03_0000;

module! {
    type: XePcode,
    name: "xe_pcode",
    authors: ["caniko"],
    description: "Intel Arc GPU fan control (Phase 9 — continuous-stream test)",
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
// PCODE mailbox — fire and forget (don't wait for response)
// ---------------------------------------------------------------------------

/// Send a PCODE command, wait for completion, return success.
unsafe fn pcode_send(
    base: *mut core::ffi::c_void,
    cmd: u8,
    subcmd: u8,
    data0: u32,
) -> bool {
    let command = 0x8000_0000u32 | ((subcmd as u32) << 8) | (cmd as u32);

    unsafe { mmio_write32(base, PCODE_DATA0, data0) };
    unsafe { mmio_write32(base, PCODE_DATA1, 0) };
    unsafe { mmio_write32(base, PCODE_MAILBOX, command) };

    // Wait for completion (bit 31 clears), timeout ~1ms
    for _ in 0..100 {
        unsafe { bindings::udelay(10) };
        let status = unsafe { mmio_read32(base, PCODE_MAILBOX) };
        if status & 0x8000_0000 == 0 {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Measurement: snapshot both fans over 500ms
// ---------------------------------------------------------------------------

unsafe fn measure_fans(base: *mut core::ffi::c_void, label: &str) -> (u64, u64) {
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
    (rpm_f1, rpm_f2)
}

// ---------------------------------------------------------------------------
// Streaming helpers: send commands continuously for duration_ms,
// sampling RPM at 5s intervals during the stream.
// ---------------------------------------------------------------------------

/// Stream PCODE FSC commands at ~10ms interval for duration_ms.
/// Samples RPM every 5s during the stream.
unsafe fn stream_pcode(
    base: *mut core::ffi::c_void,
    subcmd: u8,
    data0: u32,
    duration_ms: u32,
    label: &str,
) {
    pr_info!("--- Streaming PCODE FSC sub={:#04x} DATA0={:#010x} for {}ms [{}] ---\n",
             subcmd, data0, duration_ms, label);

    let start = unsafe { bindings::ktime_get() };
    let mut sample_count = 0u32;
    let mut cmd_count = 0u32;
    let mut next_sample_ms = 5000u64;

    loop {
        let now = unsafe { bindings::ktime_get() };
        let elapsed_ms = ((now - start) / 1_000_000) as u64;

        if elapsed_ms >= duration_ms as u64 {
            break;
        }

        // Send PCODE command
        unsafe { pcode_send(base, FAN_SPEED_CONTROL, subcmd, data0) };
        cmd_count += 1;

        // Sample RPM every 5s
        if elapsed_ms >= next_sample_ms {
            sample_count += 1;
            // Quick RPM snapshot (200ms window to not interrupt stream too long)
            let s1 = unsafe { mmio_read32(base, FAN_1_BASE) };
            let s1_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
            unsafe { bindings::msleep(200) };
            let s2 = unsafe { mmio_read32(base, FAN_1_BASE) };
            let s2_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
            let d1 = s2.wrapping_sub(s1) as u64;
            let d2 = s2_f2.wrapping_sub(s1_f2) as u64;
            let rpm1 = d1 * 60_000 / (2 * 200);
            let rpm2 = d2 * 60_000 / (2 * 200);
            let temp = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
            pr_info!("  [{}@{}s] Fan1={} Fan2={} GPU={}C (cmds={})\n",
                     label, elapsed_ms / 1000, rpm1, rpm2, temp, cmd_count);
            next_sample_ms += 5000;
        }

        // ~10ms between commands
        unsafe { bindings::msleep(10) };
    }

    pr_info!("  [{}] done — sent {} commands\n", label, cmd_count);
}

/// Stream register writes at ~10ms interval for duration_ms.
unsafe fn stream_register(
    base: *mut core::ffi::c_void,
    offset: usize,
    value: u32,
    duration_ms: u32,
    label: &str,
) {
    pr_info!("--- Streaming write {:#010x} to {:#08x} for {}ms [{}] ---\n",
             value, offset, duration_ms, label);

    let start = unsafe { bindings::ktime_get() };
    let mut write_count = 0u32;
    let mut next_sample_ms = 5000u64;

    loop {
        let now = unsafe { bindings::ktime_get() };
        let elapsed_ms = ((now - start) / 1_000_000) as u64;

        if elapsed_ms >= duration_ms as u64 {
            break;
        }

        unsafe { mmio_write32(base, offset, value) };
        write_count += 1;

        if elapsed_ms >= next_sample_ms {
            let s1 = unsafe { mmio_read32(base, FAN_1_BASE) };
            let s1_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
            unsafe { bindings::msleep(200) };
            let s2 = unsafe { mmio_read32(base, FAN_1_BASE) };
            let s2_f2 = unsafe { mmio_read32(base, FAN_2_BASE) };
            let d1 = s2.wrapping_sub(s1) as u64;
            let d2 = s2_f2.wrapping_sub(s1_f2) as u64;
            let rpm1 = d1 * 60_000 / (2 * 200);
            let rpm2 = d2 * 60_000 / (2 * 200);
            let temp = unsafe { mmio_read32(base, PKG_TEMP_DG2) };
            pr_info!("  [{}@{}s] Fan1={} Fan2={} GPU={}C (writes={})\n",
                     label, elapsed_ms / 1000, rpm1, rpm2, temp, write_count);
            next_sample_ms += 5000;
        }

        unsafe { bindings::msleep(10) };
    }

    pr_info!("  [{}] done — {} writes\n", label, write_count);
}

// ---------------------------------------------------------------------------
// Phase 9: Continuous-stream experiments
// ---------------------------------------------------------------------------

unsafe fn run_phase9(base: *mut core::ffi::c_void) {
    pr_info!("=== Phase 9: Continuous-stream fan control test ===\n");

    // Step 1: Baseline (no activity for 10s, then measure)
    pr_info!("--- Step 1: Baseline ---\n");
    unsafe { bindings::msleep(5000) };
    unsafe { measure_fans(base, "baseline") };

    // Step 2: Stream PCODE FSC sub=0 DATA0=0xFF for 30s
    unsafe { stream_pcode(base, 0x00, 0xFF, 30_000, "FSC-0xFF") };
    unsafe { measure_fans(base, "after FSC-0xFF") };

    // Step 3: Cooldown 30s
    pr_info!("--- Cooldown 30s ---\n");
    unsafe { bindings::msleep(30_000) };
    unsafe { measure_fans(base, "cooldown-1") };

    // Step 4: Stream PCODE FSC sub=0 DATA0=0x20 for 30s (low duty)
    unsafe { stream_pcode(base, 0x00, 0x20, 30_000, "FSC-0x20") };
    unsafe { measure_fans(base, "after FSC-0x20") };

    // Step 5: Cooldown 30s
    pr_info!("--- Cooldown 30s ---\n");
    unsafe { bindings::msleep(30_000) };
    unsafe { measure_fans(base, "cooldown-2") };

    // Step 6: Stream register write Fan1+08=0xFF for 30s
    unsafe { stream_register(base, FAN_1_BASE + 0x08, 0xFF, 30_000, "reg+08=0xFF") };
    unsafe { measure_fans(base, "after reg+08=0xFF") };

    // Step 7: Cooldown 30s
    pr_info!("--- Cooldown 30s ---\n");
    unsafe { bindings::msleep(30_000) };
    unsafe { measure_fans(base, "cooldown-3") };

    // Step 8: Stream register write Fan1+08=0x00 for 30s
    unsafe { stream_register(base, FAN_1_BASE + 0x08, 0x00, 30_000, "reg+08=0x00") };
    unsafe { measure_fans(base, "after reg+08=0x00") };

    // Step 9: Final cooldown
    pr_info!("--- Final cooldown 30s ---\n");
    unsafe { bindings::msleep(30_000) };
    unsafe { measure_fans(base, "final") };

    pr_info!("=== Phase 9 end ===\n");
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
        pr_info!("loading — Phase 9: continuous-stream test\n");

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

        unsafe { run_phase9(mmio_base) };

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
