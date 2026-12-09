//! System registers: bit definitions and `mrs`/`msr` wrappers.
//!
//! Names follow the Arm Architecture Reference Manual (DDI 0487), so each one
//! can be looked up there. The boot values built from these bits are passed
//! to boot.S by `global_asm!` in arch/mod.rs.

use core::arch::asm;

// HCR_EL2, Hypervisor Configuration Register. Controls what EL2 traps and how
// EL1 runs.

/// RW: EL1 runs in AArch64. If 0, EL1 would run in AArch32.
pub const HCR_EL2_RW: u64 = 1 << 31;

// CNTHCTL_EL2, Counter-timer Hypervisor Control. Decides whether EL1 may touch
// the physical counter and timer, or traps to EL2 when it tries.

/// EL1PCTEN: EL1 may read the physical counter, CNTPCT_EL0.
pub const CNTHCTL_EL2_EL1PCTEN: u64 = 1 << 0;
/// EL1PCEN: EL1 may use the physical timer registers, CNTP_*_EL0.
pub const CNTHCTL_EL2_EL1PCEN: u64 = 1 << 1;

// SPSR_ELx, Saved Program Status Register. `eret` copies it into PSTATE, so it
// chooses the exception level, stack pointer and interrupt masks to return to.

/// D: debug exceptions masked.
pub const SPSR_D: u64 = 1 << 9;
/// A: SError (asynchronous abort) masked.
pub const SPSR_A: u64 = 1 << 8;
/// I: IRQ masked.
pub const SPSR_I: u64 = 1 << 7;
/// F: FIQ masked.
pub const SPSR_F: u64 = 1 << 6;
/// M[3:0] = EL0t: return to EL0, using SP_EL0, in AArch64 (M[4] = 0), with
/// D, A, I and F all unmasked so timer and UART interrupts keep firing.
pub const SPSR_M_EL0T: u64 = 0b0000;
/// M[3:0] = EL1h: return to EL1, using SP_EL1 as the stack pointer.
pub const SPSR_M_EL1H: u64 = 0b0101;

// SCTLR_EL1, System Control Register for EL1. Turns the MMU, caches and
// alignment checks on and off.

/// Bits that must be written as 1 on ARMv8.0: 11, 20, 22, 23, 28, 29. Later
/// architecture versions give them meanings, and 1 is the old behaviour.
pub const SCTLR_EL1_RES1: u64 =
    (1 << 29) | (1 << 28) | (1 << 23) | (1 << 22) | (1 << 20) | (1 << 11);
/// SA: an EL1 load or store through a misaligned SP raises an SP alignment fault.
pub const SCTLR_EL1_SA: u64 = 1 << 3;
/// SA0: the same check for EL0.
pub const SCTLR_EL1_SA0: u64 = 1 << 4;
/// M: the MMU is on. EL1 and EL0 addresses go through the translation tables.
pub const SCTLR_EL1_M: u64 = 1 << 0;
/// C: data accesses to Normal memory may be cached.
pub const SCTLR_EL1_C: u64 = 1 << 2;
/// I: instruction fetches may be cached.
pub const SCTLR_EL1_I: u64 = 1 << 12;

/// SCTLR_EL1 as boot.S first sets it: MMU and caches off, known state.
pub const SCTLR_EL1_BOOT: u64 = SCTLR_EL1_RES1 | SCTLR_EL1_SA | SCTLR_EL1_SA0;
/// SCTLR_EL1 once boot.S turns the MMU and caches on.
pub const SCTLR_EL1_MMU_ON: u64 = SCTLR_EL1_BOOT | SCTLR_EL1_M | SCTLR_EL1_C | SCTLR_EL1_I;

// TCR_EL1, Translation Control Register. Describes the translation tables
// for the two halves of the address space: TTBR0_EL1 translates addresses
// whose top 16 bits are 0 (the lower half), TTBR1_EL1 those whose top 16
// bits are 1 (the upper half). Everything in between faults.

/// T0SZ, bits [5:0] = 16: the lower half spans 2^(64-16) = 2^48 bytes, so a
/// walk takes four levels of 4 KB tables.
pub const TCR_EL1_T0SZ_48: u64 = 16;
/// IRGN0, ORGN0 = write-back cacheable: the MMU's table walks through
/// TTBR0_EL1 may use the inner and outer caches, like ordinary loads.
pub const TCR_EL1_IRGN0_WB: u64 = 0b01 << 8;
pub const TCR_EL1_ORGN0_WB: u64 = 0b01 << 10;
/// SH0 = inner shareable: those walks are coherent with other cores.
pub const TCR_EL1_SH0_INNER: u64 = 0b11 << 12;
/// TG0 = 4 KB pages for the lower half.
pub const TCR_EL1_TG0_4K: u64 = 0b00 << 14;
/// T1SZ, IRGN1, ORGN1, SH1: the same choices for the upper half.
pub const TCR_EL1_T1SZ_48: u64 = 16 << 16;
pub const TCR_EL1_IRGN1_WB: u64 = 0b01 << 24;
pub const TCR_EL1_ORGN1_WB: u64 = 0b01 << 26;
pub const TCR_EL1_SH1_INNER: u64 = 0b11 << 28;
/// TG1 = 4 KB pages for the upper half. TG1 encodes the sizes differently
/// from TG0: 4 KB is 0b10 here, and 0b00 here would be invalid.
pub const TCR_EL1_TG1_4K: u64 = 0b10 << 30;
/// IPS, bits [34:32]: the physical address size, which is the largest
/// address a descriptor may point to. boot.S copies it from the CPU's
/// ID_AA64MMFR0_EL1.PARange, the size this CPU supports.
pub const TCR_EL1_IPS_SHIFT: u64 = 32;

/// TCR_EL1 as boot.S sets it, before IPS is filled in.
pub const TCR_EL1_BOOT: u64 = TCR_EL1_T0SZ_48
    | TCR_EL1_IRGN0_WB
    | TCR_EL1_ORGN0_WB
    | TCR_EL1_SH0_INNER
    | TCR_EL1_TG0_4K
    | TCR_EL1_T1SZ_48
    | TCR_EL1_IRGN1_WB
    | TCR_EL1_ORGN1_WB
    | TCR_EL1_SH1_INNER
    | TCR_EL1_TG1_4K;

/// Defines `pub fn NAME() -> u64`, which reads system register NAME with MRS.
/// Only for registers whose read has no side effects.
macro_rules! read_sysreg_fn {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        pub fn $name() -> u64 {
            let value: u64;
            // SAFETY: reading this register has no side effects and touches
            // no memory.
            unsafe {
                asm!(
                    concat!("mrs {}, ", stringify!($name)),
                    out(reg) value,
                    options(nomem, nostack, preserves_flags),
                );
            }
            value
        }
    };
}

read_sysreg_fn!(
    /// ESR_EL1, Exception Syndrome Register: why the last exception taken to
    /// EL1 happened. Not updated by IRQ or FIQ.
    esr_el1
);

read_sysreg_fn!(
    /// FAR_EL1, Fault Address Register: the address that caused the last
    /// abort or alignment fault taken to EL1. UNKNOWN for other exceptions.
    far_el1
);

read_sysreg_fn!(
    /// TTBR0_EL1, Translation Table Base Register 0: holds the lower-half
    /// level 0 table physical address in bits [47:1] and the ASID in [63:48].
    ttbr0_el1
);

read_sysreg_fn!(
    /// CNTFRQ_EL0: how many times per second the system counter counts up.
    cntfrq_el0
);

read_sysreg_fn!(
    /// CNTP_CTL_EL0: EL1 physical timer control (see the CNTP_CTL_* bits).
    cntp_ctl_el0
);

read_sysreg_fn!(
    /// CNTP_CVAL_EL0: the counter value at which the EL1 physical timer fires.
    cntp_cval_el0
);

/// Defines `pub fn FN(value)`, which writes system register NAME with MSR,
/// then an ISB so the write has taken effect before the next instruction.
/// Only for registers whose writes cannot break memory safety.
macro_rules! write_sysreg_fn {
    ($(#[$doc:meta])* $fn_name:ident, $name:ident) => {
        $(#[$doc])*
        pub fn $fn_name(value: u64) {
            // SAFETY: registers defined with this macro only control the
            // timer, which cannot affect memory safety.
            unsafe {
                asm!(
                    concat!("msr ", stringify!($name), ", {}"),
                    "isb",
                    in(reg) value,
                    options(nostack, preserves_flags),
                );
            }
        }
    };
}

write_sysreg_fn!(
    /// Writes CNTP_CTL_EL0.
    set_cntp_ctl_el0,
    cntp_ctl_el0
);

write_sysreg_fn!(
    /// Writes CNTP_CVAL_EL0.
    set_cntp_cval_el0,
    cntp_cval_el0
);

/// CNTP_CTL_EL0.ENABLE: the timer is on.
pub const CNTP_CTL_ENABLE: u64 = 1 << 0;
/// CNTP_CTL_EL0.ISTATUS (read-only): the firing condition is met, i.e. the
/// counter has reached CNTP_CVAL_EL0.
pub const CNTP_CTL_ISTATUS: u64 = 1 << 2;

/// CNTPCT_EL0, the physical counter. The CPU may read it early, out of
/// program order; the ISB first makes the read happen here.
pub fn cntpct_el0() -> u64 {
    let value: u64;
    // SAFETY: an ISB and a counter read have no side effects on memory.
    unsafe {
        asm!("isb", "mrs {}, cntpct_el0", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// The exception level the CPU is running at, 0 to 3. Reads CurrentEL, which
/// holds the level in bits [3:2].
pub fn current_el() -> u64 {
    let value: u64;
    // SAFETY: reading CurrentEL has no side effects and touches no memory.
    unsafe {
        asm!("mrs {}, CurrentEL", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    (value >> 2) & 0b11
}
