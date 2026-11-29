//! Poison-tolerant acquisition for std locks.
//!
//! A std [`Mutex`]/[`RwLock`] is poisoned when a holder panics with the guard held, and every
//! later `.lock().unwrap()` then panics too. In the long-lived processes (the daemon supervisor,
//! session workers, the kernel manager) one bad turn would cascade into an outage. The guarded
//! values here are maps, queues and bookkeeping that every critical section leaves valid between
//! statements, so the right default is to keep serving: these methods recover the guard through
//! [`PoisonError::into_inner`] instead of panicking.
//!
//! The rule `pa-lock-unwrap-outside-tests` in `.prime/rules/locks.yaml` (`prime-agent rules
//! check`) flags new `.lock()/.read()/.write()` + `unwrap`/`expect` sites in product code.

use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Poison-tolerant [`Mutex::lock`]. Implementations block like `lock` and return the guard even
/// when a previous holder panicked; they never panic on poisoning.
pub trait MutexExt<T: ?Sized> {
    /// Acquire the mutex, recovering the guard from a poisoned lock.
    fn lock_or_recover(&self) -> MutexGuard<'_, T>;
}

impl<T: ?Sized> MutexExt<T> for Mutex<T> {
    fn lock_or_recover(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Poison-tolerant [`RwLock::read`]/[`RwLock::write`]. Implementations block like the std
/// methods and return the guard even when a previous writer panicked; they never panic on
/// poisoning.
pub trait RwLockExt<T: ?Sized> {
    /// Acquire shared read access, recovering the guard from a poisoned lock.
    fn read_or_recover(&self) -> RwLockReadGuard<'_, T>;
    /// Acquire exclusive write access, recovering the guard from a poisoned lock.
    fn write_or_recover(&self) -> RwLockWriteGuard<'_, T>;
}

impl<T: ?Sized> RwLockExt<T> for RwLock<T> {
    fn read_or_recover(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_or_recover(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(PoisonError::into_inner)
    }
}
