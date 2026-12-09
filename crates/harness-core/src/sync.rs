//! Poison-tolerant lock helpers.
//!
//! Only for state that stays consistent if a holder panicked (output buffers, pending-reply
//! maps). Security state (token stores, approval queues, leases, pairing) must fail closed
//! instead of using these.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

fn warn_poisoned(kind: &str, label: &str) {
    tracing::warn!(target: "mh::sync", "recovered poisoned {kind}: {label}");
    if !crate::console::owned() {
        eprintln!("[warn] recovered poisoned {kind}: {label}");
    }
}

/// Locks `m`, taking over the guard if a previous holder panicked.
pub fn lock_or_recover<'a, T>(m: &'a Mutex<T>, label: &str) -> MutexGuard<'a, T> {
    m.lock().unwrap_or_else(|e| {
        warn_poisoned("mutex", label);
        e.into_inner()
    })
}

/// Read-locks `l`, taking over the guard if a writer panicked.
pub fn read_or_recover<'a, T>(l: &'a RwLock<T>, label: &str) -> RwLockReadGuard<'a, T> {
    l.read().unwrap_or_else(|e| {
        warn_poisoned("rwlock", label);
        e.into_inner()
    })
}

/// Write-locks `l`, taking over the guard if a writer panicked.
pub fn write_or_recover<'a, T>(l: &'a RwLock<T>, label: &str) -> RwLockWriteGuard<'a, T> {
    l.write().unwrap_or_else(|e| {
        warn_poisoned("rwlock", label);
        e.into_inner()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn lock_or_recover_returns_data_of_poisoned_mutex() {
        let m = Arc::new(Mutex::new(1));
        let held = Arc::clone(&m);
        let joined = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            panic!("poison the mutex");
        })
        .join();
        assert!(joined.is_err());
        assert!(m.is_poisoned());

        *lock_or_recover(&m, "test") += 1;
        assert_eq!(*lock_or_recover(&m, "test"), 2);
    }

    #[test]
    fn rwlock_helpers_recover_from_poison() {
        let l = Arc::new(RwLock::new(1));
        let held = Arc::clone(&l);
        let joined = std::thread::spawn(move || {
            let _guard = held.write().unwrap();
            panic!("poison the rwlock");
        })
        .join();
        assert!(joined.is_err());
        assert!(l.is_poisoned());

        *write_or_recover(&l, "test") += 1;
        assert_eq!(*read_or_recover(&l, "test"), 2);
    }
}
