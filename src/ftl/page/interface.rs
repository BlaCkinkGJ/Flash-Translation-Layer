//! Page FTL implementation of the flash-level `Ftl` trait.
//!
//! `init_module` builds the page FTL over the device backend the flag word
//! selects and returns it as a boxed trait object. The flash boundary wraps
//! that object in a `crate::flash::FlashHandle`, so C callbacks reach these
//! methods through a safe trait call.
//!
//! Read and write requests split the caller's buffer into one page-sized
//! request per page touched, so a transfer not starting or ending on a page
//! boundary submits a partial first and last request.

use core::ffi::{c_int, c_uint};
use core::sync::atomic::{AtomicBool, Ordering};
use std::ffi::CStr;
use std::sync::{Arc, Mutex};

#[cfg(feature = "bluedbm")]
use crate::device::bluedbm;
#[cfg(feature = "file")]
use crate::device::file;
#[cfg(feature = "raspberry")]
use crate::device::raspberry;
#[cfg(feature = "zone")]
use crate::device::zone;
use crate::device::{ramdisk, Device, DeviceBackend, DeviceDirection, DeviceModule};
use crate::ftl::page;
use crate::ftl::page::{PageFtl, PageRequest, PAGE_FTL_GC_ALL, PAGE_FTL_IOCTL_TRIM};
use crate::ftl::Ftl;
use crate::{pr_debug, pr_err};

/// Shared page FTL ownership used by the production flash handle.
///
/// The state mutex serializes FTL methods with the collector thread, and the
/// stop flag tells that thread to leave after its current pass. No raw
/// pointer or manual send wrapper is needed.
pub(crate) struct PageFtlHandle {
    pub(crate) state: Arc<Mutex<PageFtl>>,
    pub(crate) stop: Arc<AtomicBool>,
}

impl PageFtlHandle {
    #[must_use]
    pub(crate) fn new(pgftl: PageFtl) -> Self {
        Self {
            state: Arc::new(Mutex::new(pgftl)),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Build a device over `backend`.
#[must_use]
fn device_from_backend<B: DeviceBackend + 'static>(backend: B) -> Device {
    Device::new(backend)
}

/// Select and build the device backend named by `flags`.
///
/// # Errors
/// Returns `-EINVAL` for a module number outside [`DeviceModule`] and
/// `-ENODEV` when the selected backend's cargo feature is disabled.
pub(crate) fn device_from_flags(flags: u64) -> Result<Device, c_int> {
    let Some(module) = DeviceModule::from_modnum(flags) else {
        pr_err!("unknown device module (modnum: {})", flags);
        return Err(-libc::EINVAL);
    };
    match module {
        DeviceModule::Ramdisk => Ok(device_from_backend(ramdisk::Ramdisk::new())),
        DeviceModule::File => {
            #[cfg(feature = "file")]
            {
                Ok(device_from_backend(file::FileDevice::new()))
            }
            #[cfg(not(feature = "file"))]
            {
                pr_err!("file backend is not enabled");
                Err(-libc::ENODEV)
            }
        }
        DeviceModule::Bluedbm => {
            #[cfg(feature = "bluedbm")]
            {
                Ok(device_from_backend(bluedbm::Bluedbm::new()))
            }
            #[cfg(not(feature = "bluedbm"))]
            {
                pr_err!("bluedbm backend is not enabled");
                Err(-libc::ENODEV)
            }
        }
        DeviceModule::Zone => {
            #[cfg(feature = "zone")]
            {
                Ok(device_from_backend(zone::ZoneBackend::new()))
            }
            #[cfg(not(feature = "zone"))]
            {
                pr_err!("zone backend is not enabled");
                Err(-libc::ENODEV)
            }
        }
        DeviceModule::Raspberry => {
            #[cfg(feature = "raspberry")]
            {
                Ok(device_from_backend(raspberry::Raspberry::new()?))
            }
            #[cfg(not(feature = "raspberry"))]
            {
                pr_err!("raspberry backend is not enabled");
                Err(-libc::ENODEV)
            }
        }
    }
}

/// Create the page FTL the device module number in `flags` selects.
///
/// # Errors
/// Returns the device selection error or `-ENODEV` when the backend is
/// disabled.
pub(crate) fn init_module(flags: u64) -> Result<Box<dyn Ftl>, c_int> {
    let dev = device_from_flags(flags)?;
    let pgftl = PageFtl::new();
    pgftl.install_device(dev);
    Ok(Box::new(PageFtlHandle::new(pgftl)))
}

impl Ftl for PageFtlHandle {
    fn open(&mut self, name: Option<&CStr>, flags: c_int) -> c_int {
        let mut state = crate::ftl::lock_recover(&self.state);
        let ret = page::core::open_without_collector(&mut state, name, flags);
        if ret != 0 {
            return ret;
        }
        self.stop.store(false, Ordering::SeqCst);
        match page::core::spawn_collector(Arc::clone(&self.state), Arc::clone(&self.stop)) {
            Ok(handle) => {
                state.gc_thread = Some(handle);
                0
            }
            Err(err) => {
                pr_err!("garbage collection thread creation failed");
                let errno = err.raw_os_error().unwrap_or(libc::EAGAIN);
                let _ = page::core::close_with_status(&mut state, false);
                -errno
            }
        }
    }

    fn write(&mut self, buffer: &mut [u8], offset: usize) -> isize {
        let mut state = crate::ftl::lock_recover(&self.state);
        Ftl::write(&mut *state, buffer, offset)
    }

    fn read(&self, buffer: &mut [u8], offset: usize) -> isize {
        let state = crate::ftl::lock_recover(&self.state);
        Ftl::read(&*state, buffer, offset)
    }

    fn ioctl(&mut self, request: c_uint) -> c_int {
        let mut state = crate::ftl::lock_recover(&self.state);
        Ftl::ioctl(&mut *state, request)
    }

    fn close(&mut self) -> c_int {
        self.stop.store(true, Ordering::SeqCst);
        let collector = {
            let mut state = crate::ftl::lock_recover(&self.state);
            let collector = state.gc_thread.take();
            if let Some(handle) = collector.as_ref() {
                handle.thread().unpark();
            }
            collector
        };
        let panicked = collector.is_some_and(|handle| handle.join().is_err());
        let mut state = crate::ftl::lock_recover(&self.state);
        page::core::close_with_status(&mut state, panicked)
    }

    fn flush(&mut self) -> c_int {
        let mut state = crate::ftl::lock_recover(&self.state);
        Ftl::flush(&mut *state)
    }

    fn total_size(&self) -> Option<usize> {
        let state = crate::ftl::lock_recover(&self.state);
        Ftl::total_size(&*state)
    }
}

impl Ftl for PageFtl {
    fn open(&mut self, name: Option<&CStr>, flags: c_int) -> c_int {
        page::core::open_without_collector(self, name, flags)
    }

    fn write(&mut self, buffer: &mut [u8], offset: usize) -> isize {
        if !matches!(
            self.o_flags & libc::O_ACCMODE,
            libc::O_WRONLY | libc::O_RDWR
        ) {
            pr_err!(
                "cannot find the valid write flags (flags: 0x{:x})",
                self.o_flags
            );
            return -(libc::EINVAL as isize);
        }
        let page_size = self.dev().page_size();
        if buffer.is_empty() {
            return 0;
        }

        let buffer_start = buffer.as_ptr() as usize;
        let buffer_len = buffer.len();
        let first_len = (page_size - self.page_offset(offset)).min(buffer_len);
        let (first, rest) = buffer.split_at_mut(first_len);
        std::iter::once(first)
            .chain(rest.chunks_mut(page_size))
            .try_fold(
                (0usize, offset, buffer_len),
                |(size, sector, remaining), data| -> Result<(usize, usize, usize), usize> {
                    let submit_size = data.len();
                    let buffer_offset = data.as_ptr() as usize - buffer_start;
                    let write_size = {
                        let mut request = PageRequest::new(DeviceDirection::Write, sector, data);
                        pr_debug!(
                            "{} (length: {}, buffer: {}, remain:{})",
                            request.sector(),
                            request.data_len(),
                            buffer_offset,
                            remaining
                        );
                        page::core::submit_request(self, &mut request).map_err(|_| size)?
                    };
                    if write_size as usize != submit_size {
                        pr_err!(
                            "page FTL submit request failed (write size: {})",
                            write_size
                        );
                        return Err(size);
                    }
                    Ok((
                        size + write_size as usize,
                        sector + write_size as usize,
                        remaining - submit_size,
                    ))
                },
            )
            .map_or_else(|size| size, |(size, _, _)| size) as isize
    }

    fn read(&self, buffer: &mut [u8], offset: usize) -> isize {
        if !matches!(
            self.o_flags & libc::O_ACCMODE,
            libc::O_RDONLY | libc::O_RDWR
        ) {
            pr_err!(
                "cannot find the valid read flags (flags: 0x{:x})",
                self.o_flags
            );
            return -(libc::EINVAL as isize);
        }
        let page_size = self.dev().page_size();
        if buffer.is_empty() {
            return 0;
        }

        let first_len = (page_size - self.page_offset(offset)).min(buffer.len());
        let (first, rest) = buffer.split_at_mut(first_len);
        std::iter::once(first)
            .chain(rest.chunks_mut(page_size))
            .try_fold(
                (0usize, offset),
                |(size, sector), data| -> Result<(usize, usize), isize> {
                    let mut request = PageRequest::new(DeviceDirection::Read, sector, data);
                    page::read::read_page(self, &mut request, true)
                        .map(|read_size| (size + read_size, sector + read_size))
                        .map_err(|_| {
                            pr_err!("page FTL submit request failed");
                            -(libc::EINVAL as isize)
                        })
                },
            )
            .map_or_else(|code| code, |(size, _)| size as isize)
    }

    fn ioctl(&mut self, request: c_uint) -> c_int {
        if request != PAGE_FTL_IOCTL_TRIM as c_uint {
            pr_err!("invalid command requested(commands: {})", request);
            return -libc::EINVAL;
        }
        let mut device_rq = PageRequest::erase();
        match page::gc::gc_from_list(self, &mut device_rq, PAGE_FTL_GC_ALL) {
            Ok(ret) => ret as c_int,
            Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn close(&mut self) -> c_int {
        page::core::close(self)
    }

    fn flush(&mut self) -> c_int {
        page::core::flush(self)
    }

    fn total_size(&self) -> Option<usize> {
        self.device_total_size()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ftl::page::test_support::Fixture;

    const FLAGS: c_int = libc::O_CREAT | libc::O_RDWR;

    #[test]
    fn factory_builds_ramdisk_and_rejects_unknown_modules() {
        assert_eq!(init_module(DEVICE_INVALID).err(), Some(-libc::EINVAL));
        let ftl = init_module(DeviceModule::Ramdisk as u64).expect("ramdisk ftl");
        assert_eq!(ftl.total_size(), Some(0));
        // teardown closes an unopened FTL without touching state.
        let mut ftl = ftl;
        assert_eq!(ftl.teardown(), 0);
    }

    const DEVICE_INVALID: u64 = u64::MAX;

    #[test]
    fn read_and_write_split_across_page_boundaries() {
        let mut f = Fixture::new(2, 4);
        f.pgftl.o_flags = FLAGS;
        let mut src = vec![0x5au8; 20];
        let written = Ftl::write(&mut f.pgftl, &mut src, crate::device::DEVICE_PAGE_SIZE - 4);
        assert_eq!(written, 20);
        let mut dst = vec![0u8; 20];
        let read = Ftl::read(&f.pgftl, &mut dst, crate::device::DEVICE_PAGE_SIZE - 4);
        assert_eq!(read, 20);
        assert_eq!(dst, src);
    }

    #[test]
    fn flags_guard_reads_and_writes() {
        let mut f = Fixture::new(2, 4);
        let mut buf = [0u8; 8];
        f.pgftl.o_flags = libc::O_CREAT | libc::O_RDONLY;
        assert_eq!(
            Ftl::write(&mut f.pgftl, &mut buf, 0),
            -(libc::EINVAL as isize)
        );
        f.pgftl.o_flags = libc::O_CREAT | libc::O_WRONLY;
        assert_eq!(Ftl::read(&f.pgftl, &mut buf, 0), -(libc::EINVAL as isize));
    }

    #[test]
    fn ioctl_runs_a_gc_pass_and_rejects_unknown_commands() {
        let mut f = Fixture::new(2, 4);
        f.pgftl.o_flags = FLAGS;
        assert_eq!(Ftl::ioctl(&mut f.pgftl, 99), -libc::EINVAL);
        assert_eq!(Ftl::ioctl(&mut f.pgftl, PAGE_FTL_IOCTL_TRIM as c_uint), 0);
    }

    #[test]
    fn teardown_closes_an_open_ftl() {
        let mut f = Fixture::new(2, 4);
        f.pgftl.o_flags = FLAGS;
        assert_eq!(Ftl::close(&mut f.pgftl), 0);
        assert_eq!(Ftl::teardown(&mut f.pgftl), 0);
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
    }
}
