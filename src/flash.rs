//! Native flash handle used by Rust callers and the module layer.
//!
//! [`FlashHandle`] owns one boxed FTL and serializes data-path calls with a
//! shared mutex. The C layouts, callback table and `ffi_*` entry points live in
//! [`crate::ffi_flash`], so this module contains only the Rust interface.

use core::ffi::{c_int, c_uint};
use std::cell::RefCell;
use std::ffi::CStr;
use std::sync::{Arc, Mutex};

use crate::ftl::Ftl;

/// C's `FLASH_DEFAULT_FLAG`, the only flag the header defines.
pub const FLASH_DEFAULT_FLAG: u64 = 0;

/// Owned native handle over one FTL installation.
///
/// Data-path methods take `&self` and serialize through the shared lock.
/// Lifecycle methods take `&mut self` because they run while no other call is
/// active. Dropping the handle tears down an FTL that was not torn down
/// explicitly.
#[derive(Default)]
pub struct FlashHandle {
    lock: Arc<Mutex<()>>,
    ftl: RefCell<Option<Box<dyn Ftl>>>,
    torn_down: bool,
}

impl FlashHandle {
    /// Build a flash handle carrying `ftl`.
    #[must_use]
    pub(crate) fn new(ftl: Box<dyn Ftl>) -> Self {
        Self {
            lock: Arc::new(Mutex::new(())),
            ftl: RefCell::new(Some(ftl)),
            torn_down: false,
        }
    }

    /// Whether an FTL is installed.
    #[must_use]
    pub(crate) fn has_ftl(&self) -> bool {
        self.ftl.borrow().is_some()
    }

    /// Run `body` on the installed FTL under the handle lock.
    fn with_ftl<R>(&self, body: impl FnOnce(&mut (dyn Ftl + 'static)) -> R) -> Option<R> {
        let _guard = crate::ftl::lock_recover(&self.lock);
        let mut slot = self.ftl.borrow_mut();
        slot.as_deref_mut().map(body)
    }

    /// Run `body` on a shared borrow of the installed FTL under the handle
    /// lock.
    fn with_ftl_ref<R>(&self, body: impl FnOnce(&(dyn Ftl + 'static)) -> R) -> Option<R> {
        let _guard = crate::ftl::lock_recover(&self.lock);
        let slot = self.ftl.borrow();
        slot.as_deref().map(body)
    }

    /// Run a lifecycle operation on the installed FTL without taking the
    /// handle lock.
    ///
    /// `open` and `close` manage the collector's lock themselves, and `close`
    /// must be able to join a collector that is blocked on it.
    fn with_ftl_unlocked<R>(
        &mut self,
        body: impl FnOnce(&mut (dyn Ftl + 'static)) -> R,
    ) -> Option<R> {
        self.ftl.get_mut().as_deref_mut().map(body)
    }

    /// Open the FTL with `name` and `flags`.
    #[must_use]
    pub fn open(&mut self, name: Option<&CStr>, flags: c_int) -> c_int {
        self.with_ftl_unlocked(|ftl| ftl.open(name, flags))
            .unwrap_or(-libc::ENODEV)
    }

    /// Write `buffer` at byte `offset` through the installed FTL.
    #[must_use]
    pub fn write(&self, buffer: &mut [u8], offset: usize) -> isize {
        self.with_ftl(|ftl| ftl.write(buffer, offset))
            .unwrap_or(-(libc::ENODEV as isize))
    }

    /// Read into `buffer` at byte `offset` through the installed FTL.
    #[must_use]
    pub fn read(&self, buffer: &mut [u8], offset: usize) -> isize {
        self.with_ftl_ref(|ftl| ftl.read(buffer, offset))
            .unwrap_or(-(libc::ENODEV as isize))
    }

    /// Run an FTL ioctl command.
    #[must_use]
    pub fn ioctl(&self, request: c_uint) -> c_int {
        self.with_ftl(|ftl| ftl.ioctl(request))
            .unwrap_or(-libc::ENODEV)
    }

    /// Close the installed FTL.
    #[must_use]
    pub fn close(&mut self) -> c_int {
        self.with_ftl_unlocked(|ftl| ftl.close())
            .unwrap_or(-libc::ENODEV)
    }

    /// Flush pending writes through the installed FTL.
    #[must_use]
    pub fn flush(&self) -> c_int {
        self.with_ftl(|ftl| ftl.flush()).unwrap_or(-libc::ENODEV)
    }

    /// Tear down the installed FTL. A missing FTL is a no-op.
    pub fn teardown(&mut self) -> c_int {
        let ret = self.with_ftl_unlocked(|ftl| ftl.teardown()).unwrap_or(0);
        self.torn_down = true;
        ret
    }

    /// Total size of the backing device.
    #[must_use]
    pub fn total_size(&self) -> Option<usize> {
        self.with_ftl_ref(|ftl| ftl.total_size()).flatten()
    }
}

impl Drop for FlashHandle {
    fn drop(&mut self) {
        if !self.torn_down {
            let _ = self.teardown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoFtl;

    impl Ftl for EchoFtl {
        fn open(&mut self, _name: Option<&CStr>, _flags: c_int) -> c_int {
            0
        }

        fn write(&mut self, buffer: &mut [u8], _offset: usize) -> isize {
            buffer.len() as isize
        }

        fn read(&self, buffer: &mut [u8], _offset: usize) -> isize {
            buffer.fill(0);
            buffer.len() as isize
        }

        fn ioctl(&mut self, _request: c_uint) -> c_int {
            0
        }

        fn close(&mut self) -> c_int {
            0
        }

        fn flush(&mut self) -> c_int {
            0
        }

        fn total_size(&self) -> Option<usize> {
            Some(4096)
        }
    }

    #[test]
    fn native_handle_dispatches_to_the_installed_ftl() {
        let mut handle = FlashHandle::new(Box::new(EchoFtl));
        assert_eq!(handle.total_size(), Some(4096));
        assert_eq!(handle.open(None, 0), 0);
        let mut buf = [1u8; 8];
        assert_eq!(handle.write(&mut buf, 0), 8);
        assert_eq!(handle.read(&mut buf, 0), 8);
        assert!(buf.iter().all(|byte| *byte == 0));
        assert_eq!(handle.ioctl(0), 0);
        assert_eq!(handle.flush(), 0);
        assert_eq!(handle.close(), 0);
        assert_eq!(handle.teardown(), 0);
    }

    #[test]
    fn empty_handle_reports_enodev() {
        let mut handle = FlashHandle::default();
        assert_eq!(handle.total_size(), None);
        assert_eq!(handle.open(None, 0), -libc::ENODEV);
        assert_eq!(handle.ioctl(0), -libc::ENODEV);
        assert_eq!(handle.flush(), -libc::ENODEV);
        assert_eq!(handle.close(), -libc::ENODEV);
        let mut buf = [0u8; 8];
        assert_eq!(handle.write(&mut buf, 0), -(libc::ENODEV as isize));
        assert_eq!(handle.read(&mut buf, 0), -(libc::ENODEV as isize));
        assert_eq!(handle.teardown(), 0);
    }
}
