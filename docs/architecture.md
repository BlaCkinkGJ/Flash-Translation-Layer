# Architecture

This is the internal shape of the library, not its user guide. Every claim
below comes from a file in the repository, cited as `path:line`, and the
source wins wherever an older comment disagrees with it.

## 1. What the library is

The library is a flash translation layer over a block device with two
selectable modules. A caller hands it a byte offset and a length. The page
module (`PAGE_FTL_MODULE = 0`) splits the request into page-sized pieces,
translates each logical page number (LPN) through a page-level L2P table, and
drives the backend one NAND operation at a time. The block module
(`BLOCK_FTL_MODULE = 1`) maps logical blocks to segments and keeps page
updates in per-LBN log blocks until a synchronous merge. The page module is
described first, and section 8 covers the block module.

For the page module, three things follow from that, and they explain most of
the code:

- **The mapping table is the whole state.** `PageFtl::trans_map` holds one
  `u32` physical address per logical page (`src/ftl/page/mod.rs:452`), plus one
  terminator slot, because `map_size` adds one entry before it converts bytes
  to slots (`:505`, `:507`). `PADDR_EMPTY` means "not mapped"
  (`src/device/mod.rs:82`).
- **A NAND page is programmed once between erases.** An overwrite therefore
  reads the page the LPN currently maps to, splices the new bytes into a copy,
  writes that copy to a free page, and invalidates the old mapping
  (`src/ftl/page/write.rs:125`, `:245`, `:71`). The old page stays on the
  device until its segment is erased. A partial write prepares its page in a
  per-worker reusable buffer, but still programs the whole physical page, so a
  4K write to an 8K page costs one 8K program and doubles the physical bytes
  per logical byte. That amplification is inherent to the page geometry.
- **Space is reclaimed by segment.** A segment is one block across every bus
  and chip, so `nr_segments` is the block count and `pages_per_segment` is
  `nr_bus * nr_chips * pages_per_block` (`src/device/mod.rs:407`, `:412`,
  `:417`). When a segment has no free page left, it joins the collection
  queue and a background thread copies its live pages elsewhere and erases
  it (`src/ftl/page/gc.rs:246`).

The shared device layer, `bits`, `log` and `crc32` serve both FTL modules. The
device layer owns the backend vtable and the geometry. `src/ftl/page/` owns
the page mapping, allocator, collector, on-device journal recovery and
C-facing bridge. `src/ftl/block/` owns the block map, log pool, synchronous
merge, clean-close checkpoint and its own C-facing bridge. `crc32` serves the
page journal and both checkpoints. `list` and `lru` are exported for C alone,
and the `ffi_` functions are the C ABI boundary.

## 2. Module map

```mermaid
flowchart TD
    caller["C consumer, cargo bin or example"]
    module["module"]
    flash["flash"]
    ftl["ftl::page: page core, interface, read, write, gc, map"]
    journal["ftl::journal: on-device recovery"]
    block["ftl::block: block map, log blocks, merge, checkpoint"]
    device["device plus ramdisk, file, zone, bluedbm, raspberry"]
    bits["bits"]
    crc["crc32"]
    log["log"]
    list["list"]
    lru["lru"]

    caller -->|"ffi_ symbols"| module
    module -->|"flash_module_init"| flash
    module -->|"submodule_init table"| ftl
    module -->|"submodule_init table"| block
    ftl -->|"installs PAGE_FOPS into f_op"| flash
    block -->|"installs BLOCK_FOPS into f_op"| flash
    ftl -->|"d_op calls"| device
    block -->|"d_op calls"| device
    ftl --> bits
    block --> bits
    ftl --> crc
    block --> crc
    ftl --> log
    block --> log
    device --> bits
    device --> log
    list -.->|"C ABI only, no FTL caller"| caller
    lru -.->|"C ABI only, no FTL caller"| caller
    lru --> log
```

- `module` is the entry point. `ffi_module_init` allocates the flash handle,
  then dispatches through `SUBMODULE_INIT`, whose two entries are
  `ftl::page::interface::ffi_page_ftl_module_init` and
  `ftl::block::interface::ffi_block_ftl_module_init` (`src/module.rs:47`).
- `flash` is a three-field handle: the installed vtable, the submodule's
  private data and its teardown (`src/flash.rs:44`). It does no I/O itself.
- `ftl::page` holds the page module state and policy. `page_core` owns the
  lifecycle, recovery and request dispatch. `read` and `write` are the two
  data paths, `gc` the collector, `map` the allocator and the single-entry map
  write, and `interface` the bridge that installs `PAGE_FOPS` and splits
  caller buffers into page requests. `ftl::journal` owns the on-device record
  framing, checkpoint slots, replay and compaction.
- `ftl::block` holds the second module. `core` derives the space split and
  owns open/close (`src/ftl/block/core.rs:130`, `:24`, `:41`), `map`
  allocates segments and resolves pages, `read` and `write` process byte
  ranges, `merge` performs synchronous merges and trim, `checkpoint` saves
  and validates the clean-close snapshot, and `interface` installs
  `BLOCK_FOPS` (`src/ftl/block/interface.rs:182`).
- `device` owns the `#[repr(C)]` mirrors, the backend vtable, the request
  allocation pair and the geometry accessors (`src/device/mod.rs:396`,
  `:442`). The backend table is `SUBMODULE_INIT` there too, with the ramdisk
  wired in and the other three behind their cargo features
  (`src/device/mod.rs:625`).
- `bits` supplies the bitmap primitives both allocators and the page GC queue
  use (`src/ftl/page/map.rs:22`, `src/ftl/page/gc.rs:33`,
  `src/ftl/block/map.rs:12`).
- `crc32` serves the on-device journal and both checkpoints
  (`src/ftl/journal/codec.rs:216`, `src/ftl/block/checkpoint.rs:41`).
- `log` backs the `pr_*!` macros every module calls.
- `list` and `lru` are exported for C consumers and are not called from any
  FTL path. Nothing under `src/ftl/page/` or `src/ftl/block/` names either
  module.

The call order for a fresh handle is `ffi_module_init`, then
`ffi_flash_module_init`, then the selected module init. The page init
installs `PAGE_FOPS` into `flash->f_op`, allocates the `PageFtl`, and brings
up the device module the flag word names (`src/ftl/page/interface.rs:340`).
The block init does the same with `BLOCK_FOPS` and `BlockFtl`
(`src/ftl/block/interface.rs:197`). The first `open` reaches the FTL through
the installed table.

## 3. The read path

```mermaid
sequenceDiagram
    participant C as caller
    participant I as interface
    participant Core as page_core
    participant R as read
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
            R->>R: allocate scratch page and internal request
            R->>D: d_op read with read_end_rq installed
            D-->>R: read_end_rq copies the subrange and signals
            R->>R: wait on the request condition variable
            R-->>I: data_len
        end
    end
    I-->>C: bytes read
```

The interface holds one lock for the whole transfer and allocates one request
per page, so a transfer that does not start or end on a page boundary submits
a partial first and last request (`src/ftl/page/interface.rs:125`, `:227`).
Each iteration calls `submit_request`, which switches on the request flag and
calls `read_page` (`src/ftl/page/page_core.rs:224`).

`read_page` resolves the LPN and the in-page offset, refuses an LPN at or past
the table with `EINVAL` (`src/ftl/page/read.rs:111`), and zero fills an
unmapped page (`:119`). A mapped page is read whole into a scratch `Vec`, with
`read_end_rq` installed as the completion callback (`:139`, `:164`). The
backend's `read` is called directly through `d_op` (`:169`). The callback
copies the requested subrange out, releases the scratch page and the internal
request, and signals the caller's condition variable (`:57`). The read path
then waits on that condition variable (`:184`), which on the ramdisk is
already signalled because the backend completes inline.

Failure shape: a missing handle or a null request is `EINVAL`, a failed
request allocation is `ENOMEM`, and a device failure is the backend's negated
errno. A short read is not treated specially here, the caller's loop advances
by what was returned (`src/ftl/page/interface.rs:247`).

## 4. The write path

```mermaid
sequenceDiagram
    participant C as caller
    participant I as interface
    participant Core as page_core
    participant W as write
    participant Map as map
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
`get_free_page` for a page (`src/ftl/page/write.rs:232`). The allocator starts
at `alloc_segnum`, walks every segment once, skips bad segments and segments
with no free page, takes the first zero bit of the chosen segment's
`use_bits`, sets it, decrements `nr_free_pages`, increments `nr_valid_pages`
and advances the cursor (`src/ftl/page/map.rs:36`).

A partial write takes this worker's reusable page buffer instead of allocating
one per call (`src/ftl/page/write.rs:245`). For an already mapped LPN,
`read_for_overwrite` reads the page from the start of the page holding the LPN,
not from the caller's offset (`:125`). An unmapped LPN zero fills the page
buffer first. The new bytes are spliced in, and the whole page is handed to the
backend with `write_end_rq` as the completion callback (`:71`, `:311`). The
callback returns the page buffer to the worker instead of freeing it. A backend
that fails does not run the completion callback, so on that path the write path
returns the page buffer and releases the request itself (`:322`). A partial
write still programs a whole physical page.

`update_metadata` invalidates the previous mapping, appends the LPN to the new
segment's `lpn_list` and calls `update_map` (`src/ftl/page/write.rs:154`).
Invalidation clears the `trans_map` entry and decrements `nr_valid_pages`,
but deliberately leaves `nr_free_pages` alone: an invalidated page is still
programmed until the erase (`:95`, `:108`). When the segment has no free page
left and is not already queued, invalidation puts it at the head of `gc_list`
and sets its bit in `gc_seg_bits` (`:110`).

The write path reports `EINVAL` for either bound, `EFAULT` for no free page
and for a failed read-for-overwrite, `ENOMEM` for a failed request
allocation, and the backend's negated errno for a failed write. A backend
that reports a non-negative short write is turned into `EIO`
(`src/ftl/page/write.rs:322`, `:336`).

## 5. The GC path

Two things trigger collection:

- The collector thread wakes once a second (`src/ftl/page/page_core.rs:53`) and
  runs `gc_pass`, which skips the pass while the free-page fraction is above
  20 per cent and otherwise collects up to 10 per cent of the segments
  (`src/ftl/page/page_core.rs:244`, `src/ftl/page/mod.rs:370`, `:377`).
- The `PAGE_FTL_IOCTL_TRIM` ioctl collects the whole queue, because it passes
  `PAGE_FTL_GC_ALL` as the ratio (`src/ftl/page/interface.rs:288`, `:312`).

Both end in `gc_from_list`, which loops `submit_request` with an erase flag.
The dispatch turns that flag into `do_gc` (`src/ftl/page/gc.rs:288`,
`src/ftl/page/page_core.rs:228`). The loop stops when the queue is empty or when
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
(`src/ftl/page/gc.rs:62`). `valid_page_copy` repeatedly takes the tail of the
victim's `lpn_list`, reads that page whole and rewrites it through the write
path (`:214`). The write path's invalidation unlinks the LPN from the victim,
which is what advances the walk. `segment_erase` then sends one erase request
to the backend (`:93`), and `segment_data_init` resets the free count, the
valid count, the bitmap and the list before `gc_seg_bits` is cleared
(`src/ftl/page/page_core.rs:151`, `src/ftl/page/gc.rs:257`).

Durability lives in the trailing device segments: two alternating checkpoint
slots and one append-only journal segment (`src/ftl/journal.rs:3`). A slot
spans as many segments as its mapping body needs, one for ramdisk and file,
two for bluedbm and three for raspberry. User allocation, GC and the L2P table
stop at `user_segments`, so the default 64 segment ramdisk gives up 48 MiB of
its 1 GiB. Each journal record occupies one page and carries magic, version, a
sequence number, a kind, a payload length and a CRC32. A page write appends a
claim record and flushes, programs the data page and flushes, then appends a
commit record and flushes (`src/ftl/page/write.rs:229`). GC appends erase
begin, erases and flushes, resets the segment, then appends erase done
(`src/ftl/page/gc.rs:247`). [Journal and checkpoints](journal.md) covers the
record formats, slot layout and recovery flow. A `no-journal` build replaces
the journal entry points with no-ops and provides no recovery guarantee.

`open` loads the newest valid checkpoint, replays the complete journal prefix
after it and discards an incomplete tail before spawning the collector
(`src/ftl/journal.rs:104`). Recovery rebuilds each segment's `use_bits` from
the free counts, resolves an interrupted erase, and rejects a corrupt
checkpoint or mid-journal corruption instead of starting empty. `close` joins
the collector and compacts the journal into the inactive checkpoint slot
before erasing the journal. A panicked collector leaves the durable journal
untouched for the next `open` (`src/ftl/page/page_core.rs:449`).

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
`src/ftl/page/mod.rs`. The line numbers below are that file's.

| Structure | Line | Holds | Guarded by |
| --- | --- | --- | --- |
| `trans_map` | 370 | one `u32` PADDR per LPN | `PageFtlLock` |
| `alloc_segnum` | 372 | round-robin cursor | `PageFtlLock` |
| `segments` | 374 | one segment per block | `PageFtlLock` |
| `mutex` | 380 | the FTL lock itself | n/a |
| `gc_thread` | 383 | collector handle | n/a |
| `gc_list` | 387 | queued segments, head first | `PageFtlLock` |
| `gc_seg_bits` | 389 | segments already queued | `PageFtlLock` |
| `reserved_segments` | 392 | journal and checkpoint segment count | open only |
| `journal` | 394 | on-device journal cursor and slot state | `PageFtlLock` |
| `nr_free_pages` | 314 | free pages in a segment | `AtomicI32` |
| `nr_valid_pages` | 316 | live pages in a segment | `AtomicI32` |
| `use_bits` | 318 | programmed pages | `PageFtlLock` |
| `lpn_list` | 320 | LPNs, oldest first | `PageFtlLock` |

`open` recovers the mapping and segment state before the collector exists,
and `close` takes the collector handle under the mutex and tears the rest down
after the join, so recovery and teardown paths run without the lock.

Two details that the comments make easy to get wrong:

- `lpn_list`'s **last** element is the list head, the most recently written
  page, and that is the end the GC walk reads (`src/ftl/page/mod.rs:400`,
  `src/ftl/page/gc.rs:215`).
- `nr_free_pages` is not decremented on invalidation, only on allocation, and
  it is reset by the erase. Recovery rebuilds `use_bits` from it: programmed
  pages are the prefix below the free count (`src/ftl/journal/recovery.rs:303`).

## 7. Concurrency model

There is exactly one FTL lock. `PageFtl::mutex` is a `Box<Mutex<()>>` on its
own allocation, so taking it never writes inside the FTL allocation another
thread borrows. `PageFtlLock` takes it and returns the exclusive `&mut
PageFtl` borrow behind it (`src/ftl/page/mod.rs:371`, `:491`, `:532`). The borrow
alone would not exclude a second caller, because both callers reach the same
structure through a raw pointer, so the mutex is what makes the borrow
exclusive.

The one global lock stays, so serial throughput is the intended ceiling for
now (Issue #164). A write holds the same borrow the collector and checkpoint
use while it programs the device, so a narrower lock would have to track pages
in flight. To keep the handoff cheap, `PageFtlLock` spins on `try_lock` for
`SPIN_ATTEMPTS` rounds before parking (`src/ftl/page/mod.rs:517`, `:532`).

Ten sites acquire it. The operation sites hold it for a whole operation and
`close` takes it only to pull the collector handle:

- the three flash hooks `page_ftl_write_interface`, `page_ftl_read_interface`
  and `page_ftl_ioctl_interface` (`src/ftl/page/interface.rs:105`, `:212`,
  `:300`), each for the entire multi-page transfer
- the `ffi_` entry points of read, write and GC (`src/ftl/page/read.rs:252`,
  `src/ftl/page/write.rs:358`, `src/ftl/page/gc.rs:311`, `:337`)
- the dispatch entry point `ffi_page_ftl_submit_request`
  (`src/ftl/page/page_core.rs:842`)
- one turn of the collector thread, taken around the whole pass
  (`src/ftl/page/page_core.rs:293`)
- `close`, to take the collector handle out of the field
  (`src/ftl/page/page_core.rs:776`)

`page_core::open` runs recovery before the collector exists, then writes the
collector handle under that lock. `close` takes the handle under the lock,
releases it, joins the collector, and tears the rest down after the join
(`src/ftl/page/page_core.rs:306-326`, `:449`).

A poisoned lock is recovered, not propagated. The shared `lock_recover` logs
and takes the guarded state back, because a collector panic must not turn
into a panic in every later caller (`src/ftl/lock.rs:21`). A panicked pass
skips compaction on close, and the next `open` replays the durable journal
instead.

Where atomics and pthread primitives actually appear:

- `nr_free_pages` and `nr_valid_pages` are `AtomicI32`, read and updated with
  `SeqCst` by the allocator, invalidation, the GC victim pick and recovery.
- The collector's stop request is a process-wide `static
  Mutex<Option<HashSet<usize>>>` keyed by FTL address, so one FTL's close
  stops only its own thread (`src/ftl/page/page_core.rs:63`).
- `device_request` embeds a `pthread_mutex_t` and a `pthread_cond_t` around
  `is_finish` (`src/device/mod.rs:304`). The read path is the only place that
  locks them: the completion callback signals and the reader waits
  (`src/ftl/page/read.rs:85`, `:184`).
- `struct device` also embeds a `pthread_mutex_t` (`src/device/mod.rs:397`).
  It is initialized and destroyed (`:807`, `:768`) but no code in this tree
  locks it.
- The raspberry backend serializes its libnand calls with its own
  `Mutex<()>`, one guard per call (`src/device/raspberry.rs:250`, `:317`).

There is no read/write lock and no per-bus lock. Both were removed from the C
original and nothing replaced them (`src/ftl/page/mod.rs:22`).

## 8. Block FTL module

`src/ftl/block/` is the second module (`BLOCK_FTL_MODULE = 1`, `src/module.rs:37`).
The state is in `BlockFtl` (`src/ftl/block/mod.rs:94`):

| Field | Holds |
| --- | --- |
| `block_map` | `L` entries, LBN to data segment or `PADDR_EMPTY` |
| `log_of` | `L` entries, LBN to log slot or `PADDR_EMPTY` |
| `log_blocks` | `M` slots: `pbn`, owner, age, next page, page map |
| `segments` | One `Free`, `Data`, `Log`, `Bad` or `Quarantined` per segment |
| `free_segments` | Erased segments available for a data or log block |
| `quarantine` | Bitmap of segments retired after a failed erase |

One physical block is one device segment. Let `N` be the number of segments not
marked in `dev.badseg_bitmap`, `P` the pages per segment and `S = P * page_size`.
`core::derive_geometry` computes `M = max(1, N / 8)` and `L = N - M - 1`
(`src/ftl/block/core.rs:130`). Logical capacity is `L * S`. Quarantined
segments still count in `N`, stay out of `free_segments`, and can make a later
merge return `ENOSPC`. `open` rejects zero page count or page size, fewer than
`M + 2` usable segments, a segment count past the device block field, and
arithmetic overflow.

A logical page number decodes as `lbn = lpn / P` and `offset = lpn % P`.
`map::lookup` checks the LBN's active log slot's `page_map[offset]` first,
then the data segment's page at `offset`, and returns `None` for an unmapped
page (`src/ftl/block/map.rs:99`). A `None` read zero fills its chunk. A mapped
whole-page read goes straight into the caller's buffer. A partial chunk stages
one page and copies the subrange (`src/ftl/block/read.rs:39`).

```mermaid
flowchart TD
    R["read_range / write_range"] --> C["checked_range"]
    C --> H{"whole page chunk?"}
    H -->|"read"| L{"lookup page"}
    L -->|"log entry"| RP["read log page"]
    L -->|"data entry"| DP["read data page"]
    L -->|"none"| Z["zero fill"]
    H -->|"write whole"| A["append page to log slot"]
    H -->|"write partial"| W["worker page buffer: read current, splice, append"]
    A --> S{"slot has room?"}
    W --> S
    S -->|"yes"| P["program at next_page"]
    S -->|"no"| M["merge LBN or oldest active slot"]
    M --> S
    P --> U{"program succeeded?"}
    U -->|"yes"| PM["set page_map, next_page += 1"]
    U -->|"no"| NF["next_page += 1, keep old page_map"]
```

The write path never rewrites a page in place. A whole-page write passes the
caller's page straight to the backend. A partial write takes this worker's
reusable page buffer, reads the current logical page (zeros when unmapped),
splices the new bytes, and programs the whole page (`src/ftl/block/write.rs:104`).
`ensure_log_slot` reuses the LBN's active slot while it has room, merges the
LBN when its slot is full, merges the oldest active slot when all `M` slots
are active, then allocates one segment and activates a slot with the next
allocation age (`src/ftl/block/write.rs:59`, `src/ftl/block/map.rs:182`).
`append_page` always advances `next_page` after a program attempt. It updates
`page_map[offset]` only after a successful program, so a failed program keeps
the previous mapping and a retry uses the next log page (`:49`).

`merge::merge_lbn` reserves one free segment as the target and copies offsets
`0..P` in increasing order through `map::lookup`, so stale log pages are never
copied (`src/ftl/block/merge.rs:48`). A read or program failure erases the
partial target and returns its segment to the free list, or quarantines it if
that erase also fails. The old data and log mappings remain readable until
every target page is programmed. The merge then switches `block_map`, marks
the target `Data`, clears `log_of` and resets the slot, then erases the old
data segment and old log segment. Each successful erase returns the segment to
`free_segments`. A failed erase quarantines the segment and the merge returns
that error after the mapping switch. `trim_all` merges every log slot active
at entry in oldest-first order, continues past a failure, and returns the
first error (`src/ftl/block/merge.rs:19`).

The block module has no background thread. Every read, write and trim holds
`BlockFtlLock` for the whole call, and the lock goes through the same
`crate::ftl::lock::lock_recover` spin and poison policy as `PageFtlLock`. `open`
builds the empty geometry before publishing state. `close` saves the checkpoint
under the lock, clears the owned buffers and closes the device
(`src/ftl/block/core.rs:41`, `:180`).

The checkpoint is the clean-close snapshot at `<name>.bftl.ckpt`. `close`
writes a header with magic, version, segment count, pages per segment, page
size, `L`, `M` and CRC32, followed by the quarantine bitmap, `block_map[L]` and
every log slot's `pbn`, owner, age, `next_page` and `page_map[P]`
(`src/ftl/block/checkpoint.rs:143`). The file is written to a sibling, synced
and renamed. `open` checks the file against the device geometry, reads only a
body sized from the device, verifies CRC32, then rejects out-of-range or
duplicate PBNs, bad or quarantined segments, invalid log owners or cursors,
duplicate log owners, page entries at or past `next_page`, and shared log
pages. A rejected or unreadable file leaves the empty mapping in place and
never fails `open`. A name that is `NULL`, empty or invalid UTF-8 disables the
checkpoint, and checkpoint I/O failures log warnings without failing open or
close (`src/ftl/block/checkpoint.rs:32`, `:215`). This file is not a WAL and
does not recover an unclean shutdown. Durable journaling for both modules is
required follow-up work in issue #177.

`BLOCK_FOPS` installs the five flash hooks
(`src/ftl/block/interface.rs:182`). `BLOCK_FTL_IOCTL_TRIM` runs `trim_all`.
Reads and writes split byte ranges at page boundaries under one lock, reject a
negative or out-of-capacity offset with `EINVAL`, and map request allocation
to `ENOMEM`, no free merge target to `ENOSPC`, and backend failures to the
negated device errno. `include/block.h` declares the module init/exit pair and
the trim command, and `ffi_module_init(BLOCK_FTL_MODULE, ...)` dispatches the
module. Backends receive whole-page requests only. A segment's pages are
programmed in increasing order within an erase cycle, and the test backend in
`src/ftl/block/test_support.rs` enforces contiguous page programs and rejects
a second program between erases. Unit tests cover merges, trim, checkpoint
validation and injected write/erase failures. `tests/block_ftl.rs` runs a
sequential and random workload against a reference model over the module
dispatch path.

## 9. Build shape

One crate, two library artefacts from the same sources: `staticlib` produces
`libftl_rust.a`, which C links, and `rlib` produces what `tests/` links
(`Cargo.toml:10`). The archive is the only library `make install` puts down,
next to the headers from `include/` (`Makefile:82`, `:133`).

Four cargo targets sit beside the library:

| Target | Kind | Path |
| --- | --- | --- |
| `rw_example` | example | `example/rw_example.rs` |
| `integration-test` | bin | `integration-test.rs` |
| `benchmark` | bin | `benchmark.rs` |
| `nbd-ftl` | bin (`nbd` feature) | `nbd-ftl.rs` |

Eight features gate optional code. Seven map to a `Makefile` switch, and `nbd`
enables the NBD binary target:

| Feature | Effect | Selected by |
| --- | --- | --- |
| `silent` | `pr_*!` are no-ops | `USE_LOG_SILENT=1` |
| `legacy-random` | legacy benchmark seed | `USE_LEGACY_RANDOM=1` |
| `no-journal` | no on-device journal or checkpoint | `USE_NO_JOURNAL=1` |
| `nbd` | NBD block device front end | `--features nbd` |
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
contract for consumers: 48 `ffi_`-prefixed entry points across the crate, plus
the pre-existing `crc32` (`src/crc32.rs:18`), for 49 `#[no_mangle]` symbols
in total.
