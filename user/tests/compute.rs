#![no_std]
#![allow(dead_code)]

include!("../apps/sdk.rs");

#[inline(never)]
fn fib(n: u32) -> u32 {
    if n <= 1 {
        n
    } else {
        fib(n - 1) + fib(n - 2)
    }
}

#[inline(never)]
fn dispatch_match(x: u32) -> u32 {
    // Compiles to a WASM `br_table`.
    match x {
        0 => 10,
        1 => 23,
        2 => 42,
        3 => 77,
        4 => 91,
        5 => 105,
        6 => 111,
        _ => 999,
    }
}

fn op_add(x: i32) -> i32 {
    x + 7
}
fn op_mul(x: i32) -> i32 {
    x * 3
}
fn op_xor(x: i32) -> i32 {
    x ^ 0x55
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    // 1. Recursion
    if fib(15) != 610 {
        return 1;
    }

    // 2. 64-bit arithmetic, shifts, rotates, signed/unsigned division & rem
    let mut acc: u64 = 0x1234_5678_9abc_def0;
    for i in 1u64..=32 {
        acc = acc.rotate_left((i as u32) & 15) ^ (i.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    }
    let neg: i64 = -123_456_789;
    if neg / 7 != -17_636_684 || neg % 7 != -1 {
        return 2;
    }
    if acc == 0 {
        return 3;
    }

    // 3. br_table
    let mut sum = 0;
    for i in 0..8 {
        sum += dispatch_match(i);
    }
    if sum != 10 + 23 + 42 + 77 + 91 + 105 + 111 + 999 {
        return 4;
    }

    // 4. call_indirect (function pointer table)
    let ops: [fn(i32) -> i32; 3] = [op_add, op_mul, op_xor];
    let mut v = 10i32;
    for i in 0..3 {
        // Volatile read prevents LLVM from devirtualizing the indirect call.
        let idx = unsafe { core::ptr::read_volatile(&i) };
        v = ops[idx](v);
    }
    // ((10 + 7) * 3) ^ 0x55 = 51 ^ 85 = 102
    if v != 102 {
        return 5;
    }

    // 5. memory.size and memory.grow (calls SYS_MEM_GROW in EL1)
    let before = core::arch::wasm32::memory_size(0);
    let old = core::arch::wasm32::memory_grow(0, 1);
    if old != before {
        return 6;
    }
    let after = core::arch::wasm32::memory_size(0);
    if after != before + 1 {
        return 7;
    }
    // Write into the freshly grown 64 KiB page and read it back.
    let new_page = (before * 65_536) as *mut u32;
    // SAFETY: `memory_grow(0, 1)` succeeded, so `[before*64K .. (before+1)*64K)`
    // is zeroed, mapped linear memory.
    unsafe {
        if new_page.read_volatile() != 0 {
            return 8;
        }
        new_page.write_volatile(0xcafe_babe);
        if new_page.read_volatile() != 0xcafe_babe {
            return 9;
        }
    }

    print("compute.wasm: all checks ok\n");
    0
}
