//! Poison-tolerant locking and the debug-checked lock hierarchy used by `AppState`.

use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};

/// Locks `mutex`, recovering the data if a previous holder panicked.
pub fn lock_unpoisoned<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A mutex tagged with its tier in the lock hierarchy.
///
/// A thread may only acquire a tier strictly greater than every tier it already holds, so two
/// locks of the same tier can never be nested. Debug builds check this and panic on violation;
/// release builds compile to a plain `std::sync::Mutex`.
pub struct TieredMutex<const TIER: u8, T: ?Sized>(Mutex<T>);

pub struct TieredGuard<'a, const TIER: u8, T: ?Sized>(MutexGuard<'a, T>);

impl<const TIER: u8, T> TieredMutex<TIER, T> {
    pub const fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }
}

impl<const TIER: u8, T: Default> Default for TieredMutex<TIER, T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<const TIER: u8, T: ?Sized> TieredMutex<TIER, T> {
    pub fn lock(&self) -> TieredGuard<'_, TIER, T> {
        #[cfg(debug_assertions)]
        held::check(TIER);
        let guard = lock_unpoisoned(&self.0);
        #[cfg(debug_assertions)]
        held::push(TIER);
        TieredGuard(guard)
    }

    /// Returns `None` only when another thread holds the lock.
    pub fn try_lock(&self) -> Option<TieredGuard<'_, TIER, T>> {
        #[cfg(debug_assertions)]
        held::check(TIER);
        let guard = match self.0.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        #[cfg(debug_assertions)]
        held::push(TIER);
        Some(TieredGuard(guard))
    }

    /// The untracked mutex, for library code that locks it itself (`nexory_core` move gate).
    pub fn raw(&self) -> &Mutex<T> {
        &self.0
    }
}

impl<const TIER: u8, T: ?Sized> Deref for TieredGuard<'_, TIER, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<const TIER: u8, T: ?Sized> DerefMut for TieredGuard<'_, TIER, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

#[cfg(debug_assertions)]
impl<const TIER: u8, T: ?Sized> Drop for TieredGuard<'_, TIER, T> {
    fn drop(&mut self) {
        held::pop(TIER);
    }
}

#[cfg(debug_assertions)]
mod held {
    use std::cell::RefCell;

    thread_local! {
        static HELD: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    pub fn check(tier: u8) {
        let top = HELD.with_borrow(|held| held.last().copied());
        if let Some(top) = top
            && tier <= top
        {
            panic!("Lock hierarchy violation: acquiring tier {tier} while holding tier {top}");
        }
    }

    pub fn push(tier: u8) {
        HELD.with_borrow_mut(|held| held.push(tier));
    }

    // Guards may drop out of order; tiers are unique on the stack, so remove by value.
    pub fn pop(tier: u8) {
        let _ = HELD.try_with(|held| {
            let mut held = held.borrow_mut();
            if let Some(index) = held.iter().rposition(|&held| held == tier) {
                held.remove(index);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascending_tiers_and_out_of_order_release_are_allowed() {
        let (a, b, c) = (
            TieredMutex::<1, ()>::new(()),
            TieredMutex::<2, ()>::new(()),
            TieredMutex::<4, u8>::new(0),
        );
        let outer = a.lock();
        let middle = b.lock();
        *c.lock() += 1;
        drop(outer);
        drop(middle);
        // Everything was released, so the lowest tier is available again.
        let _again = a.lock();
        assert_eq!(*c.lock(), 1);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "acquiring tier 2 while holding tier 3")]
    fn descending_tiers_panic() {
        let (low, high) = (TieredMutex::<2, ()>::new(()), TieredMutex::<3, ()>::new(()));
        let _high = high.lock();
        let _low = low.lock();
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "acquiring tier 4 while holding tier 4")]
    fn same_tier_nesting_panics() {
        let (a, b) = (TieredMutex::<4, ()>::new(()), TieredMutex::<4, ()>::new(()));
        let _a = a.lock();
        let _b = b.try_lock();
    }

    #[test]
    fn poisoned_lock_recovers_data() {
        let mutex = std::sync::Arc::new(TieredMutex::<3, u32>::new(7));
        let poisoner = mutex.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock();
            panic!("poison");
        })
        .join();
        assert!(mutex.raw().is_poisoned());
        assert_eq!(*mutex.lock(), 7);
        assert!(mutex.try_lock().is_some());
        assert_eq!(*lock_unpoisoned(mutex.raw()), 7);
    }
}
