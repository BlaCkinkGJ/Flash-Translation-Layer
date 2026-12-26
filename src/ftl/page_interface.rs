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
use crate::flash::Ftl;
use crate::ftl::page_core;
use crate::ftl::page_gc;
use crate::ftl::{PageFtl, PageRequest, PAGE_FTL_GC_ALL, PAGE_FTL_IOCTL_TRIM};
use crate::{pr_debug, pr_err};

/// Build a page FTL over `backend` and return it as an erased FTL.
fn page_ftl<B: DeviceBackend + 'static>(backend: B) -> Box<dyn Ftl> {
    let mut pgftl = PageFtl::new();
    pgftl.install_device(Device::new(backend));
    Box::new(pgftl)
}

/// Create the page FTL the device module number in `flags` selects.
///
/// # Errors
/// Returns `-EINVAL` for a module number outside [`DeviceModule`] and
/// `-ENODEV` when the selected backend's cargo feature is disabled.
pub(crate) fn init_module(flags: u64) -> Result<Box<dyn Ftl>, c_int> {
    let Some(module) = DeviceModule::from_modnum(flags) else {
        pr_err!("unknown device module (modnum: {})", flags);
        return Err(-libc::EINVAL);
    };
    match module {
        DeviceModule::Ramdisk => Ok(page_ftl(ramdisk::Ramdisk::new())),
        DeviceModule::File => {
            #[cfg(feature = "file")]
            {
                Ok(page_ftl(file::FileDevice::new()))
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
                Ok(page_ftl(bluedbm::Bluedbm::new()))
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
                Ok(page_ftl(zone::ZoneBackend::new()))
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
                Ok(page_ftl(raspberry::Raspberry::new()?))
            }
            #[cfg(not(feature = "raspberry"))]
            {
                pr_err!("raspberry backend is not enabled");
                Err(-libc::ENODEV)
            }
        }
    }
}

impl<B: DeviceBackend> Ftl for PageFtl<B> {
    fn open(&mut self, name: Option<&CStr>, flags: c_int) -> c_int {
        // SAFETY: the FTL lives in a stable box and the flash handle lock
        // serializes this open with other callers.
        unsafe { page_core::open(self as *mut Self, name, flags) }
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
        let buffer_start = buffer.as_ptr() as usize;
        let mut size = 0usize;
        let mut remain = buffer.len();
        let mut ptr = buffer.as_mut_ptr();
        let mut sector = offset;

        while remain > 0 {
            let pos = self.page_offset(sector);
            let submit_size = if pos + remain < page_size {
                remain
            } else {
                page_size - pos
            };
            // SAFETY: `ptr` is inside the caller's `remain`-byte buffer.
            let data = unsafe { core::slice::from_raw_parts_mut(ptr, submit_size) };
            let mut request = PageRequest::new(DeviceDirection::Write, sector, data);
            pr_debug!(
                "{} (length: {}, buffer: {}, remain:{})",
                request.sector(),
                request.data_len(),
                ptr as usize - buffer_start,
                remain
            );
            let write_size = match page_core::submit_request(self, &mut request) {
                Ok(write_size) => write_size,
                Err(_) => return size as isize,
            };
            if write_size as usize != submit_size {
                pr_err!(
                    "page FTL submit request failed (write size: {})",
                    write_size
                );
                return size as isize;
            }
            sector += write_size as usize;
            remain -= write_size as usize;
            // SAFETY: `write_size` bytes were consumed inside the buffer.
            ptr = unsafe { ptr.add(write_size as usize) };
            size += write_size as usize;
        }
        size as isize
    }

    fn read(&mut self, buffer: &mut [u8], offset: usize) -> isize {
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
        let mut size = 0usize;
        let mut remain = buffer.len();
        let mut ptr = buffer.as_mut_ptr();
        let mut sector = offset;

        while remain != 0 {
            let pos = self.page_offset(sector);
            let submit_size = if pos + remain < page_size {
                remain
            } else {
                page_size - pos
            };
            // SAFETY: `ptr` is inside the caller's `remain`-byte buffer.
            let data = unsafe { core::slice::from_raw_parts_mut(ptr, submit_size) };
            let mut request = PageRequest::new(DeviceDirection::Read, sector, data);
            let read_size = match page_core::submit_request(self, &mut request) {
                Ok(read_size) => read_size,
                Err(_) => {
                    pr_err!("page FTL submit request failed");
                    return -(libc::EINVAL as isize);
                }
            };
            sector += read_size as usize;
            remain -= read_size as usize;
            // SAFETY: `read_size` bytes were filled inside the buffer.
            ptr = unsafe { ptr.add(read_size as usize) };
            size += read_size as usize;
        }
        size as isize
    }

    fn ioctl(&mut self, request: c_uint) -> c_int {
        if request != PAGE_FTL_IOCTL_TRIM as c_uint {
            pr_err!("invalid command requested(commands: {})", request);
            return -libc::EINVAL;
        }
        let mut device_rq = PageRequest::erase();
        match page_gc::gc_from_list(self, &mut device_rq, PAGE_FTL_GC_ALL) {
            Ok(ret) => ret as c_int,
            Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn close(&mut self) -> c_int {
        // SAFETY: the FTL lives in a stable box and the flash handle lock
        // serializes this close with other callers.
        unsafe { page_core::close(self as *mut Self) }
    }

    fn attach_lock(&mut self, lock: Arc<Mutex<()>>) {
        self.lock = lock;
    }

    fn total_size(&self) -> Option<usize> {
        self.device_total_size()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ftl::test_support::Fixture;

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
        let read = Ftl::read(&mut f.pgftl, &mut dst, crate::device::DEVICE_PAGE_SIZE - 4);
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
        assert_eq!(
            Ftl::read(&mut f.pgftl, &mut buf, 0),
            -(libc::EINVAL as isize)
        );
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
