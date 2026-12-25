//! Shared lock policy for the FTL modules.
//!
//! Every FTL lock is taken through [`lock_recover`], which spins briefly before
//! parking and recovers a poisoned guard. C has no poisoning concept, so a
//! thread that died mid operation left the mutex free and the next caller
//! carried on. Recovering keeps that behaviour instead of turning one panic
//! into a panic in every later caller.

use std::sync::{Mutex, MutexGuard, TryLockError};

use crate::pr_warn;

/// Spin rounds before a lock attempt parks on the mutex.
const SPIN_ATTEMPTS: usize = 1024;

/// Take `mutex`, spinning briefly before parking and recovering a guard a
/// panicking thread poisoned.
///
/// This is the crate's lock policy and every FTL lock site goes through it.
/// A poisoned guard is logged and recovered.
pub(crate) fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    for _ in 0..SPIN_ATTEMPTS {
        match mutex.try_lock() {
            Ok(guard) => return guard,
            Err(TryLockError::WouldBlock) => core::hint::spin_loop(),
            Err(TryLockError::Poisoned(poisoned)) => {
                pr_warn!("an FTL lock was poisoned by a panicking thread");
                return poisoned.into_inner();
            }
        }
    }
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            pr_warn!("an FTL lock was poisoned by a panicking thread");
            poisoned.into_inner()
        }
    }
}
