// switch.S: switching between kernel threads.
//
// A Rust format string, like boot.S: the CTX_ names in single braces are
// offsets into sched::thread::Context, passed from arch/mod.rs, and any other
// brace must be doubled.

    .section .text.switch, "ax"

// context_switch
//   Saves the running thread's callee-saved registers and stack pointer in
//   *old, loads another thread's from *new, and returns into that thread.
//   Expects: x0 = old: *mut Context, x1 = new: *const Context, IRQs masked.
//   Clobbers: x9 and, per the procedure call standard, x0-x18.
//   Returns: in the new thread, to the x30 saved in *new. The old thread
//   returns from this call later, when something switches back to it.
//
//   Only x19-x30 and sp need saving. The caller of any function already
//   assumes x0-x18 are lost (the procedure call standard makes them
//   caller-saved), so the compiler kept nothing it needs in them. A thread
//   that was interrupted, rather than calling in here itself, has all its
//   registers in the trap frame on its own stack (vectors.S), and gets them
//   back on its way out of the handler.
    .global context_switch
    .type   context_switch, %function
context_switch:
    stp     x19, x20, [x0, #({CTX_X19} + 0)]
    stp     x21, x22, [x0, #({CTX_X19} + 16)]
    stp     x23, x24, [x0, #({CTX_X19} + 32)]
    stp     x25, x26, [x0, #({CTX_X19} + 48)]
    stp     x27, x28, [x0, #({CTX_X19} + 64)]
    stp     x29, x30, [x0, #{CTX_FP}]       // frame pointer, and where to resume
    mov     x9, sp                          // SP can't be stored directly
    str     x9, [x0, #{CTX_SP}]

    ldp     x19, x20, [x1, #({CTX_X19} + 0)]
    ldp     x21, x22, [x1, #({CTX_X19} + 16)]
    ldp     x23, x24, [x1, #({CTX_X19} + 32)]
    ldp     x25, x26, [x1, #({CTX_X19} + 48)]
    ldp     x27, x28, [x1, #({CTX_X19} + 64)]
    ldp     x29, x30, [x1, #{CTX_FP}]
    ldr     x9, [x1, #{CTX_SP}]
    mov     sp, x9

    // CLREX clears this core's exclusive monitor. If the old thread had done
    // an LDXR (the first half of an atomic read-modify-write), the new thread
    // must not be able to complete a STXR against that reservation.
    clrex
    ret                                     // to the new thread's x30
    .size   context_switch, . - context_switch

// thread_trampoline
//   Where a new thread starts: context_switch "returns" here the first time,
//   because sched::spawn put this address in the new context's x30.
//   Expects: x19 = the argument for thread_start (set up by spawn),
//            sp = the top of the thread's own stack, x29 = 0, IRQs masked.
//   Returns: never; thread_start ends the thread.
//
//   x29 = 0 ends the chain of frame records, so a debugger's backtrace stops
//   here instead of wandering into the stack's previous contents.
    .global thread_trampoline
    .type   thread_trampoline, %function
thread_trampoline:
    mov     x0, x19
    bl      thread_start
    brk     #0x5c                           // thread_start never returns
    .size   thread_trampoline, . - thread_trampoline
