#!/usr/bin/env bash
# Headless boot tests. Each check boots the kernel in QEMU with a time limit,
# captures the serial output, and checks it. Exits non-zero if any check fails.
#
# Two kernels are built. The test kernel (`--features selftest`) runs the
# boot-time test named by `-append test=NAME`; most checks boot it. The
# shipping kernel (plain `cargo build`, what `cargo run` boots) must hold no
# test code or test files; the checks at the end make sure of that.
#
# Usage: scripts/test.sh
# Output of each boot, and both kernels, are kept in target/test-output/.

set -u
cd "$(dirname "$0")/.."

BUILT=target/aarch64-unknown-none-softfloat/debug/basekernel
# -d guest_errors makes QEMU report things the kernel did that real hardware
# would not accept, such as writing to a disabled UART. Any report fails the
# check.
QEMU_ARGS=(-cpu cortex-a72 -m 128M -nographic -semihosting -d guest_errors)
LIMIT=10      # seconds before a boot counts as hung
TIMED_OUT=124 # exit code of `timeout` when it had to stop QEMU
OUT=target/test-output
TEST_KERNEL=$OUT/basekernel-selftest
SHIPPING_KERNEL=$OUT/basekernel-shipping

command -v qemu-system-aarch64 >/dev/null || { echo "need QEMU: brew install qemu"; exit 2; }
command -v timeout >/dev/null || { echo "need GNU timeout: brew install coreutils"; exit 2; }

mkdir -p "$OUT"
# Cargo builds both into the same file, so each is copied out. The shipping
# kernel goes second so it is the one left there for `cargo run` and lldb.
{ cargo build --quiet --features selftest && cp "$BUILT" "$TEST_KERNEL"; } || exit 1
{ cargo build --quiet && cp "$BUILT" "$SHIPPING_KERNEL"; } || exit 1
KERNEL=$TEST_KERNEL # the kernel run_qemu boots
failures=0

# run_qemu NAME MACHINE [EXTRA QEMU ARGS...]
#   Boots $KERNEL on `-M MACHINE` for at most $LIMIT seconds, with the
#   serial console reading this function's stdin. Serial output goes to
#   $OUT/NAME.serial and QEMU's own messages to $OUT/NAME.stderr.
#   Sets STATUS to QEMU's exit code (124 if the limit stopped it), SERIAL to
#   the serial output without carriage returns, QEMU_LOG to QEMU's messages,
#   and ELAPSED to the whole seconds the run took.
run_qemu() {
    local name=$1 machine=$2 start=$SECONDS
    shift 2
    timeout -k 1 "$LIMIT" qemu-system-aarch64 -M "$machine" "${QEMU_ARGS[@]}" \
        -kernel "$KERNEL" "$@" >"$OUT/$name.serial" 2>"$OUT/$name.stderr"
    STATUS=$?
    ELAPSED=$((SECONDS - start))
    SERIAL=$(tr -d '\r' <"$OUT/$name.serial")
    QEMU_LOG=$(cat "$OUT/$name.stderr")
}

# boot NAME MACHINE [EXTRA QEMU ARGS...]
#   run_qemu with nothing typed on the serial console.
boot() {
    run_qemu "$@" </dev/null
}

# boot_typing NAME MACHINE TEXT [EXTRA QEMU ARGS...]
#   run_qemu, typing TEXT (printf %b escapes allowed, e.g. \r for Enter) on
#   the serial console one second after QEMU starts. By then the kernel has
#   long finished setting up the UART. Process substitution rather than a
#   pipe, so run_qemu runs in this shell and its variables stay set.
boot_typing() {
    local name=$1 machine=$2 text=$3
    shift 3
    run_qemu "$name" "$machine" "$@" < <(sleep 1; printf '%b' "$text")
}

pass() { echo "PASS  $1"; }
fail() {
    echo "FAIL  $1: $2"
    if [ -e "$OUT/$1.serial" ]; then
        echo "      see $OUT/$1.serial and $OUT/$1.stderr"
    fi
    failures=$((failures + 1))
}

# expect NAME STATUS PATTERN...
#   Checks the last boot: QEMU exited with STATUS, logged nothing, and each
#   PATTERN (an extended regex) matches a whole line of the serial output.
expect() {
    local name=$1 want=$2 pattern
    shift 2
    if [ "$STATUS" -eq "$TIMED_OUT" ]; then
        fail "$name" "still running after ${LIMIT}s; the kernel hung or never exited"
    elif [ "$STATUS" -ne "$want" ]; then
        fail "$name" "QEMU exited with status $STATUS, expected $want"
    elif [ -n "$QEMU_LOG" ]; then
        fail "$name" "QEMU reported: $QEMU_LOG"
    else
        for pattern in "$@"; do
            if ! grep -qxE -- "$pattern" <<<"$SERIAL"; then
                fail "$name" "no output line matches: $pattern"
                return
            fi
        done
        pass "$name"
    fi
}

# --- M1: into Rust at EL1, print, exit through semihosting -------------------
# A normal boot now runs forever, so these use test=boot: boot, set up
# interrupts, exit.

# QEMU starts the kernel at EL1.
boot m1-el1 virt -append test=boot
expect m1-el1 0 'basekernel: entered at EL1' 'Hello from EL1'

# QEMU starts the kernel at EL2; boot.S must drop to EL1 before Rust runs.
boot m1-el2 virt,virtualization=on -append test=boot
expect m1-el2 0 'basekernel: entered at EL2' 'Hello from EL1'

# Extra cores must not disturb the boot. On QEMU virt they start powered off,
# waiting for a PSCI CPU_ON call, so this does not exercise boot.S's parking.
boot m1-smp virt -smp 4 -append test=boot
expect m1-smp 0 'Hello from EL1'

# A panic prints its message with the right file, line and column, then exits
# with status 101. The expected location is read from the source.
src=$(grep -n 'deliberate panic requested by test=panic' src/selftest/mod.rs | head -1)
line=${src%%:*}
text=${src#*:}
before=${text%%panic!*}
column=$((${#before} + 1))
boot m1-panic virt -append test=panic
expect m1-panic 101 \
    "PANIC at src/selftest/mod\.rs:$line:$column: deliberate panic requested by test=panic"

# --- M2: exceptions -----------------------------------------------------------

# platform_const NAME: the hex value of `pub const NAME: usize = 0x...;` in
# platform.rs, without the 0x and underscores.
platform_const() {
    sed -n "s/.*$1: usize = 0x\([0-9a-fA-F_]*\);/\1/p" src/platform.rs | tr -d _
}

# The unmapped-write test writes to the kernel's virtual address for
# UNASSIGNED_ADDR: physical address plus KERNEL_VIRT_OFFSET.
far=$(printf '0x%016x' $((0x$(platform_const KERNEL_VIRT_OFFSET) + 0x$(platform_const UNASSIGNED_ADDR))))

# Each check runs twice: entering at EL1, and entering at EL2, where boot.S's
# EL2 setup must leave the exceptions going to EL1 and our vector table.
for entry in el1 el2; do
    machine=virt
    [ "$entry" = el2 ] && machine=virt,virtualization=on

    # BRK is reported with its class and immediate, the dump shows the values
    # src/selftest/ put in x0, x9, x20 and x28, and execution resumes after the
    # BRK with those registers unchanged (the kernel asserts that part).
    boot "m2-brk-$entry" "$machine" -append test=brk
    expect "m2-brk-$entry" 0 \
        'EXCEPTION: synchronous from EL1 using SP_EL1' \
        '  ESR_EL1  0x00000000f200002a  class 0x3c: BRK instruction' \
        ' +immediate 0x2a' \
        '  x0  0x0000000000000b00 .*' \
        '.* x9  0x0000000000000b09 .*' \
        '  x20 0x0000000000000b20 .*' \
        '  x28 0x0000000000000b28 .*' \
        '  resuming at 0x[0-9a-f]{16}' \
        'test=brk: resumed after BRK with registers intact'

    # A write to an unmapped address is a data abort (class 0x25) with WnR
    # set, and FAR_EL1 holds the address. The kernel then panics. Since M4
    # the fault status is a translation fault at level 2: the kernel's tables
    # have level 0 and 1 entries for the device area, but no level 2 entry
    # for the 2 MB around this address. (Before M4, with the MMU off, the
    # same write reached the bus and came back as a synchronous external
    # abort, ESR 0x96000050.)
    boot "m2-unmapped-$entry" "$machine" -append test=unmapped
    expect "m2-unmapped-$entry" 101 \
        'EXCEPTION: synchronous from EL1 using SP_EL1' \
        '  ESR_EL1  0x0000000096000046  class 0x25: data abort from the same EL' \
        ' +write, translation fault, level 2' \
        "  FAR_EL1  $far" \
        'PANIC at src/arch/trap\.rs:[0-9]+:[0-9]+: unhandled synchronous exception from EL1 using SP_EL1'
done

# --- M3: interrupts and a clock -------------------------------------------------

# The timer ticks: uptime is printed once a second, and reaching 2 s takes at
# least 2 s of real time. (A wrong tick rate would rush through it; one far
# too slow would hit the time limit.) Run from both entry levels: entering at
# EL2, the timer works only because boot.S set CNTHCTL_EL2.
for entry in el1 el2; do
    machine=virt
    [ "$entry" = el2 ] && machine=virt,virtualization=on
    boot "m3-uptime-$entry" "$machine" -append test=uptime
    expect "m3-uptime-$entry" 0 'uptime 1s' 'uptime 2s'
    if [ "$STATUS" -eq 0 ] && [ "$ELAPSED" -lt 2 ]; then
        fail "m3-uptime-$entry" "uptime reached 2s after only ${ELAPSED}s of real time"
    fi
done

# Typed characters reach the kernel through the UART interrupt and are echoed
# back; Enter becomes a new line.
boot_typing m3-echo virt 'hello\r' -append test=echo
expect m3-echo 0 'test=echo: waiting for a line' 'hello'

# Holding a SpinLock masks IRQs, and dropping it unmasks them.
boot m3-lock virt -append test=lock
expect m3-lock 0 'test=lock: IRQs masked while a SpinLock is held'

# --- M4: memory ----------------------------------------------------------------

# The kernel runs in the upper half: after the identity map is gone, both the
# PC and the stack pointer hold 0xffff_0000_... addresses. RAM comes from the
# device tree. Entering at EL2 as well: EL2 must leave EL1's MMU to EL1.
for entry in el1 el2; do
    machine=virt
    [ "$entry" = el2 ] && machine=virt,virtualization=on
    boot "m4-upper-$entry" "$machine" -append test=boot
    expect "m4-upper-$entry" 0 \
        'mm: RAM 0x40000000-0x48000000 \(128 MiB\), from the device tree at 0x40000000 .*' \
        'mm: on the kernel.s own page tables .*lower half unmapped' \
        'mm: heap .*; running at pc 0xffff0000[0-9a-f]{8}, sp 0xffff0000[0-9a-f]{8}' \
        'timer: counter at [0-9]+ Hz, ticking at 100 Hz'
done

# The RAM size really comes from the device tree, not a constant: give QEMU
# 1 GiB instead of 128 MiB. (A later -m replaces the earlier one.)
boot m4-ram virt -m 1G -append test=boot
expect m4-ram 0 'mm: RAM 0x40000000-0x80000000 \(1024 MiB\), .*'

# Box, Vec (growing by reallocation), String and a 4 KB-aligned allocation
# work, 64 MiB pass through the 4 MiB heap, and the heap ends as it started:
# the same free bytes, all in one block (the kernel asserts both). That is a
# little under 4096 KiB, since the scheduler keeps some heap for good.
boot m4-vec virt -append test=vec
expect m4-vec 0 'test=vec: Vec, Box and String work; heap back to [0-9]+ KiB in one block'

# Freed frames go back to the frame allocator and are handed out again.
boot m4-frames virt -append test=frames
expect m4-frames 0 'test=frames: [0-9]+ frames free; freed frames are reused'

# A null dereference is a translation fault at level 0: the lower half's
# level 0 table has no valid entries.
boot m4-null virt -append test=null
expect m4-null 101 \
    '  ESR_EL1  0x0000000096000004  class 0x25: data abort from the same EL' \
    ' +read, translation fault, level 0' \
    '  FAR_EL1  0x0000000000000000' \
    'PANIC at src/arch/trap\.rs:[0-9]+:[0-9]+: unhandled synchronous exception from EL1 using SP_EL1'

# fault_test NAME ESR DECODED
#   Boots test=NAME, which prints "test=NAME: ... 0xADDRESS" and then makes
#   a kernel-mode access to that address that must fault. Expects the given
#   ESR_EL1 and fault description, with FAR_EL1 holding that address.
fault_test() {
    local name=$1 esr=$2 decoded=$3 addr
    boot "m4-$name" virt -append "test=$name"
    addr=$(sed -n "s/^test=$name: .* \(0x[0-9a-f]*\)$/\1/p" <<<"$SERIAL")
    expect "m4-$name" 101 \
        "test=$name: .* 0xffff0000[0-9a-f]{8}" \
        "  ESR_EL1  $esr  class .*" \
        " +$decoded" \
        "  FAR_EL1  ${addr:-missing}" \
        'PANIC at src/arch/trap\.rs:[0-9]+:[0-9]+: unhandled synchronous exception from EL1 using SP_EL1'
}

# Writes to .rodata and to kernel code are permission faults on the level 3
# (page) entry: both are mapped read-only.
fault_test rodata 0x000000009600004f 'write, permission fault, level 3'
fault_test text 0x000000009600004f 'write, permission fault, level 3'

# Jumping into .data is an instruction abort: data pages are execute-never.
fault_test nx 0x000000008600000f 'permission fault, level 3'

# --- M5: threads -------------------------------------------------------------

# Three threads that never yield print five lines each. Only timer
# preemption can interleave them, and the kernel asserts that it did (each
# thread's first line comes before every other thread's last). While being
# preempted, each holds known values in 17 registers and checks them
# afterwards. From both entry levels, since preemption rides on the timer.
for entry in el1 el2; do
    machine=virt
    [ "$entry" = el2 ] && machine=virt,virtualization=on
    boot "m5-threads-$entry" "$machine" -append test=threads
    expect "m5-threads-$entry" 0 \
        'thread A: step 0' 'thread B: step 0' 'thread C: step 0' \
        'thread A: step 4' 'thread B: step 4' 'thread C: step 4' \
        'test=threads: interleaved by [1-9][0-9]* preemptions, registers intact'
done

# The stress test: four threads yield to each other 2 500 times each while
# carrying state through every switch, and every thread's stack is freed
# afterwards (the kernel asserts the heap is back where it was).
boot m5-switch virt -append test=switch
expect m5-switch 0 \
    'test=switch: [0-9]{5,} switches between 4 threads; state intact, stacks freed'

# --- M6: userspace, isolation and capabilities -------------------------------

# Two EL0 processes print through capability-gated SYS_WRITE, verify zeroed
# recycled frames, per-process TTBR0_EL1/ASID isolation at the same VA, and
# register preservation across SVC/switches, then reclaim all frames and heap.
# Run from both EL1 and EL2 entry.
for entry in el1 el2; do
    machine=virt
    [ "$entry" = el2 ] && machine=virt,virtualization=on
    boot "m6-user-$entry" "$machine" -append test=user
    expect "m6-user-$entry" 0 \
        'user A: step 0' 'user B: step 0' \
        'user A: step 2' 'user B: step 2' \
        'test=user: two EL0 processes isolated, zeroed frames, registers intact, reclaimed'
done

# Timer IRQs from EL0 (vector slot 9) preempt busy-looping EL0 processes and
# preserve user registers.
boot m6-user-preempt virt -append test=user_preempt
expect m6-user-preempt 0 \
    'test=user_preempt: EL0 preempted [1-9][0-9]* times, registers intact'

# Five adversarial EL0 processes (kernel read, W^X code write, W^X stack exec,
# stack guard page overflow, privileged MRS SCTLR_EL1) are all killed with the
# right ESR/FAR while a healthy sibling finishes cleanly and frames are freed.
for entry in el1 el2; do
    machine=virt
    [ "$entry" = el2 ] && machine=virt,virtualization=on
    boot "m6-user-fault-$entry" "$machine" -append test=user_fault
    expect "m6-user-fault-$entry" 0 \
        'process [0-9]+ \(touch-kernel\) killed \(ESR 0x000000009200000f, FAR 0xffff000040000000\)' \
        'process [0-9]+ \(write-code\) killed \(ESR 0x000000009200004f, FAR 0x0000000000400000\)' \
        'process [0-9]+ \(exec-stack\) killed \(ESR 0x000000008200000f, FAR 0x000000000ffffff0\)' \
        'process [0-9]+ \(stack-guard\) killed \(ESR 0x0000000092000047, FAR 0x000000000fffbff8\)' \
        'process [0-9]+ \(priv-insn\) killed \(ESR 0x0000000002000000\)' \
        'user H: step 0' 'user H: step 2' \
        'test=user_fault: 5 boundary violations killed, healthy sibling survived, frames reclaimed'
done

# Syscall security: kernel/null/overflow/partial-page pointers rejected with
# EFAULT, ungranted/missing capabilities rejected with EBADF, read-only console
# capability rejected with EPERM, unknown syscall returns ENOSYS.
boot m6-user-caps virt -append test=user_caps
expect m6-user-caps 0 \
    'test=user_caps: capabilities and user pointer checks enforced'

# --- M7a: WASM userland (no shell yet) ---------------------------------------

# Real Rust `.wasm` apps (`hello.wasm` x2 and `compute.wasm`) run concurrently
# inside isolated EL0 sandboxes sharing one physical copy of `wasmrt`, testing
# recursion, i64 ops, br_table, call_indirect, memory.grow, and zero leaks.
for entry in el1 el2; do
    machine=virt
    [ "$entry" = el2 ] && machine=virt,virtualization=on
    boot "m7-wasm-hello-$entry" "$machine" -append test=wasm_hello
    expect "m7-wasm-hello-$entry" 0 \
        'hello from wasm \(pid [0-9]+\)' \
        'compute\.wasm: all checks ok' \
        'test=wasm_hello: concurrent \.wasm apps ran in EL0, memory grown and reclaimed'
done

# Capability-scoped file read (`reader.wasm`) and capability delegation +
# attenuation across SYS_SPAWN/SYS_WAIT (`spawner.wasm` -> `child.wasm` with
# `secret.txt` withheld).
boot m7-wasm-caps virt -append test=wasm_caps
expect m7-wasm-caps 0 \
    'basekernel: capability-isolated WASM userland' \
    'child\.wasm: running' \
    'spawner\.wasm: child exited 0, secret withheld' \
    'test=wasm_caps: capability-scoped file read and spawn delegation enforced'

# A child's wait handle stays with the process that spawned it:
# `delegator.wasm` tries to pass it to a second child and gets EPERM, then
# reaps its child once. Two holders of one handle could each SYS_WAIT, and
# the second wait on the reaped pid used to panic EL1.
boot m7-wasm-delegation virt -append test=wasm_delegation
expect m7-wasm-delegation 0 \
    'child\.wasm: running' \
    'delegator\.wasm: wait handle not delegable, child reaped once' \
    'test=wasm_delegation: wait handles stay with their spawner, stale waits fail'

# WASM sandbox traps: out-of-bounds linear memory read (exit 130) and corrupt
# binary (exit 129) are contained inside EL0 while a healthy sibling runs and
# all frames are reclaimed.
boot m7-wasm-trap virt -append test=wasm_trap
expect m7-wasm-trap 0 \
    'hello from wasm \(pid [0-9]+\)' \
    'test=wasm_trap: OOB trap \(130\) and corrupt module \(129\) contained, frames reclaimed'

# Frame exhaustion is an error, not a panic: with every frame but one held by
# the test, a mapping that needs a new page table (and a memory.grow) must
# fail cleanly, and every frame is accounted for afterwards.
boot m7-page-oom virt -append test=page_oom
expect m7-page-oom 0 \
    'test=page_oom: mapping and memory growth failed cleanly with no frames for page tables'

# The thread limit: with the kernel holding all but a few thread slots,
# `storm.wasm` spawns until SYS_SPAWN returns ENOMEM rather than EL1
# running out of heap. Storm exits without waiting, and the records of its
# orphaned children must be reaped.
boot m7-proc-exhaust virt -append test=proc_exhaust
expect m7-proc-exhaust 0 \
    'child\.wasm: running' \
    'storm\.wasm: spawned [0-9]+ hogs, then ENOMEM at the thread limit' \
    'test=proc_exhaust: spawns past 64 threads got ENOMEM, orphans reaped, all memory back'

# Rust-style SDK `fs`/`io` APIs: directory listing, nested paths, chunked reads
# > 4 KiB, Seek, metadata/exists, RAII handle closing, exec-only dirs, and EBADF.
boot m7-wasm-fs virt -append test=wasm_fs
expect m7-wasm-fs 0 \
    'fs_test\.wasm: all checks ok' \
    'fs_test\.wasm: no-root EBADF checks ok' \
    'hello from wasm \(pid [0-9]+\)' \
    'test=wasm_fs: SDK fs/io APIs, traversal, handle closing, and caps verified'

# Kernel-side FAT16/FAT32 adapter: read-write, multi-cluster, truncate, sparse
# gap zeroing, nested dirs, MBR detection, FAT12 rejection, mirrors, zero leaks.
boot m7-fat-kernel virt -append test=fat_kernel
expect m7-fat-kernel 0 \
    'test=fat_kernel: FAT16/FAT32 read-write, multi-cluster, truncate, MBR, mirrors, and zero leaks verified'

# EL0 WASM integration over the FAT adapter: pwrite/create/mkdir/unlink/truncate,
# spawning a .wasm binary stored on FAT, capability attenuation, and EROFS.
boot m7-wasm-fat virt -append test=wasm_fat
expect m7-wasm-fat 0 \
    'hello from wasm \(pid [0-9]+\)' \
    'fat_test\.wasm: all checks ok' \
    'test=wasm_fat: EL0 FAT read/write/mkdir/unlink/truncate/spawn and caps verified'

# Interactive WASM shell: typing `ping` returns `pong`, and `exit` ends cleanly.
boot_typing m7-wasm-shell virt 'ping\rexit\r' -append test=shell
expect m7-wasm-shell 0 \
    'basekernel WASM shell' \
    'pong' \
    'test=shell: sh\.wasm exited cleanly'

# --- The shipping kernel -------------------------------------------------------
# What `cargo build` and `cargo run` make. Tests, test apps and test data are
# compiled only into the test kernel, and none of them may reach this one.

# Test code leaves markers in a debug build: the selftest module's name (in
# its symbols and panic locations) and the names of the test files, which
# are the test apps in user/tests/ and the data files in fixtures.rs. Each
# marker must be in the test kernel, which shows the search would find it,
# and must not be in the shipping kernel.
markers=(selftest)
for src in user/tests/*.rs; do
    markers+=("$(basename "$src" .rs).wasm")
done
while read -r name; do
    markers+=("$name")
done < <(sed -n 's/^ *name: "\([^"]*\.[^"]*\)",$/\1/p' src/selftest/fixtures.rs)
unseen=() leaked=()
for marker in "${markers[@]}"; do
    grep -qaF -- "$marker" "$TEST_KERNEL" || unseen+=("$marker")
    grep -qaF -- "$marker" "$SHIPPING_KERNEL" && leaked+=("$marker")
done
if [ ${#unseen[@]} -ne 0 ]; then
    fail ship-no-tests "not found in the test kernel either, so not a marker: ${unseen[*]}"
elif [ ${#leaked[@]} -ne 0 ]; then
    fail ship-no-tests "test code or files in $SHIPPING_KERNEL: ${leaked[*]}"
else
    pass ship-no-tests
fi

# The shipping kernel ignores a test request (test=panic would end QEMU with
# 101) and starts the shell. The shell's root directory holds exactly the
# shipped files, sorted here: `ls` prints one name per line, and those are
# the only output lines that look like file names.
SHIPPED="hello.wasm readme.txt sh.wasm"
KERNEL=$SHIPPING_KERNEL
boot_typing ship-shell virt 'ls\rexit\r' -append test=panic
expect ship-shell 0 'basekernel WASM shell' '(basekernel> )?bye'
listed=$(grep -xE '[^ :]+\.[A-Za-z0-9]+/?' <<<"$SERIAL" | sort | xargs)
if [ "$listed" = "$SHIPPED" ]; then
    pass ship-ls
else
    fail ship-ls "ls listed '${listed}', expected '$SHIPPED' (see $OUT/ship-shell.serial)"
fi

# The shipping kernel mounts a writable FAT16 RAM disk at `/disk`: verify
# mkdir, write, ls, cat, rm, and that the static root stays read-only.
boot_typing ship-fat virt \
    'mkdir /disk/docs\rwrite /disk/docs/hi.txt hello fat shell\rls /disk/docs\rcat /disk/docs/hi.txt\rwrite /nope.txt fail\rrm /disk/docs/hi.txt\rrm /disk/docs\rexit\r'
expect ship-fat 0 \
    'basekernel WASM shell' \
    '(basekernel> )*hi\.txt' \
    '(basekernel> )*hello fat shell' \
    '(basekernel> )*write: read-only filesystem' \
    '(basekernel> )*bye'
KERNEL=$TEST_KERNEL

if [ "$failures" -ne 0 ]; then
    echo "$failures check(s) failed"
    exit 1
fi
echo "all checks passed"
