# basekernel — plan

A from-scratch hobby kernel for 64-bit ARM, written in Rust with hand-written assembly at every point where the CPU is touched directly. It runs on QEMU's `virt` machine. The goal is fun and understanding, so we write the low-level pieces ourselves instead of pulling in crates.

## Decisions

| Topic | Choice | Why |
|---|---|---|
| Architecture | AArch64 (ARMv8-A), little-endian | Modern ARM, clean exception model, well emulated |
| Machine | QEMU `virt`, `-cpu cortex-a72`, 128 MB RAM, 1 core at first | Simple, documented, no firmware blobs needed |
| Rust target | `aarch64-unknown-none-softfloat` | Kernel never touches FP/SIMD, so trap frames stay small |
| Toolchain | Stable Rust, `no_std`, `no_main`, `panic = "abort"` | Naked functions and `global_asm!` are stable; nightly is not needed |
| Dependencies | Zero crates in the kernel | We write the UART, GIC, MMU and allocator code ourselves |
| Boot | `qemu -kernel kernel.elf`, no bootloader | QEMU loads the ELF and jumps to `_start` |
| Console | PL011 UART at `0x0900_0000`, `-nographic` | Serial in the terminal |
| Exit and tests | Semihosting `SYS_EXIT` (`-semihosting`) | Lets a test end QEMU with an exit code |
| Choosing a test | `-append test=NAME`, read with semihosting `SYS_GET_CMDLINE`, in a test kernel built with `--features selftest` | One test kernel serves every test, so no rebuild per test; the shipping kernel (`cargo build`) holds no test code, test apps or test files, and ignores `test=` (changed 2026-12-13, see log.md) |
| Kernel address space | Everything at physical + `0xFFFF_0000_0000_0000`: the kernel image, all of RAM, the devices. Lower half empty until M6 | One translation (`mm::phys_to_virt`); the image is part of the RAM mapping |
| Boot page tables | Two static 1 GB blocks in boot.S's rodata; Rust then builds 4 KB-page tables and switches with break-before-make | Rust holds absolute upper-half addresses, so it must not run before the MMU is on |
| Kernel heap | Fixed 4 MiB after the kernel image; first-fit free list that merges neighbours | Smallest allocator that reuses memory; growth can come later |
| Scheduling | Round robin, one-tick (10 ms) slices, preemption in the timer IRQ after the EOI; 16 KiB heap stacks with a canary; at most 64 threads (`MAX_THREADS`), so EL0 spawns get `ENOMEM` long before the heap runs out | Simplest policy that shows preemption; SpinLocks mask IRQs, so a lock holder is never preempted |
| Userspace & security | Two-ring isolation: every process runs in EL0 with its own `TTBR0_EL1` (ASID, W^X, `PXN=1`, guard pages, zeroed frames) and a kernel-enforced capability table; M7 runs a zero-JIT WASM interpreter in EL0 so every user program is `.wasm` and EL1 parses no untrusted bytecode | Defense in depth with a tiny EL1 TCB: hardware isolation contains runtime bugs, WASM CFI/sandboxing contains app bugs, capabilities remove ambient authority |

### How Rust and assembly split

Assembly owns everything the CPU defines; Rust owns everything we define.

- **Assembly** (`.S` files pulled in with `global_asm!`, plus naked functions): `_start`, the EL2 to EL1 drop, stack and BSS setup, the exception vector table, trap frame save and restore, context switch, syscall entry and exit, the enable-MMU sequence, and the first userspace programs.
- **Rust**: drivers, allocators, page-table construction, scheduler policy, syscall implementations, the shell. Rust runs only once boot.S has turned the MMU on and jumped to the upper half; the temporary boot tables are static data in boot.S.
- System registers are read and written through our own small `mrs`/`msr` wrappers, not a helper crate.
- Constants that assembly needs (device addresses, later trap frame offsets) are defined once in Rust and passed in as `global_asm!` `const` operands, written `{NAME}` in the `.S` file. That makes each `.S` file a Rust format string, so literal braces must be doubled, even in comments.

Each milestone below names its assembly piece, so every step includes some.

## Memory map (QEMU `virt`)

| Address | What |
|---|---|
| `0x0800_0000` | GICv2 distributor |
| `0x0801_0000` | GICv2 CPU interface |
| `0x0900_0000` | PL011 UART (interrupt ID 33) |
| `0x0a00_0000` | virtio-mmio slots |
| `0x4000_0000` | Start of RAM; QEMU puts the 1 MiB device tree here for ELF kernels, if it fits below the kernel |
| `0x4010_0000` | Kernel load address (physical) |

The EL1 physical timer fires interrupt ID 30.

Since M4 the kernel runs in the upper half of the address space: 48-bit addresses, 4 KB pages, everything at `0xFFFF_0000_0000_0000` plus its physical address. So the kernel starts at `0xFFFF_0000_4010_0000` and the UART is at `0xFFFF_0000_0900_0000`. The 4 MiB heap follows the kernel image, and the rest of RAM belongs to the frame allocator. The lower half maps nothing, so a null pointer faults.

## Layout

```
basekernel/
  AGENTS.md            rules for working in this repo
  PLAN.md              this file
  log.md               dated notes: what worked, what broke, why
  Cargo.toml
  .cargo/config.toml   target, linker script, QEMU as the cargo runner
  rust-toolchain.toml  pins the toolchain (1.98.0) and target
  build.rs             passes linker.ld to the linker; builds wasmrt and the .wasm apps
                       (user/tests/ only with --features selftest)
  linker.ld
  src/
    main.rs            kmain, panic handler
    interrupts.rs      GIC setup and IRQ dispatch
    selftest/          test kernel only (--features selftest): boot-time tests chosen with
                       -append test=NAME (mod.rs), M6 assembly test programs (programs.rs/.S),
                       test apps and test data (fixtures.rs)
    platform.rs        memory map addresses and interrupt IDs, as constants
    console.rs         print!/println! on UART0
    sync.rs            SpinLock
    dtb.rs             minimal device tree reader (finds RAM)
    arch/              boot.S, vectors.S, mmu.S, switch.S, sysreg.rs, trap.rs, daif.rs, semihosting.rs
    drivers/           mmio.rs (volatile register wrapper), uart.rs, gic.rs, timer.rs
    mm/                mod.rs (init, phys_to_virt), frame.rs, paging.rs, heap.rs
    sched/             mod.rs (run queues, spawn/yield/sleep/exit/join, preemption), thread.rs
    process/           mod.rs (AddressSpace, Process, capability table, spawn/wait)
    syscall/           mod.rs (SVC dispatch, read/pwrite/open/create/mkdir/unlink/truncate, user copy)
    fs/                mod.rs (VFS traits, static root, mount at /disk), block.rs (BlockDevice, RamDisk),
                       fat.rs (read-write FAT16/FAT32 adapter and formatter, 8.3 short names)
  user/
    wasmrt/            the EL0 WASM interpreter, shared by every process
    apps/              shipped .wasm apps, and sdk.rs, which every app includes
    tests/             .wasm apps only the tests run, built only with --features selftest
  scripts/test.sh      builds both kernels, boots QEMU headless, checks serial output and exit code,
                       and checks that the shipping kernel holds no test code
```

## Milestones

Each milestone ends with something visible in the terminal and a test in `scripts/test.sh`.

### M0 — Toolchain and first character ✅ (2026-12-09)
- Install: `brew install qemu`, `rustup target add aarch64-unknown-none-softfloat`, `cargo install cargo-binutils` with `rustup component add llvm-tools`.
- Create the crate, linker script and cargo runner so `cargo run` boots QEMU.
- **Assembly:** `_start` writes `!` to the UART data register and parks the core with `wfe`. No Rust runs yet.
- **Done when:** `cargo run` prints `!` and `scripts/test.sh` sees it.

### M1 — Landing in Rust ✅ (2026-12-09)
- **Assembly:** check `CurrentEL`, drop from EL2 to EL1 if needed, park secondary cores, set the stack pointer, zero BSS, branch to `kmain`. A semihosting exit stub.
- **Rust:** PL011 driver, `print!`/`println!`, panic handler that prints the message and exits QEMU with a failure code.
- **Done when:** `Hello from EL1` prints, a deliberate panic prints file and line, and both the default boot and `-M virt,virtualization=on` (starts at EL2) work.

### M2 — Exceptions ✅ (2026-12-09)
- **Assembly:** the 16-entry vector table, a macro that saves `x0`–`x30`, `sp_el0`, `elr_el1` and `spsr_el1` into a trap frame, and the matching restore with `eret`.
- **Rust:** decode `esr_el1` and `far_el1` into a readable fault report with a register dump.
- **Done when:** a write to an unmapped address and a `brk` instruction each produce a correct report, and `brk` returns to the next instruction.

### M3 — Interrupts and a clock ✅ (2026-12-09)
- **Assembly:** the IRQ vector path, and masking and unmasking via `daif`.
- **Rust:** GICv2 distributor and CPU interface setup, ARM generic timer at 100 Hz, a tick counter, UART receive interrupts.
- **Done when:** the kernel prints uptime once a second and echoes typed characters.

### M4 — Memory ✅ (2026-12-09)
- **Assembly:** the MMU enable sequence (`mair_el1`, `tcr_el1`, `ttbr0_el1`/`ttbr1_el1`, `sctlr_el1`, `isb`) and the jump to the upper-half address. Also the boot tables themselves (static data: identity map and upper half from the same two 1 GB blocks) and `replace_kernel_tables` in `mmu.S`, the break-before-make switch to the Rust-built tables.
- **Rust:** a minimal device tree reader for the RAM size, a physical frame allocator, 4-level page tables (text r-x, rodata r--, the rest rw- and execute-never), a kernel heap behind `GlobalAlloc` so `Box` and `Vec` work.
- **Done when:** the kernel runs from upper-half addresses, a `Vec` test passes, and a null dereference shows up as a translation fault rather than silent success.

### M5 — Threads ✅ (2026-12-09)
- **Assembly:** `context_switch(old, new)` saving and restoring `x19`–`x30` and `sp`, and the trampoline a new thread starts in.
- **Rust:** kernel threads with their own stacks, a round-robin run queue, preemption from the timer tick, `sleep` and `yield`. (The spinlock already masks interrupts: M3 needed it, because the UART handler takes the console lock.)
- **Done when:** three threads print interleaved output under preemption and a 10 000-switch stress test passes.
- Both tests also check registers from assembly: x0–x7 and x20–x28 across preemptions, x19–x29 across every yield. In a debug build Rust keeps its locals on the stack, so without that a `context_switch` that loses registers still passes.

### M6 — Userspace and capabilities ✅ (2026-12-09)
- **Assembly:** `eret` into EL0 (clearing registers so no kernel state leaks), `svc` and EL0-IRQ vector routing, `ttbr0_el1` switching with ASIDs, `tlbi aside1` and I-cache sync (`dc cvau`/`ic ivau`), and the first user programs written in pure assembly.
- **Rust:** per-process `AddressSpace` in `ttbr0_el1` (`AP_USER`, `nG`, `PXN`, strict W^X, unmapped guard pages, zeroed frames), per-process capability handle tables, page-table-walking `copy_from_user`/`copy_to_user`, syscalls (`write`, `exit`, `yield`, `getpid`, `sleep`), killing a process that faults without disturbing others.
- **Done when:** two EL0 processes print through capability-gated `write`, separate address spaces and register preservation across `svc`/preemption hold, adversarial EL0 programs (touching kernel memory, W^X violations, stack guard overflow, forged kernel pointers, ungranted handles) are killed or denied while healthy processes keep running, and all frames/heap are reclaimed.

### M7a — WASM userland (no shell yet) ✅ (2026-12-09)
- **Assembly:** the EL0 WASM runtime's `_start` and `svc` syscall stubs (`user/wasmrt/src/start.S`).
- **Rust:** a from-scratch zero-dependency WASM interpreter running as the single immutable (`r-x`, shared across processes) EL0 runtime, an in-memory read-only file system (`src/fs/mod.rs`) holding `.wasm` programs compiled with `rustc --target wasm32-unknown-unknown`, capability-scoped `read`/`spawn`/`wait`/`mem_grow`/`uptime` syscalls, and real Rust `.wasm` apps exercising compute, linear memory growth, file reading, capability delegation/attenuation, and trap/malformed-module containment.
- **Done when:** compiled Rust `.wasm` binaries execute in isolated EL0 sandboxes, delegate attenuated capabilities to child `.wasm` processes, trap cleanly on OOB/corrupt bytecode without affecting EL1 or siblings, and reclaim all frames and heap.

### M7b — A WASM shell
- **Rust:** `sh.wasm` (and `ls`, `cat`, `ps`, `run`, `uptime` commands) compiled to `wasm32-unknown-unknown`, plus console-read capability support for interactive typing.
- **Done when:** you can boot, type `run hello`, and get a prompt back.

### After that — pick what sounds fun
- Multi-core: start secondary cores with PSCI `CPU_ON`, per-core run queues.
- virtio-blk and a simple on-disk file system.
- Framebuffer via `ramfb` or virtio-gpu, then draw something.
- Boot on a real Raspberry Pi 4 (different UART, GIC and load address).
- Pipes, signals, `fork`, copy-on-write.

## Running and debugging

```
cargo run                      # boot in QEMU, serial in the terminal (Ctrl-A X quits)
cargo run -- -s -S             # wait for a debugger on port 1234
lldb target/aarch64-unknown-none-softfloat/debug/basekernel -o "gdb-remote 1234"
cargo objdump -- -d | less     # read what the compiler and assembler produced
scripts/test.sh                # headless boot, checks output markers and exit code
```

The runner in `.cargo/config.toml` will be:

```
qemu-system-aarch64 -M virt -cpu cortex-a72 -m 128M -nographic -semihosting -kernel
```

Useful QEMU flags when stuck: `-d int,cpu_reset` logs every exception, `-d in_asm` logs executed instructions, and `-M virt,dumpdtb=virt.dtb` writes out the device tree.

## Current machine state (2026-12-09, after M0)

- Rust 1.98.0, pinned by `rust-toolchain.toml`, with the `aarch64-unknown-none-softfloat` target and the `llvm-tools`, `clippy` and `rustfmt` components.
- QEMU 11.1.4 from Homebrew.
- `cargo-binutils` 0.4.0 (`cargo objdump`, `cargo readobj`, `cargo nm`).
- `lldb` is present; `gdb` is not. GNU `timeout` (Homebrew coreutils) is used by `scripts/test.sh`.
