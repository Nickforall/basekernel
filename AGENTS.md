# basekernel

A hobby kernel for AArch64 in Rust and hand-written assembly, run on QEMU `virt`. The roadmap, memory map and design decisions are in [PLAN.md](PLAN.md). Read it before starting work.

This is a for-fun project, not a research investigation. The prior-art search and GPU rental rules in the parent `AGENTS.md` do not apply here. Everything runs locally in QEMU.

## Ground rules

- **Assembly for what the CPU defines, Rust for what we define.** Boot, exception vectors, trap frame save and restore, context switch, syscall entry, and the MMU enable sequence are hand-written assembly. Do not replace them with Rust or with a crate.
- **No dependencies in the kernel.** No `cortex-a`, `aarch64-cpu`, `tock-registers`, `spin`, `linked_list_allocator` or similar. If we need it, we write it. Ask before adding any crate, including dev tooling.
- **Stable Rust only.** `no_std`, `no_main`, target `aarch64-unknown-none-softfloat`. No nightly features.
- **Work one milestone at a time**, in the order PLAN.md gives. Finish its "done when" check before starting the next. Do not build ahead.
- **Explain as you go.** The user wants to understand the machine. When adding assembly or touching a system register, say what it does and why in the reply, and cite the register or instruction by name so it can be looked up in the ARM documentation.

## Code conventions

### Assembly
- Lives in `src/arch/*.S`, included with `global_asm!(include_str!(...))`. Use naked functions only for small stubs that sit naturally next to Rust code.
- Comment every non-obvious instruction, and head each routine with what it expects in which registers, what it clobbers and what it returns.
- Follow the AArch64 procedure call standard at every boundary with Rust: arguments in `x0`–`x7`, `x19`–`x30` preserved by the callee, `sp` 16-byte aligned.
- After writing a system register that changes how following instructions execute, add `isb`.
- Keep trap frame offsets in one place shared by the assembly and the Rust struct, with a compile-time size assertion on the Rust side.

### Rust
- Every `unsafe` block gets a `// SAFETY:` comment saying why it holds.
- Device registers are read and written with `read_volatile`/`write_volatile` through a small typed wrapper, never through plain references.
- No floating point anywhere in the kernel.
- Shared mutable state goes behind our own lock type. Once interrupts are on (M3), any lock also taken in an interrupt handler must mask interrupts while held.
- Code on a synchronous exception path (fault reports, the panic handler) must not take a lock the interrupted code might hold: masking cannot hold off a synchronous exception, so the same core could already hold the lock and would deadlock. Print with `console::unlocked()` there.
- Use the addresses and interrupt IDs from the PLAN.md memory map as named constants in one module. From M4 on, read the RAM size from the device tree.

## Build, run, test

```
cargo build
cargo run                # boots QEMU; Ctrl-A X quits
cargo run -- -s -S       # wait for lldb on port 1234
scripts/test.sh          # headless boot; checks serial markers and exit code
cargo run --features selftest -- -append test=brk   # one boot-time test by hand
```

- Before calling work done, boot it in QEMU and look at the output. A clean compile says very little about a kernel.
- Every milestone adds a check to `scripts/test.sh`. Tests end QEMU through semihosting exit so the script gets an exit code. Always run QEMU with a timeout in scripts, since a hung kernel never exits.
- **Tests stay out of the shipping kernel.** `cargo build` makes the shipping kernel; `--features selftest` makes the test kernel. Test code goes in `src/selftest/`, test apps in `user/tests/`, and test files in `src/selftest/fixtures.rs`, never in `fs::ROOT_DIRECTORY`. A kernel item only a test uses (a counter, a stats getter, a hook) gets `#[cfg(feature = "selftest")]`; if the shipping build warns that something is unused, that is what the warning means. Both builds must be warning-free. `scripts/test.sh` checks that the shipping image holds no test code and that the shell lists only shipped files.
- When behaviour is confusing, look before guessing: `-d int,cpu_reset` for exceptions, `cargo objdump -- -d` for the generated code, lldb for registers.

## Things that will bite

- For an ELF kernel QEMU puts the device tree, always 1 MiB, at `0x4000_0000`, but only if it fits below the kernel. Otherwise it leaves it out without a message. So the kernel is loaded at `0x4010_0000`, not lower. `x0` does not hold the device tree address in this boot mode.
- QEMU starts at EL1 by default and at EL2 with `-M virt,virtualization=on`. `_start` must handle both.
- The kernel is linked in the upper half (`0xFFFF_0000_0000_0000` + physical) but starts at its physical address with the MMU off. Until boot.S jumps to `upper_half`, code may use only PC-relative addressing (ADR/ADRP), and no Rust may run: compiled Rust holds absolute upper-half addresses.
- A debug build keeps Rust locals in stack slots, not in callee-saved registers. An assembly routine that fails to preserve x19–x29 (a context switch, a syscall path) can therefore pass every test written in Rust. Check registers from inline asm instead, as `src/selftest/` does.
- QEMU has no caches, does not raise TLB conflict aborts, and picks 4 KB for a reserved `TCR_EL1.TG1`. Missing cache maintenance, a skipped break-before-make step, or a wrong TG1 encoding all pass on QEMU. Follow the architecture's sequences anyway; the tests cannot catch these.
- Without `-smp`, only one core exists. With `-smp` on QEMU `virt`, only core 0 enters `_start`. QEMU emulates PSCI firmware, so the secondary cores start powered off and stay off until core 0 calls PSCI `CPU_ON` (a `psci` node in the device tree says so). `_start` still parks any core whose MPIDR_EL1 affinity is not 0, for boot setups that start every core at the entry point, but QEMU never exercises that path.
- Unaligned `sp` at EL1 raises an SP alignment fault. If the first Rust function crashes immediately, check the stack pointer first.
- The compiler may emit calls to `memcpy`, `memset`, `memmove` and `memcmp`. They must exist and must not call themselves through compiler optimisation.

## Notes

Keep dated notes in `log.md`: what was tried, what broke and why, decisions and their reasons, and anything needed to resume. Add an entry whenever a milestone finishes or a bug takes more than a few minutes to find. Update PLAN.md when a decision changes.
