# Architecture

This is the internal shape of the library, not its user guide. Names below
are Rust items or C headers in the repository.

## 1. What the library is

The library is a NAND flash translation layer for Linux userspace with page
and block mapping modules. A caller hands it a byte offset and a length. The
page module splits that into page-sized requests, maps each logical page
number to a physical page address through the L2P table, and drives the
selected device backend one NAND operation at a time. The block module maps
logical blocks to segments and appends page updates to per-LBN log blocks
until a synchronous merge.

Three facts explain most of the code:

- **The mapping table is the whole state.** `PageFtl::trans_map` holds one
  `u32` physical address per logical page plus one terminator slot.
  `PADDR_EMPTY` means "not mapped".
- **A NAND page is programmed once between erases.** An overwrite reads the
  current page, splices the new bytes into a copy, writes that copy to a free
  page and invalidates the old mapping. A partial write prepares its page in a
  per-worker reusable buffer but still programs the whole physical page.
- **Space is reclaimed by segment.** A segment is one block across every bus
  and chip. A full segment joins the collection queue, and the collector copies
  its live pages elsewhere before erasing it.

## 2. Layer boundaries

Only the flash/module surface is a C ABI. Everything below it is Rust:

```mermaid
flowchart TD
    c["C consumer"]
    module["module.rs<br/>native module table"]
    ffi_module["ffi_module.rs<br/>ffi_module_init, ffi_module_exit"]
    ffi_flash["ffi_flash.rs<br/>flash_device, flash_operations, shims"]
    flash["flash.rs<br/>FlashHandle without unsafe"]
    ftl["ftl/page/interface.rs<br/>impl Ftl for PageFtlHandle"]
    page["ftl/page/<br/>PageFtl, PageRequest, core, read, write, gc, map"]
    block["ftl/block/<br/>block map, log blocks, merge, journal"]
    device["device/mod.rs<br/>Device, Board, DeviceBackend"]
    backends["ramdisk, file, bluedbm, zone, raspberry"]

    c -->|"module.h"| ffi_module
    c -->|"flash.h"| ffi_flash
    ffi_module -->|"native handle"| module
    ffi_module -->|"raw conversion"| ffi_flash
    module -->|"native handle"| flash
    ffi_flash --> flash
    flash -->|"Ftl trait"| ftl
    ftl --> page
    ftl --> block
    page -->|"Device trait"| device
    block -->|"Device trait"| device
    device -->|"DeviceBackend trait"| backends
```

### 2.1 Flash and module boundary

`include/module.h` declares `ffi_module_init` and `ffi_module_exit`.
`include/flash.h` declares `flash_device`, `flash_operations`,
`ffi_flash_module_init` and `ffi_flash_module_exit`. These are the public C
ABI entry points and layouts.

`src/module.rs` keeps a native table of factories of type
`fn(u64) -> Result<Box<dyn Ftl>, c_int>`. The table contains the page FTL
factory `ftl::page::interface::init_module` and the block FTL factory
`ftl::block::interface::init_module`. Both use the shared device selection in
`ftl::page::interface::device_from_flags`.

`src/ftl/mod.rs` defines the `Ftl` trait, the contract every FTL policy
implements. It covers `open`, `write`, `read`, `ioctl`, `close`, `flush`,
`teardown` and `total_size`, and requires `Send`. `src/flash.rs` is the
native interface: `FlashHandle` owns the shared `Arc<Mutex<()>>` and the
boxed `Option<Box<dyn Ftl>>` in a `RefCell`, with no C layouts or unsafe
blocks.

`src/ffi_flash.rs` owns the C boundary. It defines the `#[repr(C)]`
`flash_device` and `flash_operations` mirrors, the `FfiFlash` wrapper that
places `flash_device` first, `FLASH_OPS` and the raw-pointer shims. A C call
validates the raw pointer, converts the C arguments into a slice and
`Option<&CStr>`, then calls the safe `FlashHandle` interface under the handle
lock.

### 2.2 FTL layer

`src/ftl/page/mod.rs` defines the `PageFtl` structure, constants and
`PageRequest`. Its fields are the L2P table, the per-LPN reverse index into
each segment's `lpn_list`, segments, allocation cursor, collector queue,
reusable GC scratch storage, reserved segment count, journal state and the
`OnceCell<Device>` installed once during construction. Segment counters are
plain fields because every access holds the `PageFtlHandle` state mutex or an
exclusive `&mut PageFtl` borrow. `src/ftl/block/mod.rs` defines `BlockFtl`,
its block map, log blocks, segment roles, reserved segment count and journal
state.

`src/ftl/page/interface.rs` provides `PageFtlHandle` for production use. It
owns `Arc<Mutex<PageFtl>>` and an `AtomicBool` stop flag, and implements `Ftl`
by locking the state for each call. `Ftl for PageFtl` exists for direct tests
that open without a collector. A read or write splits the caller's slice into
one `PageRequest` per page touched. `PageRequest` borrows the payload rather
than carrying a raw C pointer.

`page::core` owns lifecycle, journal recovery, request dispatch and the
device flush operation. `page::read`, `page::write`, `page::gc` and `page::map`
implement the data paths and segment collection. `page::journal` owns the page
on-device record framing, checkpoint slots, replay and compaction. The
collector thread holds a clone of the shared `Arc<Mutex<PageFtl>>` state and
the stop flag, parks between passes, wakes when signalled, and locks the state
mutex for each pass. `ftl::block` owns lifecycle, mapping, log blocks,
synchronous merge, trim and its own on-device journal. The block module has no
background thread and implements `Ftl` directly.

### 2.3 Device layer

`src/device/mod.rs` defines the safe `DeviceBackend` trait with methods
`open`, `write`, `read`, `erase`, `close` and a default `flush`. `read` takes
`&self`, while the mutating methods take `&mut self`. Methods use safe values:
`Board`, `device_address` and byte slices.

`Board` owns the geometry and bad-segment bitmap. `Device` owns a `Board` and
one boxed `DeviceBackend`. `Device::read_page` takes `&self`, and the other
operations take `&mut self`. It implements the error mapping used by the FTL:
negative backend results become negated errno values, short writes become
`EIO`, and non-negative non-zero erase or flush status becomes `EIO`.

Backends implement `DeviceBackend`:

- `ramdisk` is the default in-memory backend.
- `file` is enabled by `--features file` and persists pages in a sparse file.
  `backend.file.direct` in `ftl.yaml` selects direct I/O on Linux and macOS.
- `bluedbm` is enabled by `--features bluedbm`. It uses an internal
  `ThreadCompletion` around libmemio callbacks.
- `zone` is enabled by `--features zone` and drives libzbd.
- `raspberry` is enabled by `--features raspberry` and drives libnand.

Backends contain no exported C symbols and receive no C structs or callbacks
between layers.

## 3. Ownership and lifetime

- `module_init_with` builds a `FlashHandle` from the boxed FTL.
  `ffi_module_init` hands out the raw `flash_device` pointer.
- `ffi_module_exit` recovers the handle, calls `Ftl::teardown`, and drops the
  allocation only when teardown returns zero. A failing teardown leaves the
  handle intact for a retry.
- `FlashHandle` owns the flash handle lock and the boxed FTL. Callback shims
  call its safe methods, which serialize the `RefCell` borrow behind that lock.
- `PageFtl` owns `Device`. `Device` owns `Board` and the boxed backend.
  Dropping the page FTL drops the backend and its buffers.
- `PageFtlHandle` owns `Arc<Mutex<PageFtl>>` and the collector stop flag. The
  collector locks the same mutex for one pass. `Ftl::close` sets the flag, takes
  and joins the collector handle, then runs `page::core::close_with_status`.
- `BlockFtl` owns `Device` directly and has no collector. Its `open` recovers
  the on-device checkpoint and journal. Its `close` compacts a dirty journal.
- The BlueDBM backend keeps its erase counters in a never-freed allocation
  because libmemio can report an erase completion after close. Page I/O uses a
  `ThreadCompletion` owned by the request and the waiting caller.
- The page and block FTLs reserve trailing device segments for two alternating
  checkpoint slots and one journal segment. Recovery reads only the device, so
  no host checkpoint file is used. A `no-journal` build selects the no-op
  journal modules and reserves no segments.

## 4. C ABI crossings

The C ABI surface is deliberately narrow. Rust source paths in the table are
under `src/`.

| Area | Exported items | Source |
| --- | --- | --- |
| Module | `ffi_module_init`, `ffi_module_exit` | `ffi_module.rs` |
| Flash | `ffi_flash_module_init`, `ffi_flash_module_exit` | `ffi_flash.rs` |
| Flash layouts | `flash_device`, `flash_operations` | `ffi_flash.rs` |
| Page command | `PAGE_FTL_IOCTL_TRIM` | `include/page.h` |
| Block command | `BLOCK_FTL_IOCTL_TRIM` | `include/block.h` |

`include/device.h`, `include/file.h`, the backend headers, the utility headers,
`include/ftl-config.h`, `include/page.h` module entry points and the old
`ffi_device_*`, `ffi_page_ftl_*` and backend `ffi_*` symbols were removed.
Internal code never passes a C struct, C vtable or C request between the flash,
FTL and device layers. Bitmap and CRC32 helpers are native Rust functions with
no C exports. `module::init` returns a native `FlashHandle` for Rust callers,
while the C module and flash shims stay as the compatibility boundary.

Inside the crate the remaining crossings are:

- `src/module.rs`: native module table and `module::init`, with no C symbols
  or raw pointers.
- `src/ffi_module.rs`: `ffi_module_init` checks the output pointer and
  converts the returned `FlashHandle` to `*mut flash_device`.
  `ffi_module_exit` recovers the handle and reports teardown status.
- `src/flash.rs`: the safe `FlashHandle` used by Rust callers. It owns the
  lock and the boxed FTL, with no C types or raw pointers.
- `src/ffi_flash.rs`: the `#[repr(C)]` mirrors, the `ffi_flash_*` init and exit
  functions, `FLASH_OPS` and the `shim_*` callbacks convert between C pointers
  and the safe `FlashHandle` interface. `flash_total_size` is a Rust-only
  helper for `nbd-ftl`.
- `src/ftl/page/interface.rs`: `device_from_flags` selects a concrete backend,
  and `init_module` wraps the resulting `PageFtl` in `PageFtlHandle` as
  `Box<dyn Ftl>`. `src/ftl/block/interface.rs` builds `BlockFtl` over the same
  device factory. The trait implementations receive slices and
  `Option<&CStr>`, not C pointers.
- `src/device/mod.rs` and the backends: no C symbols. Unsafe blocks are limited
  to the external libzbd, libmemio, libnand and syscall bindings, plus the
  `Send` marker for the raw-handle BlueDBM backend.

The `ffi_*` helpers that used to expose FTL read/write/dispatch and device
requests directly to Rust tests are gone. Tests call the native `Ftl`,
`PageFtl`, `FlashHandle` and `DeviceBackend` APIs. The `integration-test` and
`benchmark` binaries still drive the real C table through `flash->f_op`, while
`tests/integration.rs` uses the native `FlashHandle` interface.

## 5. Read path

1. The C caller invokes `flash->f_op->read`.
2. `flash::shim_read` validates the pointer and offset, builds a mutable slice,
   locks the handle and calls `Ftl::read`.
3. `PageFtl::read` splits the slice into one `PageRequest` per page and calls
   `page::read::read_page`.
4. `page::read::read_page` resolves the LPN, looks up `trans_map`, rejects an
   out-of-range LPN or page overflow, zero fills an unmapped page, and serves a
   matched clean cache entry without a device read. A miss reads the whole
   mapped page through `Device::read_page` and fills the cache when its
   `fill_cache` flag is set.
5. `Device` calls the boxed backend's `read`, converts a negative result to an
   errno and returns the result to the FTL.

A whole-page read hands the caller's slice directly to the backend. A partial
read reads the page into a separate page buffer, copies the requested subrange
and caches the whole page on a miss. The overwrite preparation and GC copy pass
`fill_cache = false`, so a page about to lose its mapping does not take a cache
entry. `page::map::update_map` invalidates the changed LPN. Cache capacity is
`PAGE_FTL_CACHE_PAGES` from `tuning.page.cache_pages`, capped to the user page
count, and zero disables the cache.

## 6. Write path

1. `PageFtl::write` splits the slice, builds `PageRequest`s and calls
   `page::core::submit_request`.
2. `page::write::write_page` validates the LPN and page bounds, allocates a free
   physical page through `page::map::get_free_page`, and for an already mapped
   LPN reads the old page into a reusable buffer. `get_free_page` derives the
   next sequential page from `nr_free_pages` and falls back to the `use_bits`
   scan, wrapping once, when that page is already used.
3. The new bytes are spliced into the whole-page buffer. A whole-page request
   uses the caller's slice directly.
4. `Device::write_page` calls the backend and maps a short write to `EIO`.
5. `update_metadata` invalidates the old mapping, appends the LPN to the new
   segment list and updates the L2P table through `page::map::update_map`, which
   also drops any clean cache entry for the LPN.
6. The write path appends a claim record before programming the page, flushes
   the journal after the device write, then appends a commit record before
   updating metadata. Recovery treats a claimed page without a commit as
   allocated but unmapped.
7. Invalidation queues a segment for GC once its free page count reaches zero.

## 7. Garbage collection

`page::gc::do_gc` sorts the GC queue by valid page count, takes the victim,
pins its free page count, copies each valid page through the read and write
paths, records erase begin, erases the segment through
`Device::erase_segment`, flushes the journal, resets segment metadata and the
GC bit, then records erase done. The copy loop reuses one page-sized buffer and
one victim LPN snapshot held on `PageFtl` for the FTL's lifetime instead of
allocating per live page. Recovery repeats an interrupted erase before
installing the mapping.

The collector thread parks until a signal, checks the per-handle stop flag, and
locks the shared `PageFtl` state mutex. It wakes when a write crosses
`PAGE_FTL_GC_THRESHOLD`, an invalidate queues a segment, or a synchronous
collection leaves more work. Each turn runs bounded passes, capped by
`PAGE_FTL_GC_RATIO` with a one-segment floor, until free pages recover above
the threshold or the GC list empties. User allocation stops at the relocation
reserve of `PAGE_FTL_GC_RESERVE_SEGMENTS` free segments. A write that reaches
the reserve runs one bounded collection pass, wakes the collector if work
remains, and fails with `EFAULT` when free pages are still at or below the
reserve or the queued victim's live pages do not fit in the remaining free
pages. `PAGE_FTL_IOCTL_TRIM` drives `page::gc::gc_from_list` directly under the
same state mutex.

## 8. Geometry and configuration

`ftl.yaml` is the source for page FTL GC tuning and the five backend sections,
each with its options and geometry.
`make config` regenerates `src/ftl_config.rs`, and `make check-config` detects
drift. Cargo features mirror the `USE_*_DEVICE` Makefile switches.
`USE_NO_JOURNAL=1` adds the `no-journal` feature for a volatile build without
journal or checkpoint segments. The geometry constants and page size are
compile-time values in the Rust crate. Page and block journal layouts, records
and recovery are described in [docs/journal.md](journal.md).

C consumers link `libftl_rust.a` and use the headers in `include/`. See
[docs/c-abi.md](c-abi.md) for the exported symbols and layout assertions.

## 9. Block FTL module

`src/ftl/block/` is the second module (`BLOCK_FTL_MODULE = 1`). `BlockFtl`
keeps `block_map[L]`, `log_of[L]`, `M` log blocks, one `SegmentKind` per user
segment, a free-segment deque, a quarantine bitmap and the block journal
state. The physical block is one device segment. The trailing journal and
checkpoint segments live outside the user segment array.

`core::derive_geometry` computes `M = max(1, N / 8)` log blocks and
`L = N - M - 1` logical blocks, where `N` is the usable segment count. Logical
capacity is `L * pages_per_segment * page_size`. `open` rejects zero page
size or pages per segment, a segment count past the block address field,
fewer than `M + 2` usable segments, and arithmetic overflow. Quarantined
segments still count in `N` and stay out of the free list, so later merges can
return `ENOSPC`.

A lookup checks the LBN's active log block `page_map[offset]` first, then the
data segment page at `offset`. Unmapped reads zero fill. A partial write
reads the newest logical page through the same lookup into a reusable worker
buffer, splices the new bytes and programs the whole page into the LBN's log
block. A whole-page write programs the caller's bytes directly. Each log
append records and flushes a page claim, advances `next_page`, programs the
page, flushes the device and appends a commit record before updating
`page_map[offset]`.

`merge::merge_lbn` reserves a free segment, copies offsets `0..P` in increasing
order into the target, then switches `block_map`, clears the log block and
erases the old data and log segments. A read or program failure erases the
target and returns it to the free list, or quarantines it if that erase fails.
An erase failure after the mapping switch quarantines the old segment and is
returned to the caller. `trim_all` merges every active log block oldest-first,
continues after a failure and returns the first error. Segment pages are
always programmed in increasing order within an erase cycle.

The module reserves the trailing `2 * slot_segments + 1` device segments for
two alternating checkpoint slots and one append-only journal segment. The
slot size is the smallest that holds the fixed block checkpoint body for the
geometry. On the default ramdisk this reserves three segments, reducing `M`
from 8 to 7 and `L` from 55 to 53. The block geometry still splits the usable
user segments into `M = max(1, N / 8)` log blocks and `L = N - M - 1` logical
blocks.

Each journal record is one page with a magic, version, sequence number, kind,
payload length and CRC32 over the record. Records cover log activation, log
page claim and commit, merge begin and commit, erase completion and
quarantine. A log page is claimed before it is programmed and committed after
the device flush. A merge begin reserves and marks the target pending, and a
merge commit becomes durable only after every target page is flushed. Pending
segments found during recovery are erased before being released. The block
checkpoint stores segment kinds, the block map and every log block with a
CRC32. Two slots alternate by generation, read the body pages before the
header page, flush each phase and preserve the previous checkpoint until the
new header is durable. Corrupt durable block state fails `open` instead of
starting empty. The `no-journal` feature selects the no-op block journal
entry points and reserves no segments.
