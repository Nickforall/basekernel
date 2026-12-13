//! Fixed addresses and interrupt IDs of the QEMU `virt` machine, and where
//! the kernel puts things in the virtual address space.
//!
//! Every hardware address the kernel uses is defined here and nowhere else.
//! These are physical addresses; with the MMU on, the kernel reaches them at
//! `mm::phys_to_virt(addr)`. Assembly gets these values through `const`
//! operands of `global_asm!`. Entries are added as milestones start using
//! them. The full map is in PLAN.md.

/// GICv2 distributor registers.
pub const GICD_BASE: usize = 0x0800_0000;
pub const GICD_SIZE: usize = 0x1_0000;
/// GICv2 CPU interface registers.
pub const GICC_BASE: usize = 0x0801_0000;
pub const GICC_SIZE: usize = 0x1_0000;

/// Interrupt ID of the EL1 physical timer: private peripheral interrupt
/// (PPI) 14, and PPIs start at ID 16.
pub const TIMER_IRQ: u32 = 30;
/// Interrupt ID of UART0: shared peripheral interrupt (SPI) 1, and SPIs
/// start at ID 32.
pub const UART0_IRQ: u32 = 33;

/// PL011 UART registers.
pub const UART0_BASE: usize = 0x0900_0000;
pub const UART0_SIZE: usize = 0x1000;

/// Clock feeding the PL011, used to compute the baud rate divisor. The device
/// tree's `apb-pclk` node gives it as 24 MHz (`clk24mhz`).
pub const UART0_CLOCK_HZ: u32 = 24_000_000;

/// A physical address with nothing behind it. QEMU virt puts no device or RAM
/// between the virtio-mmio slots (from 0x0a00_0000) and the platform bus at
/// 0x0c00_0000, and the kernel maps nothing there. The fault tests write to
/// its virtual alias.
#[cfg(feature = "selftest")]
pub const UNASSIGNED_ADDR: usize = 0x0b00_0000;

/// Start of RAM. Its size comes from the device tree.
pub const RAM_BASE: usize = 0x4000_0000;
/// Where QEMU puts the device tree blob for an ELF kernel: the start of RAM.
/// It does so only if the blob (always 1 MiB) fits below the kernel, and
/// otherwise leaves it out without a word, which is why linker.ld starts the
/// kernel 1 MiB into RAM.
pub const DTB_ADDR: usize = RAM_BASE;

/// Where physical memory appears in the kernel's (upper-half) address
/// space: virtual address = physical address + this. The kernel image is
/// linked there too (see linker.ld, which repeats this value).
pub const KERNEL_VIRT_OFFSET: usize = 0xffff_0000_0000_0000;

/// One past the highest valid lower-half (TTBR0_EL1) virtual address: 2^48,
/// matching TCR_EL1.T0SZ = 16. Any address >= this is either non-canonical or
/// in the kernel's upper half and must be rejected by user-pointer checks.
pub const USER_ADDR_LIMIT: usize = 1 << 48;

/// Base virtual address for user code (.text, mapped r-x, PXN=1). Leaves the
/// first 4 MiB unmapped so null-pointer and small-offset dereferences fault.
#[cfg(feature = "selftest")]
pub const USER_CODE_BASE: usize = 0x0000_0000_0040_0000;

/// Base virtual address for a user process's read-write data pages (rw-,
/// UXN=1, PXN=1).
#[cfg(feature = "selftest")]
pub const USER_DATA_BASE: usize = 0x0000_0000_0080_0000;

/// Initial top of a user process's stack (SP_EL0, 16-byte aligned). The page
/// immediately below the mapped stack pages is left unmapped as a hardware
/// guard page.
pub const USER_STACK_TOP: usize = 0x0000_0000_1000_0000;
/// Number of 4 KB pages mapped for each M6 assembly test process's stack (16 KiB).
#[cfg(feature = "selftest")]
pub const USER_STACK_PAGES: usize = 4;
/// Number of 4 KB pages mapped for each WASM runtime process's EL0 stack (32 KiB).
pub const USER_WASM_STACK_PAGES: usize = 8;

/// Base virtual address where a WASM process's `.wasm` binary is mapped
/// read-only (`USER_RODATA`: r--, UXN=1, PXN=1).
pub const USER_WASM_BASE: usize = 0x0000_0000_0100_0000;

/// Base virtual address for a WASM process's linear memory (`USER_DATA`: rw-,
/// UXN=1, PXN=1), grown on demand in 64 KiB WASM pages via `SYS_MEM_GROW`.
/// Addresses above the mapped pages remain unmapped as a hardware guard.
pub const USER_WASM_MEM_BASE: usize = 0x0000_0000_2000_0000;
