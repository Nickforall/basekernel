//! Translation tables: what the MMU walks to turn a virtual address into a
//! physical one.
//!
//! The kernel uses 4 KB pages and 48-bit virtual addresses, so a walk has
//! four levels. Each table is one 4 KB frame of 512 eight-byte descriptors,
//! and each level uses 9 bits of the virtual address to pick a descriptor:
//!
//! ```text
//!   bits 47..39  level 0: which 512 GB
//!   bits 38..30  level 1: which 1 GB
//!   bits 29..21  level 2: which 2 MB
//!   bits 20..12  level 3: which 4 KB page
//!   bits 11..0   offset in the page
//! ```
//!
//! At levels 0 to 2 a descriptor points to the next table (or, at levels 1
//! and 2, maps a whole 1 GB or 2 MB "block"); at level 3 it maps one page.
//! The descriptor format is in the VMSAv8-64 chapter of the Arm Architecture
//! Reference Manual.

use super::frame::FrameAllocator;
use super::{PAGE_SIZE, phys_to_virt};
use crate::arch::daif;

// MAIR_EL1, Memory Attribute Indirection Register: eight memory types of 8
// bits each. A descriptor does not spell out its memory type; its AttrIndx
// field picks one of these eight.

/// Attr0 = 0x00, Device-nGnRnE: for device registers. Every access happens,
/// exactly once, in program order, unmerged, never speculated or cached.
pub const MAIR_IDX_DEVICE: u64 = 0;
/// Attr1 = 0xff, Normal memory, write-back cacheable with read and write
/// allocation, for both the inner and outer caches: for RAM.
pub const MAIR_IDX_NORMAL: u64 = 1;
pub const MAIR_EL1_VALUE: u64 = (0x00 << (8 * MAIR_IDX_DEVICE)) | (0xff << (8 * MAIR_IDX_NORMAL));

// Descriptor bits.

/// Bit 0: the descriptor is valid. If 0, using it raises a translation fault.
pub const DESC_VALID: u64 = 1 << 0;
/// Bits [1:0] = 0b11 at levels 0 to 2: points to a next-level table.
pub const DESC_TABLE: u64 = 0b11;
/// Bits [1:0] = 0b01 at levels 1 and 2: maps a whole block.
pub const DESC_BLOCK: u64 = 0b01;
/// Bits [1:0] = 0b11 at level 3: maps one page. (The same bits as a table
/// pointer; the level decides which it is.)
pub const DESC_PAGE: u64 = 0b11;
/// Bits [4:2], AttrIndx: which MAIR_EL1 entry gives the memory type.
const fn attr_index(index: u64) -> u64 {
    index << 2
}
/// AP[1], bit 6: EL0 may access this page (read-write when AP[2]=0,
/// read-only when AP[2]=1). Kernel mappings leave this 0 so EL0 gets no access.
pub const DESC_AP_USER: u64 = 1 << 6;
/// AP[2], bit 7: read-only.
pub const DESC_AP_RO: u64 = 1 << 7;
/// SH, bits [9:8] = 0b11: inner shareable, coherent between cores.
pub const DESC_SH_INNER: u64 = 0b11 << 8;
/// AF, bit 10, access flag. The first access through a descriptor without
/// it raises an access flag fault, which an OS can use to track page use. We
/// set it everywhere so that never happens.
pub const DESC_AF: u64 = 1 << 10;
/// nG, bit 11, non-Global: tags TLB entries with the active ASID from
/// TTBR0_EL1[63:48]. Set on every user mapping so processes do not share TLB
/// entries and switching TTBR0_EL1 does not require flushing the whole TLB.
pub const DESC_NG: u64 = 1 << 11;
/// PXN, bit 53: EL1 may not execute from here.
pub const DESC_PXN: u64 = 1 << 53;
/// UXN, bit 54: EL0 may not execute from here.
pub const DESC_UXN: u64 = 1 << 54;
/// Bits [47:12]: the physical address of the next table, block or page.
pub const DESC_ADDR_MASK: u64 = 0x0000_ffff_ffff_f000;

/// RAM: Normal cacheable memory, shared between cores.
const NORMAL: u64 = attr_index(MAIR_IDX_NORMAL) | DESC_SH_INNER | DESC_AF;
/// Device registers. Shareability does not apply to device memory.
const DEVICE: u64 = attr_index(MAIR_IDX_DEVICE) | DESC_AF;

// The kinds of mapping the kernel makes. No mapping is both writable and
// executable, and none is accessible from EL0.

/// Kernel code: read-only, executable.
pub const KERNEL_TEXT: u64 = NORMAL | DESC_AP_RO | DESC_UXN;
/// Kernel constants: read-only, not executable.
pub const KERNEL_RODATA: u64 = NORMAL | DESC_AP_RO | DESC_PXN | DESC_UXN;
/// Everything else in RAM: read-write, not executable.
pub const KERNEL_DATA: u64 = NORMAL | DESC_PXN | DESC_UXN;
/// Device registers: read-write, not executable. (The architecture expects
/// device memory to be marked execute-never, so the CPU never fetches from
/// it, even speculatively.)
pub const DEVICE_REGS: u64 = DEVICE | DESC_PXN | DESC_UXN;

// The kinds of mapping a user process gets in TTBR0_EL1. Every user mapping
// sets DESC_PXN (EL1 may never execute user memory) and DESC_NG (tagged with
// the process's ASID), and none is both writable and executable (strict W^X).

/// User code: EL0 read-only and executable, EL1 read-only and never executable.
pub const USER_TEXT: u64 = NORMAL | DESC_AP_USER | DESC_AP_RO | DESC_NG | DESC_PXN;
/// User constants: EL0/EL1 read-only, never executable.
#[allow(dead_code)]
pub const USER_RODATA: u64 = NORMAL | DESC_AP_USER | DESC_AP_RO | DESC_NG | DESC_PXN | DESC_UXN;
/// User stack and data: EL0/EL1 read-write, never executable.
pub const USER_DATA: u64 = NORMAL | DESC_AP_USER | DESC_NG | DESC_PXN | DESC_UXN;

/// boot.S's temporary tables map RAM as one 1 GB block, read-write and
/// executable at EL1, since the boot code needs both.
pub const BOOT_RAM_BLOCK: u64 = NORMAL | DESC_UXN | DESC_BLOCK;
/// ...and the devices below RAM as another 1 GB block.
pub const BOOT_DEVICE_BLOCK: u64 = DEVICE | DESC_PXN | DESC_UXN | DESC_BLOCK;

const ENTRIES: usize = 512;

/// A tree of translation tables, rooted at one level 0 table: what
/// TTBR0_EL1 or TTBR1_EL1 points at. Maps 4 KB pages only.
pub struct Tables {
    /// Physical address of the level 0 table.
    root: usize,
}

impl Tables {
    /// An empty tree: a level 0 table with no valid descriptors, or an error
    /// if `frames` has no frame left for it.
    pub fn new(frames: &mut FrameAllocator) -> Result<Self, &'static str> {
        Ok(Self {
            root: new_table(frames)?,
        })
    }

    /// Physical address of the level 0 table, for TTBR0_EL1 or TTBR1_EL1.
    pub fn root(&self) -> usize {
        self.root
    }

    /// Walks the 4-level tree for `va`, returning `(physical_address, desc)`
    /// for a valid level 3 page descriptor, or `None` if any level is unmapped.
    pub fn translate(&self, va: usize) -> Option<(usize, u64)> {
        let mut table = self.root;
        for level in 0..3 {
            let entry = entry(table, index(va, level));
            // SAFETY: `table` is a live table frame owned by this tree, and
            // all RAM is mapped at `phys_to_virt`.
            let desc = unsafe { entry.read_volatile() };
            if desc & DESC_VALID == 0 || desc & 0b11 != DESC_TABLE {
                return None;
            }
            table = (desc & DESC_ADDR_MASK) as usize;
        }
        let entry = entry(table, index(va, 3));
        // SAFETY: as above.
        let desc = unsafe { entry.read_volatile() };
        if desc & DESC_VALID == 0 || desc & 0b11 != DESC_PAGE {
            return None;
        }
        let page_pa = (desc & DESC_ADDR_MASK) as usize;
        let offset = va & (PAGE_SIZE - 1);
        Some((page_pa + offset, desc))
    }

    /// Frees every table frame (levels 0 through 3) in this tree back to
    /// `frames`, without freeing the leaf pages they point to (the caller owns
    /// those, which may be private or shared).
    ///
    /// # Safety
    /// Neither TTBR0_EL1 nor TTBR1_EL1 may point to this tree, and all TLB
    /// entries for its ASID must already be invalidated (or invalidated before
    /// the frames are reused).
    pub unsafe fn free_tables(self, frames: &mut FrameAllocator) {
        // SAFETY: caller guarantees this tree is no longer active in the MMU.
        unsafe { free_table_recursive(self.root, 0, frames) };
    }

    /// Maps `size` bytes from virtual address `va` to physical address `pa`,
    /// with the descriptor bits `attrs` (one of the kinds above). All three
    /// must be multiples of the page size. Panics if a page is already
    /// mapped: changing a live mapping needs more care than this does.
    /// Returns an error, keeping the pages mapped so far, if a level 0 to 2
    /// table for a page cannot be allocated; the pages already mapped stay
    /// part of this tree, which the caller frees as a whole.
    pub fn map(
        &mut self,
        va: usize,
        pa: usize,
        size: usize,
        attrs: u64,
        frames: &mut FrameAllocator,
    ) -> Result<(), &'static str> {
        assert!(
            va.is_multiple_of(PAGE_SIZE)
                && pa.is_multiple_of(PAGE_SIZE)
                && size.is_multiple_of(PAGE_SIZE),
            "map({va:#x}, {pa:#x}, {size:#x}): not page aligned"
        );
        for offset in (0..size).step_by(PAGE_SIZE) {
            self.map_page(va + offset, pa + offset, attrs, frames)?;
        }
        Ok(())
    }

    /// Maps one page, making the level 0 to 2 tables it needs. Returns an
    /// error if there is no frame left for a new table; tables made before
    /// that stay in the tree and are freed with it.
    pub fn map_page(
        &mut self,
        va: usize,
        pa: usize,
        attrs: u64,
        frames: &mut FrameAllocator,
    ) -> Result<(), &'static str> {
        // Levels 0 to 2: follow the table pointers, making tables as needed.
        let mut table = self.root;
        for level in 0..3 {
            let entry = entry(table, index(va, level));
            // SAFETY: `entry` is in a table of this tree. Each table is a
            // frame from the frame allocator that only this tree uses, and
            // all RAM is mapped at phys_to_virt.
            let desc = unsafe { entry.read_volatile() };
            table = if desc & DESC_VALID != 0 {
                assert!(
                    desc & 0b11 == DESC_TABLE,
                    "{va:#x}: level {level} maps a block"
                );
                (desc & DESC_ADDR_MASK) as usize
            } else {
                let next = new_table(frames)?;
                // SAFETY: as above. Volatile because the MMU reads this
                // memory and the compiler cannot see that read.
                unsafe { entry.write_volatile(next as u64 | DESC_TABLE) };
                next
            };
        }
        // Level 3: the page itself.
        let entry = entry(table, index(va, 3));
        // SAFETY: as above.
        unsafe {
            assert!(
                entry.read_volatile() & DESC_VALID == 0,
                "{va:#x} is already mapped"
            );
            entry.write_volatile(pa as u64 | attrs | DESC_PAGE);
        }
        Ok(())
    }

    /// Clears the level 3 descriptor mapping `va`. The caller still owns the
    /// frame it pointed at. The TLB may still hold the old translation, so
    /// the caller must invalidate the tree's ASID (`flush_asid`) before that
    /// frame is freed or the address mapped again.
    /// Panics if `va` is not mapped: only a page this tree mapped is unmapped.
    pub fn unmap_page(&mut self, va: usize) {
        let mut table = self.root;
        for level in 0..3 {
            let entry = entry(table, index(va, level));
            // SAFETY: `table` is a live table frame owned by this tree, and
            // all RAM is mapped at `phys_to_virt`.
            let desc = unsafe { entry.read_volatile() };
            assert!(
                desc & DESC_VALID != 0 && desc & 0b11 == DESC_TABLE,
                "{va:#x}: level {level} is not a table"
            );
            table = (desc & DESC_ADDR_MASK) as usize;
        }
        let entry = entry(table, index(va, 3));
        // SAFETY: as above. Volatile because the MMU reads this memory.
        unsafe {
            assert!(
                entry.read_volatile() & DESC_VALID != 0,
                "{va:#x} is not mapped"
            );
            entry.write_volatile(0);
        }
    }
}

/// The index into a level `level` table for virtual address `va`.
fn index(va: usize, level: usize) -> usize {
    (va >> (39 - 9 * level)) & (ENTRIES - 1)
}

/// Where descriptor `index` of the table at physical address `table` can be
/// read and written.
fn entry(table: usize, index: usize) -> *mut u64 {
    (phys_to_virt(table) as *mut u64).wrapping_add(index)
}

/// A zeroed frame for a new table: 512 invalid descriptors, or an error if
/// the frame allocator has nothing left to give.
fn new_table(frames: &mut FrameAllocator) -> Result<usize, &'static str> {
    frames
        .alloc_zeroed()
        .ok_or("out of physical frames for page tables")
}

/// Recursively frees `table` (at `level`, 0..=3) and any child tables below it.
///
/// # Safety
/// `table` and its child tables must be exclusively owned frames that are no
/// longer referenced by the MMU.
unsafe fn free_table_recursive(table: usize, level: usize, frames: &mut FrameAllocator) {
    if level < 3 {
        for i in 0..ENTRIES {
            // SAFETY: `table` is a valid frame mapped at `phys_to_virt`.
            let desc = unsafe { entry(table, i).read_volatile() };
            if desc & DESC_VALID != 0 && desc & 0b11 == DESC_TABLE {
                let child = (desc & DESC_ADDR_MASK) as usize;
                // SAFETY: child table is exclusively owned by this tree.
                unsafe { free_table_recursive(child, level + 1, frames) };
            }
        }
    }
    // SAFETY: all children are freed and this table frame is unused.
    unsafe { frames.free(table) };
}

unsafe extern "C" {
    /// In mmu.S.
    fn replace_kernel_tables(kernel_root: usize, empty_root: usize);
    /// In mmu.S.
    fn switch_user_tables(ttbr0_val: u64);
    /// In mmu.S.
    fn invalidate_asid(asid: u64);
    /// In mmu.S.
    fn sync_icache_range(start: usize, len: usize);
}

/// Switches TTBR0_EL1 to `ttbr0_val` (`(asid << 48) | l0_phys`).
///
/// # Safety
/// `ttbr0_val` must hold a valid, live level 0 table physical address and an
/// ASID that matches the mappings in that table.
pub unsafe fn set_user_tables(ttbr0_val: u64) {
    // SAFETY: caller guarantees the table and ASID are valid and live.
    unsafe { switch_user_tables(ttbr0_val) };
}

/// Flushes all TLB entries on this core tagged with `asid`.
pub fn flush_asid(asid: u8) {
    // SAFETY: TLBI ASIDE1 only invalidates cached translations for `asid`.
    unsafe { invalidate_asid(asid as u64) };
}

/// Cleans the D-cache and invalidates the I-cache for `[start, start + len)`
/// so freshly written code bytes are visible to instruction fetches.
pub fn sync_icache(start: usize, len: usize) {
    // SAFETY: DC CVAU and IC IVAU only maintain cache coherency for the given
    // mapped virtual range.
    unsafe { sync_icache_range(start, len) };
}

/// Moves the MMU from boot.S's temporary tables to `kernel` for the upper
/// half and `empty` for the lower half.
///
/// # Safety
/// `kernel` must map everything the kernel touches from now on (its image,
/// stack, the RAM behind phys_to_virt and the devices) at the same virtual
/// addresses as the boot tables do. `empty` must map nothing. Both must stay
/// alive and unchanged while in use. Must run before anything else (another
/// core, a user process) uses the boot tables.
pub unsafe fn switch_to(kernel: &Tables, empty: &Tables) {
    // An interrupt while the upper half is unmapped would jump to a vector
    // table that is not there.
    let saved = daif::save_and_mask_irq();
    // SAFETY: the caller guarantees the tables are complete; mmu.S does the
    // switch without touching memory in the upper half.
    unsafe { replace_kernel_tables(kernel.root, empty.root) };
    daif::restore(saved);
}
