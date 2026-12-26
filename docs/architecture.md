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
  `u32` physical address per logical page (`src/ftl/mod.rs:381`), plus one
  terminator slot, because `map_size` adds one entry before it converts bytes
  to slots (`:465`, `:474`). `PADDR_EMPTY` means "not mapped"
  (`src/device/mod.rs:82`).
- **A NAND page is programmed once between erases.** An overwrite therefore
  reads the page the LPN currently maps to, splices the new bytes into a copy,
  writes that copy to a free page, and invalidates the old mapping
  (`src/ftl/page_write.rs:95`, `:111`, `:66`). The old page stays on the
  device until its segment is erased. A partial write prepares its page in a
  per-worker reusable buffer, but still programs the whole physical page, so a
  4K write to an 8K page costs one 8K program and doubles the physical bytes
  per logical byte. That amplification is inherent to the page geometry.
- **Space is reclaimed by segment.** A segment is one block across every bus
  and chip, so `nr_segments` is the block count and `pages_per_segment` is
  `nr_bus * nr_chips * pages_per_block` (`src/device/mod.rs:416`, `:428`).
  When a segment has no free page left, it joins the collection queue and a
  background thread copies its live pages elsewhere and erases it
  (`src/ftl/page_gc.rs:175`).

The layers are C ABI wrappers, native Rust modules, a safe device adapter and
backend implementations. `module`, `flash` and `ftl` exchange `FlashHandle`
values and a native `PageRequest` inside the crate. `ftl` drives a device only
through `DeviceHandle`, which owns the raw `device` allocation and calls the
backend through the adapter. The `#[repr(C)]` structs, `ffi_*` symbols and
vtable shims stay at the outer edge for C consumers.

## 2. Module map

```mermaid
flowchart TD
    caller["C consumer, cargo bin or example"]
    module["module"]
    flash["flash: FlashHandle owns FlashAllocation"]
    ftl["ftl: PageFtl owns DeviceHandle"]
    adapter["device::adapter: DeviceHandle, DeviceBackend"]
    device["device: C ABI mirrors and dispatch"]
    backend["ramdisk, zone, bluedbm, raspberry"]
    bits["bits"]
    crc["crc32"]
    log["log"]
    list["list"]
    lru["lru"]

    caller -->|"ffi_ symbols"| module
    module -->|"SubmoduleEntry.init/exit"| flash
    module -->|"native init/exit table"| ftl
    ftl -->|"install PAGE_FOPS into FlashHandle"| flash
    ftl -->|"PageRequest and DeviceHandle"| adapter
    adapter -->|"d_op vtable shims and BackendSlot"| device
    device -->|"native BackendInitFn table"| backend
    ftl --> bits
    ftl --> crc
    ftl --> log
    device --> bits
    device --> log
    list -.->|"C ABI only, no FTL caller"| caller
    lru -.->|"C ABI only, no FTL caller"| caller
    lru --> log
```

- `module` is the entry point. `ffi_module_init` asks `module_init_with` for a
  `FlashHandle` and writes its raw pointer to the caller
  (`src/module.rs:94`, `:60`). The native table at `src/module.rs:53` points
  at `page_interface::init_module` and `exit_module`, not at C ABI wrappers.
- `flash` is a `FlashHandle` over a `#[repr(C)] FlashAllocation` whose first
  field is `flash_device` (`src/flash.rs:71`, `:77`). The handle owns the
  vtable pointer, `f_private` state, the C teardown hook and a native exit
  pointer. It does no I/O itself. Only `ffi_flash_module_init` and
  `ffi_flash_module_exit` convert to and from `*mut flash_device`
  (`src/flash.rs:196`, `:219`).
- `ftl` holds the policy. `page_core` owns the lifecycle, checkpoint and
  request dispatch (`src/ftl/page_core.rs:211`, `:634`, `:768`). `page_read`
  and `page_write` are the data paths (`src/ftl/page_read.rs:38`,
  `src/ftl/page_write.rs:158`), `page_gc` the collector
  (`src/ftl/page_gc.rs:175`, `:215`), `page_map` the allocator and map write
  (`src/ftl/page_map.rs:36`, `:99`), `request` the native `PageRequest`
  (`src/ftl/request.rs:11`), and `page_interface` the bridge that installs
  `PAGE_FOPS` and splits caller buffers into page requests
  (`src/ftl/page_interface.rs:300`).
- `device` owns the `#[repr(C)]` mirrors, request allocation pair, geometry
  accessors and the native `BackendInitFn` table (`src/device/mod.rs:396`,
  `:499`, `:416`). `create_device` and `destroy_raw` are the native
  allocation pair (`:715`, `:655`) behind `ffi_device_module_init` and
  `ffi_device_module_exit` (`:727`, `:750`).
- `device::adapter` is the safe boundary (`src/device/adapter.rs`).
  `DeviceBackend` is the safe backend trait (`:59`). `BackendSlot<B>` stores a
  backend beside its C `device_operations` table and native flush pointer
  (`:88`, `:97`). Its C shims (`:113`, `:131`, `:141`, `:151`, `:161`) are
  the only functions that turn raw `device` and `device_request` values back
  into `DeviceMut`, `DeviceRef` and `RequestToken`. `DeviceHandle` wraps the
  owned device and exposes `open`, `close`, `read_page`, `write_page`,
  `erase_segment`, `flush` and geometry accessors (`:559`, `:573`, `:673`,
  `:696`, `:714`, `:748`, `:779`, `:810`).
- `bits` supplies the bitmap primitives the allocator and GC queue use.
  `crc32` is used only by the checkpoint. `log` backs the `pr_*!` macros.
  `list` and `lru` are exported for C consumers only.

The call order for a fresh handle is `ffi_module_init`, which calls
`page_interface::init_module` (`src/ftl/page_interface.rs:328`). That installs
`PAGE_FOPS` into the `FlashHandle`, builds a `DeviceHandle` through
`DeviceHandle::init_module(flags, 0)` and puts a `Box<PageFtl>` into
`f_private` (`:300`, `:309`, `:362`). The first `open` reaches the FTL through
the installed table. `ffi_module_exit` takes the native exit pointer from
  `FlashHandle`, calls `page_interface::exit_module` (`:340`), which removes the
`PageFtl` and closes it, then drops the `FlashHandle` (`src/module.rs:127`).

## 3. C ABI crossings

Every place a raw C type or symbol crosses into the native layers:

### 3.1 Exported symbols regarding flash, FTL and device

| Area | Symbols | Source |
| --- | --- | --- |
| Module | `ffi_module_init`, `ffi_module_exit` | `src/module.rs:94`, `:127` |
| Flash | `ffi_flash_module_init`, `ffi_flash_module_exit` | `src/flash.rs:196`, `:219` |
| Page FTL table | `ffi_page_ftl_module_init`, `ffi_page_ftl_module_exit` | `src/ftl/page_interface.rs:362`, `:388` |
| Flash helpers | `ffi_flash_write`, `ffi_flash_read` | `src/ftl/page_interface.rs:416`, `:446` |
| FTL dispatch | `ffi_page_ftl_submit_request`, `ffi_page_ftl_segment_data_init` | `src/ftl/page_core.rs:823`, `:848` |
| FTL map | `ffi_page_ftl_get_free_page`, `ffi_page_ftl_update_map` | `src/ftl/page_map.rs:123`, `:141` |
| FTL data paths | `ffi_page_ftl_read`, `ffi_page_ftl_write` | `src/ftl/page_read.rs:110`, `src/ftl/page_write.rs:253` |
| FTL collector | `ffi_page_ftl_do_gc`, `ffi_page_ftl_gc_from_list` | `src/ftl/page_gc.rs:245`, `:267` |
| Device requests | `ffi_device_alloc_request`, `ffi_device_free_request` | `src/device/mod.rs:536`, `:570` |
| Device module | `ffi_device_module_init`, `ffi_device_module_exit` | `src/device/mod.rs:727`, `:750` |
| Ramdisk | `ffi_ramdisk_close`, `ffi_ramdisk_device_init`, `ffi_ramdisk_device_exit` | `src/device/ramdisk.rs:252`, `:269`, `:284` |
| BlueDBM | `ffi_bluedbm_close`, `ffi_bluedbm_device_init`, `ffi_bluedbm_device_exit` | `src/device/bluedbm.rs:857`, `:882`, `:897` |
| Raspberry | `ffi_raspberry_close`, `ffi_raspberry_device_init`, `ffi_raspberry_device_exit` | `src/device/raspberry.rs:402`, `:439`, `:455` |
| Zone | `ffi_zone_device_init`, `ffi_zone_device_exit` | `src/device/zone.rs:722`, `:737` |

The `bits`, `crc32`, `list` and `lru` headers keep their existing C ABI
symbols (`src/bits.rs:89`, `src/crc32.rs:17`, `src/list.rs:35`,
`src/lru.rs:155`). They do not cross the flash, FTL or device boundary.

### 3.2 C callback and vtable crossings

- `flash_operations PAGE_FOPS` stores the five C callbacks
  `page_ftl_open_interface`, `page_ftl_write_interface`,
  `page_ftl_read_interface`, `page_ftl_ioctl_interface` and
  `page_ftl_close_interface` (`src/ftl/page_interface.rs:300`, `:66`, `:93`,
  `:185`, `:275`, `:255`). A C caller reaches these through `flash->f_op`. A
  native caller reaches the same functions through `ffi_flash_write` and
  `ffi_flash_read`, which look the pointers up on the raw handle.
- `device_operations` is built in `BackendHeader` and stored in
  `BackendSlot<B>` (`src/device/adapter.rs:88`, `:97`). Its entries are
  `shim_open`, `shim_write`, `shim_read`, `shim_erase` and `shim_close`
  (`:113`, `:131`, `:141`, `:151`, `:161`). Each shim recovers the typed
  backend from `d_private` and calls the safe `DeviceBackend` trait. The
  backend table also carries `native_flush` (`:172`), reached through
  `DeviceHandle::flush` without a C request.
- `complete_request` is the C completion callback stored in every internal
  `device_request` (`src/device/adapter.rs:507`). It calls
  `completion::finish`, which signals the request condition variable that
  `DeviceHandle::read_page`, `write_page` and `erase_segment` wait on.

### 3.3 Raw pointer and request conversions inside the crate

- `FlashHandle` converts at the C edges only: `FlashHandle::from_raw` and
  `into_raw` (`src/flash.rs:105`, `:114`). `page_interface` converts the
  `Box<PageFtl>` to and from `f_private` in the `ffi_*` wrappers, while
  `init_module` and `exit_module` use the handle methods.
- `DeviceHandle` owns the `Box<device>` from `create_device` and destroys it in
  `Drop` through `destroy_raw` (`src/device/adapter.rs:573`, `:822`,
  `src/device/mod.rs:655`). The raw backend init/exit symbols convert their
  `*mut device` to `DeviceMut` before calling the native `init_backend` or
  `uninstall_backend` paths (`src/device/ramdisk.rs:269`, `src/device/mod.rs:662`).
- `page_request_from_raw` decodes a C `device_request` into `PageRequest`
  (`src/device/adapter.rs:541`). `ffi_page_ftl_read`, `ffi_page_ftl_write`,
  `ffi_page_ftl_submit_request` and `ffi_page_ftl_segment_data_init` call it
  at the edge (`src/ftl/page_read.rs:110`, `src/ftl/page_write.rs:253`,
  `src/ftl/page_core.rs:823`, `:848`). On success those wrappers call
  `ffi_device_free_request`, matching C's ownership split.
- `PageRequest::erase` is the native erase request the collector and ioctl
  pass to `gc_from_list` (`src/ftl/request.rs:50`, `src/ftl/page_gc.rs:215`).
  `DeviceHandle::erase_segment` allocates its own C-layout request and drops
  it before returning.

## 4. The read path

```mermaid
sequenceDiagram
    participant C as caller
    participant I as page_interface
    participant Core as page_core
    participant R as page_read
    participant H as DeviceHandle
    participant B as backend

    C->>I: f_op read buffer count offset
    I->>I: PageFtlLock acquire and check O_RDONLY or O_RDWR
    loop one PageRequest per page of the buffer
        I->>Core: submit_request(&mut PageRequest)
        Core->>R: read_page
        R->>R: resolve lpn and in-page offset
        alt LPN is unmapped
            R-->>I: zero fill, data_len
        else LPN is mapped
            R->>R: check offset plus length fits the page
            R->>H: read_page(paddr, whole buffer or scratch)
            H->>H: allocate internal device_request
            H->>B: d_op read through shim_read
            B-->>H: RequestToken::complete
            H->>H: wait on completion and drop request
            R-->>I: data_len
        end
    end
    I-->>C: bytes read
```

The interface holds one lock for the whole transfer and builds one native
`PageRequest` per page, so a transfer that does not start or end on a page
boundary submits a partial first and last request
  (`src/ftl/page_interface.rs:137`, `:232`). Each iteration calls
`submit_request`, which switches on the request direction and calls
`read_page` (`src/ftl/page_core.rs:211`).

`read_page` resolves the LPN and the in-page offset, refuses an LPN at or past
the table with `EINVAL` (`src/ftl/page_read.rs:48`), and zero fills an
unmapped page (`:56`). A whole-page read hands the caller's slice to
`DeviceHandle::read_page` directly (`:77`). A partial read stages the whole
page in a scratch `Vec` and copies the requested subrange out (`:82`). The
adapter allocates one internal `device_request`, installs `complete_request`,
calls `d_op->read`, waits on completion when the call returns non-negative
and drops the request on every path (`src/device/adapter.rs:512`, `:714`).

Failure shape: a missing handle or a null request is `EINVAL`, a failed
request allocation is `ENOMEM`, and a device failure is the backend's negated
errno. A short read is not treated specially here, the caller's loop advances
by what was returned (`src/ftl/page_interface.rs:242`).

## 5. The write path

```mermaid
sequenceDiagram
    participant C as caller
    participant I as page_interface
    participant Core as page_core
    participant W as page_write
    participant Map as page_map
    participant H as DeviceHandle
    participant B as backend

    C->>I: f_op write buffer count offset
    I->>I: PageFtlLock acquire, check O_WRONLY or O_RDWR
    loop one PageRequest per page of the buffer
        I->>Core: submit_request(&mut PageRequest)
        Core->>W: write_page
        W->>Map: get_free_page
        alt LPN already mapped
            W->>W: read_for_overwrite into a page buffer
        end
        W->>W: splice the caller bytes at the page offset
        W->>H: write_page(paddr, payload)
        H->>B: d_op write through shim_write
        B-->>H: RequestToken::complete
        H->>H: wait for completion and drop request
        W->>W: return the page buffer to the worker
        W->>W: update_metadata
        W->>Map: update_map stores the new address
        W-->>I: write_size
    end
    I-->>C: bytes written
```

`write_page` checks the LPN bound and the in-page bound, then asks
`get_free_page` for a page (`src/ftl/page_write.rs:158`). The allocator starts
at `alloc_segnum`, walks every segment once, skips bad segments and segments
with no free page, takes the first zero bit of the chosen segment's
`use_bits`, sets it, decrements `nr_free_pages`, increments `nr_valid_pages`
and advances the cursor (`src/ftl/page_map.rs:36`).

A partial write takes this worker's reusable page buffer instead of allocating
one per call (`src/ftl/page_write.rs:47`). For an already mapped LPN,
`read_for_overwrite` reads the page from the start of the page holding the LPN,
not from the caller's offset (`:95`). An unmapped LPN zero fills the page
buffer first. The new bytes are spliced in, and the whole page goes to
`DeviceHandle::write_page` (`:227`). That call owns an internal request, waits
for the backend completion and drops the request before returning
(`src/device/adapter.rs:748`). `write_page` returns the page buffer to the
worker after the call, on both success and failure. A partial write still
programs a whole physical page.

`update_metadata` invalidates the previous mapping, appends the LPN to the new
segment's `lpn_list` and calls `update_map` (`src/ftl/page_write.rs:111`).
Invalidation clears the `trans_map` entry and decrements `nr_valid_pages`,
but deliberately leaves `nr_free_pages` alone: an invalidated page is still
programmed until the erase (`:66`). When the segment has no free page left
and is not already queued, invalidation puts it at the head of `gc_list` and
sets its bit in `gc_seg_bits` (`:82`).

The write path reports `EINVAL` for either bound, `EFAULT` for no free page
and for a failed read-for-overwrite, `ENOMEM` when the internal adapter
request cannot be allocated, and the backend's negated errno for a failed
write. A backend that reports a non-negative short write is turned into `EIO`
(`src/device/adapter.rs:764`).

## 6. The GC path

Two things trigger collection:

- The collector thread wakes once a second (`src/ftl/page_core.rs:45`) and
  runs `gc_pass`, which skips the pass while the free-page fraction is above
  `PAGE_FTL_GC_THRESHOLD` and otherwise collects up to
  `PAGE_FTL_GC_RATIO` of the segments (`:229`, `:232`, `:237`).
- The `PAGE_FTL_IOCTL_TRIM` ioctl collects the whole queue, because it passes
  `PAGE_FTL_GC_ALL` as the ratio (`src/ftl/page_interface.rs:292`).

Both end in `gc_from_list`, which loops `submit_request` with an erase
request. The dispatch turns that request into `do_gc`
(`src/ftl/page_gc.rs:215`, `src/ftl/page_core.rs:211`). The loop stops when
the queue is empty or when the ratio bound is reached.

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
(`src/ftl/page_gc.rs:39`). `valid_page_copy` repeatedly takes the tail of the
victim's `lpn_list`, reads that page whole through `read_valid_page` and
rewrites it through the write path (`:144`, `:82`, `:112`). The write path's
invalidation unlinks the LPN from the victim, which is what advances the walk.
`segment_erase` sends one erase through `DeviceHandle::erase_segment`
(`:65`). `segment_data_init` resets the free count, the valid count, the
bitmap and the list before `gc_seg_bits` is cleared
  (`src/ftl/page_core.rs:140`, `src/ftl/page_gc.rs:194`).

The checkpoint fits at the lifecycle boundary, not in the pass. `close` joins
the collector and then writes `<device name>.ckpt`: magic, version,
`alloc_segnum`, the device geometry, the entry count, a CRC32 over header and
body, the whole L2P table, and one free page count per segment
(`src/ftl/page_core.rs:308`, `:768`). `open` loads it back before spawning the
collector and rebuilds each segment's `use_bits` from the free counts, not
from the mapping, so an invalidated but still programmed page is not handed
out twice (`:394`, `:634`). A file that fails any check is ignored and the
mapping starts empty. A collector that panicked makes the join fail, and
`close` deletes the checkpoint instead of writing one (`:768`).

One consequence worth naming: when `do_gc` fails after `pick_gc_target`, the
segment has already left `gc_list` and its `gc_seg_bits` bit is still set, so
invalidation will not queue it again. The segment stays stranded until the
next `open`.

## 7. Data structures and the lock

Every field lives in `PageFtl` or `PageFtlSegment`, both in
`src/ftl/mod.rs`. The line numbers below are that file's.

| Structure | Line | Holds | Guarded by |
| --- | --- | --- | --- |
| `trans_map` | 381 | one `u32` PADDR per LPN | `PageFtlLock` |
| `alloc_segnum` | 383 | round-robin cursor | `PageFtlLock` |
| `segments` | 385 | one segment per block | `PageFtlLock` |
| `dev` | 388 | owned `DeviceHandle` | open and close only |
| `mutex` | 392 | the FTL lock itself | n/a |
| `gc_thread` | 395 | collector handle | n/a |
| `o_flags` | 397 | open flags | open and close only |
| `gc_list` | 399 | queued segments, head first | `PageFtlLock` |
| `gc_seg_bits` | 401 | segments already queued | `PageFtlLock` |
| `checkpoint` | 406 | path `close` writes to | open and close only |
| `nr_free_pages` | 324 | free pages in a segment | `AtomicI32` |
| `nr_valid_pages` | 326 | live pages in a segment | `AtomicI32` |
| `use_bits` | 328 | programmed pages | `PageFtlLock` |
| `lpn_list` | 330 | LPNs, oldest first | `PageFtlLock` |

`open` builds and restores these before the collector exists, and `close`
takes the collector handle under the mutex and tears the rest down after the
join, so the checkpoint restore and teardown paths run without the lock
(`src/ftl/page_core.rs:634`, `:768`).

Two details that the comments make easy to get wrong:

- `lpn_list`'s **last** element is the list head, the most recently written
  page, and that is the end the GC walk reads (`src/ftl/mod.rs:329`,
  `src/ftl/page_gc.rs:144`).
- `nr_free_pages` is not decremented on invalidation, only on allocation, and
  it is reset by the erase. That is why the checkpoint can rebuild `use_bits`
  from it: programmed pages are the prefix below the free count
  (`src/ftl/page_core.rs:394`).

## 8. Concurrency model

There is exactly one FTL lock. `PageFtl::mutex` is a `Box<Mutex<()>>` on its
own allocation, so taking it never writes inside the FTL allocation another
thread borrows. `PageFtlLock` takes it and returns the exclusive `&mut
PageFtl` borrow behind it (`src/ftl/mod.rs:520`, `:532`, `:541`). The borrow
alone would not exclude a second caller, because both callers reach the same
structure through a raw pointer, so the mutex is what makes the borrow
exclusive.

The one global lock stays, so serial throughput is the intended ceiling for
now (Issue #164). A write holds the same borrow the collector and checkpoint
use while it programs the device, so a narrower lock would have to track pages
in flight. To keep the handoff cheap, `PageFtlLock` spins on `try_lock` for
`SPIN_ATTEMPTS` rounds before parking (`src/ftl/mod.rs:546`, `:532`).

Nine sites acquire it. The operation sites hold it for a whole operation and
`close`/`open` lock the mutex directly only to move the collector handle and
checkpoint path:

- the three flash hooks `page_ftl_write_interface`, `page_ftl_read_interface`
  and `page_ftl_ioctl_interface` (`src/ftl/page_interface.rs:106`, `:203`,
  `:283`), each for the entire multi-page transfer
- the `ffi_` entry points of read, write and GC (`src/ftl/page_read.rs:122`,
  `src/ftl/page_write.rs:265`, `src/ftl/page_gc.rs:252`, `:279`)
- the dispatch entry point `ffi_page_ftl_submit_request`
  (`src/ftl/page_core.rs:834`)
- one turn of the collector thread, taken around the whole pass
  (`src/ftl/page_core.rs:294`)

`page_core::open` runs the segment and checkpoint setup before the collector
exists, then writes the handle and checkpoint path under the mutex. `close`
takes the handle under the mutex, releases it, joins the collector, and tears
  the rest down after the join (`src/ftl/page_core.rs:683`, `:775`).

A poisoned lock is recovered, not propagated. `lock_recover` logs and takes
the guarded state back, because a collector panic must not turn into a panic
in every later caller (`src/ftl/mod.rs:561`). The mapping a panicked pass may
have torn is handled by `close` deleting the checkpoint, as above.

Where atomics and pthread primitives actually appear:

- `nr_free_pages` and `nr_valid_pages` are `AtomicI32`, read and updated with
  `SeqCst` by the allocator, invalidation, the GC victim pick and the
  checkpoint restore.
- The collector's stop request is a process-wide `static
  Mutex<Option<HashSet<usize>>>` keyed by FTL address, so one FTL's close
  stops only its own thread (`src/ftl/page_core.rs:53`).
- `device_request` embeds a `pthread_mutex_t` and a `pthread_cond_t` around
  `is_finish` (`src/device/mod.rs:297`, `:299`). The device adapter allocates
  one per I/O, the C-ABI completion callback signals it and the adapter waits
  on it (`src/device/adapter.rs:512`, `:507`, `:714`).
- `struct device` also embeds a `pthread_mutex_t` (`src/device/mod.rs:400`).
  It is initialized and destroyed in `module_init_with` and `destroy_device`
  (`:686`, `:640`) but no code in this tree locks it.
- The raspberry backend serializes its libnand calls with its own
  `Mutex<()>`, one guard per call (`src/device/raspberry.rs:236`).

There is no read/write lock and no per-bus lock. Both were removed from the C
original and nothing replaced them (`src/ftl/mod.rs:22`).

## 9. Build shape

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

Five features gate optional code, and each maps to a `Makefile` switch:

| Feature | Effect | Switch |
| --- | --- | --- |
| `silent` | `pr_*!` are no-ops | `USE_LOG_SILENT=1` |
| `legacy-random` | legacy benchmark seed | `USE_LEGACY_RANDOM=1` |
| `zone` | zoned backend, 3/3/5/21 bits | `USE_ZONE_DEVICE=1` |
| `bluedbm` | bluedbm backend | `USE_BLUEDBM_DEVICE=1` |
| `raspberry` | raspberry backend | `USE_RASPBERRY_DEVICE=1` |

The geometry each feature selects is generated from `ftl.yaml` into
`src/ftl_config.rs` and `include/ftl-config.h` (`make config`, gated by
`make check-config`).

A backend feature changes the address bit split, not just the backend table
entry (`src/ftl_config.rs`), so a non-default build decodes a `device_address`
differently from the default build. The C headers in `include/` are the ABI
contract for consumers: the 47 `#[no_mangle]` symbols listed in
`docs/c-abi.md` are unchanged by this boundary refactor.
