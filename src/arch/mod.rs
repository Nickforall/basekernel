//! AArch64-specific code: boot, exceptions, the MMU switch, thread
//! switching, interrupt masking, system registers, semihosting.

pub mod daif;
pub mod semihosting;
pub mod sysreg;
pub mod trap;

use crate::mm::paging;
use crate::platform::{KERNEL_VIRT_OFFSET, RAM_BASE};
use crate::sched::thread::Context;
use core::arch::{asm, global_asm};
use core::mem::{offset_of, size_of};
use sysreg::*;
use trap::TrapFrame;

// Each `NAME = const ...` below fills in `{NAME}` in the .S file, so those
// files must write any literal brace as `{{` or `}}`, comments included.

// boot.S's level 1 table maps 0 to 1 GB as devices with entry 0 and RAM
// with entry 1, as one 1 GB block each.
const _: () = assert!(RAM_BASE == 1 << 30, "boot.S assumes RAM starts at 1 GB");

// The boot code, MMU enable and boot translation tables.
global_asm!(
    include_str!("boot.S"),
    HCR_EL2_BOOT = const HCR_EL2_RW,
    CNTHCTL_EL2_BOOT = const CNTHCTL_EL2_EL1PCTEN | CNTHCTL_EL2_EL1PCEN,
    SPSR_EL2_BOOT = const SPSR_D | SPSR_A | SPSR_I | SPSR_F | SPSR_M_EL1H,
    SCTLR_EL1_BOOT = const SCTLR_EL1_BOOT,
    SCTLR_EL1_MMU_ON = const SCTLR_EL1_MMU_ON,
    MAIR_EL1_VALUE = const paging::MAIR_EL1_VALUE,
    TCR_EL1_BOOT = const TCR_EL1_BOOT,
    TCR_EL1_IPS_SHIFT = const TCR_EL1_IPS_SHIFT,
    KERNEL_VIRT_OFFSET = const KERNEL_VIRT_OFFSET,
    BOOT_TABLE = const paging::DESC_TABLE,
    BOOT_L1_DEVICES = const paging::BOOT_DEVICE_BLOCK,
    BOOT_L1_RAM = const RAM_BASE as u64 | paging::BOOT_RAM_BLOCK,
);

// Switching from the boot tables to the kernel's.
global_asm!(
    include_str!("mmu.S"),
    KERNEL_VIRT_OFFSET = const KERNEL_VIRT_OFFSET,
);

// Thread switching. The saved-register layout comes from Context.
global_asm!(
    include_str!("switch.S"),
    CTX_X19 = const offset_of!(Context, x19_x28),
    CTX_FP = const offset_of!(Context, fp),
    CTX_SP = const offset_of!(Context, sp),
);

// The exception vector table. The trap frame layout comes from TrapFrame.
global_asm!(
    include_str!("vectors.S"),
    TF_SIZE = const size_of::<TrapFrame>(),
    TF_SP_EL0 = const offset_of!(TrapFrame, sp_el0),
    TF_ELR = const offset_of!(TrapFrame, elr),
    TF_SPSR = const offset_of!(TrapFrame, spsr),
);

// Entering EL0 for a new user process.
global_asm!(
    include_str!("user.S"),
    SPSR_EL0T = const SPSR_M_EL0T,
);

unsafe extern "C" {
    /// Drops from EL1 to EL0 at `entry_pc` with stack `user_sp`, initial
    /// register `x0 = arg0`, and resets `SP_EL1` to `kernel_stack_top`.
    /// Defined in arch/user.S.
    ///
    /// # Safety
    /// `TTBR0_EL1` must already point to the process's valid translation
    /// tables, `user_sp` and `kernel_stack_top` must be 16-byte aligned, and
    /// nothing on the current kernel stack may still need to be dropped (this
    /// function resets `SP_EL1` and never returns).
    pub fn enter_user(entry_pc: u64, user_sp: u64, arg0: u64, kernel_stack_top: u64) -> !;
}

/// The address this code runs at, and the stack pointer: shows which half
/// of the address space the kernel is in.
#[inline(always)]
pub fn pc_and_sp() -> (usize, usize) {
    let (pc, sp): (usize, usize);
    // SAFETY: ADR (the address of this instruction) and a copy of SP touch
    // no memory.
    unsafe {
        asm!(
            "adr {pc}, .",
            "mov {sp}, sp",
            pc = out(reg) pc,
            sp = out(reg) sp,
            options(nomem, nostack, preserves_flags),
        );
    }
    (pc, sp)
}
