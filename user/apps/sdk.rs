// Shared tiny no_std SDK included by every `.wasm` application.
// Provides basekernel host imports, console helpers, and a coalescing
// free-list `#[global_allocator]` backed by `wasm32::memory_grow` so `Vec`,
// `String`, `Box`, and `format!` work in every `.wasm` app with zero crates.

extern crate alloc;

pub use alloc::{boxed::Box, format, string::String, vec, vec::Vec};

pub const CAP_CONSOLE_OUT: u32 = 1;
/// The root directory, when the kernel grants it (the shell gets it at boot).
pub const CAP_ROOT_DIR: u32 = 2;

pub const RIGHT_READ: u32 = 1 << 0;
pub const RIGHT_WRITE: u32 = 1 << 1;
pub const RIGHT_EXEC: u32 = 1 << 2;
pub const RIGHT_WAIT: u32 = 1 << 3;

pub const EPERM: i32 = -1;
pub const ENOENT: i32 = -2;
pub const EIO: i32 = -5;
pub const EBADF: i32 = -9;
pub const ECHILD: i32 = -10;
pub const ENOMEM: i32 = -12;
pub const EFAULT: i32 = -14;
pub const EEXIST: i32 = -17;
pub const EISDIR: i32 = -21;
pub const EINVAL: i32 = -22;
pub const EMFILE: i32 = -24;
pub const ENOSPC: i32 = -28;
pub const EROFS: i32 = -30;
pub const ENOSYS: i32 = -38;
pub const ENOTEMPTY: i32 = -39;

/// Maximum bytes accepted by a single `read` or `write` syscall.
pub const MAX_IO_LEN: usize = 4096;

/// `readdir` writes this many header bytes before the name: `kind: u32`
/// (`DIRENT_FILE` or `DIRENT_DIR`), then `size: u32` (bytes for a file,
/// entries for a directory), both little-endian.
pub const DIRENT_HEADER_LEN: usize = 8;
pub const DIRENT_FILE: u32 = 0;
pub const DIRENT_DIR: u32 = 1;

#[repr(C)]
pub struct CapSpec {
    pub child_slot: u32,
    pub parent_handle: u32,
    pub rights_mask: u32,
}

#[link(wasm_import_module = "basekernel")]
unsafe extern "C" {
    pub fn write(handle: u32, ptr: *const u8, len: usize) -> i32;
    pub fn read(handle: u32, offset: u32, ptr: *mut u8, len: usize) -> i32;
    pub fn exit(code: i32) -> !;
    pub fn yield_now() -> i32;
    pub fn getpid() -> i32;
    pub fn sleep(ticks: u32) -> i32;
    pub fn uptime() -> i64;
    pub fn spawn(file_handle: u32, specs: *const CapSpec, cap_count: usize) -> i32;
    /// Consumes a Process handle with WAIT. `EPERM` for any other handle and
    /// `ECHILD` if the pid has no live process record left. Process handles
    /// are never handed to another process, so the only such record is the
    /// caller's own child.
    pub fn wait(proc_handle: u32) -> i32;
    /// Writes entry `index` of `dir` to `buf` (header, then name) and returns
    /// the record length, 0 past the last entry, or `EINVAL` if `buf` is too small.
    pub fn readdir(dir: u32, index: u32, buf: *mut u8, len: usize) -> i32;
    /// Opens entry `name` of `dir` with `rights` (a subset of the directory's)
    /// and returns the new handle. One name, not a path.
    pub fn open(dir: u32, name: *const u8, name_len: usize, rights: u32) -> i32;
    /// Frees `handle`'s slot. Process handles are refused: `wait` on them.
    pub fn close(handle: u32) -> i32;
    /// Writes `len` bytes from `ptr` to file `handle` starting at byte `offset`.
    pub fn pwrite(handle: u32, offset: u32, ptr: *const u8, len: usize) -> i32;
    /// Creates a new empty file `name` inside `dir` and returns its handle with `rights`.
    pub fn create(dir: u32, name: *const u8, name_len: usize, rights: u32) -> i32;
    /// Creates a new empty subdirectory `name` inside `dir`.
    pub fn mkdir(dir: u32, name: *const u8, name_len: usize) -> i32;
    /// Removes a file or empty subdirectory `name` inside `dir`.
    pub fn unlink(dir: u32, name: *const u8, name_len: usize) -> i32;
    /// Resizes file `handle` to `new_size` bytes.
    pub fn truncate(handle: u32, new_size: u32) -> i32;
}

pub fn print(s: &str) {
    // SAFETY: `s` is a valid slice inside WASM linear memory.
    unsafe {
        let _ = write(CAP_CONSOLE_OUT, s.as_ptr(), s.len());
    }
}

pub fn print_u64(mut n: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    if n == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while n > 0 {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
    }
    // SAFETY: `buf[i..]` is valid UTF-8 ASCII digits in linear memory.
    let s = unsafe { core::str::from_utf8_unchecked(&buf[i..]) };
    print(s);
}

// --- Rust-style `io` and capability-based `fs` APIs --------------------------

pub mod io {
    use super::{
        EBADF, EEXIST, EFAULT, EINVAL, EIO, EISDIR, EMFILE, ENOENT, ENOMEM, ENOSPC, ENOSYS,
        ENOTEMPTY, EPERM, EROFS, String, Vec,
    };
    use core::fmt;

    pub type Result<T> = core::result::Result<T, Error>;

    /// Broad categories of I/O and filesystem errors, modeled after `std::io::ErrorKind`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ErrorKind {
        NotFound,
        AlreadyExists,
        PermissionDenied,
        BadDescriptor,
        OutOfMemory,
        InvalidAddress,
        InvalidInput,
        InvalidData,
        TooManyOpenFiles,
        NotADirectory,
        IsADirectory,
        DirectoryNotEmpty,
        ReadOnlyFilesystem,
        StorageFull,
        Io,
        UnexpectedEof,
        Unsupported,
        Other,
    }

    /// Error returned by SDK I/O and filesystem operations.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Error {
        kind: ErrorKind,
        os_error: Option<i32>,
    }

    impl Error {
        pub const fn new(kind: ErrorKind) -> Self {
            Self {
                kind,
                os_error: None,
            }
        }

        pub const fn from_raw_os_error(code: i32) -> Self {
            let kind = match code {
                EPERM => ErrorKind::PermissionDenied,
                ENOENT => ErrorKind::NotFound,
                EIO => ErrorKind::Io,
                EBADF => ErrorKind::BadDescriptor,
                ENOMEM => ErrorKind::OutOfMemory,
                EFAULT => ErrorKind::InvalidAddress,
                EEXIST => ErrorKind::AlreadyExists,
                EISDIR => ErrorKind::IsADirectory,
                EINVAL => ErrorKind::InvalidInput,
                EMFILE => ErrorKind::TooManyOpenFiles,
                ENOSPC => ErrorKind::StorageFull,
                EROFS => ErrorKind::ReadOnlyFilesystem,
                ENOSYS => ErrorKind::Unsupported,
                ENOTEMPTY => ErrorKind::DirectoryNotEmpty,
                _ => ErrorKind::Other,
            };
            Self {
                kind,
                os_error: Some(code),
            }
        }

        pub const fn kind(&self) -> ErrorKind {
            self.kind
        }

        pub const fn raw_os_error(&self) -> Option<i32> {
            self.os_error
        }

        pub const fn as_str(&self) -> &'static str {
            match self.kind {
                ErrorKind::NotFound => "entity not found",
                ErrorKind::AlreadyExists => "entity already exists",
                ErrorKind::PermissionDenied => "permission denied",
                ErrorKind::BadDescriptor => "bad capability handle",
                ErrorKind::OutOfMemory => "out of memory",
                ErrorKind::InvalidAddress => "invalid address",
                ErrorKind::InvalidInput => "invalid input",
                ErrorKind::InvalidData => "invalid data",
                ErrorKind::TooManyOpenFiles => "too many open handles",
                ErrorKind::NotADirectory => "not a directory",
                ErrorKind::IsADirectory => "is a directory",
                ErrorKind::DirectoryNotEmpty => "directory not empty",
                ErrorKind::ReadOnlyFilesystem => "read-only filesystem",
                ErrorKind::StorageFull => "no space left on device",
                ErrorKind::Io => "i/o error",
                ErrorKind::UnexpectedEof => "failed to fill whole buffer",
                ErrorKind::Unsupported => "unsupported",
                ErrorKind::Other => "other error",
            }
        }
    }

    impl fmt::Display for Error {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.as_str())
        }
    }

    impl core::error::Error for Error {}

    /// Possible ways to seek within a stream, matching `std::io::SeekFrom`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SeekFrom {
        Start(u64),
        End(i64),
        Current(i64),
    }

    /// Trait for reading bytes from a source, matching `std::io::Read`.
    pub trait Read {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize>;

        fn read_to_end(&mut self, buf: &mut Vec<u8>) -> Result<usize> {
            let mut total = 0;
            loop {
                let cur_len = buf.len();
                buf.resize(cur_len + 1024, 0);
                match self.read(&mut buf[cur_len..]) {
                    Ok(0) => {
                        buf.truncate(cur_len);
                        return Ok(total);
                    }
                    Ok(n) => {
                        buf.truncate(cur_len + n);
                        total += n;
                    }
                    Err(e) => {
                        buf.truncate(cur_len);
                        return Err(e);
                    }
                }
            }
        }

        fn read_to_string(&mut self, buf: &mut String) -> Result<usize> {
            let mut bytes = Vec::new();
            let n = self.read_to_end(&mut bytes)?;
            match core::str::from_utf8(&bytes) {
                Ok(s) => {
                    buf.push_str(s);
                    Ok(n)
                }
                Err(_) => Err(Error::new(ErrorKind::InvalidData)),
            }
        }

        fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<()> {
            while !buf.is_empty() {
                match self.read(buf) {
                    Ok(0) => return Err(Error::new(ErrorKind::UnexpectedEof)),
                    Ok(n) => buf = &mut buf[n..],
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }

    /// Trait for seeking within a byte stream, matching `std::io::Seek`.
    pub trait Seek {
        fn seek(&mut self, pos: SeekFrom) -> Result<u64>;

        fn rewind(&mut self) -> Result<()> {
            self.seek(SeekFrom::Start(0))?;
            Ok(())
        }

        fn stream_position(&mut self) -> Result<u64> {
            self.seek(SeekFrom::Current(0))
        }
    }

    /// Trait for writing bytes to a sink, matching `std::io::Write`.
    pub trait Write {
        fn write(&mut self, buf: &[u8]) -> Result<usize>;

        fn flush(&mut self) -> Result<()> {
            Ok(())
        }

        fn write_all(&mut self, mut buf: &[u8]) -> Result<()> {
            while !buf.is_empty() {
                match self.write(buf) {
                    Ok(0) => return Err(Error::new(ErrorKind::Io)),
                    Ok(n) => buf = &buf[n..],
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }
}

pub mod fs {
    use super::io::{self, Error, ErrorKind, Read, Seek, SeekFrom, Write};
    use super::{
        CAP_ROOT_DIR, DIRENT_DIR, DIRENT_FILE, DIRENT_HEADER_LEN, EINVAL, ENOENT, EPERM,
        MAX_IO_LEN, RIGHT_EXEC, RIGHT_READ, RIGHT_WRITE, String, Vec, close, create as sys_create,
        mkdir as sys_mkdir, open, pwrite as sys_pwrite, read as sys_read, readdir as sys_readdir,
        truncate as sys_truncate, unlink as sys_unlink,
    };

    /// RAII wrapper for a freshly opened capability slot. Automatically calls
    /// `close` on drop unless ownership is transferred with `into_raw`.
    struct OwnedHandle(u32);

    impl OwnedHandle {
        fn into_raw(self) -> u32 {
            let h = self.0;
            core::mem::forget(self);
            h
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: `OwnedHandle` exclusively owns this capability handle.
            unsafe {
                let _ = close(self.0);
            }
        }
    }

    fn open_one(dir_handle: u32, name: &str, rights: u32) -> io::Result<OwnedHandle> {
        // SAFETY: `name` is a valid UTF-8 byte slice inside WASM linear memory.
        let ret = unsafe { open(dir_handle, name.as_ptr(), name.len(), rights) };
        if ret < 0 {
            Err(Error::from_raw_os_error(ret))
        } else {
            Ok(OwnedHandle(ret as u32))
        }
    }

    /// Walks `path` relative to `base_handle`, opening each component with
    /// `rights` and closing intermediate directory handles as it descends.
    /// Returns `Ok(None)` when `path` resolves to `base_handle` itself (e.g.
    /// `"/"` or `"."`).
    fn open_path(base_handle: u32, path: &str, rights: u32) -> io::Result<Option<OwnedHandle>> {
        if path.is_empty() {
            return Err(Error::new(ErrorKind::NotFound));
        }
        let mut current: Option<OwnedHandle> = None;
        for component in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            let parent = current.as_ref().map_or(base_handle, |h| h.0);
            let next = open_one(parent, component, rights)?;
            // Dropping the old `current` immediately frees its capability slot.
            current = Some(next);
        }
        Ok(current)
    }

    /// Splits `path` into its parent directory handle (opened with `parent_rights`)
    /// and the final single entry name. Returns `None` for the handle when the
    /// parent is `base_handle` itself.
    fn open_parent<'a>(
        base_handle: u32,
        path: &'a str,
        parent_rights: u32,
    ) -> io::Result<(Option<OwnedHandle>, &'a str)> {
        let components: Vec<&'a str> = path
            .split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .collect();
        let Some((&last, parents)) = components.split_last() else {
            return Err(Error::new(ErrorKind::InvalidInput));
        };
        let mut current: Option<OwnedHandle> = None;
        for &comp in parents {
            let parent = current.as_ref().map_or(base_handle, |h| h.0);
            current = Some(open_one(parent, comp, parent_rights)?);
        }
        Ok((current, last))
    }

    /// Checks whether `handle` refers to a directory capability.
    ///
    /// `open(handle, "", 0)` checks the capability slot (`EBADF`) and whether
    /// it is a `Resource::Directory` (`EPERM` for non-directories), then always
    /// passes the `rights = 0` subset check and returns `ENOENT` for the empty
    /// name — distinguishing files from directories regardless of held rights.
    fn is_dir_handle(handle: u32) -> io::Result<bool> {
        let dummy = 0u8;
        // SAFETY: `&raw const dummy` is a valid address in linear memory; length is 0.
        let ret = unsafe { open(handle, &raw const dummy, 0, 0) };
        match ret {
            ENOENT => Ok(true),
            EPERM => Ok(false),
            err if err < 0 => Err(Error::from_raw_os_error(err)),
            // Unreachable for an empty name, but close if a handle were ever returned.
            h => {
                // SAFETY: closes the unexpected handle returned by `open`.
                unsafe {
                    let _ = close(h as u32);
                }
                Ok(true)
            }
        }
    }

    fn parse_dirent(buf: &[u8]) -> io::Result<DirEntry> {
        if buf.len() < DIRENT_HEADER_LEN {
            return Err(Error::new(ErrorKind::InvalidData));
        }
        let kind = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let size = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let name = core::str::from_utf8(&buf[DIRENT_HEADER_LEN..])
            .map_err(|_| Error::new(ErrorKind::InvalidData))?;
        Ok(DirEntry {
            name: String::from(name),
            metadata: Metadata {
                file_type: FileType { kind },
                len: size as u64,
            },
        })
    }

    fn read_dirent(dir_handle: u32, index: u32) -> io::Result<Option<DirEntry>> {
        // Fast path: 8-byte header + up to 72-byte name on the stack.
        let mut stack_buf = [0u8; 80];
        // SAFETY: `stack_buf` is a valid writable slice in linear memory.
        let ret =
            unsafe { sys_readdir(dir_handle, index, stack_buf.as_mut_ptr(), stack_buf.len()) };
        if ret == 0 {
            return Ok(None);
        }
        if ret > 0 {
            return parse_dirent(&stack_buf[..ret as usize]).map(Some);
        }
        if ret != EINVAL {
            return Err(Error::from_raw_os_error(ret));
        }

        // Fallback for long entry names: grow a heap buffer up to MAX_IO_LEN.
        let mut cap = 256;
        while cap <= MAX_IO_LEN {
            let mut heap_buf = Vec::new();
            heap_buf.resize(cap, 0);
            // SAFETY: `heap_buf` is a valid writable slice in linear memory.
            let r =
                unsafe { sys_readdir(dir_handle, index, heap_buf.as_mut_ptr(), heap_buf.len()) };
            if r == 0 {
                return Ok(None);
            }
            if r > 0 {
                return parse_dirent(&heap_buf[..r as usize]).map(Some);
            }
            if r != EINVAL {
                return Err(Error::from_raw_os_error(r));
            }
            cap *= 2;
        }
        Err(Error::from_raw_os_error(EINVAL))
    }

    // --- FileType, Metadata, DirEntry ----------------------------------------

    /// The type of a filesystem entry (file or directory), matching `std::fs::FileType`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct FileType {
        kind: u32,
    }

    impl FileType {
        pub const fn is_file(&self) -> bool {
            self.kind == DIRENT_FILE
        }

        pub const fn is_dir(&self) -> bool {
            self.kind == DIRENT_DIR
        }
    }

    /// Metadata about a file or directory, matching `std::fs::Metadata`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Metadata {
        file_type: FileType,
        len: u64,
    }

    impl Metadata {
        pub const fn file_type(&self) -> FileType {
            self.file_type
        }

        pub const fn is_file(&self) -> bool {
            self.file_type.is_file()
        }

        pub const fn is_dir(&self) -> bool {
            self.file_type.is_dir()
        }

        /// Size in bytes for a file, or number of direct entries for a directory.
        pub const fn len(&self) -> u64 {
            self.len
        }

        pub const fn is_empty(&self) -> bool {
            self.len == 0
        }
    }

    /// One entry returned by iterating a `ReadDir`, matching `std::fs::DirEntry`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct DirEntry {
        name: String,
        metadata: Metadata,
    }

    impl DirEntry {
        pub fn file_name(&self) -> &str {
            &self.name
        }

        pub const fn file_type(&self) -> FileType {
            self.metadata.file_type
        }

        pub const fn metadata(&self) -> Metadata {
            self.metadata
        }
    }

    // --- OpenOptions ---------------------------------------------------------

    /// Builder for opening a `File` with explicit capability rights, matching
    /// `std::fs::OpenOptions`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct OpenOptions {
        rights: u32,
        create: bool,
        create_new: bool,
        truncate: bool,
    }

    impl OpenOptions {
        pub const fn new() -> Self {
            Self {
                rights: 0,
                create: false,
                create_new: false,
                truncate: false,
            }
        }

        pub fn read(&mut self, enable: bool) -> &mut Self {
            if enable {
                self.rights |= RIGHT_READ;
            } else {
                self.rights &= !RIGHT_READ;
            }
            self
        }

        pub fn write(&mut self, enable: bool) -> &mut Self {
            if enable {
                self.rights |= RIGHT_WRITE;
            } else {
                self.rights &= !RIGHT_WRITE;
            }
            self
        }

        pub fn exec(&mut self, enable: bool) -> &mut Self {
            if enable {
                self.rights |= RIGHT_EXEC;
            } else {
                self.rights &= !RIGHT_EXEC;
            }
            self
        }

        pub fn create(&mut self, enable: bool) -> &mut Self {
            self.create = enable;
            self
        }

        pub fn create_new(&mut self, enable: bool) -> &mut Self {
            self.create_new = enable;
            self
        }

        pub fn truncate(&mut self, enable: bool) -> &mut Self {
            self.truncate = enable;
            self
        }

        /// Sets the raw capability rights mask (`RIGHT_READ`, `RIGHT_EXEC`, etc.).
        pub fn rights(&mut self, rights: u32) -> &mut Self {
            self.rights = rights;
            self
        }

        pub fn open(&self, path: &str) -> io::Result<File> {
            Dir::root().open_with(path, self)
        }
    }

    // --- File ----------------------------------------------------------------

    /// An open file capability with a byte cursor, matching `std::fs::File`.
    /// Closes its capability handle automatically on drop when owned.
    pub struct File {
        handle: u32,
        offset: u32,
        owned: bool,
    }

    impl File {
        /// Opens a file relative to `CAP_ROOT_DIR` with `RIGHT_READ`.
        pub fn open(path: &str) -> io::Result<Self> {
            Dir::root().open_file(path)
        }

        /// Creates or truncates a file relative to `CAP_ROOT_DIR` with `RIGHT_WRITE`.
        pub fn create(path: &str) -> io::Result<Self> {
            Dir::root().create_file(path)
        }

        /// Opens a file relative to `CAP_ROOT_DIR` with `RIGHT_EXEC` (for `spawn`).
        pub fn open_exec(path: &str) -> io::Result<Self> {
            Dir::root().open_exec(path)
        }

        /// Returns a fresh `OpenOptions` builder, matching `std::fs::File::options`.
        pub const fn options() -> OpenOptions {
            OpenOptions::new()
        }

        /// Wraps a raw capability handle, closing it when this `File` is dropped.
        pub const fn from_raw_handle(handle: u32) -> Self {
            Self {
                handle,
                offset: 0,
                owned: true,
            }
        }

        /// Wraps an existing capability handle without closing it on drop.
        pub const fn borrow_raw_handle(handle: u32) -> Self {
            Self {
                handle,
                offset: 0,
                owned: false,
            }
        }

        pub const fn as_raw_handle(&self) -> u32 {
            self.handle
        }

        /// Consumes this `File` and returns its raw capability handle without closing it.
        pub fn into_raw_handle(mut self) -> u32 {
            self.owned = false;
            self.handle
        }

        /// Reads bytes starting at `offset` without moving this file's cursor.
        pub fn read_at(&self, offset: u32, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let len = buf.len().min(MAX_IO_LEN);
            // SAFETY: `buf[..len]` is a valid writable slice inside WASM linear memory.
            let ret = unsafe { sys_read(self.handle, offset, buf.as_mut_ptr(), len) };
            if ret < 0 {
                Err(Error::from_raw_os_error(ret))
            } else {
                Ok(ret as usize)
            }
        }

        /// Writes bytes starting at `offset` without moving this file's cursor.
        pub fn write_at(&self, offset: u32, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let len = buf.len().min(MAX_IO_LEN);
            // SAFETY: `buf[..len]` is a valid readable slice inside WASM linear memory.
            let ret = unsafe { sys_pwrite(self.handle, offset, buf.as_ptr(), len) };
            if ret < 0 {
                Err(Error::from_raw_os_error(ret))
            } else {
                Ok(ret as usize)
            }
        }

        /// Truncates or extends this file to `size` bytes.
        pub fn set_len(&self, size: u32) -> io::Result<()> {
            // SAFETY: `self.handle` is a valid file capability handle.
            let ret = unsafe { sys_truncate(self.handle, size) };
            if ret < 0 {
                Err(Error::from_raw_os_error(ret))
            } else {
                Ok(())
            }
        }
    }

    impl Read for File {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.read_at(self.offset, buf)?;
            self.offset = self.offset.saturating_add(n as u32);
            Ok(n)
        }
    }

    impl Write for File {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = self.write_at(self.offset, buf)?;
            self.offset = self.offset.saturating_add(n as u32);
            Ok(n)
        }
    }

    impl Seek for File {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            let next = match pos {
                SeekFrom::Start(n) => i64::try_from(n).ok(),
                SeekFrom::Current(delta) => (self.offset as i64).checked_add(delta),
                SeekFrom::End(_) => return Err(Error::new(ErrorKind::Unsupported)),
            };
            match next.and_then(|n| u32::try_from(n).ok()) {
                Some(off) => {
                    self.offset = off;
                    Ok(off as u64)
                }
                None => Err(Error::new(ErrorKind::InvalidInput)),
            }
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            if self.owned {
                // SAFETY: `self` owns this capability handle exclusively.
                unsafe {
                    let _ = close(self.handle);
                }
            }
        }
    }

    // --- Dir (capability-scoped directory handle) ----------------------------

    /// A directory capability handle. Operations on a `Dir` can only reach
    /// entries inside its subtree. Closes its capability handle on drop when owned.
    pub struct Dir {
        handle: u32,
        owned: bool,
    }

    impl Dir {
        /// Returns a non-owning handle to the process's `CAP_ROOT_DIR` slot.
        pub const fn root() -> Self {
            Self {
                handle: CAP_ROOT_DIR,
                owned: false,
            }
        }

        /// Opens a directory relative to `CAP_ROOT_DIR` with `RIGHT_READ`.
        pub fn open(path: &str) -> io::Result<Self> {
            Self::root().open_dir(path)
        }

        /// Opens a directory relative to `CAP_ROOT_DIR` with explicit `rights`.
        pub fn open_with_rights(path: &str, rights: u32) -> io::Result<Self> {
            Self::root().open_dir_with_rights(path, rights)
        }

        /// Wraps a raw capability handle, closing it when this `Dir` is dropped.
        pub const fn from_raw_handle(handle: u32) -> Self {
            Self {
                handle,
                owned: true,
            }
        }

        /// Wraps an existing capability handle without closing it on drop.
        pub const fn borrow_raw_handle(handle: u32) -> Self {
            Self {
                handle,
                owned: false,
            }
        }

        pub const fn as_raw_handle(&self) -> u32 {
            self.handle
        }

        /// Consumes this `Dir` and returns its raw capability handle without closing it.
        pub fn into_raw_handle(mut self) -> u32 {
            self.owned = false;
            self.handle
        }

        /// Opens a file inside this directory subtree with `RIGHT_READ`.
        pub fn open_file(&self, path: &str) -> io::Result<File> {
            let mut opts = OpenOptions::new();
            opts.read(true);
            self.open_with(path, &opts)
        }

        /// Opens a file inside this directory subtree with `RIGHT_EXEC`.
        pub fn open_exec(&self, path: &str) -> io::Result<File> {
            let mut opts = OpenOptions::new();
            opts.exec(true);
            self.open_with(path, &opts)
        }

        /// Opens a file inside this directory subtree using `options`.
        pub fn open_with(&self, path: &str, options: &OpenOptions) -> io::Result<File> {
            if options.rights == 0 {
                return Err(Error::new(ErrorKind::InvalidInput));
            }
            if options.create || options.create_new || options.truncate {
                if path.ends_with('/') {
                    return Err(Error::new(ErrorKind::IsADirectory));
                }
                let parent_rights = options.rights | RIGHT_WRITE;
                let (parent_owned, last) = open_parent(self.handle, path, parent_rights)?;
                let parent = parent_owned.as_ref().map_or(self.handle, |h| h.0);
                let handle = if options.create_new {
                    // SAFETY: `last` is a valid UTF-8 slice in linear memory.
                    let ret = unsafe { sys_create(parent, last.as_ptr(), last.len(), options.rights) };
                    if ret < 0 {
                        return Err(Error::from_raw_os_error(ret));
                    }
                    OwnedHandle(ret as u32)
                } else {
                    match open_one(parent, last, options.rights) {
                        Ok(h) => {
                            if is_dir_handle(h.0)? {
                                return Err(Error::new(ErrorKind::IsADirectory));
                            }
                            if options.truncate {
                                // SAFETY: `h.0` is an open file handle.
                                let tr = unsafe { sys_truncate(h.0, 0) };
                                if tr < 0 {
                                    return Err(Error::from_raw_os_error(tr));
                                }
                            }
                            h
                        }
                        Err(e) if options.create && e.kind() == ErrorKind::NotFound => {
                            // SAFETY: `last` is a valid UTF-8 slice in linear memory.
                            let ret = unsafe {
                                sys_create(parent, last.as_ptr(), last.len(), options.rights)
                            };
                            if ret < 0 {
                                return Err(Error::from_raw_os_error(ret));
                            }
                            OwnedHandle(ret as u32)
                        }
                        Err(e) => return Err(e),
                    }
                };
                return Ok(File::from_raw_handle(handle.into_raw()));
            }

            let Some(handle) = open_path(self.handle, path, options.rights)? else {
                return if is_dir_handle(self.handle)? {
                    Err(Error::new(ErrorKind::IsADirectory))
                } else {
                    Err(Error::new(ErrorKind::NotADirectory))
                };
            };
            if is_dir_handle(handle.0)? {
                return Err(Error::new(ErrorKind::IsADirectory));
            }
            if path.ends_with('/') {
                return Err(Error::new(ErrorKind::NotADirectory));
            }
            Ok(File::from_raw_handle(handle.into_raw()))
        }

        /// Creates or truncates a file inside this directory subtree with `RIGHT_WRITE`.
        pub fn create_file(&self, path: &str) -> io::Result<File> {
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            self.open_with(path, &opts)
        }

        /// Creates a new empty subdirectory at `path` inside this directory subtree.
        pub fn create_dir(&self, path: &str) -> io::Result<()> {
            let (parent_owned, last) = open_parent(self.handle, path, RIGHT_WRITE)?;
            let parent = parent_owned.as_ref().map_or(self.handle, |h| h.0);
            // SAFETY: `last` is a valid UTF-8 slice in linear memory.
            let ret = unsafe { sys_mkdir(parent, last.as_ptr(), last.len()) };
            if ret < 0 {
                Err(Error::from_raw_os_error(ret))
            } else {
                Ok(())
            }
        }

        /// Removes a file or empty subdirectory at `path` inside this directory subtree.
        pub fn remove(&self, path: &str) -> io::Result<()> {
            let (parent_owned, last) = open_parent(self.handle, path, RIGHT_WRITE)?;
            let parent = parent_owned.as_ref().map_or(self.handle, |h| h.0);
            // SAFETY: `last` is a valid UTF-8 slice in linear memory.
            let ret = unsafe { sys_unlink(parent, last.as_ptr(), last.len()) };
            if ret < 0 {
                Err(Error::from_raw_os_error(ret))
            } else {
                Ok(())
            }
        }

        /// Creates or truncates `path` and writes `contents` to it.
        pub fn write(&self, path: &str, contents: impl AsRef<[u8]>) -> io::Result<()> {
            let mut file = self.create_file(path)?;
            file.write_all(contents.as_ref())
        }

        /// Opens a subdirectory inside this directory subtree with `RIGHT_READ`.
        pub fn open_dir(&self, path: &str) -> io::Result<Self> {
            self.open_dir_with_rights(path, RIGHT_READ)
        }

        /// Opens a subdirectory inside this directory subtree with `rights`.
        pub fn open_dir_with_rights(&self, path: &str, rights: u32) -> io::Result<Self> {
            match open_path(self.handle, path, rights)? {
                Some(handle) => {
                    if !is_dir_handle(handle.0)? {
                        return Err(Error::new(ErrorKind::NotADirectory));
                    }
                    Ok(Self::from_raw_handle(handle.into_raw()))
                }
                None => {
                    if self.owned {
                        // Without a handle-duplicating syscall, cloning an owned
                        // handle would alias ownership on drop.
                        return Err(Error::new(ErrorKind::Unsupported));
                    }
                    if !is_dir_handle(self.handle)? {
                        return Err(Error::new(ErrorKind::NotADirectory));
                    }
                    // Verify `self.handle` actually holds `rights`.
                    let dummy = 0u8;
                    // SAFETY: `&raw const dummy` is valid in linear memory; length is 0.
                    let ret = unsafe { open(self.handle, &raw const dummy, 0, rights) };
                    if ret != ENOENT {
                        return Err(Error::from_raw_os_error(ret));
                    }
                    Ok(Self::borrow_raw_handle(self.handle))
                }
            }
        }

        /// Reads the entire contents of a file into a byte vector.
        pub fn read(&self, path: &str) -> io::Result<Vec<u8>> {
            let mut file = self.open_file(path)?;
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)?;
            Ok(buf)
        }

        /// Reads the entire contents of a file into a UTF-8 `String`.
        pub fn read_to_string(&self, path: &str) -> io::Result<String> {
            let mut file = self.open_file(path)?;
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            Ok(text)
        }

        /// Returns an iterator over the direct entries of this directory.
        pub fn entries(&self) -> io::Result<ReadDir<'_>> {
            ReadDir::new(DirHandle::Borrowed(self))
        }

        /// Returns an iterator over the entries of the directory at `path`
        /// relative to `self`.
        pub fn read_dir(&self, path: &str) -> io::Result<ReadDir<'_>> {
            match open_path(self.handle, path, RIGHT_READ)? {
                Some(handle) => {
                    if !is_dir_handle(handle.0)? {
                        return Err(Error::new(ErrorKind::NotADirectory));
                    }
                    ReadDir::new(DirHandle::Owned(Self::from_raw_handle(handle.into_raw())))
                }
                None => ReadDir::new(DirHandle::Borrowed(self)),
            }
        }

        /// Queries metadata for `path` relative to `self`.
        pub fn metadata(&self, path: &str) -> io::Result<Metadata> {
            if path.is_empty() {
                return Err(Error::new(ErrorKind::NotFound));
            }
            let components: Vec<&str> = path
                .split('/')
                .filter(|c| !c.is_empty() && *c != ".")
                .collect();
            let Some((&last, parents)) = components.split_last() else {
                let mut count = 0u64;
                for entry in self.entries()? {
                    let _ = entry?;
                    count += 1;
                }
                return Ok(Metadata {
                    file_type: FileType { kind: DIRENT_DIR },
                    len: count,
                });
            };

            let mut current: Option<OwnedHandle> = None;
            for &comp in parents {
                let parent = current.as_ref().map_or(self.handle, |h| h.0);
                current = Some(open_one(parent, comp, RIGHT_READ)?);
            }
            let parent_handle = current.as_ref().map_or(self.handle, |h| h.0);

            let mut index = 0u32;
            while let Some(entry) = read_dirent(parent_handle, index)? {
                if entry.file_name() == last {
                    if path.ends_with('/') && !entry.file_type().is_dir() {
                        return Err(Error::new(ErrorKind::NotADirectory));
                    }
                    return Ok(entry.metadata());
                }
                index += 1;
            }
            Err(Error::new(ErrorKind::NotFound))
        }

        /// Returns `Ok(true)` if `path` exists inside this directory subtree,
        /// `Ok(false)` if not found, or an error for other failures (e.g. `EBADF`).
        pub fn exists(&self, path: &str) -> io::Result<bool> {
            match open_path(self.handle, path, 0) {
                Ok(Some(handle)) => {
                    if path.ends_with('/') {
                        is_dir_handle(handle.0)
                    } else {
                        Ok(true)
                    }
                }
                Ok(None) => {
                    if is_dir_handle(self.handle)? {
                        Ok(true)
                    } else {
                        Err(Error::new(ErrorKind::NotADirectory))
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            if self.owned {
                // SAFETY: `self` owns this capability handle exclusively.
                unsafe {
                    let _ = close(self.handle);
                }
            }
        }
    }

    // --- ReadDir iterator ----------------------------------------------------

    enum DirHandle<'a> {
        Owned(Dir),
        Borrowed(&'a Dir),
        Static(u32),
    }

    impl DirHandle<'_> {
        fn raw(&self) -> u32 {
            match self {
                DirHandle::Owned(d) => d.handle,
                DirHandle::Borrowed(d) => d.handle,
                DirHandle::Static(h) => *h,
            }
        }
    }

    /// Iterator over the entries in a directory, matching `std::fs::ReadDir`.
    pub struct ReadDir<'a> {
        dir: DirHandle<'a>,
        first: Option<DirEntry>,
        next_index: u32,
        done: bool,
    }

    impl<'a> ReadDir<'a> {
        fn new(dir: DirHandle<'a>) -> io::Result<Self> {
            // Eagerly read entry 0 so invalid/non-directory handles fail in
            // `read_dir()` itself rather than lazily on the first `.next()`.
            match read_dirent(dir.raw(), 0) {
                Ok(Some(first)) => Ok(Self {
                    dir,
                    first: Some(first),
                    next_index: 1,
                    done: false,
                }),
                Ok(None) => Ok(Self {
                    dir,
                    first: None,
                    next_index: 0,
                    done: true,
                }),
                Err(e) => Err(e),
            }
        }
    }

    impl Iterator for ReadDir<'_> {
        type Item = io::Result<DirEntry>;

        fn next(&mut self) -> Option<Self::Item> {
            if let Some(entry) = self.first.take() {
                return Some(Ok(entry));
            }
            if self.done {
                return None;
            }
            match read_dirent(self.dir.raw(), self.next_index) {
                Ok(Some(entry)) => {
                    self.next_index += 1;
                    Some(Ok(entry))
                }
                Ok(None) => {
                    self.done = true;
                    None
                }
                Err(e) => {
                    self.done = true;
                    Some(Err(e))
                }
            }
        }
    }

    // --- Top-level `std::fs`-compatible convenience functions ----------------

    /// Reads the entire contents of a file into a bytes vector (`std::fs::read`).
    pub fn read(path: &str) -> io::Result<Vec<u8>> {
        Dir::root().read(path)
    }

    /// Reads the entire contents of a file into a string (`std::fs::read_to_string`).
    pub fn read_to_string(path: &str) -> io::Result<String> {
        Dir::root().read_to_string(path)
    }

    /// Returns an iterator over the entries within a directory (`std::fs::read_dir`).
    pub fn read_dir(path: &str) -> io::Result<ReadDir<'static>> {
        match open_path(CAP_ROOT_DIR, path, RIGHT_READ)? {
            Some(handle) => {
                if !is_dir_handle(handle.0)? {
                    return Err(Error::new(ErrorKind::NotADirectory));
                }
                ReadDir::new(DirHandle::Owned(Dir::from_raw_handle(handle.into_raw())))
            }
            None => ReadDir::new(DirHandle::Static(CAP_ROOT_DIR)),
        }
    }

    /// Queries metadata about the file or directory at `path` (`std::fs::metadata`).
    pub fn metadata(path: &str) -> io::Result<Metadata> {
        Dir::root().metadata(path)
    }

    /// Checks whether `path` exists relative to `CAP_ROOT_DIR` (`std::fs::exists`).
    pub fn exists(path: &str) -> io::Result<bool> {
        Dir::root().exists(path)
    }

    /// Creates or truncates `path` and writes `contents` to it (`std::fs::write`).
    pub fn write(path: &str, contents: impl AsRef<[u8]>) -> io::Result<()> {
        Dir::root().write(path, contents)
    }

    /// Creates a new empty directory at `path` (`std::fs::create_dir`).
    pub fn create_dir(path: &str) -> io::Result<()> {
        Dir::root().create_dir(path)
    }

    /// Removes a file or empty directory at `path`.
    pub fn remove(path: &str) -> io::Result<()> {
        Dir::root().remove(path)
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // SAFETY: exits the WASM process immediately with code 99.
    unsafe { exit(99) }
}

// --- WASM GlobalAlloc (first-fit coalescing free list over memory.grow) ------

mod wasm_heap {
    use core::alloc::{GlobalAlloc, Layout};
    use core::cell::UnsafeCell;
    use core::ptr;

    const WASM_PAGE_SIZE: usize = 65_536;
    const UNIT: usize = 16;

    struct FreeBlock {
        size: usize,
        next: *mut FreeBlock,
    }

    const _: () = assert!(size_of::<FreeBlock>() <= UNIT && align_of::<FreeBlock>() <= UNIT);

    struct Heap {
        head: *mut FreeBlock,
    }

    fn block_size(layout: Layout) -> usize {
        layout.size().max(UNIT).next_multiple_of(UNIT)
    }

    impl Heap {
        const fn empty() -> Self {
            Self {
                head: ptr::null_mut(),
            }
        }

        fn allocate(&mut self, layout: Layout) -> *mut u8 {
            let ptr = self.try_allocate(layout);
            if !ptr.is_null() {
                return ptr;
            }
            // Grow WASM linear memory by enough 64 KiB pages to satisfy this request.
            let size = block_size(layout);
            let align = layout.align().max(UNIT);
            let need = match size.checked_add(align) {
                Some(n) => n,
                None => return ptr::null_mut(),
            };
            let pages = need.div_ceil(WASM_PAGE_SIZE).max(1);
            let old_pages = core::arch::wasm32::memory_grow(0, pages);
            if old_pages == usize::MAX {
                return ptr::null_mut();
            }
            let start = old_pages * WASM_PAGE_SIZE;
            let bytes = pages * WASM_PAGE_SIZE;
            // SAFETY: `memory_grow` just mapped `[start, start + bytes)` as
            // exclusive, zeroed, 64 KiB-aligned linear memory.
            unsafe { self.insert_free(start, bytes) };
            self.try_allocate(layout)
        }

        fn try_allocate(&mut self, layout: Layout) -> *mut u8 {
            let size = block_size(layout);
            let align = layout.align().max(UNIT);
            let mut link: *mut *mut FreeBlock = &raw mut self.head;
            // SAFETY: every node on the free list lives in valid linear memory
            // owned by this allocator, and each WASM process is single-threaded.
            unsafe {
                while !(*link).is_null() {
                    let block = *link;
                    let block_start = block as usize;
                    let block_end = block_start + (*block).size;
                    let start = block_start.checked_next_multiple_of(align);
                    let end = start.and_then(|s| s.checked_add(size));
                    if let (Some(start), Some(end)) = (start, end)
                        && end <= block_end
                    {
                        let mut rest = (*block).next;
                        if end < block_end {
                            let tail = end as *mut FreeBlock;
                            tail.write(FreeBlock {
                                size: block_end - end,
                                next: rest,
                            });
                            rest = tail;
                        }
                        if start > block_start {
                            (*block).size = start - block_start;
                            (*block).next = rest;
                        } else {
                            *link = rest;
                        }
                        return start as *mut u8;
                    }
                    link = &raw mut (*block).next;
                }
            }
            ptr::null_mut()
        }

        /// Inserts `[start, start + size)` into the address-sorted free list,
        /// merging with adjacent free blocks on both sides.
        ///
        /// # Safety
        /// `[start, start + size)` must be `UNIT`-aligned, unused linear memory
        /// not overlapping any existing free block.
        unsafe fn insert_free(&mut self, start: usize, mut size: usize) {
            let end = start + size;
            // SAFETY: free-list nodes live in valid linear memory owned by us.
            unsafe {
                let mut prev: *mut FreeBlock = ptr::null_mut();
                let mut next = self.head;
                while !next.is_null() && (next as usize) < start {
                    prev = next;
                    next = (*next).next;
                }
                let mut after = next;
                if !next.is_null() && next as usize == end {
                    size += (*next).size;
                    after = (*next).next;
                }
                if !prev.is_null() && prev as usize + (*prev).size == start {
                    (*prev).size += size;
                    (*prev).next = after;
                } else {
                    let block = start as *mut FreeBlock;
                    block.write(FreeBlock { size, next: after });
                    if prev.is_null() {
                        self.head = block;
                    } else {
                        (*prev).next = block;
                    }
                }
            }
        }
    }

    struct WasmAllocator(UnsafeCell<Heap>);

    // SAFETY: each basekernel WASM process runs on a single thread.
    unsafe impl Sync for WasmAllocator {}

    // SAFETY: delegates to `Heap` which returns properly aligned, exclusive
    // blocks from linear memory grown via `memory_grow`.
    unsafe impl GlobalAlloc for WasmAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: single-threaded WASM process; no re-entrant allocation.
            unsafe { (*self.0.get()).allocate(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            let size = block_size(layout);
            // SAFETY: `GlobalAlloc::dealloc` guarantees `ptr` came from `alloc`
            // with this `layout` and is freed once.
            unsafe { (*self.0.get()).insert_free(ptr as usize, size) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: WasmAllocator = WasmAllocator(UnsafeCell::new(Heap::empty()));
}
