#![no_std]
#![allow(dead_code)]

include!("../apps/sdk.rs");

use fs::{Dir, File, OpenOptions};
use io::{ErrorKind, Read, Seek, SeekFrom, Write};

const CAP_FAT_RO: u32 = 3;
const CAP_STATIC_RW: u32 = 4;

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    // 1. Create subdirectory and write/read a small file on the FAT root (CAP_ROOT_DIR).
    if fs::create_dir("notes").is_err() {
        return 1;
    }
    if fs::create_dir("notes").err().map(|e| e.kind()) != Some(ErrorKind::AlreadyExists) {
        return 2;
    }
    if fs::write("notes/hi.txt", b"hello fat\n").is_err() {
        return 3;
    }
    match fs::read_to_string("notes/hi.txt") {
        Ok(s) if s == "hello fat\n" => {}
        _ => return 4,
    }
    // 8.3 lookup is case-insensitive.
    match fs::read_to_string("NOTES/HI.TXT") {
        Ok(s) if s == "hello fat\n" => {}
        _ => return 5,
    }

    // 2. Multi-chunk write and read exceeding MAX_IO_LEN (5000 bytes, many clusters).
    const BIG_LEN: usize = 5000;
    let mut big_in = Vec::with_capacity(BIG_LEN);
    for i in 0..BIG_LEN {
        big_in.push(((i * 37 + 13) & 0xff) as u8);
    }
    if fs::write("notes/big.bin", &big_in).is_err() {
        return 6;
    }
    let Ok(big_out) = fs::read("notes/big.bin") else {
        return 7;
    };
    if big_out != big_in {
        return 8;
    }

    // 3. OpenOptions: create_new, read+write, Seek, write_at, set_len (truncate).
    if OpenOptions::new()
        .write(true)
        .create_new(true)
        .open("notes/hi.txt")
        .err()
        .map(|e| e.kind())
        != Some(ErrorKind::AlreadyExists)
    {
        return 9;
    }
    {
        let Ok(mut f) = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open("notes/edit.dat")
        else {
            return 10;
        };
        if f.write_all(b"abcdef0123456789").is_err() {
            return 11;
        }
        if f.seek(SeekFrom::Start(6)) != Ok(6) {
            return 12;
        }
        if f.write_all(b"XYZ").is_err() {
            return 13;
        }
        if f.set_len(11).is_err() {
            return 14;
        }
        if f.rewind().is_err() {
            return 15;
        }
        let mut s = String::new();
        if f.read_to_string(&mut s).is_err() || s != "abcdefXYZ34" {
            return 16;
        }
    }

    // 4. Invalid 8.3 names are rejected cleanly with InvalidInput.
    if fs::write("toolongname.txt", b"x").err().map(|e| e.kind()) != Some(ErrorKind::InvalidInput)
    {
        return 17;
    }
    if fs::write("app.wasm", b"x").err().map(|e| e.kind()) != Some(ErrorKind::InvalidInput) {
        return 18;
    }

    // 5. Directory listing sees created files and non-empty rmdir fails.
    let Ok(entries) = fs::read_dir("notes") else {
        return 19;
    };
    let mut count = 0usize;
    for entry in entries {
        if entry.is_err() {
            return 20;
        }
        count += 1;
    }
    if count != 3 {
        return 21;
    }
    if fs::remove("notes").err().map(|e| e.kind()) != Some(ErrorKind::DirectoryNotEmpty) {
        return 22;
    }

    // 6. Execute a `.wasm` binary stored under an 8.3 name (`hello.was`) on FAT.
    {
        let Ok(exe) = File::open_exec("hello.was") else {
            return 23;
        };
        let specs = [CapSpec {
            child_slot: CAP_CONSOLE_OUT,
            parent_handle: CAP_CONSOLE_OUT,
            rights_mask: RIGHT_WRITE,
        }];
        // SAFETY: `exe` holds RIGHT_EXEC and `specs` lives in linear memory.
        let child = unsafe { spawn(exe.as_raw_handle(), specs.as_ptr(), specs.len()) };
        if child <= 0 {
            return 24;
        }
        // SAFETY: `child` is a valid process handle from `spawn`.
        if unsafe { wait(child as u32) } != 0 {
            return 25;
        }
    }

    // 7. Capability attenuation: slot 3 points at the same FAT volume with READ only.
    {
        let ro_fat = Dir::borrow_raw_handle(CAP_FAT_RO);
        if ro_fat.read_to_string("notes/hi.txt").as_deref() != Ok("hello fat\n") {
            return 26;
        }
        if ro_fat.write("nope.txt", b"x").err().map(|e| e.kind())
            != Some(ErrorKind::PermissionDenied)
        {
            return 27;
        }
        if ro_fat.create_dir("sub").err().map(|e| e.kind()) != Some(ErrorKind::PermissionDenied) {
            return 28;
        }
        if ro_fat.remove("notes/hi.txt").err().map(|e| e.kind())
            != Some(ErrorKind::PermissionDenied)
        {
            return 29;
        }
    }

    // 8. Static read-only directory granted WRITE cap still refuses mutations with EROFS.
    {
        let static_dir = Dir::borrow_raw_handle(CAP_STATIC_RW);
        if static_dir.write("new.txt", b"x").err().map(|e| e.kind())
            != Some(ErrorKind::ReadOnlyFilesystem)
        {
            return 30;
        }
        if static_dir.create_dir("sub").err().map(|e| e.kind())
            != Some(ErrorKind::ReadOnlyFilesystem)
        {
            return 31;
        }
    }

    // 9. Remove all created files and directory, leaving only `hello.was`.
    if fs::remove("notes/hi.txt").is_err()
        || fs::remove("notes/big.bin").is_err()
        || fs::remove("notes/edit.dat").is_err()
        || fs::remove("notes").is_err()
    {
        return 32;
    }
    if fs::exists("notes") != Ok(false) {
        return 33;
    }

    print("fat_test.wasm: all checks ok\n");
    0
}
