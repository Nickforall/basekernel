#![no_std]
#![allow(dead_code)]

include!("../apps/sdk.rs");

/// How long a hog keeps its thread. `test=proc_exhaust` needs every hog
/// still alive when `storm.wasm` reaches the thread limit.
const HOLD_TICKS: u32 = 150;

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    unsafe { sleep(HOLD_TICKS) };
    0
}
