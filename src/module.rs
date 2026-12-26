//! Native module dispatch and flash handle construction.

use core::ffi::c_int;

use crate::flash::FlashHandle;
use crate::ftl::Ftl;
use crate::{pr_err, pr_info};

/// C's `PAGE_FTL_MODULE`.
pub const PAGE_FTL_MODULE: c_int = 0;

/// C's `BLOCK_FTL_MODULE`.
pub const BLOCK_FTL_MODULE: c_int = 1;

/// Number of entries in the module table.
pub const MODULE_COUNT: usize = 2;

/// Native factory for one submodule.
pub(crate) type SubmoduleInitFn = fn(u64) -> Result<Box<dyn Ftl>, c_int>;

/// Native module table, indexed by `modnum`.
static SUBMODULE_INIT: [Option<SubmoduleInitFn>; MODULE_COUNT] = [
    Some(crate::ftl::page::page_interface::init_module),
    Some(crate::ftl::block::interface::init_module),
];

/// Build a flash handle for `modnum` through `table`.
pub(crate) fn module_init_with(
    table: &[Option<SubmoduleInitFn>],
    modnum: c_int,
    flags: u64,
) -> Result<FlashHandle, c_int> {
    if modnum < 0 || modnum.unsigned_abs() as usize >= table.len() {
        pr_err!("unknown module (modnum: {})", modnum);
        return Err(-libc::EINVAL);
    }

    let Some(init) = table[modnum as usize] else {
        pr_err!("no submodule for this module (modnum: {})", modnum);
        return Err(-libc::ENODEV);
    };

    let ftl = init(flags).inspect_err(|_| pr_err!("submodule initialize failed"))?;
    Ok(FlashHandle::new(ftl))
}

/// Initialize a module and return its native flash handle.
///
/// # Errors
/// Returns `-EINVAL` for a negative or unknown module number, `-ENODEV` when
/// the selected submodule is unavailable, or the submodule factory's error.
pub fn init(modnum: c_int, flags: u64) -> Result<FlashHandle, c_int> {
    let handle = module_init_with(&SUBMODULE_INIT, modnum, flags)?;
    pr_info!("flash initialize success");
    pr_info!("submodule initialize success");
    Ok(handle)
}
