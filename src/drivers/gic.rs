//! GICv2 interrupt controller.
//!
//! Register names follow the Arm Generic Interrupt Controller Architecture
//! Specification v2 (IHI 0048B). The GIC has two parts:
//! - The distributor (GICD_*), shared by all cores, decides which interrupts
//!   are enabled, their priority, and which core each one goes to.
//! - The CPU interface (GICC_*), one per core, is how a core takes an
//!   interrupt: read GICC_IAR to acknowledge it and learn its ID, handle it,
//!   then write the same value to GICC_EOIR to say it is done.
//!
//! QEMU's `virt` GIC has no Security Extensions, so all interrupts start in
//! Group 0, and the CPU interface signals Group 0 as IRQ (not FIQ) unless
//! GICC_CTLR.FIQEn is set.
//!
//! `Gic` needs no lock. The enable registers are write-1-to-set, and
//! priorities and targets are written one byte per interrupt, so writes
//! never race through a read-modify-write. The CPU interface is banked:
//! each core sees its own copy at the same address.

use super::mmio::Reg;

// Distributor registers, as offsets from GICD_BASE.
const GICD_CTLR: usize = 0x000; // control
const GICD_ISENABLER: usize = 0x100; // + 4 * (id / 32): write 1 to enable
const GICD_IPRIORITYR: usize = 0x400; // + id: one byte per interrupt
const GICD_ITARGETSR: usize = 0x800; // + id: one byte per interrupt

// CPU interface registers, as offsets from GICC_BASE.
const GICC_CTLR: usize = 0x000; // control
const GICC_PMR: usize = 0x004; // priority mask
const GICC_IAR: usize = 0x00c; // interrupt acknowledge
const GICC_EOIR: usize = 0x010; // end of interrupt

/// GICD_CTLR and GICC_CTLR bit 0: forward Group 0 interrupts.
const CTLR_ENABLE_GRP0: u32 = 1 << 0;
/// GICC_IAR bits [9:0]: the interrupt ID.
const IAR_ID_MASK: u32 = 0x3ff;
/// The ID GICC_IAR returns when nothing is pending after all.
pub const SPURIOUS: u32 = 1023;
/// IDs 0–15 are SGIs (software-generated) and 16–31 PPIs (private to each
/// core); both always go to their own core. Shared interrupts (SPIs) start
/// here and need a target.
const FIRST_SPI: u32 = 32;

pub struct Gic {
    dist: usize,
    cpu: usize,
}

impl Gic {
    /// # Safety
    /// `dist` and `cpu` must be the addresses of a GICv2's distributor and
    /// CPU interface, reachable as device memory while this value is used.
    pub const unsafe fn new(dist: usize, cpu: usize) -> Self {
        Self { dist, cpu }
    }

    fn dist32(&self, offset: usize) -> Reg<u32> {
        // SAFETY: `new`'s contract makes `dist` a GICv2 distributor, and
        // every offset used in this file is one of its 32-bit registers.
        unsafe { Reg::new(self.dist + offset) }
    }

    fn dist8(&self, offset: usize) -> Reg<u8> {
        // SAFETY: as for `dist32`; the priority and target registers allow
        // byte access, one byte per interrupt.
        unsafe { Reg::new(self.dist + offset) }
    }

    fn cpu32(&self, offset: usize) -> Reg<u32> {
        // SAFETY: as for `dist32`, for the CPU interface.
        unsafe { Reg::new(self.cpu + offset) }
    }

    /// Turns on the distributor and this core's CPU interface. Interrupts
    /// reach the core only once each is enabled with `enable`.
    pub fn init(&self) {
        // An interrupt is signalled only if its priority value is below
        // GICC_PMR. 0xff lets every priority through.
        self.cpu32(GICC_PMR).write(0xff);
        self.cpu32(GICC_CTLR).write(CTLR_ENABLE_GRP0);
        self.dist32(GICD_CTLR).write(CTLR_ENABLE_GRP0);
    }

    /// Enables interrupt `id` at `priority` (lower is more urgent), sent to
    /// core 0.
    pub fn enable(&self, id: u32, priority: u8) {
        let id = id as usize;
        self.dist8(GICD_IPRIORITYR + id).write(priority);
        if id >= FIRST_SPI as usize {
            self.dist8(GICD_ITARGETSR + id).write(1 << 0); // bit n = core n
        }
        self.dist32(GICD_ISENABLER + 4 * (id / 32))
            .write(1 << (id % 32));
    }

    /// Acknowledges the most urgent pending interrupt and returns the raw
    /// GICC_IAR value. The interrupt stays active until that value is passed
    /// to `end_of_interrupt`.
    pub fn acknowledge(&self) -> u32 {
        self.cpu32(GICC_IAR).read()
    }

    /// The interrupt ID in a GICC_IAR value.
    pub fn interrupt_id(iar: u32) -> u32 {
        iar & IAR_ID_MASK
    }

    /// Tells the GIC that the interrupt `acknowledge` returned is handled.
    pub fn end_of_interrupt(&self, iar: u32) {
        self.cpu32(GICC_EOIR).write(iar);
    }
}
