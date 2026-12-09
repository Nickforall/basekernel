//! Interrupt setup and dispatch.
//!
//! An IRQ travels from a device to the GIC, which forwards it to the CPU as
//! an IRQ exception: vector slot 5, which calls `handle_irq` here.

use crate::arch::daif;
use crate::arch::trap::TrapFrame;
use crate::console;
use crate::drivers::gic::{self, Gic};
use crate::drivers::timer;
use crate::mm::phys_to_virt;
use crate::platform::{GICC_BASE, GICD_BASE, TIMER_IRQ, UART0_IRQ};
use crate::sched;

static GIC: Gic = {
    // SAFETY: these are the GICv2 distributor and CPU interface on QEMU virt.
    // Both boot.S's tables and the kernel's map them at phys_to_virt as
    // device memory.
    unsafe { Gic::new(phys_to_virt(GICD_BASE), phys_to_virt(GICC_BASE)) }
};

/// Priority for every interrupt we use. They all have the same urgency, and
/// a handler always runs to completion before the next IRQ is taken.
const PRIORITY: u8 = 0x80;

/// Configures the GIC, starts the timer, turns on UART input, and finally
/// unmasks IRQs on this core.
pub fn init() {
    GIC.init();
    GIC.enable(TIMER_IRQ, PRIORITY);
    GIC.enable(UART0_IRQ, PRIORITY);
    timer::init();
    console::enable_input();
    daif::unmask_irq();
}

/// Called by vectors.S for an IRQ taken while the kernel runs (slot 5), with
/// IRQs masked by the exception entry. ERET will unmask them again by
/// restoring SPSR_EL1.
#[unsafe(no_mangle)]
extern "C" fn handle_irq(_frame: &mut TrapFrame, _slot: u64) {
    let iar = GIC.acknowledge();
    let mut ticked = false;
    match Gic::interrupt_id(iar) {
        // The interrupt went away before we acknowledged it. A spurious ID
        // must not be written back to GICC_EOIR.
        gic::SPURIOUS => return,
        TIMER_IRQ => ticked = timer::handle_interrupt(),
        UART0_IRQ => console::handle_receive_interrupt(),
        id => panic!("unexpected interrupt {id}"),
    }
    GIC.end_of_interrupt(iar);

    // Only after the EOI: this may switch to another thread, and this one
    // finishes the handler only when it is switched back in. Until the EOI,
    // the GIC would hold back every interrupt of this priority, including
    // the next tick.
    if ticked {
        sched::on_tick();
    }
}
