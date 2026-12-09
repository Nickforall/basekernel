//! The physical frame allocator: hands out RAM one 4 KB frame at a time.

use super::{PAGE_SIZE, phys_to_virt};
use crate::sync::SpinLock;

/// The kernel's frame allocator. Empty until `mm::init` gives it RAM.
pub static FRAMES: SpinLock<FrameAllocator> = SpinLock::new(FrameAllocator::empty());

/// Frames come from two places. Frames that were never handed out are a
/// plain range, used from the bottom up. Frames that were handed out and
/// given back form a stack (a linked list), and are reused first. A frame on
/// the list holds the physical address of the next one in its first 8
/// bytes, so the list needs no memory of its own.
pub struct FrameAllocator {
    /// Frames in `next..end` have never been handed out.
    next: usize,
    end: usize,
    /// The most recently freed frame, or 0 if the list is empty. RAM on
    /// QEMU virt starts at 0x4000_0000, so 0 is never a frame.
    free_list: usize,
    /// How many frames are on the list.
    listed: usize,
}

impl FrameAllocator {
    /// An allocator with no frames.
    pub const fn empty() -> Self {
        Self {
            next: 0,
            end: 0,
            free_list: 0,
            listed: 0,
        }
    }

    /// An allocator for the physical frames in `start..end`, which nothing
    /// else may use. Both must be multiples of the page size.
    pub fn new(start: usize, end: usize) -> Self {
        assert!(
            start != 0
                && start <= end
                && start.is_multiple_of(PAGE_SIZE)
                && end.is_multiple_of(PAGE_SIZE),
            "bad frame range {start:#x}..{end:#x}"
        );
        Self {
            next: start,
            end,
            ..Self::empty()
        }
    }

    /// The physical address of a free frame, or None if RAM is used up.
    /// The frame's contents are whatever was there before.
    pub fn alloc(&mut self) -> Option<usize> {
        if self.free_list != 0 {
            let frame = self.free_list;
            // SAFETY: a frame on the list is free RAM, mapped at
            // phys_to_virt, and `free` stored the next link at its start.
            self.free_list = unsafe { (phys_to_virt(frame) as *const usize).read() };
            self.listed -= 1;
            return Some(frame);
        }
        if self.next < self.end {
            let frame = self.next;
            self.next += PAGE_SIZE;
            return Some(frame);
        }
        None
    }

    /// Allocates a frame and zeroes all 4096 bytes. User processes must only
    /// receive zeroed frames so recycled physical memory cannot leak data
    /// from an earlier process or the kernel.
    pub fn alloc_zeroed(&mut self) -> Option<usize> {
        let frame = self.alloc()?;
        // SAFETY: `alloc` just handed us exclusive ownership of this frame,
        // and all RAM is mapped writable at `phys_to_virt`.
        unsafe { (phys_to_virt(frame) as *mut u8).write_bytes(0, PAGE_SIZE) };
        Some(frame)
    }

    /// Gives a frame back.
    ///
    /// # Safety
    /// `frame` must have come from `alloc` on this allocator, must not have
    /// been freed since, and nothing may use it any more.
    pub unsafe fn free(&mut self, frame: usize) {
        // SAFETY: the caller hands the frame back unused, and all RAM is
        // mapped at phys_to_virt.
        unsafe { (phys_to_virt(frame) as *mut usize).write(self.free_list) };
        self.free_list = frame;
        self.listed += 1;
    }

    /// How many frames `alloc` can still hand out.
    pub fn free_count(&self) -> usize {
        (self.end - self.next) / PAGE_SIZE + self.listed
    }
}
