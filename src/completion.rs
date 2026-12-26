//! Handshake between an asynchronous backend completion and its waiter.
//!
//! The trait in this module keeps the protocol small so the Loom model under
//! `cfg(loom)` can run the same `finish` and `wait` operations over its own
//! synchronization types. Production code uses [`ThreadCompletion`], a small
//! native wrapper around `Mutex`, `Condvar` and an atomic finished flag.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

/// The lock, condition variable and finished flag of one completion.
pub trait Completion {
    /// The lock guard held around the finished flag check.
    type Guard<'a>
    where
        Self: 'a;

    /// Take the lock.
    fn lock(&self) -> Self::Guard<'_>;
    /// Wait for a signal while the lock is held.
    fn cond_wait<'a>(&'a self, guard: Self::Guard<'a>) -> Self::Guard<'a>;
    /// Release the lock.
    fn unlock(&self, guard: Self::Guard<'_>);
    /// Wake one waiter.
    fn cond_signal(&self);
    /// Whether the operation is finished.
    fn is_finished(&self) -> bool;
    /// Mark the operation finished.
    fn set_finished(&self);
}

/// Signal a waiter if the completion is not already finished.
pub fn finish<C: Completion>(completion: &C) {
    let guard = completion.lock();
    if !completion.is_finished() {
        completion.cond_signal();
    }
    completion.set_finished();
    completion.unlock(guard);
}

/// Block until the completion is finished.
pub fn wait<C: Completion>(completion: &C) {
    let mut guard = completion.lock();
    while !completion.is_finished() {
        guard = completion.cond_wait(guard);
    }
    completion.unlock(guard);
}

/// Native completion used by an asynchronous backend.
pub(crate) struct ThreadCompletion {
    finished: AtomicBool,
    lock: Mutex<()>,
    cond: Condvar,
}

impl ThreadCompletion {
    /// A completion with no finished signal yet.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            finished: AtomicBool::new(false),
            lock: Mutex::new(()),
            cond: Condvar::new(),
        }
    }

    /// Mark the operation complete and wake the waiter.
    pub(crate) fn finish(&self) {
        finish(self);
    }

    /// Block until the operation is complete.
    pub(crate) fn wait(&self) {
        wait(self);
    }
}

impl Default for ThreadCompletion {
    fn default() -> Self {
        Self::new()
    }
}

impl Completion for ThreadCompletion {
    type Guard<'a> = MutexGuard<'a, ()>;

    fn lock(&self) -> Self::Guard<'_> {
        self.lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn cond_wait<'a>(&'a self, guard: Self::Guard<'a>) -> Self::Guard<'a> {
        self.cond
            .wait(guard)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn unlock(&self, guard: Self::Guard<'_>) {
        drop(guard);
    }

    fn cond_signal(&self) {
        self.cond.notify_one();
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    fn set_finished(&self) {
        self.finished.store(true, Ordering::SeqCst);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::Completion;
    use loom::sync::atomic::{AtomicBool, Ordering};
    use loom::sync::{Condvar, Mutex};
    use std::sync::Arc;

    struct ModelCompletion {
        finished: AtomicBool,
        lock: Mutex<()>,
        cond: Condvar,
    }

    impl ModelCompletion {
        fn new() -> Self {
            Self {
                finished: AtomicBool::new(false),
                lock: Mutex::new(()),
                cond: Condvar::new(),
            }
        }
    }

    impl Completion for ModelCompletion {
        type Guard<'a> = loom::sync::MutexGuard<'a, ()>;

        fn lock(&self) -> Self::Guard<'_> {
            self.lock.lock().unwrap()
        }

        fn cond_wait<'a>(&'a self, guard: Self::Guard<'a>) -> Self::Guard<'a> {
            self.cond.wait(guard).unwrap()
        }

        fn unlock(&self, guard: Self::Guard<'_>) {
            drop(guard);
        }

        fn cond_signal(&self) {
            self.cond.notify_one();
        }

        fn is_finished(&self) -> bool {
            self.finished.load(Ordering::SeqCst)
        }

        fn set_finished(&self) {
            self.finished.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_waiter_never_misses_the_finish() {
        loom::model(|| {
            let completion = Arc::new(ModelCompletion::new());
            let producer = completion.clone();
            let callback = loom::thread::spawn(move || super::finish(&*producer));

            super::wait(&*completion);
            callback.join().unwrap();
            assert!(completion.finished.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn a_second_finish_keeps_the_request_finished() {
        loom::model(|| {
            let completion = Arc::new(ModelCompletion::new());
            let first = completion.clone();
            let one = loom::thread::spawn(move || super::finish(&*first));
            let second = completion.clone();
            let two = loom::thread::spawn(move || super::finish(&*second));

            super::wait(&*completion);
            one.join().unwrap();
            two.join().unwrap();
            assert!(completion.finished.load(Ordering::SeqCst));
        });
    }
}
