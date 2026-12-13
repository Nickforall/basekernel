#![no_std]
#![allow(dead_code)]

include!("../apps/sdk.rs");

const CAP_CHILD_WASM: u32 = 2;

/// Console write on slot 1, the only thing each child gets.
const CONSOLE_ONLY: CapSpec = CapSpec {
    child_slot: CAP_CONSOLE_OUT,
    parent_handle: CAP_CONSOLE_OUT,
    rights_mask: RIGHT_WRITE,
};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    // 1. Spawn child.wasm and get its wait handle.
    let child = unsafe { spawn(CAP_CHILD_WASM, &CONSOLE_ONLY, 1) };
    if child <= 0 {
        return 1;
    }

    // 2. Passing that wait handle to a second child must fail with EPERM.
    //    Two holders could each wait on one pid, and the second wait would
    //    find the process already reaped.
    let specs = [
        CONSOLE_ONLY,
        CapSpec {
            child_slot: 2,
            parent_handle: child as u32,
            rights_mask: RIGHT_WAIT,
        },
    ];
    let denied = unsafe { spawn(CAP_CHILD_WASM, specs.as_ptr(), specs.len()) };
    if denied != EPERM {
        return 2;
    }

    // 3. The handle is still ours: reap the child once...
    if unsafe { wait(child as u32) } != 0 {
        return 3;
    }
    // 4. ...and only once, since `wait` consumed the handle.
    if unsafe { wait(child as u32) } != EBADF {
        return 4;
    }

    print("delegator.wasm: wait handle not delegable, child reaped once\n");
    0
}
