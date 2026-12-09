//! PL011 UART driver.
//!
//! Register names and bits follow the Arm PrimeCell UART (PL011) Technical
//! Reference Manual, DDI 0183.

use super::mmio::Reg;
use core::fmt;
use core::hint::spin_loop;

// Register offsets from the base address. All registers are 32 bits wide.
const DR: usize = 0x000; // UARTDR: data
const FR: usize = 0x018; // UARTFR: flags
const IBRD: usize = 0x024; // UARTIBRD: integer part of the baud divisor
const FBRD: usize = 0x028; // UARTFBRD: fractional part of the baud divisor
const LCR_H: usize = 0x02c; // UARTLCR_H: line control
const CR: usize = 0x030; // UARTCR: control
const IMSC: usize = 0x038; // UARTIMSC: interrupt mask
const ICR: usize = 0x044; // UARTICR: interrupt clear

const FR_BUSY: u32 = 1 << 3; // a character is still being sent
const FR_RXFE: u32 = 1 << 4; // receive FIFO empty
const FR_TXFF: u32 = 1 << 5; // transmit FIFO full

// Interrupt bits, the same in UARTIMSC (enable) and UARTICR (clear).
const INT_RX: u32 = 1 << 4; // receive FIFO reached its trigger level
const INT_RT: u32 = 1 << 6; // receive timeout: data waiting, nothing more arriving

const LCR_H_FEN: u32 = 1 << 4; // FIFOs enabled
const LCR_H_WLEN_8: u32 = 0b11 << 5; // 8 data bits

const CR_UARTEN: u32 = 1 << 0; // UART enabled
const CR_TXE: u32 = 1 << 8; // transmitter enabled
const CR_RXE: u32 = 1 << 9; // receiver enabled

const ICR_ALL: u32 = 0x7ff; // every interrupt source

pub struct Pl011 {
    base: usize,
}

impl Pl011 {
    /// # Safety
    /// `base` must be the address of a PL011's registers, and they must stay
    /// accessible as device memory while this value is used.
    pub const unsafe fn new(base: usize) -> Self {
        Self { base }
    }

    fn reg(&self, offset: usize) -> Reg<u32> {
        // SAFETY: `new`'s contract makes `base` a PL011, and every offset used
        // in this file is one of its 32-bit registers.
        unsafe { Reg::new(self.base + offset) }
    }

    /// Sets up the UART for 8 data bits, no parity, 1 stop bit at `baud`,
    /// using the sequence in the TRM's description of UARTCR.
    pub fn init(&mut self, clock_hz: u32, baud: u32) {
        // Disable the UART while it is reprogrammed, and let any character
        // being sent finish.
        self.reg(CR).write(0);
        while self.reg(FR).read() & FR_BUSY != 0 {
            spin_loop();
        }

        // Turning the FIFOs off (FEN = 0) flushes the transmit FIFO.
        self.reg(LCR_H).write(0);

        // Baud divisor = clock / (16 * baud), as a fixed-point number with a
        // 6-bit fraction. Multiplying by 64 for the fraction makes that
        // clock * 4 / baud, and adding baud / 2 first rounds it.
        // 24 MHz at 115200 baud: 833 = 13 * 64 + 1, so IBRD = 13, FBRD = 1.
        let divisor = (4 * clock_hz as u64 + baud as u64 / 2) / baud as u64;
        self.reg(IBRD).write((divisor >> 6) as u32);
        self.reg(FBRD).write((divisor & 0x3f) as u32);

        // IBRD, FBRD and LCR_H are latched together when LCR_H is written, so
        // LCR_H must come last.
        self.reg(LCR_H).write(LCR_H_WLEN_8 | LCR_H_FEN);

        // No interrupts yet; clear any that are pending.
        self.reg(IMSC).write(0);
        self.reg(ICR).write(ICR_ALL);

        self.reg(CR).write(CR_UARTEN | CR_TXE | CR_RXE);
    }

    /// Raises the UART's interrupt when input arrives. It takes both sources:
    /// RX fires once the receive FIFO fills to its trigger level (half full
    /// by default), RT when fewer characters wait but no more arrive, as
    /// after a single key press.
    pub fn enable_receive_interrupts(&mut self) {
        self.reg(IMSC).write(INT_RX | INT_RT);
    }

    /// Clears the receive interrupts, once the FIFO has been drained.
    pub fn clear_receive_interrupts(&mut self) {
        self.reg(ICR).write(INT_RX | INT_RT);
    }

    /// Takes the next byte from the receive FIFO, or `None` if it is empty.
    pub fn read_byte(&mut self) -> Option<u8> {
        if self.reg(FR).read() & FR_RXFE != 0 {
            return None;
        }
        // Bits [7:0] are the byte. Bits [11:8] are error flags for it
        // (overrun, break, parity, framing), ignored here.
        Some(self.reg(DR).read() as u8)
    }

    /// Waits for room in the transmit FIFO, then queues `byte`.
    pub fn write_byte(&mut self, byte: u8) {
        while self.reg(FR).read() & FR_TXFF != 0 {
            spin_loop();
        }
        self.reg(DR).write(byte as u32);
    }
}

impl fmt::Write for Pl011 {
    /// Sends `s`, turning each `\n` into `\r\n`: a terminal needs the carriage
    /// return to go back to column 0.
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            if byte == b'\n' {
                self.write_byte(b'\r');
            }
            self.write_byte(byte);
        }
        Ok(())
    }
}
