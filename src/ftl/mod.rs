//! Native FTL implementation interface.
//!
//! `Ftl` is the trait the flash handle, module registry and tests use to
//! reach an FTL policy. The page-mapping policy lives in [`page`], including
//! its lifecycle, journal and mapping types. The block-mapping policy lives
//! in [`block`], with its own log blocks, merge path and on-device journal.
//! Both register a factory in [`crate::module`].
//!
//! `lock_recover` is the lock policy shared by the flash handle and page FTL
//! state mutex.

use core::ffi::{c_int, c_uint};
use std::ffi::CStr;
use std::sync::{Mutex, MutexGuard, TryLockError};

use crate::pr_warn;

pub mod block;
pub mod page;

/// Native interface from the flash layer to an FTL implementation.
///
/// Read takes `&self` because it only reads the mapping and device pages.
/// Mutating methods take `&mut self`. The flash handle serializes every call
/// behind its own lock, and an implementation with a background collector
/// shares its state through an `Arc<Mutex<_>>` as `PageFtlHandle` does.
pub(crate) trait Ftl: Send {
    /// Open the FTL.
    fn open(&mut self, name: Option<&CStr>, flags: c_int) -> c_int;

    /// Write `buffer` at byte `offset`.
    fn write(&mut self, buffer: &mut [u8], offset: usize) -> isize;

    /// Read into `buffer` at byte `offset`.
    fn read(&self, buffer: &mut [u8], offset: usize) -> isize;

    /// Run an FTL ioctl command.
    fn ioctl(&mut self, request: c_uint) -> c_int;

    /// Close the FTL.
    fn close(&mut self) -> c_int;

    /// Flush pending writes to the backing device.
    fn flush(&mut self) -> c_int;

    /// Tear the FTL down when the module is released.
    fn teardown(&mut self) -> c_int {
        let _ = self.close();
        0
    }

    /// Native callers can query the backing device size without the C ABI.
    fn total_size(&self) -> Option<usize> {
        None
    }
}

impl<T: Ftl + ?Sized> Ftl for Box<T> {
    fn open(&mut self, name: Option<&CStr>, flags: c_int) -> c_int {
        (**self).open(name, flags)
    }

    fn write(&mut self, buffer: &mut [u8], offset: usize) -> isize {
        (**self).write(buffer, offset)
    }

    fn read(&self, buffer: &mut [u8], offset: usize) -> isize {
        (**self).read(buffer, offset)
    }

    fn ioctl(&mut self, request: c_uint) -> c_int {
        (**self).ioctl(request)
    }

    fn close(&mut self) -> c_int {
        (**self).close()
    }

    fn flush(&mut self) -> c_int {
        (**self).flush()
    }

    fn teardown(&mut self) -> c_int {
        (**self).teardown()
    }

    fn total_size(&self) -> Option<usize> {
        (**self).total_size()
    }
}

const SPIN_ATTEMPTS: usize = 1024;

/// Take `mutex`, spinning briefly before parking and recovering a guard a
/// panicking thread poisoned.
///
/// This is the crate's lock policy and every lock site goes through it. C has
/// no poisoning concept, so a thread that died mid operation left the mutex
/// free and the next caller carried on. Recovering keeps that behaviour instead
/// of turning one panic into a panic in every later caller. A poisoned guard is
/// logged and recovered, and [`page::core::close`] skips compaction after a
/// panicked pass, so the next `open` replays the durable journal.
///
/// A panic unwinding through an `extern "C"` entry point aborts, so only the
/// collector can poison a lock here. [`page::core::close`] logs that thread's
/// result and leaves the journal for recovery.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_spin_then_park_hands_off_and_recovers_poison() {
        let mutex = std::sync::Arc::new(Mutex::new(()));
        let guard = mutex.lock().expect("take the lock");
        let contender = {
            let mutex = std::sync::Arc::clone(&mutex);
            std::thread::spawn(move || {
                let _guard = lock_recover(&mutex);
            })
        };
        std::thread::yield_now();
        drop(guard);
        contender.join().expect("the contender finishes");

        let poisoned = std::sync::Arc::new(Mutex::new(()));
        let poisoner = {
            let poisoned = std::sync::Arc::clone(&poisoned);
            std::thread::spawn(move || {
                let _guard = poisoned.lock().expect("take the lock");
                panic!("poison the lock");
            })
        };
        assert!(poisoner.join().is_err());
        drop(lock_recover(&poisoned));
    }
}
