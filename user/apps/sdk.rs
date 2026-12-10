// Shared tiny no_std SDK included by every `.wasm` application.
// Provides basekernel host imports, console helpers, and a coalescing
// free-list `#[global_allocator]` backed by `wasm32::memory_grow` so `Vec`,
// `String`, `Box`, and `format!` work in every `.wasm` app with zero crates.

extern crate alloc;

pub use alloc::{boxed::Box, format, string::String, vec, vec::Vec};

pub const CAP_CONSOLE_OUT: u32 = 1;
/// The root directory, when the kernel grants it (the shell gets it at boot).
pub const CAP_ROOT_DIR: u32 = 2;

pub const RIGHT_READ: u32 = 1 << 0;
pub const RIGHT_WRITE: u32 = 1 << 1;
pub const RIGHT_EXEC: u32 = 1 << 2;
pub const RIGHT_WAIT: u32 = 1 << 3;

pub const EPERM: i32 = -1;
pub const ENOENT: i32 = -2;
pub const EBADF: i32 = -9;
pub const ECHILD: i32 = -10;
pub const EINVAL: i32 = -22;
pub const EMFILE: i32 = -24;

/// `readdir` writes this many header bytes before the name: `kind: u32`
/// (`DIRENT_FILE` or `DIRENT_DIR`), then `size: u32` (bytes for a file,
/// entries for a directory), both little-endian.
pub const DIRENT_HEADER_LEN: usize = 8;
pub const DIRENT_FILE: u32 = 0;
pub const DIRENT_DIR: u32 = 1;

#[repr(C)]
pub struct CapSpec {
    pub child_slot: u32,
    pub parent_handle: u32,
    pub rights_mask: u32,
}

#[link(wasm_import_module = "basekernel")]
unsafe extern "C" {
    pub fn write(handle: u32, ptr: *const u8, len: usize) -> i32;
    pub fn read(handle: u32, offset: u32, ptr: *mut u8, len: usize) -> i32;
    pub fn exit(code: i32) -> !;
    pub fn yield_now() -> i32;
    pub fn getpid() -> i32;
    pub fn sleep(ticks: u32) -> i32;
    pub fn uptime() -> i64;
    pub fn spawn(file_handle: u32, specs: *const CapSpec, cap_count: usize) -> i32;
    /// Consumes a Process handle with WAIT. `EPERM` for any other handle and
    /// `ECHILD` if the pid has no live process record left. Process handles
    /// are never handed to another process, so the only such record is the
    /// caller's own child.
    pub fn wait(proc_handle: u32) -> i32;
    /// Writes entry `index` of `dir` to `buf` (header, then name) and returns
    /// the record length, 0 past the last entry, or `EINVAL` if `buf` is too small.
    pub fn readdir(dir: u32, index: u32, buf: *mut u8, len: usize) -> i32;
    /// Opens entry `name` of `dir` with `rights` (a subset of the directory's)
    /// and returns the new handle. One name, not a path.
    pub fn open(dir: u32, name: *const u8, name_len: usize, rights: u32) -> i32;
    /// Frees `handle`'s slot. Process handles are refused: `wait` on them.
    pub fn close(handle: u32) -> i32;
}

pub fn print(s: &str) {
    // SAFETY: `s` is a valid slice inside WASM linear memory.
    unsafe {
        let _ = write(CAP_CONSOLE_OUT, s.as_ptr(), s.len());
    }
}

pub fn print_u64(mut n: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    if n == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while n > 0 {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
    }
    // SAFETY: `buf[i..]` is valid UTF-8 ASCII digits in linear memory.
    let s = unsafe { core::str::from_utf8_unchecked(&buf[i..]) };
    print(s);
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // SAFETY: exits the WASM process immediately with code 99.
    unsafe { exit(99) }
}

// --- WASM GlobalAlloc (first-fit coalescing free list over memory.grow) ------

mod wasm_heap {
    use core::alloc::{GlobalAlloc, Layout};
    use core::cell::UnsafeCell;
    use core::ptr;

    const WASM_PAGE_SIZE: usize = 65_536;
    const UNIT: usize = 16;

    struct FreeBlock {
        size: usize,
        next: *mut FreeBlock,
    }

    const _: () = assert!(size_of::<FreeBlock>() <= UNIT && align_of::<FreeBlock>() <= UNIT);

    struct Heap {
        head: *mut FreeBlock,
    }

    fn block_size(layout: Layout) -> usize {
        layout.size().max(UNIT).next_multiple_of(UNIT)
    }

    impl Heap {
        const fn empty() -> Self {
            Self {
                head: ptr::null_mut(),
            }
        }

        fn allocate(&mut self, layout: Layout) -> *mut u8 {
            let ptr = self.try_allocate(layout);
            if !ptr.is_null() {
                return ptr;
            }
            // Grow WASM linear memory by enough 64 KiB pages to satisfy this request.
            let size = block_size(layout);
            let align = layout.align().max(UNIT);
            let need = match size.checked_add(align) {
                Some(n) => n,
                None => return ptr::null_mut(),
            };
            let pages = need.div_ceil(WASM_PAGE_SIZE).max(1);
            let old_pages = core::arch::wasm32::memory_grow(0, pages);
            if old_pages == usize::MAX {
                return ptr::null_mut();
            }
            let start = old_pages * WASM_PAGE_SIZE;
            let bytes = pages * WASM_PAGE_SIZE;
            // SAFETY: `memory_grow` just mapped `[start, start + bytes)` as
            // exclusive, zeroed, 64 KiB-aligned linear memory.
            unsafe { self.insert_free(start, bytes) };
            self.try_allocate(layout)
        }

        fn try_allocate(&mut self, layout: Layout) -> *mut u8 {
            let size = block_size(layout);
            let align = layout.align().max(UNIT);
            let mut link: *mut *mut FreeBlock = &raw mut self.head;
            // SAFETY: every node on the free list lives in valid linear memory
            // owned by this allocator, and each WASM process is single-threaded.
            unsafe {
                while !(*link).is_null() {
                    let block = *link;
                    let block_start = block as usize;
                    let block_end = block_start + (*block).size;
                    let start = block_start.checked_next_multiple_of(align);
                    let end = start.and_then(|s| s.checked_add(size));
                    if let (Some(start), Some(end)) = (start, end)
                        && end <= block_end
                    {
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

        /// Inserts `[start, start + size)` into the address-sorted free list,
        /// merging with adjacent free blocks on both sides.
        ///
        /// # Safety
        /// `[start, start + size)` must be `UNIT`-aligned, unused linear memory
        /// not overlapping any existing free block.
        unsafe fn insert_free(&mut self, start: usize, mut size: usize) {
            let end = start + size;
            // SAFETY: free-list nodes live in valid linear memory owned by us.
            unsafe {
                let mut prev: *mut FreeBlock = ptr::null_mut();
                let mut next = self.head;
                while !next.is_null() && (next as usize) < start {
                    prev = next;
                    next = (*next).next;
                }
                let mut after = next;
                if !next.is_null() && next as usize == end {
                    size += (*next).size;
                    after = (*next).next;
                }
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
    }

    struct WasmAllocator(UnsafeCell<Heap>);

    // SAFETY: each basekernel WASM process runs on a single thread.
    unsafe impl Sync for WasmAllocator {}

    // SAFETY: delegates to `Heap` which returns properly aligned, exclusive
    // blocks from linear memory grown via `memory_grow`.
    unsafe impl GlobalAlloc for WasmAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: single-threaded WASM process; no re-entrant allocation.
            unsafe { (*self.0.get()).allocate(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            let size = block_size(layout);
            // SAFETY: `GlobalAlloc::dealloc` guarantees `ptr` came from `alloc`
            // with this `layout` and is freed once.
            unsafe { (*self.0.get()).insert_free(ptr as usize, size) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: WasmAllocator = WasmAllocator(UnsafeCell::new(Heap::empty()));
}
