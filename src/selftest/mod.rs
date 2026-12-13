//! Boot-time tests. scripts/test.sh picks one by booting with
//! `-append test=NAME`; the kernel reads the command line through semihosting.
//! They run after interrupts are set up, and the kernel exits when they
//! finish.
//!
//! Only the test kernel (`--features selftest`) has this module. Everything
//! that exists only for a test belongs under it: the M6 assembly programs in
//! `programs`, the test apps and data in `fixtures`. scripts/test.sh checks
//! that the shipping kernel holds none of it.

mod fixtures;
mod programs;

use crate::arch::{daif, semihosting};
use crate::drivers::timer;
use crate::mm::{self, PAGE_SIZE, frame::FRAMES, heap};
use crate::process::{
    self, AddressSpace, CAP_CONSOLE_OUT, Capability, CapabilityTable, DEFAULT_MAX_FRAMES,
    ExitStatus, Resource, Rights,
};
use crate::sched::{self, thread::ThreadId};
use crate::sync::SpinLock;
use crate::syscall::{EBADF, EPERM};
use crate::{console, fs, platform};
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

/// Runs the test named by `test=NAME` on the command line, if there is one,
/// and returns whether it ran one. An unknown name panics, so a typo in
/// test.sh fails loudly.
pub fn run_requested() -> bool {
    let mut buf = [0u8; 512];
    let Some(cmdline) = semihosting::command_line(&mut buf) else {
        return false;
    };
    let mut ran = false;
    for word in cmdline.split_ascii_whitespace() {
        let Some(name) = word.strip_prefix("test=") else {
            continue;
        };
        match name {
            "boot" => {} // booting this far is the test
            "panic" => panic!("deliberate panic requested by test=panic"),
            "brk" => brk(),
            "unmapped" => unmapped_write(),
            "uptime" => uptime(2),
            "echo" => echo(),
            "lock" => lock_masks_irqs(),
            "null" => null_read(),
            "rodata" => rodata_write(),
            "text" => text_write(),
            "nx" => data_execute(),
            "frames" => frames(),
            "vec" => vec(),
            "threads" => threads(),
            "switch" => switches(),
            "user" => user_processes(),
            "user_preempt" => user_preempt(),
            "user_fault" => user_faults(),
            "user_caps" => user_caps(),
            "wasm_hello" => wasm_hello(),
            "wasm_caps" => wasm_caps(),
            "wasm_delegation" => wasm_delegation(),
            "wasm_trap" => wasm_trap(),
            "page_oom" => page_table_out_of_frames(),
            "proc_exhaust" => proc_exhaust(),
            "wasm_fs" => wasm_fs(),
            "fat_kernel" => fat_kernel(),
            "wasm_fat" => wasm_fat(),
            "shell" => wasm_shell(),
            _ => panic!("unknown test: {name}"),
        }
        ran = true;
    }
    ran
}

/// Prints the uptime once a second, sleeping in between, until it reaches
/// `seconds`. scripts/test.sh checks the lines and that they took real time.
fn uptime(seconds: u64) {
    let mut now = timer::ticks() / timer::TICK_HZ;
    while now < seconds {
        now += 1;
        sched::sleep_until(now * timer::TICK_HZ);
        println!("uptime {now}s");
    }
}

/// Waits for one line of input. scripts/test.sh types `hello` and Enter.
/// The UART interrupt handler echoes each character as it arrives and queues
/// it for console readers; this reads the queue until the Enter.
fn echo() {
    println!("test=echo: waiting for a line");
    loop {
        match console::read_byte() {
            Some(b'\r') => break,
            Some(_) => {}
            None => daif::wait_for_interrupt(),
        }
    }
}

/// Checks that holding a SpinLock masks IRQs, and that dropping the guard
/// unmasks them again.
fn lock_masks_irqs() {
    static LOCK: SpinLock<()> = SpinLock::new(());
    assert!(!daif::irqs_masked(), "IRQs should be unmasked after boot");
    {
        let _guard = LOCK.lock();
        assert!(
            daif::irqs_masked(),
            "IRQs not masked while a SpinLock is held"
        );
    }
    assert!(
        !daif::irqs_masked(),
        "IRQs still masked after the guard dropped"
    );
    println!("test=lock: IRQs masked while a SpinLock is held");
}

/// Executes `BRK #0x2a` with known values in x0, x9, x20 and x28. The handler
/// reports it and resumes at the next instruction. That instruction sets
/// `resumed`, so returning anywhere else is caught. The four registers must
/// come back unchanged, which checks the whole save-and-restore path.
fn brk() {
    let (mut x0, mut x9, mut x20, mut x28) = (0xb00_u64, 0xb09_u64, 0xb20_u64, 0xb28_u64);
    let resumed: u64;
    // SAFETY: BRK traps to handle_exception, which steps over it, and
    // vectors.S restores every register from the trap frame. The asm changes
    // only the registers it names.
    unsafe {
        asm!(
            "mov {resumed}, #0",
            "brk #0x2a",
            "mov {resumed}, #1", // runs only if the handler resumes right here
            resumed = out(reg) resumed,
            inout("x0") x0,
            inout("x9") x9,
            inout("x20") x20,
            inout("x28") x28,
        );
    }
    assert_eq!(resumed, 1, "the instruction after BRK did not run");
    assert_eq!(
        (x0, x9, x20, x28),
        (0xb00, 0xb09, 0xb20, 0xb28),
        "registers changed across the exception"
    );
    println!("test=brk: resumed after BRK with registers intact");
}

/// Writes to an address the kernel does not map: where a device would be if
/// one were there. The write must raise a data abort, which the handler
/// reports before stopping the kernel.
fn unmapped_write() {
    let addr = mm::phys_to_virt(platform::UNASSIGNED_ADDR) as *mut u32;
    // SAFETY: this write is meant to fail. Nothing is mapped at the address,
    // so no memory changes: the CPU raises a data abort, and the handler
    // reports it and stops the kernel without returning here.
    unsafe { addr.write_volatile(0xdead) };
    panic!("write to {addr:p} did not fault");
}

/// Reads from address 0. With the lower half unmapped this must be a
/// translation fault at level 0: the walk stops at the first table.
///
/// Inline asm, not `ptr::null().read_volatile()`: Rust checks for a null
/// pointer in debug builds and would panic before the load ever ran.
fn null_read() {
    let value: u64;
    // SAFETY: this load is meant to fail. The CPU raises a data abort and
    // the handler stops the kernel without returning here.
    unsafe {
        asm!("ldr {value}, [{null}]", value = out(reg) value, null = in(reg) 0usize, options(nostack, readonly));
    }
    panic!("reading address 0 gave {value:#x} instead of faulting");
}

/// Writes to a constant in .rodata, which the kernel maps read-only.
fn rodata_write() {
    static READ_ONLY: u32 = 0x1234;
    read_only_write("rodata", &raw const READ_ONLY as usize);
}

/// Writes over the first instruction of this very function, in .text,
/// which the kernel maps read-only.
fn text_write() {
    read_only_write("text", text_write as fn() as usize);
}

/// Writes to `addr`, in a read-only page of section `section`. This must be
/// a permission fault at level 3, the level of the page.
fn read_only_write(section: &str, addr: usize) {
    println!("test={section}: writing to {addr:#x}");
    // SAFETY: this store is meant to fail. The page is read-only, so the CPU
    // raises a data abort without writing, and the handler stops the kernel
    // without returning here.
    unsafe {
        asm!("str {value:w}, [{addr}]", value = in(reg) 0xdead, addr = in(reg) addr, options(nostack));
    }
    panic!("write to {addr:#x} in .{section} did not fault");
}

/// Branches to an instruction (a RET) in .data, which the kernel maps
/// without execute permission. This must be an instruction abort, a
/// permission fault at level 3, before the RET runs.
fn data_execute() {
    static mut CODE: [u32; 1] = [0xd65f_03c0]; // RET
    let addr = &raw const CODE as usize;
    println!("test=nx: jumping to {addr:#x}");
    // SAFETY: this branch is meant to fail: the page is not executable, so
    // the CPU raises an instruction abort before executing anything there.
    // Were it to run, it would be a RET straight back here.
    unsafe { asm!("blr {addr}", addr = in(reg) addr, clobber_abi("C")) };
    panic!("executing from {addr:#x} in .data did not fault");
}

/// Takes frames from the frame allocator, gives them back, and checks they
/// are reused: the most recently freed comes back first.
fn frames() {
    let mut frames = FRAMES.lock();
    let before = frames.free_count();
    let a = frames.alloc().expect("out of frames");
    let b = frames.alloc().expect("out of frames");
    assert!(a != b && a.is_multiple_of(PAGE_SIZE) && b.is_multiple_of(PAGE_SIZE));
    assert_eq!(frames.free_count(), before - 2);
    // SAFETY: both came from this allocator and nothing uses them.
    unsafe {
        frames.free(a);
        frames.free(b);
    }
    assert_eq!(frames.free_count(), before);
    assert_eq!(
        frames.alloc(),
        Some(b),
        "the last frame freed should come back first"
    );
    assert_eq!(frames.alloc(), Some(a));
    // SAFETY: as above.
    unsafe {
        frames.free(b);
        frames.free(a);
    }
    assert_eq!(frames.free_count(), before);
    drop(frames);
    println!("test=frames: {before} frames free; freed frames are reused");
}

/// Uses the heap through Box, Vec and String, and checks that freed memory
/// comes back: afterwards the heap must be one free block again, as large
/// as before, which only happens if every freed block was merged with its
/// neighbours.
fn vec() {
    let before = heap::stats();

    // A Vec that grows by reallocating: 4, 8, 16, ... 16384 elements.
    let mut squares = Vec::new();
    for i in 0..10_000u64 {
        squares.push(i * i);
    }
    // The sum of i^2 for i < n is (n-1) n (2n-1) / 6.
    assert_eq!(squares.iter().sum::<u64>(), 9_999 * 10_000 * 19_999 / 6);

    // Alignment above the heap's 16 bytes.
    #[repr(align(4096))]
    struct PageAligned([u8; 64]);
    let page = Box::new(PageAligned([7; 64]));
    assert!((&raw const *page as usize).is_multiple_of(4096));
    assert!(page.0.iter().all(|&b| b == 7));

    let text = format!("{} {}", "heap", squares.len());
    assert_eq!(text, "heap 10000");
    drop((squares, page, text));

    // 64 MiB through a 4 MiB heap: works only if freed memory is reused.
    // (Zeroed, because that is one memset; any other value is filled in a
    // byte at a time, which is slow in a debug build.)
    for i in 1..=64u8 {
        let mut block = alloc::vec![0u8; 1 << 20];
        let last = block.len() - 1;
        (block[0], block[last]) = (i, i);
        assert!(block[0] == i && block[last] == i && block[last / 2] == 0);
    }

    let after = heap::stats();
    assert_eq!(after, before, "heap (free bytes, largest block) changed");
    assert_eq!(after.0, after.1, "the free heap is not one block");
    println!(
        "test=vec: Vec, Box and String work; heap back to {} KiB in one block",
        after.1 >> 10
    );
}

/// Three threads, A, B and C, that never yield. Each prints five lines and
/// busy-waits three ticks after each, so only preemption by the timer can
/// interleave them. While waiting, each holds known values in 17 registers
/// (`spin_with_registers`), which every preemption must give back.
fn threads() {
    const STEPS: u64 = 5;
    // Each line gets a number in the order printed, and each thread records
    // the numbers of its first and last line.
    static NEXT_LINE: AtomicU64 = AtomicU64::new(0);
    static FIRST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
    static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

    let preemptions_before = sched::stats().1;
    let ids: Vec<ThreadId> = ["A", "B", "C"]
        .into_iter()
        .enumerate()
        .map(|(n, name)| {
            sched::spawn(name, move || {
                for step in 0..STEPS {
                    let line = NEXT_LINE.fetch_add(1, Ordering::Relaxed);
                    if step == 0 {
                        FIRST[n].store(line, Ordering::Relaxed);
                    }
                    LAST[n].store(line, Ordering::Relaxed);
                    println!("thread {name}: step {step}");
                    let seed = ((n as u64 + 1) << 32) | (step << 16);
                    spin_with_registers(seed, timer::ticks() + 3);
                }
            })
        })
        .collect();
    for id in ids {
        sched::join(id);
    }

    // Interleaved: every thread printed its first line before any other
    // thread printed its last. Run one after another, they could not.
    for (a, first) in FIRST.iter().enumerate() {
        for (b, last) in LAST.iter().enumerate() {
            assert!(
                a == b || first.load(Ordering::Relaxed) < last.load(Ordering::Relaxed),
                "thread {a} started after thread {b} finished"
            );
        }
    }
    let preemptions = sched::stats().1 - preemptions_before;
    println!("test=threads: interleaved by {preemptions} preemptions, registers intact");
}

/// Busy-waits, without yielding, until the tick counter reaches `until`,
/// with the values seed, seed + 1, ... in x0-x7 and x20-x28 the whole time.
/// Panics unless all of them survive the preemptions that happen meanwhile.
/// (x18, x19, x29 and x30 are reserved by the compiler and cannot be asm
/// operands.)
fn spin_with_registers(seed: u64, until: u64) {
    let expected: [u64; 17] = core::array::from_fn(|i| seed + i as u64);
    let mut r = expected;
    // SAFETY: the loop only reads the tick counter, an aligned u64 that the
    // timer interrupt updates; the named registers are only read back.
    unsafe {
        asm!(
            "1:",
            "ldr {now}, [{ticks}]",
            "cmp {now}, {until}",
            "b.lo 1b",
            ticks = in(reg) timer::tick_counter().as_ptr(),
            until = in(reg) until,
            now = out(reg) _,
            inout("x0") r[0], inout("x1") r[1], inout("x2") r[2], inout("x3") r[3],
            inout("x4") r[4], inout("x5") r[5], inout("x6") r[6], inout("x7") r[7],
            inout("x20") r[8], inout("x21") r[9], inout("x22") r[10], inout("x23") r[11],
            inout("x24") r[12], inout("x25") r[13], inout("x26") r[14], inout("x27") r[15],
            inout("x28") r[16],
            options(nostack, readonly),
        );
    }
    assert_eq!(
        r, expected,
        "registers changed while the thread was preempted"
    );
}

/// The stress test: four threads yield to each other 2 500 times each, at
/// least 10 000 switches, while carrying state through every yield. Each
/// compares its result with the same computation done without yielding, and
/// every yield checks the callee-saved registers (`yield_checking_registers`).
/// The threads' stacks and records must all be freed afterwards.
fn switches() {
    const THREADS: u64 = 4;
    const ROUNDS: u64 = 2_500;

    /// Mixes the round number into a thread's state. Each thread starts
    /// from a different seed, so state handed to the wrong thread shows too.
    fn run(seed: u64, yield_each_round: bool) -> [u64; 3] {
        let [mut a, mut b, mut c] = [seed, seed.rotate_left(17) ^ 0x5555, !seed];
        for round in 0..ROUNDS {
            a = a.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(round);
            b ^= a.rotate_left(13);
            c = c.wrapping_add(b).rotate_right(7);
            if yield_each_round {
                yield_checking_registers(seed ^ (round << 8));
            }
        }
        [a, b, c]
    }

    // Warm up with as many threads, so the scheduler's queues have grown to
    // their size for this test before the heap is measured.
    let warmup: Vec<ThreadId> = (0..THREADS)
        .map(|_| sched::spawn("warmup", || {}))
        .collect();
    warmup.into_iter().for_each(sched::join);

    let heap_before = heap::stats();
    let switches_before = sched::stats().0;
    let ids: Vec<ThreadId> = (0..THREADS)
        .map(|t| {
            sched::spawn("switch", move || {
                let seed = 0x1234_5678 * (t + 1);
                assert_eq!(
                    run(seed, true),
                    run(seed, false),
                    "thread {t}'s state changed across switches"
                );
            })
        })
        .collect();
    ids.into_iter().for_each(sched::join);

    let switches = sched::stats().0 - switches_before;
    assert!(switches >= THREADS * ROUNDS, "only {switches} switches");
    assert_eq!(
        heap::stats(),
        heap_before,
        "the threads' memory was not all freed"
    );
    println!(
        "test=switch: {switches} switches between {THREADS} threads; state intact, stacks freed"
    );
}

/// Yields from inside an asm block that holds seed, seed + 1, ... in every
/// callee-saved register, x19 to x29, and panics unless all of them come
/// back. context_switch must restore them for each thread.
///
/// Without this, the registers would go untested: a debug build keeps Rust
/// locals in stack slots, not in callee-saved registers, so a context_switch
/// that dropped x21 and x22 passed every other test.
fn yield_checking_registers(seed: u64) {
    extern "C" fn yield_now() {
        sched::yield_now();
    }
    let expected: [u64; 11] = core::array::from_fn(|i| seed + i as u64);
    let mut r = expected; // r[0] for x19, r[10] for x29, carried in x9, x10
    // SAFETY: x19 and x29 belong to the compiler, so their values are kept
    // on the stack (16 bytes, keeping SP aligned) and put back before the
    // asm ends. The call follows the C ABI, declared by clobber_abi. x9 and
    // x10 carry the values for x19 and x29 in and out: read before the call,
    // written after it, so the call clobbering them does no harm.
    unsafe {
        asm!(
            "stp x19, x29, [sp, #-16]!",
            "mov x19, x9",
            "mov x29, x10",
            "bl {yield_now}",
            "mov x9, x19",
            "mov x10, x29",
            "ldp x19, x29, [sp], #16",
            yield_now = sym yield_now,
            inout("x9") r[0],
            inout("x10") r[10],
            inout("x20") r[1], inout("x21") r[2], inout("x22") r[3], inout("x23") r[4],
            inout("x24") r[5], inout("x25") r[6], inout("x26") r[7], inout("x27") r[8],
            inout("x28") r[9],
            clobber_abi("C"),
        );
    }
    assert_eq!(r, expected, "callee-saved registers changed across a yield");
}

// --- M6: userspace, isolation and capabilities ------------------------------

/// Spawns two EL0 processes with separate TTBR0_EL1 address spaces and ASIDs.
/// First soils and frees 16 physical frames with 0xAA to prove user processes
/// receive zeroed frames; then verifies output, register preservation across
/// SVC/switches, address-space isolation at the same VA, and zero frame/heap
/// leaks after reclamation.
fn user_processes() {
    // Warm up scheduler and process Vecs so their capacities settle before we
    // measure heap usage.
    let warmup = process::spawn(
        "warmup",
        programs::worker(),
        1,
        CapabilityTable::with_console_write(),
        b'W' as u64,
    );
    assert_eq!(process::wait(warmup), ExitStatus::Exited(0));

    let frames_before = FRAMES.lock().free_count();
    let heap_before = heap::stats();

    // Dirty 16 frames with 0xAA and free them (LIFO), so the upcoming
    // processes allocate those exact recycled frames and must see all zeroes.
    {
        let mut frames = FRAMES.lock();
        let mut dirty = [0usize; 16];
        for slot in &mut dirty {
            let pa = frames.alloc().expect("out of frames");
            // SAFETY: exclusive ownership of this RAM frame.
            unsafe { (mm::phys_to_virt(pa) as *mut u8).write_bytes(0xaa, PAGE_SIZE) };
            *slot = pa;
        }
        for pa in dirty {
            // SAFETY: just allocated from `frames`, now unused.
            unsafe { frames.free(pa) };
        }
    }

    let pid_a = process::spawn(
        "worker-A",
        programs::worker(),
        1,
        CapabilityTable::with_console_write(),
        b'A' as u64,
    );
    let pid_b = process::spawn(
        "worker-B",
        programs::worker(),
        1,
        CapabilityTable::with_console_write(),
        b'B' as u64,
    );
    assert_ne!(pid_a, pid_b);
    assert_eq!(process::wait(pid_a), ExitStatus::Exited(0));
    assert_eq!(process::wait(pid_b), ExitStatus::Exited(0));

    assert_eq!(
        FRAMES.lock().free_count(),
        frames_before,
        "user process frames or page tables leaked"
    );
    assert_eq!(
        heap::stats(),
        heap_before,
        "user process heap memory leaked"
    );
    println!("test=user: two EL0 processes isolated, zeroed frames, registers intact, reclaimed");
}

/// Spawns two EL0 processes that busy-loop without yielding or sleeping,
/// verifying that timer IRQs from EL0 (vector slot 9) preempt user code and
/// preserve user registers.
fn user_preempt() {
    const ITERS: u64 = 20_000_000;
    let preemptions_before = sched::stats().1;
    let p1 = process::spawn(
        "spin-1",
        programs::preempt(),
        0,
        CapabilityTable::empty(),
        ITERS,
    );
    let p2 = process::spawn(
        "spin-2",
        programs::preempt(),
        0,
        CapabilityTable::empty(),
        ITERS,
    );
    assert_eq!(process::wait(p1), ExitStatus::Exited(0));
    assert_eq!(process::wait(p2), ExitStatus::Exited(0));
    let preemptions = sched::stats().1 - preemptions_before;
    assert!(preemptions > 0, "EL0 spin loops were never preempted");
    println!("test=user_preempt: EL0 preempted {preemptions} times, registers intact");
}

/// Spawns a healthy EL0 worker alongside five adversarial EL0 processes that
/// violate different hardware security boundaries:
/// 1. Reading kernel memory (TTBR1_EL1, AP[1]=0)
/// 2. Writing own executable code (W^X, AP_RO)
/// 3. Executing code on the stack (W^X, UXN=1)
/// 4. Overflowing into the unmapped stack guard page
/// 5. Executing a privileged `mrs sctlr_el1` instruction from EL0
///
/// Every offending process must be killed with the expected ESR/FAR while the
/// healthy sibling finishes cleanly, and all frames must be reclaimed.
fn user_faults() {
    // Warm up allocator capacities.
    let warmup = process::spawn(
        "warmup",
        programs::worker(),
        1,
        CapabilityTable::with_console_write(),
        b'W' as u64,
    );
    assert_eq!(process::wait(warmup), ExitStatus::Exited(0));

    let frames_before = FRAMES.lock().free_count();

    let healthy = process::spawn(
        "healthy",
        programs::worker(),
        1,
        CapabilityTable::with_console_write(),
        b'H' as u64,
    );
    let p_kern = process::spawn(
        "touch-kernel",
        programs::touch_kernel(),
        0,
        CapabilityTable::empty(),
        0,
    );
    let p_code = process::spawn(
        "write-code",
        programs::write_code(),
        0,
        CapabilityTable::empty(),
        0,
    );
    let p_exec = process::spawn(
        "exec-stack",
        programs::exec_stack(),
        0,
        CapabilityTable::empty(),
        0,
    );
    let p_guard = process::spawn(
        "stack-guard",
        programs::stack_overflow(),
        0,
        CapabilityTable::empty(),
        0,
    );
    let p_priv = process::spawn(
        "priv-insn",
        programs::priv_insn(),
        0,
        CapabilityTable::empty(),
        0,
    );

    // 1. Touching kernel RAM: EC 0x24 (EL0 data abort), read, permission fault level 3.
    let kernel_ram = (platform::KERNEL_VIRT_OFFSET + platform::RAM_BASE) as u64;
    match process::wait(p_kern) {
        ExitStatus::Killed { esr, far } => {
            assert_eq!((esr >> 26) & 0x3f, 0x24, "touch-kernel EC");
            assert_eq!(esr & 0x3f, 0x0f, "touch-kernel DFSC (perm fault L3)");
            assert_eq!(far, kernel_ram, "touch-kernel FAR");
        }
        other => panic!("touch-kernel was not killed: {other:?}"),
    }

    // 2. Writing own .text: EC 0x24, WnR=1, permission fault level 3.
    match process::wait(p_code) {
        ExitStatus::Killed { esr, far } => {
            assert_eq!((esr >> 26) & 0x3f, 0x24, "write-code EC");
            assert_ne!(esr & (1 << 6), 0, "write-code WnR");
            assert_eq!(esr & 0x3f, 0x0f, "write-code DFSC (perm fault L3)");
            assert_eq!(far, platform::USER_CODE_BASE as u64, "write-code FAR");
        }
        other => panic!("write-code was not killed: {other:?}"),
    }

    // 3. Executing stack: EC 0x20 (EL0 instruction abort), permission fault level 3 (UXN).
    match process::wait(p_exec) {
        ExitStatus::Killed { esr, .. } => {
            assert_eq!((esr >> 26) & 0x3f, 0x20, "exec-stack EC");
            assert_eq!(esr & 0x3f, 0x0f, "exec-stack IFSC (perm fault L3)");
        }
        other => panic!("exec-stack was not killed: {other:?}"),
    }

    // 4. Stack guard page: EC 0x24, WnR=1, translation fault level 3.
    let guard_addr = (platform::USER_STACK_TOP - platform::USER_STACK_PAGES * PAGE_SIZE - 8) as u64;
    match process::wait(p_guard) {
        ExitStatus::Killed { esr, far } => {
            assert_eq!((esr >> 26) & 0x3f, 0x24, "stack-guard EC");
            assert_ne!(esr & (1 << 6), 0, "stack-guard WnR");
            assert_eq!(esr & 0x3f, 0x07, "stack-guard DFSC (trans fault L3)");
            assert_eq!(far, guard_addr, "stack-guard FAR");
        }
        other => panic!("stack-guard was not killed: {other:?}"),
    }

    // 5. Privileged MRS SCTLR_EL1 from EL0: trapped (EC 0x18 or 0x00).
    match process::wait(p_priv) {
        ExitStatus::Killed { esr, .. } => {
            let ec = (esr >> 26) & 0x3f;
            assert!(ec == 0x18 || ec == 0x00, "priv-insn unexpected EC {ec:#x}");
        }
        other => panic!("priv-insn was not killed: {other:?}"),
    }

    // Healthy sibling kept running and exited 0 despite all 5 faults.
    assert_eq!(process::wait(healthy), ExitStatus::Exited(0));

    assert_eq!(
        FRAMES.lock().free_count(),
        frames_before,
        "frames leaked after killing faulting processes"
    );
    println!(
        "test=user_fault: 5 boundary violations killed, healthy sibling survived, frames reclaimed"
    );
}

/// Tests syscall security checks: confused-deputy kernel/null/overflow/partial
/// pointers, ungranted handles, read-only vs missing capabilities, unknown
/// syscalls, and `copy_to_user` refusing read-only user code pages.
fn user_caps() {
    let p_bad = process::spawn(
        "bad-syscalls",
        programs::bad_syscalls(),
        0,
        CapabilityTable::with_console_write(),
        0,
    );
    assert_eq!(process::wait(p_bad), ExitStatus::Exited(0));

    // Process with zero capabilities: write(1, ...) must return EBADF.
    let p_none = process::spawn(
        "no-caps",
        programs::cap_denied(),
        0,
        CapabilityTable::empty(),
        EBADF as u64,
    );
    assert_eq!(process::wait(p_none), ExitStatus::Exited(0));

    // Process with READ-only console capability: write(1, ...) must return EPERM.
    let mut ro_caps = CapabilityTable::empty();
    ro_caps.insert_at(
        CAP_CONSOLE_OUT,
        Capability {
            resource: Resource::Console,
            rights: Rights::READ,
        },
    );
    let p_ro = process::spawn("ro-caps", programs::cap_denied(), 0, ro_caps, EPERM as u64);
    assert_eq!(process::wait(p_ro), ExitStatus::Exited(0));

    // Direct check of copy_to_user permission enforcement: writing to read-only
    // USER_TEXT or kernel memory must fail; writing to USER_DATA must succeed.
    let mut space = AddressSpace::new(DEFAULT_MAX_FRAMES).unwrap();
    space
        .map_code(platform::USER_CODE_BASE, programs::worker())
        .unwrap();
    space.map_zeroed_data(platform::USER_DATA_BASE, 1).unwrap();
    assert!(
        space
            .copy_to_user(platform::USER_CODE_BASE, b"nope")
            .is_err()
    );
    assert!(
        space
            .copy_to_user(platform::KERNEL_VIRT_OFFSET + platform::RAM_BASE, b"nope")
            .is_err()
    );
    assert!(space.copy_to_user(platform::USER_DATA_BASE, b"ok").is_ok());
    let mut back = [0u8; 2];
    space
        .copy_from_user(platform::USER_DATA_BASE, &mut back)
        .unwrap();
    assert_eq!(&back, b"ok");
    drop(space);

    println!("test=user_caps: capabilities and user pointer checks enforced");
}

// --- M7a: WASM userland (EL0 zero-JIT interpreter + capabilities) ------------

/// Runs compiled Rust `.wasm` apps (`hello.wasm` x2 and `compute.wasm`)
/// concurrently in isolated EL0 sandboxes sharing one read-only physical copy
/// of `wasmrt`, verifying recursion, i64 math, `br_table`, `call_indirect`,
/// `memory.grow` via `SYS_MEM_GROW`, and zero frame/heap leaks on exit.
fn wasm_hello() {
    let hello = fs::find("hello.wasm").expect("hello.wasm missing");
    let compute = fixtures::file("compute.wasm");

    // Warm up shared `wasmrt` frames and Vec capacities before measuring.
    let warm = process::spawn_wasm(
        hello.name,
        hello.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn warmup hello.wasm");
    assert_eq!(process::wait(warm), ExitStatus::Exited(0));

    let frames_before = FRAMES.lock().free_count();
    let heap_before = heap::stats();

    let p1 = process::spawn_wasm(
        hello.name,
        hello.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn hello-1");
    let p2 = process::spawn_wasm(
        hello.name,
        hello.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn hello-2");
    let p3 = process::spawn_wasm(
        compute.name,
        compute.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn compute");

    assert_eq!(process::wait(p1), ExitStatus::Exited(0));
    assert_eq!(process::wait(p2), ExitStatus::Exited(0));
    assert_eq!(process::wait(p3), ExitStatus::Exited(0));

    assert_eq!(
        FRAMES.lock().free_count(),
        frames_before,
        "WASM process frames (including grown linear memory) leaked"
    );
    assert_eq!(heap::stats(), heap_before, "WASM process heap leaked");
    println!("test=wasm_hello: concurrent .wasm apps ran in EL0, memory grown and reclaimed");
}

/// Tests capability-scoped file reading (`reader.wasm`) and capability
/// delegation/attenuation across `SYS_SPAWN` + `SYS_WAIT` (`spawner.wasm` ->
/// `child.wasm` with `secret.txt` withheld).
fn wasm_caps() {
    let reader = fixtures::file("reader.wasm");
    let readme = fs::find("readme.txt").expect("readme.txt missing");

    let mut reader_caps = CapabilityTable::with_console_write();
    reader_caps.insert_at(
        2,
        Capability {
            resource: Resource::File(fs::static_file(readme)),
            rights: Rights::READ,
        },
    );
    let p_reader =
        process::spawn_wasm(reader.name, reader.data, reader_caps).expect("spawn reader");
    assert_eq!(process::wait(p_reader), ExitStatus::Exited(0));

    let spawner = fixtures::file("spawner.wasm");
    let child = fixtures::file("child.wasm");
    let secret = fixtures::file("secret.txt");

    let mut spawner_caps = CapabilityTable::with_console_write();
    spawner_caps.insert_at(
        2,
        Capability {
            resource: Resource::File(fs::static_file(child)),
            rights: Rights::EXEC,
        },
    );
    spawner_caps.insert_at(
        3,
        Capability {
            resource: Resource::File(fs::static_file(secret)),
            rights: Rights::READ,
        },
    );
    let p_spawner =
        process::spawn_wasm(spawner.name, spawner.data, spawner_caps).expect("spawn spawner");
    assert_eq!(process::wait(p_spawner), ExitStatus::Exited(0));

    println!("test=wasm_caps: capability-scoped file read and spawn delegation enforced");
}

/// Tests that a child's wait handle stays with the process that spawned it.
/// `delegator.wasm` spawns `child.wasm`, tries to pass the wait handle to a
/// second child and must get `EPERM`, then reaps its child once and gets
/// `EBADF` the second time. Before the fix, the second child could hold the
/// same handle, and the second `SYS_WAIT` for one pid panicked EL1. Also
/// checks that the kernel's `try_wait` answers an already reaped pid with an
/// error, which `SYS_WAIT` turns into `ECHILD`.
fn wasm_delegation() {
    let delegator = fixtures::file("delegator.wasm");
    let child = fixtures::file("child.wasm");

    // Warm up shared runtime frames and Vec capacities before measuring.
    let warm = process::spawn_wasm(
        child.name,
        child.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn warmup child.wasm");
    assert_eq!(process::wait(warm), ExitStatus::Exited(0));

    let mut delegator_caps = CapabilityTable::with_console_write();
    delegator_caps.insert_at(
        2,
        Capability {
            resource: Resource::File(fs::static_file(child)),
            rights: Rights::EXEC,
        },
    );

    let frames_before = FRAMES.lock().free_count();
    let p_delegator = process::spawn_wasm(delegator.name, delegator.data, delegator_caps)
        .expect("spawn delegator.wasm");
    assert_eq!(process::wait(p_delegator), ExitStatus::Exited(0));
    assert!(
        process::try_wait(p_delegator).is_err(),
        "waiting twice on one pid did not fail"
    );
    assert_eq!(
        FRAMES.lock().free_count(),
        frames_before,
        "frames leaked after refused wait-handle delegation"
    );
    println!("test=wasm_delegation: wait handles stay with their spawner, stale waits fail");
}

/// Tests WASM sandbox containment: an out-of-bounds linear memory read
/// (`oob.wasm` -> TRAP_OOB = 130) and a corrupt/truncated `.wasm` binary
/// (`bad.wasm` -> TRAP_PARSE = 129) both fail cleanly inside EL0 while a
/// healthy `hello.wasm` sibling finishes and all frames are reclaimed.
fn wasm_trap() {
    let hello = fs::find("hello.wasm").expect("hello.wasm missing");
    let oob = fixtures::file("oob.wasm");
    let bad = fixtures::file("bad.wasm");

    // Warm up shared runtime frames.
    let warm = process::spawn_wasm(
        hello.name,
        hello.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn warmup");
    assert_eq!(process::wait(warm), ExitStatus::Exited(0));

    let frames_before = FRAMES.lock().free_count();

    let p_ok = process::spawn_wasm(
        hello.name,
        hello.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn hello");
    let p_oob =
        process::spawn_wasm(oob.name, oob.data, CapabilityTable::empty()).expect("spawn oob");
    let p_bad =
        process::spawn_wasm(bad.name, bad.data, CapabilityTable::empty()).expect("spawn bad");

    assert_eq!(process::wait(p_oob), ExitStatus::Exited(130));
    assert_eq!(process::wait(p_bad), ExitStatus::Exited(129));
    assert_eq!(process::wait(p_ok), ExitStatus::Exited(0));

    assert_eq!(
        FRAMES.lock().free_count(),
        frames_before,
        "frames leaked after WASM traps"
    );
    println!("test=wasm_trap: OOB trap (130) and corrupt module (129) contained, frames reclaimed");
}

/// Frame exhaustion must fail an EL0-visible operation, not panic EL1.
///
/// Takes every frame but one from the global allocator, so mapping a page in a
/// fresh region can allocate the data frame but not the level 0..2 table that
/// reaches it, and checks that the mapping (and a linear-memory growth) reports
/// an error instead. Then gives every frame back and checks the allocator is
/// where it started, the same way the other tests measure leaks.
fn page_table_out_of_frames() {
    let frames_before = FRAMES.lock().free_count();
    let mut space = AddressSpace::new(DEFAULT_MAX_FRAMES).unwrap();
    // A page in a region with no tables yet: the walk for it needs a new level
    // 0 or 1 table, which is exactly what used to hit the `.expect`.
    let fresh_va = 0x0000_0000_4000_0000;
    assert!(fresh_va < platform::USER_ADDR_LIMIT);

    // Hold every frame but one, so the page itself fits and its table does not.
    let mut held: Vec<usize> = Vec::new();
    {
        let mut frames = FRAMES.lock();
        while frames.free_count() > 1 {
            match frames.alloc() {
                Some(frame) => held.push(frame),
                None => break,
            }
        }
        assert_eq!(frames.free_count(), 1, "could not leave exactly one frame");
    }

    assert!(
        space.map_zeroed_data(fresh_va, 1).is_err(),
        "mapping without a frame for its page table succeeded"
    );
    assert!(
        space.grow_wasm_memory(1).is_err(),
        "growing linear memory without frames succeeded"
    );
    // The failed mapping left nothing mapped at the fresh address.
    assert!(
        space.copy_to_user(fresh_va, b"x").is_err(),
        "a failed mapping left the page reachable"
    );

    // Give the frames back: the allocator must end up where it started.
    {
        let mut frames = FRAMES.lock();
        for frame in held.drain(..) {
            // SAFETY: these frames came from this allocator above and nothing
            // uses them any more.
            unsafe { frames.free(frame) };
        }
    }
    drop(space);
    assert_eq!(
        FRAMES.lock().free_count(),
        frames_before,
        "frames leaked after an out-of-frames mapping failure"
    );
    println!(
        "test=page_oom: mapping and memory growth failed cleanly with no frames for page tables"
    );
}

/// Tests the thread limit and the reaping of orphaned children's records.
///
/// With IRQs masked, so nothing runs yet, spawns `storm.wasm` and then
/// sleeping `hog.wasm`s until only `STORM_ROOM` thread slots are left. Storm
/// runs first. It spawns a quick child that it never waits for, then hogs
/// until `SYS_SPAWN` refuses, and that refusal must be `ENOMEM`. Storm then
/// exits without waiting, which orphans all its children. Once every thread
/// is gone, the process records, threads and frames must be back where they
/// started.
fn proc_exhaust() {
    const STORM_ROOM: usize = 4;
    let storm = fixtures::file("storm.wasm");
    let hog = fixtures::file("hog.wasm");
    let child = fixtures::file("child.wasm");

    // Warm up the shared runtime frames before measuring.
    let warm = process::spawn_wasm(
        child.name,
        child.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn warmup child.wasm");
    assert_eq!(process::wait(warm), ExitStatus::Exited(0));

    let frames_before = FRAMES.lock().free_count();
    let threads_before = sched::thread_count();
    let records_before = process::record_count();

    let mut storm_caps = CapabilityTable::with_console_write();
    for (slot, file) in [(2, hog), (3, child)] {
        storm_caps.insert_at(
            slot,
            Capability {
                resource: Resource::File(fs::static_file(file)),
                rights: Rights::EXEC,
            },
        );
    }

    let saved = daif::save_and_mask_irq();
    let p_storm =
        process::spawn_wasm(storm.name, storm.data, storm_caps).expect("spawn storm.wasm");
    let mut hogs = Vec::new();
    while sched::thread_count() < sched::MAX_THREADS - STORM_ROOM {
        hogs.push(
            process::spawn_wasm(hog.name, hog.data, CapabilityTable::empty())
                .expect("spawn hog.wasm below the thread limit"),
        );
    }
    let (heap_free, _) = heap::stats();
    daif::restore(saved);
    assert!(
        heap_free >= mm::HEAP_SIZE / 2,
        "only {heap_free} bytes of heap left near the thread limit"
    );

    assert_eq!(
        process::wait(p_storm),
        ExitStatus::Exited(0),
        "storm.wasm did not get ENOMEM at the thread limit"
    );
    for pid in hogs {
        assert_eq!(process::wait(pid), ExitStatus::Exited(0));
    }
    // Storm's own children still run; nobody can wait for them. Their
    // records go when they exit, and their threads at the next switch.
    let deadline = timer::ticks() + 5 * timer::TICK_HZ;
    while sched::thread_count() > threads_before {
        assert!(timer::ticks() < deadline, "storm's children never exited");
        sched::sleep_ticks(1);
    }

    assert_eq!(
        process::record_count(),
        records_before,
        "orphaned children's process records leaked"
    );
    assert_eq!(
        FRAMES.lock().free_count(),
        frames_before,
        "frames leaked after hitting the thread limit"
    );
    println!(
        "test=proc_exhaust: spawns past {} threads got ENOMEM, orphans reaped, all memory back",
        sched::MAX_THREADS
    );
}

/// Exercises the SDK's Rust-style `io` and `fs` APIs (`read_dir`, `read`,
/// `read_to_string`, `File`, `Dir`, `OpenOptions`, `metadata`, `exists`,
/// `Seek`, RAII handle closing, subtree confinement, exec-only directory
/// capabilities, and missing root-dir `EBADF` handling) on a nested directory
/// tree, verifying zero frame/heap leaks afterwards.
fn wasm_fs() {
    use crate::fs::{DirectoryEntry, Entry, FileEntry};
    use crate::process::CAP_ROOT_DIR;

    const BIG_LEN: usize = 5000;
    const fn make_big() -> [u8; BIG_LEN] {
        let mut buf = [0u8; BIG_LEN];
        let mut i = 0;
        while i < BIG_LEN {
            buf[i] = ((i * 31 + 7) & 0xff) as u8;
            i += 1;
        }
        buf
    }

    static BIG_DATA: [u8; BIG_LEN] = make_big();
    static NESTED_ENTRIES: &[Entry] = &[Entry::File(FileEntry {
        name: "note.txt",
        data: b"deep-ok",
    })];
    static SUB_ENTRIES: &[Entry] = &[Entry::Directory(DirectoryEntry {
        name: "nested",
        entries: NESTED_ENTRIES,
    })];
    static TEST_ENTRIES: &[Entry] = &[
        Entry::File(FileEntry {
            name: "readme.txt",
            data: b"hello from fs_test\n",
        }),
        Entry::File(FileEntry {
            name: "binary.bin",
            data: &[0xff, 0xfe, 0x00, 0x01],
        }),
        Entry::File(FileEntry {
            name: "big.dat",
            data: &BIG_DATA,
        }),
        Entry::Directory(DirectoryEntry {
            name: "empty",
            entries: &[],
        }),
        Entry::Directory(DirectoryEntry {
            name: "sub",
            entries: SUB_ENTRIES,
        }),
        Entry::File(FileEntry {
            name: "hello.wasm",
            data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/hello.wasm")),
        }),
    ];
    static TEST_ROOT: DirectoryEntry = DirectoryEntry {
        name: "/",
        entries: TEST_ENTRIES,
    };
    let fs_test = fixtures::file("fs_test.wasm");

    // Warm up shared `wasmrt` frames and process table Vec capacity.
    let warm = process::spawn_wasm(
        fs_test.name,
        fs_test.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn warmup fs_test.wasm");
    assert_eq!(process::wait(warm), ExitStatus::Exited(0));

    let frames_before = FRAMES.lock().free_count();
    let heap_before = heap::stats();

    // Run 1: nested directory tree on CAP_ROOT_DIR (READ|EXEC) + exec-only dir on slot 3.
    let mut caps = CapabilityTable::with_console_write();
    caps.insert_at(
        CAP_ROOT_DIR,
        Capability {
            resource: Resource::Directory(fs::static_dir(&TEST_ROOT)),
            rights: Rights::READ.union(Rights::EXEC),
        },
    );
    caps.insert_at(
        3,
        Capability {
            resource: Resource::Directory(fs::static_dir(&TEST_ROOT)),
            rights: Rights::EXEC,
        },
    );
    let p_full = process::spawn_wasm(fs_test.name, fs_test.data, caps).expect("spawn fs_test full");
    assert_eq!(process::wait(p_full), ExitStatus::Exited(0));

    // Run 2: without CAP_ROOT_DIR, every top-level fs call must return BadDescriptor.
    let p_noroot = process::spawn_wasm(
        fs_test.name,
        fs_test.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn fs_test no-root");
    assert_eq!(process::wait(p_noroot), ExitStatus::Exited(0));

    assert_eq!(
        FRAMES.lock().free_count(),
        frames_before,
        "frames leaked after wasm_fs"
    );
    assert_eq!(heap::stats(), heap_before, "heap leaked after wasm_fs");
    println!("test=wasm_fs: SDK fs/io APIs, traversal, handle closing, and caps verified");
}

/// Boots the interactive `sh.wasm` shell with console read+write capability
/// and waits for it to exit cleanly (`scripts/test.sh` types `ping` + `exit`).
fn wasm_shell() {
    let sh = fs::find("sh.wasm").expect("sh.wasm missing");
    let pid = process::spawn_wasm(
        sh.name,
        sh.data,
        CapabilityTable::with_console_rw().with_fs_root(),
    )
    .expect("spawn sh.wasm");
    assert_eq!(process::wait(pid), ExitStatus::Exited(0));
    println!("test=shell: sh.wasm exited cleanly");
}

/// Exercises the FAT16 and FAT32 read-write adapter directly from EL1:
/// - FAT16 (1 sector/cluster), FAT16 (2 sectors/cluster), and FAT32 (1 sector/cluster)
/// - Multi-cluster reads/writes, sparse gap zeroing, truncate (shrink/grow/zero)
/// - Nested subdirectories, multi-sector directory growth, non-empty rmdir refusal
/// - 8.3 short-name validation and case-insensitive lookup
/// - Stale handle detection after unlink + slot reuse
/// - MBR partition-table auto-detection, FAT12 rejection, read-only enforcement
/// - FAT mirror consistency (FAT1 == FAT2), zero cluster leaks, zero heap leaks
fn fat_kernel() {
    use crate::fs::block::{BlockDevice, RamDisk, SECTOR_SIZE};
    use crate::fs::fat::{FatError, FatFs, FatType, format_fat};
    use crate::fs::{DirNode, FsError, Node};

    fn exercise_volume(fat_type: FatType, sectors: u64, expected_spc: u32) {
        let mut disk = RamDisk::new(sectors);
        format_fat(&mut disk, fat_type, b"TESTDISK   ").expect("format_fat failed");
        assert!(
            disk.allocated_sectors() <= 16,
            "sparse ramdisk allocated too many sectors on format: {}",
            disk.allocated_sectors()
        );
        let fat = FatFs::mount(Box::new(disk)).expect("FatFs::mount failed");
        assert_eq!(fat.fat_type(), fat_type);
        assert_eq!(fat.cluster_size(), expected_spc * SECTOR_SIZE as u32);
        assert!(fat.cluster_count() >= 4085);

        let free_before = fat.free_cluster_count().expect("free_cluster_count");
        let root = fat.root_dir();

        // Invalid 8.3 names must be rejected.
        for bad in [
            "",
            ".",
            "..",
            "toolongname.txt",
            "prog.wasm",
            "a.b.c",
            "has space.txt",
            ".dot",
            "trail.",
        ] {
            assert_eq!(
                root.create_file(bad).err(),
                Some(FsError::InvalidName),
                "expected InvalidName for {bad:?}"
            );
        }

        // Create, write, case-insensitive lookup, read back.
        let f = root.create_file("hello.txt").expect("create hello.txt");
        assert_eq!(root.create_file("HELLO.TXT").err(), Some(FsError::AlreadyExists));
        assert_eq!(f.write_at(0, b"hello FAT!").expect("write"), 10);
        assert_eq!(f.size().expect("size"), 10);

        let Node::File(f2) = root.open("HeLLo.TxT").expect("case-insensitive open") else {
            panic!("expected file");
        };
        let mut buf = [0u8; 32];
        let n = f2.read_at(0, &mut buf).expect("read");
        assert_eq!(&buf[..n], b"hello FAT!");
        assert_eq!(f2.read_at(10, &mut buf).expect("eof read"), 0);
        drop((f, f2));

        // Multi-cluster file write, offset read, shrink/grow/zero truncate.
        let big = root.create_file("big.bin").expect("create big.bin");
        let big_len = (fat.cluster_size() as usize) * 5 + 333;
        let mut pattern = Vec::with_capacity(big_len);
        for i in 0..big_len {
            pattern.push(((i * 41 + 19) & 0xff) as u8);
        }
        assert_eq!(big.write_at(0, &pattern).expect("write big"), big_len);
        assert_eq!(big.size().expect("big size") as usize, big_len);
        let mut readback = alloc::vec![0u8; big_len];
        let mut off = 0;
        while off < big_len {
            let chunk = (big_len - off).min(777);
            let got = big.read_at(off, &mut readback[off..off + chunk]).expect("chunk read");
            assert_eq!(got, chunk);
            off += got;
        }
        assert_eq!(readback, pattern);

        // Shrink truncate, verify contents + cluster reclamation.
        let free_with_big = fat.free_cluster_count().expect("free_with_big");
        assert!(free_with_big < free_before);
        big.truncate(100).expect("truncate shrink");
        assert_eq!(big.size().expect("size after shrink"), 100);
        let mut head = [0u8; 100];
        assert_eq!(big.read_at(0, &mut head).expect("read head"), 100);
        assert_eq!(&head[..], &pattern[..100]);
        assert!(fat.free_cluster_count().expect("free after shrink") > free_with_big);

        // Extend truncate must zero-fill newly extended region.
        let ext_len = fat.cluster_size() + 200;
        big.truncate(ext_len).expect("truncate extend");
        assert_eq!(big.size().expect("size after extend"), ext_len);
        let mut ext_buf = alloc::vec![0xAAu8; ext_len as usize];
        assert_eq!(big.read_at(0, &mut ext_buf).expect("read ext") as u32, ext_len);
        assert_eq!(&ext_buf[..100], &pattern[..100]);
        assert!(ext_buf[100..].iter().all(|&b| b == 0), "extend did not zero-fill");

        // Truncate to 0 releases every cluster of the file.
        big.truncate(0).expect("truncate zero");
        assert_eq!(big.size().expect("size zero"), 0);
        drop(big);

        // Sparse write past EOF zeroes gap inside old cluster and across new clusters.
        let gap = root.create_file("gap.dat").expect("create gap.dat");
        assert_eq!(gap.write_at(0, b"AB").expect("write gap head"), 2);
        let far = fat.cluster_size() as usize + 123;
        assert_eq!(gap.write_at(far, b"CD").expect("write gap tail"), 2);
        let mut gap_buf = alloc::vec![0x55u8; far + 2];
        assert_eq!(gap.read_at(0, &mut gap_buf).expect("read gap"), far + 2);
        assert_eq!(&gap_buf[..2], b"AB");
        assert!(gap_buf[2..far].iter().all(|&b| b == 0), "sparse gap not zeroed");
        assert_eq!(&gap_buf[far..far + 2], b"CD");
        drop(gap);

        // Nested subdirectories + multi-sector directory growth (> 16 entries).
        root.create_dir("docs").expect("mkdir docs");
        let Node::Directory(docs) = root.open("DOCS").expect("open DOCS") else {
            panic!("expected dir");
        };
        docs.create_dir("deep").expect("mkdir deep");
        let Node::Directory(deep) = docs.open("deep").expect("open deep") else {
            panic!("expected dir");
        };
        for i in 0..24u32 {
            let name = format!("f{i}.txt");
            let file = deep.create_file(&name).expect("create in deep");
            let payload = format!("item-{i}");
            assert_eq!(file.write_at(0, payload.as_bytes()).expect("write deep"), payload.len());
        }
        assert_eq!(deep.entry_count().expect("deep count"), 24);
        assert_eq!(docs.remove("deep").err(), Some(FsError::NotEmpty));

        // Verify listing exposes no `.` or `..` entries.
        let mut seen = 0u32;
        while let Some(info) = deep.readdir(seen as usize).expect("readdir deep") {
            assert!(info.name != "." && info.name != "..");
            seen += 1;
        }
        assert_eq!(seen, 24);

        // Clean up deep files and subdirectories.
        for i in 0..24u32 {
            let name = format!("f{i}.txt");
            deep.remove(&name).expect("remove in deep");
        }
        assert_eq!(deep.entry_count().expect("deep empty"), 0);
        drop(deep);
        docs.remove("deep").expect("rmdir deep");
        drop(docs);
        root.remove("docs").expect("rmdir docs");

        // Stale file handle protection across unlink and slot reuse.
        let stale = root.create_file("temp.txt").expect("create temp.txt");
        assert_eq!(stale.write_at(0, b"secret").expect("write temp"), 6);
        root.remove("temp.txt").expect("remove temp.txt");
        assert_eq!(stale.read_at(0, &mut buf).err(), Some(FsError::NotFound));
        let reused = root.create_file("other.txt").expect("create other.txt");
        assert_eq!(reused.write_at(0, b"public").expect("write other"), 6);
        assert_eq!(stale.read_at(0, &mut buf).err(), Some(FsError::NotFound));
        drop((stale, reused));

        // Remove remaining files and verify zero cluster leaks and intact FAT mirrors.
        root.remove("hello.txt").expect("rm hello.txt");
        root.remove("big.bin").expect("rm big.bin");
        root.remove("gap.dat").expect("rm gap.dat");
        root.remove("other.txt").expect("rm other.txt");
        assert_eq!(root.entry_count().expect("root empty"), 0);
        assert_eq!(
            fat.free_cluster_count().expect("free_after"),
            free_before,
            "clusters leaked on {fat_type:?}"
        );
        fat.verify_fat_mirrors()
            .expect("FAT1 and FAT2 diverged");
    }

    let heap_before = heap::stats();

    // 1. FAT16 with 1 sector/cluster (4 MiB), FAT16 with 2 sectors/cluster (64 MiB),
    //    and FAT32 with 1 sector/cluster (~34 MiB).
    exercise_volume(FatType::Fat16, 8192, 1);
    exercise_volume(FatType::Fat16, 131_072, 2);
    exercise_volume(FatType::Fat32, 70_000, 1);

    // 2. MBR partition-table detection: mount a FAT16 partition starting at LBA 64.
    {
        const PART_LBA: u64 = 64;
        const PART_SECS: u64 = 8192;
        let mut part_disk = RamDisk::new(PART_SECS);
        format_fat(&mut part_disk, FatType::Fat16, b"MBRPART    ").expect("format mbr part");

        let mut mbr_disk = RamDisk::new(PART_LBA + PART_SECS);
        let mut mbr = [0u8; SECTOR_SIZE];
        mbr[446 + 4] = 0x06; // FAT16B partition type
        mbr[446 + 8..446 + 12].copy_from_slice(&(PART_LBA as u32).to_le_bytes());
        mbr[446 + 12..446 + 16].copy_from_slice(&(PART_SECS as u32).to_le_bytes());
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        mbr_disk.write_sector(0, &mbr).expect("write mbr");

        let mut sec = [0u8; SECTOR_SIZE];
        for lba in 0..PART_SECS {
            part_disk.read_sector(lba, &mut sec).expect("read part");
            if sec.iter().any(|&b| b != 0) {
                mbr_disk
                    .write_sector(PART_LBA + lba, &sec)
                    .expect("copy part");
            }
        }

        let fat = FatFs::mount(Box::new(mbr_disk)).expect("mount MBR FAT16");
        assert_eq!(fat.fat_type(), FatType::Fat16);
        let root = fat.root_dir();
        let f = root.create_file("mbr.txt").expect("create on mbr");
        assert_eq!(f.write_at(0, b"mbr-ok").expect("write mbr"), 6);
        let mut out = [0u8; 6];
        assert_eq!(f.read_at(0, &mut out).expect("read mbr"), 6);
        assert_eq!(&out, b"mbr-ok");
    }

    // 3. Reject empty/invalid BPB, FAT12 volume, and enforce read-only mode.
    {
        let empty = RamDisk::from_bytes(&[0u8; SECTOR_SIZE * 4]);
        assert_eq!(FatFs::mount(Box::new(empty)).err(), Some(FatError::InvalidBpb));

        // Craft a minimal FAT12 BPB (< 4085 clusters) and confirm UnsupportedFat12.
        let mut fat12_img = alloc::vec![0u8; SECTOR_SIZE * 64];
        fat12_img[11..13].copy_from_slice(&(SECTOR_SIZE as u16).to_le_bytes());
        fat12_img[13] = 1; // 1 sector/cluster
        fat12_img[14..16].copy_from_slice(&1u16.to_le_bytes()); // reserved = 1
        fat12_img[16] = 2; // 2 FATs
        fat12_img[17..19].copy_from_slice(&16u16.to_le_bytes()); // 16 root entries
        fat12_img[19..21].copy_from_slice(&64u16.to_le_bytes()); // 64 sectors total
        fat12_img[22..24].copy_from_slice(&1u16.to_le_bytes()); // 1 sector/FAT
        fat12_img[510] = 0x55;
        fat12_img[511] = 0xAA;
        let fat12_disk = RamDisk::from_bytes(&fat12_img);
        assert_eq!(
            FatFs::mount(Box::new(fat12_disk)).err(),
            Some(FatError::UnsupportedFat12)
        );

        // Read-only RamDisk + FatFs::mount_with_mode enforces ReadOnly.
        let mut ro_disk = RamDisk::new(8192);
        format_fat(&mut ro_disk, FatType::Fat16, b"READONLY   ").expect("format ro");
        ro_disk.set_read_only(true);
        let ro_fat = FatFs::mount_with_mode(Box::new(ro_disk), true).expect("mount ro");
        let ro_root: alloc::sync::Arc<dyn DirNode> = ro_fat.root_dir();
        assert!(!ro_root.writable());
        assert_eq!(ro_root.create_file("x.txt").err(), Some(FsError::ReadOnly));
        assert_eq!(ro_root.create_dir("d").err(), Some(FsError::ReadOnly));
    }

    assert_eq!(heap::stats(), heap_before, "heap leaked after fat_kernel");
    println!(
        "test=fat_kernel: FAT16/FAT32 read-write, multi-cluster, truncate, MBR, mirrors, and zero leaks verified"
    );
}

/// Exercises the FAT adapter from EL0 WASM (`fat_test.wasm`) through the
/// capability-gated VFS syscalls (`pwrite`, `create`, `mkdir`, `unlink`,
/// `truncate`, `spawn`), verifying capability attenuation, read-only static
/// layer refusal (`EROFS`), FAT mirror integrity, and zero frame/heap leaks.
fn wasm_fat() {
    use crate::fs::block::RamDisk;
    use crate::fs::fat::{FatFs, FatType, format_fat};
    use crate::process::CAP_ROOT_DIR;

    let fat_test = fixtures::file("fat_test.wasm");
    let hello = fs::find("hello.wasm").expect("hello.wasm missing");

    // Warm up shared `wasmrt` frames and process Vec capacities.
    let warm = process::spawn_wasm(
        hello.name,
        hello.data,
        CapabilityTable::with_console_write(),
    )
    .expect("spawn warmup hello.wasm");
    assert_eq!(process::wait(warm), ExitStatus::Exited(0));

    let frames_before = FRAMES.lock().free_count();
    let heap_before = heap::stats();

    {
        let mut disk = RamDisk::new(8192);
        format_fat(&mut disk, FatType::Fat16, b"EL0FAT     ").expect("format EL0 FAT16");
        let fat = FatFs::mount(Box::new(disk)).expect("mount EL0 FAT16");
        let fat_root = fat.root_dir();

        // Seed `hello.was` (8.3 name) so `fat_test.wasm` can spawn it directly from FAT.
        let exe_file = fat_root
            .create_file("hello.was")
            .expect("create hello.was on FAT");
        assert_eq!(
            exe_file.write_at(0, hello.data).expect("write hello.was"),
            hello.data.len()
        );
        drop(exe_file);

        let mut caps = CapabilityTable::with_console_write();
        caps.insert_at(
            CAP_ROOT_DIR,
            Capability {
                resource: Resource::Directory(alloc::sync::Arc::clone(&fat_root)),
                rights: Rights::READ.union(Rights::WRITE).union(Rights::EXEC),
            },
        );
        // Same FAT root attenuated to READ-only on slot 3.
        caps.insert_at(
            3,
            Capability {
                resource: Resource::Directory(fat_root),
                rights: Rights::READ,
            },
        );
        // Static read-only root given WRITE cap on slot 4: must fail with EROFS.
        caps.insert_at(
            4,
            Capability {
                resource: Resource::Directory(fs::static_dir(&fs::ROOT_DIRECTORY)),
                rights: Rights::READ.union(Rights::WRITE),
            },
        );

        let pid =
            process::spawn_wasm(fat_test.name, fat_test.data, caps).expect("spawn fat_test.wasm");
        assert_eq!(
            process::wait(pid),
            ExitStatus::Exited(0),
            "fat_test.wasm failed"
        );
        fat.verify_fat_mirrors()
            .expect("FAT mirrors diverged after EL0 test");
    }

    assert_eq!(
        FRAMES.lock().free_count(),
        frames_before,
        "frames leaked after wasm_fat"
    );
    assert_eq!(heap::stats(), heap_before, "heap leaked after wasm_fat");
    println!("test=wasm_fat: EL0 FAT read/write/mkdir/unlink/truncate/spawn and caps verified");
}
