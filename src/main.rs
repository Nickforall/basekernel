//! basekernel: a hobby kernel for AArch64 on QEMU `virt`.
//!
//! Boot starts in src/arch/boot.S, which sets up EL1, turns the MMU on,
//! moves to the upper half of the address space, sets up a stack, the
//! exception vectors and BSS, then calls `kmain` here.

#![no_std]
#![no_main]

// Box, Vec, String and friends, backed by mm::heap.
extern crate alloc;

// First, so its print!/println! macros are visible in the modules below.
#[macro_use]
mod console;

mod arch;
mod drivers;
mod dtb;
mod fs;
mod interrupts;
mod mm;
mod platform;
mod process;
mod sched;
mod selftest;
mod sync;
mod syscall;
mod user;

use arch::{daif, semihosting};
use core::fmt::Write;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};
use drivers::timer;

/// QEMU's exit status after a kernel panic. Rust programs use the same code.
const EXIT_PANIC: u32 = 101;

/// The Rust entry point, called from boot.S on core 0 at EL1 with IRQs
/// masked, the MMU on and the kernel running at its upper-half address, on
/// boot.S's temporary translation tables. `entry_el` is the exception level
/// QEMU started the kernel at.
#[unsafe(no_mangle)]
pub extern "C" fn kmain(entry_el: u64) -> ! {
    console::init();
    println!("basekernel: entered at EL{entry_el}");
    println!("Hello from EL{}", arch::sysreg::current_el());

    mm::init();
    // From here on, this code is the "boot" thread. The timer, started next,
    // preempts it like any other thread.
    sched::init();
    interrupts::init();
    println!(
        "timer: counter at {} Hz, ticking at {} Hz",
        timer::counter_hz(),
        timer::TICK_HZ
    );

    // Under scripts/test.sh: run the requested test, then end QEMU.
    if selftest::run_requested() {
        semihosting::exit(0);
    }

    // A normal boot launches the interactive EL0 WASM shell.
    let sh = fs::find("sh.wasm").expect("sh.wasm missing from built-in FS");
    let pid = process::spawn_wasm(
        sh.name,
        sh.data,
        process::CapabilityTable::with_console_rw().with_fs_root(),
    )
    .expect("failed to spawn sh.wasm");
    let _ = process::wait(pid);
    semihosting::exit(0)
}

/// The kernel's main loop: sleeps until each new second of uptime starts,
/// and prints it. With `Some(n)` it returns once the uptime reaches n
/// seconds; with `None` it never returns.
pub fn main_loop(stop_after_seconds: Option<u64>) {
    let mut seconds = timer::ticks() / timer::TICK_HZ;
    loop {
        seconds += 1;
        sched::sleep_until(seconds * timer::TICK_HZ);
        println!("uptime {seconds}s");
        if stop_after_seconds.is_some_and(|n| seconds >= n) {
            return;
        }
    }
}

/// Prints the panic message with its source location, then ends QEMU with
/// `EXIT_PANIC`.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // Stop interrupt handlers from printing into the middle of the report.
    daif::mask_irq();

    // A panic while printing a panic would recurse; just stop instead.
    static PANICKING: AtomicBool = AtomicBool::new(false);
    if PANICKING.swap(true, Ordering::Relaxed) {
        semihosting::exit(EXIT_PANIC);
    }

    // Not the locked console: the panic may have hit while it was held.
    let mut out = console::unlocked();
    let _ = write!(out, "\nPANIC");
    if let Some(location) = info.location() {
        let _ = write!(
            out,
            " at {}:{}:{}",
            location.file(),
            location.line(),
            location.column()
        );
    }
    let _ = writeln!(out, ": {}", info.message());

    semihosting::exit(EXIT_PANIC)
}
