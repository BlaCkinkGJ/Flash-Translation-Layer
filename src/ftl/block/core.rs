//! Block FTL lifecycle: geometry derivation, open, close and state teardown.

use ::core::ffi::{c_char, c_int};
use std::collections::VecDeque;
use std::io;

use crate::device::{device, DEVICE_NR_BLOCKS_BITS, PADDR_EMPTY};
use crate::ftl::block::{checkpoint, map, BlockFtl, BlockFtlLock, LogSlot, SegmentKind};
use crate::{pr_debug, pr_err, pr_warn};

fn allocation_error() -> io::Error {
    io::Error::from_raw_os_error(libc::ENOMEM)
}

fn geometry_error() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}

fn try_filled<T: Clone>(len: usize, value: T) -> io::Result<Vec<T>> {
    let mut vector = Vec::new();
    vector
        .try_reserve_exact(len)
        .map_err(|_| allocation_error())?;
    vector.resize(len, value);
    Ok(vector)
}

/// Derived geometry for a block FTL over a device.
#[derive(Debug, PartialEq, Eq)]
struct Geometry {
    log_slots: usize,
    logical_blocks: usize,
    segment_size: usize,
    capacity: usize,
}

fn derive_geometry(
    nr_segments: usize,
    usable_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> io::Result<Geometry> {
    let max_segments = 1u64 << DEVICE_NR_BLOCKS_BITS;
    if nr_segments == 0 || nr_segments as u64 > max_segments {
        pr_err!(
            "invalid block FTL segment count (segments: {}, max: {})",
            nr_segments,
            max_segments
        );
        return Err(geometry_error());
    }
    if pages_per_segment == 0 || pages_per_segment > u32::MAX as usize || page_size == 0 {
        pr_err!(
            "invalid block FTL geometry (pages per segment: {}, page size: {})",
            pages_per_segment,
            page_size
        );
        return Err(geometry_error());
    }

    let log_slots = (usable_segments / 8).max(1);
    if usable_segments <= log_slots.saturating_add(1) {
        pr_err!(
            "not enough usable segments for block FTL (usable: {}, log slots: {})",
            usable_segments,
            log_slots
        );
        return Err(geometry_error());
    }
    let logical_blocks = usable_segments - log_slots - 1;
    let segment_size = pages_per_segment.checked_mul(page_size).ok_or_else(|| {
        pr_err!("block FTL segment size overflows");
        geometry_error()
    })?;
    let capacity = logical_blocks.checked_mul(segment_size).ok_or_else(|| {
        pr_err!("block FTL capacity overflows");
        geometry_error()
    })?;
    Ok(Geometry {
        log_slots,
        logical_blocks,
        segment_size,
        capacity,
    })
}

fn clear_state(ftl: &mut BlockFtl) {
    ftl.block_map = Vec::new();
    ftl.log_of = Vec::new();
    ftl.log_blocks = Vec::new();
    ftl.segments = Vec::new();
    ftl.free_segments = VecDeque::new();
    ftl.quarantine = Vec::new();
    ftl.logical_blocks = 0;
    ftl.log_slots = 0;
    ftl.next_age = 0;
    ftl.capacity = 0;
    ftl.o_flags = 0;
    ftl.checkpoint = None;
}

fn init_empty(ftl: &mut BlockFtl) -> io::Result<()> {
    let dev_ptr = ftl.dev;
    if dev_ptr.is_null() {
        pr_err!("block FTL has no device");
        return Err(geometry_error());
    }
    // SAFETY: `dev_ptr` is the live device the module init installed and the
    // caller keeps it alive while this FTL is open.
    let dev: &device = unsafe { &*dev_ptr };

    let nr_segments = dev.nr_segments();
    let pages_per_segment = dev.pages_per_segment();
    let page_size = dev.page_size();
    let mut usable_segments = 0usize;
    for segnum in 0..nr_segments {
        if !map::device_segment_is_bad(dev, segnum as u32) {
            usable_segments += 1;
        }
    }
    let geometry = derive_geometry(nr_segments, usable_segments, pages_per_segment, page_size)?;
    let log_slots = geometry.log_slots;
    let logical_blocks = geometry.logical_blocks;
    let capacity = geometry.capacity;

    let mut segments = try_filled(nr_segments, SegmentKind::Free)?;
    let mut free_segments = VecDeque::new();
    free_segments
        .try_reserve(nr_segments)
        .map_err(|_| allocation_error())?;
    for (segnum, kind) in segments.iter_mut().enumerate() {
        if map::device_segment_is_bad(dev, segnum as u32) {
            *kind = SegmentKind::Bad;
        } else {
            free_segments.push_back(segnum as u32);
        }
    }

    let mut log_blocks = Vec::new();
    log_blocks
        .try_reserve_exact(log_slots)
        .map_err(|_| allocation_error())?;
    for _ in 0..log_slots {
        let page_map = try_filled(pages_per_segment, PADDR_EMPTY)?;
        log_blocks.push(LogSlot {
            pbn: PADDR_EMPTY,
            owner: PADDR_EMPTY,
            age: 0,
            next_page: 0,
            page_map,
        });
    }

    let quarantine = try_filled(nr_segments.div_ceil(64), 0u64)?;
    let block_map = try_filled(logical_blocks, PADDR_EMPTY)?;
    let log_of = try_filled(logical_blocks, PADDR_EMPTY)?;

    ftl.block_map = block_map;
    ftl.log_of = log_of;
    ftl.log_blocks = log_blocks;
    ftl.segments = segments;
    ftl.free_segments = free_segments;
    ftl.quarantine = quarantine;
    ftl.logical_blocks = logical_blocks;
    ftl.log_slots = log_slots;
    ftl.next_age = 0;
    ftl.capacity = capacity;

    pr_debug!(
        "block FTL geometry: usable segments {}, log slots {}, logical blocks {}, capacity {}",
        usable_segments,
        log_slots,
        logical_blocks,
        capacity
    );
    debug_assert_eq!(geometry.segment_size, pages_per_segment * page_size);
    Ok(())
}

/// Close the device after a failed open, ignoring its result.
fn cleanup_open(ftl: &mut BlockFtl) {
    let dev = ftl.dev;
    clear_state(ftl);
    if dev.is_null() {
        return;
    }
    // SAFETY: `dev` is the live device the module init installed before this
    // open attempt.
    let ops = unsafe { (*dev).d_op.as_ref() };
    if let Some(close) = ops.and_then(|ops| ops.close) {
        // SAFETY: `dev` is live and its backend installed this close hook.
        let _ = unsafe { close(dev) };
    }
}

fn open_impl(ftl: &mut BlockFtl, name: *const c_char, flags: c_int) -> c_int {
    if ftl.dev.is_null() {
        pr_err!("block FTL has no device");
        return -libc::EINVAL;
    }
    if flags & libc::O_CREAT == 0 {
        pr_warn!("current version needs to O_CREAT flag");
    }

    let dev = ftl.dev;
    // SAFETY: `dev` is non-null from the check above and points at the live
    // device installed by the block module init.
    let Some(open) = (unsafe { (*dev).d_op.as_ref() }).and_then(|ops| ops.open) else {
        pr_err!("device backend has no open operation");
        return -libc::ENODEV;
    };
    // SAFETY: `dev` is live and `name` follows the device open contract (NULL
    // or a NUL-terminated string).
    if unsafe { open(dev, name, flags) } != 0 {
        pr_err!("device open failed");
        return -libc::EINVAL;
    }

    clear_state(ftl);
    ftl.o_flags = flags;
    if let Err(err) = init_empty(ftl) {
        let errno = err.raw_os_error().unwrap_or(libc::EIO);
        pr_err!("block FTL setup failed (errno: {})", errno);
        cleanup_open(ftl);
        return -errno;
    }

    let checkpoint = checkpoint::checkpoint_path(name);
    if let Some(path) = checkpoint.as_deref() {
        match checkpoint::load(ftl, path) {
            Ok(true) => pr_debug!("checkpoint {} loaded", path),
            Ok(false) => pr_debug!("no usable checkpoint at {}", path),
            Err(err) => pr_warn!(
                "checkpoint {} cannot be read ({}), starting from an empty mapping",
                path,
                err
            ),
        }
    }
    ftl.checkpoint = checkpoint;
    0
}

/// Open the block FTL on its device, initialize geometry, and load its
/// clean-close checkpoint when `name` gives a usable path.
///
/// Returns `0` on success or a negated errno. A failing setup closes the
/// device again and leaves no mapping state. A malformed checkpoint is logged
/// and the FTL starts with an empty mapping.
///
/// # Safety
/// `ftl` is a live, unmoved block FTL with a device installed, and `name` is
/// `NULL` or a NUL-terminated string.
pub unsafe fn open(ftl: *mut BlockFtl, name: *const c_char, flags: c_int) -> c_int {
    let Some(ftl) = ftl.as_mut() else {
        pr_err!("block FTL is NULL");
        return -libc::EINVAL;
    };
    open_impl(ftl, name, flags)
}

/// Close the block FTL: save the checkpoint when open, clear all mapping state,
/// and close the device.
///
/// Returns the device close result or `0` when there is no device. A checkpoint
/// save failure is logged and does not fail close.
///
/// # Safety
/// `ftl` is `NULL` or a live block FTL with no other caller using it while this
/// runs.
pub unsafe fn close(ftl: *mut BlockFtl) -> c_int {
    if ftl.is_null() {
        pr_err!("block FTL is NULL");
        return -libc::EINVAL;
    }
    let dev = (*ftl).dev;

    // SAFETY: `ftl` is live from the null check and the caller gives this
    // function exclusive access to it.
    let mut lock = unsafe { BlockFtlLock::acquire(ftl) };
    let ftl_ref = lock.get();
    if !ftl_ref.block_map.is_empty() {
        if let Some(path) = ftl_ref.checkpoint.take() {
            match checkpoint::save(ftl_ref, &path) {
                Ok(()) => pr_debug!("checkpoint {} saved", path),
                Err(err) => pr_warn!("checkpoint {} cannot be written ({})", path, err),
            }
        }
    }
    clear_state(ftl_ref);
    drop(lock);

    if dev.is_null() {
        return 0;
    }
    // SAFETY: `dev` is the live device installed by the block module init.
    let ops = unsafe { (*dev).d_op.as_ref() };
    let Some(close) = ops.and_then(|ops| ops.close) else {
        pr_err!("device backend has no close operation");
        return -libc::ENODEV;
    };
    // SAFETY: `dev` is live and its backend installed this close hook.
    unsafe { close(dev) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_splits_capacity_and_rejects_invalid_values() {
        assert_eq!(
            derive_geometry(4, 4, 2, 64).unwrap(),
            Geometry {
                log_slots: 1,
                logical_blocks: 2,
                segment_size: 128,
                capacity: 256,
            }
        );
        assert_eq!(
            derive_geometry(64, 64, 2048, 8192).unwrap(),
            Geometry {
                log_slots: 8,
                logical_blocks: 55,
                segment_size: 16 * 1024 * 1024,
                capacity: 55 * 16 * 1024 * 1024,
            }
        );

        let too_many = (1usize << DEVICE_NR_BLOCKS_BITS).saturating_add(1);
        assert_eq!(
            derive_geometry(too_many, 3, 2, 64)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            derive_geometry(4, 4, 0, 64).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            derive_geometry(4, 4, 2, 0).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            derive_geometry(4, 2, 2, 64).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
    }
}
