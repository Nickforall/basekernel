//! Exceptions: the trap frame, and the Rust side of every exception taken to
//! EL1.
//!
//! vectors.S saves a `TrapFrame` and calls `handle_exception`. For now every
//! exception is reported. A BRK then resumes at the next instruction; anything
//! else is fatal.

use super::{daif, sysreg};
use crate::console;
use core::fmt::{self, Write};
use core::mem::{offset_of, size_of};

/// The registers vectors.S saves on exception entry. vectors.S takes the
/// offsets of `sp_el0`, `elr` and `spsr` and the total size from this struct
/// (see arch/mod.rs), so the two cannot drift apart.
#[repr(C)]
pub struct TrapFrame {
    /// x0 to x30. x29 is the frame pointer, x30 the link register.
    pub x: [u64; 31],
    /// SP_EL0, the EL0 stack pointer. Unused until userspace (M6).
    pub sp_el0: u64,
    /// ELR_EL1: where ERET will return to. For a fault or BRK, the address of
    /// the instruction that caused it.
    pub elr: u64,
    /// SPSR_EL1: PSTATE when the exception happened; ERET restores it.
    pub spsr: u64,
}

// vectors.S stores x0..x30 in pairs from offset 0, and pushes the frame on the
// stack, which must stay 16-byte aligned.
const _: () = {
    assert!(offset_of!(TrapFrame, x) == 0);
    assert!(size_of::<TrapFrame>() == 34 * 8);
    assert!(size_of::<TrapFrame>().is_multiple_of(16));
};

/// The four groups of vector table slots: where the exception came from.
const ORIGINS: [&str; 4] = [
    "EL1 using SP_EL0",
    "EL1 using SP_EL1",
    "EL0 in AArch64",
    "EL0 in AArch32",
];
/// The four slots in each group: what kind of exception.
const KINDS: [&str; 4] = ["synchronous", "IRQ", "FIQ", "SError"];

/// Slot of a synchronous exception from the kernel itself (EL1h).
const SLOT_EL1H_SYNC: u64 = 4;

/// ESR_EL1 exception classes (EC) that get special treatment.
const EC_SVC_AARCH64: u64 = 0x15;
const EC_INSTRUCTION_ABORT_LOWER: u64 = 0x20;
const EC_INSTRUCTION_ABORT_SAME: u64 = 0x21;
const EC_PC_ALIGNMENT: u64 = 0x22;
const EC_DATA_ABORT_LOWER: u64 = 0x24;
const EC_DATA_ABORT_SAME: u64 = 0x25;
const EC_BRK: u64 = 0x3c;

/// Called by vectors.S for a synchronous exception from EL0 in AArch64
/// (slot 8), with IRQs masked by hardware exception entry.
///
/// An `SVC #0` instruction dispatches to the syscall table (with IRQs unmasked
/// while the syscall runs, then masked again before returning to
/// `exception_return`). Any other EL0 synchronous exception (aborts, W^X
/// violations, privileged instructions, alignment faults, non-zero SVC) is
/// reported and kills the offending process without disturbing the kernel or
/// any other process.
#[unsafe(no_mangle)]
extern "C" fn handle_el0_sync(frame: &mut TrapFrame, slot: u64) {
    // Capture ESR_EL1 and FAR_EL1 immediately while IRQs are still masked;
    // once unmasked, preemption or another exception could overwrite them.
    let esr = sysreg::esr_el1();
    let far = sysreg::far_el1();

    if exception_class(esr) == EC_SVC_AARCH64 && (esr & 0xffff) == 0 {
        // For SVC, the CPU already sets ELR_EL1 to the instruction *after*
        // SVC, so we do not advance frame.elr.
        daif::unmask_irq();
        crate::syscall::dispatch(frame);
        daif::mask_irq();
        return;
    }

    // EL0 fault: report without taking the console lock, then kill the
    // process. Because the exception came from EL0, this core cannot hold
    // SCHEDULER's lock, so reading the process's pid/name here cannot deadlock.
    let mut out = console::unlocked();
    let _ = report(&mut out, frame, slot, esr, far);
    if let Some(proc) = crate::sched::current_process() {
        let pid = proc.pid;
        let name = proc.name.as_ref();
        let class = exception_class(esr);
        let far_valid = matches!(
            class,
            EC_DATA_ABORT_LOWER | EC_INSTRUCTION_ABORT_LOWER | EC_PC_ALIGNMENT
        ) && (esr & (1 << 10) == 0);
        if far_valid {
            let _ = writeln!(
                out,
                "process {pid} ({name}) killed (ESR {esr:#018x}, FAR {far:#018x})"
            );
        } else {
            let _ = writeln!(out, "process {pid} ({name}) killed (ESR {esr:#018x})");
        }
    }
    daif::unmask_irq();
    crate::process::kill_current(esr, far);
}

/// Called by vectors.S for every exception taken to EL1, with `frame` the
/// trap frame it just pushed and `slot` the vector table slot (0 to 15).
/// Changes to `frame` take effect when vectors.S restores it and returns.
#[unsafe(no_mangle)]
extern "C" fn handle_exception(frame: &mut TrapFrame, slot: u64) {
    let esr = sysreg::esr_el1();
    let far = sysreg::far_el1();
    let mut out = console::unlocked();
    // Writing to the UART cannot fail.
    let _ = report(&mut out, frame, slot, esr, far);

    if slot == SLOT_EL1H_SYNC && exception_class(esr) == EC_BRK {
        // ELR_EL1 points at the BRK itself. Returning there would trap again
        // forever, so step over it: every A64 instruction is 4 bytes.
        frame.elr += 4;
        let _ = writeln!(out, "  resuming at {:#018x}", frame.elr);
        return;
    }

    panic!(
        "unhandled {} exception from {}",
        KINDS[(slot % 4) as usize],
        ORIGINS[(slot / 4) as usize]
    );
}

/// ESR_EL1.EC, bits [31:26]: the exception class.
fn exception_class(esr: u64) -> u64 {
    (esr >> 26) & 0x3f
}

/// Prints what happened and the saved registers.
fn report(out: &mut impl Write, frame: &TrapFrame, slot: u64, esr: u64, far: u64) -> fmt::Result {
    let kind = slot % 4;
    writeln!(
        out,
        "\nEXCEPTION: {} from {}",
        KINDS[kind as usize],
        ORIGINS[(slot / 4) as usize]
    )?;

    // ESR_EL1 describes synchronous exceptions and SErrors. IRQ and FIQ
    // leave it unchanged, so it would describe some older exception.
    if kind == 0 || kind == 3 {
        let class = exception_class(esr);
        // ISS, bits [24:0]: details whose meaning depends on the class.
        let iss = esr & 0x1ff_ffff;
        writeln!(
            out,
            "  ESR_EL1  {esr:#018x}  class {class:#04x}: {}",
            class_name(class)
        )?;
        match class {
            EC_DATA_ABORT_LOWER | EC_DATA_ABORT_SAME => {
                // WnR, ISS bit 6: the access was a write.
                let access = if iss & (1 << 6) != 0 { "write" } else { "read" };
                writeln!(out, "           {access}, {}", FaultStatus(iss & 0x3f))?;
                fault_address(out, iss, far)?;
            }
            EC_INSTRUCTION_ABORT_LOWER | EC_INSTRUCTION_ABORT_SAME => {
                writeln!(out, "           {}", FaultStatus(iss & 0x3f))?;
                fault_address(out, iss, far)?;
            }
            EC_PC_ALIGNMENT => writeln!(out, "  FAR_EL1  {far:#018x}")?,
            // ISS bits [15:0] hold the BRK's immediate operand.
            EC_BRK => writeln!(out, "           immediate {:#x}", iss & 0xffff)?,
            _ => {}
        }
    }

    writeln!(
        out,
        "  ELR_EL1  {:#018x}  SPSR_EL1 {:#018x}  SP_EL0 {:#018x}",
        frame.elr, frame.spsr, frame.sp_el0
    )?;

    // The stack pointer when the exception hit. For an exception from EL1h
    // the frame was pushed on that same stack, just below it.
    let sp = frame as *const TrapFrame as usize + size_of::<TrapFrame>();
    // Four registers per line. `{i:<2}` pads the number so "x9 " and "x10"
    // take the same width and the columns line up.
    for (i, value) in frame.x.iter().enumerate() {
        write!(out, "  x{i:<2} {value:#018x}")?;
        if i % 4 == 3 {
            writeln!(out)?;
        }
    }
    writeln!(out, "  sp  {sp:#018x}")
}

/// Prints FAR_EL1 for an abort, unless ISS.FnV (bit 10) says it is not valid.
fn fault_address(out: &mut impl Write, iss: u64, far: u64) -> fmt::Result {
    if iss & (1 << 10) != 0 {
        writeln!(out, "  FAR_EL1  not valid for this abort")
    } else {
        writeln!(out, "  FAR_EL1  {far:#018x}")
    }
}

/// A short name for an exception class, from the ESR_EL1 description in the
/// Arm Architecture Reference Manual.
fn class_name(class: u64) -> &'static str {
    match class {
        0x00 => "unknown reason (e.g. an undefined instruction)",
        0x01 => "trapped WFI or WFE",
        0x07 => "trapped FP/SIMD access",
        0x0e => "illegal execution state",
        0x15 => "SVC instruction (system call)",
        0x18 => "trapped MSR, MRS or system instruction",
        0x20 => "instruction abort from a lower EL",
        0x21 => "instruction abort from the same EL",
        0x22 => "PC alignment fault",
        0x24 => "data abort from a lower EL",
        0x25 => "data abort from the same EL",
        0x26 => "SP alignment fault",
        0x2f => "SError",
        0x30 | 0x31 => "hardware breakpoint",
        0x32 | 0x33 => "software step",
        0x34 | 0x35 => "watchpoint",
        0x3c => "BRK instruction",
        _ => "not decoded here; see ESR_EL1 in the Arm ARM",
    }
}

/// The fault status code of an abort: ISS bits [5:0], called DFSC for data
/// aborts and IFSC for instruction aborts.
struct FaultStatus(u64);

impl fmt::Display for FaultStatus {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let code = self.0;
        // For the first four kinds, the low two bits are the page table level.
        let level = code & 0b11;
        match code {
            0b00_0000..=0b00_0011 => write!(f, "address size fault, level {level}"),
            0b00_0100..=0b00_0111 => write!(f, "translation fault, level {level}"),
            0b00_1001..=0b00_1011 => write!(f, "access flag fault, level {level}"),
            0b00_1101..=0b00_1111 => write!(f, "permission fault, level {level}"),
            0b01_0000 => write!(f, "synchronous external abort"),
            0b10_0001 => write!(f, "alignment fault"),
            0b11_0000 => write!(f, "TLB conflict abort"),
            _ => write!(f, "fault status {code:#04x}"),
        }
    }
}
