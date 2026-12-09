// Shared tiny no_std SDK included by every M7a `.wasm` application.

pub const CAP_CONSOLE_OUT: u32 = 1;

pub const RIGHT_READ: u32 = 1 << 0;
pub const RIGHT_WRITE: u32 = 1 << 1;
pub const RIGHT_EXEC: u32 = 1 << 2;
pub const RIGHT_WAIT: u32 = 1 << 3;

pub const EPERM: i32 = -1;
pub const EBADF: i32 = -9;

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
    pub fn wait(proc_handle: u32) -> i32;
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

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // SAFETY: exits the WASM process immediately with code 99.
    unsafe { exit(99) }
}
