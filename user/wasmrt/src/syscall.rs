//! EL0 syscall wrappers and shared constants for `wasmrt`.

pub const USER_WASM_BASE: usize = 0x0000_0000_0100_0000;
pub const USER_WASM_MEM_BASE: usize = 0x0000_0000_2000_0000;
pub const WASM_PAGE_SIZE: usize = 65_536;

// Must match src/syscall/mod.rs.
const SYS_WRITE: u64 = 0;
const SYS_EXIT: u64 = 1;
const SYS_YIELD: u64 = 2;
const SYS_GETPID: u64 = 3;
const SYS_SLEEP: u64 = 4;
const SYS_READ: u64 = 5;
const SYS_SPAWN: u64 = 6;
const SYS_WAIT: u64 = 7;
const SYS_MEM_GROW: u64 = 8;
const SYS_UPTIME: u64 = 9;
const SYS_READDIR: u64 = 10;
const SYS_OPEN: u64 = 11;
const SYS_CLOSE: u64 = 12;
const SYS_PWRITE: u64 = 13;
const SYS_CREATE: u64 = 14;
const SYS_MKDIR: u64 = 15;
const SYS_UNLINK: u64 = 16;
const SYS_TRUNCATE: u64 = 17;

// Distinct exit codes for WASM traps (128 + kind).
pub const TRAP_PARSE: i64 = 129;
pub const TRAP_OOB: i64 = 130;
pub const TRAP_DIV_ZERO: i64 = 131;
pub const TRAP_UNREACHABLE: i64 = 132;
pub const TRAP_CALL_INDIRECT: i64 = 133;
pub const TRAP_STACK_OVERFLOW: i64 = 134;
pub const TRAP_UNSUPPORTED: i64 = 135;
pub const TRAP_PANIC: i64 = 136;

unsafe extern "C" {
    fn raw_syscall4(num: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> i64;
}

pub fn write(handle: u64, ptr: usize, len: usize) -> i64 {
    // SAFETY: `svc #0` enters the kernel cleanly; the kernel validates `ptr`.
    unsafe { raw_syscall4(SYS_WRITE, handle, ptr as u64, len as u64, 0) }
}

pub fn exit(code: i64) -> ! {
    // SAFETY: SYS_EXIT terminates this EL0 process and never returns.
    unsafe { raw_syscall4(SYS_EXIT, code as u64, 0, 0, 0) };
    loop {}
}

pub fn yield_now() -> i64 {
    // SAFETY: SYS_YIELD has no pointer arguments.
    unsafe { raw_syscall4(SYS_YIELD, 0, 0, 0, 0) }
}

pub fn getpid() -> i64 {
    // SAFETY: SYS_GETPID has no pointer arguments.
    unsafe { raw_syscall4(SYS_GETPID, 0, 0, 0, 0) }
}

pub fn sleep(ticks: u64) -> i64 {
    // SAFETY: SYS_SLEEP has no pointer arguments.
    unsafe { raw_syscall4(SYS_SLEEP, ticks, 0, 0, 0) }
}

pub fn read(handle: u64, offset: usize, ptr: usize, len: usize) -> i64 {
    // SAFETY: `svc #0` validates `ptr..ptr+len` in EL1 before writing.
    unsafe { raw_syscall4(SYS_READ, handle, offset as u64, ptr as u64, len as u64) }
}

pub fn spawn(file_handle: u64, specs_ptr: usize, cap_count: usize) -> i64 {
    // SAFETY: `svc #0` validates `specs_ptr` in EL1.
    unsafe { raw_syscall4(SYS_SPAWN, file_handle, specs_ptr as u64, cap_count as u64, 0) }
}

pub fn wait(proc_handle: u64) -> i64 {
    // SAFETY: SYS_WAIT has no pointer arguments.
    unsafe { raw_syscall4(SYS_WAIT, proc_handle, 0, 0, 0) }
}

pub fn mem_grow(delta_pages: usize) -> i64 {
    // SAFETY: SYS_MEM_GROW maps new zeroed pages at USER_WASM_MEM_BASE.
    unsafe { raw_syscall4(SYS_MEM_GROW, delta_pages as u64, 0, 0, 0) }
}

pub fn uptime() -> i64 {
    // SAFETY: SYS_UPTIME has no pointer arguments.
    unsafe { raw_syscall4(SYS_UPTIME, 0, 0, 0, 0) }
}

pub fn readdir(dir_handle: u64, index: u64, ptr: usize, len: usize) -> i64 {
    // SAFETY: `svc #0` validates `ptr..ptr+len` in EL1 before writing.
    unsafe { raw_syscall4(SYS_READDIR, dir_handle, index, ptr as u64, len as u64) }
}

pub fn open(dir_handle: u64, name_ptr: usize, name_len: usize, rights: u64) -> i64 {
    // SAFETY: `svc #0` validates `name_ptr..name_ptr+name_len` in EL1.
    unsafe { raw_syscall4(SYS_OPEN, dir_handle, name_ptr as u64, name_len as u64, rights) }
}

pub fn close(handle: u64) -> i64 {
    // SAFETY: SYS_CLOSE has no pointer arguments.
    unsafe { raw_syscall4(SYS_CLOSE, handle, 0, 0, 0) }
}

pub fn pwrite(handle: u64, offset: usize, ptr: usize, len: usize) -> i64 {
    // SAFETY: `svc #0` validates `ptr..ptr+len` in EL1 before reading.
    unsafe { raw_syscall4(SYS_PWRITE, handle, offset as u64, ptr as u64, len as u64) }
}

pub fn create(dir_handle: u64, name_ptr: usize, name_len: usize, rights: u64) -> i64 {
    // SAFETY: `svc #0` validates `name_ptr..name_ptr+name_len` in EL1.
    unsafe { raw_syscall4(SYS_CREATE, dir_handle, name_ptr as u64, name_len as u64, rights) }
}

pub fn mkdir(dir_handle: u64, name_ptr: usize, name_len: usize) -> i64 {
    // SAFETY: `svc #0` validates `name_ptr..name_ptr+name_len` in EL1.
    unsafe { raw_syscall4(SYS_MKDIR, dir_handle, name_ptr as u64, name_len as u64, 0) }
}

pub fn unlink(dir_handle: u64, name_ptr: usize, name_len: usize) -> i64 {
    // SAFETY: `svc #0` validates `name_ptr..name_ptr+name_len` in EL1.
    unsafe { raw_syscall4(SYS_UNLINK, dir_handle, name_ptr as u64, name_len as u64, 0) }
}

pub fn truncate(handle: u64, new_size: u64) -> i64 {
    // SAFETY: SYS_TRUNCATE has no pointer arguments.
    unsafe { raw_syscall4(SYS_TRUNCATE, handle, new_size, 0, 0) }
}
