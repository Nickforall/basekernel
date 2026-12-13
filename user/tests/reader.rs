#![no_std]
#![allow(dead_code)]

include!("../apps/sdk.rs");

const CAP_FILE: u32 = 2;

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    let mut buf = [0u8; 128];
    // 1. Reading an ungranted handle must fail with EBADF.
    let bad = unsafe { read(5, 0, buf.as_mut_ptr(), buf.len()) };
    if bad != EBADF {
        return 1;
    }

    // 2. Reading the granted file capability must succeed.
    let n = unsafe { read(CAP_FILE, 0, buf.as_mut_ptr(), buf.len()) };
    if n <= 0 {
        return 2;
    }
    // SAFETY: `buf[..n]` was filled by the kernel.
    let written = unsafe { write(CAP_CONSOLE_OUT, buf.as_ptr(), n as usize) };
    if written != n {
        return 3;
    }
    0
}
