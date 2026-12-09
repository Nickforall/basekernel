/*
 * Kernel memory layout.
 *
 * The kernel is linked in the upper half of the address space, at
 * KERNEL_VIRT_OFFSET + its physical address, and loaded at the physical
 * address. Each section's AT(...) gives that load address, which becomes the
 * ELF segment's physical address (p_paddr); QEMU loads segments there.
 *
 * QEMU puts the device tree at the start of RAM (0x4000_0000), but only if
 * it fits below the kernel; otherwise it silently leaves it out. QEMU
 * always makes the blob 1 MiB, so the kernel starts 1 MiB in, at
 * 0x4010_0000.
 *
 * Until boot.S turns the MMU on, the CPU runs this code at its physical
 * address, so the entry point is the physical address of _start, and the
 * code before the MMU is on uses only PC-relative addressing.
 *
 * Section boundaries that change page permissions are 4 KB aligned, so the
 * kernel can map text read-only and executable, rodata read-only, and the
 * rest writable but not executable (see src/mm/paging.rs).
 */

/* Must match platform::KERNEL_VIRT_OFFSET; checked at the end of this file. */
KERNEL_VIRT_OFFSET = 0xffff000000000000;
KERNEL_PHYS_BASE   = 0x40100000;

/* Boot stack for core 0. Nothing guards its bottom: an overflow runs into BSS. */
KERNEL_STACK_SIZE = 64K;

ENTRY(_start_phys)

SECTIONS
{
    . = KERNEL_VIRT_OFFSET + KERNEL_PHYS_BASE;
    __kernel_start = .;

    /* _start first, so the image begins with the first instruction to run. */
    __text_start = .;
    .text.boot : AT(ADDR(.text.boot) - KERNEL_VIRT_OFFSET) { KEEP(*(.text.boot)) }
    .text      : AT(ADDR(.text) - KERNEL_VIRT_OFFSET) { *(.text .text.*) }
    . = ALIGN(4K);
    __text_end = .;

    __rodata_start = .;
    .rodata    : AT(ADDR(.rodata) - KERNEL_VIRT_OFFSET) { *(.rodata .rodata.*) }
    . = ALIGN(4K);
    __rodata_end = .;

    .data      : AT(ADDR(.data) - KERNEL_VIRT_OFFSET) { *(.data .data.*) }

    /*
     * Zero-initialised statics. boot.S clears this range 16 bytes at a time,
     * so both ends are 16-byte aligned. (QEMU's loader also zeroes it, but
     * other loaders need not.)
     */
    .bss (NOLOAD) : AT(ADDR(.bss) - KERNEL_VIRT_OFFSET) ALIGN(16) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    /* The stack grows down from __stack_top, which must be 16-byte aligned. */
    .stack (NOLOAD) : AT(ADDR(.stack) - KERNEL_VIRT_OFFSET) ALIGN(16) {
        . += KERNEL_STACK_SIZE;
        __stack_top = .;
    }

    . = ALIGN(4K);
    __kernel_end = .;

    /*
     * Unwind tables. With panic = "abort" nothing ever unwinds, and if left
     * in, lld places them ahead of .text.boot as orphan sections.
     */
    /DISCARD/ : { *(.eh_frame) *(.eh_frame_hdr) *(.comment) *(.note .note.*) }
}

/* The physical address of _start, where QEMU jumps with the MMU off. */
_start_phys = _start - KERNEL_VIRT_OFFSET;

/* boot.S defines __rust_kernel_virt_offset from platform::KERNEL_VIRT_OFFSET. */
ASSERT(__rust_kernel_virt_offset == KERNEL_VIRT_OFFSET,
       "linker.ld and platform.rs disagree on KERNEL_VIRT_OFFSET")

/* boot.S's temporary tables map only the first GB of RAM (1 to 2 GB physical). */
ASSERT(__kernel_end - KERNEL_VIRT_OFFSET <= 0x80000000,
       "the kernel image does not fit in the boot tables' 1 GB of RAM")
