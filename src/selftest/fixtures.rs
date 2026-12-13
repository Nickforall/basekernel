//! Files that only the boot-time tests use: the test apps built from
//! `user/tests/` and a few data files. They form their own directory, apart
//! from `fs::ROOT_DIRECTORY`, so even in the test kernel a process granted the
//! root directory (the shell under `test=shell`) sees only what ships.

use crate::fs::{DirectoryEntry, Entry, FileEntry};

/// A test app compiled by build.rs into `$OUT_DIR/tests/`.
macro_rules! test_app {
    ($name:literal) => {
        Entry::File(FileEntry {
            name: concat!($name, ".wasm"),
            data: include_bytes!(concat!(env!("OUT_DIR"), "/tests/", $name, ".wasm")),
        })
    };
}

static FILES: &[Entry] = &[
    test_app!("compute"),
    test_app!("reader"),
    test_app!("spawner"),
    test_app!("child"),
    test_app!("oob"),
    test_app!("delegator"),
    test_app!("hog"),
    test_app!("storm"),
    test_app!("fs_test"),
    test_app!("fat_test"),
    Entry::File(FileEntry {
        name: "bad.wasm",
        // Deliberately truncated/corrupt WASM binary to verify EL0 rejects
        // malformed modules cleanly without touching EL1.
        data: b"\0asm\x01\x00\x00\x00\x01\xff\xff\xff",
    }),
    Entry::File(FileEntry {
        name: "secret.txt",
        // Granted to spawner.wasm, which must withhold it from its child.
        data: b"TOP-SECRET-TOKEN\n",
    }),
];

static FIXTURES: DirectoryEntry = DirectoryEntry {
    name: "/",
    entries: FILES,
};

/// The fixture called `name`. Panics if there is none, so a typo in a test
/// fails loudly.
pub fn file(name: &str) -> &'static FileEntry {
    match FIXTURES.find(name) {
        Some(Entry::File(f)) => f,
        _ => panic!("no test fixture called {name}"),
    }
}
