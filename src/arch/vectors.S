// vectors.S: the exception vector table, and trap frame save and restore.
//
// This file is a Rust format string, like boot.S. The TF_ names in single
// braces are TrapFrame offsets passed from Rust (arch/trap.rs and
// arch/mod.rs), and any other brace must be doubled.
//
// When the CPU takes an exception to EL1, in hardware it:
//   - saves the return address in ELR_EL1 and PSTATE in SPSR_EL1,
//   - records why in ESR_EL1 and, for aborts, the faulting address in FAR_EL1,
//   - masks D, A, I and F in PSTATE, and switches to SP_EL1,
//   - jumps to VBAR_EL1 plus an offset chosen by the exception's kind and
//     where it came from.
//
// That makes 16 slots of 0x80 bytes (32 instructions) each:
//
//   taken from                          sync    IRQ     FIQ     SError
//   EL1 using SP_EL0 (EL1t)             0x000   0x080   0x100   0x180
//   EL1 using SP_EL1 (EL1h), the kernel 0x200   0x280   0x300   0x380
//   EL0 in AArch64                      0x400   0x480   0x500   0x580
//   EL0 in AArch32                      0x600   0x680   0x700   0x780
//
// Slot n is at n * 0x80. Every slot does the same thing: save a trap frame,
// call a Rust handler with (frame, n), then restore the frame (which the
// handler may have changed) and ERET. Slots 5 and 9 (IRQs from EL1h and EL0)
// call handle_irq; slot 8 (EL0 synchronous: SVC and user faults) calls
// handle_el0_sync; every other slot calls handle_exception.

    .section .text.vectors, "ax"

// SAVE_FRAME
//   Pushes a TrapFrame onto the current stack, SP_EL1. The layout is
//   x0..x30 at 8 * n, then SP_EL0, ELR_EL1 and SPSR_EL1 at the TF_ offsets.
//   Expects: nothing.  Clobbers: x0, x1 (after saving them).
//   Leaves: sp pointing at the frame.
.macro SAVE_FRAME
    sub     sp, sp, #{TF_SIZE}
    stp     x0, x1, [sp, #0]        // STP stores a pair: x0 at sp+0, x1 at sp+8
    stp     x2, x3, [sp, #16]
    stp     x4, x5, [sp, #32]
    stp     x6, x7, [sp, #48]
    stp     x8, x9, [sp, #64]
    stp     x10, x11, [sp, #80]
    stp     x12, x13, [sp, #96]
    stp     x14, x15, [sp, #112]
    stp     x16, x17, [sp, #128]
    stp     x18, x19, [sp, #144]
    stp     x20, x21, [sp, #160]
    stp     x22, x23, [sp, #176]
    stp     x24, x25, [sp, #192]
    stp     x26, x27, [sp, #208]
    stp     x28, x29, [sp, #224]
    str     x30, [sp, #240]
    // System registers can't be stored directly; go through x0 and x1,
    // which are already saved.
    mrs     x0, sp_el0
    str     x0, [sp, #{TF_SP_EL0}]
    mrs     x0, elr_el1
    mrs     x1, spsr_el1
    str     x0, [sp, #{TF_ELR}]
    str     x1, [sp, #{TF_SPSR}]
.endm

// RESTORE_FRAME
//   The mirror of SAVE_FRAME: reloads every register from the frame at sp
//   and pops it. ELR_EL1 and SPSR_EL1 come from the frame, so changes the
//   handler made there decide where ERET goes.
//   Expects: sp pointing at a TrapFrame.  Clobbers: everything (restored).
.macro RESTORE_FRAME
    ldr     x0, [sp, #{TF_ELR}]
    ldr     x1, [sp, #{TF_SPSR}]
    msr     elr_el1, x0
    msr     spsr_el1, x1
    ldr     x0, [sp, #{TF_SP_EL0}]
    msr     sp_el0, x0
    ldp     x0, x1, [sp, #0]
    ldp     x2, x3, [sp, #16]
    ldp     x4, x5, [sp, #32]
    ldp     x6, x7, [sp, #48]
    ldp     x8, x9, [sp, #64]
    ldp     x10, x11, [sp, #80]
    ldp     x12, x13, [sp, #96]
    ldp     x14, x15, [sp, #112]
    ldp     x16, x17, [sp, #128]
    ldp     x18, x19, [sp, #144]
    ldp     x20, x21, [sp, #160]
    ldp     x22, x23, [sp, #176]
    ldp     x24, x25, [sp, #192]
    ldp     x26, x27, [sp, #208]
    ldp     x28, x29, [sp, #224]
    ldr     x30, [sp, #240]
    add     sp, sp, #{TF_SIZE}
.endm

// VECTOR slot, handler
//   One table entry: 27 instructions, within the 32 a slot holds. `.org`
//   moves to slot * 0x80 from the start of the table. If the previous entry
//   overflowed past that point, assembly fails instead of silently shifting
//   every later vector. `handler` is the Rust function to call, with the
//   signature `extern "C" fn(&mut TrapFrame, slot: u64)`.
.macro VECTOR slot, handler=handle_exception
    .org    \slot * 0x80
    SAVE_FRAME
    mov     x0, sp                  // the handler's 1st argument: the frame
    mov     x1, #\slot              // 2nd: which slot, i.e. kind and origin
    bl      \handler
    b       exception_return
.endm

// The table. VBAR_EL1 ignores its low 11 bits, so the table must be 2 KB
// aligned. It starts at offset 0 of this section, so the .org offsets in
// VECTOR are offsets into the table.
    .balign 2048
    .global exception_vectors
exception_vectors:
    VECTOR 0
    VECTOR 1
    VECTOR 2
    VECTOR 3
    VECTOR 4
    VECTOR 5, handle_irq            // IRQ while the kernel runs: src/interrupts.rs
    VECTOR 6
    VECTOR 7
    VECTOR 8, handle_el0_sync       // EL0 sync (SVC or user fault): src/arch/trap.rs
    VECTOR 9, handle_irq            // IRQ while a user process runs: src/interrupts.rs
    VECTOR 10
    VECTOR 11
    VECTOR 12
    VECTOR 13
    VECTOR 14
    VECTOR 15
    .org    16 * 0x80               // end of the table; also guards slot 15

// exception_return
//   Pops the trap frame at sp and returns to where the exception came from:
//   ERET jumps to ELR_EL1 and restores PSTATE from SPSR_EL1.
//   Expects: sp pointing at a TrapFrame.  Returns: never (ERET).
exception_return:
    // Ensure IRQs are masked while restoring ELR_EL1, SPSR_EL1 and SP_EL0:
    // an interrupt arriving between MSR ELR_EL1 and ERET would clobber them.
    // ERET restores PSTATE.I from SPSR_EL1 atomically.
    msr     daifset, #2
    RESTORE_FRAME
    eret
