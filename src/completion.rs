//! The handshake between an I/O completion callback and the thread waiting on
//! it, in one place so the Loom model can drive the code that ships.
//!
//! A request carries its own mutex, condition variable and finished word,
//! because C reads them directly (`struct device_request` in
//! `include/device.h`). [`Completion`] is what the protocol needs, [`finish`]
//! and [`wait`] are the protocol, and [`RawCompletion`] is the pthread form C
//! and Rust share.
//!
//! Under `cfg(loom)` the model tests at the bottom instantiate the same
//! [`finish`] and [`wait`] over Loom primitives, so the interleavings Loom
//! explores are the ones that run in production, not a copy of them.

/// The lock, the condition variable and the finished word of one request.
pub trait Completion {
    /// The lock guard, held from [`Completion::lock`] to
    /// [`Completion::unlock`] and across [`Completion::cond_wait`].
    type Guard<'a>
    where
        Self: 'a;

    /// Take the lock.
    fn lock<'a>(&'a self) -> Self::Guard<'a>;
    /// Wait on the condition variable, which releases the lock while it waits
    /// and returns it held.
    fn cond_wait<'a>(&'a self, guard: Self::Guard<'a>) -> Self::Guard<'a>;
    /// Release the lock.
    fn unlock(&self, guard: Self::Guard<'_>);
    /// Wake one waiter.
    fn cond_signal(&self);
    /// Read the finished word. Only called while the lock is held.
    fn finished(&self) -> bool;
    /// Set the finished word. Only called while the lock is held.
    fn set_finished(&self);
}

/// Signal the waiter, then mark the request finished, under the lock. C's
/// `page_ftl_read_end_rq` does exactly this (`ftl/page/page-read.c:36-41`).
/// The write callback only frees its scratch page, and nothing waits on a
/// write.
///
/// The signal is skipped when the request is already finished, so a second
/// callback cannot lose a wakeup a waiter still needs.
pub fn finish<C: Completion>(completion: &C) {
    let guard = completion.lock();
    if !completion.finished() {
        completion.cond_signal();
    }
    completion.set_finished();
    completion.unlock(guard);
}

/// Wait until the request is finished. C waits on the condition variable under
/// the lock.
pub fn wait<C: Completion>(completion: &C) {
    let mut guard = completion.lock();
    while !completion.finished() {
        guard = completion.cond_wait(guard);
    }
    completion.unlock(guard);
}

/// The operations of [`Completion`] on a C-visible [`device_request`], whose
/// mutex and condition variable are pthread types laid out by C. The pointer is
/// crate visible, so safe code outside the crate cannot build one around an
/// arbitrary address.
///
/// [`device_request`]: crate::device::device_request
pub struct RawCompletion(pub(crate) *mut crate::device::device_request);

#[cfg(not(kani))]
impl Completion for RawCompletion {
    type Guard<'a> = ();

    fn lock(&self) {
        unsafe { libc::pthread_mutex_lock(core::ptr::addr_of_mut!((*self.0).mutex)) };
    }

    fn cond_wait(&self, _guard: ()) {
        unsafe {
            libc::pthread_cond_wait(
                core::ptr::addr_of_mut!((*self.0).cond),
                core::ptr::addr_of_mut!((*self.0).mutex),
            )
        };
    }

    fn unlock(&self, _guard: ()) {
        unsafe { libc::pthread_mutex_unlock(core::ptr::addr_of_mut!((*self.0).mutex)) };
    }

    fn cond_signal(&self) {
        unsafe { libc::pthread_cond_signal(core::ptr::addr_of_mut!((*self.0).cond)) };
    }

    fn finished(&self) -> bool {
        unsafe {
            core::sync::atomic::AtomicI32::from_ptr((*self.0).is_finish.get())
                .load(core::sync::atomic::Ordering::SeqCst)
                != 0
        }
    }

    fn set_finished(&self) {
        unsafe {
            core::sync::atomic::AtomicI32::from_ptr((*self.0).is_finish.get())
                .store(1, core::sync::atomic::Ordering::SeqCst)
        };
    }
}

/// The single threaded form, for a Kani harness. One thread has nothing for
/// the lock to order, and the finished word still moves because the harness
/// reads it.
#[cfg(kani)]
impl Completion for RawCompletion {
    type Guard<'a> = ();

    fn lock(&self) {}
    fn cond_wait(&self, _guard: ()) {}
    fn unlock(&self, _guard: ()) {}
    fn cond_signal(&self) {}

    fn finished(&self) -> bool {
        unsafe {
            core::sync::atomic::AtomicI32::from_ptr((*self.0).is_finish.get())
                .load(core::sync::atomic::Ordering::SeqCst)
                != 0
        }
    }

    fn set_finished(&self) {
        unsafe {
            core::sync::atomic::AtomicI32::from_ptr((*self.0).is_finish.get())
                .store(1, core::sync::atomic::Ordering::SeqCst)
        };
    }
}

/// Loom runs the production [`finish`] and [`wait`] against its own scheduler.
#[cfg(all(test, loom))]
mod loom_tests {
    use super::{finish, wait, Completion};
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

        fn lock<'a>(&'a self) -> Self::Guard<'a> {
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

        fn finished(&self) -> bool {
            self.finished.load(Ordering::SeqCst)
        }

        fn set_finished(&self) {
            self.finished.store(true, Ordering::SeqCst);
        }
    }

    /// The waiter either sees the flag before it waits, or the signal wakes it.
    /// A lost wakeup would hang Loom instead of failing it.
    #[test]
    fn a_waiter_never_misses_the_finish() {
        loom::model(|| {
            let completion = Arc::new(ModelCompletion::new());

            let producer = completion.clone();
            let callback = loom::thread::spawn(move || finish(&*producer));

            wait(&*completion);
            callback.join().unwrap();
            assert!(completion.finished.load(Ordering::SeqCst));
        });
    }

    /// Two callbacks on one request, which the device API allows, must not
    /// unlock a waiter that is already gone or signal twice on a finished
    /// request.
    #[test]
    fn a_second_finish_keeps_the_request_finished() {
        loom::model(|| {
            let completion = Arc::new(ModelCompletion::new());

            let first = completion.clone();
            let one = loom::thread::spawn(move || finish(&*first));
            let second = completion.clone();
            let two = loom::thread::spawn(move || finish(&*second));

            wait(&*completion);
            one.join().unwrap();
            two.join().unwrap();
            assert!(completion.finished.load(Ordering::SeqCst));
        });
    }
}
