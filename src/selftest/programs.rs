//! The M6 test programs: pure-assembly EL0 programs in `programs.S`,
//! assembled into read-only kernel data and copied into each process's own
//! executable pages by `process::spawn`. Since M7 real userland is `.wasm`;
//! these stay because they test the EL0 boundary below the WASM runtime
//! (register clearing, faults, raw syscall arguments).

use crate::mm::PAGE_SIZE;
use crate::platform::{
    KERNEL_VIRT_OFFSET, RAM_BASE, USER_CODE_BASE, USER_DATA_BASE, USER_STACK_PAGES, USER_STACK_TOP,
};
use crate::process::CAP_CONSOLE_OUT;
use crate::syscall::{
    EBADF, EFAULT, ENOSYS, SYS_EXIT, SYS_GETPID, SYS_SLEEP, SYS_WRITE, SYS_YIELD,
};
use core::arch::global_asm;

/// An address inside the unmapped guard page directly below the user stack.
const USER_STACK_GUARD_ADDR: usize = USER_STACK_TOP - USER_STACK_PAGES * PAGE_SIZE - 8;

global_asm!(
    include_str!("programs.S"),
    SYS_WRITE = const SYS_WRITE,
    SYS_EXIT = const SYS_EXIT,
    SYS_YIELD = const SYS_YIELD,
    SYS_GETPID = const SYS_GETPID,
    SYS_SLEEP = const SYS_SLEEP,
    CAP_CONSOLE_OUT = const CAP_CONSOLE_OUT,
    USER_CODE_BASE = const USER_CODE_BASE,
    USER_DATA_BASE = const USER_DATA_BASE,
    USER_STACK_TOP = const USER_STACK_TOP,
    USER_STACK_GUARD_ADDR = const USER_STACK_GUARD_ADDR,
    KERNEL_VIRT_OFFSET = const KERNEL_VIRT_OFFSET,
    RAM_BASE = const RAM_BASE,
    ERR_EFAULT = const EFAULT,
    ERR_EBADF = const EBADF,
    ERR_ENOSYS = const ENOSYS,
);

/// Exposes a program delimited by `*_start` and `*_end` symbols in programs.S
/// as a byte slice `&'static [u8]`.
macro_rules! asm_program {
    ($fn_name:ident, $start:ident, $end:ident) => {
        pub fn $fn_name() -> &'static [u8] {
            unsafe extern "C" {
                static $start: u8;
                static $end: u8;
            }
            let start = &raw const $start as usize;
            let end = &raw const $end as usize;
            let len = end - start;
            // SAFETY: `$start`..`$end` is a contiguous read-only byte range
            // assembled into `.rodata.user_progs` for the lifetime of the kernel.
            unsafe { core::slice::from_raw_parts(start as *const u8, len) }
        }
    };
}

asm_program!(worker, user_worker_start, user_worker_end);
asm_program!(preempt, user_preempt_start, user_preempt_end);
asm_program!(touch_kernel, user_touch_kernel_start, user_touch_kernel_end);
asm_program!(write_code, user_write_code_start, user_write_code_end);
asm_program!(exec_stack, user_exec_stack_start, user_exec_stack_end);
asm_program!(
    stack_overflow,
    user_stack_overflow_start,
    user_stack_overflow_end
);
asm_program!(priv_insn, user_priv_insn_start, user_priv_insn_end);
asm_program!(bad_syscalls, user_bad_syscalls_start, user_bad_syscalls_end);
asm_program!(cap_denied, user_cap_denied_start, user_cap_denied_end);
