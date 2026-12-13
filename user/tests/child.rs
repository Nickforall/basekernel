#![no_std]
#![allow(dead_code)]

include!("../apps/sdk.rs");

const PARENT_SECRET_SLOT: u32 = 3;

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    print("child.wasm: running\n");
    let mut buf = [0u8; 32];
    // Parent intentionally withheld handle 3 (secret.txt): must return EBADF.
    let res = unsafe { read(PARENT_SECRET_SLOT, 0, buf.as_mut_ptr(), buf.len()) };
    if res != EBADF {
        return 1;
    }
    0
}
