//! The kernel heap: `Box`, `Vec` and the rest of the `alloc` crate get their
//! memory here.
//!
//! A first-fit free-list allocator over one fixed region of RAM. The free
//! blocks form a singly linked list sorted by address. Each free block keeps
//! its list node (its size and the next block) in its own first 16 bytes, so
//! the list needs no memory of its own. Allocating takes the first block
//! that fits and keeps whatever is left over on the list. Freeing puts the
//! block back in address order and merges it with any free neighbour it
//! touches, so the heap does not crumble into ever smaller pieces.
//!
//! `GlobalAlloc::dealloc` is told the size of the block, so allocated blocks
//! need no header either.

use crate::sync::SpinLock;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr;

/// Every block starts at a multiple of this and is a multiple of it long.
/// It is also the smallest block, room for one `FreeBlock`.
const UNIT: usize = 16;
const _: () = assert!(size_of::<FreeBlock>() <= UNIT && align_of::<FreeBlock>() <= UNIT);

/// The list node at the start of every free block.
struct FreeBlock {
    /// Size of the whole block in bytes, this node included.
    size: usize,
    /// The next free block, at a higher address, or null.
    next: *mut FreeBlock,
}

struct Heap {
    /// The free block at the lowest address, or null if there is none.
    head: *mut FreeBlock,
}

// SAFETY: the heap's memory belongs to no particular core, and the list is
// only followed while the heap's lock is held.
unsafe impl Send for Heap {}

/// The space a request takes: its size rounded up to whole units.
fn block_size(layout: Layout) -> usize {
    layout.size().max(UNIT).next_multiple_of(UNIT)
}

impl Heap {
    const fn empty() -> Self {
        Self {
            head: ptr::null_mut(),
        }
    }

    /// Hands the heap the memory `start..start + size`, as one free block.
    ///
    /// # Safety
    /// The memory must be mapped read-write, used by nothing else, ever, and
    /// `start` and `size` must be multiples of `UNIT`.
    unsafe fn init(&mut self, start: usize, size: usize) {
        assert!(self.head.is_null(), "heap set up twice");
        assert!(start.is_multiple_of(UNIT) && size.is_multiple_of(UNIT) && size >= UNIT);
        let block = start as *mut FreeBlock;
        // SAFETY: the caller hands us this memory, and it is aligned for a
        // FreeBlock because UNIT is.
        unsafe {
            block.write(FreeBlock {
                size,
                next: ptr::null_mut(),
            })
        };
        self.head = block;
    }

    /// The first fit for `layout`, or null if no free block is big enough.
    fn allocate(&mut self, layout: Layout) -> *mut u8 {
        let size = block_size(layout);
        let align = layout.align().max(UNIT);
        // `link` is whatever points at the block under consideration: the
        // list head, or the previous block's `next`.
        let mut link: *mut *mut FreeBlock = &raw mut self.head;
        // SAFETY: every pointer on the list points to a free block inside
        // the heap with a valid node, written by init, allocate or
        // deallocate, and the heap's lock gives us sole access to them.
        unsafe {
            while !(*link).is_null() {
                let block = *link;
                let block_start = block as usize;
                let block_end = block_start + (*block).size;
                // Where an aligned allocation could start in this block. Both
                // are multiples of UNIT, so any gap in front is at least one
                // UNIT: big enough to stay on the list as a block of its own.
                let start = block_start.checked_next_multiple_of(align);
                let end = start.and_then(|start| start.checked_add(size));
                if let (Some(start), Some(end)) = (start, end)
                    && end <= block_end
                {
                    // What follows the allocation: a free tail, if any is left.
                    let mut rest = (*block).next;
                    if end < block_end {
                        let tail = end as *mut FreeBlock;
                        tail.write(FreeBlock {
                            size: block_end - end,
                            next: rest,
                        });
                        rest = tail;
                    }
                    if start > block_start {
                        // A gap in front: the block shrinks to that gap and
                        // keeps its place on the list.
                        (*block).size = start - block_start;
                        (*block).next = rest;
                    } else {
                        *link = rest;
                    }
                    return start as *mut u8;
                }
                link = &raw mut (*block).next;
            }
        }
        ptr::null_mut()
    }

    /// Puts a block back on the list, merged with the free blocks it touches.
    ///
    /// # Safety
    /// `ptr` must have come from `allocate` with this same `layout`, and must
    /// not have been freed since.
    unsafe fn deallocate(&mut self, ptr: *mut u8, layout: Layout) {
        let start = ptr as usize;
        let mut size = block_size(layout);
        let end = start + size;
        // SAFETY: as in `allocate`. The caller guarantees that start..end is
        // a block `allocate` handed out, so nothing else uses it now.
        unsafe {
            // Find the free blocks just before and just after this one.
            let mut prev: *mut FreeBlock = ptr::null_mut();
            let mut next = self.head;
            while !next.is_null() && (next as usize) < start {
                prev = next;
                next = (*next).next;
            }
            // Overlapping a free block means a double free or a bad pointer.
            assert!(
                (prev.is_null() || prev as usize + (*prev).size <= start)
                    && (next.is_null() || end <= next as usize),
                "heap: freeing {start:#x}..{end:#x}, which overlaps a free block"
            );

            // Swallow the following block if it starts where this one ends.
            let mut after = next;
            if !next.is_null() && next as usize == end {
                size += (*next).size;
                after = (*next).next;
            }
            // Grow the preceding block if it ends where this one starts;
            // otherwise this block gets its own node.
            if !prev.is_null() && prev as usize + (*prev).size == start {
                (*prev).size += size;
                (*prev).next = after;
            } else {
                let block = start as *mut FreeBlock;
                block.write(FreeBlock { size, next: after });
                if prev.is_null() {
                    self.head = block;
                } else {
                    (*prev).next = block;
                }
            }
        }
    }

    /// Total free bytes, and the size of the largest free block.
    #[cfg(feature = "selftest")]
    fn stats(&self) -> (usize, usize) {
        let (mut total, mut largest) = (0, 0);
        let mut block = self.head;
        while !block.is_null() {
            // SAFETY: as in `allocate`.
            let FreeBlock { size, next } = unsafe { block.read() };
            total += size;
            largest = largest.max(size);
            block = next;
        }
        (total, largest)
    }
}

/// `Heap` behind a lock, as the `alloc` crate's allocator.
struct KernelHeap(SpinLock<Heap>);

// SAFETY: `allocate` returns null or a block of at least `layout.size()`
// bytes aligned to `layout.align()`, from memory nothing else uses, and does
// not hand it out again until `deallocate` gets it back.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.0.lock().allocate(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: GlobalAlloc's contract: `ptr` came from `alloc` with
        // `layout` and is freed once.
        unsafe { self.0.lock().deallocate(ptr, layout) }
    }
}

#[global_allocator]
static HEAP: KernelHeap = KernelHeap(SpinLock::new(Heap::empty()));

/// Gives the heap its memory. Until then every allocation fails, which
/// panics.
///
/// # Safety
/// As for `Heap::init`.
pub unsafe fn init(start: usize, size: usize) {
    // SAFETY: passed on from the caller.
    unsafe { HEAP.0.lock().init(start, size) }
}

/// Total free bytes in the heap, and the size of the largest free block.
#[cfg(feature = "selftest")]
pub fn stats() -> (usize, usize) {
    HEAP.0.lock().stats()
}
