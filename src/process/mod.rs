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
use crate::mm::frame::{FRAMES, FrameAllocator};
use crate::mm::paging::{self, DESC_AP_RO, DESC_AP_USER, DESC_VALID, Tables, USER_DATA, USER_TEXT};
use crate::mm::{PAGE_SIZE, phys_to_virt};
use crate::platform::{
    USER_ADDR_LIMIT, USER_CODE_BASE, USER_DATA_BASE, USER_STACK_PAGES, USER_STACK_TOP,
};
use crate::sched::{self, thread::ThreadId};
use crate::sync::SpinLock;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

pub type Pid = usize;

/// Standard handle slot for console output when granted to a process.
pub const CAP_CONSOLE_OUT: usize = 1;

/// Maximum capability handles per process.
pub const MAX_CAPS: usize = 16;

/// Default physical frame quota per process (256 KiB of private frames,
/// excluding page-table frames). Prevents a single user process from
/// exhausting RAM.
pub const DEFAULT_MAX_FRAMES: usize = 64;

/// Bitmask of permissions carried by a capability handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rights(u32);

impl Rights {
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

/// What a capability handle grants access to. M7 extends this with in-memory
/// files and `.wasm` binaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resource {
    Console,
}

/// An unforgeable kernel-held handle granting `rights` on `resource`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
            slots: [None; MAX_CAPS],
        }
    }

    /// A table granting only write access to the console on `CAP_CONSOLE_OUT`.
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

    /// Places `cap` at slot `handle`.
    pub fn insert_at(&mut self, handle: usize, cap: Capability) {
        assert!(handle < MAX_CAPS, "capability handle {handle} out of range");
        self.slots[handle] = Some(cap);
    }

    /// Looks up `handle`, or returns `None` if empty or out of range.
    pub fn get(&self, handle: usize) -> Option<Capability> {
        self.slots.get(handle).copied().flatten()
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
}

impl AddressSpace {
    /// Creates an empty user address space with a fresh ASID and level 0 table.
    pub fn new(max_frames: usize) -> Result<Self, &'static str> {
        let asid = ASIDS.lock().alloc().ok_or("out of ASIDs")?;
        let tables = {
            let mut frames = FRAMES.lock();
            Tables::new(&mut frames)
        };
        let ttbr0 = ((asid as u64) << 48) | (tables.root() as u64);
        Ok(Self {
            tables: Some(tables),
            asid,
            ttbr0,
            owned_frames: Vec::new(),
            max_frames,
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
                .map_page(base_va + i * PAGE_SIZE, pa, USER_TEXT, &mut frames);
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
                .map_page(base_va + i * PAGE_SIZE, pa, USER_DATA, &mut frames);
        }
        Ok(())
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
    pub name: &'static str,
    /// Immutable TTBR0_EL1 value (`(asid << 48) | l0_phys`), readable by the
    /// scheduler without taking `address_space`'s lock.
    pub ttbr0: u64,
    pub address_space: SpinLock<AddressSpace>,
    pub caps: SpinLock<CapabilityTable>,
}

struct ProcessRecord {
    pid: Pid,
    thread_id: Option<ThreadId>,
    status: Option<ExitStatus>,
}

static NEXT_PID: AtomicUsize = AtomicUsize::new(1);
static PROCESSES: SpinLock<Vec<ProcessRecord>> = SpinLock::new(Vec::new());

/// Spawns a new EL0 process from raw AArch64 machine code `code`, with
/// `data_pages` zeroed read-write pages at `USER_DATA_BASE`, a 16 KiB stack
/// above an unmapped guard page at `USER_STACK_TOP`, capability table `caps`,
/// and initial `x0 = arg0`.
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
        name,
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
    });

    let thread_id = sched::spawn_user(
        name,
        process,
        USER_CODE_BASE as u64,
        USER_STACK_TOP as u64,
        arg0,
    );

    let mut procs = PROCESSES.lock();
    if let Some(rec) = procs.iter_mut().find(|r| r.pid == pid) {
        rec.thread_id = Some(thread_id);
    }
    pid
}

/// Records `status` for `pid`.
fn record_exit(pid: Pid, status: ExitStatus) {
    let mut procs = PROCESSES.lock();
    if let Some(rec) = procs.iter_mut().find(|r| r.pid == pid) {
        rec.status = Some(status);
    }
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
pub fn wait(pid: Pid) -> ExitStatus {
    let thread_id = {
        let procs = PROCESSES.lock();
        procs
            .iter()
            .find(|r| r.pid == pid)
            .and_then(|r| r.thread_id)
            .expect("wait on unknown pid")
    };
    sched::join(thread_id);

    let mut procs = PROCESSES.lock();
    let idx = procs
        .iter()
        .position(|r| r.pid == pid)
        .expect("process record vanished");
    let rec = procs.swap_remove(idx);
    rec.status.expect("joined process has no exit status")
}
