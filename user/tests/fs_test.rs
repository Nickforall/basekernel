#![no_std]
#![allow(dead_code)]

include!("../apps/sdk.rs");

use fs::{Dir, File, OpenOptions};
use io::{ErrorKind, Read, Seek, SeekFrom};

const CAP_EXEC_DIR: u32 = 3;

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    // Mode 2: spawned without CAP_ROOT_DIR — verify every top-level fs call
    // fails cleanly with BadDescriptor instead of silently succeeding.
    if let Err(e) = fs::exists("/") {
        if e.kind() != ErrorKind::BadDescriptor {
            return 100;
        }
        if fs::read_dir("/").err().map(|e| e.kind()) != Some(ErrorKind::BadDescriptor) {
            return 101;
        }
        if File::open("readme.txt").err().map(|e| e.kind()) != Some(ErrorKind::BadDescriptor) {
            return 102;
        }
        if File::open("/").err().map(|e| e.kind()) != Some(ErrorKind::BadDescriptor) {
            return 103;
        }
        print("fs_test.wasm: no-root EBADF checks ok\n");
        return 0;
    }

    // 1. Directory iteration on root via `fs::read_dir`.
    let Ok(entries) = fs::read_dir("/") else {
        return 1;
    };
    let mut names = Vec::new();
    let mut saw_sub = false;
    let mut saw_readme = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return 2;
        };
        if entry.file_name() == "sub" {
            if !entry.file_type().is_dir() || entry.metadata().len() != 1 {
                return 3;
            }
            saw_sub = true;
        }
        if entry.file_name() == "readme.txt" {
            if !entry.file_type().is_file() || entry.metadata().len() != 19 {
                return 4;
            }
            saw_readme = true;
        }
        names.push(String::from(entry.file_name()));
    }
    if names.len() != 6 || !saw_sub || !saw_readme {
        return 5;
    }

    // 2. Empty directory iteration.
    let Ok(mut empty) = fs::read_dir("/empty") else {
        return 6;
    };
    if empty.next().is_some() {
        return 7;
    }

    // 3. `fs::read_to_string` across root, leading slash, dot, and nested paths.
    for path in ["readme.txt", "/readme.txt", "./readme.txt"] {
        match fs::read_to_string(path) {
            Ok(s) if s == "hello from fs_test\n" => {}
            _ => return 8,
        }
    }
    for path in ["sub/nested/note.txt", "/sub//nested/./note.txt"] {
        match fs::read_to_string(path) {
            Ok(s) if s == "deep-ok" => {}
            _ => return 9,
        }
    }

    // 4. Multi-chunk read exceeding MAX_IO_LEN (4096 bytes).
    let Ok(big) = fs::read("big.dat") else {
        return 10;
    };
    if big.len() != 5000 {
        return 11;
    }
    for (i, &b) in big.iter().enumerate() {
        if b != ((i * 31 + 7) & 0xff) as u8 {
            return 12;
        }
    }

    // 5. Invalid UTF-8 returns ErrorKind::InvalidData.
    if fs::read_to_string("binary.bin").err().map(|e| e.kind()) != Some(ErrorKind::InvalidData) {
        return 13;
    }

    // 6. `File`, `io::Read`, `io::Seek`, and `read_at`.
    {
        let Ok(mut f) = File::open("readme.txt") else {
            return 14;
        };
        let mut head = [0u8; 5];
        if f.read_exact(&mut head).is_err() || &head != b"hello" {
            return 15;
        }
        if f.stream_position() != Ok(5) {
            return 16;
        }
        if f.seek(SeekFrom::Current(6)) != Ok(11) {
            return 17;
        }
        let mut word = [0u8; 7];
        if f.read_exact(&mut word).is_err() || &word != b"fs_test" {
            return 18;
        }
        // Reading past EOF fails with UnexpectedEof.
        let mut extra = [0u8; 4];
        if f.read_exact(&mut extra).err().map(|e| e.kind()) != Some(ErrorKind::UnexpectedEof) {
            return 19;
        }
        // Positioned read does not depend on cursor.
        let mut at = [0u8; 4];
        if f.read_at(6, &mut at) != Ok(4) || &at != b"from" {
            return 20;
        }
        // Rewind and negative/unsupported seek checks.
        if f.rewind().is_err() || f.stream_position() != Ok(0) {
            return 21;
        }
        if f.seek(SeekFrom::Current(-1)).err().map(|e| e.kind()) != Some(ErrorKind::InvalidInput) {
            return 22;
        }
        if f.seek(SeekFrom::End(0)).err().map(|e| e.kind()) != Some(ErrorKind::Unsupported) {
            return 23;
        }
    }

    // 7. `fs::metadata` and `fs::exists`.
    let Ok(root_meta) = fs::metadata("/") else {
        return 24;
    };
    if !root_meta.is_dir() || root_meta.len() != 6 {
        return 25;
    }
    let Ok(note_meta) = fs::metadata("sub/nested/note.txt") else {
        return 26;
    };
    if !note_meta.is_file() || note_meta.len() != 7 {
        return 27;
    }
    if fs::metadata("readme.txt/").err().map(|e| e.kind()) != Some(ErrorKind::NotADirectory) {
        return 28;
    }
    if fs::metadata("missing").err().map(|e| e.kind()) != Some(ErrorKind::NotFound) {
        return 29;
    }
    if fs::exists("readme.txt") != Ok(true)
        || fs::exists("sub/nested/note.txt") != Ok(true)
        || fs::exists("sub/") != Ok(true)
        || fs::exists("readme.txt/") != Ok(false)
        || fs::exists("missing") != Ok(false)
        || fs::exists("..") != Ok(false)
        || fs::exists("/") != Ok(true)
    {
        return 30;
    }

    // 8. Error handling for invalid paths, types, and rights.
    if File::open("missing").err().map(|e| e.kind()) != Some(ErrorKind::NotFound) {
        return 31;
    }
    if File::open("..").err().map(|e| e.kind()) != Some(ErrorKind::NotFound) {
        return 32;
    }
    if File::open("").err().map(|e| e.kind()) != Some(ErrorKind::NotFound) {
        return 33;
    }
    if File::open("/").err().map(|e| e.kind()) != Some(ErrorKind::IsADirectory) {
        return 34;
    }
    if File::open("sub").err().map(|e| e.kind()) != Some(ErrorKind::IsADirectory) {
        return 35;
    }
    if File::open("readme.txt/").err().map(|e| e.kind()) != Some(ErrorKind::NotADirectory) {
        return 36;
    }
    if Dir::open("readme.txt").err().map(|e| e.kind()) != Some(ErrorKind::NotADirectory) {
        return 37;
    }
    if fs::read_dir("readme.txt").err().map(|e| e.kind()) != Some(ErrorKind::NotADirectory) {
        return 38;
    }
    if File::options()
        .write(true)
        .open("readme.txt")
        .err()
        .map(|e| e.kind())
        != Some(ErrorKind::PermissionDenied)
    {
        return 39;
    }
    if OpenOptions::new()
        .open("readme.txt")
        .err()
        .map(|e| e.kind())
        != Some(ErrorKind::InvalidInput)
    {
        return 40;
    }
    if Dir::open_with_rights("/", RIGHT_WRITE)
        .err()
        .map(|e| e.kind())
        != Some(ErrorKind::PermissionDenied)
    {
        return 41;
    }

    // 9. RAII handle reclamation: open and drop 32 files/dirs (> MAX_CAPS = 16).
    for _ in 0..32 {
        let Ok(f) = File::open("sub/nested/note.txt") else {
            return 42;
        };
        drop(f);
        let Ok(d) = Dir::open("sub/nested") else {
            return 43;
        };
        drop(d);
    }

    // 10. Capability-scoped `Dir`: subtree access and confinement.
    {
        let Ok(sub) = Dir::open("sub") else {
            return 44;
        };
        if sub.read_to_string("nested/note.txt").as_deref() != Ok("deep-ok") {
            return 45;
        }
        if sub.exists("..") != Ok(false) || sub.exists("readme.txt") != Ok(false) {
            return 46;
        }
        let Ok(mut it) = sub.entries() else {
            return 47;
        };
        match it.next() {
            Some(Ok(e)) if e.file_name() == "nested" && e.file_type().is_dir() => {}
            _ => return 48,
        }
        if it.next().is_some() {
            return 49;
        }
    }

    // 11. Exec-only directory capability on slot 3: cannot list or read, CAN
    //     open an executable and spawn it, and still distinguishes directories.
    {
        let exec_dir = Dir::borrow_raw_handle(CAP_EXEC_DIR);
        if exec_dir.entries().err().map(|e| e.kind()) != Some(ErrorKind::PermissionDenied) {
            return 50;
        }
        if exec_dir.open_file("readme.txt").err().map(|e| e.kind())
            != Some(ErrorKind::PermissionDenied)
        {
            return 51;
        }
        if exec_dir.exists("hello.wasm") != Ok(true) {
            return 52;
        }
        if exec_dir.open_exec("sub").err().map(|e| e.kind()) != Some(ErrorKind::IsADirectory) {
            return 53;
        }
        let Ok(exe) = exec_dir.open_exec("hello.wasm") else {
            return 54;
        };
        let specs = [CapSpec {
            child_slot: CAP_CONSOLE_OUT,
            parent_handle: CAP_CONSOLE_OUT,
            rights_mask: RIGHT_WRITE,
        }];
        // SAFETY: `exe` holds an open `RIGHT_EXEC` handle and `specs` is in linear memory.
        let child = unsafe { spawn(exe.as_raw_handle(), specs.as_ptr(), specs.len()) };
        if child <= 0 {
            return 55;
        }
        // SAFETY: `child` is a valid process handle returned by `spawn`.
        if unsafe { wait(child as u32) } != 0 {
            return 56;
        }
    }

    print("fs_test.wasm: all checks ok\n");
    0
}
