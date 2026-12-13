//! A kernel thread: its saved registers, its stack, and its state.

use crate::process::Process;
use alloc::alloc::{Layout, alloc, dealloc};
use alloc::borrow::Cow;
use alloc::sync::Arc;
use core::mem::offset_of;
use core::sync::atomic::Ordering;

/// The registers `context_switch` (arch/switch.S) saves for a thread that is
/// not running: the callee-saved ones, which survive a function call. The
/// assembly takes its offsets from this struct (see arch/mod.rs).
#[repr(C)]
#[derive(Default)]
pub struct Context {
    /// x19 to x28.
    pub x19_x28: [u64; 10],
    /// x29, the frame pointer.
    pub fp: u64,
    /// x30, the link register: where `context_switch` returns to when it
    /// switches to this thread.
    pub lr: u64,
    pub sp: u64,
}

// switch.S saves fp and lr with one STP, so they must be adjacent.
const _: () = {
    assert!(offset_of!(Context, lr) == offset_of!(Context, fp) + 8);
    assert!(size_of::<Context>() == 13 * 8);
};

/// Size of each thread's stack. It also holds the trap frames of interrupts
/// taken while the thread runs.
pub const STACK_SIZE: usize = 16 << 10;

/// Written at the lowest address of every thread stack. If it changes, the
/// stack has overflowed into it (and possibly beyond). Checked when the
/// thread is switched out; there is no guard page to catch it at once.
const STACK_CANARY: u64 = 0x5ca1_ab1e_dead_beef;

/// A thread's stack, on the heap.
pub struct Stack {
    bottom: *mut u8,
}

/// Stacks grow down; SP must stay 16-byte aligned.
const STACK_LAYOUT: Layout = match Layout::from_size_align(STACK_SIZE, 16) {
    Ok(layout) => layout,
    Err(_) => panic!("bad stack layout"),
};

impl Stack {
    /// A fresh 16 KiB stack, or None if the kernel heap has no room for one.
    pub fn new() -> Option<Self> {
        // SAFETY: STACK_LAYOUT has a non-zero size.
        let bottom = unsafe { alloc(STACK_LAYOUT) };
        if bottom.is_null() {
            return None;
        }
        // SAFETY: the allocation is ours and 16-byte aligned.
        unsafe { (bottom as *mut u64).write(STACK_CANARY) };
        Some(Self { bottom })
    }

    /// The initial stack pointer: one past the highest byte.
    pub fn top(&self) -> usize {
        self.bottom as usize + STACK_SIZE
    }

    /// Whether the canary at the bottom is still intact.
    pub fn canary_intact(&self) -> bool {
        // SAFETY: the stack is ours until dropped; volatile, because the
        // overflow that would change it is invisible to the compiler.
        unsafe { (self.bottom as *const u64).read_volatile() == STACK_CANARY }
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with the same layout, and a stack is only
        // dropped once its thread can never run again.
        unsafe { dealloc(self.bottom, STACK_LAYOUT) }
    }
}

// SAFETY: a stack is plain memory owned by one thread record; moving the
// record between cores' run queues moves the ownership with it.
unsafe impl Send for Stack {}

pub type ThreadId = usize;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// Waiting in the run queue.
    Ready,
    Running,
    /// Waiting for the tick counter to reach `until`.
    Sleeping {
        until: u64,
    },
    /// Finished. Its stack is freed once another thread runs.
    Exited,
}

pub struct Thread {
    pub id: ThreadId,
    pub name: Cow<'static, str>,
    pub state: State,
    pub context: Context,
    /// None for the boot thread, which runs on the boot stack from linker.ld.
    pub stack: Option<Stack>,
    /// Some for an EL0 user process thread; None for kernel threads.
    pub process: Option<Arc<Process>>,
}

impl Drop for Thread {
    fn drop(&mut self) {
        // Gives back this record's place under sched::MAX_THREADS.
        super::THREADS.fetch_sub(1, Ordering::Relaxed);
    }
}
