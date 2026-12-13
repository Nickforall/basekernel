//! Kernel threads and a round-robin scheduler, preemptive at every timer
//! tick.
//!
//! Every thread is in exactly one place: running (`current`), waiting to run
//! (`ready`, first in first out), asleep (`sleeping`), or exited and waiting
//! for its stack to be freed (`exited`). The idle thread is kept apart and
//! runs only when nothing else can.
//!
//! A switch happens in three ways:
//! - a thread gives up the CPU: `yield_now`, `sleep_until`, `exit`;
//! - the timer tick preempts it: `on_tick`, from the IRQ handler;
//! - a new thread starts: its first switch lands in `thread_start`.
//!
//! No lock is held across a switch. Taking any SpinLock masks IRQs, so a
//! thread can never be preempted while it holds one; and a thread that holds
//! one must not yield or sleep (`assert_can_block` checks). With one core,
//! that is all the exclusion the scheduler needs. With several cores, another
//! core could pick up the old thread between the lock being dropped and
//! `context_switch` saving its registers, so SMP will need a handover.

pub mod thread;

use crate::arch::{self, daif};
use crate::drivers::timer;
use crate::mm::{self, paging};
use crate::process::{Pid, Process};
use crate::sync::SpinLock;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::mem;
use core::sync::atomic::{AtomicUsize, Ordering};
use thread::{Context, Stack, State, Thread, ThreadId};

unsafe extern "C" {
    /// In arch/switch.S.
    fn context_switch(old: *mut Context, new: *const Context);
    /// In arch/switch.S. Never called directly: its address goes in a new
    /// thread's saved link register.
    fn thread_trampoline();
}

/// What a new thread runs. Boxed when passed through `thread_trampoline`
/// (which carries one pointer in `x19`).
enum Start {
    /// A kernel thread closure.
    Kernel(Box<dyn FnOnce() + Send>),
    /// A user process entering EL0 via `arch::enter_user`.
    User { pc: u64, sp: u64, arg0: u64 },
}

/// Threads are boxed so that a thread record never moves, only the pointer
/// to it: `prepare_switch` hands raw pointers into the records to
/// `context_switch`, and moves between queues stay cheap.
#[expect(clippy::vec_box, reason = "thread records must stay put; see above")]
struct Scheduler {
    /// The thread on the CPU. None until `init`.
    current: Option<Box<Thread>>,
    ready: VecDeque<Box<Thread>>,
    sleeping: Vec<Box<Thread>>,
    idle: Option<Box<Thread>>,
    idle_id: ThreadId,
    /// A thread cannot free the stack it is running on, so an exited thread
    /// waits here until the next thread runs and frees it (`finish_switch`).
    exited: Vec<Box<Thread>>,
    switches: u64,
    preemptions: u64,
}

static SCHEDULER: SpinLock<Scheduler> = SpinLock::new(Scheduler {
    current: None,
    ready: VecDeque::new(),
    sleeping: Vec::new(),
    idle: None,
    idle_id: 0,
    exited: Vec::new(),
    switches: 0,
    preemptions: 0,
});

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

/// How many thread records may exist before `spawn_user` refuses. Each
/// thread has a 16 KiB stack on the 4 MiB kernel heap. Without a limit, a
/// process tree that keeps spawning fills the heap, and the next allocation
/// anywhere in the kernel aborts EL1. 64 stacks take 1 MiB. Kernel threads
/// count towards the limit but are never refused: the kernel decides how
/// many it makes.
pub const MAX_THREADS: usize = 64;

/// Thread records that exist now, including exited ones whose stacks are
/// not freed yet. Raised when a record is made (`init`, `new_thread`) and
/// lowered when one is dropped (`Thread`'s `Drop`, in thread.rs).
static THREADS: AtomicUsize = AtomicUsize::new(0);

/// Turns the code running now (kmain, on the boot stack) into thread 0,
/// "boot", and creates the idle thread. Call after the heap is set up and
/// before the timer starts ticking.
pub fn init() {
    THREADS.fetch_add(1, Ordering::Relaxed);
    let boot = Box::new(Thread {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        name: "boot",
        state: State::Running,
        // Filled in by the first switch away from it.
        context: Context::default(),
        stack: None,
        process: None,
    });
    let idle = new_thread(
        "idle",
        Start::Kernel(Box::new(|| {
            loop {
                daif::wait_for_interrupt()
            }
        })),
        None,
        usize::MAX,
    )
    .expect("making the idle thread");

    let mut s = SCHEDULER.lock();
    assert!(s.current.is_none(), "sched::init called twice");
    s.current = Some(boot);
    s.idle_id = idle.id;
    s.idle = Some(idle);
}

/// Starts a new kernel thread running `f`. It runs once the scheduler gets to
/// it; when `f` returns, the thread exits. Panics if the heap has no room
/// for its stack: only the kernel makes kernel threads.
#[cfg(feature = "selftest")]
pub fn spawn<F: FnOnce() + Send + 'static>(name: &'static str, f: F) -> ThreadId {
    let thread = new_thread(name, Start::Kernel(Box::new(f)), None, usize::MAX)
        .expect("making a kernel thread");
    let id = thread.id;
    SCHEDULER.lock().ready.push_back(thread);
    id
}

/// Starts a new thread for an EL0 user process, entering EL0 at `(pc, sp)`
/// with `x0 = arg0` on its first switch-in. Fails once `MAX_THREADS` thread
/// records exist, or if the heap has no room for the stack, so that
/// `SYS_SPAWN` can return `ENOMEM`. On failure `process` is dropped.
pub fn spawn_user(
    name: &'static str,
    process: Arc<Process>,
    pc: u64,
    sp: u64,
    arg0: u64,
) -> Result<ThreadId, &'static str> {
    let thread = new_thread(
        name,
        Start::User { pc, sp, arg0 },
        Some(process),
        MAX_THREADS,
    )?;
    let id = thread.id;
    SCHEDULER.lock().ready.push_back(thread);
    Ok(id)
}

/// How many thread records exist now, including exited ones whose stacks
/// are not freed yet.
#[cfg(feature = "selftest")]
pub fn thread_count() -> usize {
    THREADS.load(Ordering::Relaxed)
}

/// Returns a handle to the currently running thread's `Process`, or `None` if
/// the current thread is a kernel thread.
pub fn current_process() -> Option<Arc<Process>> {
    SCHEDULER
        .lock()
        .current
        .as_ref()
        .and_then(|t| t.process.as_ref().map(Arc::clone))
}

/// Returns the PID of the currently running user process, or `None` for a
/// kernel thread. Does not clone the `Arc`, so it is safe to call right before
/// `sched::exit()`.
pub fn current_pid() -> Option<Pid> {
    SCHEDULER
        .lock()
        .current
        .as_ref()
        .and_then(|t| t.process.as_ref().map(|p| p.pid))
}

/// Returns `(pid, name)` of the currently running user process.
pub fn current_process_info() -> Option<(Pid, &'static str)> {
    SCHEDULER
        .lock()
        .current
        .as_ref()
        .and_then(|t| t.process.as_ref().map(|p| (p.pid, p.name)))
}

/// A Ready thread whose first switch-in starts `start` on a fresh stack.
/// Fails if `limit` thread records already exist or the heap has no room
/// for the stack.
fn new_thread(
    name: &'static str,
    start: Start,
    process: Option<Arc<Process>>,
    limit: usize,
) -> Result<Box<Thread>, &'static str> {
    // Check and count in one atomic step, so that two spawns racing for the
    // last slot cannot both get it.
    THREADS
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < limit).then_some(n + 1)
        })
        .map_err(|_| "thread limit reached")?;
    let Some(stack) = Stack::new() else {
        THREADS.fetch_sub(1, Ordering::Relaxed);
        return Err("no kernel heap for a thread stack");
    };
    let mut context = Context::default();
    // context_switch "returns" to thread_trampoline with this context's
    // registers; the trampoline hands x19 to thread_start.
    context.x19_x28[0] = Box::into_raw(Box::new(start)) as u64;
    context.lr = thread_trampoline as unsafe extern "C" fn() as usize as u64;
    context.fp = 0;
    context.sp = stack.top() as u64;
    Ok(Box::new(Thread {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        name,
        state: State::Ready,
        context,
        stack: Some(stack),
        process,
    }))
}

/// A new thread's first Rust code, called by thread_trampoline (switch.S).
#[unsafe(no_mangle)]
extern "C" fn thread_start(start: *mut Start) -> ! {
    // We got here through context_switch, like any other switch-in, so the
    // same cleanup applies.
    finish_switch();
    // SAFETY: new_thread made this pointer with Box::into_raw, and only this
    // thread receives it, once. Unbox it *before* entering user mode so the
    // heap allocation is freed even though `enter_user` never returns.
    let start = unsafe { *Box::from_raw(start) };
    match start {
        Start::Kernel(entry) => {
            // Kernel threads run with IRQs unmasked; the switch here happened
            // with them masked.
            daif::unmask_irq();
            entry();
            exit()
        }
        Start::User { pc, sp, arg0 } => {
            let kernel_stack_top = SCHEDULER
                .lock()
                .current
                .as_ref()
                .and_then(|t| t.stack.as_ref())
                .expect("user thread has no kernel stack")
                .top() as u64;
            // SAFETY: `switch_away` already loaded this process's TTBR0_EL1,
            // `sp` and `kernel_stack_top` are 16-byte aligned, and every heap
            // allocation owned by `thread_start` has already been freed.
            unsafe { arch::enter_user(pc, sp, arg0, kernel_stack_top) }
        }
    }
}

/// Gives up the CPU to the next ready thread, if there is one. This thread
/// goes to the back of the queue.
pub fn yield_now() {
    assert_can_block("yield_now");
    switch_away(State::Ready, false);
}

/// Sleeps until the tick counter reaches `tick`. Wakes within one tick of
/// that, at the timer interrupt; returns at once if it is already there.
pub fn sleep_until(tick: u64) {
    assert_can_block("sleep");
    switch_away(State::Sleeping { until: tick }, false);
}

/// Sleeps for `ticks` timer ticks (each 1 / TICK_HZ seconds).
pub fn sleep_ticks(ticks: u64) {
    sleep_until(timer::ticks() + ticks);
}

/// Ends the running thread.
pub fn exit() -> ! {
    assert_can_block("exit");
    switch_away(State::Exited, false);
    unreachable!("an exited thread was switched back in");
}

/// Waits until thread `id` has exited, checking once a tick.
pub fn join(id: ThreadId) {
    loop {
        let alive = {
            let s = SCHEDULER.lock();
            let current = s.current.as_ref().expect("scheduler not initialized");
            assert!(current.id != id, "a thread cannot join itself");
            s.ready.iter().chain(&s.sleeping).any(|t| t.id == id)
        };
        if !alive {
            return;
        }
        sleep_ticks(1);
    }
}

/// How many times the scheduler has switched threads, and how many of those
/// switches were preemptions.
#[cfg(feature = "selftest")]
pub fn stats() -> (u64, u64) {
    let s = SCHEDULER.lock();
    (s.switches, s.preemptions)
}

/// Called from the IRQ handler after each timer tick, once the GIC has been
/// told the interrupt is done. Wakes the sleepers whose time has come, then
/// preempts the running thread in favour of the next ready one: every thread
/// runs for at most one tick at a time.
pub fn on_tick() {
    let now = timer::ticks();
    {
        let mut guard = SCHEDULER.lock();
        let s = &mut *guard;
        if s.current.is_none() {
            return; // before init
        }
        let due =
            |t: &mut Box<Thread>| matches!(t.state, State::Sleeping { until } if until <= now);
        for mut thread in s.sleeping.extract_if(.., due) {
            thread.state = State::Ready;
            s.ready.push_back(thread);
        }
    }
    switch_away(State::Ready, true);
}

/// Panics if the caller would block while holding a lock or from an
/// interrupt handler. Both run with IRQs masked, and on one core both would
/// hang: the lock's holder could never be switched back in to release it.
fn assert_can_block(what: &str) {
    assert!(
        !daif::irqs_masked(),
        "{what} with IRQs masked: holding a lock, or in an interrupt handler?"
    );
}

/// Takes the running thread off the CPU, leaving it in `state`, and switches
/// to the next thread. Returns when this thread is switched back in, or at
/// once if there is nothing else to run and `state` is Ready.
fn switch_away(state: State, preempting: bool) {
    // IRQs stay masked from here until this thread is switched back in. The
    // lock is dropped before the switch (see the module comment).
    let saved = daif::save_and_mask_irq();
    let contexts = SCHEDULER.lock().prepare_switch(state, preempting);
    if let Some((old, new, new_ttbr0)) = contexts {
        if let Some(ttbr0) = new_ttbr0 {
            // SAFETY: `ttbr0` belongs to `new`'s live AddressSpace (or the
            // kernel's permanent empty table). Switching before `context_switch`
            // guarantees that if `old` exited, TTBR0_EL1 no longer points to
            // `old`'s tables when `finish_switch` frees them.
            unsafe { paging::set_user_tables(ttbr0) };
        }
        // SAFETY: both point into thread records that prepare_switch just
        // filed, which stay allocated: the old one at least until the next
        // thread has started running (finish_switch). IRQs are masked, and
        // this is the only core, so nothing touches either until the switch
        // is complete. `new` was saved by an earlier context_switch or set up
        // by new_thread.
        unsafe { context_switch(old, new) };
        finish_switch();
    }
    daif::restore(saved);
}

/// The TTBR0_EL1 value for `thread`: its process's tables and ASID, or the
/// kernel's empty table (ASID 0) for kernel threads.
fn thread_ttbr0(thread: &Thread) -> u64 {
    thread
        .process
        .as_ref()
        .map_or_else(mm::empty_ttbr0, |p| p.ttbr0)
}

impl Scheduler {
    /// Files the running thread under `state`, makes the next thread
    /// current, and returns where to save the old thread's registers, load
    /// the new one's, and (if changing address spaces) the new TTBR0_EL1.
    /// None means no switch: nothing else is ready and the running thread
    /// can go on.
    fn prepare_switch(
        &mut self,
        mut state: State,
        preempting: bool,
    ) -> Option<(*mut Context, *const Context, Option<u64>)> {
        // Checked on every call, switch or not, so an overflow shows up at
        // the latest by the next tick.
        let current = self.current.as_ref().expect("scheduler not initialized");
        if let Some(stack) = &current.stack {
            assert!(
                stack.canary_intact(),
                "thread {} ({}) overflowed its stack",
                current.id,
                current.name
            );
        }

        if let State::Sleeping { until } = state
            && until <= timer::ticks()
        {
            state = State::Ready; // nothing to sleep for
        }
        let next = match self.ready.pop_front() {
            Some(next) => next,
            None if state == State::Ready => return None,
            None => self.idle.take().expect("no idle thread to switch to"),
        };

        let mut old = self.current.take().unwrap();
        let old_ttbr0 = thread_ttbr0(&old);
        let next_ttbr0 = thread_ttbr0(&next);
        let new_ttbr0 = (next_ttbr0 != old_ttbr0).then_some(next_ttbr0);

        old.state = state;
        let old_context: *mut Context = match state {
            State::Ready if old.id == self.idle_id => &raw mut self.idle.insert(old).context,
            State::Ready => {
                self.ready.push_back(old);
                &raw mut self.ready.back_mut().unwrap().context
            }
            State::Sleeping { .. } => {
                self.sleeping.push(old);
                &raw mut self.sleeping.last_mut().unwrap().context
            }
            State::Exited => {
                self.exited.push(old);
                &raw mut self.exited.last_mut().unwrap().context
            }
            State::Running => unreachable!("switching away into Running"),
        };

        let mut next = next;
        next.state = State::Running;
        let new_context = &raw const self.current.insert(next).context;
        self.switches += 1;
        if preempting {
            self.preemptions += 1;
        }
        Some((old_context, new_context, new_ttbr0))
    }
}

/// The first thing a thread does after being switched in: free the threads
/// that have exited. Their stacks are no longer in use, since the CPU is on
/// this thread's stack. Freed outside the scheduler lock.
fn finish_switch() {
    let exited = mem::take(&mut SCHEDULER.lock().exited);
    drop(exited);
}
