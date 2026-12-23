//! Internal lock helpers.

use std::sync::{Mutex, MutexGuard};

/// Locks a mutex and recovers the guard if the mutex was poisoned.
///
/// A panic while a lock is held must not turn into a permanent outage for
/// every other caller, in particular for single-flight waiters that have to be
/// woken after a loader panic.
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
