//! System calls: the EL0-to-EL1 boundary invoked via `svc #0`.
//!
//! ABI (matching standard AArch64 convention):
//! - Syscall number in `x8`.
//! - Arguments in `x0`..`x5`.
//! - Signed return value in `x0` (`>= 0` on success, negative errno on error).
//! - All other registers (`x1`..`x30`, `SP_EL0`, `SPSR_EL1`) are preserved.

use crate::arch::trap::TrapFrame;
use crate::console;
use crate::drivers::timer;
use crate::fs::{FsError, Node, NodeKind};
use crate::process::{self, Capability, CapabilityTable, ExitStatus, MAX_CAPS, Resource, Rights};
use crate::sched;

// Syscall numbers. Passed to src/selftest/programs.S and mirrored in user/wasmrt.
pub const SYS_WRITE: u64 = 0;
pub const SYS_EXIT: u64 = 1;
pub const SYS_YIELD: u64 = 2;
pub const SYS_GETPID: u64 = 3;
pub const SYS_SLEEP: u64 = 4;
pub const SYS_READ: u64 = 5;
pub const SYS_SPAWN: u64 = 6;
pub const SYS_WAIT: u64 = 7;
pub const SYS_MEM_GROW: u64 = 8;
pub const SYS_UPTIME: u64 = 9;
pub const SYS_READDIR: u64 = 10;
pub const SYS_OPEN: u64 = 11;
pub const SYS_CLOSE: u64 = 12;
pub const SYS_PWRITE: u64 = 13;
pub const SYS_CREATE: u64 = 14;
pub const SYS_MKDIR: u64 = 15;
pub const SYS_UNLINK: u64 = 16;
pub const SYS_TRUNCATE: u64 = 17;

// Negative error codes returned in x0.
pub const EPERM: i64 = -1;
pub const ENOENT: i64 = -2;
pub const EIO: i64 = -5;
pub const EBADF: i64 = -9;
pub const ECHILD: i64 = -10;
pub const ENOMEM: i64 = -12;
pub const EFAULT: i64 = -14;
pub const EEXIST: i64 = -17;
pub const EISDIR: i64 = -21;
pub const EINVAL: i64 = -22;
pub const EMFILE: i64 = -24;
pub const ENOSPC: i64 = -28;
pub const EROFS: i64 = -30;
pub const ENOSYS: i64 = -38;
pub const ENOTEMPTY: i64 = -39;

/// Maximum bytes accepted by a single `SYS_WRITE`, `SYS_READ`, or `SYS_PWRITE`
/// call. Bounds kernel stack work and prevents a process from monopolizing the CPU.
const MAX_IO_LEN: usize = 4096;

/// Longest name `SYS_OPEN`, `SYS_CREATE`, `SYS_MKDIR`, and `SYS_UNLINK` accept.
/// Bounds the kernel stack buffer it is copied into.
const MAX_NAME_LEN: usize = 64;

/// Upper bound on a `.wasm` binary loaded via `SYS_SPAWN` from dynamic storage.
const MAX_WASM_BYTES: usize = 1 << 20;

/// A `SYS_READDIR` record is this header followed by the entry's name:
/// `kind: u32` (`DIRENT_FILE` or `DIRENT_DIR`) and `size: u32` (bytes for a
/// file, entries for a directory), both little-endian.
const DIRENT_HEADER_LEN: usize = 8;
const DIRENT_FILE: u32 = 0;
const DIRENT_DIR: u32 = 1;

fn fs_err(err: FsError) -> i64 {
    match err {
        FsError::NotFound => ENOENT,
        FsError::AlreadyExists => EEXIST,
        FsError::IsADirectory => EISDIR,
        FsError::NotEmpty => ENOTEMPTY,
        FsError::InvalidName | FsError::InvalidInput => EINVAL,
        FsError::ReadOnly => EROFS,
        FsError::NoSpace => ENOSPC,
        FsError::Io => EIO,
    }
}

/// Dispatches an `svc #0` from EL0, updating `frame.x[0]` with the result
/// (unless the syscall is `exit`, which never returns).
///
/// Called with IRQs unmasked so syscalls may lock, yield, sleep, or exit.
pub fn dispatch(frame: &mut TrapFrame) {
    let num = frame.x[8];
    let [a0, a1, a2, a3] = [frame.x[0], frame.x[1], frame.x[2], frame.x[3]];

    match num {
        SYS_WRITE => {
            frame.x[0] = sys_write(a0, a1 as usize, a2 as usize) as u64;
        }
        SYS_EXIT => {
            process::exit_current(a0 as i64);
        }
        SYS_YIELD => {
            sched::yield_now();
            frame.x[0] = 0;
        }
        SYS_GETPID => {
            let pid = sched::current_pid().expect("SVC from kernel thread");
            frame.x[0] = pid as u64;
        }
        SYS_SLEEP => {
            sched::sleep_ticks(a0);
            frame.x[0] = 0;
        }
        SYS_READ => {
            frame.x[0] = sys_read(a0, a1 as usize, a2 as usize, a3 as usize) as u64;
        }
        SYS_SPAWN => {
            frame.x[0] = sys_spawn(a0, a1 as usize, a2 as usize) as u64;
        }
        SYS_WAIT => {
            frame.x[0] = sys_wait(a0) as u64;
        }
        SYS_MEM_GROW => {
            frame.x[0] = sys_mem_grow(a0 as usize) as u64;
        }
        SYS_UPTIME => {
            frame.x[0] = timer::ticks();
        }
        SYS_READDIR => {
            frame.x[0] = sys_readdir(a0, a1, a2 as usize, a3 as usize) as u64;
        }
        SYS_OPEN => {
            frame.x[0] = sys_open(a0, a1 as usize, a2 as usize, a3) as u64;
        }
        SYS_CLOSE => {
            frame.x[0] = sys_close(a0) as u64;
        }
        SYS_PWRITE => {
            frame.x[0] = sys_pwrite(a0, a1 as usize, a2 as usize, a3 as usize) as u64;
        }
        SYS_CREATE => {
            frame.x[0] = sys_create(a0, a1 as usize, a2 as usize, a3) as u64;
        }
        SYS_MKDIR => {
            frame.x[0] = sys_mkdir(a0, a1 as usize, a2 as usize) as u64;
        }
        SYS_UNLINK => {
            frame.x[0] = sys_unlink(a0, a1 as usize, a2 as usize) as u64;
        }
        SYS_TRUNCATE => {
            frame.x[0] = sys_truncate(a0, a1) as u64;
        }
        _ => {
            frame.x[0] = ENOSYS as u64;
        }
    }
}

/// Copies a single entry name from user memory into `name_buf` and validates UTF-8.
fn copy_name_from_user<'a>(
    proc: &process::Process,
    name_va: usize,
    name_len: usize,
    name_buf: &'a mut [u8; MAX_NAME_LEN],
    empty_err: i64,
) -> Result<&'a str, i64> {
    if name_len > MAX_NAME_LEN {
        return Err(EINVAL);
    }
    if name_len == 0 {
        return Err(empty_err);
    }
    if proc
        .address_space
        .lock()
        .copy_from_user(name_va, &mut name_buf[..name_len])
        .is_err()
    {
        return Err(EFAULT);
    }
    core::str::from_utf8(&name_buf[..name_len]).map_err(|_| empty_err)
}

/// `write(handle, buf, len) -> bytes_written | -errno`
///
/// Requires `handle` in the current process's capability table with
/// `Resource::Console` and `Rights::WRITE`. Validates the entire user buffer
/// before writing anything, then copies in small stack chunks so no locks are
/// nested (`address_space` and `CONSOLE` are never held at the same time).
fn sys_write(handle: u64, buf_va: usize, len: usize) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");

    let cap = {
        let Ok(idx) = usize::try_from(handle) else {
            return EBADF;
        };
        let caps = proc.caps.lock();
        match caps.get(idx) {
            Some(c) => c,
            None => return EBADF,
        }
    };

    if !matches!(cap.resource, Resource::Console) || !cap.rights.contains(Rights::WRITE) {
        return EPERM;
    }

    if len > MAX_IO_LEN {
        return EINVAL;
    }

    // Validate the whole range up front so a partially invalid buffer fails
    // with EFAULT without producing partial output.
    if proc
        .address_space
        .lock()
        .validate_user_range(buf_va, len, false)
        .is_err()
    {
        return EFAULT;
    }

    let mut buf = [0u8; 256];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(buf.len());
        let ok = proc
            .address_space
            .lock()
            .copy_from_user(buf_va + done, &mut buf[..n]);
        if ok.is_err() {
            return EFAULT;
        }
        console::write_bytes(&buf[..n]);
        done += n;
    }

    len as i64
}

/// `read(handle, offset, buf, len) -> bytes_read | -errno`
///
/// Reads from a `Resource::File` (starting at byte `offset`) or
/// `Resource::Console` (blocking until at least one byte arrives) with
/// `Rights::READ`, writing into user memory through `copy_to_user` (which
/// checks EL0 write permissions on every page). Never nests FS and
/// `address_space` locks.
fn sys_read(handle: u64, offset: usize, buf_va: usize, len: usize) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");

    let cap = {
        let Ok(idx) = usize::try_from(handle) else {
            return EBADF;
        };
        match proc.caps.lock().get(idx) {
            Some(c) => c,
            None => return EBADF,
        }
    };

    if !cap.rights.contains(Rights::READ) {
        return EPERM;
    }
    if len > MAX_IO_LEN {
        return EINVAL;
    }

    match cap.resource {
        Resource::File(file) => {
            if proc
                .address_space
                .lock()
                .validate_user_range(buf_va, len, true)
                .is_err()
            {
                return EFAULT;
            }
            if len == 0 {
                return 0;
            }
            let mut tmp = [0u8; 512];
            let mut done = 0usize;
            while done < len {
                let want = (len - done).min(tmp.len());
                let Some(off) = offset.checked_add(done) else {
                    return EINVAL;
                };
                let n = match file.read_at(off, &mut tmp[..want]) {
                    Ok(n) => n,
                    Err(err) => return if done > 0 { done as i64 } else { fs_err(err) },
                };
                if n == 0 {
                    break;
                }
                if proc
                    .address_space
                    .lock()
                    .copy_to_user(buf_va + done, &tmp[..n])
                    .is_err()
                {
                    return EFAULT;
                }
                done += n;
                if n < want {
                    break;
                }
            }
            done as i64
        }
        Resource::Console => {
            // Validate target buffer before blocking or popping any bytes.
            if proc
                .address_space
                .lock()
                .validate_user_range(buf_va, len, true)
                .is_err()
            {
                return EFAULT;
            }
            if len == 0 {
                return 0;
            }

            // Block until at least one byte arrives, then drain any others
            // already waiting in the ring buffer (up to `len` / 256 bytes).
            let mut tmp = [0u8; 256];
            let max = len.min(tmp.len());
            let first = loop {
                if let Some(b) = console::read_byte() {
                    break b;
                }
                sched::sleep_ticks(1);
            };
            tmp[0] = first;
            let mut n = 1;
            while n < max {
                let Some(b) = console::read_byte() else {
                    break;
                };
                tmp[n] = b;
                n += 1;
            }

            if proc
                .address_space
                .lock()
                .copy_to_user(buf_va, &tmp[..n])
                .is_err()
            {
                return EFAULT;
            }
            n as i64
        }
        _ => EPERM,
    }
}

/// `pwrite(file_handle, offset, buf, len) -> bytes_written | -errno`
///
/// Writes `len` bytes from `buf` to a `Resource::File` starting at `offset`
/// (extending the file if needed). Requires `Rights::WRITE`. Validates the
/// entire user buffer up front and copies in 512-byte chunks so `address_space`
/// and filesystem locks are never nested.
fn sys_pwrite(handle: u64, offset: usize, buf_va: usize, len: usize) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");

    let cap = {
        let Ok(idx) = usize::try_from(handle) else {
            return EBADF;
        };
        match proc.caps.lock().get(idx) {
            Some(c) => c,
            None => return EBADF,
        }
    };

    let Resource::File(file) = cap.resource else {
        return EPERM;
    };
    if !cap.rights.contains(Rights::WRITE) {
        return EPERM;
    }
    if len > MAX_IO_LEN {
        return EINVAL;
    }

    if proc
        .address_space
        .lock()
        .validate_user_range(buf_va, len, false)
        .is_err()
    {
        return EFAULT;
    }
    if len == 0 {
        return 0;
    }

    let mut tmp = [0u8; 512];
    let mut done = 0usize;
    while done < len {
        let chunk = (len - done).min(tmp.len());
        let Some(off) = offset.checked_add(done) else {
            return EINVAL;
        };
        if proc
            .address_space
            .lock()
            .copy_from_user(buf_va + done, &mut tmp[..chunk])
            .is_err()
        {
            return EFAULT;
        }
        match file.write_at(off, &tmp[..chunk]) {
            Ok(n) => {
                done += n;
                if n < chunk {
                    break;
                }
            }
            Err(err) => return if done > 0 { done as i64 } else { fs_err(err) },
        }
    }
    done as i64
}

/// One delegated capability entry passed from EL0 to `SYS_SPAWN`.
/// Layout: `[child_slot: u32, parent_handle: u32, rights_mask: u32]` (12 bytes).
const CAP_SPEC_SIZE: usize = 12;

/// `spawn(file_handle, cap_specs_ptr, cap_count) -> child_proc_handle | -errno`
///
/// Spawns a new isolated EL0 WASM process running the `.wasm` bytes referenced
/// by `file_handle` (requires `Resource::File` + `Rights::EXEC`). Only the
/// capabilities explicitly listed in `cap_specs_ptr` are delegated to the
/// child, and their rights are attenuated by `rights_mask`. `Resource::Process`
/// handles are not delegable (`EPERM`): a child's wait handle stays with the
/// process that spawned it, so exactly one holder can reap the pid.
fn sys_spawn(file_handle: u64, specs_va: usize, cap_count: usize) -> i64 {
    if cap_count > MAX_CAPS {
        return EINVAL;
    }
    let proc = sched::current_process().expect("SVC from kernel thread");

    let file = {
        let Ok(idx) = usize::try_from(file_handle) else {
            return EBADF;
        };
        let Some(cap) = proc.caps.lock().get(idx) else {
            return EBADF;
        };
        if !cap.rights.contains(Rights::EXEC) {
            return EPERM;
        }
        match cap.resource {
            Resource::File(file) => file,
            _ => return EPERM,
        }
    };

    // Copy the capability delegation specs from user memory.
    let mut raw = [0u8; MAX_CAPS * CAP_SPEC_SIZE];
    let byte_len = cap_count * CAP_SPEC_SIZE;
    if byte_len > 0
        && proc
            .address_space
            .lock()
            .copy_from_user(specs_va, &mut raw[..byte_len])
            .is_err()
    {
        return EFAULT;
    }

    // Build the child's CapabilityTable by attenuating handles from the parent.
    let mut child_caps = CapabilityTable::empty();
    {
        let parent_caps = proc.caps.lock();
        for i in 0..cap_count {
            let off = i * CAP_SPEC_SIZE;
            let child_slot = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()) as usize;
            let parent_handle =
                u32::from_le_bytes(raw[off + 4..off + 8].try_into().unwrap()) as usize;
            let rights_mask = Rights::from_bits(u32::from_le_bytes(
                raw[off + 8..off + 12].try_into().unwrap(),
            ));

            if child_slot == 0 || child_slot >= MAX_CAPS || child_caps.get(child_slot).is_some() {
                return EINVAL;
            }
            let Some(parent_cap) = parent_caps.get(parent_handle) else {
                return EBADF;
            };
            // A `Resource::Process` handle stays with the process that spawned
            // the child. `process::wait` is what removes the child's record, so
            // two holders of one wait handle could both consume it, and the
            // second would find no record for the pid. `SYS_WAIT` is the only
            // way to use or drop such a handle, and it consumes it.
            if matches!(parent_cap.resource, Resource::Process { .. }) {
                return EPERM;
            }
            child_caps.insert_at(
                child_slot,
                Capability {
                    resource: parent_cap.resource,
                    rights: parent_cap.rights.intersect(rights_mask),
                },
            );
        }
    }

    let wasm_bytes = match file.read_all(MAX_WASM_BYTES) {
        Ok(bytes) => bytes,
        Err(err) => return fs_err(err),
    };
    let name = file.name();

    // Reserve a slot for the child's wait handle before spawning so a full
    // table returns EMFILE without creating an orphan process.
    let Some(proc_handle) = proc.caps.lock().insert_free(Capability {
        resource: Resource::Process { pid: 0 },
        rights: Rights::WAIT,
    }) else {
        return EMFILE;
    };

    let Ok(child_pid) = process::spawn_wasm(name, &wasm_bytes, child_caps) else {
        proc.caps.lock().remove(proc_handle);
        return ENOMEM;
    };

    proc.caps.lock().insert_at(
        proc_handle,
        Capability {
            resource: Resource::Process { pid: child_pid },
            rights: Rights::WAIT,
        },
    );

    proc_handle as i64
}

/// `wait(proc_handle) -> exit_code (0..=255) | killed (256 + ec) | -errno`
///
/// Consumes a `Resource::Process` handle with `Rights::WAIT`, blocks until
/// that child exits or is killed, and returns its encoded status.
fn sys_wait(proc_handle: u64) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");

    let child_pid = {
        let Ok(idx) = usize::try_from(proc_handle) else {
            return EBADF;
        };
        let mut caps = proc.caps.lock();
        let Some(cap) = caps.get(idx) else {
            return EBADF;
        };
        if !cap.rights.contains(Rights::WAIT) {
            return EPERM;
        }
        let Resource::Process { pid } = cap.resource else {
            return EPERM;
        };
        caps.remove(idx);
        pid
    };

    match process::try_wait(child_pid) {
        Ok(ExitStatus::Exited(code)) => code & 0xff,
        Ok(ExitStatus::Killed { esr, .. }) => 256 + (((esr >> 26) & 0x3f) as i64),
        // The pid has no live record left: already reaped, or never ours. A
        // handle cannot be forged, but a stale one must never panic EL1.
        Err(_) => ECHILD,
    }
}

/// `mem_grow(delta_wasm_pages) -> old_wasm_pages | -ENOMEM`
///
/// Grows the calling WASM process's linear memory at `USER_WASM_MEM_BASE` by
/// `delta_wasm_pages` 64 KiB pages, respecting the per-process frame quota.
fn sys_mem_grow(delta_wasm_pages: usize) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");
    match proc.address_space.lock().grow_wasm_memory(delta_wasm_pages) {
        Ok(old_pages) => old_pages as i64,
        Err(()) => ENOMEM,
    }
}

/// `readdir(dir_handle, index, buf, len) -> record_len | 0 at end | -errno`
///
/// Requires a `Resource::Directory` with `Rights::READ`. Writes entry number
/// `index` to `buf` as a `DIRENT_HEADER_LEN`-byte header (kind, size)
/// followed by its name, and returns the record's length. An `index` past the
/// last entry returns 0. A `buf` too small for the whole record returns
/// `EINVAL` rather than a truncated name.
fn sys_readdir(dir_handle: u64, index: u64, buf_va: usize, len: usize) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");

    let cap = {
        let Ok(idx) = usize::try_from(dir_handle) else {
            return EBADF;
        };
        match proc.caps.lock().get(idx) {
            Some(c) => c,
            None => return EBADF,
        }
    };
    let Resource::Directory(dir) = cap.resource else {
        return EPERM;
    };
    if !cap.rights.contains(Rights::READ) {
        return EPERM;
    }

    let Ok(idx) = usize::try_from(index) else {
        return 0;
    };
    let entry = match dir.readdir(idx) {
        Ok(Some(e)) => e,
        Ok(None) => return 0,
        Err(err) => return fs_err(err),
    };

    let kind = match entry.kind {
        NodeKind::File => DIRENT_FILE,
        NodeKind::Directory => DIRENT_DIR,
    };
    let name = entry.name.as_bytes();
    let record_len = DIRENT_HEADER_LEN + name.len();
    if record_len > len || record_len > MAX_IO_LEN {
        return EINVAL;
    }

    let mut header = [0u8; DIRENT_HEADER_LEN];
    header[..4].copy_from_slice(&kind.to_le_bytes());
    header[4..].copy_from_slice(&entry.size.to_le_bytes());

    let space = proc.address_space.lock();
    if space.copy_to_user(buf_va, &header).is_err()
        || space
            .copy_to_user(buf_va + DIRENT_HEADER_LEN, name)
            .is_err()
    {
        return EFAULT;
    }
    record_len as i64
}

/// `open(dir_handle, name, name_len, rights) -> handle | -errno`
///
/// Looks up `name` in a `Resource::Directory` and puts a new capability for
/// it in the lowest free slot: `Resource::File` for a file,
/// `Resource::Directory` for a subdirectory. The new capability gets exactly
/// `rights`, which must be a subset of the directory's rights, so rights only
/// shrink on the way down the tree.
///
/// `name` is one entry name, not a path: `a/b` and `..` match nothing, so a
/// directory capability reaches its own subtree and nothing above it. Opening
/// needs no READ on the directory, only the rights being asked for: with EXEC
/// alone a process can open a known program by name but cannot list.
fn sys_open(dir_handle: u64, name_va: usize, name_len: usize, rights: u64) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");

    let cap = {
        let Ok(idx) = usize::try_from(dir_handle) else {
            return EBADF;
        };
        match proc.caps.lock().get(idx) {
            Some(c) => c,
            None => return EBADF,
        }
    };
    let Resource::Directory(dir) = cap.resource else {
        return EPERM;
    };
    // Rights is a 32-bit mask; any higher bit cannot be granted.
    let Ok(rights) = u32::try_from(rights) else {
        return EPERM;
    };
    let wanted = Rights::from_bits(rights);
    if !cap.rights.contains(wanted) {
        return EPERM;
    }

    let mut name_buf = [0u8; MAX_NAME_LEN];
    let name = match copy_name_from_user(&proc, name_va, name_len, &mut name_buf, ENOENT) {
        Ok(name) => name,
        Err(errno) => return errno,
    };

    let node = match dir.open(name) {
        Ok(n) => n,
        Err(err) => return fs_err(err),
    };

    let resource = match node {
        Node::File(f) => {
            if wanted.contains(Rights::WRITE) && !f.writable() {
                return EROFS;
            }
            Resource::File(f)
        }
        Node::Directory(d) => {
            if wanted.contains(Rights::WRITE) && !d.writable() {
                return EROFS;
            }
            Resource::Directory(d)
        }
    };
    match proc.caps.lock().insert_free(Capability {
        resource,
        rights: wanted,
    }) {
        Some(handle) => handle as i64,
        None => EMFILE,
    }
}

/// `create(dir_handle, name, name_len, rights) -> file_handle | -errno`
///
/// Creates a new empty regular file `name` inside `dir_handle` and returns a
/// capability handle to it with `rights`. Requires `Resource::Directory` with
/// `Rights::WRITE` and `dir.rights.contains(rights)`. Fails with `EEXIST` if an
/// entry with that name already exists, `EROFS` on read-only directories, and
/// `EINVAL` if `name` is invalid for the underlying filesystem (e.g. non-8.3 on FAT).
fn sys_create(dir_handle: u64, name_va: usize, name_len: usize, rights: u64) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");

    let cap = {
        let Ok(idx) = usize::try_from(dir_handle) else {
            return EBADF;
        };
        match proc.caps.lock().get(idx) {
            Some(c) => c,
            None => return EBADF,
        }
    };
    let Resource::Directory(dir) = cap.resource else {
        return EPERM;
    };
    if !cap.rights.contains(Rights::WRITE) {
        return EPERM;
    }
    let Ok(rights) = u32::try_from(rights) else {
        return EPERM;
    };
    let wanted = Rights::from_bits(rights);
    if !cap.rights.contains(wanted) {
        return EPERM;
    }

    let mut name_buf = [0u8; MAX_NAME_LEN];
    let name = match copy_name_from_user(&proc, name_va, name_len, &mut name_buf, EINVAL) {
        Ok(name) => name,
        Err(errno) => return errno,
    };

    // Reserve a free capability slot first? No: if create succeeds and table is
    // full we could unlink, or check capacity first under lock. Checking slot
    // availability by reserving a placeholder isn't needed if we check and rollback.
    let file = match dir.create_file(name) {
        Ok(f) => f,
        Err(err) => return fs_err(err),
    };

    match proc.caps.lock().insert_free(Capability {
        resource: Resource::File(file),
        rights: wanted,
    }) {
        Some(handle) => handle as i64,
        None => {
            let _ = dir.remove(name);
            EMFILE
        }
    }
}

/// `mkdir(dir_handle, name, name_len) -> 0 | -errno`
///
/// Creates a new empty subdirectory `name` inside `dir_handle`. Requires
/// `Resource::Directory` with `Rights::WRITE`.
fn sys_mkdir(dir_handle: u64, name_va: usize, name_len: usize) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");

    let cap = {
        let Ok(idx) = usize::try_from(dir_handle) else {
            return EBADF;
        };
        match proc.caps.lock().get(idx) {
            Some(c) => c,
            None => return EBADF,
        }
    };
    let Resource::Directory(dir) = cap.resource else {
        return EPERM;
    };
    if !cap.rights.contains(Rights::WRITE) {
        return EPERM;
    }

    let mut name_buf = [0u8; MAX_NAME_LEN];
    let name = match copy_name_from_user(&proc, name_va, name_len, &mut name_buf, EINVAL) {
        Ok(name) => name,
        Err(errno) => return errno,
    };

    match dir.create_dir(name) {
        Ok(()) => 0,
        Err(err) => fs_err(err),
    }
}

/// `unlink(dir_handle, name, name_len) -> 0 | -errno`
///
/// Removes a file or empty subdirectory `name` inside `dir_handle`. Requires
/// `Resource::Directory` with `Rights::WRITE`.
fn sys_unlink(dir_handle: u64, name_va: usize, name_len: usize) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");

    let cap = {
        let Ok(idx) = usize::try_from(dir_handle) else {
            return EBADF;
        };
        match proc.caps.lock().get(idx) {
            Some(c) => c,
            None => return EBADF,
        }
    };
    let Resource::Directory(dir) = cap.resource else {
        return EPERM;
    };
    if !cap.rights.contains(Rights::WRITE) {
        return EPERM;
    }

    let mut name_buf = [0u8; MAX_NAME_LEN];
    let name = match copy_name_from_user(&proc, name_va, name_len, &mut name_buf, EINVAL) {
        Ok(name) => name,
        Err(errno) => return errno,
    };

    match dir.remove(name) {
        Ok(()) => 0,
        Err(err) => fs_err(err),
    }
}

/// `truncate(file_handle, new_size) -> 0 | -errno`
///
/// Resizes a `Resource::File` to `new_size` bytes. Requires `Rights::WRITE`.
fn sys_truncate(file_handle: u64, new_size: u64) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");

    let cap = {
        let Ok(idx) = usize::try_from(file_handle) else {
            return EBADF;
        };
        match proc.caps.lock().get(idx) {
            Some(c) => c,
            None => return EBADF,
        }
    };
    let Resource::File(file) = cap.resource else {
        return EPERM;
    };
    if !cap.rights.contains(Rights::WRITE) {
        return EPERM;
    }
    let Ok(size_u32) = u32::try_from(new_size) else {
        return EINVAL;
    };
    match file.truncate(size_u32) {
        Ok(()) => 0,
        Err(err) => fs_err(err),
    }
}

/// `close(handle) -> 0 | -errno`
///
/// Empties `handle`'s slot so it can be reused. A `Resource::Process` handle
/// is refused with `EPERM`: `process::wait` is the only thing that removes a
/// process's record, so dropping the handle would leak the child's record.
/// Use `SYS_WAIT`, which consumes it.
fn sys_close(handle: u64) -> i64 {
    let proc = sched::current_process().expect("SVC from kernel thread");
    let Ok(idx) = usize::try_from(handle) else {
        return EBADF;
    };
    let mut caps = proc.caps.lock();
    match caps.get(idx) {
        None => EBADF,
        Some(Capability {
            resource: Resource::Process { .. },
            ..
        }) => EPERM,
        Some(_) => {
            caps.remove(idx);
            0
        }
    }
}
