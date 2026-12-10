//! Memory: where RAM is, who owns each frame of it, the kernel's page tables
//! and its heap.
//!
//! boot.S turns the MMU on with temporary tables: two 1 GB blocks, mapping
//! devices and RAM in both halves of the address space. `init` replaces them
//! with the kernel's own tables, made of 4 KB pages, which give each part of
//! the kernel only the access it needs and leave the lower half unmapped.
//!
//! The kernel sees all physical memory at `phys_to_virt(address)`: physical
//! address plus KERNEL_VIRT_OFFSET. Its own image is linked at that same
//! offset, so its code and data are part of that one mapping.

pub mod frame;
pub mod heap;
pub mod paging;

use crate::dtb::DeviceTree;
use crate::platform::{
    DTB_ADDR, GICC_BASE, GICC_SIZE, GICD_BASE, GICD_SIZE, KERNEL_VIRT_OFFSET, RAM_BASE, UART0_BASE,
    UART0_SIZE,
};
use core::ops::Range;
use core::sync::atomic::{AtomicU64, Ordering};
use frame::{FRAMES, FrameAllocator};
use paging::{DEVICE_REGS, KERNEL_DATA, KERNEL_RODATA, KERNEL_TEXT, Tables};

/// TTBR0_EL1 value for kernel threads: ASID 0 pointing at an empty level 0
/// table, so any lower-half access (such as a null pointer) faults.
static EMPTY_TTBR0: AtomicU64 = AtomicU64::new(0);

/// Returns the TTBR0_EL1 value (ASID 0, empty level 0 table) used when no
/// user address space is active.
pub fn empty_ttbr0() -> u64 {
    let val = EMPTY_TTBR0.load(Ordering::Relaxed);
    assert!(val != 0, "mm::init has not run yet");
    val
}

pub const PAGE_SIZE: usize = 4096;

/// The heap's fixed size. It sits right after the kernel image.
pub const HEAP_SIZE: usize = 4 << 20;

/// Where the kernel sees physical address `pa`.
pub const fn phys_to_virt(pa: usize) -> usize {
    pa + KERNEL_VIRT_OFFSET
}

/// The physical address behind kernel virtual address `va`. Only for
/// addresses from `phys_to_virt` or in the kernel image.
pub const fn virt_to_phys(va: usize) -> usize {
    va - KERNEL_VIRT_OFFSET
}

// Defined by linker.ld. Only their addresses mean anything.
unsafe extern "C" {
    static __kernel_start: u8;
    static __text_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __kernel_end: u8;
}

/// The physical addresses a pair of linker.ld symbols enclose.
macro_rules! linker_range {
    ($start:ident, $end:ident) => {
        virt_to_phys(&raw const $start as usize)..virt_to_phys(&raw const $end as usize)
    };
}

/// Reads the RAM size from the device tree, sets up the frame allocator,
/// builds the kernel's page tables and switches to them, then sets up the
/// heap. Call once, early: until it returns, the lower half still holds
/// boot.S's identity map and the heap is empty.
pub fn init() {
    // --- Where is RAM? ---
    // SAFETY: QEMU puts a device tree at DTB_ADDR for an ELF kernel, and
    // boot.S's tables map RAM at phys_to_virt. Nothing writes to the blob,
    // and the frame allocator never hands out memory below the kernel.
    let dt = unsafe { DeviceTree::at(phys_to_virt(DTB_ADDR)) }.unwrap_or_else(|err| {
        panic!("device tree at {DTB_ADDR:#x}: {err} (QEMU leaves it out if it does not fit below the kernel)")
    });
    let ram = dt.memory().expect("the device tree has no memory node");
    let ram = ram.base..ram.base + ram.size;
    println!(
        "mm: RAM {:#x}-{:#x} ({} MiB), from the device tree at {DTB_ADDR:#x} ({} bytes)",
        ram.start,
        ram.end,
        ram.len() >> 20,
        dt.size()
    );

    let kernel = linker_range!(__kernel_start, __kernel_end);
    let text = linker_range!(__text_start, __text_end);
    let rodata = linker_range!(__rodata_start, __rodata_end);
    let heap = kernel.end..kernel.end + HEAP_SIZE;
    // boot.S maps RAM_BASE, and linker.ld places the kernel after the
    // device tree, so these hold unless QEMU's layout changes.
    assert!(
        ram.start == RAM_BASE,
        "RAM starts at {:#x}, not {RAM_BASE:#x}",
        ram.start
    );
    assert!(
        DTB_ADDR + dt.size() <= kernel.start,
        "the device tree overlaps the kernel"
    );
    assert!(heap.end <= ram.end, "no room for the heap");
    assert!(
        text.end == rodata.start,
        "linker.ld should put rodata right after text"
    );

    // --- Hand out the rest of RAM ---
    let mut frames = FRAMES.lock();
    *frames = FrameAllocator::new(heap.end, ram.end);
    let frames_at_start = frames.free_count();

    // --- The kernel's tables ---
    // All of RAM, with text and rodata read-only, then the devices. The
    // kernel image is part of RAM, so it needs no mapping of its own.
    let mut kernel_tables =
        Tables::new(&mut frames).expect("no frame for the kernel's level 0 table");
    for (range, attrs) in [
        (ram.start..text.start, KERNEL_DATA),
        (text.clone(), KERNEL_TEXT),
        (rodata.clone(), KERNEL_RODATA),
        (rodata.end..ram.end, KERNEL_DATA),
        (GICD_BASE..GICD_BASE + GICD_SIZE, DEVICE_REGS),
        (GICC_BASE..GICC_BASE + GICC_SIZE, DEVICE_REGS),
        (UART0_BASE..UART0_BASE + UART0_SIZE, DEVICE_REGS),
    ] {
        map_phys(&mut kernel_tables, range, attrs, &mut frames);
    }
    // The lower half gets a table that maps nothing, so a null pointer, or
    // any other address below the upper half, faults.
    let empty_tables = Tables::new(&mut frames).expect("no frame for the empty level 0 table");
    EMPTY_TTBR0.store(empty_tables.root() as u64, Ordering::Relaxed);
    let table_frames = frames_at_start - frames.free_count();
    drop(frames);

    // SAFETY: kernel_tables maps all of RAM, which includes the kernel image
    // and stack, and the devices the kernel uses, each at phys_to_virt, as
    // boot.S's tables do. empty_tables maps nothing. Neither is ever freed
    // or changed while in use. No other core runs yet.
    unsafe { paging::switch_to(&kernel_tables, &empty_tables) };
    println!(
        "mm: on the kernel's own page tables ({table_frames} frames): text r-x, rodata r--, \
         data rw-, lower half unmapped"
    );

    // --- The heap ---
    // SAFETY: the heap range is RAM right after the kernel image, mapped
    // read-write. The frame allocator starts after it, so nothing else
    // uses it. It is page aligned, so aligned for the heap.
    unsafe { heap::init(phys_to_virt(heap.start), HEAP_SIZE) };

    let (pc, sp) = crate::arch::pc_and_sp();
    println!(
        "mm: heap {} KiB, {} frames free; running at pc {pc:#018x}, sp {sp:#018x}",
        HEAP_SIZE >> 10,
        FRAMES.lock().free_count()
    );
}

/// Maps the physical range `range` at phys_to_virt with the given kind. Boot
/// time: a bad range or no freed frame left is a fatal kernel bug.
fn map_phys(tables: &mut Tables, range: Range<usize>, attrs: u64, frames: &mut FrameAllocator) {
    tables
        .map(
            phys_to_virt(range.start),
            range.start,
            range.len(),
            attrs,
            frames,
        )
        .expect("mapping kernel or device memory failed");
}
