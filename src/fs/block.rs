//! Block device abstraction and sparse in-memory RAM disk.
//!
//! Storage drivers (RAM disks now, `virtio-blk` later) implement `BlockDevice`
//! in 512-byte sectors so filesystems like `fs::fat` remain completely storage-
//! agnostic.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;

/// Standard logical sector size in bytes.
pub const SECTOR_SIZE: usize = 512;

/// Errors returned by a `BlockDevice`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    /// Sector index (`lba`) is out of range for this device.
    OutOfRange,
    /// Caller buffer length did not match `sector_size()`.
    InvalidBufferLen,
    /// Write attempted on a read-only device.
    ReadOnly,
}

/// Sector-addressable storage device.
pub trait BlockDevice: Send {
    /// Logical sector size in bytes (512 for standard disks and FAT).
    fn sector_size(&self) -> usize {
        SECTOR_SIZE
    }

    /// Total number of sectors on this device.
    fn sector_count(&self) -> u64;

    /// Reads sector `lba` into `buf` (must be `sector_size()` bytes).
    fn read_sector(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError>;

    /// Writes `buf` (must be `sector_size()` bytes) to sector `lba`.
    fn write_sector(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError>;

    /// Flushes any buffered writes to the underlying storage.
    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// Sparse in-memory block device.
///
/// Unwritten sectors read back as zeroes and consume no heap memory, while
/// writing an all-zero sector frees its backing slot. This allows spec-compliant
/// FAT16 (>= 2 MiB) and FAT32 (>= 32 MiB) volumes to run comfortably inside the
/// kernel's 4 MiB heap.
pub struct RamDisk {
    sector_count: u64,
    sectors: BTreeMap<u64, Box<[u8; SECTOR_SIZE]>>,
    read_only: bool,
}

impl RamDisk {
    /// Creates a zero-initialized read-write RAM disk of `sector_count` sectors.
    pub fn new(sector_count: u64) -> Self {
        Self {
            sector_count,
            sectors: BTreeMap::new(),
            read_only: false,
        }
    }

    /// Creates a RAM disk initialized from a raw disk image slice.
    /// Trailing partial sectors (if any) are zero-padded.
    #[cfg(feature = "selftest")]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let sector_count = bytes.len().div_ceil(SECTOR_SIZE) as u64;
        let mut disk = Self::new(sector_count);
        for (idx, chunk) in bytes.chunks(SECTOR_SIZE).enumerate() {
            if chunk.iter().all(|&b| b == 0) {
                continue;
            }
            let mut sec = Box::new([0u8; SECTOR_SIZE]);
            sec[..chunk.len()].copy_from_slice(chunk);
            disk.sectors.insert(idx as u64, sec);
        }
        disk
    }

    /// Toggles read-only protection on this RAM disk.
    #[cfg(feature = "selftest")]
    pub fn set_read_only(&mut self, ro: bool) {
        self.read_only = ro;
    }

    /// Number of non-zero sectors currently allocated on the heap.
    #[cfg(feature = "selftest")]
    pub fn allocated_sectors(&self) -> usize {
        self.sectors.len()
    }
}

impl BlockDevice for RamDisk {
    fn sector_count(&self) -> u64 {
        self.sector_count
    }

    fn read_sector(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        if buf.len() != SECTOR_SIZE {
            return Err(BlockError::InvalidBufferLen);
        }
        if lba >= self.sector_count {
            return Err(BlockError::OutOfRange);
        }
        if let Some(sec) = self.sectors.get(&lba) {
            buf.copy_from_slice(&sec[..]);
        } else {
            buf.fill(0);
        }
        Ok(())
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        if buf.len() != SECTOR_SIZE {
            return Err(BlockError::InvalidBufferLen);
        }
        if lba >= self.sector_count {
            return Err(BlockError::OutOfRange);
        }
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        if buf.iter().all(|&b| b == 0) {
            self.sectors.remove(&lba);
            return Ok(());
        }
        if let Some(sec) = self.sectors.get_mut(&lba) {
            sec.copy_from_slice(buf);
        } else {
            let mut sec = Box::new([0u8; SECTOR_SIZE]);
            sec.copy_from_slice(buf);
            self.sectors.insert(lba, sec);
        }
        Ok(())
    }
}
