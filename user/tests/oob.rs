#![no_std]
#![allow(dead_code)]

include!("../apps/sdk.rs");

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    // Deliberately read past the end of WASM linear memory: must trap with
    // TRAP_OOB (130) inside the EL0 interpreter.
    let pages = core::arch::wasm32::memory_size(0);
    let oob_ptr = (pages * 65_536 + 16) as *const u32;
    // SAFETY: deliberately out-of-bounds to test WASM memory bounds checking.
    let val = unsafe { oob_ptr.read_volatile() };
    val as i32
}
