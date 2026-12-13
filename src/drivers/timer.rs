//! The kernel clock: the ARM generic timer's EL1 physical timer, ticking at
//! `TICK_HZ`.
//!
//! The system counter, CNTPCT_EL0, counts up at CNTFRQ_EL0 per second. The
//! timer raises its interrupt (ID 30) while it is enabled in CNTP_CTL_EL0 and
//! the counter has reached CNTP_CVAL_EL0. Each tick moves the compare value
//! exactly one interval past the previous one. A late handler therefore
//! doesn't make the clock drift; if ticks are missed, the timer fires again
//! at once to catch up.

use crate::arch::sysreg::*;
use core::sync::atomic::{AtomicU64, Ordering};

/// Timer interrupts per second.
pub const TICK_HZ: u64 = 100;

/// Ticks since `init`.
static TICKS: AtomicU64 = AtomicU64::new(0);

/// Counter increments between ticks.
fn interval() -> u64 {
    cntfrq_el0() / TICK_HZ
}

/// Starts ticking. The first tick comes one interval from now.
pub fn init() {
    set_cntp_cval_el0(cntpct_el0() + interval());
    set_cntp_ctl_el0(CNTP_CTL_ENABLE);
}

/// Called from the IRQ handler for the timer interrupt. Returns whether it
/// was a tick.
pub fn handle_interrupt() -> bool {
    // ISTATUS says the deadline has really passed. Ignore an interrupt
    // without it, for example one still in flight after the previous tick
    // moved the deadline.
    if cntp_ctl_el0() & CNTP_CTL_ISTATUS == 0 {
        return false;
    }
    TICKS.fetch_add(1, Ordering::Relaxed);
    // Set the next deadline. That also lowers the timer's interrupt line,
    // which must happen before the GIC is told the interrupt is done, or it
    // would fire again at once. The ISB in set_cntp_cval_el0 sees to that.
    set_cntp_cval_el0(cntp_cval_el0() + interval());
    true
}

/// Ticks since `init`.
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// The tick counter itself, for code that must read it without a function
/// call (the preemption test's assembly loop).
#[cfg(feature = "selftest")]
pub fn tick_counter() -> &'static AtomicU64 {
    &TICKS
}

/// The counter's frequency in Hz.
pub fn counter_hz() -> u64 {
    cntfrq_el0()
}
