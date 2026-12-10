//! Read-only in-memory file system built into the kernel image.
//!
//! A tree of entries rooted at `ROOT_DIRECTORY`, built at compile time with no
//! heap. It holds the compiled `.wasm` userland applications (built from
//! `user/apps/` by `build.rs`) alongside plain data files used for testing
//! capability-scoped file access. Processes never access this tree directly:
//! the kernel grants explicit `Resource::File` capabilities.

/// One entry in a directory: either a file or another directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    File(FileEntry),
    #[expect(dead_code, reason = "no subdirectories in the tree yet")]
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

static FILES: &[Entry] = &[
    Entry::File(FileEntry {
        name: "hello.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/hello.wasm")),
    }),
    Entry::File(FileEntry {
        name: "compute.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/compute.wasm")),
    }),
    Entry::File(FileEntry {
        name: "reader.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/reader.wasm")),
    }),
    Entry::File(FileEntry {
        name: "spawner.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/spawner.wasm")),
    }),
    Entry::File(FileEntry {
        name: "child.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/child.wasm")),
    }),
    Entry::File(FileEntry {
        name: "oob.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/oob.wasm")),
    }),
    Entry::File(FileEntry {
        name: "sh.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/sh.wasm")),
    }),
    Entry::File(FileEntry {
        name: "delegator.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/delegator.wasm")),
    }),
    Entry::File(FileEntry {
        name: "hog.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/hog.wasm")),
    }),
    Entry::File(FileEntry {
        name: "storm.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/storm.wasm")),
    }),
    Entry::File(FileEntry {
        name: "bad.wasm",
        // Deliberately truncated/corrupt WASM binary to verify EL0 rejects
        // malformed modules cleanly without touching EL1.
        data: b"\0asm\x01\x00\x00\x00\x01\xff\xff\xff",
    }),
    Entry::File(FileEntry {
        name: "readme.txt",
        data: b"basekernel: capability-isolated WASM userland\n",
    }),
    Entry::File(FileEntry {
        name: "secret.txt",
        data: b"TOP-SECRET-TOKEN\n",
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
