#![no_std]
#![allow(dead_code)]

include!("../apps/sdk.rs");

const CAP_CHILD_WASM: u32 = 2;
const CAP_SECRET_FILE: u32 = 3;

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    // 1. Trying to spawn a data file without RIGHT_EXEC must fail with EPERM.
    let denied = unsafe { spawn(CAP_SECRET_FILE, core::ptr::null(), 0) };
    if denied != EPERM {
        return 1;
    }

    // 2. Verify we ourselves CAN read secret.txt on handle 3.
    let mut tmp = [0u8; 16];
    let n = unsafe { read(CAP_SECRET_FILE, 0, tmp.as_mut_ptr(), tmp.len()) };
    if n <= 0 {
        return 2;
    }

    // 3. Spawn child.wasm delegating ONLY console write on slot 1 — withholding
    //    secret.txt (handle 3) and child.wasm (handle 2).
    let specs = [CapSpec {
        child_slot: CAP_CONSOLE_OUT,
        parent_handle: CAP_CONSOLE_OUT,
        rights_mask: RIGHT_WRITE,
    }];
    let child = unsafe { spawn(CAP_CHILD_WASM, specs.as_ptr(), specs.len()) };
    if child <= 0 {
        return 3;
    }

    let status = unsafe { wait(child as u32) };
    if status != 0 {
        return 4;
    }

    // 4. Waiting on the same (now consumed) child handle must return EBADF.
    let again = unsafe { wait(child as u32) };
    if again != EBADF {
        return 5;
    }

    print("spawner.wasm: child exited 0, secret withheld\n");
    0
}
