//! Typed access to memory-mapped device registers.

use core::ptr::{read_volatile, write_volatile};

/// One device register holding a `T`, at a fixed address.
///
/// Every access is volatile: the compiler emits exactly one load or store per
/// call, in program order with other volatile accesses, and never merges,
/// caches or drops it. That matters because reading or writing a device
/// register can have effects, such as sending a character.
#[derive(Clone, Copy)]
pub struct Reg<T> {
    ptr: *mut T,
}

impl<T: Copy> Reg<T> {
    /// # Safety
    /// `addr` must be the address of a device register of type `T`, aligned
    /// for `T`, that stays valid for volatile reads and writes while this
    /// `Reg` is used.
    pub unsafe fn new(addr: usize) -> Self {
        Self {
            ptr: addr as *mut T,
        }
    }

    pub fn read(self) -> T {
        // SAFETY: `new`'s contract makes `ptr` a valid, aligned register.
        unsafe { read_volatile(self.ptr) }
    }

    pub fn write(self, value: T) {
        // SAFETY: `new`'s contract makes `ptr` a valid, aligned register.
        unsafe { write_volatile(self.ptr, value) }
    }
}
