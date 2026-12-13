//! Virtual file system layer, built-in read-only image, and FAT adapter.
//!
//! Processes never access storage directly: the kernel grants explicit
//! `Resource::File` (`Arc<dyn FileNode>`) and `Resource::Directory`
//! (`Arc<dyn DirNode>`) capabilities. Both the compile-time static tree
//! (`ROOT_DIRECTORY`) and read-write FAT16/FAT32 volumes (`fs::fat`) sit
//! behind these traits.
//!
//! The default root returned by `fs::root()` exposes the shipped read-only
//! files (`sh.wasm`, `hello.wasm`, `readme.txt`) alongside a writable FAT16
//! RAM disk mounted at `/disk`.

pub mod block;
pub mod fat;

use crate::sync::SpinLock;
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use block::RamDisk;
use fat::{FatFs, FatType, format_fat};

/// Errors returned by VFS operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    AlreadyExists,
    IsADirectory,
    NotEmpty,
    InvalidName,
    InvalidInput,
    ReadOnly,
    NoSpace,
    Io,
}

/// Type of a VFS node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    File,
    Directory,
}

/// Metadata for one entry returned by `DirNode::readdir`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    pub kind: NodeKind,
    /// Size in bytes for a file, or number of direct entries for a directory.
    pub size: u32,
}

/// A capability-reachable VFS node opened from a directory.
#[derive(Clone)]
pub enum Node {
    File(Arc<dyn FileNode>),
    Directory(Arc<dyn DirNode>),
}

/// Common interface implemented by every readable/writable file in the kernel.
pub trait FileNode: Send + Sync {
    /// Human-readable file name (used for process names and diagnostics).
    fn name(&self) -> Cow<'static, str>;

    /// Current file size in bytes.
    fn size(&self) -> Result<u32, FsError>;

    /// Whether this file supports write/truncate operations.
    fn writable(&self) -> bool {
        false
    }

    /// Reads up to `dst.len()` bytes starting at `offset`. Returns bytes read
    /// (`0` at or past EOF).
    fn read_at(&self, offset: usize, dst: &mut [u8]) -> Result<usize, FsError>;

    /// Writes `src` starting at `offset`, extending the file if needed.
    fn write_at(&self, _offset: usize, _src: &[u8]) -> Result<usize, FsError> {
        Err(FsError::ReadOnly)
    }

    /// Resizes the file to `new_size` bytes.
    fn truncate(&self, _new_size: u32) -> Result<(), FsError> {
        Err(FsError::ReadOnly)
    }

    /// Reads the entire file into memory (capped at `max_bytes`). Static files
    /// borrow directly without copying.
    fn read_all(&self, max_bytes: usize) -> Result<Cow<'static, [u8]>, FsError> {
        let len = self.size()? as usize;
        if len > max_bytes {
            return Err(FsError::InvalidInput);
        }
        let mut buf = vec![0u8; len];
        let mut off = 0;
        while off < len {
            let n = self.read_at(off, &mut buf[off..])?;
            if n == 0 {
                buf.truncate(off);
                break;
            }
            off += n;
        }
        Ok(Cow::Owned(buf))
    }
}

/// Common interface implemented by every directory in the kernel.
pub trait DirNode: Send + Sync {
    /// Whether this directory supports mutating operations (`create_file`,
    /// `create_dir`, `remove`).
    fn writable(&self) -> bool {
        false
    }

    /// Number of direct visible entries in this directory.
    fn entry_count(&self) -> Result<u32, FsError>;

    /// Returns the `index`-th direct entry, or `Ok(None)` past the end.
    fn readdir(&self, index: usize) -> Result<Option<DirEntryInfo>, FsError>;

    /// Looks up a single direct child by name (never a path).
    fn open(&self, name: &str) -> Result<Node, FsError>;

    /// Creates a new empty regular file named `name` and returns it.
    fn create_file(&self, _name: &str) -> Result<Arc<dyn FileNode>, FsError> {
        Err(FsError::ReadOnly)
    }

    /// Creates a new empty subdirectory named `name`.
    fn create_dir(&self, _name: &str) -> Result<(), FsError> {
        Err(FsError::ReadOnly)
    }

    /// Removes a file or empty subdirectory named `name`.
    fn remove(&self, _name: &str) -> Result<(), FsError> {
        Err(FsError::ReadOnly)
    }
}

// --- Compile-time static in-memory file system -------------------------------

/// One entry in a static directory: either a file or another directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    File(FileEntry),
    // SYS_READDIR and SYS_OPEN handle directories, and the tests build trees
    // with some, but the static shipped tree mounts `/disk` dynamically.
    #[cfg_attr(
        not(feature = "selftest"),
        expect(dead_code, reason = "the static shipped tree has no static subdirectories")
    )]
    Directory(DirectoryEntry),
}

impl Entry {
    pub const fn name(&self) -> &'static str {
        match self {
            Entry::File(f) => f.name,
            Entry::Directory(d) => d.name,
        }
    }
}

/// One read-only file in the static in-memory file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub name: &'static str,
    pub data: &'static [u8],
}

/// One directory in the static in-memory file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub name: &'static str,
    pub entries: &'static [Entry],
}

impl DirectoryEntry {
    /// Looks up a direct child of this directory by exact name.
    pub fn find(&'static self, name: &str) -> Option<&'static Entry> {
        self.entries.iter().find(|e| e.name() == name)
    }
}

/// VFS adapter for a static compile-time `FileEntry`.
struct StaticFile(&'static FileEntry);

impl FileNode for StaticFile {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(self.0.name)
    }

    fn size(&self) -> Result<u32, FsError> {
        Ok(u32::try_from(self.0.data.len()).unwrap_or(u32::MAX))
    }

    fn read_at(&self, offset: usize, dst: &mut [u8]) -> Result<usize, FsError> {
        let slice = self.0.data.get(offset..).unwrap_or(&[]);
        let n = slice.len().min(dst.len());
        dst[..n].copy_from_slice(&slice[..n]);
        Ok(n)
    }

    fn read_all(&self, max_bytes: usize) -> Result<Cow<'static, [u8]>, FsError> {
        if self.0.data.len() > max_bytes {
            return Err(FsError::InvalidInput);
        }
        Ok(Cow::Borrowed(self.0.data))
    }
}

/// VFS adapter for a static compile-time `DirectoryEntry`.
struct StaticDir(&'static DirectoryEntry);

impl DirNode for StaticDir {
    fn entry_count(&self) -> Result<u32, FsError> {
        Ok(u32::try_from(self.0.entries.len()).unwrap_or(u32::MAX))
    }

    fn readdir(&self, index: usize) -> Result<Option<DirEntryInfo>, FsError> {
        let Some(entry) = self.0.entries.get(index) else {
            return Ok(None);
        };
        let (kind, size) = match entry {
            Entry::File(f) => (NodeKind::File, u32::try_from(f.data.len()).unwrap_or(u32::MAX)),
            Entry::Directory(d) => (
                NodeKind::Directory,
                u32::try_from(d.entries.len()).unwrap_or(u32::MAX),
            ),
        };
        Ok(Some(DirEntryInfo {
            name: String::from(entry.name()),
            kind,
            size,
        }))
    }

    fn open(&self, name: &str) -> Result<Node, FsError> {
        let Some(entry) = self.0.find(name) else {
            return Err(FsError::NotFound);
        };
        Ok(match entry {
            Entry::File(f) => Node::File(Arc::new(StaticFile(f))),
            Entry::Directory(d) => Node::Directory(Arc::new(StaticDir(d))),
        })
    }
}

/// Wraps a static `FileEntry` as a VFS `FileNode`.
#[cfg(feature = "selftest")]
pub fn static_file(entry: &'static FileEntry) -> Arc<dyn FileNode> {
    Arc::new(StaticFile(entry))
}

/// Wraps a static `DirectoryEntry` as a VFS `DirNode`.
#[cfg(feature = "selftest")]
pub fn static_dir(entry: &'static DirectoryEntry) -> Arc<dyn DirNode> {
    Arc::new(StaticDir(entry))
}

// --- Composite mount directory (static root + mounted volumes) ---------------

/// A read-only directory combining a static `DirectoryEntry` with dynamically
/// mounted subdirectories (such as `/disk` backed by `FatFs`).
struct MountDir {
    base: &'static DirectoryEntry,
    mounts: Vec<(&'static str, Arc<dyn DirNode>)>,
}

impl DirNode for MountDir {
    fn entry_count(&self) -> Result<u32, FsError> {
        Ok(u32::try_from(self.base.entries.len() + self.mounts.len()).unwrap_or(u32::MAX))
    }

    fn readdir(&self, index: usize) -> Result<Option<DirEntryInfo>, FsError> {
        if let Some(entry) = self.base.entries.get(index) {
            let (kind, size) = match entry {
                Entry::File(f) => (
                    NodeKind::File,
                    u32::try_from(f.data.len()).unwrap_or(u32::MAX),
                ),
                Entry::Directory(d) => (
                    NodeKind::Directory,
                    u32::try_from(d.entries.len()).unwrap_or(u32::MAX),
                ),
            };
            return Ok(Some(DirEntryInfo {
                name: String::from(entry.name()),
                kind,
                size,
            }));
        }
        let mount_idx = index - self.base.entries.len();
        let Some((name, dir)) = self.mounts.get(mount_idx) else {
            return Ok(None);
        };
        let size = dir.entry_count().unwrap_or(0);
        Ok(Some(DirEntryInfo {
            name: String::from(*name),
            kind: NodeKind::Directory,
            size,
        }))
    }

    fn open(&self, name: &str) -> Result<Node, FsError> {
        if let Some((_, dir)) = self.mounts.iter().find(|(n, _)| *n == name) {
            return Ok(Node::Directory(Arc::clone(dir)));
        }
        let Some(entry) = self.base.find(name) else {
            return Err(FsError::NotFound);
        };
        Ok(match entry {
            Entry::File(f) => Node::File(Arc::new(StaticFile(f))),
            Entry::Directory(d) => Node::Directory(Arc::new(StaticDir(d))),
        })
    }
}

/// What ships. Test apps and test data live in `selftest::fixtures`, which a
/// shipping build does not contain, so EL0 never sees them here.
static FILES: &[Entry] = &[
    Entry::File(FileEntry {
        name: "sh.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/sh.wasm")),
    }),
    Entry::File(FileEntry {
        name: "hello.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/hello.wasm")),
    }),
    Entry::File(FileEntry {
        name: "readme.txt",
        data: b"basekernel: capability-isolated WASM userland\n",
    }),
];

/// The static root directory (shipped read-only files).
pub static ROOT_DIRECTORY: DirectoryEntry = DirectoryEntry {
    name: "/",
    entries: FILES,
};

/// Logical sector count for the built-in `/disk` FAT16 RAM disk (8192 × 512 B
/// = 4 MiB logical capacity; sparse backing uses only a few KiB until written).
const RAMDISK_SECTORS: u64 = 8192;

static VFS_ROOT: SpinLock<Option<Arc<dyn DirNode>>> = SpinLock::new(None);

/// Returns the system's root directory: the shipped static files plus a
/// writable FAT16 RAM disk mounted at `/disk`. Lazily formatted on first use so
/// early memory tests see an untouched boot heap.
pub fn root() -> Arc<dyn DirNode> {
    let mut guard = VFS_ROOT.lock();
    if let Some(root) = guard.as_ref() {
        return Arc::clone(root);
    }

    let mut disk = RamDisk::new(RAMDISK_SECTORS);
    format_fat(&mut disk, FatType::Fat16, b"BASEKERNEL ")
        .expect("formatting boot FAT16 RAM disk failed");
    let fat = FatFs::mount(Box::new(disk)).expect("mounting boot FAT16 RAM disk failed");

    let mount_root: Arc<dyn DirNode> = Arc::new(MountDir {
        base: &ROOT_DIRECTORY,
        mounts: vec![("disk", fat.root_dir())],
    });
    *guard = Some(Arc::clone(&mount_root));
    mount_root
}

/// Looks up a file directly in the static root directory by exact name.
/// Returns `None` if nothing has that name or if it names a directory.
pub fn find(name: &str) -> Option<&'static FileEntry> {
    match ROOT_DIRECTORY.find(name)? {
        Entry::File(f) => Some(f),
        Entry::Directory(_) => None,
    }
}
