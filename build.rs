// Kernel build script:
// 1. Passes the kernel linker script (`linker.ld`) with an absolute path.
// 2. Compiles the standalone EL0 WASM interpreter (`user/wasmrt/`) for
//    `aarch64-unknown-none-softfloat` and extracts its page-aligned `.text`,
//    `.rodata` and `.data`+`.bss` PT_LOAD segments into `$OUT_DIR` so the
//    kernel needs zero ELF parsing at runtime.
// 3. Compiles each Rust userland app in `user/apps/` to `wasm32-unknown-unknown`
//    (`.wasm`) into `$OUT_DIR/apps/`. With the `selftest` feature, also the
//    test apps in `user/tests/`, into `$OUT_DIR/tests/`. Without it they are
//    not built at all, so the shipping kernel cannot include one.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Apps that ship in the root directory of the built-in file system
/// (`src/fs/mod.rs`), from `user/apps/`.
const APPS: &[&str] = &["sh", "hello"];

/// Apps that only the boot-time tests run (`src/selftest/fixtures.rs`), from
/// `user/tests/`. Built only with the `selftest` feature.
const TEST_APPS: &[&str] = &[
    "compute",
    "reader",
    "spawner",
    "child",
    "oob",
    "delegator",
    "hog",
    "storm",
    "fs_test",
    "fat_test",
];

fn main() {
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());

    println!("cargo:rustc-link-arg-bins=-T{}/linker.ld", dir.display());
    println!("cargo:rerun-if-changed=linker.ld");

    build_wasmrt(&rustc, &dir, &out_dir);
    // Every app includes the SDK.
    println!(
        "cargo:rerun-if-changed={}",
        dir.join("user/apps/sdk.rs").display()
    );
    build_wasm_apps(&rustc, &dir.join("user/apps"), &out_dir.join("apps"), APPS);
    // Cargo sets CARGO_FEATURE_<NAME> for each feature that is on, and runs
    // this script again, into its own OUT_DIR, when the set changes.
    if env::var_os("CARGO_FEATURE_SELFTEST").is_some() {
        build_wasm_apps(
            &rustc,
            &dir.join("user/tests"),
            &out_dir.join("tests"),
            TEST_APPS,
        );
    }
}

fn build_wasmrt(rustc: &str, dir: &Path, out_dir: &Path) {
    let rt_dir = dir.join("user/wasmrt");
    for rel in [
        "linker.ld",
        "src/main.rs",
        "src/start.S",
        "src/syscall.rs",
        "src/parser.rs",
        "src/exec.rs",
    ] {
        println!("cargo:rerun-if-changed={}", rt_dir.join(rel).display());
    }

    let elf_path = out_dir.join("wasmrt.elf");
    let status = Command::new(rustc)
        .args([
            "--edition=2024",
            "--target=aarch64-unknown-none-softfloat",
            "-C",
            "opt-level=2",
            "-C",
            "panic=abort",
            "-C",
            &format!("link-arg=-T{}", rt_dir.join("linker.ld").display()),
        ])
        .arg(rt_dir.join("src/main.rs"))
        .arg("-o")
        .arg(&elf_path)
        .status()
        .expect("failed to run rustc for user/wasmrt");
    assert!(status.success(), "building user/wasmrt failed");

    let elf = fs::read(&elf_path).expect("failed to read wasmrt.elf");
    extract_wasmrt_segments(&elf, out_dir);
}

/// Minimal host-side ELF64 PT_LOAD extractor for `wasmrt.elf`. Emits raw
/// `.bin` slices for text/rodata/data plus `wasmrt_layout.rs` constants.
fn extract_wasmrt_segments(elf: &[u8], out_dir: &Path) {
    assert!(
        elf.len() >= 64 && &elf[0..4] == b"\x7fELF",
        "not an ELF file"
    );
    assert_eq!(elf[4], 2, "expected ELF64");
    assert_eq!(elf[5], 1, "expected little-endian ELF");

    let read_u16 = |off: usize| u16::from_le_bytes(elf[off..off + 2].try_into().unwrap());
    let read_u32 = |off: usize| u32::from_le_bytes(elf[off..off + 4].try_into().unwrap());
    let read_u64 = |off: usize| u64::from_le_bytes(elf[off..off + 8].try_into().unwrap());

    let entry_va = read_u64(24);
    let phoff = read_u64(32) as usize;
    let phentsize = read_u16(54) as usize;
    let phnum = read_u16(56) as usize;

    let mut text = (0u64, Vec::<u8>::new());
    let mut rodata = (0u64, Vec::<u8>::new());
    let mut data = (0u64, Vec::<u8>::new(), 0usize);

    for i in 0..phnum {
        let off = phoff + i * phentsize;
        let p_type = read_u32(off);
        if p_type != 1 {
            continue; // PT_LOAD only
        }
        let p_flags = read_u32(off + 4);
        let p_offset = read_u64(off + 8) as usize;
        let p_vaddr = read_u64(off + 16);
        let p_filesz = read_u64(off + 32) as usize;
        let p_memsz = read_u64(off + 40) as usize;
        if p_memsz == 0 {
            continue;
        }
        let bytes = elf[p_offset..p_offset + p_filesz].to_vec();
        match p_flags & 0x7 {
            0x5 => {
                // R | X -> .text
                assert!(text.1.is_empty(), "multiple R+X PT_LOAD segments in wasmrt");
                text = (p_vaddr, bytes);
            }
            0x4 => {
                // R -> .rodata
                assert!(
                    rodata.1.is_empty(),
                    "multiple R-only PT_LOAD segments in wasmrt"
                );
                rodata = (p_vaddr, bytes);
            }
            0x6 => {
                // R | W -> .data + .bss
                assert!(data.2 == 0, "multiple R+W PT_LOAD segments in wasmrt");
                data = (p_vaddr, bytes, p_memsz);
            }
            other => panic!("unexpected PT_LOAD flags {other:#x} in wasmrt"),
        }
    }

    assert!(!text.1.is_empty(), "wasmrt has no .text segment");
    fs::write(out_dir.join("wasmrt_text.bin"), &text.1).unwrap();
    fs::write(out_dir.join("wasmrt_rodata.bin"), &rodata.1).unwrap();
    fs::write(out_dir.join("wasmrt_data.bin"), &data.1).unwrap();

    let layout = format!(
        "pub const ENTRY_VA: usize = {entry_va:#x};\n\
         pub const TEXT_VA: usize = {:#x};\n\
         pub const RODATA_VA: usize = {:#x};\n\
         pub const DATA_VA: usize = {:#x};\n\
         pub const DATA_MEMSZ: usize = {:#x};\n\
         pub const TEXT_BYTES: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/wasmrt_text.bin\"));\n\
         pub const RODATA_BYTES: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/wasmrt_rodata.bin\"));\n\
         pub const DATA_BYTES: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/wasmrt_data.bin\"));\n",
        text.0, rodata.0, data.0, data.2,
    );
    fs::write(out_dir.join("wasmrt_layout.rs"), layout).unwrap();
}

/// Compiles `src_dir/NAME.rs` to `out_dir/NAME.wasm` for each name in `apps`.
fn build_wasm_apps(rustc: &str, src_dir: &Path, out_dir: &Path, apps: &[&str]) {
    fs::create_dir_all(out_dir).unwrap();

    for &name in apps {
        let src = src_dir.join(format!("{name}.rs"));
        let dst = out_dir.join(format!("{name}.wasm"));
        println!("cargo:rerun-if-changed={}", src.display());

        let status = Command::new(rustc)
            .args([
                "--edition=2024",
                "--target=wasm32-unknown-unknown",
                "--crate-type=cdylib",
                "-C",
                "opt-level=s",
                "-C",
                "target-cpu=mvp",
                "-C",
                "panic=abort",
                "-C",
                "link-arg=-zstack-size=16384",
                "-C",
                "link-arg=--strip-all",
            ])
            .arg(&src)
            .arg("-o")
            .arg(&dst)
            .status()
            .unwrap_or_else(|e| panic!("failed to run rustc for {name}.wasm: {e}"));
        assert!(status.success(), "building {name}.wasm failed");
    }
}
