//! Page FTL core lifecycle, checkpoint and request dispatch, ported from
//! `ftl/page/page-core.c`.
//!
//! [`open`], [`close`] and [`submit_request`] mirror C's `page_ftl_open`,
//! `page_ftl_close` and `page_ftl_submit_request`. The statics mirror the
//! file's: `alloc_bitmap`, `init_segment`, `init_map`, the GC thread's
//! `gc_thread_iteration` turn and `gc_pass` body, and `checkpoint_save` /
//! `checkpoint_load`. C's `page_ftl_segment_data_init` lives here as
//! [`segment_data_init`], which [`crate::ftl::page_gc`] calls.
//! `page_ftl_free_segments` and `page_ftl_init_bus_lock` have no port: the
//! buffers are owned here and the lock array is deleted (see the deviations in
//! [`crate::ftl`]).

use core::ffi::{c_char, c_int, c_void};
use core::mem::size_of;
use core::ptr;
use core::sync::atomic::Ordering;
use core::time::Duration;
use std::collections::HashSet;
use std::ffi::CStr;
use std::io;
use std::io::Read;
use std::io::Write;
use std::sync::{Mutex, MutexGuard};

use crate::bits;
use crate::crc32;
use crate::device::{device_address, device_request, DeviceDirection, PADDR_EMPTY};
use crate::ftl::page_cache::PageCache;
use crate::ftl::page_gc;
use crate::ftl::page_read;
use crate::ftl::page_write;
use crate::ftl::{
    PageFtl, PageFtlLock, PageFtlSegment, PAGE_FTL_CACHE_PAGES, PAGE_FTL_GC_RATIO,
    PAGE_FTL_GC_THRESHOLD,
};
use crate::{pr_debug, pr_err, pr_warn};

/// C's `CRC32_INIT` (`include/crc32.h:9`), the seed of the checkpoint's
/// checksum.
const CRC32_INIT: u32 = 0xFFFF_FFFF;

/// C's `req.tv_sec = 1` (`ftl/page/page-core.c:35`), the pause between two GC
/// thread turns.
const GC_THREAD_INTERVAL: Duration = Duration::from_secs(1);

/// The FTLs whose collector has been asked to stop, keyed by FTL address.
///
/// C keeps one `static int is_gc_thread_exit` for the whole process
/// (`ftl/page/page-core.c:24`), so one FTL's close (`:422`) stops every
/// collector. Keying by FTL here lets two FTLs shut down independently.
/// `close` removes the key after the join.
static GC_THREAD_STOP: Mutex<Option<HashSet<usize>>> = Mutex::new(None);

/// The GC thread stop set, taken through [`crate::ftl::lock_recover`]. The set
/// holds addresses whose updates cannot panic, so recovery only ever sees a
/// poison another thread left behind.
fn gc_thread_stop() -> MutexGuard<'static, Option<HashSet<usize>>> {
    crate::ftl::lock_recover(&GC_THREAD_STOP)
}

/// Ask the collector of the FTL at `key` to stop, C's
/// `__atomic_store_n(&is_gc_thread_exit, 1)`.
fn request_gc_stop(key: usize) {
    gc_thread_stop()
        .get_or_insert_with(HashSet::new)
        .insert(key);
}

/// Forget the stop request of the FTL at `key`, C's
/// `__atomic_store_n(&is_gc_thread_exit, 0)`.
fn clear_gc_stop(key: usize) {
    if let Some(stops) = gc_thread_stop().as_mut() {
        stops.remove(&key);
    }
}

/// Whether the collector of the FTL at `key` has been asked to stop, C's
/// `__atomic_load_n(&is_gc_thread_exit)`.
fn gc_stop_requested(key: usize) -> bool {
    gc_thread_stop()
        .as_ref()
        .is_some_and(|stops| stops.contains(&key))
}

/// Checkpoint file magic, `PFTC` read as a little endian word.
const CHECKPOINT_MAGIC: u32 = 0x5046_5443;

/// Checkpoint layout version, so a later format can reject an older file
/// instead of misreading it.
const CHECKPOINT_VERSION: u32 = 1;

/// Offset of the CRC32 field inside the header.
const CHECKPOINT_CRC_OFFSET: usize = 4 + 4 + 8 + 8 + 8 + 8;

/// Bytes before the body: magic, version, `alloc_segnum`, the segment count,
/// the pages per segment, the entry count and the CRC32 of the whole file
/// except that field.
///
/// The geometry is part of the file because the entry count alone does not
/// identify the device it came from: a `1 x 8` and a `2 x 4` device share an
/// entry count, and applying one device's entries to the other would place them
/// in the wrong segment.
const CHECKPOINT_HEADER_BYTES: usize = CHECKPOINT_CRC_OFFSET + 4;

/// The checkpoint file of the device called `name`, or `None` when the caller
/// passed no name and the FTL therefore persists nothing.
fn checkpoint_path(name: *const c_char) -> Option<Box<str>> {
    if name.is_null() {
        return None;
    }
    // SAFETY: `open` documents `name` as NULL or a NUL terminated string, and
    // the null check above handles the first case.
    let name = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    if name.is_empty() {
        return None;
    }
    Some(format!("{name}.ckpt").into_boxed_str())
}

/// C's `BITS_TO_UINT64_ALIGN` (`include/bits.h:17`): the bytes one bitmap of
/// `bits` bits takes, one `u64` bucket per 64 bits.
fn bits_to_bytes(bits: usize) -> usize {
    (bits / 64 + 1) * size_of::<u64>()
}

/// C's `page_ftl_alloc_bitmap` (`ftl/page/page-core.c:85`): a zeroed bitmap of
/// `bits` bits, or `None` where C reports `-ENOMEM` through its out parameter.
fn alloc_bitmap(bits: usize) -> Option<Vec<u64>> {
    let words = bits_to_bytes(bits) / size_of::<u64>();
    let mut bitmap = Vec::new();
    bitmap.try_reserve_exact(words).ok()?;
    bitmap.resize(words, 0);
    Some(bitmap)
}

/// C's `page_ftl_segment_data_init` (`ftl/page/page-core.c:110`): reset a
/// segment to empty: restore the free page count, clear the valid count and
/// `use_bits`, and drop the LPN list.
pub fn segment_data_init(pgftl: &mut PageFtl, segnum: usize) {
    let pages_per_segment = pgftl.dev().pages_per_segment();
    let segment = &mut pgftl.segments[segnum];

    segment
        .nr_free_pages
        .store(pages_per_segment as i32, Ordering::SeqCst);
    segment.nr_valid_pages.store(0, Ordering::SeqCst);
    segment.use_bits.fill(0);
    segment.lpn_list.clear();
}

/// C's `page_ftl_init_segment` (`ftl/page/page-core.c:134`): build the segment
/// array with one zeroed bitmap per segment.
///
/// The array is a local until every bitmap is built. C assigns `pgftl->segments`
/// only after the loop and leaks earlier bitmaps when a later one fails. A
/// failing bitmap here drops the local array and the bitmaps built so far.
fn init_segment(pgftl: &mut PageFtl) -> c_int {
    let nr_segments = pgftl.dev().nr_segments();
    let pages_per_segment = pgftl.dev().pages_per_segment();

    let mut segments: Vec<PageFtlSegment> = Vec::new();
    if segments.try_reserve_exact(nr_segments).is_err() {
        pr_err!("memory allocation failed");
        return -libc::ENOMEM;
    }

    for segnum in 0..nr_segments {
        let Some(use_bits) = alloc_bitmap(pages_per_segment) else {
            pr_err!("initialize the use bitmap failed (segnum: {})", segnum);
            return -libc::ENOMEM;
        };
        segments.push(PageFtlSegment::new(use_bits, pages_per_segment as i32));
        pr_debug!(
            "initialize the segment {} (bits: {}, size: {})",
            segnum,
            pages_per_segment,
            pages_per_segment / 8
        );
    }
    pgftl.segments = segments;

    0
}

/// C's `page_ftl_init_map` (`ftl/page/page-core.c:213`): allocate the L2P table
/// and point every entry at [`PADDR_EMPTY`].
fn init_map(pgftl: &mut PageFtl) -> c_int {
    let entries = pgftl.map_entries();

    let mut trans_map: Vec<u32> = Vec::new();
    if trans_map.try_reserve_exact(entries).is_err() {
        pr_err!("cannot allocate the memory for mapping table");
        return -libc::ENOMEM;
    }
    trans_map.resize(entries, PADDR_EMPTY);
    pgftl.trans_map = trans_map;

    0
}

/// C's `page_ftl_submit_request` (`ftl/page/page-core.c:329`): dispatch one
/// request to the read, write or collection path.
///
/// Returns C's `ssize_t`: 0 for an erase, the byte count the read or write
/// path reports, or a negated errno. The `&mut PageFtl` borrow replaces C's
/// `gc_mutex` hold across `page_ftl_do_gc`.
///
/// # Errors
/// `EINVAL` for a flag C does not define, otherwise the dispatched path's error.
pub fn submit_request(pgftl: &mut PageFtl, request: &mut device_request) -> io::Result<isize> {
    match request.direction() {
        Some(DeviceDirection::Write) => {
            page_write::write_page(pgftl, request).map(|len| len as isize)
        }
        Some(DeviceDirection::Read) => {
            page_read::read_page(pgftl, request, true).map(|len| len as isize)
        }
        Some(DeviceDirection::Erase) => page_gc::do_gc(pgftl).map(|()| 0),
        None => {
            pr_err!("invalid flag detected: {}", request.flag);
            Err(io::Error::from_raw_os_error(libc::EINVAL))
        }
    }
}

/// C's GC thread loop body (`ftl/page/page-core.c:57-71`): skip while more than
/// [`PAGE_FTL_GC_THRESHOLD`] of the pages are free, otherwise collect up to
/// [`PAGE_FTL_GC_RATIO`] of the segments. `page_ftl_do_gc` never reads its
/// request, so this builds one per pass where C reused one.
fn gc_pass(pgftl: &mut PageFtl) -> io::Result<isize> {
    let total_pages = pgftl.dev().total_pages();
    let free_pages = pgftl.free_pages();
    if free_pages as f64 > total_pages as f64 * PAGE_FTL_GC_THRESHOLD {
        return Ok(0);
    }

    // SAFETY: every field of `device_request` accepts an all-zero bit pattern,
    // and this request only carries the erase flag into `gc_from_list`.
    let mut request = unsafe { core::mem::MaybeUninit::<device_request>::zeroed().assume_init() };
    request.flag = DeviceDirection::Erase.into();
    page_gc::gc_from_list(pgftl, &mut request, PAGE_FTL_GC_RATIO)
}

/// One turn of C's GC thread loop after the sleep (`ftl/page/page-core.c:55-70`):
/// run one pass and stop when it fails. Returns whether the loop continues. The
/// thread checks the exit request before taking the lock, so this runs only
/// when no exit is asked.
fn gc_thread_iteration(pgftl: &mut PageFtl) -> bool {
    match gc_pass(pgftl) {
        Ok(_) => true,
        Err(err) => {
            let errno = err.raw_os_error().unwrap_or(libc::EIO);
            pr_err!(
                "critical garbage collection error detected (errno: {})",
                -errno
            );
            false
        }
    }
}

/// The FTL pointer the collector thread carries, as a `Send` handle.
///
/// A Rust thread's closure must be `Send` and [`PageFtl`] is not, so the
/// pointer is wrapped. C passed the same pointer to `pthread_create` with no
/// such bound. Safety follows C: the FTL stays alive and unmoved until the join
/// in [`close`], and the collector touches nothing but it.
struct GcThreadTarget(*mut PageFtl);

// SAFETY: `open` spawns the thread over an FTL it holds alive until `close`
// joins it, and `GcThreadTarget` is a plain pointer wrapper whose only
// operation is to be moved into that thread.
unsafe impl Send for GcThreadTarget {}

/// C's `page_ftl_gc_thread` (`ftl/page/page-core.c:33`): sleep, then run one
/// [`gc_thread_iteration`] until the exit flag is raised or a pass fails. The
/// target stays alive until the join in [`close`], the contract C's
/// `pthread_create` relies on.
fn gc_thread_main(target: GcThreadTarget) {
    let pgftl = target.0;
    assert!(!pgftl.is_null(), "the garbage collector has no page FTL");
    // No startup field read: `open` checked the device, and `close` may join
    // while the allocation is still owned.

    loop {
        std::thread::sleep(GC_THREAD_INTERVAL);
        let exit_requested = gc_stop_requested(pgftl as usize);
        // Leave before taking the FTL: `close` joins this thread while it
        // still holds the fixture, and an exit request needs no pass.
        if exit_requested {
            break;
        }
        // C's thread reaches the FTL through `page_ftl_gc_from_list`, which
        // takes `pgftl->mutex` itself (`page-gc.c:259`, `:283`). The native
        // path owns the borrow, so the mutex is held here.
        // SAFETY: the target FTL stays live and unmoved until `close` joins
        // this thread.
        let mut lock = unsafe { PageFtlLock::acquire(pgftl) };
        if !gc_thread_iteration(lock.get()) {
            break;
        }
    }
}

/// Save `pgftl`'s L2P table and segment state to `path`.
///
/// Layout, little endian: magic, version, `alloc_segnum`, segment count, pages
/// per segment, entry count, CRC32 of everything but that field, then one
/// `uint32_t` per L2P slot and one free page count per segment. Storing the
/// geometry refuses a checkpoint from a device with the same page count but a
/// different split.
fn checkpoint_save(pgftl: &PageFtl, path: &str) -> io::Result<()> {
    let entries = pgftl.map_entries();
    let nr_segments = pgftl.dev().nr_segments();
    let pages_per_segment = pgftl.dev().pages_per_segment();
    let body_bytes = entries * size_of::<u32>() + nr_segments * size_of::<u32>();
    let mut buffer = Vec::with_capacity(CHECKPOINT_HEADER_BYTES + body_bytes);

    buffer.extend_from_slice(&CHECKPOINT_MAGIC.to_le_bytes());
    buffer.extend_from_slice(&CHECKPOINT_VERSION.to_le_bytes());
    buffer.extend_from_slice(&pgftl.alloc_segnum.to_le_bytes());
    buffer.extend_from_slice(&(nr_segments as u64).to_le_bytes());
    buffer.extend_from_slice(&(pages_per_segment as u64).to_le_bytes());
    buffer.extend_from_slice(&(entries as u64).to_le_bytes());
    buffer.extend_from_slice(&0u32.to_le_bytes());
    for entry in &pgftl.trans_map[..entries] {
        buffer.extend_from_slice(&entry.to_le_bytes());
    }
    for segment in &pgftl.segments[..nr_segments] {
        // Programmed pages are the prefix below the free count, so the count
        // rebuilds `use_bits`. Clamped to that range: the load refuses a file
        // outside it, and a broken counter must not make the whole file
        // unreadable.
        let free = segment.free_pages().clamp(0, pages_per_segment as i32);
        buffer.extend_from_slice(&(free as u32).to_le_bytes());
    }

    let crc = checkpoint_crc(
        &buffer[..CHECKPOINT_CRC_OFFSET],
        &buffer[CHECKPOINT_HEADER_BYTES..],
    );
    buffer[CHECKPOINT_CRC_OFFSET..CHECKPOINT_HEADER_BYTES].copy_from_slice(&crc.to_le_bytes());

    // Atomic replacement: write a sibling, then rename over the target, so a
    // crash or full disk cannot destroy the last good copy. The temporary is
    // removed on a failed write and left for the next save on a failed rename.
    let temporary = format!("{path}.tmp");
    let result = (|| -> io::Result<()> {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(&buffer)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// The checkpoint checksum: `before_crc` is the header up to the checksum
/// field, `body` everything after it. `crc32`'s incremental form takes the
/// previous result with its final xor undone (`src/crc32.rs`).
fn checkpoint_crc(before_crc: &[u8], body: &[u8]) -> u32 {
    // SAFETY: both slices are live for the duration of their calls.
    let crc = unsafe {
        crc32::crc32(
            before_crc.as_ptr() as *const c_void,
            before_crc.len(),
            CRC32_INIT,
        )
    };
    // SAFETY: `body` is live for the duration of this call.
    unsafe {
        crc32::crc32(
            body.as_ptr() as *const c_void,
            body.len(),
            crc ^ 0xFFFF_FFFF,
        )
    }
}

/// Load the checkpoint at `path` into `pgftl`.
///
/// Returns `false` for a missing, foreign, truncated, oversized or
/// inconsistent file: wrong magic or version, another geometry or entry count,
/// a bad checksum, an allocation cursor or free page count outside range, or an
/// entry the mapping cannot honour. Each leaves the empty mapping in place,
/// which is C's start state, since C never fails `page_ftl_open` for a storage
/// problem (`ftl/page/page-core.c:238`).
///
/// The checksum covers the header and body, so a corrupted `alloc_segnum` is
/// caught. The body is read only after the header's geometry and entry count
/// are checked against the device, so a foreign file cannot size an allocation
/// here.
///
/// # Errors
/// The read error when the file exists but cannot be read.
fn checkpoint_load(pgftl: &mut PageFtl, path: &str) -> io::Result<bool> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };

    let mut header = [0u8; CHECKPOINT_HEADER_BYTES];
    match file.read_exact(&mut header) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
            pr_warn!("checkpoint {} is shorter than its header", path);
            return Ok(false);
        }
        Err(err) => return Err(err),
    }
    let word = |offset: usize| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
    let long = |offset: usize| u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap());

    if word(0) != CHECKPOINT_MAGIC {
        pr_warn!("checkpoint {} has a foreign magic", path);
        return Ok(false);
    }
    if word(4) != CHECKPOINT_VERSION {
        pr_warn!(
            "checkpoint {} has version {} (expected {})",
            path,
            word(4),
            CHECKPOINT_VERSION
        );
        return Ok(false);
    }
    let alloc_segnum = long(8);
    let nr_segments = long(16);
    let pages_per_segment = long(24);
    let nr_entries = long(32);
    let stored_crc = word(CHECKPOINT_CRC_OFFSET);

    let entries = pgftl.map_entries();
    let segments = pgftl.dev().nr_segments();
    let pages = pgftl.dev().pages_per_segment();
    if nr_segments != segments as u64 || pages_per_segment != pages as u64 {
        pr_warn!(
            "checkpoint {} holds a {} x {} device (expected {} x {})",
            path,
            nr_segments,
            pages_per_segment,
            segments,
            pages
        );
        return Ok(false);
    }
    if nr_entries != entries as u64 {
        pr_warn!(
            "checkpoint {} holds {} entries (expected {})",
            path,
            nr_entries,
            entries
        );
        return Ok(false);
    }

    // Both sizes come from the device, never the file, so the body read cannot
    // be enlarged by the file it checks.
    let entries_bytes = entries * size_of::<u32>();
    let frees_bytes = segments * size_of::<u32>();
    let expected = CHECKPOINT_HEADER_BYTES + entries_bytes + frees_bytes;
    if file.metadata()?.len() != expected as u64 {
        pr_warn!("checkpoint {} is not {} bytes long", path, expected);
        return Ok(false);
    }
    let mut body = vec![0u8; entries_bytes + frees_bytes];
    if let Err(err) = file.read_exact(&mut body) {
        pr_warn!("checkpoint {} cannot be read ({})", path, err);
        return Ok(false);
    }

    if checkpoint_crc(&header[..CHECKPOINT_CRC_OFFSET], &body) != stored_crc {
        pr_warn!("checkpoint {} checksum mismatch", path);
        return Ok(false);
    }
    if alloc_segnum >= nr_segments {
        pr_warn!(
            "checkpoint {} allocates segment {} of {}",
            path,
            alloc_segnum,
            nr_segments
        );
        return Ok(false);
    }
    let mut free_pages = Vec::with_capacity(segments);
    for segnum in 0..segments {
        let offset = entries_bytes + segnum * size_of::<u32>();
        let free = u32::from_le_bytes(body[offset..offset + 4].try_into().unwrap());
        if free > pages as u32 {
            pr_warn!(
                "checkpoint {} frees {} pages of segment {} (max {})",
                path,
                free,
                segnum,
                pages
            );
            return Ok(false);
        }
        free_pages.push(free);
    }

    for (lpn, slot) in pgftl.trans_map[..entries].iter_mut().enumerate() {
        let offset = lpn * size_of::<u32>();
        *slot = u32::from_le_bytes(body[offset..offset + 4].try_into().unwrap());
    }
    pgftl.alloc_segnum = alloc_segnum;
    restore_segments(pgftl, &free_pages);

    Ok(true)
}

/// Install a loaded L2P table and the per-segment free page counts.
///
/// `use_bits` is rebuilt from the free counts, not the mapping. A page an
/// overwrite invalidated is still programmed until the erase
/// (`ftl/page/page-write.c:43-47`), so the mapping alone would present it as
/// free and the next allocation would program it twice. Programmed pages are
/// the prefix below `pages_per_segment - free`: the allocator takes the lowest
/// zero bit and only an erase clears a bit.
///
/// The walk then fills the GC `lpn_list`s and valid counters, dropping an entry
/// outside the segment array, on an unprogrammed page, or when an earlier entry
/// claimed the page. C drops nothing, having no recovery. The last case needs
/// the set below: two entries on one page would count it twice and send the
/// collector after a segment that does not hold the pages it claims.
fn restore_segments(pgftl: &mut PageFtl, free_pages: &[u32]) {
    let pages_per_segment = pgftl.dev().pages_per_segment();
    let nr_segments = pgftl.dev().nr_segments();
    let mut claimed = HashSet::new();

    for (segnum, free) in free_pages.iter().enumerate() {
        segment_data_init(pgftl, segnum);
        let programmed = pages_per_segment as u32 - free;
        let segment = &mut pgftl.segments[segnum];
        segment.nr_free_pages.store(*free as i32, Ordering::SeqCst);
        for page in 0..programmed as u64 {
            bits::set_bit(&mut segment.use_bits, page);
        }
    }

    for lpn in 0..pgftl.map_entries() {
        let paddr = pgftl.trans_map[lpn];
        if paddr == PADDR_EMPTY {
            continue;
        }
        let address = device_address::from(paddr);
        let segnum = address.block() as usize;
        let programmed = if segnum < nr_segments {
            pages_per_segment as u32 - free_pages[segnum]
        } else {
            0
        };
        let page = address.segment_page();
        if segnum >= nr_segments || page >= programmed {
            pr_warn!("checkpoint entry {} points outside a programmed page", lpn);
            pgftl.trans_map[lpn] = PADDR_EMPTY;
            continue;
        }
        if !claimed.insert(paddr) {
            pr_warn!("checkpoint entry {} repeats page {}", lpn, paddr);
            pgftl.trans_map[lpn] = PADDR_EMPTY;
            continue;
        }

        let segment = &mut pgftl.segments[segnum];
        segment.nr_valid_pages.fetch_add(1, Ordering::SeqCst);
        segment.lpn_list.push(lpn);
    }
}

/// Apply the checkpoint `name` names, if any. A failure is C's start state plus
/// a warning: an unreadable checkpoint must not fail a valid open.
fn load_checkpoint(pgftl: &mut PageFtl, name: *const c_char) {
    let Some(path) = checkpoint_path(name) else {
        return;
    };
    match checkpoint_load(pgftl, &path) {
        Ok(true) => pr_debug!("checkpoint {} loaded", path),
        Ok(false) => pr_debug!("no checkpoint at {}", path),
        Err(err) => pr_warn!(
            "checkpoint {} cannot be read ({}), starting from an empty mapping",
            path,
            err
        ),
    }
}

/// Write the checkpoint `open` recorded in `pgftl`, if any.
///
/// Nothing is written when the FTL has no mapping table, which is the case when
/// `open` failed before the table was allocated. A failed write is logged and
/// ignored: an unwritable directory must not fail a successful close.
fn save_checkpoint(pgftl: &mut PageFtl) {
    if pgftl.trans_map.is_empty() {
        return;
    }
    let Some(path) = pgftl.checkpoint.take() else {
        return;
    };
    match checkpoint_save(pgftl, &path) {
        Ok(()) => pr_debug!("checkpoint {} saved", path),
        Err(err) => pr_warn!("checkpoint {} cannot be written ({})", path, err),
    }
}

/// Drop the checkpoint file, so the next `open` starts from C's empty mapping
/// instead of the state a broken run left behind. C has no recovery
/// (`ftl/page/page-core.c:238`). Taking the path out of the FTL keeps a later
/// `save_checkpoint` from writing one.
fn discard_checkpoint(pgftl: &mut PageFtl) {
    let Some(path) = pgftl.checkpoint.take() else {
        return;
    };
    match std::fs::remove_file(&*path) {
        Ok(()) => pr_warn!("checkpoint {} discarded, the next open starts empty", path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            pr_debug!("checkpoint {} is already gone", path)
        }
        Err(err) => pr_warn!("checkpoint {} cannot be removed ({})", path, err),
    }
}

/// C's `page_ftl_open` (`ftl/page/page-core.c:240`): bring an FTL up on its
/// `dev`.
///
/// Returns 0 or a negated errno. A failure releases everything by running
/// [`close`], C's `exception` label. This is the only open entry point: C
/// builds the FTL through `ffi_page_ftl_module_init` and reaches [`open`]
/// through the `flash_operations` table.
///
/// # Safety
/// `pgftl` is a live, unmoved FTL with a device or `NULL`, `name` is `NULL` or
/// a NUL terminated string, and the allocation stays alive and unmoved until
/// [`close`] joins the collector this call spawns.
pub unsafe fn open(pgftl: *mut PageFtl, name: *const c_char, flags: c_int) -> c_int {
    open_impl(pgftl, name, flags, true)
}

/// [`open`] with no collector thread. Tests that drive the FTL internals
/// directly hold a borrow without the lock, so a live collector would race. The
/// collector has its own tests.
///
/// # Safety
/// Same pointer and string contract as [`open`], without the thread lifetime.
#[cfg(test)]
unsafe fn open_without_collector(pgftl: *mut PageFtl, name: *const c_char, flags: c_int) -> c_int {
    open_impl(pgftl, name, flags, false)
}

/// # Safety
/// Same pointer and string contract as [`open`]. When `spawn_collector` is
/// true, the allocation must stay alive and unmoved until [`close`] joins the
/// collector.
unsafe fn open_impl(
    pgftl: *mut PageFtl,
    name: *const c_char,
    flags: c_int,
    spawn_collector: bool,
) -> c_int {
    let err = open_setup(&mut *pgftl, name, flags);
    if err != 0 {
        return open_failed(pgftl, err);
    }

    let key = pgftl as usize;
    clear_gc_stop(key);
    let checkpoint = checkpoint_path(name);
    if !spawn_collector {
        (*pgftl).checkpoint = checkpoint;
        return 0;
    }
    // C's `pthread_create`. The spawn error's errno is C's `status`, reported
    // negated. `EAGAIN` is the fallback for an `io::Error` that carries none,
    // the code resource exhaustion produces.
    let target = GcThreadTarget(pgftl);
    let collector = std::thread::Builder::new()
        // `Builder::name` takes a `String` on this toolchain.
        .name("page-ftl-gc".to_string())
        .spawn(move || gc_thread_main(target));
    match collector {
        Ok(handle) => {
            // Under the mutex, so an early-waking collector cannot be in a pass
            // while the owner writes these fields.
            let _guard = crate::ftl::lock_recover(&(*pgftl).mutex);
            (*pgftl).gc_thread = Some(handle);
            (*pgftl).checkpoint = checkpoint;
            0
        }
        Err(err) => {
            pr_err!("garbage collection thread creation failed");
            let errno = err.raw_os_error().unwrap_or(libc::EAGAIN);
            open_failed(pgftl, -errno)
        }
    }
}

/// The part of [`open`] that runs before the collector exists, so it may hold
/// the `&mut PageFtl`. Returns 0 or the negated errno [`open`] passes to
/// `close` through its exception path.
///
/// # Safety
/// `pgftl` is a live, unmoved FTL and `name` is `NULL` or a NUL terminated
/// string.
unsafe fn open_setup(pgftl: &mut PageFtl, name: *const c_char, flags: c_int) -> c_int {
    if pgftl.dev.is_null() {
        pr_err!("page FTL has no device");
        return -libc::EINVAL;
    }

    if flags & libc::O_CREAT == 0 {
        pr_warn!("current version needs to O_CREAT flag");
    }

    let dev = pgftl.dev;
    // SAFETY: `dev` is non-null from the check above, and `d_op` is NULL or a
    // live table installed by the backend.
    let Some(device_open) = (unsafe { (*dev).d_op.as_ref() }).and_then(|ops| ops.open) else {
        pr_err!("device open failed");
        return -libc::EINVAL;
    };
    // SAFETY: `dev` is live and `name` follows the open contract documented
    // above.
    if unsafe { device_open(dev, name, flags) } != 0 {
        pr_err!("device open failed");
        return -libc::EINVAL;
    }

    let mut err = init_map(pgftl);
    if err != 0 {
        return err;
    }
    err = init_segment(pgftl);
    if err != 0 {
        return err;
    }
    pgftl.gc_list = Vec::new();

    let nr_segments = pgftl.dev().nr_segments();
    let Some(gc_seg_bits) = alloc_bitmap(nr_segments) else {
        pr_err!("memory allocation failed");
        return -libc::ENOMEM;
    };
    pgftl.gc_seg_bits = gc_seg_bits;

    pgftl.o_flags = flags;
    let cache_pages = PAGE_FTL_CACHE_PAGES.min(pgftl.map_entries().saturating_sub(1));
    let Some(cache) = PageCache::try_new(cache_pages, pgftl.dev().page_size()) else {
        pr_err!("page cache allocation failed");
        return -libc::ENOMEM;
    };
    pgftl.cache = cache;
    load_checkpoint(pgftl, name);
    0
}

/// C's `open` exception path: release what the call allocated and report
/// `err`.
fn open_failed(pgftl: *mut PageFtl, err: c_int) -> c_int {
    // SAFETY: `open` owns the live, unmoved FTL pointer and no collector exists
    // when setup fails, which is the contract `close` expects.
    let _ = unsafe { close(pgftl) };
    err
}

/// C's `page_ftl_close` (`ftl/page/page-core.c:414`): save the checkpoint,
/// stop the GC thread, release every allocation and close the device.
///
/// A panicked collector left the mapping half updated, so this closes on an
/// empty mapping instead: log the panic, remove the checkpoint, and let the
/// next `open` start with nothing mapped, as C's always does.
///
/// Returns the device's result, and 0 when there is no device to close.
///
/// # Safety
/// `pgftl` came from [`open`] or is an empty structure, no other caller uses
/// it while this runs, and it stays alive and unmoved until the join ends.
pub unsafe fn close(pgftl: *mut PageFtl) -> c_int {
    let key = pgftl as usize;
    request_gc_stop(key);

    // Take the handle under the mutex: the collector may be in a pass, and
    // `gc_thread` sits in the allocation its borrow covers.
    let collector = {
        let _guard = crate::ftl::lock_recover(&(*pgftl).mutex);
        (*pgftl).gc_thread.take()
    };
    // C joins whatever `gc_thread` holds, including the zeroed field `open`
    // left behind on failure. The port joins only the thread it spawned and
    // takes the handle out, so a second close cannot join twice.
    let collector_panicked = match collector {
        Some(collector) => collector.join().is_err(),
        None => false,
    };
    clear_gc_stop(key);

    // The collector is gone, so the rest may borrow the FTL again.
    let pgftl = &mut *pgftl;

    if collector_panicked {
        // The panic makes the mapping untrustworthy: a pass that died mid way
        // can leave a half updated bitmap, free count or cursor, which the next
        // `open` would believe. C saves nothing, so the file goes and the next
        // open starts empty.
        pr_err!("the garbage collection thread panicked, discarding the checkpoint");
        discard_checkpoint(pgftl);
    } else {
        save_checkpoint(pgftl);
    }

    // C's `page_ftl_free_segments` and four `free` calls
    // (`ftl/page/page-core.c:382-405`, `:431-450`) become dropping the owned
    // buffers here: segment bitmaps and LPN lists, the segment array, the L2P
    // table, the GC list and `gc_seg_bits`.
    pgftl.segments = Vec::new();
    pgftl.trans_map = Vec::new();
    pgftl.gc_list = Vec::new();
    pgftl.gc_seg_bits = Vec::new();
    pgftl.cache.clear();

    // SAFETY: `dev` is non-null on the left of the condition, and a non-null
    // `d_op` points at the backend's vtable.
    if !pgftl.dev.is_null() && !unsafe { (*pgftl.dev).d_op }.is_null() {
        let dev = pgftl.dev;
        // SAFETY: the vtable pointer was just checked non-null.
        return match unsafe { (*(*dev).d_op).close } {
            // SAFETY: `dev` is the live device the vtable was installed into.
            Some(device_close) => unsafe { device_close(dev) },
            None => -libc::ENODEV,
        };
    }
    0
}

/// C-ABI entry point for [`submit_request`], mirroring C's
/// `page_ftl_submit_request`.
///
/// # Safety
/// `pgftl` is `NULL` or a live page FTL and `request` is `NULL` or a live
/// request.
#[no_mangle]
pub unsafe extern "C" fn ffi_page_ftl_submit_request(
    pgftl: *mut PageFtl,
    request: *mut device_request,
) -> isize {
    if pgftl.is_null() || request.is_null() {
        pr_err!("null detected");
        return -(libc::EINVAL as isize);
    }
    // SAFETY: the null checks above keep `pgftl` live and `PageFtlLock` holds
    // its mutex for this entry point.
    let mut lock = unsafe { PageFtlLock::acquire(pgftl) };
    match submit_request(lock.get(), &mut *request) {
        Ok(ret) => ret,
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as isize),
    }
}

/// C-ABI entry point for [`segment_data_init`], mirroring C's
/// `page_ftl_segment_data_init`.
///
/// # Safety
/// `pgftl` is `NULL` or a live page FTL and `segment` is `NULL` or points into
/// its segment array.
#[no_mangle]
pub unsafe extern "C" fn ffi_page_ftl_segment_data_init(
    pgftl: *mut PageFtl,
    segment: *mut PageFtlSegment,
) -> c_int {
    if pgftl.is_null() || segment.is_null() {
        pr_err!("page FTL or segment is null detected");
        return -libc::EINVAL;
    }

    // SAFETY: the null check above and the FFI contract keep `pgftl` live and
    // exclusively borrowed for this call.
    let pgftl = unsafe { &mut *pgftl };
    // C assumed `segment` is in `pgftl.segments` via `segment_number`
    // arithmetic. The lookup refuses an out-of-array pointer instead of
    // resetting at a computed offset.
    match pgftl
        .segments
        .iter()
        .position(|seg| ptr::eq(seg, segment as *const PageFtlSegment))
    {
        Some(segnum) => {
            segment_data_init(pgftl, segnum);
            0
        }
        None => {
            pr_err!("segment does not belong to the page FTL");
            -libc::EINVAL
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{Request, DEVICE_PAGE_SIZE};
    use crate::ftl::test_support::{self, CoreFixture};
    use core::sync::atomic::AtomicUsize;

    /// Two segments of four pages: small enough that a write and an overwrite
    /// reach the collection queue.
    const NR_SEGMENTS: usize = 2;
    const PAGES_PER_SEGMENT: usize = 4;
    /// Payload length every dispatch test uses.
    const LEN: usize = 16;
    /// The flag pair C's callers pass, `page-interface.c:192`.
    const FLAGS: c_int = libc::O_CREAT | libc::O_RDWR;

    /// A unique device name in the temporary directory. The ramdisk ignores the
    /// name, so only the checkpoint file lands there.
    fn checkpoint_name(tag: &str) -> String {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        format!(
            "{}/ftl-page-core-{}-{}-{}",
            std::env::temp_dir().display(),
            std::process::id(),
            tag,
            NEXT.fetch_add(1, Ordering::SeqCst)
        )
    }

    /// A request the dispatch can drive. `data` must outlive the call.
    fn request(flag: DeviceDirection, sector: usize, data: &mut [u8]) -> Request {
        let mut request = Request::new().expect("allocate a request");
        request.flag = flag.into();
        request.sector = sector;
        request.data_len = data.len();
        request.data = data.as_mut_ptr() as *mut c_void;
        request.end_rq = None;
        request
    }

    /// The bytes of a checkpoint holding `mapping` and per-segment `free_pages`,
    /// checksummed the way [`checkpoint_save`] does. `nr_segments` and
    /// `pages_per_segment` are the file's claim, so a test can pass a geometry
    /// the device it loads into does not have.
    fn checkpoint_image(
        nr_segments: u64,
        pages_per_segment: u64,
        alloc_segnum: u64,
        mapping: &[u32],
        free_pages: &[u32],
    ) -> Vec<u8> {
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&CHECKPOINT_MAGIC.to_le_bytes());
        buffer.extend_from_slice(&CHECKPOINT_VERSION.to_le_bytes());
        buffer.extend_from_slice(&alloc_segnum.to_le_bytes());
        buffer.extend_from_slice(&nr_segments.to_le_bytes());
        buffer.extend_from_slice(&pages_per_segment.to_le_bytes());
        buffer.extend_from_slice(&(mapping.len() as u64).to_le_bytes());
        buffer.extend_from_slice(&0u32.to_le_bytes());
        for entry in mapping {
            buffer.extend_from_slice(&entry.to_le_bytes());
        }
        for free in free_pages {
            buffer.extend_from_slice(&free.to_le_bytes());
        }
        let crc = checkpoint_crc(
            &buffer[..CHECKPOINT_CRC_OFFSET],
            &buffer[CHECKPOINT_HEADER_BYTES..],
        );
        buffer[CHECKPOINT_CRC_OFFSET..CHECKPOINT_HEADER_BYTES].copy_from_slice(&crc.to_le_bytes());
        buffer
    }

    /// A mapping of `NR_SEGMENTS * PAGES_PER_SEGMENT + 1` [`PADDR_EMPTY`]
    /// entries, the shape a checkpoint for [`opened_fixture`]'s geometry has.
    fn empty_mapping() -> Vec<u32> {
        vec![PADDR_EMPTY; NR_SEGMENTS * PAGES_PER_SEGMENT + 1]
    }

    /// An opened FTL of [`NR_SEGMENTS`] segments with [`PAGES_PER_SEGMENT`]
    /// pages each.
    fn opened_fixture() -> CoreFixture {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            },
            0
        );
        f
    }

    fn opened_fixture_with_collector() -> CoreFixture {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe { open(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS) },
            0
        );
        f
    }

    /// Whether `segment`'s `use_bits` bitmap is clear.
    fn use_bits_clear(segment: &PageFtlSegment) -> bool {
        segment.use_bits.iter().all(|&word| word == 0)
    }

    #[test]
    fn open_close_lifecycle_releases_every_resource() {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        let dev = f.dev;
        let key = core::ptr::addr_of!(*f.pgftl) as usize;

        assert_eq!(
            unsafe { open(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS) },
            0
        );

        // The device is open: its backend filled the store, bad segment bitmap
        // and geometry the FTL then read.
        assert!(!unsafe { (*dev).badseg_bitmap }.is_null());
        assert_eq!(unsafe { (*dev).info.package.nr_blocks }, NR_SEGMENTS);
        assert_eq!(
            unsafe { (*dev).info.package.block.nr_pages },
            PAGES_PER_SEGMENT
        );

        // The open holds no lock. The collector takes it once a second, so this
        // reads it in the same case C's `pthread_mutex_trylock` reads it.
        assert!(unsafe { (*core::ptr::addr_of!(*f.pgftl)).mutex.try_lock().is_ok() });
        {
            let mut lock = unsafe { PageFtlLock::acquire(core::ptr::addr_of_mut!(*f.pgftl)) };
            let pgftl = lock.get();
            assert!(!pgftl.trans_map.is_empty());
            assert_eq!(pgftl.map_entries(), NR_SEGMENTS * PAGES_PER_SEGMENT + 1);
            assert_eq!(pgftl.trans_map[0], PADDR_EMPTY);
            assert_eq!(pgftl.trans_map[pgftl.map_entries() - 1], PADDR_EMPTY);
            assert!(!pgftl.segments.is_empty());
            assert!(!pgftl.gc_seg_bits.is_empty());
            assert!(pgftl.gc_list.is_empty());
            assert_eq!(pgftl.alloc_segnum, 0);
            assert_eq!(pgftl.o_flags, FLAGS);
            assert_eq!(
                pgftl.cache.capacity(),
                PAGE_FTL_CACHE_PAGES.min(NR_SEGMENTS * PAGES_PER_SEGMENT)
            );
            assert!(pgftl.cache.is_empty());
            assert!(pgftl.gc_thread.is_some(), "the GC thread is running");
        }
        assert!(!gc_stop_requested(key));

        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);

        // Everything the open allocated is gone again and the thread is joined.
        let pgftl = f.pgftl.as_mut();
        assert!(pgftl.trans_map.is_empty());
        assert!(pgftl.segments.is_empty());
        assert!(pgftl.gc_seg_bits.is_empty());
        assert!(pgftl.gc_list.is_empty());
        assert!(pgftl.cache.is_empty());
        assert_eq!(pgftl.cache.capacity(), 0);
        assert!(pgftl.gc_thread.is_none());

        // The device is closed too: the ramdisk released its bitmap.
        assert!(unsafe { (*dev).badseg_bitmap }.is_null());

        // A second lifecycle without `O_CREAT`, which C warns about and
        // accepts. The open reinitializes everything the close released.
        assert_eq!(
            unsafe { open(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), libc::O_RDWR) },
            0
        );
        {
            let mut lock = unsafe { PageFtlLock::acquire(core::ptr::addr_of_mut!(*f.pgftl)) };
            let pgftl = lock.get();
            assert_eq!(pgftl.o_flags, libc::O_RDWR);
            assert!(!pgftl.trans_map.is_empty());
            assert!(!pgftl.segments.is_empty());
            assert!(pgftl.gc_thread.is_some());
        }
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        assert!(f.pgftl.trans_map.is_empty());
    }

    #[test]
    fn gc_stop_requests_are_per_ftl() {
        // C's one global flag means one FTL's close stops every collector
        // (`ftl/page/page-core.c:24`, `:422`). The port keys the request by
        // FTL, letting two FTLs shut down independently.
        let mut first = opened_fixture_with_collector();
        let mut second = opened_fixture_with_collector();
        let first_key = core::ptr::addr_of!(*first.pgftl) as usize;
        let second_key = core::ptr::addr_of!(*second.pgftl) as usize;
        assert_ne!(first_key, second_key);

        assert!(!gc_stop_requested(first_key));
        assert!(!gc_stop_requested(second_key));

        request_gc_stop(first_key);
        assert!(gc_stop_requested(first_key));
        assert!(!gc_stop_requested(second_key), "the request is keyed");

        // Both lifecycle ends join their own thread, and the close releases
        // the key it set.
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*first.pgftl)) }, 0);
        assert!(!gc_stop_requested(first_key));
        assert!(first.pgftl.gc_thread.is_none());
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*second.pgftl)) }, 0);
        assert!(!gc_stop_requested(second_key));
        assert!(second.pgftl.gc_thread.is_none());
    }

    #[test]
    fn a_panicking_collector_discards_the_checkpoint() {
        // A pass that panics mid way can leave a half updated bitmap, free
        // count or cursor, so the close that joins it must not persist that
        // state: it removes the checkpoint and the next open starts from C's
        // empty mapping (`ftl/page/page-core.c:238`).
        let name = checkpoint_name("panicked-collector");
        let name_c = std::ffi::CString::new(name.clone()).unwrap();
        let file = format!("{name}.ckpt");

        // A healthy checkpoint holding one mapped page, so there is state a
        // lazy close could persist.
        let mut mapping = empty_mapping();
        mapping[0] = device_address::from_segment_page(0, 0).lpn;
        let image = checkpoint_image(
            NR_SEGMENTS as u64,
            PAGES_PER_SEGMENT as u64,
            0,
            &mapping,
            &[PAGES_PER_SEGMENT as u32 - 1, PAGES_PER_SEGMENT as u32],
        );
        std::fs::write(&file, &image).unwrap();

        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe { open(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS) },
            0
        );
        {
            let mut lock = unsafe { PageFtlLock::acquire(core::ptr::addr_of_mut!(*f.pgftl)) };
            assert_ne!(
                lock.get().trans_map[0],
                PADDR_EMPTY,
                "the mapping is loaded"
            );
        }

        // Stop and join the open's collector, then install a handle that
        // panics on join, which `close` reports.
        let key = core::ptr::addr_of!(*f.pgftl) as usize;
        request_gc_stop(key);
        let f_ptr = core::ptr::addr_of_mut!(*f.pgftl);
        let collector = unsafe {
            let _guard = crate::ftl::lock_recover(&(*f_ptr).mutex);
            (*f_ptr)
                .gc_thread
                .take()
                .expect("the open spawned the collector")
        };
        collector.join().expect("the collector stops cleanly");
        clear_gc_stop(key);
        f.pgftl.gc_thread = Some(
            std::thread::Builder::new()
                .name("broken-collector".to_string())
                .spawn(|| panic!("the collector is broken"))
                .expect("spawn the broken collector"),
        );

        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        assert!(
            !std::path::Path::new(&file).exists(),
            "the panicked close removed the checkpoint"
        );

        // The next open finds no file, so the mapping is empty rather than the
        // one the checkpoint held before the panic.
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        assert!(
            f.pgftl.trans_map.iter().all(|&entry| entry == PADDR_EMPTY),
            "the next open starts from an empty mapping"
        );
        assert!(f.pgftl.segments.iter().all(use_bits_clear));
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn segment_and_bitmap_allocation_matches_c() {
        let mut f = CoreFixture::new(NR_SEGMENTS + 1, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            },
            0
        );

        let pgftl = f.pgftl.as_mut();
        let mut bitmaps = Vec::new();
        for segment in &pgftl.segments[..=NR_SEGMENTS] {
            assert!(!segment.use_bits.is_empty());
            assert_eq!(segment.free_pages(), PAGES_PER_SEGMENT as i32);
            assert_eq!(segment.nr_valid_pages.load(Ordering::SeqCst), 0);
            assert!(segment.lpn_list.is_empty());
            assert!(use_bits_clear(segment), "the bitmap starts zeroed");
            bitmaps.push(segment.use_bits.as_ptr() as usize);
        }
        bitmaps.sort_unstable();
        bitmaps.dedup();
        assert_eq!(bitmaps.len(), NR_SEGMENTS + 1, "one bitmap per segment");

        // The C ABI entry point resets a segment the way the erase path does.
        pgftl.segments[0].set_use_bit(3);
        pgftl.segments[0].nr_free_pages.store(0, Ordering::SeqCst);
        pgftl.segments[0]
            .nr_valid_pages
            .store(PAGES_PER_SEGMENT as i32, Ordering::SeqCst);
        pgftl.segments[0].lpn_list.push(1);

        let segment: *mut PageFtlSegment = &mut pgftl.segments[0];
        assert_eq!(unsafe { ffi_page_ftl_segment_data_init(pgftl, segment) }, 0);

        let segment = &pgftl.segments[0];
        assert_eq!(segment.free_pages(), PAGES_PER_SEGMENT as i32);
        assert_eq!(segment.nr_valid_pages.load(Ordering::SeqCst), 0);
        assert!(use_bits_clear(segment));
        assert!(segment.lpn_list.is_empty());
    }

    #[test]
    fn submit_request_dispatches_write_read_and_erase() {
        let mut f = opened_fixture();
        let pgftl = f.pgftl.as_mut();

        // A write maps the logical page to a page of the first segment.
        let mut payload = vec![0x5au8; LEN];
        let mut write_rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(submit_request(pgftl, &mut write_rq).unwrap(), LEN as isize);
        assert_eq!(
            pgftl.trans_map[0],
            device_address::from_segment_page(0, 0).lpn
        );
        assert_eq!(pgftl.segments[0].free_pages(), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(pgftl.segments[0].nr_valid_pages.load(Ordering::SeqCst), 1);

        // A read of the same logical page comes back through the read path.
        let mut buf = vec![0u8; LEN];
        let mut read_rq = request(DeviceDirection::Read, 0, &mut buf);
        assert_eq!(submit_request(pgftl, &mut read_rq).unwrap(), LEN as isize);
        assert_eq!(buf, payload);

        // An erase with nothing queued collects nothing and reports 0.
        let mut erase_rq = request(DeviceDirection::Erase, 0, &mut []);
        assert_eq!(submit_request(pgftl, &mut erase_rq).unwrap(), 0);
        assert_eq!(pgftl.segments[0].free_pages(), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(pgftl.segments[0].nr_valid_pages.load(Ordering::SeqCst), 1);

        // An undefined flag is C's `-EINVAL` (`page-core.c:372-374`).
        let mut bad_rq = request(DeviceDirection::Write, 0, &mut payload);
        bad_rq.flag = 3;
        assert_eq!(
            submit_request(pgftl, &mut bad_rq)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        unsafe {
            assert_eq!(
                ffi_page_ftl_submit_request(pgftl, bad_rq.as_ptr()),
                -(libc::EINVAL as isize)
            );
        }

        // A write and a read cross the C ABI with the byte counts C's callers
        // compare against (`ftl/page/page-interface.c:113-124`).
        let mut abi_payload = vec![0x5bu8; LEN];
        let abi_rq = request(DeviceDirection::Write, DEVICE_PAGE_SIZE, &mut abi_payload);
        assert_eq!(
            unsafe { ffi_page_ftl_submit_request(pgftl, abi_rq.as_ptr()) },
            LEN as isize
        );
        let mut abi_buf = vec![0u8; LEN];
        let abi_rq = request(DeviceDirection::Read, DEVICE_PAGE_SIZE, &mut abi_buf);
        assert_eq!(
            unsafe { ffi_page_ftl_submit_request(pgftl, abi_rq.as_ptr()) },
            LEN as isize
        );
        assert_eq!(abi_buf, abi_payload);

        // The write landed on a fresh page of the same segment.
        assert_eq!(pgftl.segments[0].free_pages(), PAGES_PER_SEGMENT as i32 - 2);
        assert_eq!(pgftl.segments[0].nr_valid_pages.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn erase_dispatch_collects_a_queued_segment() {
        let mut f = opened_fixture();
        let pgftl = f.pgftl.as_mut();

        // Fill the first segment, then overwrite its first page: the copy lands
        // in the second segment and queues the first for collection.
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut payload = vec![0x40 + lpn as u8; LEN];
            let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        }
        let mut payload = vec![0xa0u8; LEN];
        let mut rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);

        assert_eq!(pgftl.gc_list.len(), 1);

        // The erase dispatch routes to `page_ftl_do_gc`: the victim's three
        // remaining pages move, then the segment is erased and reset.
        let mut erase_rq = request(DeviceDirection::Erase, 0, &mut []);
        assert_eq!(submit_request(pgftl, &mut erase_rq).unwrap(), 0);

        let victim = &pgftl.segments[0];
        assert_eq!(victim.free_pages(), PAGES_PER_SEGMENT as i32);
        assert_eq!(victim.nr_valid_pages.load(Ordering::SeqCst), 0);
        assert!(use_bits_clear(victim));
        assert!(victim.lpn_list.is_empty());
        assert!(pgftl.gc_list.is_empty());
        assert_eq!(pgftl.gc_seg_bits[0], 0, "the gc bit is cleared");

        // Every logical page still resolves to its payload.
        let other = &pgftl.segments[1];
        assert_eq!(other.free_pages(), 0);
        assert_eq!(other.nr_valid_pages.load(Ordering::SeqCst), 4);
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut buf = vec![0u8; LEN];
            let mut rq = request(DeviceDirection::Read, lpn * DEVICE_PAGE_SIZE, &mut buf);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
            if lpn == 0 {
                assert_eq!(buf, vec![0xa0u8; LEN], "the overwritten page");
            } else {
                assert_eq!(buf, vec![0x40 + lpn as u8; LEN], "the relocated page");
            }
        }
    }

    #[test]
    fn gc_thread_iteration_runs_one_pass_or_stops() {
        // Twelve segments: C's ratio bound is `nr_segments * 0.1`, so a device
        // needs at least ten segments before a pass collects anything.
        const SEGMENTS: usize = 12;
        const FILL: usize = SEGMENTS * PAGES_PER_SEGMENT - 8;

        let mut f = CoreFixture::new(SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            },
            0
        );

        // The thread loop checks the exit request before this runs, so a pass
        // is the only thing left to test here.
        let pgftl = f.pgftl.as_mut();
        assert_eq!(pgftl.free_pages(), SEGMENTS * PAGES_PER_SEGMENT);

        // Above the threshold the pass is skipped (`page-core.c:57-61`): every
        // page is free.
        assert_eq!(gc_pass(pgftl).unwrap(), 0);
        assert!(pgftl.gc_list.is_empty());

        // Fill all but eight pages, then overwrite one page of the first
        // segment. Seven of forty eight pages are free, under the threshold, so
        // the pass runs.
        for lpn in 0..FILL {
            let mut payload = vec![0x11u8; LEN];
            let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        }
        let mut payload = vec![0x22u8; LEN];
        let mut rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);

        assert_eq!(pgftl.free_pages(), 7);
        assert_eq!(pgftl.gc_list.len(), 1);

        assert!(gc_thread_iteration(pgftl));

        // The victim was drained, relocated into the free tail and reset.
        let victim = &pgftl.segments[0];
        assert_eq!(victim.free_pages(), PAGES_PER_SEGMENT as i32);
        assert_eq!(victim.nr_valid_pages.load(Ordering::SeqCst), 0);
        assert!(victim.lpn_list.is_empty());
        assert!(pgftl.gc_list.is_empty());
        assert_eq!(pgftl.gc_seg_bits[0], 0, "the gc bit is cleared");
        // The erased segment's four pages are back, and the three relocated
        // pages took three of the free tail: 7 + 4 - 3.
        assert_eq!(pgftl.free_pages(), 8);

        // A failing pass stops the loop. Queue the victim by hand with an LPN
        // the mapping still holds and pin the counters under the threshold so
        // the pass reaches the copy.
        pgftl.segments[0].lpn_list.push(1);
        pgftl.segments[0].nr_valid_pages.store(1, Ordering::SeqCst);
        pgftl.gc_list.insert(0, 0);
        bits::set_bit(&mut pgftl.gc_seg_bits, 0);
        for segment in &pgftl.segments[..SEGMENTS] {
            segment.nr_free_pages.store(0, Ordering::SeqCst);
        }
        assert!(!unsafe { f.with_failing_read(|f| gc_thread_iteration(f.pgftl.as_mut())) });

        // The pass stopped where it failed: the victim was unlinked, its gc
        // bit is still raised, and nothing was relocated.
        assert!(f.pgftl.gc_list.is_empty());
        assert_eq!(f.pgftl.gc_seg_bits[0] & 1, 1, "the gc bit stays raised");
        assert_eq!(
            f.pgftl.segments[0].nr_free_pages.load(Ordering::SeqCst),
            0,
            "the victim's free pages stay pinned"
        );
    }

    #[test]
    fn close_releases_a_queued_gc_list_and_the_segment_lists() {
        // A segment queued for collection when the FTL is closed: C frees the
        // list (`page-core.c:442-445`) and each segment's LPN list
        // (`:431-435`, `:386-395`).
        let mut f = opened_fixture();
        let pgftl = f.pgftl.as_mut();
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut payload = vec![0x40 + lpn as u8; LEN];
            let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        }
        let mut payload = vec![0xa0u8; LEN];
        let mut rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);

        assert_eq!(pgftl.gc_list.len(), 1);
        assert!(!pgftl.segments[1].lpn_list.is_empty());

        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        assert!(f.pgftl.gc_list.is_empty());
        assert!(f.pgftl.segments.is_empty());
    }

    #[test]
    fn null_pointers_are_rejected_on_every_abi_entry() {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        let request = request(DeviceDirection::Write, 0, &mut []);
        let mut bare = PageFtl::new();

        unsafe {
            assert_eq!(
                open(core::ptr::addr_of_mut!(bare), ptr::null(), FLAGS),
                -libc::EINVAL,
                "a page FTL without a device"
            );
            assert_eq!(
                ffi_page_ftl_submit_request(ptr::null_mut(), request.as_ptr()),
                -libc::EINVAL as isize
            );
            assert_eq!(
                ffi_page_ftl_submit_request(f.pgftl.as_mut(), ptr::null_mut()),
                -(libc::EINVAL as isize)
            );
            assert_eq!(
                ffi_page_ftl_segment_data_init(ptr::null_mut(), ptr::null_mut()),
                -libc::EINVAL
            );
            assert_eq!(
                ffi_page_ftl_segment_data_init(f.pgftl.as_mut(), ptr::null_mut()),
                -libc::EINVAL
            );

            // Closing an FTL that was never opened has nothing to release, no
            // thread to join and reports the device's result.
            assert_eq!(close(core::ptr::addr_of_mut!(*f.pgftl)), 0);

            // The same without a device: nothing to close or release.
            assert_eq!(close(core::ptr::addr_of_mut!(bare)), 0);
        }

        // The guards ran before anything was touched.
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
        assert!(f.pgftl.gc_seg_bits.is_empty());
        assert!(f.pgftl.gc_thread.is_none());
    }

    #[test]
    fn failed_device_open_maps_to_einval_and_leaves_nothing_allocated() {
        // The device's own open fails.
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        let real = unsafe { &*(*f.dev).d_op };
        let failing = crate::device::device_operations {
            open: Some(test_support::failing_open),
            write: real.write,
            read: real.read,
            erase: real.erase,
            close: real.close,
        };
        let ret = unsafe {
            f.with_ops(&failing, |f| {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            })
        };
        assert_eq!(ret, -libc::EINVAL, "C maps every device failure to EINVAL");
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
        assert!(f.pgftl.gc_seg_bits.is_empty());
        assert!(f.pgftl.gc_thread.is_none());

        // A device with no operations at all.
        let empty = crate::device::device_operations {
            open: None,
            write: None,
            read: None,
            erase: None,
            close: None,
        };
        let ret = unsafe {
            f.with_ops(&empty, |f| {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            })
        };
        assert_eq!(ret, -libc::EINVAL);
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
        assert!(f.pgftl.gc_thread.is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri aborts on the huge reservation")]
    fn allocation_failure_is_reported_as_enomem() {
        // The L2P table is `(total_size / page_size + 1) * 4` bytes, so 2^44
        // segments of four pages ask for a 256TiB allocation, which `malloc`
        // refuses as C's `-ENOMEM` (`page-core.c:217-220`).
        let mut f = CoreFixture::new(1usize << 44, PAGES_PER_SEGMENT);
        let ret = unsafe {
            open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
        };
        assert_eq!(ret, -libc::ENOMEM);

        // The failed open released everything it had taken.
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
        assert!(f.pgftl.gc_seg_bits.is_empty());
        assert!(f.pgftl.gc_thread.is_none());
    }

    #[test]
    fn checkpoint_round_trip_recovers_the_mapping() {
        let name = checkpoint_name("round-trip");
        let name_c = std::ffi::CString::new(name.clone()).unwrap();
        let file = format!("{name}.ckpt");
        let _ = std::fs::remove_file(&file);

        // Two writes through the dispatch, then a close that saves the mapping.
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        let pgftl = f.pgftl.as_mut();
        for lpn in 0..2 {
            let mut payload = vec![0x30 + lpn as u8; LEN];
            let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        }
        let saved_map = [pgftl.trans_map[0], pgftl.trans_map[1]];
        let saved_segnum = pgftl.alloc_segnum;
        let saved = &pgftl.segments[0];
        let (saved_free, saved_valid, saved_list) = (
            saved.free_pages(),
            saved.nr_valid_pages.load(Ordering::SeqCst),
            saved.lpn_list.len(),
        );
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        assert!(std::path::Path::new(&file).exists(), "close wrote the file");

        // A fresh FTL on the same name starts from the checkpoint.
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        let pgftl = f.pgftl.as_mut();
        assert_eq!(pgftl.trans_map[0], saved_map[0]);
        assert_eq!(pgftl.trans_map[1], saved_map[1]);
        assert_eq!(pgftl.alloc_segnum, saved_segnum);
        let recovered = &pgftl.segments[0];
        assert_eq!(recovered.free_pages(), saved_free);
        assert_eq!(recovered.nr_valid_pages.load(Ordering::SeqCst), saved_valid);
        assert_eq!(recovered.lpn_list.len(), saved_list);
        assert!(!use_bits_clear(recovered), "the used bits are back");

        // The recovered accounting is live: the next write takes a fresh page.
        let mut payload = vec![0x99u8; LEN];
        let mut rq = request(DeviceDirection::Write, 2 * DEVICE_PAGE_SIZE, &mut payload);
        assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        assert_eq!(
            pgftl.trans_map[2],
            device_address::from_segment_page(0, 2).lpn
        );
        assert_eq!(pgftl.segments[0].free_pages(), PAGES_PER_SEGMENT as i32 - 3);
        assert_eq!(
            pgftl.segments[0].nr_valid_pages.load(Ordering::SeqCst),
            saved_valid + 1
        );

        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn checkpoint_keeps_a_programmed_page_out_of_the_allocator() {
        // An overwrite leaves the replaced page physically programmed but
        // unmapped: the write path clears only the mapping (`page-write.c:43-47`)
        // and only the erase reclaims the page. A `use_bits` rebuilt from the
        // mapping would see it as free and program it a second time, which the
        // write-once ramdisk refuses and real NAND corrupts.
        let name = checkpoint_name("programmed");
        let name_c = std::ffi::CString::new(name.clone()).unwrap();
        let file = format!("{name}.ckpt");
        let _ = std::fs::remove_file(&file);

        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        let pgftl = f.pgftl.as_mut();

        // Fill the first segment, then overwrite its first page: the copy lands
        // in the second segment and the first keeps four used bits, one unmapped.
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut payload = vec![0x40 + lpn as u8; LEN];
            let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        }
        let mut payload = vec![0xa0u8; LEN];
        let mut rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        assert_eq!(
            pgftl.trans_map[0],
            device_address::from_segment_page(1, 0).lpn
        );

        // Fill the second segment so no page is free, leaving the stale page
        // the only candidate a wrong rebuild could offer.
        for lpn in PAGES_PER_SEGMENT..2 * PAGES_PER_SEGMENT - 1 {
            let mut payload = vec![0x60 + lpn as u8; LEN];
            let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        }
        let first = &pgftl.segments[0];
        let second = &pgftl.segments[1];
        assert_eq!(first.free_pages(), 0);
        assert_eq!(first.nr_valid_pages.load(Ordering::SeqCst), 3);
        assert_eq!(first.use_bits[0], 0b1111, "all four pages are used");
        assert_eq!(second.free_pages(), 0);
        assert_eq!(second.use_bits[0], 0b1111);

        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);

        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        let pgftl = f.pgftl.as_mut();

        // The used bits and the free counts come back as they were, and the
        // mapping still points at the copy in the second segment.
        let first = &pgftl.segments[0];
        let second = &pgftl.segments[1];
        assert_eq!(first.use_bits[0], 0b1111, "the stale page stays used");
        assert_eq!(first.free_pages(), 0);
        assert_eq!(first.nr_valid_pages.load(Ordering::SeqCst), 3);
        assert_eq!(second.use_bits[0], 0b1111);
        assert_eq!(second.free_pages(), 0);
        assert_eq!(second.nr_valid_pages.load(Ordering::SeqCst), 4);
        assert_eq!(
            pgftl.trans_map[0],
            device_address::from_segment_page(1, 0).lpn
        );

        // Every page of both segments is used, so the allocator refuses the
        // write: `get_free_page` reports `PADDR_EMPTY` and the write path turns
        // that into `-EFAULT` (`page-write.c:190-192`). A mapping-based rebuild
        // would have offered the stale page and the device would refuse the
        // second program with `-EINVAL`.
        let mut payload = vec![0x99u8; LEN];
        let mut rq = request(DeviceDirection::Write, 7 * DEVICE_PAGE_SIZE, &mut payload);
        assert_eq!(
            submit_request(pgftl, &mut rq).unwrap_err().raw_os_error(),
            Some(libc::EFAULT)
        );

        // Nothing was handed out and nothing was reprogrammed.
        assert_eq!(pgftl.segments[0].use_bits[0], 0b1111);
        assert_eq!(pgftl.segments[0].free_pages(), 0);
        assert_eq!(pgftl.segments[0].nr_valid_pages.load(Ordering::SeqCst), 3);
        assert_eq!(pgftl.segments[1].use_bits[0], 0b1111);
        assert_eq!(pgftl.segments[1].free_pages(), 0);
        assert_eq!(pgftl.trans_map[7], PADDR_EMPTY);

        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn checkpoint_drops_a_duplicate_physical_page() {
        // Two entries on one page would count it twice in `nr_valid_pages` and
        // send the collector after pages the segment does not hold. Only a hand
        // written file can hold them. The second is dropped like an out of range
        // entry.
        let name = checkpoint_name("duplicate");
        let name_c = std::ffi::CString::new(name.clone()).unwrap();
        let file = format!("{name}.ckpt");

        let mut mapping = empty_mapping();
        let shared = device_address::from_segment_page(0, 1).lpn;
        mapping[1] = shared;
        mapping[2] = shared;
        let image = checkpoint_image(
            NR_SEGMENTS as u64,
            PAGES_PER_SEGMENT as u64,
            0,
            &mapping,
            &[2, PAGES_PER_SEGMENT as u32],
        );
        std::fs::write(&file, &image).unwrap();

        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );

        let pgftl = f.pgftl.as_mut();
        assert_eq!(pgftl.trans_map[1], shared, "the first entry stays");
        assert_eq!(pgftl.trans_map[2], PADDR_EMPTY, "the repeat is dropped");
        let segment = &pgftl.segments[0];
        assert_eq!(segment.nr_valid_pages.load(Ordering::SeqCst), 1);
        assert_eq!(segment.free_pages(), 2, "the free count stays as it came");
        assert_eq!(segment.lpn_list.len(), 1);

        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn checkpoint_rejects_a_file_from_another_geometry() {
        // Two devices with the same page and entry count but a different split,
        // 1 x 8 and 2 x 4. One's entries decode in range on the other and would
        // land in the wrong segment, so the header's geometry must refuse the
        // file.
        let name = checkpoint_name("geometry");
        let name_c = std::ffi::CString::new(name.clone()).unwrap();
        let file = format!("{name}.ckpt");
        let _ = std::fs::remove_file(&file);

        // A checkpoint the 1 x 8 device wrote itself.
        let mut f = CoreFixture::new(1, 8);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        let mut payload = vec![0x77u8; LEN];
        let mut rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(
            submit_request(f.pgftl.as_mut(), &mut rq).unwrap(),
            LEN as isize
        );
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        assert!(std::path::Path::new(&file).exists());

        // A 2 x 4 device must not apply it. Its entry count is the same, so
        // only the geometry check refuses this file. The geometry is read and
        // checked before the sizes.
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        let pgftl = f.pgftl.as_mut();
        for entry in &pgftl.trans_map[..pgftl.map_entries()] {
            assert_eq!(*entry, PADDR_EMPTY);
        }
        assert_eq!(pgftl.alloc_segnum, 0);
        for segment in &pgftl.segments[..NR_SEGMENTS] {
            assert_eq!(segment.free_pages(), PAGES_PER_SEGMENT as i32);
            assert_eq!(segment.nr_valid_pages.load(Ordering::SeqCst), 0);
        }
        std::mem::drop(f);

        // The same file resized for the 2 x 4 device: only the geometry check
        // stands between it and acceptance, since magic, version, entry count
        // and checksum are all right. It carries a mapping and a cursor so
        // acceptance would be visible.
        let mut mapping = empty_mapping();
        mapping[1] = device_address::from_segment_page(0, 0).lpn;
        let image = checkpoint_image(1, 8, 0, &mapping, &[3, PAGES_PER_SEGMENT as u32]);
        assert_eq!(image.len(), CHECKPOINT_HEADER_BYTES + 9 * 4 + 2 * 4);
        std::fs::write(&file, &image).unwrap();

        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        assert_eq!(f.pgftl.trans_map[1], PADDR_EMPTY);
        assert_eq!(f.pgftl.alloc_segnum, 0);
        assert_eq!(f.pgftl.segments[0].free_pages(), PAGES_PER_SEGMENT as i32);

        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn checkpoint_validation_falls_back_to_an_empty_mapping() {
        let name = checkpoint_name("validation");
        let name_c = std::ffi::CString::new(name.clone()).unwrap();
        let file = format!("{name}.ckpt");

        // Each file below fails one check, and everything before that check is
        // right, so the file reaches the branch it is built for.
        let valid = || {
            checkpoint_image(
                NR_SEGMENTS as u64,
                PAGES_PER_SEGMENT as u64,
                1,
                &empty_mapping(),
                &[PAGES_PER_SEGMENT as u32, PAGES_PER_SEGMENT as u32],
            )
        };
        let mut wrong_version = valid();
        wrong_version[4..8].copy_from_slice(&(CHECKPOINT_VERSION + 1).to_le_bytes());
        let mut wrong_entries = valid();
        wrong_entries[32..40].copy_from_slice(&7u64.to_le_bytes());
        let mut short_body = valid();
        short_body.truncate(short_body.len() - size_of::<u32>());
        let mut oversized = valid();
        oversized.extend_from_slice(&[0u8; 4096]);

        let cases: Vec<Vec<u8>> = vec![
            // No file at all.
            Vec::new(),
            // A header of zeros has a foreign magic.
            vec![0u8; CHECKPOINT_HEADER_BYTES],
            // Shorter than a header, so nothing is read into the body.
            vec![0u8; 10],
            // Same page count, another segment and page split.
            checkpoint_image(1, 8, 0, &empty_mapping(), &[0, 0]),
            // An allocation cursor at the segment array's end.
            checkpoint_image(
                NR_SEGMENTS as u64,
                PAGES_PER_SEGMENT as u64,
                NR_SEGMENTS as u64,
                &empty_mapping(),
                &[PAGES_PER_SEGMENT as u32, PAGES_PER_SEGMENT as u32],
            ),
            // A free page count above the segment's page count.
            checkpoint_image(
                NR_SEGMENTS as u64,
                PAGES_PER_SEGMENT as u64,
                0,
                &empty_mapping(),
                &[PAGES_PER_SEGMENT as u32 + 1, PAGES_PER_SEGMENT as u32],
            ),
            wrong_version,
            wrong_entries,
            short_body,
            oversized,
        ];

        for (index, case) in cases.iter().enumerate() {
            if case.is_empty() {
                let _ = std::fs::remove_file(&file);
            } else {
                std::fs::write(&file, case).unwrap();
            }
            let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
            assert_eq!(
                unsafe {
                    open_without_collector(
                        core::ptr::addr_of_mut!(*f.pgftl),
                        name_c.as_ptr(),
                        FLAGS,
                    )
                },
                0
            );
            let pgftl = f.pgftl.as_mut();
            for (lpn, entry) in pgftl.trans_map[..pgftl.map_entries()].iter().enumerate() {
                assert_eq!(*entry, PADDR_EMPTY, "case {index} entry {lpn}");
            }
            assert_eq!(pgftl.alloc_segnum, 0, "case {index}");
            assert_eq!(
                pgftl.segments[0].free_pages(),
                PAGES_PER_SEGMENT as i32,
                "case {index}"
            );
            std::mem::drop(f);
        }

        // One flipped byte in the body or the header is refused by the checksum,
        // which also covers the allocation cursor and the mapping.
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        let mut payload = vec![0x77u8; LEN];
        let mut rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(
            submit_request(f.pgftl.as_mut(), &mut rq).unwrap(),
            LEN as isize
        );
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        let whole = std::fs::read(&file).unwrap();

        for offset in [CHECKPOINT_HEADER_BYTES, 8] {
            let mut damaged = whole.clone();
            damaged[offset] ^= 0xff;
            std::fs::write(&file, &damaged).unwrap();

            let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
            assert_eq!(
                unsafe {
                    open_without_collector(
                        core::ptr::addr_of_mut!(*f.pgftl),
                        name_c.as_ptr(),
                        FLAGS,
                    )
                },
                0
            );
            assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY, "byte {offset}");
            assert_eq!(f.pgftl.alloc_segnum, 0, "byte {offset}");
        }

        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn checkpoint_restores_in_range_entries_and_drops_the_rest() {
        // A hand written checkpoint with a correct checksum. Only a file
        // another producer made reaches this. The port drops entries it cannot
        // honour: outside the array, on an unprogrammed page, or repeating a
        // page an earlier entry claimed.
        let name = checkpoint_name("out-of-range");
        let name_c = std::ffi::CString::new(name.clone()).unwrap();
        let file = format!("{name}.ckpt");

        // Segment 0 has three free pages, so one page of it is programmed, and
        // the entry that is applied takes it.
        let mut mapping = empty_mapping();
        let inside = device_address::from_segment_page(0, 0).lpn;
        let unprogrammed = device_address::from_segment_page(0, 3).lpn;
        let outside = device_address::from_segment_page(NR_SEGMENTS as u16 + 1, 0).lpn;
        mapping[1] = inside;
        mapping[2] = unprogrammed;
        mapping[3] = outside;
        mapping[4] = inside;

        let image = checkpoint_image(
            NR_SEGMENTS as u64,
            PAGES_PER_SEGMENT as u64,
            1,
            &mapping,
            &[PAGES_PER_SEGMENT as u32 - 1, PAGES_PER_SEGMENT as u32],
        );
        std::fs::write(&file, &image).unwrap();

        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );

        let pgftl = f.pgftl.as_mut();
        assert_eq!(pgftl.trans_map[1], inside, "the mapping is applied");
        assert_eq!(
            pgftl.trans_map[2], PADDR_EMPTY,
            "an entry on a page that is not programmed is dropped"
        );
        assert_eq!(
            pgftl.trans_map[3], PADDR_EMPTY,
            "an entry outside the device is dropped"
        );
        assert_eq!(
            pgftl.trans_map[4], PADDR_EMPTY,
            "an entry that repeats a page is dropped"
        );
        assert_eq!(pgftl.trans_map[0], PADDR_EMPTY);
        assert_eq!(pgftl.alloc_segnum, 1, "the cursor is applied");

        // The accounting of the entry that was applied is rebuilt, and the
        // programmed page of segment 0 is marked used.
        let segment = &pgftl.segments[0];
        assert_eq!(segment.free_pages(), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(segment.nr_valid_pages.load(Ordering::SeqCst), 1);
        assert_eq!(segment.lpn_list.len(), 1);
        assert_eq!(segment.use_bits[0], 0b0001);
        let empty = &pgftl.segments[1];
        assert_eq!(empty.free_pages(), PAGES_PER_SEGMENT as i32);
        assert_eq!(empty.nr_valid_pages.load(Ordering::SeqCst), 0);
        assert!(empty.lpn_list.is_empty());
        assert_eq!(empty.use_bits[0], 0);

        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn checkpoint_keeps_the_previous_file_when_the_next_save_fails() {
        // The replacement is atomic, so a save that cannot complete leaves the
        // last good file in place instead of truncating it into an empty
        // mapping.
        let name = checkpoint_name("atomic");
        let name_c = std::ffi::CString::new(name.clone()).unwrap();
        let file = format!("{name}.ckpt");
        let temporary = format!("{file}.tmp");
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&temporary);

        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        let mut payload = vec![0x12u8; LEN];
        let mut rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(
            submit_request(f.pgftl.as_mut(), &mut rq).unwrap(),
            LEN as isize
        );
        let saved_entry = f.pgftl.trans_map[0];
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        let saved = std::fs::read(&file).unwrap();

        // The next save cannot create its temporary, because that path is a
        // directory.
        std::fs::create_dir(&temporary).unwrap();
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        assert_eq!(f.pgftl.trans_map[0], saved_entry, "the load worked");

        // Give this FTL state that differs from the saved file, so a save that
        // wrote the target directly instead of renaming would leave different
        // bytes and fail the assertion below.
        let mut extra = vec![0x34u8; LEN];
        let mut rq = request(DeviceDirection::Write, DEVICE_PAGE_SIZE, &mut extra);
        assert_eq!(
            submit_request(f.pgftl.as_mut(), &mut rq).unwrap(),
            LEN as isize
        );
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);

        // The target still holds the last good checkpoint, byte for byte, and
        // it still loads.
        assert_eq!(std::fs::read(&file).unwrap(), saved);
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        assert_eq!(f.pgftl.trans_map[0], saved_entry);
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);

        let _ = std::fs::remove_dir(&temporary);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn checkpoint_failures_leave_open_and_close_successful() {
        // A checkpoint nothing can write: the directory does not exist, so the
        // load is skipped and the save fails without failing the close.
        let name = format!(
            "{}/ftl-page-core-{}/image",
            std::env::temp_dir().display(),
            std::process::id()
        );
        let name_c = std::ffi::CString::new(name).unwrap();
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);

        // A name that is not valid UTF-8 has no checkpoint path at all.
        let raw = std::ffi::CString::new(vec![0x80u8, 0xffu8]).unwrap();
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), raw.as_ptr(), FLAGS)
            },
            0
        );
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);

        // An empty name names no checkpoint either, so the port does not write
        // a `.ckpt` beside the device it was handed.
        let empty = std::ffi::CString::new("").unwrap();
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), empty.as_ptr(), FLAGS)
            },
            0
        );
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        assert!(!std::path::Path::new(".ckpt").exists());

        // A checkpoint path that exists but cannot be read, since it is a
        // directory: the load reports the read error and the save fails. Both
        // are warnings, so open and close still succeed.
        let name = checkpoint_name("directory");
        let name_c = std::ffi::CString::new(name.clone()).unwrap();
        let file = format!("{name}.ckpt");
        std::fs::create_dir(&file).unwrap();
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), name_c.as_ptr(), FLAGS)
            },
            0
        );
        assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY);
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        std::fs::remove_dir(&file).unwrap();
    }

    #[test]
    fn dispatch_rejects_a_logical_page_past_the_table() {
        // The dispatch reports the read and write paths' bound the same way:
        // a sector past the map never reaches the device.
        let mut f = opened_fixture();
        let pgftl = f.pgftl.as_mut();
        let page_size = pgftl.dev().page_size();
        let sector = pgftl.map_entries() * page_size;

        let mut payload = vec![0u8; LEN];
        let mut write_rq = request(DeviceDirection::Write, sector, &mut payload);
        assert_eq!(
            submit_request(pgftl, &mut write_rq)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );

        let mut buf = vec![0u8; LEN];
        let mut read_rq = request(DeviceDirection::Read, sector, &mut buf);
        assert_eq!(
            submit_request(pgftl, &mut read_rq)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );

        // The device never saw a request: the segments are untouched.
        for segment in &pgftl.segments[..NR_SEGMENTS] {
            assert_eq!(segment.free_pages(), PAGES_PER_SEGMENT as i32);
            assert_eq!(segment.nr_valid_pages.load(Ordering::SeqCst), 0);
        }
    }
}
