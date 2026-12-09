// programs.S: pure-assembly EL0 test programs for M6.
//
// Assembled into .rodata.user_progs (read-only, non-executable in the kernel).
// The kernel copies each program's bytes between its `_start` and `_end`
// symbols into freshly allocated zeroed frames mapped at USER_CODE_BASE as
// USER_TEXT (r-x, PXN=1, nG=1). Each program is self-contained and uses only
// PC-relative addressing and fixed user virtual addresses.
//
// This file is a Rust format string (via global_asm! in src/user/mod.rs):
// constants in single braces come from Rust, and literal braces are doubled.

    .section .rodata.user_progs, "a"
    .balign 4

// -----------------------------------------------------------------------------
// user_worker
//   Tests clean EL0 entry, capability-gated write, getpid, yield, sleep,
//   register preservation across SVC/context switches, zeroed data frames,
//   and per-process address space isolation (two workers write distinct values
//   to the same virtual address USER_DATA_BASE).
//   Expects: x0 = ASCII worker label (e.g. 'A' or 'B'), x1-x30 = 0.
//   Exits:   0 on success; 10..17 on specific failure checks.
// -----------------------------------------------------------------------------
    .global user_worker_start
    .global user_worker_end
user_worker_start:
    // 1. Verify enter_user zeroed x1..x30 (no kernel register leak).
    orr     x9, x9, x1
    orr     x9, x9, x2
    orr     x9, x9, x3
    orr     x9, x9, x4
    orr     x9, x9, x5
    orr     x9, x9, x6
    orr     x9, x9, x7
    orr     x9, x9, x8
    orr     x9, x9, x10
    orr     x9, x9, x11
    orr     x9, x9, x12
    orr     x9, x9, x13
    orr     x9, x9, x14
    orr     x9, x9, x15
    orr     x9, x9, x16
    orr     x9, x9, x17
    orr     x9, x9, x18
    orr     x9, x9, x19
    orr     x9, x9, x20
    orr     x9, x9, x21
    orr     x9, x9, x22
    orr     x9, x9, x23
    orr     x9, x9, x24
    orr     x9, x9, x25
    orr     x9, x9, x26
    orr     x9, x9, x27
    orr     x9, x9, x28
    orr     x9, x9, x29
    orr     x9, x9, x30
    cbnz    x9, .Lworker_fail_leak

    mov     x19, x0                 // x19 = worker ASCII char ('A' or 'B')

    // 2. Query PID via SYS_GETPID and verify pid != 0.
    mov     x8, #{SYS_GETPID}
    svc     #0
    cbz     x0, .Lworker_fail_pid
    mov     x20, x0                 // x20 = our PID

    // 3. Verify the entire 4 KB data page at USER_DATA_BASE starts zeroed.
    mov     x1, #{USER_DATA_BASE}
    add     x2, x1, #4096
1:  ldr     x3, [x1], #8
    cbnz    x3, .Lworker_fail_dirty
    cmp     x1, x2
    b.lo    1b

    // 4. Write a process-unique signature to USER_DATA_BASE. Another worker
    //    runs concurrently and writes a different signature to this same VA.
    mov     x1, #{USER_DATA_BASE}
    lsl     x21, x19, #32
    orr     x21, x21, x20           // x21 = (char << 32) | pid
    str     x21, [x1]

    // 5. Load known sentinel patterns into x22..x28 to verify preservation
    //    across every SVC (write, yield, sleep) and context switch.
    lsl     x10, x19, #48
    add     x22, x10, #22
    add     x23, x10, #23
    add     x24, x10, #24
    add     x25, x10, #25
    add     x26, x10, #26
    add     x27, x10, #27
    add     x28, x10, #28

    // Reserve 16 bytes on SP_EL0 for the 15-byte line "user X: step N\n".
    sub     sp, sp, #16
    mov     x29, #0                 // step = 0..3

.Lworker_loop:
    // Build "user X: step N\n" on the user stack.
    adr     x1, .Lworker_tmpl
    ldp     x2, x3, [x1]
    stp     x2, x3, [sp]
    strb    w19, [sp, #5]           // replace 'X' with worker label
    add     w4, w29, #'0'
    strb    w4, [sp, #13]           // replace 'N' with step digit

    // SYS_WRITE(CAP_CONSOLE_OUT, sp, 15)
    mov     x0, #{CAP_CONSOLE_OUT}
    mov     x1, sp
    mov     x2, #15
    mov     x8, #{SYS_WRITE}
    svc     #0
    cmp     x0, #15
    b.ne    .Lworker_fail_write

    // SYS_YIELD()
    mov     x8, #{SYS_YIELD}
    svc     #0
    cbnz    x0, .Lworker_fail_yield

    // SYS_SLEEP(1)
    mov     x0, #1
    mov     x8, #{SYS_SLEEP}
    svc     #0
    cbnz    x0, .Lworker_fail_sleep

    // Check USER_DATA_BASE still holds our own signature (address-space isolation).
    mov     x1, #{USER_DATA_BASE}
    ldr     x2, [x1]
    cmp     x2, x21
    b.ne    .Lworker_fail_iso

    // Check x22..x28 survived every SVC and switch intact.
    lsl     x10, x19, #48
    add     x11, x10, #22
    cmp     x22, x11
    b.ne    .Lworker_fail_regs
    add     x11, x10, #23
    cmp     x23, x11
    b.ne    .Lworker_fail_regs
    add     x11, x10, #24
    cmp     x24, x11
    b.ne    .Lworker_fail_regs
    add     x11, x10, #25
    cmp     x25, x11
    b.ne    .Lworker_fail_regs
    add     x11, x10, #26
    cmp     x26, x11
    b.ne    .Lworker_fail_regs
    add     x11, x10, #27
    cmp     x27, x11
    b.ne    .Lworker_fail_regs
    add     x11, x10, #28
    cmp     x28, x11
    b.ne    .Lworker_fail_regs

    add     x29, x29, #1
    cmp     x29, #3
    b.lo    .Lworker_loop

    add     sp, sp, #16
    mov     x0, #0
    mov     x8, #{SYS_EXIT}
    svc     #0
    brk     #1

.Lworker_fail_leak:
    mov     x0, #10
    b       .Lworker_exit
.Lworker_fail_pid:
    mov     x0, #11
    b       .Lworker_exit
.Lworker_fail_dirty:
    mov     x0, #12
    b       .Lworker_exit
.Lworker_fail_write:
    mov     x0, #13
    b       .Lworker_exit
.Lworker_fail_yield:
    mov     x0, #14
    b       .Lworker_exit
.Lworker_fail_sleep:
    mov     x0, #15
    b       .Lworker_exit
.Lworker_fail_iso:
    mov     x0, #16
    b       .Lworker_exit
.Lworker_fail_regs:
    mov     x0, #17
.Lworker_exit:
    mov     x8, #{SYS_EXIT}
    svc     #0
    brk     #1

    .balign 8
.Lworker_tmpl:
    .ascii  "user X: step N\n\0"
user_worker_end:

// -----------------------------------------------------------------------------
// user_preempt
//   Busy-loops in EL0 without yielding or sleeping so only timer IRQs from EL0
//   (vector slot 9) can preempt it. Checks that x19..x28 survive EL0 preemption.
//   Expects: x0 = iteration count (passed by selftest).
//   Exits:   0 if registers stayed intact; 20 otherwise.
// -----------------------------------------------------------------------------
    .balign 4
    .global user_preempt_start
    .global user_preempt_end
user_preempt_start:
    mov     x19, #0xa19
    mov     x20, #0xa20
    mov     x21, #0xa21
    mov     x22, #0xa22
    mov     x23, #0xa23
    mov     x24, #0xa24
    mov     x25, #0xa25
    mov     x26, #0xa26
    mov     x27, #0xa27
    mov     x28, #0xa28

1:  subs    x0, x0, #1
    b.ne    1b

    cmp     x19, #0xa19
    b.ne    2f
    cmp     x20, #0xa20
    b.ne    2f
    cmp     x21, #0xa21
    b.ne    2f
    cmp     x22, #0xa22
    b.ne    2f
    cmp     x23, #0xa23
    b.ne    2f
    cmp     x24, #0xa24
    b.ne    2f
    cmp     x25, #0xa25
    b.ne    2f
    cmp     x26, #0xa26
    b.ne    2f
    cmp     x27, #0xa27
    b.ne    2f
    cmp     x28, #0xa28
    b.ne    2f

    mov     x0, #0
    mov     x8, #{SYS_EXIT}
    svc     #0
2:  mov     x0, #20
    mov     x8, #{SYS_EXIT}
    svc     #0
    brk     #2
user_preempt_end:

// -----------------------------------------------------------------------------
// user_touch_kernel
//   Adversarial: attempts to read kernel RAM in the upper half (TTBR1_EL1).
//   Must trigger an EL0 data abort (permission fault, level 3) and be killed.
// -----------------------------------------------------------------------------
    .balign 4
    .global user_touch_kernel_start
    .global user_touch_kernel_end
user_touch_kernel_start:
    mov     x0, #{KERNEL_VIRT_OFFSET}
    mov     x1, #{RAM_BASE}
    add     x0, x0, x1
    ldr     x2, [x0]                // must fault: AP[1]=0 on kernel pages
    mov     x0, #99
    mov     x8, #{SYS_EXIT}
    svc     #0
user_touch_kernel_end:

// -----------------------------------------------------------------------------
// user_write_code
//   Adversarial (W^X): attempts to overwrite its own code at USER_CODE_BASE.
//   Must trigger an EL0 data abort (write permission fault, level 3).
// -----------------------------------------------------------------------------
    .balign 4
    .global user_write_code_start
    .global user_write_code_end
user_write_code_start:
    mov     x0, #{USER_CODE_BASE}
    str     wzr, [x0]               // must fault: USER_TEXT has DESC_AP_RO
    mov     x0, #99
    mov     x8, #{SYS_EXIT}
    svc     #0
user_write_code_end:

// -----------------------------------------------------------------------------
// user_exec_stack
//   Adversarial (W^X): writes a RET instruction onto SP_EL0 and branches to it.
//   Must trigger an EL0 instruction abort (permission fault, level 3, UXN=1).
// -----------------------------------------------------------------------------
    .balign 4
    .global user_exec_stack_start
    .global user_exec_stack_end
user_exec_stack_start:
    sub     sp, sp, #16
    movz    w0, #0x03c0             // 0xd65f_03c0 = RET
    movk    w0, #0xd65f, lsl #16
    str     w0, [sp]
    mov     x1, sp
    blr     x1                      // must fault: stack has DESC_UXN
    mov     x0, #99
    mov     x8, #{SYS_EXIT}
    svc     #0
user_exec_stack_end:

// -----------------------------------------------------------------------------
// user_stack_overflow
//   Adversarial (guard page): stores into the unmapped guard page directly
//   below the user stack. Must trigger an EL0 data abort (translation fault).
// -----------------------------------------------------------------------------
    .balign 4
    .global user_stack_overflow_start
    .global user_stack_overflow_end
user_stack_overflow_start:
    movz    x0, #({USER_STACK_GUARD_ADDR} & 0xffff)
    movk    x0, #({USER_STACK_GUARD_ADDR} >> 16), lsl #16
    str     xzr, [x0]               // must fault: guard page is unmapped
    mov     x0, #99
    mov     x8, #{SYS_EXIT}
    svc     #0
user_stack_overflow_end:

// -----------------------------------------------------------------------------
// user_priv_insn
//   Adversarial (privilege boundary): tries to read SCTLR_EL1 from EL0.
//   Must trap to EL1 and be killed.
// -----------------------------------------------------------------------------
    .balign 4
    .global user_priv_insn_start
    .global user_priv_insn_end
user_priv_insn_start:
    mrs     x0, sctlr_el1           // must trap: EL1-only system register
    mov     x0, #99
    mov     x8, #{SYS_EXIT}
    svc     #0
user_priv_insn_end:

// -----------------------------------------------------------------------------
// user_bad_syscalls
//   Adversarial (confused deputy, pointer checks, handle checks):
//     1. write(1, KERNEL_RAM, 16)         -> EFAULT
//     2. write(1, 0, 16)                  -> EFAULT
//     3. write(1, 0xffff_ffff_ffff_fff0, 32) -> EFAULT (overflow)
//     4. write(1, USER_STACK_TOP - 4, 16) -> EFAULT (crosses into unmapped)
//     5. write(99, valid_buf, 4)          -> EBADF  (ungranted handle)
//     6. syscall #999                     -> ENOSYS (unknown syscall)
//   Exits 0 iff every check returns its exact expected error code.
// -----------------------------------------------------------------------------
    .balign 4
    .global user_bad_syscalls_start
    .global user_bad_syscalls_end
user_bad_syscalls_start:
    sub     sp, sp, #16
    movz    w0, #0x6162             // "ba"
    str     w0, [sp]

    // 1. Kernel address passed to write -> EFAULT
    mov     x0, #{CAP_CONSOLE_OUT}
    mov     x1, #{KERNEL_VIRT_OFFSET}
    mov     x2, #{RAM_BASE}
    add     x1, x1, x2
    mov     x2, #16
    mov     x8, #{SYS_WRITE}
    svc     #0
    mov     x9, #{ERR_EFAULT}
    cmp     x0, x9
    b.ne    1f

    // 2. Null pointer passed to write -> EFAULT
    mov     x0, #{CAP_CONSOLE_OUT}
    mov     x1, #0
    mov     x2, #16
    mov     x8, #{SYS_WRITE}
    svc     #0
    mov     x9, #{ERR_EFAULT}
    cmp     x0, x9
    b.ne    2f

    // 3. Wrapping address + len overflow -> EFAULT
    mov     x0, #{CAP_CONSOLE_OUT}
    mov     x1, #-16
    mov     x2, #32
    mov     x8, #{SYS_WRITE}
    svc     #0
    mov     x9, #{ERR_EFAULT}
    cmp     x0, x9
    b.ne    3f

    // 4. Partially mapped buffer (last 4 bytes of stack + 12 unmapped) -> EFAULT
    mov     x0, #{CAP_CONSOLE_OUT}
    mov     x1, #{USER_STACK_TOP}
    sub     x1, x1, #4
    mov     x2, #16
    mov     x8, #{SYS_WRITE}
    svc     #0
    mov     x9, #{ERR_EFAULT}
    cmp     x0, x9
    b.ne    4f

    // 5. Ungranted capability handle 99 -> EBADF
    mov     x0, #99
    mov     x1, sp
    mov     x2, #4
    mov     x8, #{SYS_WRITE}
    svc     #0
    mov     x9, #{ERR_EBADF}
    cmp     x0, x9
    b.ne    5f

    // 6. Unknown syscall 999 -> ENOSYS
    mov     x8, #999
    svc     #0
    mov     x9, #{ERR_ENOSYS}
    cmp     x0, x9
    b.ne    6f

    // 7. Upper-half address aliasing USER_CODE_BASE in bits [47:0] -> EFAULT.
    //    Catches any page-table walk that forgets to reject bits [63:48] != 0.
    mov     x0, #{CAP_CONSOLE_OUT}
    mov     x1, #{KERNEL_VIRT_OFFSET}
    mov     x2, #{USER_CODE_BASE}
    add     x1, x1, x2
    mov     x2, #4
    mov     x8, #{SYS_WRITE}
    svc     #0
    mov     x9, #{ERR_EFAULT}
    cmp     x0, x9
    b.ne    7f

    add     sp, sp, #16
    mov     x0, #0
    mov     x8, #{SYS_EXIT}
    svc     #0

1:  mov     x0, #1
    b       8f
2:  mov     x0, #2
    b       8f
3:  mov     x0, #3
    b       8f
4:  mov     x0, #4
    b       8f
5:  mov     x0, #5
    b       8f
6:  mov     x0, #6
    b       8f
7:  mov     x0, #7
8:  mov     x8, #{SYS_EXIT}
    svc     #0
    brk     #3
user_bad_syscalls_end:

// -----------------------------------------------------------------------------
// user_cap_denied
//   Attempts SYS_WRITE on CAP_CONSOLE_OUT. Expects x0 = expected negative
//   errno (EBADF when spawned with no caps, EPERM when spawned with READ-only
//   console cap). Exits 0 iff SYS_WRITE returned that exact errno.
// -----------------------------------------------------------------------------
    .balign 4
    .global user_cap_denied_start
    .global user_cap_denied_end
user_cap_denied_start:
    mov     x19, x0                 // expected errno
    sub     sp, sp, #16
    mov     w0, #0x41               // "A"
    str     w0, [sp]
    mov     x0, #{CAP_CONSOLE_OUT}
    mov     x1, sp
    mov     x2, #1
    mov     x8, #{SYS_WRITE}
    svc     #0
    add     sp, sp, #16
    cmp     x0, x19
    b.ne    1f
    mov     x0, #0
    mov     x8, #{SYS_EXIT}
    svc     #0
1:  mov     x0, #1
    mov     x8, #{SYS_EXIT}
    svc     #0
    brk     #4
user_cap_denied_end:
