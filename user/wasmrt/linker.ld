/*
 * Linker script for the EL0 WASM runtime (`wasmrt`).
 *
 * Linked at USER_CODE_BASE (0x0040_0000) with page-aligned section boundaries
 * so the kernel can map `.text` r-x (shared), `.rodata` r-- (shared), and
 * `.data`+`.bss` rw- (private per process) with zero ELF parsing in EL1.
 */

ENTRY(_start)

PHDRS
{
    text   PT_LOAD FLAGS(5); /* R | X */
    rodata PT_LOAD FLAGS(4); /* R */
    data   PT_LOAD FLAGS(6); /* R | W */
}

SECTIONS
{
    . = 0x00400000;

    .text : {
        KEEP(*(.text.start))
        *(.text .text.*)
    } :text

    . = ALIGN(4K);
    .rodata : {
        *(.rodata .rodata.*)
    } :rodata

    . = ALIGN(4K);
    .data : {
        *(.data .data.*)
    } :data

    .bss (NOLOAD) : ALIGN(16) {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    /DISCARD/ : { *(.eh_frame) *(.eh_frame_hdr) *(.comment) *(.note .note.*) }
}
