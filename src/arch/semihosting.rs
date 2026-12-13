//! Semihosting: asking QEMU, the "host", to do something for us.
//!
//! The kernel executes `HLT #0xF000`. With `-semihosting`, QEMU catches that
//! instruction and performs the operation numbered in `w0`, with the
//! parameter (usually a pointer to a block of 64-bit words) in `x1`, and puts
//! the result in `x0`. The protocol is Arm's "Semihosting for AArch32 and
//! AArch64" specification.
//!
//! Without `-semihosting`, `HLT` is an undefined instruction. Until M2 there
//! is no exception handler to report it, so the kernel hangs.

use core::arch::naked_asm;

/// SYS_GET_CMDLINE: copy the command line into a buffer.
#[cfg(feature = "selftest")]
const SYS_GET_CMDLINE: u32 = 0x15;
/// SYS_EXIT: stop the program, here QEMU itself.
const SYS_EXIT: u32 = 0x18;
/// The SYS_EXIT reason for "the program finished". With this reason QEMU exits
/// with the subcode that follows it as its exit status.
const ADP_STOPPED_APPLICATION_EXIT: u64 = 0x20026;

/// Makes semihosting call `op` with parameter block `block`, and returns what
/// the host put in `x0`.
///
/// The AArch64 calling convention already puts the first argument in `x0` and
/// the second in `x1`, exactly where semihosting expects them, so the stub is
/// the trap instruction and a return.
///
/// Expects: `w0` = operation, `x1` = parameter block.
/// Clobbers: nothing beyond what the host writes back.  Returns: `x0`.
///
/// # Safety
/// `block` must point to the parameter block that `op` expects, valid for
/// everything the host reads and writes through it.
#[unsafe(naked)]
unsafe extern "C" fn call(op: u32, block: *mut u64) -> i64 {
    naked_asm!(
        "hlt #0xf000", // trap to QEMU: it performs operation w0, result in x0
        "ret",
    )
}

/// Ends QEMU with exit status `code`. Never returns.
pub fn exit(code: u32) -> ! {
    // SYS_EXIT's block is [reason, subcode].
    let mut block = [ADP_STOPPED_APPLICATION_EXIT, code as u64];
    // SAFETY: SYS_EXIT reads two words from `block`, which holds exactly two.
    unsafe {
        call(SYS_EXIT, block.as_mut_ptr());
    }
    // QEMU has exited by now; nothing below runs.
    loop {
        core::hint::spin_loop();
    }
}

/// Copies the command line into `buf` and returns it. QEMU builds it from the
/// kernel path followed by the `-append` text. Returns `None` if it does not
/// fit or QEMU reports an error.
#[cfg(feature = "selftest")]
pub fn command_line(buf: &mut [u8]) -> Option<&str> {
    // SYS_GET_CMDLINE's block is [buffer address, buffer size]. QEMU writes
    // the string and a terminating NUL, then replaces the size with the
    // string's length.
    let mut block = [buf.as_mut_ptr() as u64, buf.len() as u64];
    // SAFETY: the block describes `buf`, which is valid for `buf.len()` bytes
    // of writes, and QEMU refuses rather than write more than that.
    let result = unsafe { call(SYS_GET_CMDLINE, block.as_mut_ptr()) };
    if result != 0 {
        return None;
    }
    let len = (block[1] as usize).min(buf.len());
    core::str::from_utf8(&buf[..len]).ok()
}
