// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU fan control — Phase 6a.1: GuC SLPC diagnostic sweep.
//!
//! Phase 6a sent SLPC_REQUEST event_id=7 (FAN_SERVICE) via MMIO scratch.
//! GuC responded with FAILURE error=0x30 (48).
//!
//! This diagnostic sweep tests:
//!   1. All SLPC event IDs (0-15) to find which ones GuC accepts via MMIO
//!   2. A known-good SLPC action (PARAMETER_SET, event 6) to determine if
//!      the MMIO scratch path rejects ALL SLPC requests or just event 7
//!   3. Various data encodings for event 7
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

// Additional PCODE commands discovered from KMD
const CMD_SLPC_FAN_CAP: u32 = 0x5C;
const CMD_SLPC_FAN_AUTO: u32 = 0x5F;

// ---------------------------------------------------------------------------
// Fan MMIO registers
// ---------------------------------------------------------------------------

const FAN_1_BASE: usize = 0x13_8140;
const FAN_2_BASE: usize = 0x13_8170;

const FAN_OFF_PULSE: usize = 0x00;
const FAN_OFF_STATUS: usize = 0x04;
const FAN_OFF_CONFIG: usize = 0x18;

// ---------------------------------------------------------------------------
// GuC MMIO scratch registers (Gen11+)
// ---------------------------------------------------------------------------

/// GEN11_SOFT_SCRATCH(n) = 0x190240 + n*4, for n = 0..14
const GUC_SOFT_SCRATCH_BASE: usize = 0x19_0240;

/// GEN11_GUC_HOST_INTERRUPT — doorbell for render GT
const GUC_HOST_INTERRUPT: usize = 0x19_01F0;

/// Value to write to doorbell
const GUC_SEND_TRIGGER: u32 = 1;

/// HXG response: bit 31 = 1 means origin = GuC
const HXG_ORIGIN_GUC: u32 = 1 << 31;

/// HXG response type mask: bits [30:28]
const HXG_TYPE_MASK: u32 = 0x7 << 28;
/// Success: type = 0
const HXG_TYPE_SUCCESS: u32 = 0 << 28;
/// Failure: type = 6
#[allow(dead_code)]
const HXG_TYPE_FAILURE: u32 = 6 << 28;

/// GuC action: HOST2GUC_PC_SLPC_REQUEST
const GUC_ACTION_SLPC_REQUEST: u32 = 0x3003;

/// SLPC FAN_SERVICE event: event_id=7, argc=2
const SLPC_FAN_SERVICE_EVENT: u32 = (7 << 8) | 2;

/// Fan service enable: bit31=enable, bits[1:0]=service_level=2
const FAN_SERVICE_ENABLE: u32 = 0x8000_0002;

// ---------------------------------------------------------------------------
// Forcewake registers (DG2 / Xe_HPG)
// ---------------------------------------------------------------------------

/// GT forcewake request (masked write: upper 16 = mask, lower 16 = value)
const FORCEWAKE_GT: usize = 0xA188;
/// GT forcewake acknowledge — poll bit 0
const FORCEWAKE_ACK_GT: usize = 0x13_0044;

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

/// Extended MMIO map size to cover GuC scratch registers at 0x190xxx
const MMIO_MAP_SIZE: usize = 0x20_0000;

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
    description: "Intel Arc GPU fan control (Phase 6a.1 — GuC SLPC diagnostic sweep)",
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

// ---------------------------------------------------------------------------
// Forcewake helpers (GT domain only — needed for GuC scratch registers)
// ---------------------------------------------------------------------------

/// Acquire GT forcewake.  Returns true if ack received.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn fw_gt_get(base: *mut core::ffi::c_void) -> bool {
    // Wait for any prior release
    for _ in 0..FW_POLL_LIMIT {
        let ack = unsafe { mmio_read32(base, FORCEWAKE_ACK_GT) };
        if ack & 1 == 0 {
            break;
        }
        core::hint::spin_loop();
    }

    // Request
    unsafe { mmio_write32(base, FORCEWAKE_GT, MASKED_BIT_ENABLE) };

    // Poll for ack
    for i in 0..FW_POLL_LIMIT {
        let ack = unsafe { mmio_read32(base, FORCEWAKE_ACK_GT) };
        if ack & 1 != 0 {
            pr_info!("  FW_GT acquired (polls={})\n", i);
            return true;
        }
        core::hint::spin_loop();
    }

    pr_info!("  FW_GT TIMEOUT (not acquired)\n");
    false
}

/// Release GT forcewake.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn fw_gt_put(base: *mut core::ffi::c_void) {
    unsafe { mmio_write32(base, FORCEWAKE_GT, MASKED_BIT_DISABLE) };
    pr_info!("  FW_GT released\n");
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
// GuC MMIO scratch send
// ---------------------------------------------------------------------------

/// Send a GuC message via the MMIO scratch register path.
///
/// This writes the HXG-formatted message to GEN11_SOFT_SCRATCH[0..N],
/// rings the doorbell (GEN11_GUC_HOST_INTERRUPT), and polls for a response.
///
/// GT forcewake MUST be held (0x190xxx is in the GT forcewake domain).
///
/// # Safety
/// `base` must be a valid ioremap'd pointer covering at least 0x200000 bytes.
unsafe fn guc_send_mmio(
    base: *mut core::ffi::c_void,
    action: &[u32],
) -> Result<u32> {
    if action.is_empty() || action.len() > 15 {
        return Err(EINVAL);
    }

    // Construct HXG request header from action[0]:
    //   bit  31     = ORIGIN = 0 (HOST)
    //   bits [30:28] = TYPE = 0 (REQUEST)
    //   bits [27:16] = DATA0 = 0 (MBZ for SLPC)
    //   bits [15:0]  = ACTION = action[0]
    let hxg_header: u32 = action[0] & 0xFFFF; // origin=0, type=0, data0=0

    // Write HXG header to SCRATCH(0)
    unsafe { mmio_write32(base, GUC_SOFT_SCRATCH_BASE, hxg_header) };

    // Write remaining action words to SCRATCH(1..N)
    for i in 1..action.len() {
        unsafe {
            mmio_write32(base, GUC_SOFT_SCRATCH_BASE + i * 4, action[i]);
        }
    }

    // Ring the doorbell
    unsafe { mmio_write32(base, GUC_HOST_INTERRUPT, GUC_SEND_TRIGGER) };

    // Poll SCRATCH(0) for response — bit 31 flips to 1 (GUC origin)
    for i in 0..50_000u32 {
        let resp = unsafe { mmio_read32(base, GUC_SOFT_SCRATCH_BASE) };
        if resp & HXG_ORIGIN_GUC != 0 {
            let resp_type = resp & HXG_TYPE_MASK;
            if resp_type == HXG_TYPE_SUCCESS {
                pr_info!("  GuC response: SUCCESS (resp={:#010x}, polls={})\n", resp, i);
            } else {
                pr_info!(
                    "  GuC response: type={:#x} resp={:#010x} (polls={})\n",
                    resp_type >> 28, resp, i
                );
            }
            return Ok(resp);
        }
        core::hint::spin_loop();
    }

    // Timeout — log the current scratch state for debugging
    let s0 = unsafe { mmio_read32(base, GUC_SOFT_SCRATCH_BASE) };
    pr_info!("  GuC MMIO TIMEOUT — SCRATCH(0)={:#010x}\n", s0);
    Err(ETIMEDOUT)
}

// ---------------------------------------------------------------------------
// Phase 6a probes
// ---------------------------------------------------------------------------

/// Read fan RPM using ktime-based pulse delta.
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

/// Probe PCODE 0x7D sub-commands.
unsafe fn probe_pcode_fan(base: *mut core::ffi::c_void, label: &str) {
    pr_info!("--- PCODE 0x7D {} ---\n", label);

    let probes: [(u32, u32, u32, u32, &str); 10] = [
        // (subcmd, param2, data0, data1, description)
        (FSC_READ_FAN_COUNT, 0, 0, 0, "fan_count p2=0"),
        (FSC_READ_FAN_COUNT, 1, 0, 0, "fan_count p2=1"),
        (FSC_READ_CONFIG, 0, 0, 0, "config p2=0"),
        (FSC_READ_CONFIG, 1, 0, 0, "config p2=1"),
        (FSC_READ_TABLE_SIZE, 0, 0, 0, "table_size p2=0"),
        (FSC_READ_FAN_SPEED, 0, 0, 0, "fan_speed p2=0"),
        (FSC_READ_FAN_SPEED, 1, 0, 0, "fan_speed p2=1"),
        (FSC_READ_FAN_SPEED, 0, 1, 0, "fan_speed p2=0 d0=1"),
        (FSC_READ_FAN_SPEED, 1, 1, 0, "fan_speed p2=1 d0=1"),
        (FSC_RESET_AUTO, 0, 0, 0, "reset_auto"),
    ];

    for &(subcmd, param2, d0_in, d1_in, desc) in probes.iter() {
        let cmd = mbox_cmd(CMD_FAN_SPEED, subcmd, param2);
        match unsafe { pcode_cmd(base, cmd, d0_in, d1_in) } {
            Ok((err, d0, d1)) => {
                pr_info!(
                    "  {}: {} d0={:#010x} d1={:#010x}\n",
                    desc,
                    pcode_err_str(err),
                    d0,
                    d1
                );
            }
            Err(_) => pr_info!("  {}: TIMEOUT\n", desc),
        }
    }
}

/// Probe additional PCODE commands (0x5C, 0x5F).
unsafe fn probe_pcode_slpc(base: *mut core::ffi::c_void, label: &str) {
    pr_info!("--- PCODE 0x5C/0x5F {} ---\n", label);

    // 0x5C sub=1: read SLPC fan capability (param1)
    let cmd_5c_1 = mbox_cmd(CMD_SLPC_FAN_CAP, 1, 0);
    match unsafe { pcode_cmd(base, cmd_5c_1, 0, 0) } {
        Ok((err, d0, d1)) => {
            pr_info!("  0x5C sub=1 (cap1): {} d0={:#010x} d1={:#010x}\n",
                pcode_err_str(err), d0, d1);
        }
        Err(_) => pr_info!("  0x5C sub=1: TIMEOUT\n"),
    }

    // 0x5C sub=2: read SLPC fan capability (param2)
    let cmd_5c_2 = mbox_cmd(CMD_SLPC_FAN_CAP, 2, 0);
    match unsafe { pcode_cmd(base, cmd_5c_2, 0, 0) } {
        Ok((err, d0, d1)) => {
            pr_info!("  0x5C sub=2 (cap2): {} d0={:#010x} d1={:#010x}\n",
                pcode_err_str(err), d0, d1);
        }
        Err(_) => pr_info!("  0x5C sub=2: TIMEOUT\n"),
    }

    // 0x5F sub=2: enable fan auto mode
    let cmd_5f_2 = mbox_cmd(CMD_SLPC_FAN_AUTO, 2, 0);
    match unsafe { pcode_cmd(base, cmd_5f_2, 0, 0) } {
        Ok((err, d0, d1)) => {
            pr_info!("  0x5F sub=2 (auto): {} d0={:#010x} d1={:#010x}\n",
                pcode_err_str(err), d0, d1);
        }
        Err(_) => pr_info!("  0x5F sub=2: TIMEOUT\n"),
    }
}

/// Dump fan block registers.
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

/// Dump GuC scratch registers for debugging.
unsafe fn dump_guc_scratch(base: *mut core::ffi::c_void) {
    pr_info!("--- GuC SOFT_SCRATCH state ---\n");
    for i in 0..8_usize {
        let val = unsafe { mmio_read32(base, GUC_SOFT_SCRATCH_BASE + i * 4) };
        pr_info!("  SCRATCH({}): {:#010x}\n", i, val);
    }
}

/// Send a GuC SLPC request and return the response error code (or 0xFFFF for timeout).
unsafe fn try_slpc_event(
    base: *mut core::ffi::c_void,
    event_id: u32,
    argc: u32,
    data0: u32,
    data1: u32,
) -> u32 {
    let slpc_event = (event_id << 8) | argc;
    let mut action: [u32; 4] = [GUC_ACTION_SLPC_REQUEST, slpc_event, data0, data1];

    // Clear scratch registers first to avoid stale data confusion
    for i in 0..8_usize {
        unsafe { mmio_write32(base, GUC_SOFT_SCRATCH_BASE + i * 4, 0) };
    }

    let _ = action; // suppress warning
    match unsafe { guc_send_mmio(base, &action) } {
        Ok(resp) => {
            let resp_type = (resp >> 28) & 0x7;
            let error = resp & 0xFFFF;
            if resp_type == 0 {
                0 // SUCCESS
            } else {
                error
            }
        }
        Err(_) => 0xFFFF, // TIMEOUT
    }
}

/// Main Phase 6a.1 diagnostic experiment.
unsafe fn run_phase6a(base: *mut core::ffi::c_void) {
    pr_info!("=== Phase 6a.1: GuC SLPC diagnostic sweep ===\n");

    unsafe { read_thermals(base) };

    // =====================================================================
    // Step 1: Baseline PCODE check
    // =====================================================================

    pr_info!("--- Baseline PCODE 0x7D ---\n");
    let cmd = mbox_cmd(CMD_FAN_SPEED, FSC_READ_FAN_COUNT, 0);
    match unsafe { pcode_cmd(base, cmd, 0, 0) } {
        Ok((err, d0, _)) => pr_info!("  fan_count: {} d0={:#x}\n", pcode_err_str(err), d0),
        Err(_) => pr_info!("  fan_count: TIMEOUT\n"),
    }

    // =====================================================================
    // Step 2: Acquire GT forcewake
    // =====================================================================

    pr_info!("--- Acquiring GT forcewake ---\n");
    let fw_ok = unsafe { fw_gt_get(base) };
    if !fw_ok {
        pr_err!("Failed to acquire GT forcewake\n");
        return;
    }

    unsafe { dump_guc_scratch(base) };

    // =====================================================================
    // Step 3: SLPC event ID sweep (0-15)
    //
    // Test each event ID with argc=0 (no data) to see which ones the
    // GuC accepts.  Error 0x30 from Phase 6a suggests the GuC rejected
    // event 7.  We want to know if:
    //   a) ALL SLPC events fail via MMIO → transport limitation
    //   b) Only event 7 fails → wrong event ID or unsupported
    //   c) Some events succeed → we learn what works
    // =====================================================================

    pr_info!("--- SLPC event sweep (event_id 0-15, argc=0, no data) ---\n");
    for event_id in 0..16u32 {
        let err = unsafe { try_slpc_event(base, event_id, 0, 0, 0) };
        let tag = match err {
            0 => "SUCCESS",
            0xFFFF => "TIMEOUT",
            _ => "FAILURE",
        };
        pr_info!("  event={:2}: {} (err={:#06x})\n", event_id, tag, err);
    }

    // =====================================================================
    // Step 4: Test known-good SLPC: PARAMETER_SET (event 6)
    //
    // The kernel uses this: intel_guc_slpc_set_param() sends event=6
    // with param_id and value.  Try a benign read-style operation:
    //   SLPC_PARAM_TASK_DEFAULT_FREQ_MHZ = 0, value = 0 (query)
    // =====================================================================

    pr_info!("--- SLPC PARAMETER_SET test (event=6, argc=2) ---\n");
    let err = unsafe { try_slpc_event(base, 6, 2, 0, 0) };
    pr_info!("  PARAMETER_SET(0, 0): err={:#06x}\n", err);

    // Also try PARAMETER_UNSET (event 7) which is the upstream name
    pr_info!("--- SLPC PARAMETER_UNSET test (event=7, argc=1) ---\n");
    let err = unsafe { try_slpc_event(base, 7, 1, 0, 0) };
    pr_info!("  PARAMETER_UNSET(0): err={:#06x}\n", err);

    // =====================================================================
    // Step 5: Retry FAN_SERVICE with variations
    //
    // Try different argc, data, and encoding.
    // =====================================================================

    pr_info!("--- FAN_SERVICE variations (event=7) ---\n");

    let variations: [(u32, u32, u32, &str); 6] = [
        (2, 0x80000002, 0, "argc=2 d0=0x80000002 (original)"),
        (1, 0x80000002, 0, "argc=1 d0=0x80000002"),
        (2, 0x00000002, 0, "argc=2 d0=0x02 (no enable bit)"),
        (2, 0x80000001, 0, "argc=2 d0=0x80000001 (level=1)"),
        (2, 0x80000000, 0, "argc=2 d0=0x80000000 (level=0)"),
        (0, 0, 0, "argc=0 (no data)"),
    ];

    for &(argc, d0, d1, desc) in variations.iter() {
        let err = unsafe { try_slpc_event(base, 7, argc, d0, d1) };
        pr_info!("  {}: err={:#06x}\n", desc, err);
    }

    // =====================================================================
    // Step 6: Try high event IDs (vendor extensions?)
    // =====================================================================

    pr_info!("--- SLPC high event IDs (16-31, argc=0) ---\n");
    for event_id in 16..32u32 {
        let err = unsafe { try_slpc_event(base, event_id, 0, 0, 0) };
        if err != 0x0030 {
            // Only log non-0x30 results to avoid noise
            pr_info!("  event={:2}: err={:#06x}\n", event_id, err);
        }
    }
    pr_info!("  (events showing only non-0x30 results, all others = 0x0030)\n");

    // =====================================================================
    // Step 7: Try non-SLPC GuC actions via MMIO to verify path works
    // =====================================================================

    pr_info!("--- Non-SLPC GuC action test ---\n");

    // HOST2GUC_SELF_CFG = 0x0508 (self-config, used during init)
    // This should be harmless as a read/query
    let action_self_cfg: [u32; 4] = [0x0508, 0, 0, 0];
    // Clear scratch
    for i in 0..8_usize {
        unsafe { mmio_write32(base, GUC_SOFT_SCRATCH_BASE + i * 4, 0) };
    }
    match unsafe { guc_send_mmio(base, &action_self_cfg) } {
        Ok(resp) => {
            let resp_type = (resp >> 28) & 0x7;
            let error = resp & 0xFFFF;
            pr_info!("  SELF_CFG(0x0508): type={} err={:#06x} resp={:#010x}\n",
                resp_type, error, resp);
        }
        Err(_) => pr_info!("  SELF_CFG(0x0508): TIMEOUT\n"),
    }

    // =====================================================================
    // Step 8: Release forcewake
    // =====================================================================

    unsafe { fw_gt_put(base) };

    // =====================================================================
    // Step 9: Check PCODE after all the experiments
    // =====================================================================

    pr_info!("--- PCODE 0x7D after sweep ---\n");
    let cmd2 = mbox_cmd(CMD_FAN_SPEED, FSC_READ_FAN_COUNT, 0);
    match unsafe { pcode_cmd(base, cmd2, 0, 0) } {
        Ok((err, d0, _)) => pr_info!("  fan_count: {} d0={:#x}\n", pcode_err_str(err), d0),
        Err(_) => pr_info!("  fan_count: TIMEOUT\n"),
    }

    // Quick RPM check
    unsafe { read_fan_rpm(base) };

    pr_info!("=== Phase 6a.1 diagnostic end ===\n");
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
        pr_info!("loading — Phase 6a.1 GuC SLPC diagnostic sweep\n");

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

        pr_info!(
            "MMIO mapped at {:p} (size {:#x}, BAR0 len {:#x})\n",
            mmio_base, MMIO_MAP_SIZE, bar0_len
        );

        unsafe { run_phase6a(mmio_base) };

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
