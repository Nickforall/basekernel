// start.S: EL0 entry point and SVC syscall stubs for the WASM runtime.
//
// The kernel enters `_start` via `enter_user` with:
//   x0     = byte length of the read-only `.wasm` binary at USER_WASM_BASE
//   SP_EL0 = USER_STACK_TOP (16-byte aligned, 32 KiB above an unmapped guard)
//   x1-x30 = 0

    .section .text.start, "ax"

// _start
//   Expects: x0 = wasm_len, sp = 16-byte aligned user stack top.
//   Returns: never (exits via SYS_EXIT).
    .global _start
    .type   _start, %function
_start:
    mov     x29, xzr                // terminate frame-pointer chain
    bl      wasmrt_main             // returns exit code in x0
    mov     x8, #1                  // SYS_EXIT
    svc     #0
    brk     #0x70                   // unreachable: SYS_EXIT never returns
    .size   _start, . - _start

    .section .text, "ax"

// raw_syscall4
//   Invokes a basekernel syscall via `svc #0`.
//   Expects: x0 = syscall number, x1 = arg0, x2 = arg1, x3 = arg2, x4 = arg3.
//   Clobbers: x0-x4, x8.
//   Returns: signed i64 result in x0.
    .global raw_syscall4
    .type   raw_syscall4, %function
raw_syscall4:
    mov     x8, x0
    mov     x0, x1
    mov     x1, x2
    mov     x2, x3
    mov     x3, x4
    svc     #0
    ret
    .size   raw_syscall4, . - raw_syscall4
