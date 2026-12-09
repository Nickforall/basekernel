//! Read-only in-memory file system built into the kernel image.
//!
//! Holds the compiled `.wasm` userland applications (built from `user/apps/`
//! by `build.rs`) alongside plain data files used for testing capability-scoped
//! file access. Processes never access this table directly: the kernel grants
//! explicit `Resource::File` capabilities.

/// One read-only file in the in-memory file system.
#[derive(Clone, Copy)]
pub struct FileEntry {
    pub name: &'static str,
    pub data: &'static [u8],
}

static FILES: &[FileEntry] = &[
    FileEntry {
        name: "hello.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/hello.wasm")),
    },
    FileEntry {
        name: "compute.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/compute.wasm")),
    },
    FileEntry {
        name: "reader.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/reader.wasm")),
    },
    FileEntry {
        name: "spawner.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/spawner.wasm")),
    },
    FileEntry {
        name: "child.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/child.wasm")),
    },
    FileEntry {
        name: "oob.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/oob.wasm")),
    },
    FileEntry {
        name: "sh.wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/apps/sh.wasm")),
    },
    FileEntry {
        name: "bad.wasm",
        // Deliberately truncated/corrupt WASM binary to verify EL0 rejects
        // malformed modules cleanly without touching EL1.
        data: b"\0asm\x01\x00\x00\x00\x01\xff\xff\xff",
    },
    FileEntry {
        name: "readme.txt",
        data: b"basekernel: capability-isolated WASM userland\n",
    },
    FileEntry {
        name: "secret.txt",
        data: b"TOP-SECRET-TOKEN\n",
    },
];

/// Looks up a file by exact name.
pub fn find(name: &str) -> Option<&'static FileEntry> {
    FILES.iter().find(|f| f.name == name)
}

/// All files in the in-memory file system.
#[allow(dead_code)]
pub fn entries() -> &'static [FileEntry] {
    FILES
}
