// SPDX-License-Identifier: GPL-2.0

//! Intel Arc discrete GPU PCODE mailbox probe.
//!
//! Discovers Intel Arc Alchemist (DG2) and Battlemage (BMG) GPUs, maps their
//! MMIO register space, and probes PCODE mailbox subcommands to determine
//! which tuning knobs the hardware supports.
//!
//! This module does NOT bind the PCI device (xe already owns it). Instead it
//! locates the GPU via `pci_get_class`, reads BAR0, and maps the PCODE
//! register region directly.
//!
//! Phase 1: Read-only discovery only. Results logged to dmesg.

use kernel::bindings;
use kernel::prelude::*;

// ---------------------------------------------------------------------------
// PCODE mailbox register offsets (from xe_pcode_regs.h / xe_pcode_api.h)
// ---------------------------------------------------------------------------

/// PCODE command register. Bit 31 = READY/RUN. Lower bits = error code.
const PCODE_MAILBOX: usize = 0x13_8124;
/// PCODE data register 0 — primary data in/out.
const PCODE_DATA0: usize = 0x13_8128;
/// PCODE data register 1 — secondary data.
#[allow(dead_code)]
const PCODE_DATA1: usize = 0x13_812C;

/// Bit 31 of the mailbox register: set to issue command, cleared when done.
const PCODE_READY: u32 = 1 << 31;
/// Maximum poll iterations before declaring timeout.
const PCODE_POLL_LIMIT: u32 = 10_000;

// ---------------------------------------------------------------------------
// PCODE error codes (lower 8 bits of mailbox after command completes)
// ---------------------------------------------------------------------------

const PCODE_OK: u32 = 0x0;
const PCODE_ILLEGAL_CMD: u32 = 0x1;
const PCODE_TIMEOUT_ERR: u32 = 0x2;
const PCODE_ILLEGAL_DATA: u32 = 0x3;
const PCODE_ILLEGAL_SUBCMD: u32 = 0x4;
const PCODE_LOCKED: u32 = 0x6;
const PCODE_REJECTED: u32 = 0x11;

// ---------------------------------------------------------------------------
// PCODE commands to probe
// ---------------------------------------------------------------------------

/// Fan speed control — subcmd 0x4 = read num fans, 0x5 = likely write duty.
const CMD_FAN_SPEED: u32 = 0x7D;
/// Late binding — subcmd 0x0 = capability, 0x1 = fan table, 0x2 = VR config.
const CMD_LATE_BINDING: u32 = 0x5C;
/// Read minimum frequency table.
const CMD_READ_MIN_FREQ: u32 = 0x9;
/// Frequency config — subcmd 0x0 = fused P0, 0x1 = fused Pn.
const CMD_FREQ_CONFIG: u32 = 0x6E;
/// Thermal info — subcmd 0x0 = limits, 0x1 = config, 0x2 = data.
const CMD_THERMAL_INFO: u32 = 0x25;

// Late binding capability bit positions (from xe_pcode_api.h)
const LB_V1_FAN_SUPPORTED: u32 = 1 << 0;
const LB_VR_PARAMS_SUPPORTED: u32 = 1 << 3;
const LB_V1_FAN_PROVISIONED: u32 = 1 << 16;
const LB_VR_PARAMS_PROVISIONED: u32 = 1 << 19;

/// Size of the MMIO region to map. Must cover all PCODE registers.
/// Highest register we access is ~0x138434. Round up to 1.25 MiB.
const MMIO_MAP_SIZE: usize = 0x14_0000;

/// Intel PCI vendor ID.
const PCI_VENDOR_INTEL: u16 = 0x8086;
/// PCI class for VGA display controller (base class 0x03, subclass 0x00).
const PCI_CLASS_VGA: u32 = 0x03_0000;

// ---------------------------------------------------------------------------
// Module declaration
// ---------------------------------------------------------------------------

module! {
    type: XePcode,
    name: "xe_pcode",
    authors: ["caniko"],
    description: "Intel Arc GPU PCODE probe (Phase 1: read-only discovery)",
    license: "GPL",
}

// ---------------------------------------------------------------------------
// MMIO helpers — raw volatile access (safe on x86 for MMIO)
// ---------------------------------------------------------------------------

/// Read a 32-bit MMIO register at `base + offset`.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer and `offset` must be within
/// the mapped region.
unsafe fn mmio_read32(base: *mut core::ffi::c_void, offset: usize) -> u32 {
    let ptr = unsafe { base.byte_add(offset) as *const u32 };
    unsafe { core::ptr::read_volatile(ptr) }
}

/// Write a 32-bit value to MMIO register at `base + offset`.
///
/// # Safety
/// Same requirements as `mmio_read32`.
unsafe fn mmio_write32(base: *mut core::ffi::c_void, offset: usize, val: u32) {
    let ptr = unsafe { base.byte_add(offset) as *mut u32 };
    unsafe { core::ptr::write_volatile(ptr, val) };
}

// ---------------------------------------------------------------------------
// PCODE mailbox I/O
// ---------------------------------------------------------------------------

/// Send a PCODE command and read the response.
///
/// Protocol:
/// 1. Write `data` to DATA0
/// 2. Write `cmd | PCODE_READY` to MAILBOX
/// 3. Poll MAILBOX until READY bit clears (or timeout)
/// 4. Error code is in the lower 8 bits of MAILBOX
/// 5. Result data is in DATA0
///
/// Returns `(error_code, data0)` on successful communication.
/// Returns `Err(ETIMEDOUT)` if the READY bit never clears.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer covering PCODE registers.
unsafe fn pcode_read(
    base: *mut core::ffi::c_void,
    cmd: u32,
    data: u32,
) -> Result<(u32, u32)> {
    // Write input data
    unsafe { mmio_write32(base, PCODE_DATA0, data) };

    // Issue command
    unsafe { mmio_write32(base, PCODE_MAILBOX, cmd | PCODE_READY) };

    // Poll for completion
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

/// Human-readable PCODE error code.
fn pcode_err_str(code: u32) -> &'static str {
    match code {
        PCODE_OK => "OK",
        PCODE_ILLEGAL_CMD => "ILLEGAL_CMD",
        PCODE_TIMEOUT_ERR => "TIMEOUT",
        PCODE_ILLEGAL_DATA => "ILLEGAL_DATA",
        PCODE_ILLEGAL_SUBCMD => "ILLEGAL_SUBCMD",
        PCODE_LOCKED => "LOCKED",
        PCODE_REJECTED => "REJECTED",
        _ => "UNKNOWN",
    }
}

// ---------------------------------------------------------------------------
// PCODE probe logic
// ---------------------------------------------------------------------------

/// Probe a PCODE command with a given subcommand.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer.
unsafe fn probe_cmd(
    base: *mut core::ffi::c_void,
    cmd: u32,
    subcmd: u32,
) -> Result<(u32, u32)> {
    let encoded = cmd | (subcmd << 8);
    unsafe { pcode_read(base, encoded, 0) }
}

/// Log a probe result.
fn log_probe(label: &str, subcmd_str: &str, result: Result<(u32, u32)>) {
    match result {
        Ok((err, data)) => {
            pr_info!(
                "  {}: {} (err={:#x}) data={:#010x}\n",
                subcmd_str,
                pcode_err_str(err),
                err,
                data
            );
            // Decode late binding capability bits
            if label == "LATE_BINDING" && subcmd_str == "GET_CAPABILITY" && err == PCODE_OK {
                pr_info!(
                    "    V1_FAN_SUPPORTED:      {}\n",
                    if data & LB_V1_FAN_SUPPORTED != 0 { "yes" } else { "no" }
                );
                pr_info!(
                    "    VR_PARAMS_SUPPORTED:   {}\n",
                    if data & LB_VR_PARAMS_SUPPORTED != 0 { "yes" } else { "no" }
                );
                pr_info!(
                    "    V1_FAN_PROVISIONED:    {}\n",
                    if data & LB_V1_FAN_PROVISIONED != 0 { "yes" } else { "no" }
                );
                pr_info!(
                    "    VR_PARAMS_PROVISIONED: {}\n",
                    if data & LB_VR_PARAMS_PROVISIONED != 0 { "yes" } else { "no" }
                );
            }
        }
        Err(_) => {
            pr_info!("  {}: POLL_TIMEOUT\n", subcmd_str);
        }
    }
}

/// Run the full PCODE probe sequence. Read-only — no writes to GPU state.
///
/// # Safety
/// `base` must be a valid ioremap'd pointer covering PCODE registers.
unsafe fn probe_pcode(base: *mut core::ffi::c_void) {
    pr_info!("=== PCODE mailbox probe begin ===\n");

    // --- Fan speed control (0x7D) ---
    pr_info!("--- FAN_SPEED_CONTROL (0x7D) ---\n");
    for subcmd in 0x0..=0xF_u32 {
        let label = match subcmd {
            0x4 => "READ_NUM_FANS",
            0x5 => "WRITE_FAN(likely)",
            _ => "",
        };
        let subcmd_str = if label.is_empty() {
            match subcmd {
                0x0 => "subcmd 0x0",
                0x1 => "subcmd 0x1",
                0x2 => "subcmd 0x2",
                0x3 => "subcmd 0x3",
                0x6 => "subcmd 0x6",
                0x7 => "subcmd 0x7",
                0x8 => "subcmd 0x8",
                0x9 => "subcmd 0x9",
                0xA => "subcmd 0xA",
                0xB => "subcmd 0xB",
                0xC => "subcmd 0xC",
                0xD => "subcmd 0xD",
                0xE => "subcmd 0xE",
                0xF => "subcmd 0xF",
                _ => "subcmd ???",
            }
        } else {
            label
        };
        log_probe("FAN_SPEED", subcmd_str, unsafe { probe_cmd(base, CMD_FAN_SPEED, subcmd) });
    }

    // --- Late binding (0x5C) ---
    pr_info!("--- PCODE_LATE_BINDING (0x5C) ---\n");
    log_probe(
        "LATE_BINDING",
        "GET_CAPABILITY",
        unsafe { probe_cmd(base, CMD_LATE_BINDING, 0x0) },
    );
    log_probe(
        "LATE_BINDING",
        "FAN_TABLE",
        unsafe { probe_cmd(base, CMD_LATE_BINDING, 0x1) },
    );
    log_probe(
        "LATE_BINDING",
        "VR_CONFIG",
        unsafe { probe_cmd(base, CMD_LATE_BINDING, 0x2) },
    );

    // --- Read min frequency table (0x9) ---
    pr_info!("--- PCODE_READ_MIN_FREQ (0x09) ---\n");
    log_probe("MIN_FREQ", "READ", unsafe { pcode_read(base, CMD_READ_MIN_FREQ, 0) });

    // --- Frequency config (0x6E) ---
    pr_info!("--- PCODE_FREQUENCY_CONFIG (0x6E) ---\n");
    log_probe(
        "FREQ_CONFIG",
        "FUSED_P0",
        unsafe { probe_cmd(base, CMD_FREQ_CONFIG, 0x0) },
    );
    log_probe(
        "FREQ_CONFIG",
        "FUSED_PN",
        unsafe { probe_cmd(base, CMD_FREQ_CONFIG, 0x1) },
    );

    // --- Thermal info (0x25) ---
    pr_info!("--- PCODE_THERMAL_INFO (0x25) ---\n");
    log_probe(
        "THERMAL",
        "LIMITS",
        unsafe { probe_cmd(base, CMD_THERMAL_INFO, 0x0) },
    );
    log_probe(
        "THERMAL",
        "CONFIG",
        unsafe { probe_cmd(base, CMD_THERMAL_INFO, 0x1) },
    );
    log_probe("THERMAL", "DATA", unsafe { probe_cmd(base, CMD_THERMAL_INFO, 0x2) });

    pr_info!("=== PCODE mailbox probe end ===\n");
}

// ---------------------------------------------------------------------------
// Module lifecycle
// ---------------------------------------------------------------------------

struct XePcode {
    mmio_base: *mut core::ffi::c_void,
}

// SAFETY: mmio_base is a raw ioremap pointer that is only accessed through
// volatile reads/writes. The module holds exclusive logical ownership of the
// PCODE register region during its lifetime.
unsafe impl Send for XePcode {}
unsafe impl Sync for XePcode {}

impl kernel::Module for XePcode {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        pr_info!("loading — Phase 1 PCODE discovery\n");

        // Find an Intel VGA device via PCI class iteration.
        // SAFETY: pci_get_class is safe to call with a null `from` pointer
        // for starting iteration. It increments the device refcount.
        let pdev = unsafe { bindings::pci_get_class(PCI_CLASS_VGA, core::ptr::null_mut()) };

        // Iterate until we find an Intel device
        let mut dev = pdev;
        let mut found_dev: *mut bindings::pci_dev = core::ptr::null_mut();

        while !dev.is_null() {
            let vendor = unsafe { (*dev).vendor };
            if vendor == PCI_VENDOR_INTEL {
                found_dev = dev;
                break;
            }
            // Get next VGA device. pci_get_class releases the previous dev ref.
            dev = unsafe { bindings::pci_get_class(PCI_CLASS_VGA, dev) };
        }

        if found_dev.is_null() {
            pr_err!("no Intel VGA device found\n");
            return Err(ENODEV);
        }

        let device_id = unsafe { (*found_dev).device };
        pr_info!(
            "Intel GPU found — vendor:{:#06x} device:{:#06x}\n",
            PCI_VENDOR_INTEL,
            device_id
        );

        // Read BAR0 physical address and length from the PCI resource array.
        let bar0_start = unsafe { (*found_dev).resource[0].start };
        let bar0_end = unsafe { (*found_dev).resource[0].end };
        let bar0_len = (bar0_end - bar0_start + 1) as usize;

        pr_info!(
            "BAR0 phys={:#x} len={:#x}\n",
            bar0_start,
            bar0_len
        );

        if bar0_len < MMIO_MAP_SIZE {
            pr_err!(
                "BAR0 too small ({:#x} < {:#x})\n",
                bar0_len,
                MMIO_MAP_SIZE
            );
            // Release PCI device reference
            unsafe { bindings::pci_dev_put(found_dev) };
            return Err(ENOMEM);
        }

        // Release PCI device reference — we only needed it for BAR0 info.
        // The physical address remains valid regardless.
        unsafe { bindings::pci_dev_put(found_dev) };

        // Map the PCODE register region.
        // SAFETY: bar0_start is a valid physical address from PCI config space,
        // and MMIO_MAP_SIZE is within the BAR0 region.
        let mmio_base = unsafe { bindings::ioremap(bar0_start, MMIO_MAP_SIZE) };

        if mmio_base.is_null() {
            pr_err!("ioremap failed\n");
            return Err(ENOMEM);
        }

        pr_info!("MMIO mapped at {:p}\n", mmio_base);

        // Run the PCODE probe sequence.
        // SAFETY: mmio_base is a valid ioremap'd pointer covering PCODE registers.
        unsafe { probe_pcode(mmio_base) };

        Ok(XePcode { mmio_base })
    }
}

impl Drop for XePcode {
    fn drop(&mut self) {
        if !self.mmio_base.is_null() {
            // SAFETY: mmio_base was allocated by ioremap in init.
            unsafe { bindings::iounmap(self.mmio_base) };
        }
        pr_info!("unloaded\n");
    }
}
