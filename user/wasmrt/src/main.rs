//! `wasmrt`: the single immutable EL0 WebAssembly interpreter for basekernel.
//!
//! Runs completely in EL0 with zero external crates and zero dynamic heap.
//! Receives the `.wasm` binary mapped read-only at `USER_WASM_BASE` with its
//! byte length in `x0`, parses and executes `_start`, and exits via `SYS_EXIT`.

#![no_std]
#![no_main]

mod exec;
mod parser;
mod syscall;

use core::arch::global_asm;
use core::cell::UnsafeCell;
use core::panic::PanicInfo;
use exec::Vm;
use parser::Module;
use syscall::{TRAP_PANIC, TRAP_PARSE, USER_WASM_BASE};

global_asm!(include_str!("start.S"));

struct SyncCell<T>(UnsafeCell<T>);
// SAFETY: each EL0 WASM process is single-threaded.
unsafe impl<T> Sync for SyncCell<T> {}

/// Static `.bss` storage for the parsed module and VM state so they never sit
/// on the 32 KiB EL0 stack.
static MODULE: SyncCell<Module> = SyncCell(UnsafeCell::new(Module::empty()));
static VM: SyncCell<Vm> = SyncCell(UnsafeCell::new(Vm::empty()));

#[unsafe(no_mangle)]
pub extern "C" fn wasmrt_main(wasm_len: usize) -> i64 {
    if wasm_len == 0 || wasm_len > (1 << 20) {
        return TRAP_PARSE;
    }
    // SAFETY: the kernel mapped `wasm_len` read-only bytes at USER_WASM_BASE
    // before entering `_start`.
    let wasm = unsafe { core::slice::from_raw_parts(USER_WASM_BASE as *const u8, wasm_len) };

    // SAFETY: `wasmrt_main` runs once on the process's single thread.
    let module = unsafe { &mut *MODULE.0.get() };
    // SAFETY: as above.
    let vm = unsafe { &mut *VM.0.get() };

    if let Err(code) = module.parse(wasm) {
        return code;
    }
    if let Err(code) = vm.instantiate(module, wasm) {
        return code;
    }
    let Some(entry) = module.find_export_func(wasm, b"_start") else {
        return TRAP_PARSE;
    };
    match vm.call_export(module, wasm, entry) {
        Ok(code) => code,
        Err(trap) => trap,
    }
}

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    syscall::exit(TRAP_PANIC)
}
