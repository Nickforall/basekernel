//! Read-only in-memory file system built into the kernel image.
//!
//! A tree of entries rooted at `ROOT_DIRECTORY`, built at compile time with no
//! heap. It holds the shipped `.wasm` applications (built from `user/apps/` by
//! `build.rs`) and a readme. Processes never access this tree directly: the
//! kernel grants explicit `Resource::File` and `Resource::Directory`
//! capabilities.

/// One entry in a directory: either a file or another directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    File(FileEntry),
    // SYS_READDIR and SYS_OPEN handle directories, and the tests build trees
    // with some, but nothing that ships has one yet.
    #[cfg_attr(
        not(feature = "selftest"),
        expect(dead_code, reason = "the shipped tree has no subdirectories yet")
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

/// One read-only file in the in-memory file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub name: &'static str,
    pub data: &'static [u8],
}

/// One directory in the in-memory file system.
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

/// The root of the file system tree.
pub static ROOT_DIRECTORY: DirectoryEntry = DirectoryEntry {
    name: "/",
    entries: FILES,
};

/// Looks up a file directly in the root directory by exact name. Returns
/// `None` if nothing has that name or if it names a directory.
pub fn find(name: &str) -> Option<&'static FileEntry> {
    match ROOT_DIRECTORY.find(name)? {
        Entry::File(f) => Some(f),
        Entry::Directory(_) => None,
    }
}
