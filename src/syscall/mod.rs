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
use crate::process::{self, Capability, CapabilityTable, ExitStatus, MAX_CAPS, Resource, Rights};
use crate::sched;

// Syscall numbers. Passed to src/user/programs.S and mirrored in user/wasmrt.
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

// Negative error codes returned in x0.
pub const EPERM: i64 = -1;
pub const EBADF: i64 = -9;
pub const ENOMEM: i64 = -12;
pub const EFAULT: i64 = -14;
pub const EINVAL: i64 = -22;
pub const EMFILE: i64 = -24;
pub const ENOSYS: i64 = -38;

/// Maximum bytes accepted by a single `SYS_WRITE` or `SYS_READ` call. Bounds
/// kernel stack work and prevents a process from monopolizing the CPU.
const MAX_IO_LEN: usize = 4096;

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
        _ => {
            frame.x[0] = ENOSYS as u64;
        }
    }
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

    if cap.resource != Resource::Console || !cap.rights.contains(Rights::WRITE) {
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
/// checks EL0 write permissions on every page).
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
        Resource::File { data, .. } => {
            let slice = data.get(offset..).unwrap_or(&[]);
            let to_copy = slice.len().min(len);
            if proc
                .address_space
                .lock()
                .copy_to_user(buf_va, &slice[..to_copy])
                .is_err()
            {
                return EFAULT;
            }
            to_copy as i64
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

/// One delegated capability entry passed from EL0 to `SYS_SPAWN`.
/// Layout: `[child_slot: u32, parent_handle: u32, rights_mask: u32]` (12 bytes).
const CAP_SPEC_SIZE: usize = 12;

/// `spawn(file_handle, cap_specs_ptr, cap_count) -> child_proc_handle | -errno`
///
/// Spawns a new isolated EL0 WASM process running the `.wasm` bytes referenced
/// by `file_handle` (requires `Resource::File` + `Rights::EXEC`). Only the
/// capabilities explicitly listed in `cap_specs_ptr` are delegated to the
/// child, and their rights are attenuated by `rights_mask`.
fn sys_spawn(file_handle: u64, specs_va: usize, cap_count: usize) -> i64 {
    if cap_count > MAX_CAPS {
        return EINVAL;
    }
    let proc = sched::current_process().expect("SVC from kernel thread");

    let (name, wasm_bytes) = {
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
            Resource::File { name, data } => (name, data),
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
            child_caps.insert_at(
                child_slot,
                Capability {
                    resource: parent_cap.resource,
                    rights: parent_cap.rights.intersect(rights_mask),
                },
            );
        }
    }

    // Reserve a slot for the child's wait handle before spawning so a full
    // table returns EMFILE without creating an orphan process.
    let Some(proc_handle) = proc.caps.lock().insert_free(Capability {
        resource: Resource::Process { pid: 0 },
        rights: Rights::WAIT,
    }) else {
        return EMFILE;
    };

    let Ok(child_pid) = process::spawn_wasm(name, wasm_bytes, child_caps) else {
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

    // Drop the Arc<Process> before blocking? Not needed since `wait` returns,
    // and no locks are held here.
    match process::wait(child_pid) {
        ExitStatus::Exited(code) => code & 0xff,
        ExitStatus::Killed { esr, .. } => 256 + (((esr >> 26) & 0x3f) as i64),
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
