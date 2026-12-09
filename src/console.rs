//! The kernel console on UART0, and the `print!` and `println!` macros.

use crate::drivers::uart::Pl011;
use crate::mm::phys_to_virt;
use crate::platform::{UART0_BASE, UART0_CLOCK_HZ};
use crate::sync::SpinLock;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};

const BAUD: u32 = 115_200;

/// Set when Enter arrives. Lets test=echo stop after one line.
static ENTER_PRESSED: AtomicBool = AtomicBool::new(false);

static CONSOLE: SpinLock<Pl011> = SpinLock::new(
    // SAFETY: UART0_BASE is the PL011 on QEMU virt. Both boot.S's tables and
    // the kernel's map its registers at phys_to_virt as device memory.
    unsafe { Pl011::new(phys_to_virt(UART0_BASE)) },
);

/// Sets up the UART. Call before printing: before this, the PL011 is still
/// disabled from reset.
pub fn init() {
    CONSOLE.lock().init(UART0_CLOCK_HZ, BAUD);
}

/// Makes the UART raise its interrupt when a key is pressed. It reaches the
/// CPU once the GIC forwards UART0_IRQ and IRQs are unmasked.
pub fn enable_input() {
    CONSOLE.lock().enable_receive_interrupts();
}

/// Called from the IRQ handler for UART0_IRQ: echoes everything waiting in
/// the receive FIFO back to the terminal.
pub fn handle_receive_interrupt() {
    let mut uart = CONSOLE.lock();
    while let Some(byte) = uart.read_byte() {
        match byte {
            // Enter sends a carriage return. Echo a newline, which
            // write_str turns into "\r\n".
            b'\r' => {
                let _ = uart.write_str("\n");
                ENTER_PRESSED.store(true, Ordering::Relaxed);
            }
            // Backspace sends DEL (0x7f). Step back, blank the character,
            // and step back again.
            0x7f => {
                let _ = uart.write_str("\x08 \x08");
            }
            _ => uart.write_byte(byte),
        }
    }
    uart.clear_receive_interrupts();
}

/// Whether Enter was pressed since the last call.
pub fn take_enter_pressed() -> bool {
    ENTER_PRESSED.swap(false, Ordering::Relaxed)
}

/// A writer to UART0 that does not take the console lock.
///
/// For the panic handler and exception reports. They can run while this core
/// already holds the lock (a fault in the middle of a `println!`), and taking
/// it again there would deadlock and hide the report. The cost is that the
/// output may interleave with a half-printed line.
pub fn unlocked() -> Pl011 {
    // SAFETY: as for CONSOLE. A second handle to the UART can only
    // interleave output.
    unsafe { Pl011::new(phys_to_virt(UART0_BASE)) }
}

/// Used by `print!`. Holding the lock for the whole message keeps messages
/// from different callers from interleaving.
pub fn _print(args: fmt::Arguments) {
    // Pl011's write_str never fails, so neither does this.
    let _ = CONSOLE.lock().write_fmt(args);
}

/// Writes raw bytes to UART0 under the console lock, turning `\n` into `\r\n`
/// for terminals. Used by the `write` syscall on a console capability.
pub fn write_bytes(bytes: &[u8]) {
    let mut uart = CONSOLE.lock();
    for &byte in bytes {
        if byte == b'\n' {
            uart.write_byte(b'\r');
        }
        uart.write_byte(byte);
    }
}

macro_rules! print {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!($($arg)*))
    };
}

macro_rules! println {
    () => {
        print!("\n")
    };
    ($($arg:tt)*) => {
        print!("{}\n", format_args!($($arg)*))
    };
}
