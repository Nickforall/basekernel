//! System calls: the EL0-to-EL1 boundary invoked via `svc #0`.
//!
//! ABI (matching standard AArch64 convention):
//! - Syscall number in `x8`.
//! - Arguments in `x0`..`x5`.
//! - Signed return value in `x0` (`>= 0` on success, negative errno on error).
//! - All other registers (`x1`..`x30`, `SP_EL0`, `SPSR_EL1`) are preserved.

use crate::arch::trap::TrapFrame;
use crate::console;
use crate::process::{self, Resource, Rights};
use crate::sched;

// Syscall numbers. Passed to src/user/programs.S as `global_asm!` constants so
// assembly and Rust share one definition.
pub const SYS_WRITE: u64 = 0;
pub const SYS_EXIT: u64 = 1;
pub const SYS_YIELD: u64 = 2;
pub const SYS_GETPID: u64 = 3;
pub const SYS_SLEEP: u64 = 4;

// Negative error codes returned in x0.
pub const EPERM: i64 = -1;
pub const EBADF: i64 = -9;
pub const EFAULT: i64 = -14;
pub const EINVAL: i64 = -22;
pub const ENOSYS: i64 = -38;

/// Maximum bytes accepted by a single `SYS_WRITE` call. Bounds kernel stack
/// work and prevents a process from monopolizing the console in one call.
const MAX_WRITE_LEN: usize = 4096;

/// Dispatches an `svc #0` from EL0, updating `frame.x[0]` with the result
/// (unless the syscall is `exit`, which never returns).
///
/// Called with IRQs unmasked so syscalls may lock, yield, sleep, or exit.
pub fn dispatch(frame: &mut TrapFrame) {
    let num = frame.x[8];
    let [a0, a1, a2] = [frame.x[0], frame.x[1], frame.x[2]];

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

    if len > MAX_WRITE_LEN {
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
