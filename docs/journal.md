# Journal and checkpoints

The page FTL keeps its L2P table and allocator state in the trailing device
segments. Recovery stays on the device, so no host filesystem is required.
This document covers the on-device layout, record formats, write ordering and
open-time recovery. The source is `src/ftl/page/journal.rs` and
`src/ftl/page/journal/`.

## Device layout

`layout_for()` reserves three groups at the end of the device: two alternating
checkpoint slots and one journal segment. User data and garbage collection use
segments `0 .. user_segments - 1`.

```mermaid
flowchart LR
    user["user segments<br/>0 .. user_segments - 1"]
    slot0["checkpoint slot 0"]
    slot1["checkpoint slot 1"]
    journal["journal segment<br/>last segment"]
    user --- slot0 --- slot1 --- journal
```

A checkpoint slot takes as many segments as its header and body need.
`layout_for()` binary-searches for the smallest slot size that fits. The
current geometries give:

| Backend | Slot segments | Reserved segments |
| --- | ---: | ---: |
| ramdisk | 1 | 3 |
| file | 1 | 3 |
| bluedbm | 2 | 5 |
| raspberry | 3 | 7 |

The reserved count is always `2 * slot_segments + 1`. User allocation, the
L2P table and GC stop at `user_segments`.

## Checkpoint format

A checkpoint stores the whole in-memory mapping and allocator state in one
slot. The first page holds a 72-byte header. Later pages hold the body, which
is the L2P `u32` table followed by one `u32` free page count per user segment.

| Offset | Size | Header field |
| ---: | ---: | --- |
| 0 | 4 | magic (`0x5046434b`) |
| 4 | 4 | format version (`1`) |
| 8 | 8 | generation |
| 16 | 8 | end sequence |
| 24 | 8 | allocator segment |
| 32 | 8 | total segments |
| 40 | 8 | user segments |
| 48 | 8 | pages per segment |
| 56 | 8 | map entry count |
| 64 | 4 | body length |
| 68 | 4 | CRC32 over header prefix and body |

A newly written slot is valid only after the header page is durable. Compaction
erases the inactive slot, writes the body pages and flushes, then writes the
header page last and flushes again. The previous slot stays valid throughout
that sequence. Recovery selects the valid slot with the higher generation,
breaking an equal generation on the higher slot index. An invalid slot is
ignored when the other slot is valid. If neither slot is valid and no journal
record replays, open fails with the recorded error.

The checkpoint body records the segment free counts. Recovery derives each
segment's `used` count as `pages_per_segment - free_pages`.

## Journal record format

Each journal record occupies one page. The header is 28 bytes. The remaining
bytes after the payload are zero. The current record format version is `2`.
Recovery treats any other version as an unsupported format.

| Offset | Size | Record field |
| ---: | ---: | --- |
| 0 | 4 | magic (`0x50464a31`) |
| 4 | 4 | format version (`2`) |
| 8 | 8 | sequence number |
| 16 | 4 | record kind |
| 20 | 4 | payload length |
| 24 | 4 | CRC32 over header prefix and payload |
| 28 | variable | payload |

The six record kinds are:

| Value | Kind | Payload | Replay effect |
| ---: | --- | --- | --- |
| 1 | `Claim` | physical address `u32` | Advance used count and alloc cursor |
| 2 | `Commit` | LPN `u32`, physical address `u32` | Set the L2P mapping |
| 3 | `EraseBegin` | segment `u32` | Mark the segment pending erase |
| 4 | `EraseDone` | segment `u32` | Clear pending and reset the used count |
| 5 | `ClaimBatch` | count, then `u32` paddrs | Advance used, alloc per entry |
| 6 | `CommitBatch` | count, then `u32` LPN/paddr pairs | Set each L2P mapping |

`Claim` runs before the data page program. It records that a page was taken
from the allocator, even if the data program never completes. `Commit` and
`CommitBatch` run after the data page and its flush. They are the only records
that create L2P mappings. A claimed page without a commit is left used and
unmapped until its segment is erased.

A batch payload starts with its entry count and then carries the packed
entries. With the default 8192 byte page and 28 byte header, one claim batch
holds 2040 entries and one commit batch holds 1020 entries. A batch record is
valid only when the whole page decodes and checksums, so a torn or partly
programmed page is discarded as an incomplete tail. Recovery rejects a zero
count, a count that overflows the payload length and a payload length that
does not match the count before indexing any entry.

## Write and erase ordering

Every journal append writes one record page and flushes the device. A
multi-page write allocates its pages, journals one claim batch, programs the
data pages, then journals one commit batch. Each phase ends with one device
flush.

```mermaid
sequenceDiagram
    participant W as write_pages
    participant J as journal
    participant D as device
    W->>W: allocate all pages
    W->>J: append_claim_batch(paddrs)
    J->>D: write claim batch page, then flush
    W->>D: program all data pages
    W->>J: flush_journal()
    J->>D: flush
    W->>J: append_commit_batch(lpns, paddrs)
    J->>D: write commit batch page, then flush
```

A write larger than one batch splits into commit-batch-sized chunks. Each
chunk keeps the same phase order and costs three flushes. A single-page write
uses one claim record and one commit record with the same ordering, so its
floor is two record pages and three flushes until group commit exists.

A failure during the data phase commits the pages already programmed as one
commit batch and returns that prefix as partial progress. Pages claimed but
not programmed or committed stay allocated and unmapped. A full segment holding
them is queued for GC, and recovery rebuilds that queue from checkpoint and
journal state.

GC copies its live pages through the same batched path. It records the erase
intent before issuing the erase and records completion after resetting the
segment metadata.

```mermaid
sequenceDiagram
    participant G as do_gc
    participant J as journal
    participant D as device
    G->>J: append_erase_begin(segnum)
    J->>D: write record page, then flush
    G->>D: erase segment
    G->>J: flush_journal()
    J->>D: flush
    G->>G: segment_data_init()
    G->>J: append_erase_done(segnum)
    J->>D: write record page, then flush
```

The flush boundaries mean a crash can leave work at one of these points:

| Crash point | Recovered state |
| --- | --- |
| Before the claim record or claim batch is durable | Page is not claimed |
| After claim batch, during data or before commit | Page is used and unmapped |
| After commit record or commit batch | L2P mapping points to the page |
| After erase begin, before erase done | Recovery erases the segment again |
| After erase done | Segment is reset and reusable |

## Recovery

`journal::recover()` runs during `open()` after the device is ready and before
the GC thread starts. It reads both checkpoint slots, replays the journal and
rebuilds segment metadata.

```mermaid
flowchart TD
    open["open()"] --> layout["layout_for geometry"]
    layout --> slots["read both checkpoint slots"]
    slots --> valid{"valid checkpoint?"}
    valid -- "yes" --> newest["select highest generation<br/>tie on slot index"]
    valid -- "no" --> empty["start empty<br/>base_seq = 0"]
    newest --> scan["scan journal pages from 0"]
    empty --> scan
    scan --> page{"record page"}
    page -- "claim or claim batch" --> claim["advance used and alloc per entry"]
    page -- "commit or commit batch" --> commit["set trans_map entries"]
    page -- "erase begin" --> begin["mark segment pending erase"]
    page -- "erase done" --> done["clear pending and used"]
    page -- "blank or bad tail" --> stop["stop replay"]
    page -- "bad version or payload" --> fail["return error"]
    claim --> scan
    commit --> scan
    begin --> scan
    done --> scan
    stop --> later{"non-blank tail has<br/>later valid record?"}
    later -- "yes" --> fail
    later -- "no" --> resolve["resolve pending erases"]
    resolve --> install["rebuild use_bits, counts, alloc and GC queue"]
    install --> stale["erase stale journal when needed"]
    stale --> state["return JournalState"]
```

Replay rules:

- Records must start at `base_seq + 1` and increase by one. Records at or
  below a valid checkpoint's `end_seq` are obsolete.
- A blank or invalid record ends the valid prefix. A later valid record above
  `base_seq` makes the state corrupt and fails open.
- An unsupported journal format version or invalid record payload fails open.
  A batch record with a zero count, a mismatched length or a physical address
  field equal to `PADDR_EMPTY` is an invalid payload.
- A pending erase is repeated only when the segment has no live mapping. A
  live mapping on a pending segment fails open as corrupt.
- The rebuilt mapping must be unique and fit the segment used counts.

Recovery also reconstructs `use_bits`, `nr_free_pages`, `nr_valid_pages`,
the segment LPN lists and the GC queue. If no record replayed and the journal
holds stale or torn data, recovery erases the journal before returning. A
fresh erased device opens empty without that erase.

## Compaction and close

`close()` joins the GC thread first. When the journal has replayed records and
is not marked broken, close writes a checkpoint to the inactive slot, advances
the generation, erases the journal and resets the journal cursor. The old
checkpoint remains valid until the new header page is durable. A failed
checkpoint write marks the attached journal broken and prevents later mutation
from using that uncertain state.

When the journal reaches the end of its segment during normal operation,
`append()` compacts before writing the next record. A panicked collector skips
close compaction, so the next `open()` replays the journal. A failed
compaction marks the journal broken and also leaves the last durable
checkpoint and journal for the next `open()` to recover.

## Block FTL journal

`BlockFtl` uses the same trailing layout: two alternating checkpoint slots
and one append-only journal segment. Its layout search accounts for the larger
checkpoint body, which stores one byte per user segment kind, the block map
and every log block page map. The user segment count is the device segment
count minus `2 * slot_segments + 1`.

| Value | Kind | Payload | Replay effect |
| ---: | --- | --- | --- |
| 1 | `LogActivate` | LBN, log block index, segment | Activate a log block |
| 2 | `LogClaim` | LBN, offset, page | Advance `next_page` before programming |
| 3 | `LogCommit` | LBN, offset, page | Set the log page map entry |
| 4 | `MergeBegin` | LBN, target | Reserve the merge target as pending |
| 5 | `MergeCommit` | LBN, target | Switch the block and retire old segments |
| 6 | `EraseDone` | segment | Release a pending segment to the free list |
| 7 | `Quarantine` | segment | Mark a pending segment quarantined |

A log write claims the next page and flushes the claim record before the
device program. After the program and device flush it appends a commit record.
A failed program leaves the claimed page unavailable and keeps the previous
mapping. A merge records its target before copying pages, flushes the target
pages, then appends the commit record. A crash before that commit rolls back
the target and keeps the old mapping and log block. Old data and log segments
become pending at commit and are erased before release or quarantine.

A block checkpoint body holds the complete segment-kind array, the block map
and each log block header with its page map. The body pages are written in
increasing page order, then the header page, with a device flush after each
phase. The inactive slot is erased first, so the previous generation stays
valid until the new header is durable. Recovery selects the highest valid
generation, replays complete records after its end sequence, stops at a torn
tail and rejects a later valid record behind that tail. Corrupt checkpoint
state with no valid slot fails `open`. Pending segments replayed from the
journal or checkpoint are erased and journaled as completed before `open`
returns.

## Disabling the journal

Build with the `no-journal` feature to remove the page and block journal and
checkpoint layers for volatile performance measurements:

```bash
cargo test --lib --features no-journal
make USE_NO_JOURNAL=1 benchmark.out
```

In that build the journal entry points compile to no-ops. `open` reserves no
segments, skips recovery and starts with an empty mapping. Writes and GC skip
journal records and flush calls. `close` writes no checkpoint. The FTL uses
every device segment for user data, so its capacity differs from the journaled
build.

This mode has no recovery or persistence guarantee. The mapping is lost when
the FTL closes or the process exits. Use a fresh volatile device, typically
ramdisk, for each run. Do not reuse an existing file or zone image. Without
the reserved journal segments, a reopened image has no mapping for its
previously programmed pages.

## Module layout

| File | Responsibility |
| --- | --- |
| `src/ftl/page/journal.rs` | facade, `JournalState`, shared constants |
| `src/ftl/page/journal/layout.rs` | slot placement and capacity search |
| `src/ftl/page/journal/codec.rs` | record and checkpoint encoding |
| `src/ftl/page/journal/write.rs` | append and checkpoint compaction |
| `src/ftl/page/journal/recovery.rs` | checkpoint choice, replay, rebuild |
| `src/ftl/page/journal/storage.rs` | page I/O, erase and device flush |
| `src/ftl/page/journal/noop.rs` | no-op entry points for `no-journal` builds |
| `src/ftl/block/journal.rs` | block journal facade and shared state |
| `src/ftl/block/journal/engine.rs` | block records, checkpoints and recovery |
| `src/ftl/block/journal/noop.rs` | block no-op entry points |
