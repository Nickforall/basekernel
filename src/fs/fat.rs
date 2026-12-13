//! Read-write FAT16 / FAT32 filesystem adapter (8.3 short names) over any
//! `BlockDevice`.
//!
//! Follows the Microsoft FAT specification (`fatgen103`):
//! - Auto-detects FAT16 vs FAT32 strictly from `CountOfClusters` (rejects FAT12
//!   and malformed BPBs). Also detects an MBR partition table at LBA 0 and
//!   mounts the first FAT partition if sector 0 is not itself a BPB.
//! - Maintains all FAT copies in sync, preserves the reserved top 4 bits of
//!   FAT32 entries, zeroes newly allocated clusters, guards every cluster-chain
//!   walk against cycles, and validates directory slots on every file access.
//! - Exposes `FatDir` and `FatFile` implementing the kernel's `DirNode` and
//!   `FileNode` VFS traits so capabilities and EL0 syscalls work seamlessly.

use crate::fs::block::{BlockDevice, BlockError, SECTOR_SIZE};
use crate::fs::{DirEntryInfo, DirNode, FileNode, FsError, Node, NodeKind};
use crate::sync::SpinLock;
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

const DIR_ENTRY_SIZE: usize = 32;
const ENTRIES_PER_SECTOR: usize = SECTOR_SIZE / DIR_ENTRY_SIZE;

// FAT directory entry attribute bits.
const ATTR_READ_ONLY: u8 = 0x01;
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LONG_NAME: u8 = 0x0F;

// NT case-preservation bits in `DIR_NTRes` (byte 12).
const NT_RES_LOWER_BASE: u8 = 0x08;
const NT_RES_LOWER_EXT: u8 = 0x10;

// Cluster count thresholds from the Microsoft FAT specification.
const FAT16_MIN_CLUSTERS: u32 = 4085;
const FAT32_MIN_CLUSTERS: u32 = 65_525;

// End-of-clusterchain and bad-cluster sentinels.
const FAT16_EOC_MIN: u32 = 0xFFF8;
const FAT16_EOC_WRITE: u32 = 0xFFFF;
const FAT16_BAD_CLUSTER: u32 = 0xFFF7;

const FAT32_MASK: u32 = 0x0FFF_FFFF;
const FAT32_EOC_MIN: u32 = 0x0FFF_FFF8;
const FAT32_EOC_WRITE: u32 = 0x0FFF_FFFF;
const FAT32_BAD_CLUSTER: u32 = 0x0FFF_FFF7;

const DOT_NAME: [u8; 11] = *b".          ";
const DOTDOT_NAME: [u8; 11] = *b"..         ";

/// FAT variant determined by cluster count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatType {
    Fat16,
    Fat32,
}

/// Errors produced by the FAT adapter and formatter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatError {
    Block(BlockError),
    InvalidBpb,
    UnsupportedFat12,
    Corrupt,
    NotFound,
    AlreadyExists,
    IsADirectory,
    NotEmpty,
    InvalidName,
    InvalidInput,
    ReadOnly,
    NoSpace,
}

impl From<BlockError> for FatError {
    fn from(err: BlockError) -> Self {
        match err {
            BlockError::ReadOnly => Self::ReadOnly,
            other => Self::Block(other),
        }
    }
}

impl From<FatError> for FsError {
    fn from(err: FatError) -> Self {
        match err {
            FatError::NotFound => FsError::NotFound,
            FatError::AlreadyExists => FsError::AlreadyExists,
            FatError::IsADirectory => FsError::IsADirectory,
            FatError::NotEmpty => FsError::NotEmpty,
            FatError::InvalidName => FsError::InvalidName,
            FatError::InvalidInput => FsError::InvalidInput,
            FatError::ReadOnly => FsError::ReadOnly,
            FatError::NoSpace => FsError::NoSpace,
            FatError::Block(_)
            | FatError::InvalidBpb
            | FatError::UnsupportedFat12
            | FatError::Corrupt => FsError::Io,
        }
    }
}

/// Parsed BIOS Parameter Block geometry.
#[derive(Clone, Copy, Debug)]
struct Bpb {
    fat_type: FatType,
    /// Starting LBA of the FAT partition on the underlying block device.
    part_lba: u64,
    sec_per_clus: u32,
    rsvd_sec_cnt: u32,
    num_fats: u32,
    fat_sz: u32,
    root_dir_sectors: u32,
    first_data_sector: u32,
    cluster_count: u32,
    /// Root directory start cluster (FAT32 only; 0 on FAT16).
    root_clus: u32,
    /// FSInfo sector offset from `part_lba` (FAT32 only; 0 if unused).
    fs_info_sec: u32,
}

impl Bpb {
    fn cluster_size(&self) -> u32 {
        self.sec_per_clus * SECTOR_SIZE as u32
    }

    fn max_cluster(&self) -> u32 {
        self.cluster_count + 1
    }

    fn is_valid_cluster(&self, cluster: u32) -> bool {
        cluster >= 2 && cluster <= self.max_cluster()
    }

    fn cluster_to_lba(&self, cluster: u32) -> Result<u64, FatError> {
        if !self.is_valid_cluster(cluster) {
            return Err(FatError::Corrupt);
        }
        let rel = self.first_data_sector as u64 + (cluster - 2) as u64 * self.sec_per_clus as u64;
        Ok(self.part_lba + rel)
    }

    fn fat_start_lba(&self, fat_index: u32) -> u64 {
        self.part_lba + self.rsvd_sec_cnt as u64 + fat_index as u64 * self.fat_sz as u64
    }

    fn fat16_root_lba(&self) -> u64 {
        self.part_lba + self.rsvd_sec_cnt as u64 + self.num_fats as u64 * self.fat_sz as u64
    }

    fn root_location(&self) -> DirLocation {
        match self.fat_type {
            FatType::Fat16 => DirLocation::Fat16Root,
            FatType::Fat32 => DirLocation::Cluster(self.root_clus),
        }
    }

    fn is_eoc(&self, val: u32) -> bool {
        match self.fat_type {
            FatType::Fat16 => val >= FAT16_EOC_MIN,
            FatType::Fat32 => (val & FAT32_MASK) >= FAT32_EOC_MIN,
        }
    }

    fn is_bad(&self, val: u32) -> bool {
        match self.fat_type {
            FatType::Fat16 => val == FAT16_BAD_CLUSTER,
            FatType::Fat32 => (val & FAT32_MASK) == FAT32_BAD_CLUSTER,
        }
    }

    fn eoc_value(&self) -> u32 {
        match self.fat_type {
            FatType::Fat16 => FAT16_EOC_WRITE,
            FatType::Fat32 => FAT32_EOC_WRITE,
        }
    }

    fn parse(boot: &[u8; SECTOR_SIZE], part_lba: u64, dev_sectors: u64) -> Result<Self, FatError> {
        if boot[510] != 0x55 || boot[511] != 0xAA {
            return Err(FatError::InvalidBpb);
        }

        let bytes_per_sec = read_u16_le(boot, 11) as usize;
        if bytes_per_sec != SECTOR_SIZE {
            return Err(FatError::InvalidBpb);
        }

        let sec_per_clus = boot[13] as u32;
        if sec_per_clus == 0 || !sec_per_clus.is_power_of_two() || sec_per_clus > 128 {
            return Err(FatError::InvalidBpb);
        }

        let rsvd_sec_cnt = read_u16_le(boot, 14) as u32;
        if rsvd_sec_cnt == 0 {
            return Err(FatError::InvalidBpb);
        }

        let num_fats = boot[16] as u32;
        if num_fats == 0 {
            return Err(FatError::InvalidBpb);
        }

        let root_ent_cnt = read_u16_le(boot, 17) as u32;
        let tot_sec_16 = read_u16_le(boot, 19) as u32;
        let fat_sz_16 = read_u16_le(boot, 22) as u32;
        let tot_sec_32 = read_u32_le(boot, 32);
        let fat_sz_32 = read_u32_le(boot, 36);

        let tot_sec = if tot_sec_16 != 0 {
            tot_sec_16
        } else {
            tot_sec_32
        };
        let fat_sz = if fat_sz_16 != 0 { fat_sz_16 } else { fat_sz_32 };
        if tot_sec == 0 || fat_sz == 0 {
            return Err(FatError::InvalidBpb);
        }

        let end_lba = part_lba
            .checked_add(tot_sec as u64)
            .ok_or(FatError::InvalidBpb)?;
        if end_lba > dev_sectors {
            return Err(FatError::InvalidBpb);
        }

        let root_dir_sectors = (root_ent_cnt
            .checked_mul(DIR_ENTRY_SIZE as u32)
            .ok_or(FatError::InvalidBpb)?)
        .div_ceil(SECTOR_SIZE as u32);
        let fat_total = num_fats.checked_mul(fat_sz).ok_or(FatError::InvalidBpb)?;
        let first_data_sector = rsvd_sec_cnt
            .checked_add(fat_total)
            .and_then(|v| v.checked_add(root_dir_sectors))
            .ok_or(FatError::InvalidBpb)?;
        if first_data_sector >= tot_sec {
            return Err(FatError::InvalidBpb);
        }

        let data_sectors = tot_sec - first_data_sector;
        let cluster_count = data_sectors / sec_per_clus;
        if cluster_count < FAT16_MIN_CLUSTERS {
            return Err(FatError::UnsupportedFat12);
        }

        let (fat_type, root_clus, fs_info_sec) = if cluster_count < FAT32_MIN_CLUSTERS {
            if fat_sz_16 == 0 || root_ent_cnt == 0 {
                return Err(FatError::InvalidBpb);
            }
            let fat_entries = (fat_sz as u64) * (SECTOR_SIZE as u64 / 2);
            if fat_entries < (cluster_count as u64 + 2) {
                return Err(FatError::InvalidBpb);
            }
            (FatType::Fat16, 0, 0)
        } else {
            if fat_sz_16 != 0 || root_ent_cnt != 0 {
                return Err(FatError::InvalidBpb);
            }
            let fat_entries = (fat_sz as u64) * (SECTOR_SIZE as u64 / 4);
            if fat_entries < (cluster_count as u64 + 2) {
                return Err(FatError::InvalidBpb);
            }
            let root_clus = read_u32_le(boot, 44);
            if root_clus < 2 || root_clus >= cluster_count + 2 {
                return Err(FatError::InvalidBpb);
            }
            let fs_info = read_u16_le(boot, 48) as u32;
            let fs_info_sec = if fs_info > 0 && fs_info < rsvd_sec_cnt {
                fs_info
            } else {
                0
            };
            (FatType::Fat32, root_clus, fs_info_sec)
        };

        Ok(Self {
            fat_type,
            part_lba,
            sec_per_clus,
            rsvd_sec_cnt,
            num_fats,
            fat_sz,
            root_dir_sectors,
            first_data_sector,
            cluster_count,
            root_clus,
            fs_info_sec,
        })
    }
}

/// Inspects an MBR partition table at sector 0 and returns the starting LBA of
/// the first FAT16/FAT32 partition, if any.
fn find_mbr_fat_partition(mbr: &[u8; SECTOR_SIZE], dev_sectors: u64) -> Option<u64> {
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return None;
    }
    for i in 0..4 {
        let off = 446 + i * 16;
        let part_type = mbr[off + 4];
        let is_fat = matches!(part_type, 0x04 | 0x06 | 0x0B | 0x0C | 0x0E);
        if !is_fat {
            continue;
        }
        let lba_start = read_u32_le(mbr, off + 8) as u64;
        let lba_len = read_u32_le(mbr, off + 12) as u64;
        if lba_start > 0 && lba_len > 0 && lba_start.saturating_add(lba_len) <= dev_sectors {
            return Some(lba_start);
        }
    }
    None
}

// --- 8.3 short names ---------------------------------------------------------

fn is_valid_short_char(b: u8) -> bool {
    b.is_ascii_uppercase()
        || b.is_ascii_digit()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'-'
                | b'@'
                | b'^'
                | b'_'
                | b'`'
                | b'{'
                | b'}'
                | b'~'
        )
}

/// Encodes a filename into an 11-byte uppercase FAT 8.3 name plus `DIR_NTRes`
/// case-preservation flags. Rejects `.`, `..`, empty names, invalid characters,
/// multiple dots, and components longer than 8+3.
fn encode_short_name(name: &str) -> Result<([u8; 11], u8), FatError> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(FatError::InvalidName);
    }
    if name.starts_with('.') || name.ends_with('.') {
        return Err(FatError::InvalidName);
    }

    let (base, ext) = match name.split_once('.') {
        Some((b, e)) => {
            if e.is_empty() || e.contains('.') {
                return Err(FatError::InvalidName);
            }
            (b, e)
        }
        None => (name, ""),
    };

    if base.is_empty() || base.len() > 8 || ext.len() > 3 {
        return Err(FatError::InvalidName);
    }

    let mut out = [b' '; 11];
    let mut base_lower = false;
    let mut base_upper = false;
    for (i, &b) in base.as_bytes().iter().enumerate() {
        if b.is_ascii_lowercase() {
            base_lower = true;
        } else if b.is_ascii_uppercase() {
            base_upper = true;
        }
        let up = b.to_ascii_uppercase();
        if !is_valid_short_char(up) {
            return Err(FatError::InvalidName);
        }
        out[i] = up;
    }

    let mut ext_lower = false;
    let mut ext_upper = false;
    for (i, &b) in ext.as_bytes().iter().enumerate() {
        if b.is_ascii_lowercase() {
            ext_lower = true;
        } else if b.is_ascii_uppercase() {
            ext_upper = true;
        }
        let up = b.to_ascii_uppercase();
        if !is_valid_short_char(up) {
            return Err(FatError::InvalidName);
        }
        out[8 + i] = up;
    }

    let mut nt_res = 0u8;
    if base_lower && !base_upper {
        nt_res |= NT_RES_LOWER_BASE;
    }
    if ext_lower && !ext_upper {
        nt_res |= NT_RES_LOWER_EXT;
    }
    Ok((out, nt_res))
}

/// Decodes a raw 11-byte 8.3 directory entry name using `DIR_NTRes` case bits.
fn decode_short_name(raw: &[u8; 11], nt_res: u8) -> String {
    let mut base = [0u8; 8];
    base.copy_from_slice(&raw[0..8]);
    if base[0] == 0x05 {
        base[0] = 0xE5;
    }
    let base_len = base
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |idx| idx + 1);
    let ext = &raw[8..11];
    let ext_len = ext
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |idx| idx + 1);

    let lower_base = nt_res & NT_RES_LOWER_BASE != 0;
    let lower_ext = nt_res & NT_RES_LOWER_EXT != 0;

    let mut s = String::with_capacity(base_len + if ext_len > 0 { 1 + ext_len } else { 0 });
    for &b in &base[..base_len] {
        let ch = if lower_base {
            b.to_ascii_lowercase()
        } else {
            b
        };
        s.push(ch as char);
    }
    if ext_len > 0 {
        s.push('.');
        for &b in &ext[..ext_len] {
            let ch = if lower_ext {
                b.to_ascii_lowercase()
            } else {
                b
            };
            s.push(ch as char);
        }
    }
    s
}

// --- On-disk location types --------------------------------------------------

/// Where a directory's entries live on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirLocation {
    /// Fixed root directory region (FAT16 only).
    Fat16Root,
    /// Cluster-chain directory (FAT32 root or any subdirectory).
    Cluster(u32),
}

/// Exact on-disk location of a 32-byte directory entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirSlot {
    lba: u64,
    offset: usize,
}

/// Parsed 32-byte FAT directory entry.
#[derive(Clone, Debug)]
struct ParsedEntry {
    name: String,
    raw_name: [u8; 11],
    attr: u8,
    first_cluster: u32,
    size: u32,
    slot: DirSlot,
}

impl ParsedEntry {
    fn is_dir(&self) -> bool {
        self.attr & ATTR_DIRECTORY != 0
    }

    fn is_read_only(&self) -> bool {
        self.attr & ATTR_READ_ONLY != 0
    }
}

// --- FAT core state ----------------------------------------------------------

struct FatInner {
    dev: Box<dyn BlockDevice>,
    bpb: Bpb,
    next_free_hint: u32,
    read_only: bool,
}

impl FatInner {
    fn read_sector(&self, lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> Result<(), FatError> {
        self.dev.read_sector(lba, buf)?;
        Ok(())
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; SECTOR_SIZE]) -> Result<(), FatError> {
        if self.read_only {
            return Err(FatError::ReadOnly);
        }
        self.dev.write_sector(lba, buf)?;
        Ok(())
    }

    fn zero_cluster(&mut self, cluster: u32) -> Result<(), FatError> {
        let base_lba = self.bpb.cluster_to_lba(cluster)?;
        let zeros = [0u8; SECTOR_SIZE];
        for s in 0..self.bpb.sec_per_clus as u64 {
            self.write_sector(base_lba + s, &zeros)?;
        }
        Ok(())
    }

    /// Reads the FAT table entry for `cluster` from FAT 0.
    fn read_fat_entry(&self, cluster: u32) -> Result<u32, FatError> {
        if !self.bpb.is_valid_cluster(cluster) {
            return Err(FatError::Corrupt);
        }
        let mut sec = [0u8; SECTOR_SIZE];
        match self.bpb.fat_type {
            FatType::Fat16 => {
                let byte_off = cluster as u64 * 2;
                let sec_off = byte_off / SECTOR_SIZE as u64;
                let in_sec = (byte_off % SECTOR_SIZE as u64) as usize;
                self.read_sector(self.bpb.fat_start_lba(0) + sec_off, &mut sec)?;
                Ok(read_u16_le(&sec, in_sec) as u32)
            }
            FatType::Fat32 => {
                let byte_off = cluster as u64 * 4;
                let sec_off = byte_off / SECTOR_SIZE as u64;
                let in_sec = (byte_off % SECTOR_SIZE as u64) as usize;
                self.read_sector(self.bpb.fat_start_lba(0) + sec_off, &mut sec)?;
                Ok(read_u32_le(&sec, in_sec) & FAT32_MASK)
            }
        }
    }

    /// Writes `value` into `cluster`'s slot across all FAT copies.
    /// On FAT32, preserves the reserved top 4 bits of the existing entry.
    fn write_fat_entry(&mut self, cluster: u32, value: u32) -> Result<(), FatError> {
        if !self.bpb.is_valid_cluster(cluster) {
            return Err(FatError::Corrupt);
        }
        let mut sec = [0u8; SECTOR_SIZE];
        match self.bpb.fat_type {
            FatType::Fat16 => {
                let byte_off = cluster as u64 * 2;
                let sec_off = byte_off / SECTOR_SIZE as u64;
                let in_sec = (byte_off % SECTOR_SIZE as u64) as usize;
                for fat in 0..self.bpb.num_fats {
                    let lba = self.bpb.fat_start_lba(fat) + sec_off;
                    self.read_sector(lba, &mut sec)?;
                    write_u16_le(&mut sec, in_sec, value as u16);
                    self.write_sector(lba, &sec)?;
                }
            }
            FatType::Fat32 => {
                let byte_off = cluster as u64 * 4;
                let sec_off = byte_off / SECTOR_SIZE as u64;
                let in_sec = (byte_off % SECTOR_SIZE as u64) as usize;
                for fat in 0..self.bpb.num_fats {
                    let lba = self.bpb.fat_start_lba(fat) + sec_off;
                    self.read_sector(lba, &mut sec)?;
                    let old = read_u32_le(&sec, in_sec);
                    let merged = (old & !FAT32_MASK) | (value & FAT32_MASK);
                    write_u32_le(&mut sec, in_sec, merged);
                    self.write_sector(lba, &sec)?;
                }
            }
        }
        Ok(())
    }

    /// Follows one link in a cluster chain. Returns `Ok(None)` at EOC.
    fn next_cluster(&self, cluster: u32) -> Result<Option<u32>, FatError> {
        let entry = self.read_fat_entry(cluster)?;
        if self.bpb.is_eoc(entry) {
            Ok(None)
        } else if self.bpb.is_bad(entry) || !self.bpb.is_valid_cluster(entry) {
            Err(FatError::Corrupt)
        } else {
            Ok(Some(entry))
        }
    }

    /// Allocates one free cluster, zeroes all its sectors, marks it EOC, and
    /// optionally links `prev` -> new cluster.
    fn alloc_cluster(&mut self, prev: Option<u32>) -> Result<u32, FatError> {
        if self.read_only {
            return Err(FatError::ReadOnly);
        }
        let max = self.bpb.max_cluster();
        let total = self.bpb.cluster_count;
        let start = self.next_free_hint.clamp(2, max);

        let mut sec_buf = [0u8; SECTOR_SIZE];
        let mut cached_sec: Option<u64> = None;
        let mut found: Option<u32> = None;

        for step in 0..total {
            let c = 2 + ((start - 2 + step) % total);
            let (sec_off, in_sec) = match self.bpb.fat_type {
                FatType::Fat16 => {
                    let byte_off = c as u64 * 2;
                    (
                        byte_off / SECTOR_SIZE as u64,
                        (byte_off % SECTOR_SIZE as u64) as usize,
                    )
                }
                FatType::Fat32 => {
                    let byte_off = c as u64 * 4;
                    (
                        byte_off / SECTOR_SIZE as u64,
                        (byte_off % SECTOR_SIZE as u64) as usize,
                    )
                }
            };
            let lba = self.bpb.fat_start_lba(0) + sec_off;
            if cached_sec != Some(lba) {
                self.read_sector(lba, &mut sec_buf)?;
                cached_sec = Some(lba);
            }
            let val = match self.bpb.fat_type {
                FatType::Fat16 => read_u16_le(&sec_buf, in_sec) as u32,
                FatType::Fat32 => read_u32_le(&sec_buf, in_sec) & FAT32_MASK,
            };
            if val == 0 {
                found = Some(c);
                break;
            }
        }

        let new_clus = found.ok_or(FatError::NoSpace)?;
        let eoc = self.bpb.eoc_value();
        self.write_fat_entry(new_clus, eoc)?;
        if let Err(err) = self.zero_cluster(new_clus) {
            let _ = self.write_fat_entry(new_clus, 0);
            return Err(err);
        }
        if let Some(p) = prev
            && let Err(err) = self.write_fat_entry(p, new_clus)
        {
            let _ = self.write_fat_entry(new_clus, 0);
            return Err(err);
        }

        self.next_free_hint = if new_clus == max { 2 } else { new_clus + 1 };
        self.update_fs_info_hint(self.next_free_hint);
        Ok(new_clus)
    }

    /// Updates the FAT32 FSInfo next-free hint and invalidates the cached free
    /// count (`0xFFFF_FFFF`) so other FAT implementations recompute it cleanly.
    fn update_fs_info_hint(&mut self, next_free: u32) {
        if self.bpb.fat_type != FatType::Fat32 || self.bpb.fs_info_sec == 0 {
            return;
        }
        let lba = self.bpb.part_lba + self.bpb.fs_info_sec as u64;
        let mut sec = [0u8; SECTOR_SIZE];
        if self.read_sector(lba, &mut sec).is_err() {
            return;
        }
        if read_u32_le(&sec, 0) != 0x4161_5252 || read_u32_le(&sec, 484) != 0x6141_7272 {
            return;
        }
        write_u32_le(&mut sec, 488, 0xFFFF_FFFF);
        write_u32_le(&mut sec, 492, next_free);
        let _ = self.write_sector(lba, &sec);
    }

    /// Frees every cluster starting from `start_cluster`, guarding against cycles.
    fn free_chain(&mut self, start_cluster: u32) -> Result<(), FatError> {
        if start_cluster < 2 {
            return Ok(());
        }
        let mut cur = start_cluster;
        let mut steps = 0u32;
        loop {
            if steps > self.bpb.cluster_count {
                return Err(FatError::Corrupt);
            }
            steps += 1;
            let next = self.next_cluster(cur)?;
            self.write_fat_entry(cur, 0)?;
            if cur < self.next_free_hint {
                self.next_free_hint = cur;
            }
            match next {
                Some(n) => cur = n,
                None => break,
            }
        }
        self.update_fs_info_hint(self.next_free_hint);
        Ok(())
    }

    /// Collects all sectors belonging to `dir`, guarding against cluster cycles.
    fn dir_sectors(&self, dir: DirLocation) -> Result<(Vec<u64>, Option<u32>), FatError> {
        match dir {
            DirLocation::Fat16Root => {
                let start = self.bpb.fat16_root_lba();
                let mut sectors = Vec::with_capacity(self.bpb.root_dir_sectors as usize);
                for s in 0..self.bpb.root_dir_sectors as u64 {
                    sectors.push(start + s);
                }
                Ok((sectors, None))
            }
            DirLocation::Cluster(start_clus) => {
                let mut sectors = Vec::new();
                let mut cur = start_clus;
                let mut steps = 0u32;
                let last;
                loop {
                    if steps > self.bpb.cluster_count {
                        return Err(FatError::Corrupt);
                    }
                    steps += 1;
                    let base = self.bpb.cluster_to_lba(cur)?;
                    for s in 0..self.bpb.sec_per_clus as u64 {
                        sectors.push(base + s);
                    }
                    match self.next_cluster(cur)? {
                        Some(next) => cur = next,
                        None => {
                            last = cur;
                            break;
                        }
                    }
                }
                Ok((sectors, Some(last)))
            }
        }
    }

    fn parse_raw_entry(&self, raw: &[u8], slot: DirSlot) -> ParsedEntry {
        let mut raw_name = [0u8; 11];
        raw_name.copy_from_slice(&raw[0..11]);
        let attr = raw[11];
        let nt_res = raw[12];
        let hi = match self.bpb.fat_type {
            FatType::Fat16 => 0u32,
            FatType::Fat32 => read_u16_le(raw, 20) as u32,
        };
        let lo = read_u16_le(raw, 26) as u32;
        let first_cluster = (hi << 16) | lo;
        let size = read_u32_le(raw, 28);
        let name = decode_short_name(&raw_name, nt_res);
        ParsedEntry {
            name,
            raw_name,
            attr,
            first_cluster,
            size,
            slot,
        }
    }

    fn encode_raw_entry(
        &self,
        raw_name: &[u8; 11],
        attr: u8,
        nt_res: u8,
        first_cluster: u32,
        size: u32,
    ) -> [u8; DIR_ENTRY_SIZE] {
        let mut entry = [0u8; DIR_ENTRY_SIZE];
        entry[0..11].copy_from_slice(raw_name);
        entry[11] = attr;
        entry[12] = nt_res;
        if self.bpb.fat_type == FatType::Fat32 {
            write_u16_le(&mut entry, 20, (first_cluster >> 16) as u16);
        }
        write_u16_le(&mut entry, 26, (first_cluster & 0xFFFF) as u16);
        write_u32_le(&mut entry, 28, size);
        entry
    }

    /// Lists all visible entries (skipping deleted, LFN, volume label, `.` and `..`).
    fn list_dir(&self, dir: DirLocation) -> Result<Vec<ParsedEntry>, FatError> {
        let (sectors, _) = self.dir_sectors(dir)?;
        let mut sec = [0u8; SECTOR_SIZE];
        let mut entries = Vec::new();

        'outer: for lba in sectors {
            self.read_sector(lba, &mut sec)?;
            for i in 0..ENTRIES_PER_SECTOR {
                let off = i * DIR_ENTRY_SIZE;
                let raw = &sec[off..off + DIR_ENTRY_SIZE];
                match raw[0] {
                    0x00 => break 'outer,
                    0xE5 => continue,
                    _ => {}
                }
                let attr = raw[11];
                if attr == ATTR_LONG_NAME || (attr & ATTR_VOLUME_ID != 0) {
                    continue;
                }
                if raw[0..11] == DOT_NAME || raw[0..11] == DOTDOT_NAME {
                    continue;
                }
                entries.push(self.parse_raw_entry(raw, DirSlot { lba, offset: off }));
            }
        }
        Ok(entries)
    }

    /// Counts visible entries in `dir`.
    fn count_dir_entries(&self, dir: DirLocation) -> Result<u32, FatError> {
        let (sectors, _) = self.dir_sectors(dir)?;
        let mut sec = [0u8; SECTOR_SIZE];
        let mut count = 0u32;

        'outer: for lba in sectors {
            self.read_sector(lba, &mut sec)?;
            for i in 0..ENTRIES_PER_SECTOR {
                let off = i * DIR_ENTRY_SIZE;
                let raw = &sec[off..off + DIR_ENTRY_SIZE];
                match raw[0] {
                    0x00 => break 'outer,
                    0xE5 => continue,
                    _ => {}
                }
                let attr = raw[11];
                if attr == ATTR_LONG_NAME || (attr & ATTR_VOLUME_ID != 0) {
                    continue;
                }
                if raw[0..11] == DOT_NAME || raw[0..11] == DOTDOT_NAME {
                    continue;
                }
                count = count.saturating_add(1);
            }
        }
        Ok(count)
    }

    /// Finds an entry in `dir` matching `raw_name` (case-insensitive 8.3).
    fn find_by_raw_name(
        &self,
        dir: DirLocation,
        raw_name: &[u8; 11],
    ) -> Result<Option<ParsedEntry>, FatError> {
        let (sectors, _) = self.dir_sectors(dir)?;
        let mut sec = [0u8; SECTOR_SIZE];

        'outer: for lba in sectors {
            self.read_sector(lba, &mut sec)?;
            for i in 0..ENTRIES_PER_SECTOR {
                let off = i * DIR_ENTRY_SIZE;
                let raw = &sec[off..off + DIR_ENTRY_SIZE];
                match raw[0] {
                    0x00 => break 'outer,
                    0xE5 => continue,
                    _ => {}
                }
                let attr = raw[11];
                if attr == ATTR_LONG_NAME || (attr & ATTR_VOLUME_ID != 0) {
                    continue;
                }
                if &raw[0..11] == raw_name {
                    return Ok(Some(self.parse_raw_entry(raw, DirSlot { lba, offset: off })));
                }
            }
        }
        Ok(None)
    }

    /// Finds a free (`0x00` or `0xE5`) slot in `dir`, growing a cluster-chain
    /// directory by one zeroed cluster if all existing slots are full.
    fn find_or_grow_free_slot(&mut self, dir: DirLocation) -> Result<DirSlot, FatError> {
        let (sectors, last_clus) = self.dir_sectors(dir)?;
        let mut sec = [0u8; SECTOR_SIZE];

        for lba in sectors {
            self.read_sector(lba, &mut sec)?;
            for i in 0..ENTRIES_PER_SECTOR {
                let off = i * DIR_ENTRY_SIZE;
                let first = sec[off];
                if first == 0x00 || first == 0xE5 {
                    return Ok(DirSlot { lba, offset: off });
                }
            }
        }

        // All current slots are occupied. Only cluster-chain directories can grow.
        let Some(prev) = last_clus else {
            return Err(FatError::NoSpace);
        };
        let new_clus = self.alloc_cluster(Some(prev))?;
        let lba = self.bpb.cluster_to_lba(new_clus)?;
        Ok(DirSlot { lba, offset: 0 })
    }

    fn write_dir_slot(&mut self, slot: DirSlot, entry: &[u8; DIR_ENTRY_SIZE]) -> Result<(), FatError> {
        let mut sec = [0u8; SECTOR_SIZE];
        self.read_sector(slot.lba, &mut sec)?;
        sec[slot.offset..slot.offset + DIR_ENTRY_SIZE].copy_from_slice(entry);
        self.write_sector(slot.lba, &sec)
    }

    /// Re-reads a file's directory slot and confirms it still holds the same
    /// non-deleted regular file.
    fn load_file_entry(
        &self,
        slot: DirSlot,
        expected_raw_name: &[u8; 11],
    ) -> Result<ParsedEntry, FatError> {
        let mut sec = [0u8; SECTOR_SIZE];
        self.read_sector(slot.lba, &mut sec)?;
        let raw = &sec[slot.offset..slot.offset + DIR_ENTRY_SIZE];
        if raw[0] == 0x00 || raw[0] == 0xE5 || &raw[0..11] != expected_raw_name {
            return Err(FatError::NotFound);
        }
        let entry = self.parse_raw_entry(raw, slot);
        if entry.is_dir() {
            return Err(FatError::IsADirectory);
        }
        Ok(entry)
    }

    fn update_file_meta(
        &mut self,
        slot: DirSlot,
        first_cluster: u32,
        size: u32,
    ) -> Result<(), FatError> {
        let mut sec = [0u8; SECTOR_SIZE];
        self.read_sector(slot.lba, &mut sec)?;
        let raw = &mut sec[slot.offset..slot.offset + DIR_ENTRY_SIZE];
        if self.bpb.fat_type == FatType::Fat32 {
            write_u16_le(raw, 20, (first_cluster >> 16) as u16);
        }
        write_u16_le(raw, 26, (first_cluster & 0xFFFF) as u16);
        write_u32_le(raw, 28, size);
        self.write_sector(slot.lba, &sec)
    }

    fn create_file(&mut self, dir: DirLocation, name: &str) -> Result<ParsedEntry, FatError> {
        if self.read_only {
            return Err(FatError::ReadOnly);
        }
        let (raw_name, nt_res) = encode_short_name(name)?;
        if self.find_by_raw_name(dir, &raw_name)?.is_some() {
            return Err(FatError::AlreadyExists);
        }
        let slot = self.find_or_grow_free_slot(dir)?;
        let raw = self.encode_raw_entry(&raw_name, ATTR_ARCHIVE, nt_res, 0, 0);
        self.write_dir_slot(slot, &raw)?;
        Ok(self.parse_raw_entry(&raw, slot))
    }

    fn create_dir(&mut self, dir: DirLocation, name: &str) -> Result<(), FatError> {
        if self.read_only {
            return Err(FatError::ReadOnly);
        }
        let (raw_name, nt_res) = encode_short_name(name)?;
        if self.find_by_raw_name(dir, &raw_name)?.is_some() {
            return Err(FatError::AlreadyExists);
        }
        // Reserve parent slot first so a full FAT16 root fails cleanly without
        // allocating a child cluster.
        let slot = self.find_or_grow_free_slot(dir)?;
        let new_clus = self.alloc_cluster(None)?;

        // Per FAT spec, `..` stores cluster 0 whenever the parent is the root
        // directory (for both FAT16 and FAT32).
        let parent_dotdot_clus = match dir {
            DirLocation::Fat16Root => 0,
            DirLocation::Cluster(c) if self.bpb.fat_type == FatType::Fat32 && c == self.bpb.root_clus => 0,
            DirLocation::Cluster(c) => c,
        };

        let mut sec = [0u8; SECTOR_SIZE];
        let dot = self.encode_raw_entry(&DOT_NAME, ATTR_DIRECTORY, 0, new_clus, 0);
        let dotdot = self.encode_raw_entry(&DOTDOT_NAME, ATTR_DIRECTORY, 0, parent_dotdot_clus, 0);
        sec[0..DIR_ENTRY_SIZE].copy_from_slice(&dot);
        sec[DIR_ENTRY_SIZE..2 * DIR_ENTRY_SIZE].copy_from_slice(&dotdot);

        let child_lba = self.bpb.cluster_to_lba(new_clus)?;
        if let Err(err) = self.write_sector(child_lba, &sec) {
            let _ = self.free_chain(new_clus);
            return Err(err);
        }

        let parent_entry = self.encode_raw_entry(&raw_name, ATTR_DIRECTORY, nt_res, new_clus, 0);
        if let Err(err) = self.write_dir_slot(slot, &parent_entry) {
            let _ = self.free_chain(new_clus);
            return Err(err);
        }
        Ok(())
    }

    fn remove_entry(&mut self, dir: DirLocation, name: &str) -> Result<(), FatError> {
        if self.read_only {
            return Err(FatError::ReadOnly);
        }
        let (raw_name, _) = encode_short_name(name)?;
        let Some(entry) = self.find_by_raw_name(dir, &raw_name)? else {
            return Err(FatError::NotFound);
        };
        if entry.is_dir() {
            if entry.first_cluster < 2 {
                return Err(FatError::Corrupt);
            }
            if self.count_dir_entries(DirLocation::Cluster(entry.first_cluster))? > 0 {
                return Err(FatError::NotEmpty);
            }
        }

        // Mark directory entry deleted (`0xE5`), preserving following entries.
        let mut sec = [0u8; SECTOR_SIZE];
        self.read_sector(entry.slot.lba, &mut sec)?;
        sec[entry.slot.offset] = 0xE5;
        self.write_sector(entry.slot.lba, &sec)?;

        if entry.first_cluster >= 2 {
            self.free_chain(entry.first_cluster)?;
        }
        Ok(())
    }

    /// Walks a file's cluster chain and returns the cluster vector up to
    /// `max_clusters` (or the whole chain).
    fn collect_chain(&self, start_cluster: u32) -> Result<Vec<u32>, FatError> {
        let mut chain = Vec::new();
        if start_cluster < 2 {
            return Ok(chain);
        }
        let mut cur = start_cluster;
        loop {
            if chain.len() as u32 >= self.bpb.cluster_count {
                return Err(FatError::Corrupt);
            }
            chain.push(cur);
            match self.next_cluster(cur)? {
                Some(next) => cur = next,
                None => break,
            }
        }
        Ok(chain)
    }

    fn read_file(
        &self,
        slot: DirSlot,
        expected_raw_name: &[u8; 11],
        offset: usize,
        dst: &mut [u8],
    ) -> Result<usize, FatError> {
        let entry = self.load_file_entry(slot, expected_raw_name)?;
        if dst.is_empty() || offset >= entry.size as usize {
            return Ok(0);
        }
        let to_read = dst.len().min(entry.size as usize - offset);
        if to_read == 0 {
            return Ok(0);
        }
        if entry.first_cluster < 2 {
            return Err(FatError::Corrupt);
        }

        let clus_size = self.bpb.cluster_size() as usize;
        let start_clus_idx = offset / clus_size;

        // Advance to the starting cluster.
        let mut cur = entry.first_cluster;
        for _ in 0..start_clus_idx {
            cur = self.next_cluster(cur)?.ok_or(FatError::Corrupt)?;
        }

        let mut sec = [0u8; SECTOR_SIZE];
        let mut copied = 0usize;
        let mut cur_offset = offset % clus_size;

        while copied < to_read {
            let clus_lba = self.bpb.cluster_to_lba(cur)?;
            let sec_in_clus = cur_offset / SECTOR_SIZE;
            let off_in_sec = cur_offset % SECTOR_SIZE;
            let n = (to_read - copied).min(SECTOR_SIZE - off_in_sec);

            self.read_sector(clus_lba + sec_in_clus as u64, &mut sec)?;
            dst[copied..copied + n].copy_from_slice(&sec[off_in_sec..off_in_sec + n]);

            copied += n;
            cur_offset += n;
            if cur_offset == clus_size && copied < to_read {
                cur = self.next_cluster(cur)?.ok_or(FatError::Corrupt)?;
                cur_offset = 0;
            }
        }
        Ok(copied)
    }

    /// Zeroes bytes `[from..to)` inside a single cluster already in the file.
    fn zero_range_in_cluster(
        &mut self,
        cluster: u32,
        from: usize,
        to: usize,
    ) -> Result<(), FatError> {
        if from >= to {
            return Ok(());
        }
        let clus_lba = self.bpb.cluster_to_lba(cluster)?;
        let mut sec = [0u8; SECTOR_SIZE];
        let mut pos = from;
        while pos < to {
            let sec_idx = pos / SECTOR_SIZE;
            let off = pos % SECTOR_SIZE;
            let n = (to - pos).min(SECTOR_SIZE - off);
            let lba = clus_lba + sec_idx as u64;
            if off == 0 && n == SECTOR_SIZE {
                sec.fill(0);
            } else {
                self.read_sector(lba, &mut sec)?;
                sec[off..off + n].fill(0);
            }
            self.write_sector(lba, &sec)?;
            pos += n;
        }
        Ok(())
    }

    fn write_file(
        &mut self,
        slot: DirSlot,
        expected_raw_name: &[u8; 11],
        offset: usize,
        src: &[u8],
    ) -> Result<usize, FatError> {
        if self.read_only {
            return Err(FatError::ReadOnly);
        }
        let entry = self.load_file_entry(slot, expected_raw_name)?;
        if entry.is_read_only() {
            return Err(FatError::ReadOnly);
        }
        if src.is_empty() {
            return Ok(0);
        }

        let offset_u32 = u32::try_from(offset).map_err(|_| FatError::InvalidInput)?;
        let len_u32 = u32::try_from(src.len()).map_err(|_| FatError::InvalidInput)?;
        let end_u32 = offset_u32
            .checked_add(len_u32)
            .ok_or(FatError::InvalidInput)?;

        let clus_size = self.bpb.cluster_size() as usize;
        let needed_clusters = (end_u32 as usize).div_ceil(clus_size);

        let mut chain = self.collect_chain(entry.first_cluster)?;
        let old_chain_len = chain.len();

        // Allocate any additional clusters needed to reach `end_u32`.
        while chain.len() < needed_clusters {
            let prev = chain.last().copied();
            match self.alloc_cluster(prev) {
                Ok(c) => chain.push(c),
                Err(err) => {
                    // Roll back any newly allocated clusters on ENOSPC/error.
                    if chain.len() > old_chain_len {
                        let first_new = chain[old_chain_len];
                        if old_chain_len > 0 {
                            let _ = self.write_fat_entry(
                                chain[old_chain_len - 1],
                                self.bpb.eoc_value(),
                            );
                        }
                        let _ = self.free_chain(first_new);
                    }
                    return Err(err);
                }
            }
        }

        // If writing past current EOF, zero any gap inside the previously-last
        // cluster (newly allocated clusters were already zeroed on allocation).
        let old_size = entry.size as usize;
        if offset > old_size && old_size > 0 {
            let old_last_idx = (old_size - 1) / clus_size;
            let in_clus = old_size % clus_size;
            if in_clus != 0 && old_last_idx < old_chain_len {
                let gap_end = offset.min((old_last_idx + 1) * clus_size) - old_last_idx * clus_size;
                self.zero_range_in_cluster(chain[old_last_idx], in_clus, gap_end)?;
            }
        }

        // Write `src` across sectors.
        let mut sec = [0u8; SECTOR_SIZE];
        let mut written = 0usize;
        while written < src.len() {
            let abs = offset + written;
            let clus_idx = abs / clus_size;
            let in_clus = abs % clus_size;
            let sec_in_clus = in_clus / SECTOR_SIZE;
            let off_in_sec = in_clus % SECTOR_SIZE;
            let n = (src.len() - written).min(SECTOR_SIZE - off_in_sec);
            let lba = self.bpb.cluster_to_lba(chain[clus_idx])? + sec_in_clus as u64;

            if off_in_sec == 0 && n == SECTOR_SIZE {
                sec.copy_from_slice(&src[written..written + SECTOR_SIZE]);
            } else {
                self.read_sector(lba, &mut sec)?;
                sec[off_in_sec..off_in_sec + n].copy_from_slice(&src[written..written + n]);
            }
            self.write_sector(lba, &sec)?;
            written += n;
        }

        let new_first = chain.first().copied().unwrap_or(0);
        let new_size = entry.size.max(end_u32);
        if new_first != entry.first_cluster || new_size != entry.size {
            self.update_file_meta(slot, new_first, new_size)?;
        }
        Ok(written)
    }

    fn truncate_file(
        &mut self,
        slot: DirSlot,
        expected_raw_name: &[u8; 11],
        new_size: u32,
    ) -> Result<(), FatError> {
        if self.read_only {
            return Err(FatError::ReadOnly);
        }
        let entry = self.load_file_entry(slot, expected_raw_name)?;
        if entry.is_read_only() {
            return Err(FatError::ReadOnly);
        }
        if new_size == entry.size {
            return Ok(());
        }

        let clus_size = self.bpb.cluster_size() as usize;
        let needed_clusters = (new_size as usize).div_ceil(clus_size);
        let mut chain = self.collect_chain(entry.first_cluster)?;

        if needed_clusters == 0 {
            self.update_file_meta(slot, 0, 0)?;
            if entry.first_cluster >= 2 {
                self.free_chain(entry.first_cluster)?;
            }
            return Ok(());
        }

        if needed_clusters < chain.len() {
            let last_kept = chain[needed_clusters - 1];
            let first_freed = chain[needed_clusters];
            self.write_fat_entry(last_kept, self.bpb.eoc_value())?;
            self.free_chain(first_freed)?;
            chain.truncate(needed_clusters);
        } else if needed_clusters > chain.len() {
            let old_len = chain.len();
            while chain.len() < needed_clusters {
                let prev = chain.last().copied();
                match self.alloc_cluster(prev) {
                    Ok(c) => chain.push(c),
                    Err(err) => {
                        if chain.len() > old_len {
                            let first_new = chain[old_len];
                            if old_len > 0 {
                                let _ =
                                    self.write_fat_entry(chain[old_len - 1], self.bpb.eoc_value());
                            }
                            let _ = self.free_chain(first_new);
                        }
                        return Err(err);
                    }
                }
            }
            // Zero any gap in the old last cluster beyond old EOF.
            let old_size = entry.size as usize;
            if old_size > 0 && old_len > 0 {
                let in_clus = old_size % clus_size;
                if in_clus != 0 {
                    self.zero_range_in_cluster(chain[old_len - 1], in_clus, clus_size)?;
                }
            }
        }

        // If shrinking within a cluster, zero trailing slack bytes cleanly.
        if new_size < entry.size {
            let tail = (new_size as usize) % clus_size;
            if tail != 0 {
                let last_kept = chain[needed_clusters - 1];
                self.zero_range_in_cluster(last_kept, tail, clus_size)?;
            }
        }

        self.update_file_meta(slot, chain[0], new_size)
    }
}

// --- Public FatFs + VFS adapter nodes ----------------------------------------

/// A mounted FAT16 or FAT32 filesystem.
pub struct FatFs {
    inner: SpinLock<FatInner>,
    read_only: bool,
}

impl FatFs {
    /// Mounts a FAT16 or FAT32 volume from `dev`.
    pub fn mount(dev: Box<dyn BlockDevice>) -> Result<Arc<Self>, FatError> {
        Self::mount_with_mode(dev, false)
    }

    /// Mounts a FAT16 or FAT32 volume, optionally forcing read-only mode.
    pub fn mount_with_mode(
        dev: Box<dyn BlockDevice>,
        read_only: bool,
    ) -> Result<Arc<Self>, FatError> {
        if dev.sector_size() != SECTOR_SIZE {
            return Err(FatError::InvalidBpb);
        }
        let dev_sectors = dev.sector_count();
        if dev_sectors == 0 {
            return Err(FatError::InvalidBpb);
        }

        let mut sec0 = [0u8; SECTOR_SIZE];
        dev.read_sector(0, &mut sec0)?;

        let bpb = match Bpb::parse(&sec0, 0, dev_sectors) {
            Ok(bpb) => bpb,
            Err(first_err) => {
                // Sector 0 may be an MBR partition table rather than a superfloppy BPB.
                if let Some(part_lba) = find_mbr_fat_partition(&sec0, dev_sectors) {
                    let mut pbr = [0u8; SECTOR_SIZE];
                    dev.read_sector(part_lba, &mut pbr)?;
                    Bpb::parse(&pbr, part_lba, dev_sectors)?
                } else {
                    return Err(first_err);
                }
            }
        };

        Ok(Arc::new(Self {
            inner: SpinLock::new(FatInner {
                dev,
                bpb,
                next_free_hint: 2,
                read_only,
            }),
            read_only,
        }))
    }

    /// Returns the detected FAT variant (`Fat16` or `Fat32`).
    #[cfg(feature = "selftest")]
    pub fn fat_type(&self) -> FatType {
        self.inner.lock().bpb.fat_type
    }

    /// Returns the root directory of this volume as a VFS `DirNode`.
    pub fn root_dir(self: &Arc<Self>) -> Arc<dyn DirNode> {
        let loc = self.inner.lock().bpb.root_location();
        Arc::new(FatDir {
            fs: Arc::clone(self),
            loc,
        })
    }

    /// Verifies that every FAT copy is byte-for-byte identical to FAT 0.
    #[cfg(feature = "selftest")]
    pub fn verify_fat_mirrors(&self) -> Result<(), FatError> {
        let inner = self.inner.lock();
        if inner.bpb.num_fats < 2 {
            return Ok(());
        }
        let mut a = [0u8; SECTOR_SIZE];
        let mut b = [0u8; SECTOR_SIZE];
        for s in 0..inner.bpb.fat_sz as u64 {
            inner.read_sector(inner.bpb.fat_start_lba(0) + s, &mut a)?;
            for fat in 1..inner.bpb.num_fats {
                inner.read_sector(inner.bpb.fat_start_lba(fat) + s, &mut b)?;
                if a != b {
                    return Err(FatError::Corrupt);
                }
            }
        }
        Ok(())
    }

    /// Counts free data clusters in FAT 0 (used to assert zero cluster leaks).
    #[cfg(feature = "selftest")]
    pub fn free_cluster_count(&self) -> Result<u32, FatError> {
        let inner = self.inner.lock();
        let mut sec = [0u8; SECTOR_SIZE];
        let mut cached = None;
        let mut free = 0u32;
        for c in 2..=inner.bpb.max_cluster() {
            let (sec_off, in_sec) = match inner.bpb.fat_type {
                FatType::Fat16 => {
                    let b = c as u64 * 2;
                    (b / SECTOR_SIZE as u64, (b % SECTOR_SIZE as u64) as usize)
                }
                FatType::Fat32 => {
                    let b = c as u64 * 4;
                    (b / SECTOR_SIZE as u64, (b % SECTOR_SIZE as u64) as usize)
                }
            };
            let lba = inner.bpb.fat_start_lba(0) + sec_off;
            if cached != Some(lba) {
                inner.read_sector(lba, &mut sec)?;
                cached = Some(lba);
            }
            let val = match inner.bpb.fat_type {
                FatType::Fat16 => read_u16_le(&sec, in_sec) as u32,
                FatType::Fat32 => read_u32_le(&sec, in_sec) & FAT32_MASK,
            };
            if val == 0 {
                free += 1;
            }
        }
        Ok(free)
    }

    /// Total number of data clusters on this volume.
    #[cfg(feature = "selftest")]
    pub fn cluster_count(&self) -> u32 {
        self.inner.lock().bpb.cluster_count
    }

    /// Bytes per cluster on this volume.
    #[cfg(feature = "selftest")]
    pub fn cluster_size(&self) -> u32 {
        self.inner.lock().bpb.cluster_size()
    }
}

/// VFS directory node backed by a directory inside a `FatFs`.
struct FatDir {
    fs: Arc<FatFs>,
    loc: DirLocation,
}

impl DirNode for FatDir {
    fn writable(&self) -> bool {
        !self.fs.read_only
    }

    fn entry_count(&self) -> Result<u32, FsError> {
        let inner = self.fs.inner.lock();
        Ok(inner.count_dir_entries(self.loc)?)
    }

    fn readdir(&self, index: usize) -> Result<Option<DirEntryInfo>, FsError> {
        let inner = self.fs.inner.lock();
        let entries = inner.list_dir(self.loc)?;
        let Some(entry) = entries.into_iter().nth(index) else {
            return Ok(None);
        };
        let (kind, size) = if entry.is_dir() {
            let count = if entry.first_cluster >= 2 {
                inner.count_dir_entries(DirLocation::Cluster(entry.first_cluster))?
            } else {
                0
            };
            (NodeKind::Directory, count)
        } else {
            (NodeKind::File, entry.size)
        };
        Ok(Some(DirEntryInfo {
            name: entry.name,
            kind,
            size,
        }))
    }

    fn open(&self, name: &str) -> Result<Node, FsError> {
        let Ok((raw_name, _)) = encode_short_name(name) else {
            return Err(FsError::NotFound);
        };
        let inner = self.fs.inner.lock();
        let Some(entry) = inner.find_by_raw_name(self.loc, &raw_name)? else {
            return Err(FsError::NotFound);
        };
        if entry.is_dir() {
            if entry.first_cluster < 2 {
                return Err(FsError::Io);
            }
            Ok(Node::Directory(Arc::new(FatDir {
                fs: Arc::clone(&self.fs),
                loc: DirLocation::Cluster(entry.first_cluster),
            })))
        } else {
            let read_only = entry.is_read_only() || self.fs.read_only;
            Ok(Node::File(Arc::new(FatFile {
                fs: Arc::clone(&self.fs),
                name: entry.name,
                raw_name: entry.raw_name,
                slot: entry.slot,
                read_only,
            })))
        }
    }

    fn create_file(&self, name: &str) -> Result<Arc<dyn FileNode>, FsError> {
        let mut inner = self.fs.inner.lock();
        let entry = inner.create_file(self.loc, name)?;
        Ok(Arc::new(FatFile {
            fs: Arc::clone(&self.fs),
            name: entry.name,
            raw_name: entry.raw_name,
            slot: entry.slot,
            read_only: self.fs.read_only,
        }))
    }

    fn create_dir(&self, name: &str) -> Result<(), FsError> {
        let mut inner = self.fs.inner.lock();
        inner.create_dir(self.loc, name)?;
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<(), FsError> {
        let mut inner = self.fs.inner.lock();
        inner.remove_entry(self.loc, name)?;
        Ok(())
    }
}

/// VFS file node backed by a regular file inside a `FatFs`.
struct FatFile {
    fs: Arc<FatFs>,
    name: String,
    raw_name: [u8; 11],
    slot: DirSlot,
    read_only: bool,
}

impl FileNode for FatFile {
    fn name(&self) -> Cow<'static, str> {
        Cow::Owned(self.name.clone())
    }

    fn size(&self) -> Result<u32, FsError> {
        let inner = self.fs.inner.lock();
        let entry = inner.load_file_entry(self.slot, &self.raw_name)?;
        Ok(entry.size)
    }

    fn writable(&self) -> bool {
        !self.read_only
    }

    fn read_at(&self, offset: usize, dst: &mut [u8]) -> Result<usize, FsError> {
        let inner = self.fs.inner.lock();
        Ok(inner.read_file(self.slot, &self.raw_name, offset, dst)?)
    }

    fn write_at(&self, offset: usize, src: &[u8]) -> Result<usize, FsError> {
        let mut inner = self.fs.inner.lock();
        Ok(inner.write_file(self.slot, &self.raw_name, offset, src)?)
    }

    fn truncate(&self, new_size: u32) -> Result<(), FsError> {
        let mut inner = self.fs.inner.lock();
        inner.truncate_file(self.slot, &self.raw_name, new_size)?;
        Ok(())
    }
}

// --- In-kernel FAT16 / FAT32 formatter ---------------------------------------

/// Formats `dev` with a valid FAT16 or FAT32 filesystem (8.3 volume label).
///
/// The device must be large enough to hold the requested FAT variant's minimum
/// cluster count (`>= 4085` clusters for FAT16, `>= 65525` for FAT32).
pub fn format_fat(
    dev: &mut dyn BlockDevice,
    fat_type: FatType,
    label: &[u8; 11],
) -> Result<(), FatError> {
    if dev.sector_size() != SECTOR_SIZE {
        return Err(FatError::InvalidBpb);
    }
    let tot_sec = u32::try_from(dev.sector_count()).map_err(|_| FatError::InvalidInput)?;
    match fat_type {
        FatType::Fat16 => format_fat16(dev, tot_sec, label),
        FatType::Fat32 => format_fat32(dev, tot_sec, label),
    }
}

fn format_fat16(
    dev: &mut dyn BlockDevice,
    tot_sec: u32,
    label: &[u8; 11],
) -> Result<(), FatError> {
    const RSVD: u32 = 1;
    const NUM_FATS: u32 = 2;
    const ROOT_ENT_CNT: u32 = 512;
    const ROOT_DIR_SECS: u32 = (ROOT_ENT_CNT * DIR_ENTRY_SIZE as u32) / SECTOR_SIZE as u32;

    if tot_sec <= RSVD + ROOT_DIR_SECS + 16 {
        return Err(FatError::NoSpace);
    }
    let avail = tot_sec - RSVD - ROOT_DIR_SECS;

    // Pick the smallest power-of-2 sectors/cluster whose cluster count lands in
    // the FAT16 range [4085, 65524].
    let mut chosen = None;
    for spc in [1u32, 2, 4, 8, 16, 32, 64] {
        // Compute FAT size with a small fixed-point iteration.
        let mut fat_sz = 1u32;
        for _ in 0..4 {
            let Some(data_secs) = avail.checked_sub(NUM_FATS * fat_sz) else {
                fat_sz = u32::MAX;
                break;
            };
            let clusters = data_secs / spc;
            let need = ((clusters + 2) * 2).div_ceil(SECTOR_SIZE as u32);
            if need == fat_sz {
                break;
            }
            fat_sz = need;
        }
        if fat_sz == u32::MAX || fat_sz > u16::MAX as u32 {
            continue;
        }
        let Some(data_secs) = avail.checked_sub(NUM_FATS * fat_sz) else {
            continue;
        };
        let clusters = data_secs / spc;
        if (FAT16_MIN_CLUSTERS..FAT32_MIN_CLUSTERS).contains(&clusters) {
            chosen = Some((spc, fat_sz));
            break;
        }
    }
    let (sec_per_clus, fat_sz) = chosen.ok_or(FatError::InvalidInput)?;

    // Zero the FAT tables and root directory.
    let zeros = [0u8; SECTOR_SIZE];
    let first_data = RSVD + NUM_FATS * fat_sz + ROOT_DIR_SECS;
    for lba in RSVD as u64..first_data as u64 {
        dev.write_sector(lba, &zeros)?;
    }

    // Build boot sector / BPB.
    let mut boot = [0u8; SECTOR_SIZE];
    boot[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
    boot[3..11].copy_from_slice(b"BASEKERN");
    write_u16_le(&mut boot, 11, SECTOR_SIZE as u16);
    boot[13] = sec_per_clus as u8;
    write_u16_le(&mut boot, 14, RSVD as u16);
    boot[16] = NUM_FATS as u8;
    write_u16_le(&mut boot, 17, ROOT_ENT_CNT as u16);
    if tot_sec <= u16::MAX as u32 {
        write_u16_le(&mut boot, 19, tot_sec as u16);
    } else {
        write_u32_le(&mut boot, 32, tot_sec);
    }
    boot[21] = 0xF8; // fixed disk media descriptor
    write_u16_le(&mut boot, 22, fat_sz as u16);
    write_u16_le(&mut boot, 24, 63); // sectors per track (cosmetic)
    write_u16_le(&mut boot, 26, 255); // heads (cosmetic)
    boot[36] = 0x80; // drive number
    boot[38] = 0x29; // extended boot signature
    write_u32_le(&mut boot, 39, 0x4241_5345); // volume serial
    boot[43..54].copy_from_slice(label);
    boot[54..62].copy_from_slice(b"FAT16   ");
    boot[510] = 0x55;
    boot[511] = 0xAA;
    dev.write_sector(0, &boot)?;

    // Initialize reserved FAT entries 0 and 1 in both FATs.
    let mut fat0 = [0u8; SECTOR_SIZE];
    write_u16_le(&mut fat0, 0, 0xFFF8);
    write_u16_le(&mut fat0, 2, 0xFFFF);
    for f in 0..NUM_FATS {
        dev.write_sector((RSVD + f * fat_sz) as u64, &fat0)?;
    }
    dev.flush()?;
    Ok(())
}

fn format_fat32(
    dev: &mut dyn BlockDevice,
    tot_sec: u32,
    label: &[u8; 11],
) -> Result<(), FatError> {
    const RSVD: u32 = 32;
    const NUM_FATS: u32 = 2;
    const ROOT_CLUS: u32 = 2;
    const FS_INFO_SEC: u32 = 1;
    const BK_BOOT_SEC: u32 = 6;

    if tot_sec <= RSVD + FAT32_MIN_CLUSTERS {
        return Err(FatError::NoSpace);
    }
    let avail = tot_sec - RSVD;

    let mut chosen = None;
    for spc in [1u32, 2, 4, 8, 16, 32, 64] {
        let mut fat_sz = 1u32;
        for _ in 0..4 {
            let Some(data_secs) = avail.checked_sub(NUM_FATS * fat_sz) else {
                fat_sz = u32::MAX;
                break;
            };
            let clusters = data_secs / spc;
            let need = ((clusters + 2) * 4).div_ceil(SECTOR_SIZE as u32);
            if need == fat_sz {
                break;
            }
            fat_sz = need;
        }
        if fat_sz == u32::MAX {
            continue;
        }
        let Some(data_secs) = avail.checked_sub(NUM_FATS * fat_sz) else {
            continue;
        };
        let clusters = data_secs / spc;
        if clusters >= FAT32_MIN_CLUSTERS {
            chosen = Some((spc, fat_sz, clusters));
            break;
        }
    }
    let (sec_per_clus, fat_sz, clusters) = chosen.ok_or(FatError::InvalidInput)?;

    // Zero reserved area, FAT tables, and root directory cluster 2.
    let zeros = [0u8; SECTOR_SIZE];
    let first_data = RSVD + NUM_FATS * fat_sz;
    for lba in 0..(first_data + sec_per_clus) as u64 {
        dev.write_sector(lba, &zeros)?;
    }

    // Build FAT32 boot sector / BPB.
    let mut boot = [0u8; SECTOR_SIZE];
    boot[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    boot[3..11].copy_from_slice(b"BASEKERN");
    write_u16_le(&mut boot, 11, SECTOR_SIZE as u16);
    boot[13] = sec_per_clus as u8;
    write_u16_le(&mut boot, 14, RSVD as u16);
    boot[16] = NUM_FATS as u8;
    boot[21] = 0xF8;
    write_u16_le(&mut boot, 24, 63);
    write_u16_le(&mut boot, 26, 255);
    write_u32_le(&mut boot, 32, tot_sec);
    write_u32_le(&mut boot, 36, fat_sz);
    write_u32_le(&mut boot, 44, ROOT_CLUS);
    write_u16_le(&mut boot, 48, FS_INFO_SEC as u16);
    write_u16_le(&mut boot, 50, BK_BOOT_SEC as u16);
    boot[64] = 0x80;
    boot[66] = 0x29;
    write_u32_le(&mut boot, 67, 0x4241_5332);
    boot[71..82].copy_from_slice(label);
    boot[82..90].copy_from_slice(b"FAT32   ");
    boot[510] = 0x55;
    boot[511] = 0xAA;
    dev.write_sector(0, &boot)?;
    dev.write_sector(BK_BOOT_SEC as u64, &boot)?;

    // Build FSInfo sector.
    let mut fsinfo = [0u8; SECTOR_SIZE];
    write_u32_le(&mut fsinfo, 0, 0x4161_5252);
    write_u32_le(&mut fsinfo, 484, 0x6141_7272);
    write_u32_le(&mut fsinfo, 488, clusters - 1);
    write_u32_le(&mut fsinfo, 492, 3);
    write_u32_le(&mut fsinfo, 508, 0xAA55_0000);
    dev.write_sector(FS_INFO_SEC as u64, &fsinfo)?;
    dev.write_sector((BK_BOOT_SEC + FS_INFO_SEC) as u64, &fsinfo)?;

    // Initialize reserved FAT entries 0, 1 and root directory EOC at cluster 2.
    let mut fat0 = [0u8; SECTOR_SIZE];
    write_u32_le(&mut fat0, 0, 0x0FFF_FFF8);
    write_u32_le(&mut fat0, 4, FAT32_EOC_WRITE);
    write_u32_le(&mut fat0, 8, FAT32_EOC_WRITE);
    for f in 0..NUM_FATS {
        dev.write_sector((RSVD + f * fat_sz) as u64, &fat0)?;
    }
    dev.flush()?;
    Ok(())
}

// --- Little-endian helpers ---------------------------------------------------

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn write_u16_le(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}

#[inline]
fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}
