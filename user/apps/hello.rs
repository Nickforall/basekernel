#![no_std]
#![allow(dead_code)]

include!("sdk.rs");

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    // SAFETY: host imports are safe to invoke from WASM.
    let pid = unsafe { getpid() };
    if pid <= 0 {
        return 1;
    }
    print("hello from wasm (pid ");
    print_u64(pid as u64);
    print(")\n");

    // SAFETY: host imports yield, sleep, and read kernel uptime ticks.
    unsafe {
        let t0 = uptime();
        if yield_now() != 0 {
            return 2;
        }
        if sleep(2) != 0 {
            return 3;
        }
        let t1 = uptime();
        if t1 < t0 + 1 {
            return 4;
        }
    }
    0
}
