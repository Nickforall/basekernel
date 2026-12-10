// mmu.S: changing translation tables while the MMU is on.
//
// A Rust format string, like boot.S: names in single braces are constants
// from Rust, and any other brace must be doubled.

    .section .text.mmu, "ax"

// replace_kernel_tables
//   Moves from boot.S's temporary tables to the kernel's own. TTBR1_EL1 (the
//   upper half, where the kernel runs) gets the kernel's tables; TTBR0_EL1
//   (the lower half) gets a table that maps nothing.
//   Expects: x0 = physical address of the kernel's level 0 table,
//            x1 = physical address of a level 0 table with no valid entries,
//            IRQs masked, boot.S's identity map still in TTBR0_EL1.
//   Clobbers: x9, x10.  Returns: nothing.  Uses no stack.
//
//   The kernel's code is mapped in both the old and the new tables: by one
//   1 GB block in the old, by 4 KB pages in the new. If the TLB held entries
//   from both for the same address at once, the CPU could raise a TLB
//   conflict abort. The architecture's rule is "break before make": remove
//   the old translation and flush it from the TLB before the new one can be
//   used. While the upper half is unmapped (the "break"), nothing up there is
//   reachable, so this code runs from its physical address instead, through
//   the identity map in the lower half.
    .global replace_kernel_tables
    .type   replace_kernel_tables, %function
replace_kernel_tables:
    // The tables were written with ordinary stores, which may still be in
    // flight. DSB ISHST waits until they are done, so the MMU's table walks
    // see the finished tables.
    dsb     ishst

    // Continue at label 1's physical address: its upper-half address minus
    // KERNEL_VIRT_OFFSET.
    mov     x10, #{KERNEL_VIRT_OFFSET}
    adr     x9, 1f
    sub     x9, x9, x10
    br      x9

1:  // Running in the lower half now. Break: the upper half maps nothing.
    msr     ttbr1_el1, x1
    isb
    // Forget every translation this core has cached, including the old 1 GB
    // blocks, and wait until that is done.
    tlbi    vmalle1
    dsb     nsh
    isb
    // Make: the kernel's own tables.
    msr     ttbr1_el1, x0
    isb

    // Back to the upper half, at label 2's upper-half address.
    adr     x9, 2f
    add     x9, x9, x10
    br      x9

2:  // Running on the kernel's tables. The identity map is no longer needed:
    // replace it with the empty table and flush it from the TLB.
    msr     ttbr0_el1, x1
    isb
    tlbi    vmalle1
    dsb     nsh
    isb
    ret

    .size   replace_kernel_tables, . - replace_kernel_tables

// switch_user_tables
//   Switches TTBR0_EL1 (the lower half, i.e. the active user address space)
//   to a new level 0 table and ASID. Because every user mapping sets the nG
//   (non-Global) bit, TLB entries are tagged by ASID and no TLB flush is
//   needed here.
//   Expects: x0 = (asid << 48) | l0_phys.
//   Clobbers: nothing.  Returns: nothing.  Uses no stack.
    .global switch_user_tables
    .type   switch_user_tables, %function
switch_user_tables:
    // Make sure any page-table stores written before this switch are visible
    // to the MMU's hardware table walker before TTBR0_EL1 points at them.
    dsb     ishst
    msr     ttbr0_el1, x0
    isb
    ret
    .size   switch_user_tables, . - switch_user_tables

// invalidate_asid
//   Invalidates all EL1&0 TLB entries on this core tagged with `asid`.
//   Must be called before reusing an ASID, freeing the page tables of a
//   dead address space (once TTBR0_EL1 no longer points to it), or freeing
//   a frame whose descriptor was just cleared.
//   Expects: x0 = asid (8-bit, 1..=255).
//   Clobbers: x0.  Returns: nothing.  Uses no stack.
    .global invalidate_asid
    .type   invalidate_asid, %function
invalidate_asid:
    dsb     nshst                   // descriptor writes reach the walker before the TLBI
    lsl     x0, x0, #48             // TLBI ASIDE1 takes the ASID in bits [63:48]
    tlbi    aside1, x0              // invalidate every TLB entry with this ASID
    dsb     nsh                     // wait for completion on this core
    isb
    ret
    .size   invalidate_asid, . - invalidate_asid

// sync_icache_range
//   Makes instructions freshly written through data stores visible to the
//   instruction cache. On ARMv8 the D-cache (PIPT) and I-cache (may be VIPT)
//   are not automatically coherent: clean D-cache lines for the kernel alias to
//   the Point of Unification (DC CVAU), wait, then invalidate the I-cache
//   with IC IALLU (which covers any user VA alias as well as the kernel one),
//   wait, and synchronize.
//   Expects: x0 = start virtual address, x1 = byte length.
//   Clobbers: x0-x5.  Returns: nothing.  Uses no stack.
    .global sync_icache_range
    .type   sync_icache_range, %function
sync_icache_range:
    cbz     x1, 2f                  // empty range: nothing to do
    add     x1, x0, x1              // x1 = end address

    // Read the minimum D-cache line size from CTR_EL0.DminLine (bits [19:16]):
    // line size = 4 << DminLine bytes.
    mrs     x2, ctr_el0
    ubfx    x3, x2, #16, #4
    mov     x4, #4
    lsl     x3, x4, x3              // x3 = D-cache line size
    sub     x5, x3, #1
    bic     x4, x0, x5              // x4 = start aligned down to D-cache line

1:  dc      cvau, x4                // clean D-cache line to Point of Unification
    add     x4, x4, x3
    cmp     x4, x1
    b.lo    1b
    dsb     ish                     // ensure all D-cache cleans complete before IC

    // Invalidate all I-cache entries on this core so any future user VA alias
    // fetches the freshly cleaned bytes from PoU.
    ic      iallu
    dsb     nsh
    isb                             // discard any prefetched instructions
2:  ret
    .size   sync_icache_range, . - sync_icache_range
