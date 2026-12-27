# Guards

Every check in the tree that stops a mistake from becoming a failure at
runtime. Each entry says what it protects, what breaks without it, and how it
is verified. Verification names a `make` target or a CI step, so a reader can
re-run it.

## Header guards

Each of the four headers wraps its declarations in `#ifndef FOO_H`. The guard
keeps a second include in the same translation unit from redefining a struct,
prototype or macro.

| Guard | Header | Compiled by |
| --- | --- | --- |
| `FLASH_H` | `include/flash.h` | `make consumer-check` |
| `MODULE_H` | `include/module.h` | `make consumer-check` |
| `PAGE_H` | `include/page.h` | `make consumer-check` |
| `BLOCK_H` | `include/block.h` | `make consumer-check` |

`make consumer-check` compiles all four headers with gcc at `-Werror`.

## C++ wrappers

`extern "C"` around the public declarations, guarded by `#ifdef __cplusplus`,
is what lets a C++ consumer link the archive. Without it the C++ compiler
mangles the declarations and the link fails. The wrappers are in the headers
that declare functions, for example `include/module.h`. The `static_assert`
macros choose the C++ or the C spelling behind the same guard in
`include/flash.h`.

No target in the tree compiles C++, so this guard has no automated check.
Checked by hand on this tree:

```text
$ g++ -std=c++17 -Wall -Wextra -Werror -Iinclude -c all.cpp -o all.o
$ echo $?
0
```

with `all.cpp` including all four headers. It compiles, which exercises
the C++ half of every wrapper and every `static_assert` macro, and a probe
that calls `ffi_module_init` leaves `U _ffi_module_init` in the object file,
the unmangled name the archive exports.

## Layout assertions

A struct both sides read by offset is pinned by `_Static_assert` in the header
and by a `layout_matches_c` test in Rust, so a drift fails a build rather than
corrupting memory.

| Assertions | Header | Rust test |
| --- | --- | --- |
| `FLASH_STATIC_ASSERT` | `include/flash.h` | `src/ffi_flash.rs` |
| zbd sizes | `src/device/zone.rs` | `cargo build --features zone` |
| `lpn_list_index` `u16` bound | `src/ftl/page/mod.rs` | `cargo build` |

The zbd sizes and the `lpn_list_index` bound are pinned by
`const _: () = assert!(...)` rather than by a named test, which is why those
rows name the build instead. The `lpn_list_index` assertion requires
`pages_per_segment` to fit in `u16`, so a geometry with more than 65535 pages
per segment fails to compile instead of truncating an index.

Verified by `make test` for the Rust half and `make consumer-check` for the C
half, which compiles the assertions against the consumer compiler's own
offsets.

## Counter bounds

The BlueDBM backend keeps one erase counter per segment in `EraseCounters`,
a pair of `Vec<AtomicI32>` on the backend. libmemio's trim callback indexes
them with a segment number that comes from the device manager, so
`erase_end_request` rejects an index past the vector's length and drops the
update. The callback reaches the counters through the `ctx` that `memio_trim`
hands back, which is why the arrays are no longer process globals.

The arrays are never freed. The wait leaves a bad segment while up to
`blocks_per_segment - 1` of its callbacks can still arrive, and `memio_close`
does not drain the erase requests it issued, so a completion can follow the
close. The callback runs under the board, so a write past the array has no
operating system check behind it. That is the failure issue #16 reports. Two
callers keep the range in bounds as well. The wait returns on a range past the
counters, where it used to poll for an update that never arrives, and `erase`
refuses a segment at or past `nr_segments` before the trim, so a caller gets
`-EINVAL` rather than a success for an erase nobody waited for.

Verified by `cargo test --lib --features bluedbm`, which runs on a machine
without libmemio, by the `bluedbm-feature` CI job, and by the coverage job that
records the lines it hits. A real build of the feature asks the linker for the
library, at `afb9e5a` or later because the `memio_trim` it names takes the
context argument, while a test build defines the seven symbols itself and swaps
a fake table into `MemioApi` for the erase path.

## Cargo features

Eight features gate backends, behaviours or the NBD binary. A feature that is
off compiles its module out, swaps in a no-op path or skips its binary target,
so the default build links no library it does not need.

| Feature | Protects | Verified by |
| --- | --- | --- |
| `silent` | `pr_*` macros are no-ops | `make test USE_LOG_SILENT=1` |
| `legacy-random` | benchmark seed source | `make benchmark.out` |
| `no-journal` | volatile mode | `cargo test --lib --features no-journal` |
| `file` | file-backed persistent backend | `cargo test --lib --features file` |
| `nbd` | `nbd-ftl` binary | CI `nbd` job |
| `bluedbm` | libmemio backend | `cargo build --features bluedbm` |
| `raspberry` | libnand backend | `cargo test --features raspberry` |
| `zone` | libzbd backend | `make zone-smoke`, `cargo test --features zone` |

The features are declared in `Cargo.toml`'s `[features]` section. The `silent`
feature is the Rust side of `-DENABLE_LOG_SILENT` and swaps `pr_info!`,
`pr_warn!` and `pr_err!` for no-ops (`src/log.rs:50-83`), which CI builds with
`make clean && make test USE_LOG_SILENT=1`
(`.github/workflows/build.yml:78-79`). `legacy-random` drops the `getentropy`
seed (`benchmark.rs:514-515`). The four backend features select a backend module
into the tree through `src/device/mod.rs` and the page FTL factory.
`no-journal` swaps both the page and block journal modules for their no-op
entry points, and `file`
adds the persistent file backend. The `nbd` feature only enables the `nbd-ftl`
binary. File backend direct I/O comes from `backend.file.direct` in `ftl.yaml`,
not from a cargo feature. It uses `O_DIRECT` on Linux and `F_NOCACHE` on macOS
when true, and buffered I/O when false.

## Makefile switches

The switches are the documented interface, and each device switch also names
the library the backend binds. Its cargo feature selects the geometry section
from `ftl.yaml`.

| Switch | Selects | Effect |
| --- | --- | --- |
| `USE_FILE_DEVICE=1` | `file` | geometry `2/2/7/6`, no extra library |
| `USE_ZONE_DEVICE=1` | `zone` | `-lzbd`, geometry `3/3/5/21` |
| `USE_BLUEDBM_DEVICE=1` | `bluedbm` | `-lmemio`, geometry `3/3/7/19` |
| `USE_RASPBERRY_DEVICE=1` | `raspberry` | `-lnand -lwiringPi` |
| `USE_LOG_SILENT=1` | `silent` | no-op log macros |
| `USE_LEGACY_RANDOM=1` | `legacy-random` | legacy benchmark seed |
| `USE_NO_JOURNAL=1` | `no-journal` | volatile benchmark mode |
| `USE_DEBUG=1` | none | debug cargo profile |

The switch table lives in the `Makefile`, the geometry and libraries come from
`ftl.yaml`, and the feature mapping drives `RUST_FEATURES`. The raspberry
section sets the `1/1/4/24` bit counts and a 2048 byte page. The generated
`src/ftl_config.rs` carries those values into the Rust crate.

## CI jobs

Six jobs run on every pull request, and Codacy runs a seventh check.

| Job | Uniquely catches |
| --- | --- |
| `build-and-test-x86_64` | header analysis, the C consumer, clippy |
| `bluedbm-feature` | the BlueDBM counter bound and the erase path |
| `zone-emulator` | the libzbd build and the zoned paths against a real device |
| `concurrency-checker` | a lost wakeup in the completion handshake |
| `memory-safety-checker` | a pointer tag outliving its borrow |
| `nbd` | the `nbd-ftl` build, NBD protocol, file backend and ext4 mount |
| Codacy | markdownlint over the documentation |

`build-and-test-x86_64` (`.github/workflows/build.yml:15-122`) runs `make
check` (cppcheck, flawfinder and lizard over the headers,
`Makefile:220-226`), `make flow` (cflow, `Makefile:234-235`), builds the
archive and the two programs, runs the integration test and the benchmark
twice, runs `make consumer-check`, runs the Rust suite with the `silent`
feature, runs clippy as `-D warnings`, runs `make cargo-fmt` and `make
cargo-doc`, and builds `--features silent`. It is the only job that compiles C
and the only one that runs the consumer.

`bluedbm-feature` (`.github/workflows/build.yml:123-155`) runs the suite for the
`BlueDBM` backend, which a test build can do without libmemio because it defines
the seven symbols itself, runs clippy with the `bluedbm` feature and measures
the coverage of those lines. It catches a regression in the erase bound that no
other job compiles with the tests on.

`zone-emulator` (`.github/workflows/build.yml:156-237`) installs `libzbd-dev`,
builds and lints with `--features zone`, creates an emulated zoned device
through `null_blk`, falling back to `zloop`, and runs `make zone-smoke` plus
`cargo test --features zone`. It also measures coverage of those paths. It
catches what the first job cannot: a break in the libzbd binding or in the
zoned request path, neither of which can run without the library and a zoned
device.

`concurrency-checker` (`.github/workflows/build.yml:238-253`)
runs `make cargo-loom`, which builds the crate with `--cfg loom` and puts
Loom in place of the thread scheduler. The model tests drive
`completion::finish` and `completion::wait`,
the same functions `read_end_rq` and `read_page` call, so the interleavings
Loom explores are the production ones. Storing the finished word outside the
lock deadlocks the model, which is what makes the job worth its minutes.

`memory-safety-checker` (`.github/workflows/build.yml:254-267`)
installs nightly with the Miri component and runs `make cargo-miri`, which
puts the page FTL paths (read, write, GC, map, core and interface) and the
CRC32 and bit helpers under Miri with Tree Borrows. It catches a
raw pointer used outside the borrow
it came from, which is the shape of every buffer handoff these paths make. The
`device::` tests are not in the loop.

`nbd` (`.github/workflows/build.yml:268-326`) installs `e2fsprogs` and the
NBD driver, builds, tests and lints `nbd-ftl` with `--features 'nbd file'`,
then attaches `/dev/nbd0` over the file backend, formats it with ext4, mounts
it, writes a 64 KiB file, unmounts and remounts read-only to read the file back
from the device, and stops the process with SIGTERM. It checks the file-backed
store that holds the on-device journal and checkpoint. It is the only job that
compiles `nbd-ftl.rs` and exercises a real block device.

Codacy runs markdownlint, which is the gate for any line this document
touches. Where those six jobs are declared in the workflow, Codacy is
configured outside the tree.

## `cfg(test)` seams

A seam is a production type that a test replaces. Each one exists because the
real dependency cannot run on every machine.

| Seam | Where | Stands in for |
| --- | --- | --- |
| `module_init_with(table, ...)` | `src/module.rs` | the factory table |
| `NandApi` | `src/device/raspberry.rs` | the libnand entry points |
| `MemioApi` | `src/device/bluedbm.rs` | the libmemio entry points |
| libmemio symbols | `src/device/bluedbm.rs` | the library in a test build |
| `TestBackend`, `TestFaults` | `src/ftl/page/test_support.rs` | fault backend |
| `BlockFixture` | `src/ftl/block/test_support.rs` | ordered backend |
| `TestFlash` | `src/device/test_flash.rs` | persistent fault backend |
| `BlockDevice` and `MockFtl` | `nbd-ftl.rs` | NBD FTL flush seam |

`module_init_with` takes its table as a parameter, so the shipped table and a
mock table run the same code. `NandApi` and `MemioApi` are structs of function
pointers filled from the real symbols in `system` and from fakes in
`fake_api`. `TestBackend` wraps a real ramdisk and injects read, erase, open,
short-write and flush failures for the page FTL tests. `MockFtl` implements
the NBD server's `BlockDevice` trait so flush commands and failures can be
observed without a kernel device.

Test-only accessors beside those seams are `Device::board_mut` and
`Board::badseg_bitmap_len` in `src/device/mod.rs`, the `RESERVED_SEGMENTS`
constants in `src/ftl/page/journal.rs` and `src/ftl/page/journal/noop.rs`,
`total_segments_for_user` in `src/ftl/block/journal/engine.rs` and
`src/ftl/block/journal/noop.rs` for the block fixture, and
`PageFtl::collector_parks` in `src/ftl/page/mod.rs`.

`page::core::open_without_collector` is the safe setup entry point. The
production `PageFtlHandle::open` calls it under the state mutex and then
spawns the collector. Tests that drive internals directly call it without a
background thread (`src/ftl/page/core.rs`).

These compile only with `cargo test`, and the `#[cfg(test)]` attribute is what
keeps a fake out of the release archive. Verified by `make test` and, for the
backend features, the matching job or `cargo test --features <name>`.

## Compiler gates

Four gates treat warnings as errors. `cargo clippy --all-targets -- -D
warnings` is the Rust policy now that no C source is compiled
(`Makefile:302-303`), and the lint set lives in `[lints]` in `Cargo.toml`.
`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps` is `make cargo-doc`. It keeps
intra-doc links and public docs compiling. `make consumer-check` compiles the
consumer with `-Wall -Wextra -Werror` (`Makefile:281-284`), which is what keeps
a header line clean. `make check` runs cppcheck, flawfinder and lizard over the
headers (`Makefile:220-226`), and `make flow` runs cflow over the inline
helpers (`Makefile:234-235`). CI runs all of them, and `bluedbm-feature` and
`nbd` also run clippy with their features.

## Backend selection

One representative flow: how a build picks a device backend from a `USE_*`
switch and lands in the device table.

```mermaid
flowchart TD
    A["make USE_ZONE_DEVICE=1"] --> B["Makefile: RUST_FEATURES += zone"]
    B --> C["cargo feature zone"]
    C --> D["src/ftl/page/interface.rs<br/>init_module matches DeviceModule::Zone"]
    D --> E["PageFtl over Device with ZoneBackend"]
    E --> F["Boxed as dyn Ftl in FlashHandle"]
```

The ramdisk arm is always compiled. Each other arm is gated by its cargo
feature, and a build without the feature returns `-ENODEV`. There is no C
symbol per backend.
