# Architecture

This is the internal shape of the library, not its user guide. Every claim
below comes from a file in the repository, cited as `path:line`, and the
source wins wherever an older comment disagrees with it.

## 1. What the library is

The library is a page-mapping flash translation layer over a block device. A
caller hands it a byte offset and a length. The FTL splits that into page
sized pieces, translates each piece's logical page number (LPN) to a physical
page address through a page-level L2P table, and drives the backend one NAND
operation at a time.

Three things follow from that, and they explain most of the code:

- **The mapping table is the whole state.** `PageFtl::trans_map` holds one
  `u32` physical address per logical page (`src/ftl/mod.rs:389`), plus one
  terminator slot, because `map_size` adds one entry before it converts bytes
  to slots (`:460`, `:462`). `PADDR_EMPTY` means "not mapped"
  (`src/device/mod.rs:82`).
- **A NAND page is programmed once between erases.** An overwrite therefore
  reads the page the LPN currently maps to, splices the new bytes into a copy,
  writes that copy to a free page, and invalidates the old mapping
  (`src/ftl/page_write.rs:141`, `:151`, `:92`). The old page stays on the
  device until its segment is erased. A partial write prepares its page in a
  per-worker reusable buffer, but still programs the whole physical page, so a
  4K write to an 8K page costs one 8K program and doubles the physical bytes
  per logical byte. That amplification is inherent to the page geometry.
- **Space is reclaimed by segment.** A segment is one block across every bus
  and chip, so `nr_segments` is the block count and `pages_per_segment` is
  `nr_bus * nr_chips * pages_per_block` (`src/device/mod.rs:407`, `:412`,
  `:417`). When a segment has no free page left, it joins the collection
  queue and a background thread copies its live pages elsewhere and erases
  it (`src/ftl/page_gc.rs:246`).

Two layers plus helpers implement this. The device layer owns the backend
vtable and the geometry. The FTL layer owns the mapping, the allocator, the
collector and the C-facing bridge. `bits` and `log` are the helpers both
layers call, `crc32` serves the on-device journal and checkpoints, `list` and
`lru` are exported for C alone, and the `ffi_` functions are the C ABI
boundary.

## 2. Module map

```mermaid
flowchart TD
    caller["C consumer, cargo bin or example"]
    module["module"]
    flash["flash"]
    ftl["ftl: the page FTL modules"]
    device["device plus ramdisk, file, zone, bluedbm, raspberry"]
    bits["bits"]
    crc["crc32"]
    log["log"]
    list["list"]
    lru["lru"]

    caller -->|"ffi_ symbols"| module
    module -->|"flash_module_init"| flash
    module -->|"submodule_init table"| ftl
    ftl -->|"installs PAGE_FOPS into f_op"| flash
    ftl -->|"d_op calls"| device
    ftl --> bits
    ftl --> crc
    ftl --> log
    device --> bits
    device --> log
    list -.->|"C ABI only, no FTL caller"| caller
    lru -.->|"C ABI only, no FTL caller"| caller
    lru --> log
```

- `module` is the entry point. `ffi_module_init` allocates the flash handle,
  then dispatches through `SUBMODULE_INIT`, whose only entry is
  `page_interface::ffi_page_ftl_module_init` (`src/module.rs:50`, `:120`).
- `flash` is a three-field handle: the installed vtable, the submodule's
  private data and its teardown (`src/flash.rs:44`). It does no I/O itself.
- `ftl` holds the state and all the policy. `page_core` owns the lifecycle,
  recovery and request dispatch, `journal` owns the on-device record framing,
  checkpoint slots, replay and compaction, `page_read` and `page_write` are
  the two data paths, `page_gc` the collector, `page_map` the allocator and
  the single-entry map write, and `page_interface` the bridge that installs
  `PAGE_FOPS` and splits caller buffers into page requests. `page_cache` is
  the clean read-through cache: `page_read` fills it on a miss and
  `page_map::update_map` invalidates the LPN it changes. Its capacity is
  `PAGE_FTL_CACHE_PAGES`, generated from `tuning.page_ftl.cache_pages` in
  `ftl.yaml`, capped to the device's logical page count, and zero disables it.
- `device` owns the `#[repr(C)]` mirrors, the backend vtable, the request
  allocation pair and the geometry accessors (`src/device/mod.rs:396`,
  `:442`). The backend table is `SUBMODULE_INIT` there too, with the ramdisk
  wired in and the other three behind their cargo features
  (`src/device/mod.rs:625`).
- `bits` supplies the bitmap primitives the allocator and the GC queue use
  (`src/ftl/page_map.rs:22`, `src/ftl/page_gc.rs:33`).
- `crc32` is used only by the on-device journal and checkpoints
  (`src/ftl/journal/codec.rs:216`).
- `log` backs the `pr_*!` macros every module calls.
- `list` and `lru` are exported for C consumers and are not called from any
  FTL path. Nothing under `src/ftl/` names either module.

The call order for a fresh handle is `ffi_module_init`, then
`ffi_flash_module_init`, then `ffi_page_ftl_module_init`, which installs
`PAGE_FOPS` into `flash->f_op`, allocates the `PageFtl`, and brings up the
device module the flag word names (`src/ftl/page_interface.rs:345`). The
first `open` reaches the FTL through the installed table.

## 3. The read path

```mermaid
sequenceDiagram
    participant C as caller
    participant I as page_interface
    participant Core as page_core
    participant R as page_read
    participant K as page_cache
    participant D as device backend

    C->>I: f_op read buffer count offset
    I->>I: PageFtlLock acquire and check O_RDONLY or O_RDWR
    loop one request per page of the buffer
        I->>Core: submit_request with a Read flag
        Core->>R: read_page
        R->>R: resolve lpn and in-page offset
        alt LPN is unmapped
            R-->>I: zero fill, data_len
        else LPN is mapped
            R->>R: check offset plus length fits the page
            R->>K: look up the clean page for lpn and paddr
            alt clean cache hit
                K-->>R: cached page
                R-->>I: copy subrange, data_len
            else cache miss
                R->>R: allocate page buffer and internal request
                R->>D: d_op read with read_end_rq installed
                D-->>R: read_end_rq copies the subrange and signals
                R->>R: wait on the request condition variable
                R->>K: insert the whole page when filling is enabled
                R-->>I: data_len
            end
        end
    end
    I-->>C: bytes read
```

The interface holds one lock for the whole transfer and allocates one request
per page, so a transfer that does not start or end on a page boundary submits
a partial first and last request (`src/ftl/page_interface.rs:128`, `:233`).
Each iteration calls `submit_request`, which switches on the request flag and
calls `read_page` (`src/ftl/page_core.rs:217`).

`read_page` resolves the LPN and the in-page offset, refuses an LPN at or past
the table with `EINVAL` (`src/ftl/page_read.rs:134`), rejects a null buffer,
and zero fills an unmapped page (`:151`). A mapped page that fits the page
bounds is looked up in the clean cache (`:172`). A hit copies the requested
subrange and returns without allocating a device request. A miss reads the
page whole into a separate `Vec` page buffer, or directly into the caller's
buffer for a whole-page request, with `read_end_rq` installed as the completion
callback (`:189`, `:226`). The backend's `read` is called directly through
`d_op` (`:233`). The callback copies the requested subrange out, releases the
internal request, and signals the caller's condition variable (`:71`, `:94`).
The read path then waits on that condition variable (`:246`), which on the
ramdisk is already signalled because the backend completes inline, then inserts
the whole page into the cache (`:254`, `:261`). The overwrite preparation and GC
copy call `read_page` with cache filling off, so they still hit a clean cached
page but do not fill a miss. A mapping change invalidates the LPN in
`update_map` (`src/ftl/page_map.rs:121`).

Failure shape: a missing handle or a null request is `EINVAL`, a failed
request allocation is `ENOMEM`, and a device failure is the backend's negated
errno. A short read is not treated specially here, the caller's loop advances
by what was returned (`src/ftl/page_interface.rs:247`).

## 4. The write path

```mermaid
sequenceDiagram
    participant C as caller
    participant I as page_interface
    participant Core as page_core
    participant W as page_write
    participant Map as page_map
    participant D as device backend

    C->>I: f_op write buffer count offset
    I->>I: PageFtlLock acquire, check O_WRONLY or O_RDWR
    loop one request per page of the buffer
        I->>Core: submit_request with a Write flag
        Core->>W: write_page
        W->>Map: get_free_page
        alt LPN already mapped
            W->>W: read_for_overwrite into a page buffer
        end
        W->>W: splice the caller bytes at the page offset
        W->>D: d_op write, completion is write_end_rq
        D-->>W: write_end_rq releases the page and the request
        W->>W: update_metadata
        W->>Map: update_map stores the new address
        W-->>I: data_len
    end
    I-->>C: bytes written
```

`write_page` checks the LPN bound and the in-page bound, then asks
`get_free_page` for a page (`src/ftl/page_write.rs:232`). The allocator starts
at `alloc_segnum`, walks every segment once, skips bad segments and segments
with no free page, takes the first zero bit of the chosen segment's
`use_bits`, sets it, decrements `nr_free_pages`, increments `nr_valid_pages`
and advances the cursor (`src/ftl/page_map.rs:36`).

A partial write takes this worker's reusable page buffer instead of allocating
one per call (`src/ftl/page_write.rs:245`). For an already mapped LPN,
`read_for_overwrite` reads the page from the start of the page holding the LPN,
not from the caller's offset (`:125`). An unmapped LPN zero fills the page
buffer first. The new bytes are spliced in, and the whole page is handed to the
backend with `write_end_rq` as the completion callback (`:71`, `:311`). The
callback returns the page buffer to the worker instead of freeing it. A backend
that fails does not run the completion callback, so on that path the write path
returns the page buffer and releases the request itself (`:322`). A partial
write still programs a whole physical page.

`update_metadata` invalidates the previous mapping, appends the LPN to the new
segment's `lpn_list` and calls `update_map` (`src/ftl/page_write.rs:154`).
Invalidation clears the `trans_map` entry and decrements `nr_valid_pages`,
but deliberately leaves `nr_free_pages` alone: an invalidated page is still
programmed until the erase (`:95`, `:108`). When the segment has no free page
left and is not already queued, invalidation puts it at the head of `gc_list`
and sets its bit in `gc_seg_bits` (`:110`).

The write path reports `EINVAL` for either bound, `EFAULT` for no free page
and for a failed read-for-overwrite, `ENOMEM` for a failed request
allocation, and the backend's negated errno for a failed write. A backend
that reports a non-negative short write is turned into `EIO`
(`src/ftl/page_write.rs:322`, `:336`).

## 5. The GC path

Two things trigger collection:

- The collector thread wakes once a second (`src/ftl/page_core.rs:53`) and
  runs `gc_pass`, which skips the pass while the free-page fraction is above
  20 per cent and otherwise collects up to 10 per cent of the segments
  (`src/ftl/page_core.rs:244`, `src/ftl/mod.rs:370`, `:377`).
- The `PAGE_FTL_IOCTL_TRIM` ioctl collects the whole queue, because it passes
  `PAGE_FTL_GC_ALL` as the ratio (`src/ftl/page_interface.rs:288`, `:312`).

Both end in `gc_from_list`, which loops `submit_request` with an erase flag.
The dispatch turns that flag into `do_gc` (`src/ftl/page_gc.rs:288`,
`src/ftl/page_core.rs:228`). The loop stops when the queue is empty or when
the ratio bound is reached.

```mermaid
stateDiagram-v2
    [*] --> Free
    Free --> InUse: get_free_page sets the bit
    InUse --> Full: nr_free_pages reaches 0
    Full --> Queued: invalidate pushes segnum
    Queued --> Victim: pick_gc_target
    Victim --> Erasing: valid_page_copy done
    Erasing --> Free: segment_data_init after erase
    Free --> [*]
```

`pick_gc_target` sorts the queue by `nr_valid_pages` ascending, takes the
head, unlinks it, and pins the victim's `nr_free_pages` to 0 so the copy
cannot allocate back into the segment it is draining
(`src/ftl/page_gc.rs:62`). `valid_page_copy` repeatedly takes the tail of the
victim's `lpn_list`, reads that page whole and rewrites it through the write
path (`:214`). The write path's invalidation unlinks the LPN from the victim,
which is what advances the walk. `segment_erase` then sends one erase request
to the backend (`:93`), and `segment_data_init` resets the free count, the
valid count, the bitmap and the list before `gc_seg_bits` is cleared
(`src/ftl/page_core.rs:151`, `src/ftl/page_gc.rs:257`).

Durability lives in the trailing device segments: two alternating checkpoint
slots and one append-only journal segment (`src/ftl/journal.rs:3`). A slot
spans as many segments as its mapping body needs, one for ramdisk and file,
two for bluedbm and three for raspberry. User allocation, GC and the L2P table
stop at `user_segments`, so the default 64 segment ramdisk gives up 48 MiB of
its 1 GiB. Each journal record occupies one page and carries magic, version, a
sequence number, a kind, a payload length and a CRC32. A page write appends a
claim record and flushes, programs the data page and flushes, then appends a
commit record and flushes (`src/ftl/page_write.rs:229`). GC appends erase
begin, erases and flushes, resets the segment, then appends erase done
(`src/ftl/page_gc.rs:247`). [Journal and checkpoints](journal.md) covers the
record formats, slot layout and recovery flow. A `no-journal` build replaces
the journal entry points with no-ops and provides no recovery guarantee.

`open` loads the newest valid checkpoint, replays the complete journal prefix
after it and discards an incomplete tail before spawning the collector
(`src/ftl/journal.rs:104`). Recovery rebuilds each segment's `use_bits` from
the free counts, resolves an interrupted erase, and rejects a corrupt
checkpoint or mid-journal corruption instead of starting empty. `close` joins
the collector and compacts the journal into the inactive checkpoint slot
before erasing the journal. A panicked collector leaves the durable journal
untouched for the next `open` (`src/ftl/page_core.rs:449`).

The device vtable gained a `flush` entry. Ramdisk is a no-op, zone calls
`fsync` on its write descriptor, and bluedbm and raspberry return success
without a barrier because their libraries expose none, so those two backends
stay outside the power-loss guarantee.

One consequence worth naming: when `do_gc` fails after `pick_gc_target`, the
segment has already left `gc_list` and its `gc_seg_bits` bit is still set, so
invalidation will not queue it again. Recovery rebuilds the queue from the
free and valid counts, so the next `open` queues the stranded segment.

## 6. Data structures and the lock

Every field lives in `PageFtl` or `PageFtlSegment`, both in
`src/ftl/mod.rs`. The line numbers below are that file's.

| Structure | Line | Holds | Guarded by |
| --- | --- | --- | --- |
| `trans_map` | 389 | one `u32` PADDR per LPN | `PageFtlLock` |
| `alloc_segnum` | 391 | round-robin cursor | `PageFtlLock` |
| `segments` | 393 | one segment per block | `PageFtlLock` |
| `mutex` | 399 | the FTL lock itself | n/a |
| `gc_thread` | 402 | collector handle | n/a |
| `gc_list` | 406 | queued segments, head first | `PageFtlLock` |
| `gc_seg_bits` | 408 | segments already queued | `PageFtlLock` |
| `cache` | 411 | clean read-through page cache | `PageFtlLock` |
| `reserved_segments` | 415 | journal and checkpoint segment count | open only |
| `journal` | 417 | on-device journal cursor and slot state | `PageFtlLock` |
| `nr_free_pages` | 331 | free pages in a segment | `AtomicI32` |
| `nr_valid_pages` | 333 | live pages in a segment | `AtomicI32` |
| `use_bits` | 335 | programmed pages | `PageFtlLock` |
| `lpn_list` | 337 | LPNs, oldest first | `PageFtlLock` |

`open` recovers the mapping and segment state before the collector exists,
and `close` takes the collector handle under the mutex and tears the rest down
after the join, so recovery and teardown paths run without the lock.

Two details that the comments make easy to get wrong:

- `lpn_list`'s **last** element is the list head, the most recently written
  page, and that is the end the GC walk reads (`src/ftl/mod.rs:400`,
  `src/ftl/page_gc.rs:215`).
- `nr_free_pages` is not decremented on invalidation, only on allocation, and
  it is reset by the erase. Recovery rebuilds `use_bits` from it: programmed
  pages are the prefix below the free count (`src/ftl/journal/recovery.rs:303`).

## 7. Concurrency model

There is exactly one FTL lock. `PageFtl::mutex` is a `Box<Mutex<()>>` on its
own allocation, so taking it never writes inside the FTL allocation another
thread borrows. `PageFtlLock` takes it and returns the exclusive `&mut
PageFtl` borrow behind it (`src/ftl/mod.rs:399`, `:523`, `:535`). The borrow
alone would not exclude a second caller, because both callers reach the same
structure through a raw pointer, so the mutex is what makes the borrow
exclusive.

The one global lock stays, so serial throughput is the intended ceiling for
now (Issue #164). A write holds the same borrow the collector and checkpoint
use while it programs the device, so a narrower lock would have to track pages
in flight. To keep the handoff cheap, `PageFtlLock` spins on `try_lock` for
`SPIN_ATTEMPTS` rounds before parking (`src/ftl/mod.rs:549`, `:565`).

Ten sites acquire it. The operation sites hold it for a whole operation and
`close` takes it only to pull the collector handle:

- the three flash hooks `page_ftl_write_interface`, `page_ftl_read_interface`
  and `page_ftl_ioctl_interface` (`src/ftl/page_interface.rs:105`, `:212`,
  `:300`), each for the entire multi-page transfer
- the `ffi_` entry points of read, write and GC (`src/ftl/page_read.rs:285`,
  `src/ftl/page_write.rs:353`, `src/ftl/page_gc.rs:309`, `:331`)
- the dispatch entry point `ffi_page_ftl_submit_request`
  (`src/ftl/page_core.rs:518`)
- one turn of the collector thread, taken around the whole pass
  (`src/ftl/page_core.rs:263`)
- `close`, to take the collector handle out of the field
  (`src/ftl/page_core.rs:449`)

`page_core::open` runs recovery before the collector exists, initializes the
page cache, then writes the collector handle under that lock. `close` takes
the handle under the lock, releases it, joins the collector, and tears the
rest down after the join (`src/ftl/page_core.rs:352`, `:449`).

A poisoned lock is recovered, not propagated. `lock_recover` logs and takes
the guarded state back, because a collector panic must not turn into a panic
in every later caller (`src/ftl/mod.rs:564`). A panicked pass skips compaction
on close, and the next `open` replays the durable journal instead.

Where atomics and pthread primitives actually appear:

- `nr_free_pages` and `nr_valid_pages` are `AtomicI32`, read and updated with
  `SeqCst` by the allocator, invalidation, the GC victim pick and recovery.
- The collector's stop request is a process-wide `static
  Mutex<Option<HashSet<usize>>>` keyed by FTL address, so one FTL's close
  stops only its own thread (`src/ftl/page_core.rs:63`).
- `device_request` embeds a `pthread_mutex_t` and a `pthread_cond_t` around
  `is_finish` (`src/device/mod.rs:304`). The read path is the only place that
  locks them: the completion callback signals and the reader waits
  (`src/ftl/page_read.rs:94`, `:246`).
- `struct device` also embeds a `pthread_mutex_t` (`src/device/mod.rs:397`).
  It is initialized and destroyed (`:807`, `:768`) but no code in this tree
  locks it.
- The raspberry backend serializes its libnand calls with its own
  `Mutex<()>`, one guard per call (`src/device/raspberry.rs:250`, `:317`).

There is no read/write lock and no per-bus lock. Both were removed from the C
original and nothing replaced them (`src/ftl/mod.rs:22`).

## 8. Build shape

One crate, two library artefacts from the same sources: `staticlib` produces
`libftl_rust.a`, which C links, and `rlib` produces what `tests/` links
(`Cargo.toml:10`). The archive is the only library `make install` puts down,
next to the headers from `include/` (`Makefile:82`, `:133`).

Three cargo targets sit beside the library:

| Target | Kind | Path |
| --- | --- | --- |
| `rw_example` | example | `example/rw_example.rs` |
| `integration-test` | bin | `integration-test.rs` |
| `benchmark` | bin | `benchmark.rs` |

Six features gate optional code, and each maps to a `Makefile` switch:

| Feature | Effect | Switch |
| --- | --- | --- |
| `silent` | `pr_*!` are no-ops | `USE_LOG_SILENT=1` |
| `legacy-random` | legacy benchmark seed | `USE_LEGACY_RANDOM=1` |
| `file` | file-backed persistent device, 2/2/7/6 bits | `USE_FILE_DEVICE=1` |
| `zone` | zoned backend, 3/3/5/21 bits | `USE_ZONE_DEVICE=1` |
| `bluedbm` | bluedbm backend | `USE_BLUEDBM_DEVICE=1` |
| `raspberry` | raspberry backend | `USE_RASPBERRY_DEVICE=1` |

The geometry each feature selects is generated from `ftl.yaml` into
`src/ftl_config.rs` and `include/ftl-config.h` (`make config`, gated by
`make check-config`).

A backend feature changes the address bit split, not just the backend table
entry (`src/ftl_config.rs`), so a non-default build decodes a `device_address`
differently from the default build. The C headers in `include/` are the ABI
contract for consumers: 46 `ffi_`-prefixed entry points across the crate, plus
the pre-existing `crc32` (`src/crc32.rs:68`), for 47 `#[no_mangle]` symbols
in total.
