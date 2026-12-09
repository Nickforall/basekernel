// user.S: entering EL0 (userspace) for the first time.
//
// A Rust format string, like boot.S: names in single braces are constants
// passed from arch/mod.rs, and any other brace must be doubled.

    .section .text.user_entry, "ax"

// enter_user
//   Drops from EL1 to EL0 for a user process's first entry.
//   Expects: x0 = entry PC (user virtual address),
//            x1 = initial SP_EL0 (user stack top, 16-byte aligned),
//            x2 = initial x0 value passed to the user process,
//            x3 = top of this thread's kernel stack (SP_EL1, 16-byte aligned).
//            TTBR0_EL1 must already hold the process's translation tables.
//   Clobbers: every general-purpose register (x1-x30 are zeroed so no kernel
//             pointers or stack contents can leak into EL0).
//   Returns: never (ERET enters EL0; future traps enter through vectors.S on
//            the clean kernel stack at x3).
    .global enter_user
    .type   enter_user, %function
enter_user:
    // Mask IRQs while programming ELR_EL1, SPSR_EL1 and SP_EL0 so an interrupt
    // cannot arrive mid-setup and clobber them. ERET atomically unmasks IRQs
    // when it copies SPSR_EL1 (EL0t, DAIF=0) into PSTATE.
    msr     daifset, #2
    mov     sp, x3                  // reset SP_EL1 to the clean stack top
    msr     elr_el1, x0             // user entry point
    msr     sp_el0, x1              // user stack pointer
    mov     x4, #{SPSR_EL0T}        // EL0t, AArch64, interrupts unmasked
    msr     spsr_el1, x4

    // Pass only the explicit initial argument in x0; clear every other
    // register so zero kernel state is visible to EL0.
    mov     x0, x2
    mov     x1, xzr
    mov     x2, xzr
    mov     x3, xzr
    mov     x4, xzr
    mov     x5, xzr
    mov     x6, xzr
    mov     x7, xzr
    mov     x8, xzr
    mov     x9, xzr
    mov     x10, xzr
    mov     x11, xzr
    mov     x12, xzr
    mov     x13, xzr
    mov     x14, xzr
    mov     x15, xzr
    mov     x16, xzr
    mov     x17, xzr
    mov     x18, xzr
    mov     x19, xzr
    mov     x20, xzr
    mov     x21, xzr
    mov     x22, xzr
    mov     x23, xzr
    mov     x24, xzr
    mov     x25, xzr
    mov     x26, xzr
    mov     x27, xzr
    mov     x28, xzr
    mov     x29, xzr
    mov     x30, xzr

    // ERET is context-synchronizing: all MSR writes above take effect before
    // the first EL0 instruction is fetched through TTBR0_EL1.
    eret
    .size   enter_user, . - enter_user
