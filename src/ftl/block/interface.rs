//! Block FTL factory and `Ftl` trait implementation.
//!
//! The flash boundary owns serialization through `FlashHandle`, so this
//! module only builds the FTL over the backend the flag word selects and maps
//! native method results to the C return conventions.

use ::core::ffi::{c_int, c_uint};
use std::ffi::CStr;

use crate::ftl::block;
use crate::ftl::block::{core, merge, read, write, BlockFtl, BLOCK_FTL_IOCTL_TRIM};
use crate::ftl::page::interface::device_from_flags;
use crate::ftl::Ftl;
use crate::pr_err;

/// Create the block FTL the device module number in `flags` selects.
///
/// # Errors
/// Returns the device backend selection error.
pub(crate) fn init_module(flags: u64) -> Result<Box<dyn Ftl>, c_int> {
    let dev = device_from_flags(flags)?;
    let ftl = BlockFtl::new();
    ftl.install_device(dev);
    Ok(Box::new(ftl))
}

impl Ftl for BlockFtl {
    fn open(&mut self, name: Option<&CStr>, flags: c_int) -> c_int {
        core::open(self, name, flags)
    }

    fn write(&mut self, buffer: &mut [u8], offset: usize) -> isize {
        if !matches!(
            self.o_flags & libc::O_ACCMODE,
            libc::O_WRONLY | libc::O_RDWR
        ) {
            pr_err!("cannot write block FTL with flags 0x{:x}", self.o_flags);
            return -(libc::EINVAL as isize);
        }
        write::write_range(self, offset, buffer)
            .map_or_else(|err| -(block::errno(&err) as isize), |len| len as isize)
    }

    fn read(&self, buffer: &mut [u8], offset: usize) -> isize {
        if !matches!(
            self.o_flags & libc::O_ACCMODE,
            libc::O_RDONLY | libc::O_RDWR
        ) {
            pr_err!("cannot read block FTL with flags 0x{:x}", self.o_flags);
            return -(libc::EINVAL as isize);
        }
        read::read_range(self, offset, buffer)
            .map_or_else(|err| -(block::errno(&err) as isize), |len| len as isize)
    }

    fn ioctl(&mut self, request: c_uint) -> c_int {
        if request != BLOCK_FTL_IOCTL_TRIM as c_uint {
            pr_err!("invalid block FTL command (command: {})", request);
            return -libc::EINVAL;
        }
        merge::trim_all(self).map_or_else(|err| -block::errno(&err), |()| 0)
    }

    fn close(&mut self) -> c_int {
        core::close(self)
    }

    fn flush(&mut self) -> c_int {
        core::flush(self)
    }

    fn total_size(&self) -> Option<usize> {
        self.dev.get().map(|_| self.capacity)
    }
}
