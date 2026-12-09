//! Locks for shared mutable state.

use crate::arch::daif::{self, SavedDaif};
use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

/// A mutual-exclusion lock that waits by spinning, and masks IRQs on this
/// core while it is held.
///
/// The masking is what makes it safe to take the same lock in an interrupt
/// handler. Without it, an IRQ could arrive while this core holds the lock,
/// and the handler would spin forever waiting for a lock that only the code
/// it interrupted can release. Synchronous exceptions cannot be masked, so
/// their handlers still must not take a lock (see AGENTS.md).
pub struct SpinLock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: the lock gives one holder at a time access to `value`, so sharing
// the lock between cores is sound whenever `T` may be moved between them.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Masks IRQs, waits until the lock is free and takes it. Returns a guard
    /// that releases the lock and restores the IRQ mask when dropped.
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        // Mask first, so no interrupt can arrive between taking the lock and
        // the handler wanting it.
        let saved_daif = daif::save_and_mask_irq();
        // Acquire: once we hold the lock, we see everything the previous
        // holder wrote before releasing it.
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Wait with plain loads until the lock looks free, rather than
            // retrying the read-modify-write in a tight loop.
            while self.locked.load(Ordering::Relaxed) {
                spin_loop();
            }
        }
        SpinLockGuard {
            lock: self,
            saved_daif,
            _marker: PhantomData,
        }
    }
}

/// Access to a `SpinLock`'s value while the lock is held.
pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    /// This core's IRQ mask from before `lock`, restored on drop.
    saved_daif: SavedDaif,
    // `&mut T`: the guard gives exclusive access to the value. `*const ()`
    // makes the guard !Send: dropping it on another core would restore that
    // core's IRQ mask from this core's saved state.
    _marker: PhantomData<(&'a mut T, *const ())>,
}

// SAFETY: sharing a guard between cores only hands out `&T`, which is fine
// when `T: Sync`. (The `*const ()` marker removed this impl along with Send.)
unsafe impl<T: Sync> Sync for SpinLockGuard<'_, T> {}

impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: a guard exists only while its lock is held, so no other
        // reference to the value exists.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`; `&mut self` makes this the only access.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        // Release: our writes to the value are visible to the next holder
        // before it can see the lock as free.
        self.lock.locked.store(false, Ordering::Release);
        // Only then let interrupts back in.
        daif::restore(self.saved_daif);
    }
}
