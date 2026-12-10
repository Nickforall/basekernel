#![no_std]
#![allow(dead_code)]

include!("sdk.rs");

const CAP_HOG_WASM: u32 = 2;
const CAP_CHILD_WASM: u32 = 3;

const ENOMEM: i32 = -12;

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    // 1. A child that exits at once and is never waited for. Its record
    //    must go when this process exits.
    let console_only = CapSpec {
        child_slot: CAP_CONSOLE_OUT,
        parent_handle: CAP_CONSOLE_OUT,
        rights_mask: RIGHT_WRITE,
    };
    if unsafe { spawn(CAP_CHILD_WASM, &console_only, 1) } <= 0 {
        return 1;
    }
    unsafe { sleep(10) };

    // 2. Spawn hogs until the kernel refuses. The test leaves fewer thread
    //    slots free than this process has handle slots, so the refusal
    //    must be ENOMEM from the thread limit, not EMFILE.
    let mut hogs = 0;
    let refused = loop {
        let handle = unsafe { spawn(CAP_HOG_WASM, core::ptr::null(), 0) };
        if handle < 0 {
            break handle;
        }
        hogs += 1;
    };
    if refused != ENOMEM {
        return 2;
    }
    if hogs == 0 {
        return 3;
    }
    print("storm.wasm: spawned ");
    print_u64(hogs);
    print(" hogs, then ENOMEM at the thread limit\n");

    // 3. Exit without waiting for any child.
    0
}
