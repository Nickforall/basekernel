//! A minimal reader for the flattened device tree (FDT, or DTB) that QEMU
//! gives the kernel: just enough to find RAM.
//!
//! The format is in chapter 5 of the Devicetree Specification. A blob
//! starts with a header, then has a structure block and a strings block.
//! The structure block is a sequence of 32-bit tokens describing a tree of
//! nodes, each with named properties. Property names are stored once, in
//! the strings block. Every number is big-endian.
//!
//! The memory reservation block (also in the header) and `/reserved-memory`
//! are ignored: QEMU virt puts nothing in either.

use core::slice;

/// A range of physical memory.
pub struct Region {
    pub base: usize,
    pub size: usize,
}

/// A device tree blob in memory.
pub struct DeviceTree {
    blob: &'static [u8],
}

const FDT_MAGIC: u32 = 0xd00d_feed;
/// The header is ten 32-bit fields.
const HEADER_SIZE: usize = 40;

// Structure block tokens.
/// Start of a node, followed by its name (NUL-terminated, padded to 4 bytes).
const FDT_BEGIN_NODE: u32 = 1;
/// End of the node most recently started.
const FDT_END_NODE: u32 = 2;
/// A property of the current node: value length, offset of its name in the
/// strings block, then the value, padded to 4 bytes.
const FDT_PROP: u32 = 3;
/// Nothing; skip it.
const FDT_NOP: u32 = 4;

impl DeviceTree {
    /// The device tree at virtual address `addr`.
    ///
    /// # Safety
    /// `addr` must be mapped and readable for the header's 40 bytes, and if
    /// those start with the device tree magic number, for the whole blob,
    /// which nothing may change for as long as the kernel runs.
    pub unsafe fn at(addr: usize) -> Result<Self, &'static str> {
        // SAFETY: the caller guarantees the header is readable.
        let header = unsafe { slice::from_raw_parts(addr as *const u8, HEADER_SIZE) };
        if be32(header, 0) != Some(FDT_MAGIC) {
            return Err("no device tree magic number");
        }
        let size = be32(header, 4).ok_or("short header")? as usize;
        if size < HEADER_SIZE {
            return Err("blob smaller than its header");
        }
        // SAFETY: the magic number is there, so the caller guarantees the
        // whole blob is readable and stays unchanged.
        let blob = unsafe { slice::from_raw_parts(addr as *const u8, size) };
        Ok(Self { blob })
    }

    /// Size of the blob in bytes.
    pub fn size(&self) -> usize {
        self.blob.len()
    }

    /// The first region in the `reg` property of the first node whose
    /// `device_type` is "memory", or None if there is none or the blob is
    /// malformed.
    pub fn memory(&self) -> Option<Region> {
        let structs = self.blob.get(be32(self.blob, 8)? as usize..)?;
        let strings = self.blob.get(be32(self.blob, 12)? as usize..)?;

        // How many 32-bit cells make up an address and a size in the `reg`
        // of the root's children. The root's own properties say; these are
        // the specification's defaults if it doesn't.
        let (mut address_cells, mut size_cells) = (2, 1);
        // The root node is at depth 1, memory nodes at depth 2.
        let mut depth = 0;
        let mut is_memory = false;
        let mut reg = None;

        let mut pos = 0;
        loop {
            let token = be32(structs, pos)?;
            pos += 4;
            match token {
                FDT_BEGIN_NODE => {
                    let name_len = structs.get(pos..)?.iter().position(|&b| b == 0)?;
                    pos = (pos + name_len + 1).next_multiple_of(4);
                    depth += 1;
                    if depth == 2 {
                        is_memory = false;
                        reg = None;
                    }
                }
                FDT_END_NODE => {
                    if depth == 2 && is_memory {
                        let reg: &[u8] = reg?;
                        return Some(Region {
                            base: cells(reg, 0, address_cells)?,
                            size: cells(reg, 4 * address_cells, size_cells)?,
                        });
                    }
                    depth = usize::checked_sub(depth, 1)?;
                }
                FDT_PROP => {
                    let len = be32(structs, pos)? as usize;
                    let name_offset = be32(structs, pos + 4)? as usize;
                    let value = structs.get(pos + 8..pos + 8 + len)?;
                    pos = (pos + 8 + len).next_multiple_of(4);
                    let name = until_nul(strings.get(name_offset..)?)?;
                    match (depth, name) {
                        (1, b"#address-cells") => address_cells = be32(value, 0)? as usize,
                        (1, b"#size-cells") => size_cells = be32(value, 0)? as usize,
                        (2, b"device_type") => is_memory = value == b"memory\0",
                        (2, b"reg") => reg = Some(value),
                        _ => {}
                    }
                }
                FDT_NOP => {}
                // FDT_END, or garbage: no memory node.
                _ => return None,
            }
        }
    }
}

/// The big-endian u32 at `offset`, if `bytes` is long enough.
fn be32(bytes: &[u8], offset: usize) -> Option<u32> {
    let word = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes(word.try_into().ok()?))
}

/// A number made of `count` big-endian 32-bit cells at `offset`, most
/// significant first. One or two cells; more would not fit in 64 bits.
fn cells(bytes: &[u8], offset: usize, count: usize) -> Option<usize> {
    if !(1..=2).contains(&count) {
        return None;
    }
    let mut value = 0;
    for i in 0..count {
        value = (value << 32) | be32(bytes, offset + 4 * i)? as usize;
    }
    Some(value)
}

/// `bytes` up to the first NUL.
fn until_nul(bytes: &[u8]) -> Option<&[u8]> {
    Some(&bytes[..bytes.iter().position(|&b| b == 0)?])
}
