//! User processes: per-process address spaces (TTBR0_EL1 + ASIDs), capability
//! handle tables, spawning, killing on fault, and waiting for exit.
//!
//! Security invariants enforced here:
//! - Every process gets its own 4-level TTBR0_EL1 table tagged with a unique
//!   non-zero ASID (`DESC_NG` set on all user pages).
//! - Every user physical frame is zeroed before mapping, preventing data leaks
//!   through recycled frames.
//! - Strict W^X and `PXN=1`: user code is `r-x`, data/stack are `rw-` + `UXN`,
//!   and EL1 can never execute user memory.
//! - User stacks sit above an unmapped guard page, and the lowest 4 MiB is
//!   unmapped so null-pointer dereferences always fault.
//! - User memory access from the kernel (`copy_from_user` / `copy_to_user`)
//!   walks the process's page tables and checks EL0 permissions rather than
//!   dereferencing untrusted lower-half pointers directly.
//! - Processes hold no ambient authority: every syscall resource must be
//!   referenced through a handle in the process's `CapabilityTable`.

use crate::arch::sysreg;
use crate::fs::{self, DirNode, FileNode};
use crate::mm::frame::{FRAMES, FrameAllocator};
use crate::mm::paging::{
    self, DESC_AP_RO, DESC_AP_USER, DESC_VALID, Tables, USER_DATA, USER_RODATA, USER_TEXT,
};
use crate::mm::{PAGE_SIZE, phys_to_virt};
use crate::platform::{
    USER_ADDR_LIMIT, USER_STACK_TOP, USER_WASM_BASE, USER_WASM_MEM_BASE, USER_WASM_STACK_PAGES,
};
// The layout of the M6 assembly test programs, which only `spawn` uses.
#[cfg(feature = "selftest")]
use crate::platform::{USER_CODE_BASE, USER_DATA_BASE, USER_STACK_PAGES};
use crate::sched::{self, thread::ThreadId};
use crate::sync::SpinLock;
use alloc::borrow::Cow;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

/// Layout constants and raw read-only/data bytes for the built-in EL0 WASM
/// interpreter (`user/wasmrt/`), generated at build time by `build.rs`.
mod wasmrt_image {
    include!(concat!(env!("OUT_DIR"), "/wasmrt_layout.rs"));
}

/// Size of one WebAssembly linear memory page (64 KiB = 16 hardware pages).
pub const WASM_PAGE_SIZE: usize = 65_536;
const FRAMES_PER_WASM_PAGE: usize = WASM_PAGE_SIZE / PAGE_SIZE;

pub type Pid = usize;

/// Standard handle slot for console output when granted to a process.
pub const CAP_CONSOLE_OUT: usize = 1;

/// Standard handle slot for Root directory
pub const CAP_ROOT_DIR: usize = 2;

/// Maximum capability handles per process.
pub const MAX_CAPS: usize = 16;

/// Default physical frame quota per process (1 MiB of private frames,
/// excluding shared runtime code and page-table frames). Prevents any single
/// user process from exhausting RAM.
pub const DEFAULT_MAX_FRAMES: usize = 256;

/// Bitmask of permissions carried by a capability handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rights(u32);

impl Rights {
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const EXEC: Self = Self(1 << 2);
    pub const WAIT: Self = Self(1 << 3);

    pub const fn from_bits(bits: u32) -> Self {
        Self(bits & (Self::READ.0 | Self::WRITE.0 | Self::EXEC.0 | Self::WAIT.0))
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Attenuates `self` by intersecting with `mask` — rights can only shrink
    /// when delegated to a child process, never grow.
    pub const fn intersect(self, mask: Self) -> Self {
        Self(self.0 & mask.0)
    }

    /// Combines two permission sets (used by the kernel when minting initial
    /// capabilities for a process).
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// What a capability handle grants access to.
#[derive(Clone)]
pub enum Resource {
    /// Serial console (UART0).
    Console,
    /// A file node (static in-memory file or dynamic VFS/FAT file).
    File(Arc<dyn FileNode>),
    /// A child process spawned by this process (for `SYS_WAIT`).
    Process { pid: Pid },
    /// A directory node (static tree, mount root, or FAT directory). READ
    /// allows `SYS_READDIR`, WRITE allows `SYS_CREATE`/`SYS_MKDIR`/`SYS_UNLINK`.
    /// `SYS_OPEN` mints capabilities for its entries, with rights limited to
    /// the directory's own, so this is the ceiling for everything below it.
    Directory(Arc<dyn DirNode>),
}

/// An unforgeable kernel-held handle granting `rights` on `resource`.
#[derive(Clone)]
pub struct Capability {
    pub resource: Resource,
    pub rights: Rights,
}

/// Per-process capability table. A process can only act on resources whose
/// handles were explicitly inserted here when it was spawned.
#[derive(Clone)]
pub struct CapabilityTable {
    slots: [Option<Capability>; MAX_CAPS],
}

impl CapabilityTable {
    /// An empty table granting zero capabilities.
    pub const fn empty() -> Self {
        Self {
            slots: [const { None }; MAX_CAPS],
        }
    }

    /// A table granting read + write access to the console on `CAP_CONSOLE_OUT`.
    pub fn with_console_rw() -> Self {
        let mut table = Self::empty();
        table.insert_at(
            CAP_CONSOLE_OUT,
            Capability {
                resource: Resource::Console,
                rights: Rights::READ.union(Rights::WRITE),
            },
        );
        table
    }

    /// A table granting only write access to the console on `CAP_CONSOLE_OUT`.
    #[cfg(feature = "selftest")]
    pub fn with_console_write() -> Self {
        let mut table = Self::empty();
        table.insert_at(
            CAP_CONSOLE_OUT,
            Capability {
                resource: Resource::Console,
                rights: Rights::WRITE,
            },
        );
        table
    }

    /// Adds the VFS root directory on `CAP_ROOT_DIR` with READ, WRITE and EXEC.
    /// The static files under `/` remain read-only (`EROFS` on write), while
    /// the mounted FAT RAM disk at `/disk` allows reads, writes, creation and
    /// deletion.
    pub fn with_fs_root(mut self) -> Self {
        self.insert_at(
            CAP_ROOT_DIR,
            Capability {
                resource: Resource::Directory(fs::root()),
                rights: Rights::READ.union(Rights::WRITE).union(Rights::EXEC),
            },
        );
        self
    }

    /// Places `cap` at slot `handle`.
    pub fn insert_at(&mut self, handle: usize, cap: Capability) {
        assert!(handle < MAX_CAPS, "capability handle {handle} out of range");
        self.slots[handle] = Some(cap);
    }

    /// Looks up `handle`, or returns `None` if empty or out of range.
    pub fn get(&self, handle: usize) -> Option<Capability> {
        self.slots.get(handle).cloned().flatten()
    }

    /// Inserts `cap` into the lowest free slot (skipping slot 0 so valid
    /// handles are always non-zero) and returns its handle index.
    pub fn insert_free(&mut self, cap: Capability) -> Option<usize> {
        for slot in 1..MAX_CAPS {
            if self.slots[slot].is_none() {
                self.slots[slot] = Some(cap);
                return Some(slot);
            }
        }
        None
    }

    /// Removes and returns the capability at `handle`, if present.
    pub fn remove(&mut self, handle: usize) -> Option<Capability> {
        self.slots.get_mut(handle).and_then(Option::take)
    }
}

// --- ASID allocator (8-bit ASIDs: 1..=255; 0 reserved for empty TTBR0) -------

struct AsidAllocator {
    /// 256-bit bitmap; bit `i` = 1 means ASID `i` is in use.
    used: [u64; 4],
}

impl AsidAllocator {
    const fn new() -> Self {
        // Reserve ASID 0 for mm::empty_ttbr0().
        Self { used: [1, 0, 0, 0] }
    }

    fn alloc(&mut self) -> Option<u8> {
        for (word_idx, word) in self.used.iter_mut().enumerate() {
            if *word != u64::MAX {
                let bit = (!*word).trailing_zeros() as usize;
                *word |= 1u64 << bit;
                return Some((word_idx * 64 + bit) as u8);
            }
        }
        None
    }

    fn free(&mut self, asid: u8) {
        assert!(asid != 0, "cannot free reserved ASID 0");
        let idx = (asid as usize) / 64;
        let bit = (asid as usize) % 64;
        assert!(
            self.used[idx] & (1u64 << bit) != 0,
            "double free of ASID {asid}"
        );
        self.used[idx] &= !(1u64 << bit);
    }
}

static ASIDS: SpinLock<AsidAllocator> = SpinLock::new(AsidAllocator::new());

// --- Per-process address space -----------------------------------------------

/// A process's lower-half virtual address space (TTBR0_EL1), its ASID, and the
/// private physical frames it owns.
pub struct AddressSpace {
    tables: Option<Tables>,
    asid: u8,
    ttbr0: u64,
    owned_frames: Vec<usize>,
    max_frames: usize,
    /// Number of 64 KiB WASM linear memory pages currently mapped at
    /// `USER_WASM_MEM_BASE`.
    wasm_mem_pages: usize,
}

impl AddressSpace {
    /// Creates an empty user address space with a fresh ASID and level 0 table,
    /// or an error if all 255 ASIDs are in use or RAM has no frame left for the
    /// table. Failing leaves no ASID allocated and no frame behind.
    pub fn new(max_frames: usize) -> Result<Self, &'static str> {
        let asid = ASIDS.lock().alloc().ok_or("out of ASIDs")?;
        let tables = {
            let mut frames = FRAMES.lock();
            match Tables::new(&mut frames) {
                Ok(tables) => tables,
                Err(err) => {
                    drop(frames);
                    ASIDS.lock().free(asid);
                    return Err(err);
                }
            }
        };
        let ttbr0 = ((asid as u64) << 48) | (tables.root() as u64);
        Ok(Self {
            tables: Some(tables),
            asid,
            ttbr0,
            owned_frames: Vec::new(),
            max_frames,
            wasm_mem_pages: 0,
        })
    }

    /// The TTBR0_EL1 value (`(asid << 48) | l0_phys`) for this address space.
    pub fn ttbr0(&self) -> u64 {
        self.ttbr0
    }

    fn tables(&self) -> &Tables {
        self.tables.as_ref().expect("AddressSpace tables dropped")
    }

    fn tables_mut(&mut self) -> &mut Tables {
        self.tables.as_mut().expect("AddressSpace tables dropped")
    }

    /// Allocates one zeroed physical frame charged against this process's quota.
    fn alloc_frame(&mut self, frames: &mut FrameAllocator) -> Result<usize, &'static str> {
        if self.owned_frames.len() >= self.max_frames {
            return Err("process frame quota exceeded");
        }
        let frame = frames.alloc_zeroed().ok_or("out of physical frames")?;
        self.owned_frames.push(frame);
        Ok(frame)
    }

    /// Copies `bytes` into freshly allocated zeroed frames, syncs D/I-caches,
    /// and maps them at `base_va` as `USER_TEXT` (`r-x`, `PXN=1`, `nG=1`).
    #[cfg(feature = "selftest")]
    pub fn map_code(&mut self, base_va: usize, bytes: &[u8]) -> Result<(), &'static str> {
        assert!(
            base_va.is_multiple_of(PAGE_SIZE),
            "code base not page aligned"
        );
        assert!(!bytes.is_empty(), "empty user code");
        let pages = bytes.len().div_ceil(PAGE_SIZE);
        let mut frames = FRAMES.lock();
        for i in 0..pages {
            let pa = self.alloc_frame(&mut frames)?;
            let start = i * PAGE_SIZE;
            let end = (start + PAGE_SIZE).min(bytes.len());
            let chunk = &bytes[start..end];
            let dst = phys_to_virt(pa) as *mut u8;
            // SAFETY: `pa` is a freshly allocated, zeroed frame owned solely
            // by this AddressSpace, and `chunk.len() <= PAGE_SIZE`.
            unsafe { core::ptr::copy_nonoverlapping(chunk.as_ptr(), dst, chunk.len()) };
            // Clean D-cache to PoU and invalidate I-cache so EL0 fetches the
            // newly written instructions rather than stale cache contents.
            paging::sync_icache(phys_to_virt(pa), PAGE_SIZE);
            self.tables_mut()
                .map_page(base_va + i * PAGE_SIZE, pa, USER_TEXT, &mut frames)?;
        }
        Ok(())
    }

    /// Allocates `pages` zeroed frames and maps them at `base_va` as
    /// `USER_DATA` (`rw-`, `UXN=1`, `PXN=1`, `nG=1`).
    pub fn map_zeroed_data(&mut self, base_va: usize, pages: usize) -> Result<(), &'static str> {
        assert!(
            base_va.is_multiple_of(PAGE_SIZE),
            "data base not page aligned"
        );
        let mut frames = FRAMES.lock();
        for i in 0..pages {
            let pa = self.alloc_frame(&mut frames)?;
            self.tables_mut()
                .map_page(base_va + i * PAGE_SIZE, pa, USER_DATA, &mut frames)?;
        }
        Ok(())
    }

    /// Copies `bytes` into freshly allocated zeroed frames and maps them at
    /// `base_va` as `USER_RODATA` (`r--`, `UXN=1`, `PXN=1`, `nG=1`).
    pub fn map_rodata(&mut self, base_va: usize, bytes: &[u8]) -> Result<(), &'static str> {
        assert!(
            base_va.is_multiple_of(PAGE_SIZE),
            "rodata base not page aligned"
        );
        if bytes.is_empty() {
            return Ok(());
        }
        let pages = bytes.len().div_ceil(PAGE_SIZE);
        let mut frames = FRAMES.lock();
        for i in 0..pages {
            let pa = self.alloc_frame(&mut frames)?;
            let start = i * PAGE_SIZE;
            let end = (start + PAGE_SIZE).min(bytes.len());
            let chunk = &bytes[start..end];
            let dst = phys_to_virt(pa) as *mut u8;
            // SAFETY: `pa` is a freshly allocated, zeroed frame owned solely
            // by this AddressSpace, and `chunk.len() <= PAGE_SIZE`.
            unsafe { core::ptr::copy_nonoverlapping(chunk.as_ptr(), dst, chunk.len()) };
            self.tables_mut()
                .map_page(base_va + i * PAGE_SIZE, pa, USER_RODATA, &mut frames)?;
        }
        Ok(())
    }

    /// Maps `total_size` bytes (rounded up to pages) at `base_va` as
    /// `USER_DATA` (`rw-`, `UXN=1`, `PXN=1`), initializing the first
    /// `init_bytes.len()` bytes and leaving the rest zeroed (e.g. `.data` + `.bss`).
    pub fn map_initialized_data(
        &mut self,
        base_va: usize,
        init_bytes: &[u8],
        total_size: usize,
    ) -> Result<(), &'static str> {
        assert!(
            base_va.is_multiple_of(PAGE_SIZE),
            "data base not page aligned"
        );
        assert!(init_bytes.len() <= total_size);
        if total_size == 0 {
            return Ok(());
        }
        let pages = total_size.div_ceil(PAGE_SIZE);
        let mut frames = FRAMES.lock();
        for i in 0..pages {
            let pa = self.alloc_frame(&mut frames)?;
            let start = i * PAGE_SIZE;
            if start < init_bytes.len() {
                let end = (start + PAGE_SIZE).min(init_bytes.len());
                let chunk = &init_bytes[start..end];
                let dst = phys_to_virt(pa) as *mut u8;
                // SAFETY: `pa` is a freshly allocated, zeroed frame owned solely
                // by this AddressSpace, and `chunk.len() <= PAGE_SIZE`.
                unsafe { core::ptr::copy_nonoverlapping(chunk.as_ptr(), dst, chunk.len()) };
            }
            self.tables_mut()
                .map_page(base_va + i * PAGE_SIZE, pa, USER_DATA, &mut frames)?;
        }
        Ok(())
    }

    /// Maps permanent shared read-only physical frames at `base_va` with
    /// `attrs` (`USER_TEXT` or `USER_RODATA`) without taking ownership of them.
    pub fn map_shared_pages(
        &mut self,
        base_va: usize,
        phys_frames: &[usize],
        attrs: u64,
    ) -> Result<(), &'static str> {
        assert!(
            base_va.is_multiple_of(PAGE_SIZE),
            "shared base not page aligned"
        );
        assert!(
            attrs & DESC_AP_RO != 0,
            "shared user frames must be mapped read-only"
        );
        let mut frames = FRAMES.lock();
        for (i, &pa) in phys_frames.iter().enumerate() {
            self.tables_mut()
                .map_page(base_va + i * PAGE_SIZE, pa, attrs, &mut frames)?;
        }
        Ok(())
    }

    /// Grows this process's WASM linear memory at `USER_WASM_MEM_BASE` by
    /// `delta_wasm_pages` 64 KiB pages (16 zeroed 4 KB frames each), enforcing
    /// the per-process `max_frames` quota atomically. Returns the previous page
    /// count on success.
    pub fn grow_wasm_memory(&mut self, delta_wasm_pages: usize) -> Result<usize, ()> {
        let old_pages = self.wasm_mem_pages;
        if delta_wasm_pages == 0 {
            return Ok(old_pages);
        }
        let add_frames = delta_wasm_pages
            .checked_mul(FRAMES_PER_WASM_PAGE)
            .ok_or(())?;
        let needed_owned = self.owned_frames.len().checked_add(add_frames).ok_or(())?;
        if needed_owned > self.max_frames {
            return Err(());
        }
        let new_pages = old_pages.checked_add(delta_wasm_pages).ok_or(())?;
        let base_va = USER_WASM_MEM_BASE
            .checked_add(old_pages.checked_mul(WASM_PAGE_SIZE).ok_or(())?)
            .ok_or(())?;
        let end_va = base_va
            .checked_add(delta_wasm_pages.checked_mul(WASM_PAGE_SIZE).ok_or(())?)
            .ok_or(())?;
        if end_va > USER_ADDR_LIMIT {
            return Err(());
        }

        let mut frames = FRAMES.lock();
        // Page tables for the new range come from the same allocator, so leave
        // room for them as well: one level 3 table covers 2 MiB, and any new
        // level 0 to 2 tables are at most one per level per 2 MiB region.
        // The estimate is generous and FRAMES stays locked, so the rollback
        // below should never run; it is there so that a mapping failure can
        // never panic EL1 or leave pages mapped past `wasm_mem_pages`.
        let bytes = delta_wasm_pages.checked_mul(WASM_PAGE_SIZE).ok_or(())?;
        let tables = bytes
            .div_ceil(2 << 20)
            .checked_mul(4)
            .ok_or(())?
            .checked_add(1)
            .ok_or(())?;
        if frames.free_count() < add_frames + tables {
            return Err(());
        }
        let mut mapped = 0;
        for i in 0..add_frames {
            let pa = match self.alloc_frame(&mut frames) {
                Ok(pa) => pa,
                Err(_) => break,
            };
            if self
                .tables_mut()
                .map_page(base_va + i * PAGE_SIZE, pa, USER_DATA, &mut frames)
                .is_err()
            {
                // SAFETY: `pa` was just allocated for this page, is not mapped
                // anywhere, and nothing else can see it.
                unsafe { frames.free(pa) };
                self.owned_frames.pop();
                break;
            }
            mapped += 1;
        }
        if mapped < add_frames {
            // Undo the partial growth so the process keeps a linear memory it
            // can describe: unmap and free every frame this call mapped.
            for i in 0..mapped {
                self.tables_mut().unmap_page(base_va + i * PAGE_SIZE);
            }
            // This may be the running process, so the TLB can already hold
            // the new pages. Invalidate before their frames go back.
            paging::flush_asid(self.asid);
            for _ in 0..mapped {
                if let Some(pa) = self.owned_frames.pop() {
                    // SAFETY: this frame was allocated for the page just
                    // unmapped and nothing else can see it.
                    unsafe { frames.free(pa) };
                }
            }
            return Err(());
        }
        self.wasm_mem_pages = new_pages;
        Ok(old_pages)
    }

    /// Checks that every page covering `[user_va, user_va + len)` is within
    /// the lower half and mapped with `DESC_AP_USER` (and writable if
    /// `require_write` is true).
    pub fn validate_user_range(
        &self,
        user_va: usize,
        len: usize,
        require_write: bool,
    ) -> Result<(), ()> {
        if user_va >= USER_ADDR_LIMIT {
            return Err(());
        }
        let end = user_va.checked_add(len).ok_or(())?;
        if end > USER_ADDR_LIMIT {
            return Err(());
        }
        if len == 0 {
            return Ok(());
        }
        let mut page = user_va & !(PAGE_SIZE - 1);
        while page < end {
            let (_, desc) = self.tables().translate(page).ok_or(())?;
            if desc & DESC_VALID == 0 || desc & DESC_AP_USER == 0 {
                return Err(());
            }
            if require_write && desc & DESC_AP_RO != 0 {
                return Err(());
            }
            page = page.checked_add(PAGE_SIZE).ok_or(())?;
        }
        Ok(())
    }

    /// Copies `dst.len()` bytes from user virtual address `user_va` into `dst`
    /// by walking this process's page tables and reading through `phys_to_virt`.
    /// Never dereferences untrusted lower-half addresses directly, and fails
    /// cleanly if any byte is unmapped or not EL0-accessible.
    pub fn copy_from_user(&self, user_va: usize, dst: &mut [u8]) -> Result<(), ()> {
        self.validate_user_range(user_va, dst.len(), false)?;
        let mut copied = 0;
        while copied < dst.len() {
            let va = user_va + copied;
            let (pa, _) = self.tables().translate(va).ok_or(())?;
            let page_rem = PAGE_SIZE - (va & (PAGE_SIZE - 1));
            let n = (dst.len() - copied).min(page_rem);
            let src = phys_to_virt(pa) as *const u8;
            // SAFETY: `validate_user_range` and `translate` confirmed this
            // page is a valid RAM frame mapped for EL0, and `n` stays inside
            // that single 4 KB page.
            unsafe {
                core::ptr::copy_nonoverlapping(src, dst.as_mut_ptr().add(copied), n);
            }
            copied += n;
        }
        Ok(())
    }

    /// Copies `src` into user virtual address `user_va`, verifying every page
    /// is mapped EL0-writable (`DESC_AP_USER` and `!DESC_AP_RO`).
    #[allow(dead_code)]
    pub fn copy_to_user(&self, user_va: usize, src: &[u8]) -> Result<(), ()> {
        self.validate_user_range(user_va, src.len(), true)?;
        let mut copied = 0;
        while copied < src.len() {
            let va = user_va + copied;
            let (pa, _) = self.tables().translate(va).ok_or(())?;
            let page_rem = PAGE_SIZE - (va & (PAGE_SIZE - 1));
            let n = (src.len() - copied).min(page_rem);
            let dst = phys_to_virt(pa) as *mut u8;
            // SAFETY: `validate_user_range` confirmed this page is a valid,
            // EL0-writable RAM frame, and `n` stays inside that single page.
            unsafe {
                core::ptr::copy_nonoverlapping(src.as_ptr().add(copied), dst, n);
            }
            copied += n;
        }
        Ok(())
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        assert!(
            sysreg::ttbr0_el1() != self.ttbr0,
            "cannot drop an AddressSpace while it is active in TTBR0_EL1"
        );
        // Flush any TLB entries tagged with this ASID before freeing the
        // tables or frames they pointed to, and before releasing the ASID.
        paging::flush_asid(self.asid);
        {
            let mut frames = FRAMES.lock();
            for pa in self.owned_frames.drain(..) {
                // SAFETY: every frame in `owned_frames` came from `FRAMES` and
                // belonged solely to this AddressSpace, whose mappings are now
                // inactive and flushed from the TLB.
                unsafe { frames.free(pa) };
            }
            if let Some(tables) = self.tables.take() {
                // SAFETY: TTBR0_EL1 does not point to these tables and their
                // ASID has been flushed from the TLB.
                unsafe { tables.free_tables(&mut frames) };
            }
        }
        ASIDS.lock().free(self.asid);
    }
}

// --- Process record and lifecycle --------------------------------------------

/// How a user process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitStatus {
    /// Ended cleanly by calling `SYS_EXIT(code)`.
    Exited(i64),
    /// Killed by the kernel due to an unhandled EL0 synchronous exception.
    Killed { esr: u64, far: u64 },
}

/// Kernel state for one EL0 process, shared by its thread and syscalls via Arc.
pub struct Process {
    pub pid: Pid,
    pub name: Cow<'static, str>,
    /// Immutable TTBR0_EL1 value (`(asid << 48) | l0_phys`), readable by the
    /// scheduler without taking `address_space`'s lock.
    pub ttbr0: u64,
    pub address_space: SpinLock<AddressSpace>,
    pub caps: SpinLock<CapabilityTable>,
}

impl Drop for Process {
    fn drop(&mut self) {
        // Wait handles still in the table belong to children this process
        // never waited for. Nobody else can wait for them (`SYS_SPAWN` does
        // not delegate wait handles), so their records must not outlive them.
        for cap in self.caps.lock().slots.iter().flatten() {
            if let Resource::Process { pid } = cap.resource {
                orphan(pid);
            }
        }
    }
}

struct ProcessRecord {
    pid: Pid,
    thread_id: Option<ThreadId>,
    status: Option<ExitStatus>,
    /// Nothing can wait for this process any more: the one holder of its
    /// wait handle is gone. `record_exit` drops the record instead of
    /// storing the status.
    orphaned: bool,
}

static NEXT_PID: AtomicUsize = AtomicUsize::new(1);
static PROCESSES: SpinLock<Vec<ProcessRecord>> = SpinLock::new(Vec::new());

/// Permanent physical frames holding the shared read-only `.text` and `.rodata`
/// segments of the single built-in EL0 WASM interpreter. Allocated once on
/// first `spawn_wasm` and mapped read-only into every WASM process's TTBR0_EL1.
struct SharedWasmRuntime {
    text_frames: Vec<usize>,
    rodata_frames: Vec<usize>,
}

static SHARED_WASMRT: SpinLock<Option<SharedWasmRuntime>> = SpinLock::new(None);

/// Ensures the shared read-only EL0 WASM runtime frames are allocated and
/// synced in the I-cache, returning `(text_frames, rodata_frames)` clones.
/// Fails without leaving a partial runtime behind if RAM is used up.
fn shared_wasmrt_frames() -> Result<(Vec<usize>, Vec<usize>), &'static str> {
    let mut guard = SHARED_WASMRT.lock();
    if guard.is_none() {
        let mut frames = FRAMES.lock();
        let alloc_segment = |bytes: &[u8],
                             sync_ic: bool,
                             frames: &mut FrameAllocator|
         -> Result<Vec<usize>, &'static str> {
            let pages = bytes.len().div_ceil(PAGE_SIZE);
            let mut list = Vec::with_capacity(pages);
            for i in 0..pages {
                let Some(pa) = frames.alloc_zeroed() else {
                    // Give back what this segment took; the shared runtime
                    // stays unallocated so a later spawn can retry.
                    for page in list.drain(..) {
                        // SAFETY: allocated here, never published, and
                        // nothing else can see it.
                        unsafe { frames.free(page) };
                    }
                    return Err("out of physical frames for wasmrt");
                };
                let start = i * PAGE_SIZE;
                let end = (start + PAGE_SIZE).min(bytes.len());
                let chunk = &bytes[start..end];
                let dst = phys_to_virt(pa) as *mut u8;
                // SAFETY: freshly allocated zeroed frame owned exclusively here.
                unsafe { core::ptr::copy_nonoverlapping(chunk.as_ptr(), dst, chunk.len()) };
                if sync_ic {
                    paging::sync_icache(phys_to_virt(pa), PAGE_SIZE);
                }
                list.push(pa);
            }
            Ok(list)
        };
        let text_frames = alloc_segment(wasmrt_image::TEXT_BYTES, true, &mut frames)?;
        let rodata_frames = match alloc_segment(wasmrt_image::RODATA_BYTES, false, &mut frames) {
            Ok(rodata_frames) => rodata_frames,
            Err(err) => {
                // SAFETY: the text frames were allocated here and never
                // published; nothing else can see them.
                unsafe {
                    for page in text_frames {
                        frames.free(page);
                    }
                }
                return Err(err);
            }
        };
        *guard = Some(SharedWasmRuntime {
            text_frames,
            rodata_frames,
        });
    }
    let rt = guard.as_ref().unwrap();
    Ok((rt.text_frames.clone(), rt.rodata_frames.clone()))
}

/// Spawns a new EL0 WASM process: maps the shared immutable WASM interpreter
/// (`r-x` text, `r--` rodata), private zeroed interpreter `.data`/`.bss` and
/// 32 KiB stack (above an unmapped guard page), and the `.wasm` binary mapped
/// read-only (`r--`) at `USER_WASM_BASE`. Passes `wasm_bytes.len()` in `x0`.
///
/// Fails, leaving no ASID, frame, stack or record behind, when ASIDs, frames
/// or thread slots (`sched::MAX_THREADS`) run out. `SYS_SPAWN` returns that
/// as `ENOMEM`.
pub fn spawn_wasm(
    name: impl Into<Cow<'static, str>>,
    wasm_bytes: &[u8],
    caps: CapabilityTable,
) -> Result<Pid, &'static str> {
    let name: Cow<'static, str> = name.into();
    let (text_frames, rodata_frames) = shared_wasmrt_frames()?;
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let mut space = AddressSpace::new(DEFAULT_MAX_FRAMES)?;

    // Shared immutable interpreter code (r-x, PXN=1) and constants (r--, UXN=1, PXN=1).
    space.map_shared_pages(wasmrt_image::TEXT_VA, &text_frames, USER_TEXT)?;
    if !rodata_frames.is_empty() {
        space.map_shared_pages(wasmrt_image::RODATA_VA, &rodata_frames, USER_RODATA)?;
    }
    // Private interpreter .data + .bss (rw-, UXN=1, PXN=1).
    if wasmrt_image::DATA_MEMSZ > 0 {
        space.map_initialized_data(
            wasmrt_image::DATA_VA,
            wasmrt_image::DATA_BYTES,
            wasmrt_image::DATA_MEMSZ,
        )?;
    }
    // Read-only .wasm module mapped at USER_WASM_BASE (r--, UXN=1, PXN=1).
    space.map_rodata(USER_WASM_BASE, wasm_bytes)?;
    // 32 KiB EL0 stack above an unmapped guard page.
    let stack_base = USER_STACK_TOP - USER_WASM_STACK_PAGES * PAGE_SIZE;
    space.map_zeroed_data(stack_base, USER_WASM_STACK_PAGES)?;

    let ttbr0 = space.ttbr0();
    let process = Arc::new(Process {
        pid,
        name: name.clone(),
        ttbr0,
        address_space: SpinLock::new(space),
        caps: SpinLock::new(caps),
    });

    PROCESSES.lock().push(ProcessRecord {
        pid,
        thread_id: None,
        status: None,
        orphaned: false,
    });

    // At the thread limit, or with no heap for a stack, the spawn fails.
    // `spawn_user` has then dropped `process` and its address space, so only
    // the record is left to undo.
    let thread_id = match sched::spawn_user(
        name,
        process,
        wasmrt_image::ENTRY_VA as u64,
        USER_STACK_TOP as u64,
        wasm_bytes.len() as u64,
    ) {
        Ok(id) => id,
        Err(err) => {
            let mut procs = PROCESSES.lock();
            if let Some(idx) = procs.iter().position(|r| r.pid == pid) {
                procs.swap_remove(idx);
            }
            return Err(err);
        }
    };

    let mut procs = PROCESSES.lock();
    if let Some(rec) = procs.iter_mut().find(|r| r.pid == pid) {
        rec.thread_id = Some(thread_id);
    }
    Ok(pid)
}

/// Spawns a new EL0 process from raw AArch64 machine code `code`, with
/// `data_pages` zeroed read-write pages at `USER_DATA_BASE`, a 16 KiB stack
/// above an unmapped guard page at `USER_STACK_TOP`, capability table `caps`,
/// and initial `x0 = arg0`.
#[cfg(feature = "selftest")]
pub fn spawn(
    name: &'static str,
    code: &[u8],
    data_pages: usize,
    caps: CapabilityTable,
    arg0: u64,
) -> Pid {
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let mut space = AddressSpace::new(DEFAULT_MAX_FRAMES).expect("AddressSpace::new failed");
    space
        .map_code(USER_CODE_BASE, code)
        .expect("mapping user code failed");
    if data_pages > 0 {
        space
            .map_zeroed_data(USER_DATA_BASE, data_pages)
            .expect("mapping user data failed");
    }
    // Stack pages sit directly below USER_STACK_TOP; the page below them
    // (USER_STACK_TOP - (USER_STACK_PAGES + 1) * PAGE_SIZE) is intentionally
    // unmapped as a hardware guard page.
    let stack_base = USER_STACK_TOP - USER_STACK_PAGES * PAGE_SIZE;
    space
        .map_zeroed_data(stack_base, USER_STACK_PAGES)
        .expect("mapping user stack failed");

    let ttbr0 = space.ttbr0();
    let process = Arc::new(Process {
        pid,
        name: Cow::Borrowed(name),
        ttbr0,
        address_space: SpinLock::new(space),
        caps: SpinLock::new(caps),
    });

    // Register the process before scheduling its thread so `record_exit` is
    // guaranteed to find it even if the thread runs and exits immediately.
    PROCESSES.lock().push(ProcessRecord {
        pid,
        thread_id: None,
        status: None,
        orphaned: false,
    });

    let thread_id = sched::spawn_user(
        name,
        process,
        USER_CODE_BASE as u64,
        USER_STACK_TOP as u64,
        arg0,
    )
    .expect("making the user thread failed");

    let mut procs = PROCESSES.lock();
    if let Some(rec) = procs.iter_mut().find(|r| r.pid == pid) {
        rec.thread_id = Some(thread_id);
    }
    pid
}

/// Records `status` for `pid`.
/// Records `status` for `pid`, or drops the record if nothing can wait for
/// it any more.
fn record_exit(pid: Pid, status: ExitStatus) {
    let mut procs = PROCESSES.lock();
    if let Some(idx) = procs.iter().position(|r| r.pid == pid) {
        if procs[idx].orphaned {
            procs.swap_remove(idx);
        } else {
            procs[idx].status = Some(status);
        }
    }
}

/// Notes that nothing can wait for `pid` any more: its wait handle went with
/// the process that held it. Drops the record if the process has already
/// exited, and otherwise has `record_exit` drop it.
fn orphan(pid: Pid) {
    let mut procs = PROCESSES.lock();
    if let Some(idx) = procs.iter().position(|r| r.pid == pid) {
        if procs[idx].status.is_some() {
            procs.swap_remove(idx);
        } else {
            procs[idx].orphaned = true;
        }
    }
}

/// How many process records exist: running processes, plus exited ones
/// that their parent has yet to wait for.
#[cfg(feature = "selftest")]
pub fn record_count() -> usize {
    PROCESSES.lock().len()
}

/// Ends the currently running user process cleanly with `code`. Never returns.
pub fn exit_current(code: i64) -> ! {
    let pid = sched::current_pid().expect("exit_current called from a kernel thread");
    record_exit(pid, ExitStatus::Exited(code));
    // No Arc<Process> is live on the stack here, so when the next thread drops
    // this exited thread, the Process and its AddressSpace are freed cleanly.
    sched::exit()
}

/// Kills the currently running user process after an unhandled EL0 fault.
/// The caller (`arch::trap::handle_el0_sync`) already printed the fault report.
/// Never returns.
pub fn kill_current(esr: u64, far: u64) -> ! {
    let pid = sched::current_pid().expect("kill_current called from a kernel thread");
    record_exit(pid, ExitStatus::Killed { esr, far });
    sched::exit()
}

/// Waits for process `pid` to exit (or be killed), ensures its thread and
/// address space have been reclaimed, and returns its `ExitStatus`.
///
/// A `pid` with no live process record — one already reaped, or a pid nobody
/// ever had — is an error, not a kernel invariant violation: `SYS_WAIT` takes
/// its pid from a user-visible handle, so a stale one must come back as
/// `-ECHILD` instead of panicking EL1. Only one process can hold the wait
/// handle for a pid (`SYS_SPAWN` refuses to delegate `Resource::Process` and
/// `SYS_WAIT` consumes the handle), which is what keeps the record alive until
/// its waiter arrives; the checks below are the last line of defence.
pub fn try_wait(pid: Pid) -> Result<ExitStatus, &'static str> {
    if sched::current_pid() == Some(pid) {
        return Err("a process cannot wait on itself");
    }
    let thread_id = {
        let procs = PROCESSES.lock();
        procs
            .iter()
            .find(|r| r.pid == pid)
            .ok_or("wait on unknown pid")?
            .thread_id
            .ok_or("process has no thread yet")?
    };
    sched::join(thread_id);

    let mut procs = PROCESSES.lock();
    let idx = procs
        .iter()
        .position(|r| r.pid == pid)
        .ok_or("process record vanished")?;
    let rec = procs.swap_remove(idx);
    rec.status.ok_or("joined process has no exit status")
}

/// `try_wait` for a pid the kernel spawned itself, where a missing record can
/// only be a kernel bug. EL0 reaches `try_wait` through `SYS_WAIT`, which turns
/// its error into `ECHILD`; never use this wrapper for a pid that came from an
/// untrusted handle.
pub fn wait(pid: Pid) -> ExitStatus {
    try_wait(pid).expect("wait on a pid with no live process record")
}
