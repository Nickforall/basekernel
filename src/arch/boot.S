// boot.S: the first instructions the CPU runs, up to the MMU being on.
//
// This file is a Rust format string, pulled in by global_asm! in
// src/arch/mod.rs. A name in single braces, like SCTLR_EL1_BOOT below, is
// replaced by a constant passed from Rust. Any other brace, even in a comment,
// must be doubled.
//
// The kernel is linked in the upper half of the address space
// (KERNEL_VIRT_OFFSET + physical address) but QEMU starts it at its physical
// address with the MMU off. Until the jump to upper_half, this code refers
// to symbols only through PC-relative ADR/ADRP, which therefore give
// physical addresses. After the jump the same instructions give upper-half
// addresses, because the PC holds one.

    .section .text.boot, "ax"

// _start
//   Entry from QEMU, with the MMU and caches off and no stack. QEMU enters at
//   EL1, or at EL2 with -M virt,virtualization=on.
//   Expects: nothing.  Clobbers: everything.  Returns: never.
//   Turns the MMU on, moves to the upper half, then calls kmain(entry_el) on
//   core 0 with a stack set up and BSS zeroed.
    .global _start
    .type   _start, %function
_start:
    // --- Only core 0 boots. -------------------------------------------------
    // MPIDR_EL1 identifies this core by four affinity fields: Aff0 [7:0],
    // Aff1 [15:8], Aff2 [23:16] and Aff3 [39:32]. Core 0 has all four zero.
    // (On QEMU virt the other cores start powered off and never get here, but
    // firmware that releases every core at once would send them all here.)
    mrs     x0, mpidr_el1
    ubfx    x1, x0, #32, #8         // x1 = Aff3
    and     x0, x0, #0xffffff       // x0 = Aff2:Aff1:Aff0
    orr     x0, x0, x1
    cbnz    x0, park

    // --- Which exception level are we at? -----------------------------------
    // CurrentEL holds the level in bits [3:2]. Keep it in x19 for kmain.
    mrs     x19, CurrentEL
    ubfx    x19, x19, #2, #2
    cmp     x19, #1
    b.eq    in_el1
    cmp     x19, #2
    b.ne    park                    // EL3 (-M virt,secure=on) is not supported

    // --- EL2: configure EL1, then drop into it. -----------------------------
    // HCR_EL2: RW=1 so EL1 runs in AArch64. Everything else 0: no traps to
    // EL2, no stage 2 translation, and interrupts go to EL1, not EL2.
    mov     x0, #{HCR_EL2_BOOT}
    msr     hcr_el2, x0

    // CNTHCTL_EL2: let EL1 use the physical counter and timer (M3 needs them)
    // instead of trapping to EL2. CNTVOFF_EL2 = 0 makes the virtual counter
    // read the same as the physical one.
    mov     x0, #{CNTHCTL_EL2_BOOT}
    msr     cnthctl_el2, x0
    msr     cntvoff_el2, xzr

    // ERET "returns" to a lower level: it loads PSTATE from SPSR_EL2 and jumps
    // to ELR_EL2. SPSR_EL2 = EL1h (EL1, own stack pointer SP_EL1) with debug,
    // SError, IRQ and FIQ all masked. ERET is context-synchronizing, so the
    // register writes above take effect before in_el1 runs.
    mov     x0, #{SPSR_EL2_BOOT}
    msr     spsr_el2, x0
    adr     x0, in_el1              // PC-relative address of in_el1
    msr     elr_el2, x0
    eret

in_el1:
    // --- Put SCTLR_EL1 in a known state. ------------------------------------
    // The reset value is partly UNKNOWN. Set: MMU off (M=0), caches off (C=0,
    // I=0), little-endian, the RES1 bits, and SP alignment checks (SA, SA0).
    // The value is 32 bits wide, too wide for one MOV, so it is built in two
    // halves: MOVZ sets bits [15:0] and zeroes the rest, then MOVK ("keep")
    // fills in bits [31:16] and leaves the others alone.
    movz    x0, #({SCTLR_EL1_BOOT} & 0xffff)
    movk    x0, #({SCTLR_EL1_BOOT} >> 16), lsl #16
    msr     sctlr_el1, x0
    isb                             // later instructions see the new SCTLR_EL1

    // --- Describe the translation regime. -----------------------------------
    // MAIR_EL1: the memory types a descriptor can choose from by index.
    // Index 0 is Device-nGnRnE, index 1 Normal write-back cacheable memory.
    mov     x0, #{MAIR_EL1_VALUE}
    msr     mair_el1, x0

    // TCR_EL1: 48-bit addresses and 4 KB pages in both halves, table walks
    // through cacheable, inner-shareable memory. The physical address size
    // (IPS) is whatever this CPU supports: ID_AA64MMFR0_EL1.PARange, bits
    // [3:0], uses the same encoding as IPS. BFI ("bit field insert") copies
    // its low 3 bits into IPS and leaves the rest of x0 alone.
    movz    x0, #({TCR_EL1_BOOT} & 0xffff)
    movk    x0, #({TCR_EL1_BOOT} >> 16), lsl #16
    mrs     x1, id_aa64mmfr0_el1
    ubfx    x1, x1, #0, #4          // x1 = PARange
    bfi     x0, x1, #{TCR_EL1_IPS_SHIFT}, #3
    msr     tcr_el1, x0

    // TTBR0_EL1 and TTBR1_EL1: the physical address of the level 0 table for
    // each half. Both get boot_l0, so for now the lower half maps the same
    // as the upper: an identity map (virtual = physical), which keeps the
    // next instructions reachable at the address they are fetched from once
    // the MMU is on.
    adrp    x0, boot_l0             // physical, since the PC is
    msr     ttbr0_el1, x0
    msr     ttbr1_el1, x0

    // The TLB caches translations, and after reset it may hold garbage.
    // TLBI VMALLE1 invalidates every EL1&0 entry on this core; DSB NSH waits
    // until that has finished; ISB makes sure everything above has taken
    // effect before the next instruction (the SCTLR_EL1 write) is executed.
    tlbi    vmalle1
    dsb     nsh
    isb

    // --- MMU on. -------------------------------------------------------------
    // Same SCTLR_EL1 as above, plus M (MMU), C (data cache), I (instruction
    // cache). After the ISB every fetch and access goes through boot_l0.
    // IC IALLU then throws away anything the instruction cache picked up
    // while the MMU was off, as Linux does.
    movz    x0, #({SCTLR_EL1_MMU_ON} & 0xffff)
    movk    x0, #({SCTLR_EL1_MMU_ON} >> 16), lsl #16
    msr     sctlr_el1, x0
    isb
    ic      iallu
    dsb     nsh
    isb

    // --- Jump to the upper half. --------------------------------------------
    // We are still running at the physical address, through the identity
    // map. LDR Xn, =label loads the address the linker gave the label, which
    // is in the upper half, from a literal pool after this code.
    ldr     x0, =upper_half
    br      x0

upper_half:
    // --- Stack. -------------------------------------------------------------
    // ADRP gives the 4 KB page of a symbol relative to the PC. ADD :lo12:
    // adds the symbol's offset inside that page. linker.ld aligns
    // __stack_top to 16 bytes, as the procedure call standard requires of SP.
    // Now that the PC is in the upper half, so is the result.
    adrp    x0, __stack_top
    add     x0, x0, :lo12:__stack_top
    mov     sp, x0

    // --- Exception vectors. -------------------------------------------------
    // VBAR_EL1 holds the address of the vector table (vectors.S). From here
    // on, an exception at EL1 is reported instead of jumping to whatever
    // VBAR_EL1 held at reset. Done after the stack, because the handlers
    // push their trap frame onto it.
    adrp    x0, exception_vectors
    add     x0, x0, :lo12:exception_vectors
    msr     vbar_el1, x0
    isb                             // later instructions see the new VBAR_EL1

    // --- Zero BSS. ----------------------------------------------------------
    // Rust assumes statics without an initializer start as zero. linker.ld
    // aligns both ends to 16 bytes, so we clear 16 bytes per store. Done with
    // the caches on: a write through the cache can never be hidden by a
    // stale cache line, which a write with the MMU off could be.
    adrp    x0, __bss_start
    add     x0, x0, :lo12:__bss_start
    adrp    x1, __bss_end
    add     x1, x1, :lo12:__bss_end
1:  cmp     x0, x1
    b.hs    2f                      // done when x0 >= x1 (unsigned)
    stp     xzr, xzr, [x0], #16     // store two zero registers, then x0 += 16
    b       1b
2:
    // --- Into Rust. ---------------------------------------------------------
    mov     x0, x19                 // kmain's first argument: entry EL
    bl      kmain                   // kmain never returns; park if it does

// park
//   Stops this core for good. WFE sleeps until an event arrives; events can
//   come at any time (another core's SEV, an interrupt, the timer event
//   stream), so it loops.
park:
    wfe
    b       park

    .size   _start, . - _start

    // The literal pool for `ldr x0, =upper_half`.
    .ltorg

// --- Boot translation tables. ------------------------------------------------
// Two tables, filled in by the linker rather than by code, so they are ready
// before the first instruction runs (QEMU loads them with the image). Read-only
// data: nothing ever writes them. mm::init replaces them with the kernel's
// own tables.
//
// A level 0 table entry covers 512 GB, a level 1 entry 1 GB. Entry 0 of
// boot_l0 covers addresses 0 to 512 GB and points to boot_l1, which maps:
//   entry 0: 0 to 1 GB as one Device-nGnRnE block (the UART, GIC, ...)
//   entry 1: 1 to 2 GB as one Normal memory block (RAM, with the kernel)
// Each half of the address space indexes the tables with the bits below the
// top 16, so boot_l0 serves both: virtual 0x4008_0000 (lower half) and
// 0xffff_0000_4008_0000 (upper half) both reach physical 0x4008_0000.
//
// A table descriptor holds the physical address of the next table. The
// linker knows boot_l1's upper-half address, and subtracting
// KERNEL_VIRT_OFFSET gives the physical one.
    .section .rodata.boot_tables, "a"
    .balign 4096
boot_l0:
    .quad   boot_l1 - {KERNEL_VIRT_OFFSET} + {BOOT_TABLE}
    .fill   511, 8, 0
boot_l1:
    .quad   {BOOT_L1_DEVICES}
    .quad   {BOOT_L1_RAM}
    .fill   510, 8, 0

// For linker.ld, which checks that it uses the same offset as Rust.
    .global __rust_kernel_virt_offset
    .set    __rust_kernel_virt_offset, {KERNEL_VIRT_OFFSET}
