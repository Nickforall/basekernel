//! Masking and unmasking IRQs through PSTATE.DAIF.
//!
//! PSTATE has four mask bits: D (debug exceptions), A (SError), I (IRQ) and
//! F (FIQ). A set bit holds that kind of exception off. The kernel only uses
//! I. They are set at boot, and the CPU sets them again on every exception
//! entry, so handlers run with IRQs masked.
//!
//! `MSR DAIFSet, #imm` and `MSR DAIFClr, #imm` set or clear bits with a 4-bit
//! immediate in D, A, I, F order, so #2 means I. `MRS`/`MSR DAIF` read and
//! write all four at once, at their PSTATE positions (I is bit 7). Writes to
//! PSTATE are self-synchronizing: the next instruction already runs with the
//! new mask, so no ISB is needed.
//!
//! None of the asm below has the `nomem` option, so each is also a compiler
//! barrier. The compiler cannot move memory accesses into or out of a section
//! where IRQs are masked.

use core::arch::asm;

/// The I bit in the DAIF register view.
const DAIF_I: u64 = 1 << 7;

/// The DAIF value from before `save_and_mask_irq`.
#[derive(Clone, Copy)]
pub struct SavedDaif(u64);

/// Unmasks IRQs. A pending interrupt is taken right after this instruction.
pub fn unmask_irq() {
    // SAFETY: changing the IRQ mask only changes when interrupts are taken.
    unsafe { asm!("msr daifclr, #2", options(nostack, preserves_flags)) }
}

/// Masks IRQs.
pub fn mask_irq() {
    // SAFETY: as for `unmask_irq`.
    unsafe { asm!("msr daifset, #2", options(nostack, preserves_flags)) }
}

/// Masks IRQs and returns the mask state from before, for `restore`.
/// Nesting works: an inner save sees IRQs already masked, and its restore
/// leaves them masked.
pub fn save_and_mask_irq() -> SavedDaif {
    let daif: u64;
    // SAFETY: as for `unmask_irq`.
    unsafe {
        asm!(
            "mrs {}, daif",
            "msr daifset, #2",
            out(reg) daif,
            options(nostack, preserves_flags),
        );
    }
    SavedDaif(daif)
}

/// Puts back the mask state that `save_and_mask_irq` returned.
pub fn restore(saved: SavedDaif) {
    // SAFETY: as for `unmask_irq`.
    unsafe { asm!("msr daif, {}", in(reg) saved.0, options(nostack, preserves_flags)) }
}

/// Whether IRQs are masked right now.
pub fn irqs_masked() -> bool {
    let daif: u64;
    // SAFETY: reading DAIF has no side effects.
    unsafe { asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) }
    daif & DAIF_I != 0
}

/// Sleeps until an interrupt is pending. WFI ("wait for interrupt") wakes
/// even if the interrupt is masked; with IRQs unmasked, the handler runs
/// before the next instruction.
pub fn wait_for_interrupt() {
    // SAFETY: WFI only pauses the core.
    unsafe { asm!("wfi", options(nostack, preserves_flags)) }
}
