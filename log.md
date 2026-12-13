# basekernel log

## 2026-12-13 — Read-write FAT16/FAT32 adapter and VFS integration

**Result.** Added a zero-dependency, read-write FAT16/FAT32 filesystem adapter
(8.3 short names) behind a storage-agnostic `BlockDevice` trait, backed by a
sparse `RamDisk` and wired into the kernel's VFS, capability table, EL0 WASM
runtime/SDK, and interactive shell. The shipping kernel mounts a 4 MiB FAT16
RAM disk at `/disk` alongside the read-only built-in files (`sh.wasm`,
`hello.wasm`, `readme.txt`). All 45 checks in `scripts/test.sh` pass with zero
warnings in both shipping and `--features selftest` builds.

How the pieces fit:

- **Block layer (`src/fs/block.rs`)**: `BlockDevice` trait (512-byte sectors:
  `sector_size`, `sector_count`, `read_sector`, `write_sector`, `flush`) and
  `RamDisk`, backed by a sparse `BTreeMap<u64, Box<[u8; 512]>>`. Unwritten
  sectors read as zeroes and allocate nothing; writing all zeroes frees the
  slot. That lets spec-compliant FAT16 (>= 4085 clusters, >= 2 MiB) and FAT32
  (>= 65 525 clusters, >= 32 MiB) volumes run inside the 4 MiB kernel heap
  using only a few KiB until written. A future `virtio-blk` driver just
  implements `BlockDevice`.
- **FAT16/FAT32 adapter (`src/fs/fat.rs`)**:
  - Auto-detects FAT16 vs FAT32 strictly from `CountOfClusters` per Microsoft's
    `fatgen103` spec (rejecting FAT12 and malformed BPBs), and falls back to
    scanning an MBR partition table at LBA 0 if sector 0 is not itself a BPB.
  - 8.3 short-name encoder/decoder with case-insensitive lookup and `DIR_NTRes`
    case-preservation flags (`0x08` lower base, `0x10` lower ext); skips `.`,
    `..`, volume labels, and LFN entries when listing so subtree confinement
    holds.
  - Full read-write support: cluster allocation/freeing with cycle guards,
    dual-FAT mirror sync (preserving FAT32's reserved top 4 bits), zeroed new
    clusters and sparse write-past-EOF gap zeroing, shrink/grow/zero truncate,
    nested subdirectories with `.`/`..` initialization and multi-sector
    directory growth, non-empty `rmdir` refusal, and stale handle validation
    after unlink/slot reuse.
  - In-kernel `format_fat` for both FAT16 and FAT32 (with FAT32 backup boot
    sector and FSInfo).
- **VFS, capabilities, and syscalls (`src/fs/mod.rs`, `src/process/mod.rs`,
  `src/syscall/mod.rs`)**:
  - Unified `FileNode` and `DirNode` traits implemented by `StaticFile`/`StaticDir`,
    `FatFile`/`FatDir`, and `MountDir` (combining the read-only `ROOT_DIRECTORY`
    with the writable FAT16 mount at `/disk`). `fs::root()` formats `/disk`
    lazily so early boot heap tests (`m4-vec`) see an untouched single-block heap.
  - `Resource::File(Arc<dyn FileNode>)` and `Resource::Directory(Arc<dyn DirNode>)`;
    `SYS_READ` and `SYS_PWRITE` copy in 512-byte chunks so `address_space` and
    filesystem locks are never nested.
  - Added 5 syscalls (all <= 4 args, reusing `raw_syscall4`): `SYS_PWRITE` (13),
    `SYS_CREATE` (14), `SYS_MKDIR` (15), `SYS_UNLINK` (16), `SYS_TRUNCATE` (17).
    Capability attenuation is enforced end-to-end (`EPERM` without `Rights::WRITE`;
    `EROFS` when a writable cap targets a read-only static node).
- **EL0 WASM runtime, SDK, and shell (`user/wasmrt/`, `user/apps/sdk.rs`,
  `user/apps/sh.rs`)**:
  - Bridged the 5 new host imports in `wasmrt` (keeping `HostFn::Write = 0` so
    `wasmrt_data.bin` remains 0 bytes).
  - Added `io::Write`, `OpenOptions::{create, create_new, truncate}`,
    `File::{create, write_at, set_len}`, `Dir::{create_file, create_dir, remove, write}`,
    and top-level `fs::{write, create_dir, remove}` to `sdk.rs`.
  - Extended `sh.wasm` with `ls [path]`, `cat <path>`, `write <path> <text...>`,
    `mkdir <path>`, and `rm <path>`.
- **Console burst fix (`src/console.rs`)**: found while running `ship-fat`
  (a 148-byte command script pasted in one burst): `handle_receive_interrupt`
  drained the whole UART FIFO while only keeping 32 bytes in its stack array,
  silently dropping the rest after echoing them. Draining in 32-byte chunks into
  a 512-byte `INPUT_BUFFER` (still without nesting `CONSOLE` and `INPUT_BUFFER`)
  fixed it.

**New checks** in `scripts/test.sh` (45 total):
- `m7-fat-kernel`: exercises FAT16 (1 and 2 sectors/cluster), FAT32 (1
  sector/cluster), multi-cluster reads/writes, truncate, sparse gap zeroing,
  nested dirs + multi-sector growth, stale handles, MBR partition detection,
  FAT12 rejection, read-only mode, FAT mirror parity, zero cluster leaks, and
  zero heap leaks.
- `m7-wasm-fat` (`user/tests/fat_test.rs`): exercises all read-write syscalls
  from EL0, spawning a `.wasm` binary stored on FAT (`hello.was`), read-only
  capability attenuation (`EPERM`), static root refusal (`EROFS`), and zero
  frame/heap leaks.
- `ship-fat`: boots the shipping kernel and interactively runs `mkdir`, `write`,
  `ls`, `cat`, read-only refusal on `/`, and `rm` against `/disk`.

## 2026-12-13 — Tests out of the shipping kernel

**The problem.** Every build was the test build. On a normal `cargo run`,
the shell's `ls` listed `oob.wasm`, `bad.wasm`, `storm.wasm`, `hog.wasm`,
`secret.txt` and five more test files next to `sh.wasm`, and `run` could start
them. The kernel image held all of `selftest.rs`, the M6 assembly test
programs (`src/user/`) and `fs_test.wasm`. `-append test=panic` on a normal
boot panicked it. Some test hooks also sat on shipping paths, such as the
`ENTER_PRESSED` flag that the UART interrupt handler set for `test=echo`.

**The fix: a `selftest` cargo feature.** It is a feature, not a crate, so the
no-dependencies rule holds. `cargo build`/`cargo run` make the shipping
kernel; `--features selftest` makes the test kernel, which still serves every
test through `-append test=NAME`. That keeps the reason behind the old
"no feature flags" decision (no rebuild per test), so PLAN.md's row changed
rather than the mechanism.

- Test code moved under one gated module: `src/selftest/mod.rs` (was
  `selftest.rs`), `programs.rs` + `programs.S` (were `src/user/`), and the
  new `fixtures.rs`, the test apps and test data. Fixtures form their own
  directory, so even in the test kernel the shell's root holds only what
  ships.
- Test apps moved to `user/tests/` (they include `../apps/sdk.rs`). build.rs
  builds them only when `CARGO_FEATURE_SELFTEST` is set. Cargo gives each
  feature set its own `OUT_DIR` and caches both, so switching costs nothing.
- The shipping root is `sh.wasm`, `hello.wasm` and `readme.txt`. `readme.txt`
  began as a test file, but it describes the system, and `cat` (M7b) will
  want something to read. `wasm_caps` still reads it through `fs::find`.
- The shipping build's dead-code warnings listed every test-only item. Each
  got `#[cfg(feature = "selftest")]`: `semihosting::command_line`,
  `timer::tick_counter`, `heap::stats`, `sched::{spawn, thread_count, stats}`,
  `process::{spawn, record_count}`, `CapabilityTable::with_console_write`,
  `AddressSpace::map_code`, and the M6 layout and fault-test constants in
  platform.rs. Two exceptions:
  - `ENTER_PRESSED` is gone. `test=echo` now reads the console input queue
    until `\r`, so the IRQ handler has no test state left in it.
  - `fs::Entry::Directory` is real FS format that the syscalls handle, and the
    shipped tree just has no subdirectory yet. It gets
    `expect(dead_code)` in the shipping build only, so adding a shipped
    directory turns that into a warning to remove it.
- `main_loop` (only `test=uptime` called it since the shell took over
  `kmain`) became `selftest::uptime`.

**New checks** in `scripts/test.sh`, which now builds both kernels and keeps
copies in `target/test-output/` (the shipping one is built second, so
`target/.../debug/basekernel` stays the shipping kernel for `cargo run` and
lldb):

- `ship-no-tests`: the shipping ELF contains none of the markers `selftest`
  (module paths in symbols and panic locations), the name of each
  `user/tests/*.rs` app, or the data file names in `fixtures.rs`. Each marker
  must also be found in the test kernel, otherwise the search proves nothing.
- `ship-shell`: booted with `-append test=panic`, the shipping kernel ignores
  it, starts the shell, and exits 0 after `exit`.
- `ship-ls`: the shell's `ls` lists exactly `hello.wasm readme.txt sh.wasm`.
  Adding a shipped file means changing this list on purpose.

**Checked that the checks fail.** With `secret.txt` added back to
`fs/mod.rs`, `ship-no-tests` and `ship-ls` both fail and name it. With the
`cfg` removed from `mod selftest`, the shipping build fails to compile (82
errors: the test apps are not built for it and the gated helpers are
missing), which is the strongest guard of all. All 42 checks pass, and
`cargo build` and `cargo clippy` are warning-free with and without the
feature.

**Running one test by hand** is now
`cargo run --features selftest -- -append test=NAME`.

## 2026-12-10 — ELL-105: a thread limit, and orphans' records are reaped

**The bug.** Every EL0 process has a kernel thread with a 16 KiB stack on
the 4 MiB kernel heap, and nothing limited how many could exist. A process
tree that keeps spawning (a process with EXEC on a `.wasm` file can pass
that right on to its children) filled the heap. The next allocation anywhere in the kernel then
aborted EL1 through `handle_alloc_error`.

**The fix.**

- `sched::MAX_THREADS` = 64 thread records (1 MiB of stacks). A counter is
  raised when a record is made and lowered in `Thread`'s `Drop`. User
  threads take a place with one atomic check-and-increment, so two spawns
  cannot both get the last one. Kernel threads count but are never refused.
- `Stack::new`, `new_thread` and `spawn_user` return an error instead of
  aborting. `spawn_wasm` removes the process record it made, so `SYS_SPAWN`
  returns `ENOMEM` and leaves nothing behind.
- Records of children that nobody waited for are reaped. `process::wait` was
  the only thing that removed a record, so a parent exiting without waiting
  leaked one per child for good. Now `Process`'s `Drop` orphans each child
  whose wait handle it still held: the record goes at once if the child has
  exited, or in `record_exit` when it does. Since ELL-103 a wait handle has
  exactly one holder, so nothing else could have waited for it.

**Why not the PR's process limit.** The PR also capped `PROCESSES.len()` at
48. That list held the unreaped records of orphans, so after 48 of them every
later spawn failed for good. With orphans reaped, the
records are bounded by the threads that hold wait handles (15 handles each),
and the thread limit is enough.

**Test.** `test=proc_exhaust` (check `m7-proc-exhaust`, apps `storm.wasm` and
`hog.wasm`). With IRQs masked, the kernel spawns storm and then sleeping hogs
until four thread slots are left. Storm spawns a quick `child.wasm` it never
waits for, then hogs until `SYS_SPAWN` refuses, which must be `ENOMEM`. It
then exits without waiting. Once every thread is gone, records, threads and
frames must be back to where they started, and at the limit the heap must
still be at least half free. Without the limit, storm runs into `EMFILE` and
exits 2. Without the reaping, 5 records leak per run. The test takes about
2 s: hogs sleep 150 ticks so they are still alive when storm reaches the
limit.

## 2026-12-10 - Process wait handles are not delegable

**The bug.** `SYS_SPAWN` copied any listed parent capability into the child,
including a `Resource::Process` handle. Two holders of the wait handle for one
pid could then both call `SYS_WAIT`: each consumes its own handle, so the second
call reached `process::wait(pid)` after the first had already removed the
process record, and `.expect("wait on unknown pid")` panicked EL1. An
unprivileged EL0 app could therefore stop the machine, killing every sibling
process and the console session with it.

**The fix.**

- `sys_spawn` refuses a `Resource::Process` parent handle with `EPERM`, so a
  child's wait handle stays with the process that spawned the child. That is
  the only way such a handle is ever minted, so exactly one process can reap a
  pid. `SYS_WAIT` consumes the handle; `SYS_CLOSE` still refuses it.
- `process::try_wait` returns `Result<ExitStatus, _>` instead of panicking, and
  also refuses to wait on the caller's own pid (which would make `sched::join`
  panic). `SYS_WAIT` turns its error into `-ECHILD` (new errno, `sdk.rs` too).
  `process::wait` stays as the kernel-side wrapper that `expect`s, for pids the
  kernel spawned itself (`kmain`'s shell, selftest); no EL0 path reaches it.

**Tests.** New `test=wasm_delegation` (`delegator.wasm` -> `child.wasm`,
check `m7-wasm-delegation`). The delegator spawns a child and then tries to
pass the child's wait handle to a second child, which must fail with `EPERM`.
It reaps the child once and gets `EBADF` the second time. Without the
`sys_spawn` check the delegator exits 2. The kernel side then calls
`try_wait` on the already reaped delegator pid and requires an error. The
check also asserts that frames are reclaimed. With the fix, EL0 has no way to
reach the `ECHILD` path, so that `try_wait` call is the only test of it.

**Contract change for `.wasm` app authors.** `wait` on a Process handle whose
pid has no live record returns `ECHILD` rather than killing the machine, and
`spawn` with a Process handle in its spec list returns `EPERM`. No shipped app
did either.

## 2026-12-10 — ELL-104: frame exhaustion is ENOMEM, not a panic

**Result.** No allocation on a user-driven path panics EL1 any more when RAM
runs out. `Tables::new`, `Tables::map` and `Tables::map_page` return a
`Result`, so `new_table`'s `alloc_zeroed` failure is an error instead of
`expect("out of memory for page tables")`. `SYS_MEM_GROW` and `SYS_SPAWN` now
report `ENOMEM` instead, and the process and its siblings keep running.

- `AddressSpace::new` frees the ASID it took if the level 0 table cannot be
  allocated, so a failed spawn leaks neither.
- `grow_wasm_memory` reserves room for the page tables the new range needs
  (one level 3 table per 2 MiB, plus headroom), and if a mapping still fails
  it unmaps and frees every frame the call mapped and returns `Err`, leaving
  `wasm_mem_pages` unchanged. `Tables::unmap_page` is new for that rollback.
  With the reserve and FRAMES held throughout, the rollback cannot run today,
  so no test reaches it.
- The rollback invalidates the ASID between unmapping and freeing: the
  process is usually the running one, so the TLB may already hold the new
  pages, and a freed frame must not stay reachable through a stale entry.
  `invalidate_asid` (mmu.S) now starts with `dsb nshst`, so the cleared
  descriptors reach the table walker before the TLBI. Otherwise a walk
  between the store and the TLBI could cache the old entry again. QEMU
  catches neither omission.
- `shared_wasmrt_frames` returns a `Result` and gives back a partial segment,
  so a spawn under memory pressure can retry instead of dying.
- Boot-time callers (`mm::init`, `selftest`) `.expect`: there is no process to
  return an error to yet.

New check `m7-page-oom` (`test=page_oom`): the test holds every frame but one,
so a mapping in a fresh region gets its data frame but not a page table, and
`grow_wasm_memory` cannot fit either. Both must fail cleanly, the address must
stay unmapped, and every frame must come back. Before the change this boot
ended in `PANIC at src/mm/paging.rs: out of memory for page tables`.

## 2026-12-09 - M7B Shell 🎉👋

A lot of this written by hand for fun, so no sloppy log entry for this one...

- Made a global allocator. So userland can now use Vec, String, etc.
- Simple command parsing

## 2026-12-09 — M7a done: WASM userland (no shell yet)

**Result.** Real Rust programs compiled with `rustc --target wasm32-unknown-unknown`
now execute inside isolated EL0 sandboxes on `basekernel`, powered by a
from-scratch, zero-dependency, zero-JIT WebAssembly 1.0 interpreter (`wasmrt`)
running in EL0. The kernel (EL1) parses zero untrusted `.wasm` bytecode and
zero ELFs at runtime. `scripts/test.sh` now has 34 checks, all passing across
EL1 and EL2 boots with zero QEMU guest errors and zero frame/heap leaks.

How it works:

- **Single immutable EL0 runtime (`user/wasmrt/`)**:
  - Standalone `#![no_std]`, `#![no_main]`, zero-crate Rust binary linked at
    `USER_CODE_BASE` (`0x0040_0000`) with page-aligned `.text` (`23 KiB`),
    `.rodata` (`2.3 KiB`), and all-zero `.bss` (`0 B` in `.data`, ~115 KiB
    zeroed `.bss` holding `Module` and `Vm` so the 32 KiB EL0 stack stays small).
  - `user/wasmrt/src/start.S` provides `_start` (receives `wasm_len` in `x0`,
    calls `wasmrt_main`, exits via `SYS_EXIT`) and `raw_syscall4` (`svc #0`).
  - `user/wasmrt/src/parser.rs`: zero-alloc, zero-panic WebAssembly 1.0 binary
    parser (magic/version, LEB128 with overflow checks, Type/Import/Function/
    Table/Memory/Global/Export/Start/Element/Code/Data sections).
  - `user/wasmrt/src/exec.rs`: stack-machine interpreter covering all MVP
    control flow (`block`/`loop`/`if`/`else`/`br`/`br_if`/`br_table`/`call`/
    `call_indirect` with signature CFI), locals/globals, all `i32`/`i64`
    loads/stores/comparisons/arithmetic/shifts/rotates/sign-ext + bulk memory
    (`memory.copy`/`memory.fill`), and `memory.grow` via `SYS_MEM_GROW`.
    All linear-memory accesses check 64-bit effective addresses
    `(base as u64) + (offset as u64) + width <= mem_bytes`.
- **Shared read-only runtime frames & zero EL1 ELF parsing** (`build.rs`,
  `src/process/mod.rs`):
  - `build.rs` compiles `user/wasmrt` for `aarch64-unknown-none-softfloat`,
    extracts its 3 `PT_LOAD` segments on the host into `$OUT_DIR/wasmrt_*.bin`
    and `wasmrt_layout.rs`, and compiles each app in `user/apps/` to
    `wasm32-unknown-unknown` (`-C target-cpu=mvp -C link-arg=-zstack-size=16384`).
  - `process::spawn_wasm` maps **one shared physical copy** of `wasmrt`'s
    `.text` (`USER_TEXT`: `r-x`, `PXN=1`) and `.rodata` (`USER_RODATA`: `r--`,
    `UXN=1`, `PXN=1`) into every WASM process's `TTBR0_EL1`, plus private
    zeroed `.bss`, a 32 KiB stack above an unmapped guard page, and the `.wasm`
    binary mapped read-only (`USER_RODATA`) at `USER_WASM_BASE` (`0x0100_0000`).
  - WASM linear memory lives at `USER_WASM_MEM_BASE` (`0x2000_0000`) and grows
    on demand in 64 KiB pages (16 zeroed 4 KB frames each) via `SYS_MEM_GROW`,
    capped by the per-process frame quota (`DEFAULT_MAX_FRAMES = 256` = 1 MiB)
    with unmapped guard space above it.
- **In-memory FS and capability syscalls** (`src/fs/mod.rs`, `src/syscall/mod.rs`):
  - Read-only in-memory FS holds `hello.wasm`, `compute.wasm`, `reader.wasm`,
    `spawner.wasm`, `child.wasm`, `oob.wasm`, `bad.wasm`, `readme.txt`, `secret.txt`.
  - Added `SYS_READ` (offset-based read on `Resource::File` + `Rights::READ`),
    `SYS_SPAWN` (requires `Resource::File` + `Rights::EXEC`, delegates only
    explicitly listed parent handles with attenuated rights, reserves parent's
    `Resource::Process` wait slot up front so `EMFILE` creates no orphans),
    `SYS_WAIT` (consumes `Resource::Process` + `Rights::WAIT`), `SYS_MEM_GROW`,
    and `SYS_UPTIME`.

New checks in `scripts/test.sh` (4 checks, 34 total):

- `m7-wasm-hello-el1`/`-el2`: runs two `hello.wasm` and one `compute.wasm`
  (recursion, `i64` math, `br_table`, `call_indirect`, `memory.grow`)
  concurrently, verifying output and exact zero frame/heap leaks on exit.
- `m7-wasm-caps`: `reader.wasm` reads granted `readme.txt` and gets `EBADF` on
  handle 5; `spawner.wasm` verifies `spawn(secret.txt)` returns `EPERM`, spawns
  `child.wasm` delegating only console write (withholding `secret.txt`),
  `child.wasm` confirms handle 3 returns `EBADF`, and parent confirms waiting
  twice returns `EBADF`.
- `m7-wasm-trap`: `oob.wasm` traps cleanly with exit `130` (`TRAP_OOB`) and
  corrupt `bad.wasm` traps with exit `129` (`TRAP_PARSE`) while a healthy
  `hello.wasm` finishes and all frames are reclaimed.

**Bugs injected to confirm the tests catch them (and prove two-ring defense).**

- Disable `mem_ea` bounds check inside `wasmrt/src/exec.rs`: `oob.wasm`
  immediately hit the **Ring-2 hardware MMU guard** (`ESR 0x92000007`, EL0
  read translation fault level 3 at `FAR 0x20010012`) and was killed by EL1
  without touching the kernel or sibling `hello.wasm`, while `m7-wasm-trap`
  caught that Ring-1 didn't trap cleanly (`Killed` instead of `Exited(130)`).
- Remove `Rights::EXEC` check in `sys_spawn`: `m7-wasm-caps` failed
  immediately (`spawner.wasm` exited `1`).

**Decisions.**

- _Zero `.data` in `wasmrt`:_ making `HostFn::Write = 0`, `ValType::I32 = 0`,
  `LabelKind::Function = 0`, and storing `func_idx + 1` in `Vm::table` keeps
  all ~115 KiB of `MODULE` and `VM` in `.bss`, shrinking `wasmrt_data.bin`
  from 115 KiB to 0 bytes.
- _Shared read-only runtime frames:_ `AddressSpace::map_shared_pages` maps
  `wasmrt`'s `.text` and `.rodata` without adding them to `owned_frames`, so
  all WASM processes share one 28 KiB physical copy of the interpreter.
- _`-C link-arg=-zstack-size=16384 --strip-all` for `.wasm` apps:_ Rust's
  default 1 MiB WASM stack would require 16 WASM pages per app; 16 KiB keeps
  each `.wasm` app to 1 initial 64 KiB page and 69 B–3.3 KiB on disk.

## 2026-12-09 — M6 done: userspace, isolation and capabilities

**Result.** EL0 user processes with per-process `TTBR0_EL1` page tables,
8-bit ASIDs, capability-gated syscalls (`write`, `exit`, `yield`, `getpid`,
`sleep`), timer preemption from EL0, strict hardware boundary enforcement, and
full frame/heap reclamation. `scripts/test.sh` now has 30 checks (all passing
on EL1 and EL2 boots, zero QEMU guest errors).

How it works:

- **Entering EL0** (`arch/user.S`, `enter_user`): masks IRQs (`msr daifset, #2`),
  resets `SP_EL1` to the top of the thread's 16 KiB kernel stack, programs
  `ELR_EL1 = entry_pc`, `SP_EL0 = USER_STACK_TOP`, `SPSR_EL1 = EL0t` (`0`,
  DAIF unmasked), puts the explicit initial argument in `x0`, **zeroes `x1`–`x30`**
  so no kernel registers leak to EL0, and executes `eret`.
- **Exception vectors** (`arch/vectors.S`, `arch/trap.rs`):
  - Slot 8 (`0x400`, EL0 AArch64 sync) calls `handle_el0_sync`. It captures
    `ESR_EL1` and `FAR_EL1` immediately while IRQs are still masked. For
    `svc #0` (`EC = 0x15`, `ISS = 0`), it unmasks IRQs, dispatches to
    `syscall::dispatch`, and masks IRQs before returning to `exception_return`.
    (`ELR_EL1` already points to the instruction _after_ `SVC`, unlike `BRK`.)
    Any other EL0 synchronous exception prints the fault report via
    `console::unlocked()` and kills the offending process without disturbing
    the kernel or other processes.
  - Slot 9 (`0x480`, EL0 AArch64 IRQ) now routes to `handle_irq` so timer and
    UART interrupts preempt EL0 processes transparently.
  - `exception_return` explicitly masks IRQs (`msr daifset, #2`) before
    `RESTORE_FRAME` + `eret` so an interrupt cannot arrive between restoring
    `ELR_EL1`/`SPSR_EL1` and `eret`.
- **Per-process address spaces and ASIDs** (`process/mod.rs`, `mm/paging.rs`,
  `arch/mmu.S`):
  - Each process allocates a unique 8-bit ASID (`1..=255`; ASID `0` is reserved
    for `mm::empty_ttbr0()` used by kernel threads).
  - User descriptors set `DESC_AP_USER` (bit 6), `DESC_NG` (bit 11, non-Global
    so TLB entries are tagged by ASID), and `DESC_PXN` (bit 53, kernel can
    never execute user memory). Code is mapped `USER_TEXT` (`r-x`), data and
    stack are `USER_DATA` (`rw-`, `DESC_UXN` set: strict W^X).
  - Every frame allocated for user memory is zeroed via `FrameAllocator::alloc_zeroed`.
    When copying user code into frames, `sync_icache_range` (`mmu.S`) cleans
    D-cache lines to PoU with `dc cvau` (using `CTR_EL0.DminLine`) and runs
    `ic iallu` + `dsb nsh` + `isb` so any VIPT user VA alias sees the new code.
  - User stacks (16 KiB at `0x1000_0000`) sit above an unmapped guard page, and
    the lowest 4 MiB is unmapped.
  - `sched::switch_away` calls `switch_user_tables` (`dsb ishst; msr ttbr0_el1; isb`)
    whenever the next thread has a different `ttbr0` before `context_switch`,
    guaranteeing `TTBR0_EL1` never points to a dead process's tables when
    `finish_switch` drops it. `AddressSpace::drop` asserts it is inactive,
    invalidates its ASID with `tlbi aside1` (`invalidate_asid` in `mmu.S`),
    frees all owned frames and page-table frames, and returns the ASID.
- **Capabilities and user pointer safety** (`process/mod.rs`, `syscall/mod.rs`):
  - Each process has a 16-slot `CapabilityTable` (no ambient authority).
    `SYS_WRITE` requires a valid handle with `Resource::Console` and
    `Rights::WRITE`; missing handles return `-EBADF`, insufficient rights
    return `-EPERM`.
  - `AddressSpace::copy_from_user` / `copy_to_user` reject addresses `>= USER_ADDR_LIMIT`
    (`1 << 48`) or overflowing `va + len`, walk the process's page tables to
    check `DESC_VALID`, `DESC_AP_USER` (and `!DESC_AP_RO` for writes), and
    copy through `phys_to_virt`. The kernel never directly dereferences
    untrusted lower-half pointers, and `sys_write` never nests locks
    (`SCHEDULER`, `caps`, `address_space`, `CONSOLE` are each taken alone).
- **Pure-assembly EL0 programs** (`user/programs.S`, `user/mod.rs`): assembled
  into `.rodata.user_progs` (non-executable in kernel space) and copied into
  user frames. Includes `user_worker`, `user_preempt`, `user_touch_kernel`,
  `user_write_code`, `user_exec_stack`, `user_stack_overflow`, `user_priv_insn`,
  `user_bad_syscalls`, and `user_cap_denied`.

New checks in `scripts/test.sh` (6 checks, 30 total):

- `m6-user-el1`/`-el2`: soils 16 recycled frames with `0xAA`, runs two
  `user_worker` processes concurrently. Verifies `x1`–`x30 == 0` on entry,
  `getpid`, zeroed data frames, `write`, `yield`, `sleep`, separate `TTBR0_EL1`
  data at the same `USER_DATA_BASE`, register preservation across `SVC` and
  switches, and zero frame/heap leaks afterwards.
- `m6-user-preempt`: two busy-looping EL0 processes with no yields/sleeps,
  verifying EL0 timer preemption (slot 9) and register preservation (`x19`–`x28`).
- `m6-user-fault-el1`/`-el2`: runs a healthy sibling alongside 5 adversarial
  EL0 processes (`touch-kernel` EC `0x24` DFSC `0x0f`, `write-code` EC `0x24`
  WnR DFSC `0x0f`, `exec-stack` EC `0x20` IFSC `0x0f`, `stack-guard` EC `0x24`
  WnR DFSC `0x07`, `priv-insn` `mrs sctlr_el1` EC `0x00`). All 5 are killed,
  the healthy sibling exits 0, and every frame is reclaimed.
- `m6-user-caps`: checks kernel/null/overflow/partial-page/upper-half-alias
  pointers (`EFAULT`), ungranted/empty capabilities (`EBADF`), read-only
  console capability (`EPERM`), unknown syscall (`ENOSYS`), and `copy_to_user`
  refusing `USER_TEXT`.

**Bugs injected to confirm the tests catch them.**

- `alloc` instead of `alloc_zeroed` for user frames: `m6-user` fails with
  `Exited(12)` (dirty `0xAA` byte seen in `USER_DATA_BASE`).
- Skip zeroing `x3` in `enter_user` (leaking `kernel_stack_top`): `m6-user`
  fails with `Exited(10)` (entry register-leak check).
- Drop `DESC_UXN` from `USER_DATA`: `m6-user-fault` fails (`exec-stack was not
killed: Exited(99)` — it ran the `RET` on its stack).
- Drop `user_va >= USER_ADDR_LIMIT` in `validate_user_range`: `m6-user-caps`
  fails with `Exited(7)` (and prints 4 bytes of user code!) because
  `Tables::translate` only indexes bits `[47:0]` and aliased
  `KERNEL_VIRT_OFFSET + USER_CODE_BASE` onto `USER_CODE_BASE`.
- Drop `Rights::WRITE` check in `sys_write`: `m6-user-caps` fails (`ro-caps`
  prints `A` and exits `1` instead of getting `EPERM`).

**Decisions.**

- _Security-first two-ring roadmap for M7:_ instead of an ELF loader and native
  userland, M7 will run a single immutable (`r-x`) zero-JIT WASM interpreter in
  EL0 with every user program stored as `.wasm`. EL1 stays a tiny TCB (no
  untrusted bytecode or ELF parser in EL1); hardware EL0 + capabilities contain
  runtime bugs while WASM CFI/sandboxing contains application bugs.
- _Unbox `Start` before `enter_user`:_ `thread_start` unboxes `Start::User`
  before calling `enter_user` (which resets `SP_EL1` and never returns) so no
  `Box` or `Arc<Process>` leaks on the discarded stack.
- _Don't print stale `FAR_EL1` on non-abort kills:_ `mrs sctlr_el1` from EL0
  traps as `EC = 0x00`, which leaves `FAR_EL1` holding the previous abort's
  address; the kill summary prints `FAR` only for aborts and PC alignment
  faults with `FnV = 0`.
- _8-bit ASIDs (`1..=255`):_ works unconditionally on every ARMv8-A CPU without
  probing `ID_AA64MMFR0_EL1.ASIDBits`, and avoids full TLB flushes on context
  switches (`TLBI ASIDE1` only when an address space is destroyed).

## 2026-12-09 — M5 done: threads

**Result.** Kernel threads with their own 16 KiB heap stacks, a round-robin
run queue, preemption at every timer tick, and `yield_now`, `sleep_until`,
`sleep_ticks`, `exit`, `join`. `test=threads` prints, with no yields
anywhere:

```
thread A: step 0
thread B: step 0
thread C: step 0
thread A: step 1
...
thread C: step 4
test=threads: interleaved by 18 preemptions, registers intact
```

`test=switch` reports 10 010 switches between 4 threads in about 0.08 s
including boot.

How it works:

- **`context_switch(old, new)`** (`arch/switch.S`) stores x19–x28, x29, x30
  and SP in `*old`, loads them from `*new`, does a CLREX and RETs into the
  new thread. Offsets come from `sched::thread::Context` (const operands
  plus a size assertion).
- **A new thread** gets a Context with x30 = `thread_trampoline`, SP = its
  stack top, x29 = 0, and x19 = a pointer to its boxed closure. The first
  switch "returns" into the trampoline, which calls `thread_start`. That
  frees exited threads, unmasks IRQs, runs the closure, then `exit`s.
- **Preemption**: `handle_irq` calls `sched::on_tick` after the GIC EOI. It
  wakes due sleepers and switches if another thread is ready. The preempted
  thread's full register state is in the trap frame on its own stack, and
  it leaves the handler through `eret` when switched back in.
- **Queues** (`sched/mod.rs`): `current`, `ready` (FIFO), `sleeping`,
  `exited`, plus the idle thread (WFI loop), which runs only when nothing
  else is ready. Thread records are boxed so they never move.
- **Locking**: `switch_away` masks IRQs, prepares the switch under the
  scheduler lock, drops the lock, and only then calls `context_switch`.
  Safe on one core: any SpinLock masks IRQs, so a lock holder is never
  preempted, and `yield`/`sleep`/`exit` assert IRQs are unmasked (no lock
  held, not in a handler).
- **Exited threads** can't free the stack they are running on. They wait
  in `exited` until the next thread runs; `finish_switch` frees them.
- **Stack canary**: a known u64 at each stack's lowest address, checked on
  every scheduler entry (every tick, yield, sleep, exit).
- The main loop now sleeps until each second instead of WFI-ing, so it
  doesn't hold the CPU.

`scripts/test.sh` has 24 checks (about 8 s). New ones:

- `m5-threads-el1`/`-el2`: three threads that never yield. The kernel asserts
  each thread's first line came before every other thread's last, which is
  impossible without preemption. While spinning, each holds known values in
  x0–x7 and x20–x28 inside an asm loop and checks them after the preemptions.
- `m5-switch`: 4 threads × 2 500 yields, each carrying state compared against
  a yield-free run. Each yield happens inside an asm block that holds known
  values in x19–x29 (`yield_checking_registers`). Afterwards the heap is
  exactly as before (measured after a warm-up round), so every stack and
  record was freed.
- `m4-vec` now accepts any heap size in its message. The scheduler keeps
  17 KiB for good (idle stack, two thread records). The kernel still asserts
  "same as before, one block".

**Bugs injected to confirm the tests catch them.**

- Switch threads before the EOI: `m5-threads` hangs. While the first thread
  is switched out mid-handler, the GIC holds back the next tick.
- New threads start with IRQs masked: hangs (no ticks), and `m5-switch`
  panics in `yield_now`'s IRQs-masked assertion.
- The tick never preempts: `m5-threads` fails its interleaving assertion.
  The uptime checks and `m5-switch` hang: the idle thread keeps the CPU
  forever once it gets it.
- Exited threads never freed: `m5-switch`'s heap check fails.
- **context_switch doesn't restore x21/x22: at first, all 24 checks
  passed.** A debug build keeps Rust locals in stack slots, not in
  callee-saved registers, so nothing depended on x19–x28 surviving a
  switch. The stress test's state was on the (correctly switched) stack.
  Fixed by `yield_checking_registers`. Now the bug panics with thread 0's
  x21/x22 holding thread 3's seed + 2/+ 3. Restoring lr but not fp (x29) is
  caught the same way.
- Stack overflow, as a one-off experiment rather than a test: a thread
  recursed 100 × 256+ bytes (about 25 KiB) on its 16 KiB stack. The canary
  check first ran only on a real switch-out, so the thread went on past a
  `yield_now` that had nothing to switch to. Moved the check before the
  early return; now it panics at that yield ("thread 2 (deep) overflowed its
  stack"). Not kept as a test: the overflow scribbles about 9 KiB over
  whatever heap memory lies below, and only survives because nothing vital
  happens to be there.

**Decisions.**

- _Time slice = one tick (10 ms)._ Simplest round robin; every tick switches
  if anything else is ready.
- _Closures for threads_ (`spawn(name, move || ...)`), boxed twice so one
  register carries the pointer through the trampoline.
- _`join` polls once a tick_ instead of keeping wait queues. Fine for tests;
  real blocking (wait queues) can come when something needs it.
- _The idle thread is not in the run queue_, so a yield with nothing else
  ready is a no-op rather than a switch to idle and back.
- _CLREX in context_switch_: a thread interrupted between LDXR and STXR
  must not have its reservation completed by another thread's STXR. QEMU
  can't show the difference.

**Known limits.**

- Single core only. With SMP, another core could pick up the old thread
  between the lock being dropped and `context_switch` saving it. That needs
  a handover (keep the lock across the switch, or an "on CPU" flag), plus
  per-core current/idle.
- No guard pages: the canary detects overflow only after the fact, by the
  next tick at the latest, and the overflow has already corrupted the heap
  below the stack.
- The boot thread's 64 KiB stack has no canary (it isn't a heap stack).
- Sleeping threads are kept in an unsorted Vec, scanned every tick.

## 2026-12-09 — M4 done: memory

**Result.** The kernel runs in the upper half of the address space on page
tables it builds itself, with a heap. A boot prints:

```
mm: RAM 0x40000000-0x48000000 (128 MiB), from the device tree at 0x40000000 (1048576 bytes)
mm: on the kernel's own page tables (71 frames): text r-x, rodata r--, data rw-, lower half unmapped
mm: heap 4096 KiB, 31371 frames free; running at pc 0xffff000040109110, sp 0xffff00004012c8b0
```

How it works:

1. **linker.ld** links the kernel at `KERNEL_VIRT_OFFSET` (0xffff_0000_0000_0000)
   plus its physical address, with `AT(...)` giving each section its physical
   load address. The ELF entry is `_start_phys` (0x4010_0000), and QEMU loads
   each segment at its `p_paddr`. `ASSERT`s check that the offset matches
   platform.rs and that the image fits in the boot tables' 1 GB of RAM.
2. **boot.S** runs at the physical address with the MMU off, using only
   ADR/ADRP. It sets MAIR_EL1 (Attr0 Device-nGnRnE, Attr1 Normal WB), TCR_EL1
   (T0SZ = T1SZ = 16, 4 KB granules, WB inner-shareable walks, IPS from
   ID_AA64MMFR0_EL1.PARange via BFI), and TTBR0 = TTBR1 = `boot_l0`. Then
   TLBI VMALLE1 + DSB NSH + ISB, and SCTLR_EL1 |= M, C, I, followed by ISB,
   IC IALLU, DSB, ISB. It jumps to the upper half with `ldr x0, =upper_half;
br x0`, then sets SP, VBAR_EL1 and zeroes BSS there.
3. **The boot tables are static data** in `.rodata.boot_tables`, filled in
   by the linker: `boot_l0[0]` points to `boot_l1`, whose entry 0 maps 0–1 GB
   as a Device block and entry 1 maps 1–2 GB (RAM) as a Normal block. The
   same tables serve both halves, giving the identity map and the upper half
   at once.
4. **`mm::init`** (Rust) reads RAM from the device tree (`src/dtb.rs`). It
   puts a fixed 4 MiB heap right after the kernel image and gives the rest of
   RAM to the frame allocator. It builds 4-level tables of 4 KB pages: all of
   RAM at phys_to_virt, with text r-x, rodata r--, everything else rw- and
   execute-never, plus the GIC and UART as Device rw-. The lower half gets an
   empty level 0 table.
5. **`replace_kernel_tables`** (`arch/mmu.S`) switches with break-before-make.
   It branches to its own physical address (running through the identity
   map), sets TTBR1 = empty, TLBI, then TTBR1 = kernel tables. It branches
   back up, sets TTBR0 = empty, TLBI.
6. **The heap** (`mm/heap.rs`) is a first-fit, address-sorted free list. The
   nodes live inside the free blocks, and freed blocks merge with free
   neighbours. `#[global_allocator]` makes Box/Vec/String work.
   **The frame allocator** (`mm/frame.rs`) bump-allocates never-used frames
   and keeps freed ones on an intrusive stack.

71 table frames for 128 MiB: L0 + L1 + L2 + 64 L3 for RAM, then 1 L2 and
2 L3 for the devices (the GIC's two parts share a 2 MB region), and the empty
L0. With `-m 1G` it is 519, with 3 GiB 1545 (0.7 s to boot).

`scripts/test.sh` has 21 checks (about 7 s). These are new:

- `m4-upper-el1`/`-el2`: RAM from the device tree, PC and SP in the upper
  half once the identity map is gone, and the timer still works.
- `m4-ram`: `-m 1G` gives 1024 MiB, so the size really comes from the
  device tree.
- `m4-vec`:
  - Vec growth, a 4 KB-aligned Box and `format!` work.
  - 64 × 1 MiB pass through the 4 MiB heap.
  - The heap ends as one free block of its starting size.
- `m4-frames`: free, then alloc gives the same frames back (LIFO).
- `m4-null`: ESR `0x96000004`, read, translation fault level 0, FAR 0.
- `m4-rodata`, `m4-text`: ESR `0x9600004f`, write, permission fault level 3,
  with FAR = the address the test printed.
- `m4-nx`: ESR `0x8600000f`, instruction abort, permission fault level 3,
  ELR = FAR = the jump target in .data.
- `m2-unmapped` is updated. It now writes to phys_to_virt(0x0b00_0000) and
  gets ESR `0x96000046`, a translation fault at level 2. (Levels 0 and 1
  exist for the device area; the level 2 entry for that 2 MB doesn't.)

**Finding: QEMU silently drops the device tree if it doesn't fit below the
kernel.** AGENTS.md said QEMU puts it at 0x4000_0000 for ELF kernels, so the
kernel was linked at 0x4008_0000. The first M4 boot panicked with "no device
tree magic number". The QEMU monitor with `-S` showed zeros at 0x4000_0000,
and `info roms` listed no `dtb` blob at all.

I probed with one-segment ELFs at three load addresses:

- 0x4008_0000: no DTB.
- 0x4010_0000: DTB at 0x4000_0000, `size=0x100000`.
- 0x4020_0000: DTB at 0x4000_0000, `size=0x100000`.

QEMU 11.1.4 always makes the blob 1 MiB (not packed) and skips it, with no
message, when it would overlap the kernel. So the kernel has never had a
device tree; nothing read it before M4. It is now linked at 0x4010_0000,
exactly 1 MiB in. The panic message names this cause.

(A first probe without a linker script misled me: lld put the ELF headers in
a segment at 0x20_0000, which changed QEMU's placement logic. Use `-T` with
an explicit SECTIONS for such probes.)

**Bugs injected to confirm the tests catch them.**

- Access flag missing on RAM mappings: all 21 checks hang. The first access
  through the new tables faults, and so does fetching the vector table.
- Text mapped writable: only `m4-text` fails.
- Heap never merges with the following block: only `m4-vec` fails.
- Identity map left in TTBR0: `m4-null` fails. The null read returns flash
  contents.
- Device tree `#size-cells` ignored: RAM size 0, so every check fails.
- Freed frames not put back on the list: `m4-frames` fails.
- No TLB flush at all in `replace_kernel_tables`: `m4-rodata`, `-text`
  and `-nx` fail. The kernel keeps running on **stale boot-table
  translations, which are writable and executable**, so the permission
  faults never come.
- **Not caught, and not catchable on QEMU:**
  - _TCR_EL1.TG1 = 0b00_ (writing TG1 with TG0's 4 KB encoding). The
    reserved value means "an IMPLEMENTATION DEFINED supported granule", and
    QEMU picks 4 KB, so it works. Real hardware need not.
  - _No TLB flush between break and make._ QEMU doesn't model TLB conflict
    aborts, and the later flush fixes the end state.
  - Missing cache maintenance (`ic iallu`, DSB before a table switch) is
    invisible too: QEMU has no caches.

  These sequences follow the architecture, not what QEMU tolerates.

**Decisions.**

- _The temporary boot tables are assembly data, not Rust code._ Compiled
  Rust holds absolute upper-half addresses (vtables, string pointers in
  `fmt::Arguments`), so no Rust may run before the MMU is on and the kernel
  is in the upper half. Static tables need no code to build, no zeroing and
  no cache maintenance with the MMU off. The real tables are still built in
  Rust, as planned.
- _One offset for everything:_ the kernel image and all of RAM and the
  devices sit at physical + 0xffff_0000_0000_0000. The kernel image is part
  of the RAM mapping. `mm::phys_to_virt` is the only translation.
- _BSS is zeroed after the MMU is on_, through the cache, so a stale cache
  line can't hide the zeroes.
- _4 KB pages only_, no 2 MB blocks: one code path, and permissions can
  change at any page. It costs 0.2 % of RAM in tables (each 4 KB level 3
  table maps 2 MB), and 3 GiB still boots in 0.7 s.
- _A fixed 4 MiB heap_ after the image. Growing it would mean mapping pages
  into a heap range at run time; not needed yet.
- _The frame allocator can free_ (an intrusive LIFO list), which M6 will
  need for process memory. It is small and tested now.
- _The null test uses inline `ldr`_: in debug builds `read_volatile(null)`
  is caught by Rust's own precondition check and panics before any load.
- _`replace_kernel_tables` flushes with `tlbi vmalle1` (this core only)._
  The secondary cores are off. With SMP, changes to shared tables need the
  broadcast `vmalle1is` and `dsb ish`.

**Known limits.**

- No guard page under the boot stack. An overflow would also recurse in the
  exception handler, which pushes onto the same stack. Both want a separate
  exception stack; that waits until it is needed.
- The heap cannot grow, and the frame allocator cannot hand out contiguous
  runs.
- `/reserved-memory` and the FDT memory reservation block are ignored (QEMU
  virt has neither), and only the first `reg` region of the first memory
  node is used.
- The boot tables map 1 GB of RAM as Normal even with less RAM present. That
  is fine on QEMU; real hardware might speculatively access the hole.
- With `-m` above 1 GiB, RAM outside the boot block is mapped only once the
  kernel tables are live. Nothing touches it before then: table frames come
  from just above the kernel.
- The heap's `FreeBlock` asserts catch overlapping frees, but not a free with
  the wrong layout size inside an allocated block.

## 2026-12-09 — M3 done: interrupts and a clock

**Result.** A normal boot (`cargo run`) now runs until QEMU is closed
(Ctrl-A X). It prints `timer: counter at 62500000 Hz, ticking at 100 Hz`,
then `uptime Ns` once a second, and echoes typed characters, with Enter as a
new line and backspace erasing. Typing `hi therx`, DEL, `e`, CR came back as
`hi therx\b \be\r\n`, which a terminal shows as `hi there`. QEMU reported no
guest errors.

How the pieces fit:

- **GICv2** (`drivers/gic.rs`): PMR = 0xff, CPU interface and distributor
  enabled for Group 0. Timer (ID 30) and UART (ID 33) are enabled at
  priority 0x80, and the UART is targeted at core 0.
- **Timer** (`drivers/timer.rs`): the EL1 physical timer, steered by
  CNTP_CVAL_EL0. Each tick sets the compare value to the previous one plus
  CNTFRQ/100, so it doesn't drift.
- **UART receive**: UARTIMSC RX and RT. The handler drains the FIFO, echoes,
  then clears the interrupt.
- **IRQ path**: vectors.S slot 5 calls `handle_irq` (`src/interrupts.rs`),
  which reads GICC_IAR, dispatches by ID, then writes GICC_EOIR. Spurious
  ID 1023 gets no EOI.
- **DAIF** (`arch/daif.rs`): `msr daifclr/daifset, #2` for the I bit, and
  `mrs`/`msr daif` to save and restore.

`scripts/test.sh` now has twelve checks (about 6 s):

- `m3-uptime-el1` / `-el2`: `uptime 1s` and `2s`, and at least 2 s of real
  time.
- `m3-echo`: types `hello\r` one second in.
- `m3-lock`: holding a SpinLock masks IRQs, and dropping it unmasks them.

**Bugs injected to confirm the tests catch them.**

1. _SpinLock without masking_ (DAIFSet removed): `m3-lock` panics.
2. _No EOI_: the first IRQ stays active in the GIC. The CPU interface's
   running priority stays at 0x80, so nothing of equal priority (all our
   interrupts) is signalled again, and uptime and echo both hang.
3. _Timer deadline not moved_: an **interrupt storm**, 80,802 IRQs in 1 s
   under `-d int` instead of 100. The line stays raised, every ERET takes
   the IRQ again at once, and the main loop never runs an instruction
   (livelock). I had expected the "too fast" check to catch it; it is caught
   as a hang instead.
4. _CNTHCTL_EL2 left 0_: on EL2 entry, EL1's first timer register access
   traps to EL2, whose vector table is the garbage at VBAR_EL2 = 0.
   `m1-el2` and `m3-uptime-el2` hang. This is why M1 set EL1PCEN/EL1PCTEN.

**Findings.**

- CNTFRQ_EL0 is 62.5 MHz on `-cpu cortex-a72`, so a tick is 625 000
  counts.
- QEMU's `virt` GIC has no Security Extensions, so everything starts in
  Group 0, signalled as IRQ (GICC_CTLR.FIQEn = 0). Enabling Group 0 in
  GICD_CTLR and GICC_CTLR is enough.
- Device tree `timer` node: PPIs 13, 14, 11, 10 (secure physical,
  non-secure physical, virtual, hypervisor), all level-triggered. Ours is 14,
  ID 30.

**Decisions.**

- _SpinLock always masks IRQs_ (save DAIF, mask, take; release, restore).
  The plan listed this for M5, but the UART handler takes the console lock,
  so AGENTS.md's M3 rule needs it now. One lock type means the wrong one
  can't be picked. The guard is `!Send`, because its saved DAIF belongs to
  this core. PLAN.md's M5 line is updated.
- _IRQs save the full trap frame_ like every other exception. It costs a
  few stores, and M5's preemption will switch threads from the timer IRQ
  using that frame.
- _Echo happens in the IRQ handler_, and the uptime line in the main loop.
  So the console lock is taken in both contexts, the case the masking
  exists for.
- _Timer writes are followed by ISB_ (the `write_sysreg_fn!` macro), so the
  new deadline has lowered the interrupt line before the EOI. The handler
  also checks CNTP_CTL.ISTATUS and ignores an IRQ without it.
- _The panic handler masks IRQs first_, so handlers can't print into a
  report.
- _Tests run after `interrupts::init`_, and the kernel exits after them. A
  plain boot runs forever, so the M1 checks pass `test=boot`.
- _Main loop: WFI, then check._ An IRQ landing between the check and WFI
  costs at most one tick (10 ms) of delay, not a lost wake-up.

**Known limits.**

- Echo and uptime lines interleave: typing across a second boundary splits
  the input around `uptime Ns`. A line editor belongs with the shell (M7).
- The echo test relies on a 1 s delay before typing. The UART is ready
  within milliseconds of boot, but a very overloaded machine could still
  lose the race.
- The UART handler prints with IRQs masked, so a long paste delays timer
  ticks. Ticks are not lost, because the compare value catches up.

## 2026-12-09 — M2 done: exceptions

**Result.** boot.S points VBAR_EL1 at the 16-slot table in
`src/arch/vectors.S`. Every slot saves a 272-byte `TrapFrame` (x0–x30,
SP_EL0, ELR_EL1, SPSR_EL1), calls `handle_exception(frame, slot)` in
`src/arch/trap.rs`, restores the frame and ERETs. The handler decodes
ESR_EL1/FAR_EL1 and prints a register dump. A BRK resumes at ELR + 4;
anything else panics. `scripts/test.sh` runs `m2-brk` and `m2-unmapped` once
entering at EL1 and once at EL2, eight checks in all, under 0.5 s.

**Checked against the disassembly.**

- BRK: ELR `0x400857e8` is `brk #0x2a`, and execution resumed at
  `0x400857ec`, the `mov x8, #1` after it. ESR `0xf200002a`: EC `0x3c`,
  IL = 1, immediate `0x2a`.
- Unmapped write: ELR `0x40085748` is `str w8, [x9]`, and the dump shows
  x8 = `0xdead`, x9 = `0x0b000000`. ESR `0x96000050`: EC `0x25`, WnR = 1,
  DFSC `0x10`.

**Findings.**

- _With the MMU off, QEMU turns an access to an unassigned physical address
  into a synchronous external abort_ (DFSC `0x10`), with FAR_EL1 valid.
  `0x0b00_0000`, between the virtio-mmio slots and the platform bus at
  `0x0c00_0000`, has nothing behind it in any `virt` configuration. It is
  `platform::UNASSIGNED_ADDR`. Address 0 would not fault: it is flash.
- _The `.org` slot guard works._ Six extra NOPs per slot fail the build with
  `invalid .org offset '128' (at offset '132')`. A closing `.org 16 * 0x80`
  guards slot 15 and makes the table exactly 2 KB, so `exception_return`
  starts at +0x800.
- _An EL2 entry leaves exceptions at EL1 on QEMU_, because QEMU resets
  MDCR_EL2 to 0. boot.S does not set MDCR_EL2. On real hardware TDE might not
  be 0, which would send BRK to EL2. Setting it properly also means copying
  PMCR_EL0.N into MDCR_EL2.HPMN for the performance counters, so it waits
  until it matters.

**Bugs injected to confirm the tests catch them.**

- No `elr += 4`: the BRK traps forever and the check times out.
- `elr += 8`: "the instruction after BRK did not run".
- Restore with `ldp x9, x8`: "registers changed across the exception". x9
  came back as 0, x8's saved value.

**Decisions.**

- _Full save in every slot_ (27 of the 32 instructions) rather than a tiny
  stub that branches to shared code. Each slot is self-contained and easy to
  read in a disassembly. `.org` catches overflow at build time.
- _The handler gets the slot number_ (`mov x1, #slot`) rather than one Rust
  function per slot. `slot / 4` is the origin and `slot % 4` the kind.
- _Frame offsets come from Rust_ via `offset_of!`/`size_of` as `const`
  operands, with compile-time assertions that `x` is at offset 0 (the STP
  pairs assume it) and that the size is a multiple of 16.
- _Reports use `console::unlocked()`_, like the panic handler. A synchronous
  exception can't be masked, so it can arrive while this core holds the
  console lock. Rule from here on: code on a synchronous exception path must
  not take a lock the interrupted code might hold.
- _Fatal exceptions panic_ after the report. That gives one stopping path and
  exit status 101.
- _ESR is decoded only for synchronous exceptions and SError_ (IRQ and FIQ
  don't update it). _FAR is printed only for aborts and PC alignment faults_,
  and not when ISS.FnV says it is invalid.
- _Tests moved to `src/selftest.rs`_; the panic check now greps that file.

**Known limits.**

- Handlers run on the interrupted code's stack (SP_EL1). A fault caused by a
  stack overflow would fault again while pushing the frame, and loop. A
  separate exception stack belongs with threads (M5).
- An IRQ now lands in slot 5 (`0x280`) and panics as "unhandled IRQ". M3
  replaces that with GIC dispatch.

## 2026-12-09 — M1 done: landing in Rust

**Result.** `cargo run` prints `basekernel: entered at EL1` and `Hello from
EL1`, then QEMU exits with status 0. The EL in "Hello" is read from CurrentEL
at run time, so it shows where Rust really runs. `scripts/test.sh` has four
checks:

- `m1-el1`: default boot.
- `m1-el2`: `virtualization=on`, which prints `entered at EL2`, then
  `Hello from EL1`.
- `m1-smp`: `-smp 4`.
- `m1-panic`: `-append test=panic`. It expects
  `PANIC at src/main.rs:48:30: …` and exit status 101.

The panic check reads the expected line and column from the source. Every
check fails if QEMU's `-d guest_errors` reports anything. The M0 `!` check is
gone, because `_start` no longer prints it. The hello checks cover the same
ground.

**Bugs injected to confirm the tests catch them.**

- _Writing 0 to HCR_EL2 (RW clear)_ makes `m1-el2` hang. `-d int` explains it:
  SPSR*EL2 asks for AArch64 EL1, but RW = 0 says EL1 is AArch32. That makes
  the ERET an \_illegal exception return*. The CPU stays at EL2 and sets
  PSTATE.IL (bit 20 of the saved SPSR `0x1003c9`). The next instruction
  raises ESR EC `0x0E`, "Illegal Execution state", and jumps to VBAR_EL2 +
  0x200 = `0x200`. Useful to recognise in M2.
- _Skipping `console::init()`_ fails every check with QEMU's
  `PL011 data written to disabled UART`.

**Findings.**

- _With `-smp`, secondary cores do not enter `_start` on QEMU virt._ This
  contradicts AGENTS.md. An `-smp 4` boot of the M0 kernel printed one `!`,
  not four. The device tree has a `psci` node with `method = "hvc"`: QEMU
  emulates PSCI firmware, and cores 1 to 3 start powered off until someone
  calls PSCI `CPU_ON`. boot.S still checks MPIDR_EL1 and parks any core that
  isn't 0, as the plan asks, but nothing in QEMU exercises that path.
- _lld relaxes ADRP + ADD into NOP + ADR_ when the target is within ±1 MB.
  So the disassembly of boot.S shows `nop; adr` where the source says
  `adrp; add`. It is still PC-relative.
- _QEMU's semihosting command line_ is the kernel path, then the `-append`
  words: `target/…/basekernel a b`.
- _memset and memcmp_ come from `compiler_builtins`, part of the toolchain's
  sysroot. Nothing references memcpy or memmove yet.
- _BSS zeroing is untested._ QEMU's ELF loader already zeroes BSS, so the
  tests cannot tell whether boot.S's loop works. The loop is four
  instructions; read it if BSS ever looks wrong on another loader.

**Decisions.**

- _Tests are chosen at run time:_ `-append test=NAME` is read through
  semihosting `SYS_GET_CMDLINE`. This keeps one binary instead of a cargo
  feature and a rebuild per test, which matters from M2, where each fault
  needs its own test. An unknown name panics, so a typo in test.sh fails
  loudly.
- _Semihosting is a two-instruction naked function_ (`hlt #0xf000; ret`). The
  calling convention already puts the operation in `x0` and the block pointer
  in `x1`, so Rust builds the parameter blocks.
- _System register bits live in `arch/sysreg.rs`_ and reach boot.S as `const`
  operands, the same mechanism as the addresses. SCTLR_EL1 (`0x30d00818`) does
  not fit one MOV, so boot.S builds it with MOVZ + MOVK using assembler
  expressions on the one constant.
- _SCTLR_EL1 is set explicitly at EL1_, whichever way we arrived, because its
  reset value is partly UNKNOWN. It sets RES1, SA and SA0, with the MMU and
  caches off.
- _The EL2 drop also sets CNTHCTL_EL2_ (EL1PCTEN, EL1PCEN) and zeroes
  CNTVOFF_EL2. Otherwise M3's timer accesses would trap to EL2 only on
  `virtualization=on` boots, a confusing bug to meet later.
- _EL3 entry (`secure=on`) parks silently._ It is out of scope.
- _The console is a `SpinLock<Pl011>`._ The panic handler skips the lock and
  writes through its own `Pl011`, so a panic while the lock is held still
  prints. A second panic during the report exits at once.
- _Panic exit status is 101_, as for a Rust program.
- _PL011 init follows the TRM:_ disable, wait for !BUSY, flush with FEN = 0,
  set IBRD/FBRD (24 MHz / (16 × 115200) → 13 + 1/64), write LCR_H last
  because it latches the divisor, mask and clear interrupts, enable. QEMU
  ignores the baud rate, but real hardware needs it.

**Caveat for real hardware.** SpinLock and the panic flag use LDXR/STXR
(exclusive load/store; ARMv8.0 has no LSE atomics). With the MMU off, every
data access is Device-nGnRnE, and the architecture does not guarantee that
exclusives work on Device memory. QEMU does not care. On real hardware, don't
rely on atomics before M4 maps RAM as Normal cacheable memory.

**For M2.** VBAR_EL1 is still at its reset value, which QEMU sets to 0, so
any exception now jumps to `0x200` and hangs. M2's vector table fixes that, and the HCR_EL2
experiment above is a ready-made example of an exception to decode. Tests
for M2's faults can be added as new `test=` names in `run_requested_test`.

## 2026-12-09 — M0 done: toolchain and first character

**Result.** `cargo run` boots QEMU and prints `!`. `scripts/test.sh` passes, and
fails as it should when the character is changed to `?`. The same image also
prints `!` under `-M virt,virtualization=on` (entry at EL2).

**Installed.** QEMU 11.1.4 (Homebrew), target `aarch64-unknown-none-softfloat`,
`llvm-tools`, `cargo-binutils` 0.4.0. Rust is pinned to 1.98.0 in
`rust-toolchain.toml` with `llvm-tools`, `clippy` and `rustfmt`. The first cargo
call auto-installed that toolchain with only the minimal components, so clippy
was missing until it was added to the file. `rustup install` also updated
rustup from 1.29.1 to 1.29.3. GNU `timeout` comes from Homebrew coreutils.

**What runs.** `_start` in `src/arch/boot.S` is five instructions: MOVZ the
UART base into `x0`, STRB `'!'` to UARTDR (offset 0), then a WFE loop. The
image is one 20-byte LOAD segment at `0x4008_0000`, and the entry point is
`_start`.

**Decisions.**

- _Constants reach assembly as `global_asm!` `const` operands._
  `src/arch/mod.rs` passes `UART0_BASE = const platform::UART0_BASE`, and
  boot.S writes `{UART0_BASE}`. Every address stays in `src/platform.rs`. The
  same mechanism will carry trap frame offsets (`offset_of!`) in M2.
  Cost: the .S file is a Rust format string, so every literal brace must be
  doubled, comments included.
- _The linker script is passed from `build.rs`_, not `.cargo/config.toml`. That
  gives an absolute path, and `rerun-if-changed=linker.ld` relinks when the
  script changes.
- _Unwind tables are discarded in linker.ld._ See below.

**Things that broke.**

- A comment in boot.S that read "`{NAME}` is replaced…" failed the build with
  "there is no argument named `NAME`". The format parser does not skip
  comments.
- The first link put `.eh_frame_hdr` and `.eh_frame` (0x28 bytes) at
  `0x4008_0000` as orphan sections, which pushed `_start` to `0x4008_0028`. QEMU
  jumps to the ELF entry, so it would still have run. But "the image starts
  with the first instruction" matters later, for raw-binary loading and for
  reading dumps. With `panic = "abort"` nothing unwinds, so `/DISCARD/` them.

**For M1.**

- QEMU with `-d guest_errors` prints _"PL011 data written to disabled UART"_.
  UARTCR resets with UARTEN = 0. QEMU transmits anyway, but real hardware does
  not, so the M1 PL011 driver must set UARTCR.UARTEN and TXE (and RXE for M3).
- The M0 test expects exit 124 (the time limit stopped QEMU), because nothing
  can exit yet. M1 adds a semihosting exit, so this check gets replaced by one
  that looks for `Hello from EL1` and a clean exit code.
