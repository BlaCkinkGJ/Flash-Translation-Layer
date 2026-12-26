# Guards

Every check in the tree that stops a mistake from becoming a failure at
runtime. Each entry says what it protects, what breaks without it, and how it
is verified. Verification names a `make` target or a CI step, so a reader can
re-run it.

## Header guards

Each of the nine headers wraps its declarations in `#ifndef FOO_H`. The guard
keeps a second include in the same translation unit from redefining a struct,
prototype or macro.

| Guard | Header | Compiled by |
| --- | --- | --- |
| `FLASH_H` | `include/flash.h` | `make consumer-check` |
| `LOG_H` | `include/log.h` | `make consumer-check` |
| `MODULE_H` | `include/module.h` | `make consumer-check` |
| `PAGE_H` | `include/page.h` | `make consumer-check` |
| `BITS_H` | `include/bits.h` | `make check` |
| `CRC32_H` | `include/crc32.h` | `make check` |
| `FTL_CONFIG_H` | `include/ftl-config.h` | `make check` |
| `LIST_H` | `include/list.h` | `make check` |
| `LRU_H` | `include/lru.h` | `make check` |

`make consumer-check` compiles the four headers the consumer includes with gcc
at `-Werror`. The other five are read by cppcheck, flawfinder and lizard
through `make check` but no compilation includes them, so a guard there is
checked by parsing only.

`include/ftl-config.h` is generated from `ftl.yaml` and guards the geometry
overridable at compile time: `DEVICE_PAGE_SIZE` and the four
`DEVICE_NR_*_BITS` macros. Each `#ifndef` supplies a default, so an explicit
`-DDEVICE_NR_*_BITS` still wins. The Rust build reads the same sections
through `src/ftl_config.rs`.

## C++ wrappers

`extern "C"` around the public declarations, guarded by `#ifdef __cplusplus`,
is what lets a C++ consumer link the archive. Without it the C++ compiler
mangles the declarations and the link fails. The wrappers are in the headers
that declare functions, for example `include/module.h`. The `static_assert`
macros choose the C++ or the C spelling behind the same guard in
`include/flash.h`, `include/list.h` and `include/lru.h`.

No target in the tree compiles C++, so this guard has no automated check.
Checked by hand on this tree:

```text
$ g++ -std=c++17 -Wall -Wextra -Werror -Iinclude -c all.cpp -o all.o
$ echo $?
0
```

with `all.cpp` including all nine headers. It compiles, which exercises
the C++ half of every wrapper and every `static_assert` macro, and a probe
that calls `ffi_module_init` leaves `U _ffi_module_init` in the object file,
the unmangled name the archive exports.

## Layout assertions

A struct both sides read by offset is pinned by `_Static_assert` in the header
and by a `layout_matches_c` test in Rust, so a drift fails a build rather than
corrupting memory. The list file names its test `node_layout_matches_c`.

| Assertions | Header | Rust test |
| --- | --- | --- |
| `FLASH_STATIC_ASSERT` | `include/flash.h` | `src/flash.rs` |
| `LIST_STATIC_ASSERT` | `include/list.h` | `src/list.rs` |
| `LRU_STATIC_ASSERT` | `include/lru.h` | `src/lru.rs` |
| zbd sizes | `src/device/zone.rs` | `cargo build --features zone` |

The zbd sizes are pinned by `const _: () = assert!(...)` rather than by a
named test, which is why that row names the build instead.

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

Six features gate backends, behaviours or the NBD binary. A feature that is off
compiles its module out or skips its binary target, so the default build links
no library it does not need.

| Feature | Protects | Verified by |
| --- | --- | --- |
| `silent` | `pr_*` macros are no-ops | `make test USE_LOG_SILENT=1` |
| `legacy-random` | benchmark seed source | `make benchmark.out` |
| `nbd` | `nbd-ftl` binary | CI `nbd` job |
| `bluedbm` | libmemio backend | `cargo build --features bluedbm` |
| `raspberry` | libnand backend | `cargo test --features raspberry` |
| `zone` | libzbd backend | `make zone-smoke`, `cargo test --features zone` |

The features are declared at `Cargo.toml:43` (`silent`), `:48`
(`legacy-random`), `:51` (`nbd`), `:57` (`bluedbm`), `:58` (`raspberry`)
and `:59` (`zone`). The `silent` feature is the Rust side of
`-DENABLE_LOG_SILENT` and swaps `pr_info!`, `pr_warn!` and `pr_err!` for
no-ops (`src/log.rs:50-87`), which CI builds with
`make clean && make test USE_LOG_SILENT=1` (`.github/workflows/build.yml:73-74`).
`legacy-random` drops the `getentropy` seed (`benchmark.rs:555`). The three
backend features are what select a backend module into the tree:
`#[cfg(feature = "zone")] mod zone;` and the matching entry in the device
table (`src/device/mod.rs:597-629`). The `nbd` feature only enables the
`nbd-ftl` binary (`Cargo.toml:33-38`, `:50-51`).

## Makefile switches

The switches are the documented interface, and each device switch also names
the library the backend binds and the geometry its header must be compiled
with.

| Switch | Selects | Effect |
| --- | --- | --- |
| `USE_ZONE_DEVICE=1` | `zone` | `-lzbd`, geometry `3/3/5/21` |
| `USE_BLUEDBM_DEVICE=1` | `bluedbm` | `-lmemio`, geometry `3/3/7/19` |
| `USE_RASPBERRY_DEVICE=1` | `raspberry` | `-lnand -lwiringPi` |
| `USE_LOG_SILENT=1` | `silent` | no-op log macros |
| `USE_LEGACY_RANDOM=1` | `legacy-random` | legacy benchmark seed |
| `USE_DEBUG=1` | none | debug cargo profile |

The switch table lives in the `Makefile`, the geometry and libraries come from
`ftl.yaml`, and the feature mapping drives `RUST_FEATURES`. The raspberry
section sets the `1/1/4/24` bit counts and a 2048 byte page. The generated
`src/ftl_config.rs` and `include/ftl-config.h` come from the same source, so
the Rust crate and any C consumer using the config header agree on geometry.

## CI jobs

Six jobs run on every pull request, and Codacy runs a seventh check.

| Job | Uniquely catches |
| --- | --- |
| `build-and-test-x86_64` | header analysis, the C consumer, clippy |
| `bluedbm-feature` | the BlueDBM counter bound and the erase path |
| `zone-emulator` | the libzbd build and the zoned paths against a real device |
| `concurrency-checker` | a lost wakeup in the completion handshake |
| `memory-safety-checker` | a pointer tag outliving its borrow |
| `nbd` | the `nbd-ftl` build, NBD protocol and ext4 mount |
| Codacy | markdownlint over the documentation |

`build-and-test-x86_64` (`.github/workflows/build.yml:10-106`) runs `make
check` (cppcheck, flawfinder and lizard over the headers,
`Makefile:222-228`), `make flow` (cflow, `Makefile:233-234`), builds the
archive and the two programs, runs the integration test and the benchmark
twice, runs `make consumer-check`, runs the Rust suite with the `silent`
feature, runs clippy as `-D warnings`, runs `make cargo-fmt` and `make
cargo-doc`, and builds `--features silent`. It is the only job that compiles C
and the only one that runs the consumer.

`bluedbm-feature` (`.github/workflows/build.yml:115-145`) runs the suite for the
`BlueDBM` backend, which a test build can do without libmemio because it defines
the seven symbols itself, runs clippy with the `bluedbm` feature and measures
the coverage of those lines. It catches a regression in the erase bound that no
other job compiles with the tests on.

`zone-emulator` (`.github/workflows/build.yml:138-214`) installs `libzbd-dev`,
builds and lints with `--features zone`, creates an emulated zoned device
through `null_blk`, falling back to `zloop`, and runs `make zone-smoke` plus
`cargo test --features zone`. It also measures coverage of those paths. It
catches what the first job cannot: a break in the libzbd binding or in the
zoned request path, neither of which can run without the library and a zoned
device.

`concurrency-checker` (`.github/workflows/build.yml:227-241`)
runs `make cargo-loom`, which builds the crate with `--cfg loom` and puts
Loom in place of the thread scheduler. The model tests drive
`completion::finish` and `completion::wait`,
the same functions `read_end_rq` and `read_page` call, so the interleavings
Loom explores are the production ones. Storing the finished word outside the
lock deadlocks the model, which is what makes the job worth its minutes.

`memory-safety-checker` (`.github/workflows/build.yml:243-256`)
installs nightly with the Miri component and runs `make cargo-miri`, which
puts the page FTL paths (read, write, GC, map, core and interface) and the
container, module and bit helpers under Miri with Tree Borrows. It catches a
raw pointer used outside the borrow
it came from, which is the shape of every buffer handoff these paths make. The
`device::` tests are not in the loop.

`nbd` (`.github/workflows/build.yml:258-319`) installs `e2fsprogs` and the
NBD driver, builds, tests and lints `nbd-ftl` with `--features nbd`, then
attaches `/dev/nbd0`, formats it with ext4, mounts it, writes a 64 KiB file,
unmounts and remounts read-only to read the file back from the device, stops
the process with SIGTERM and checks the saved checkpoint. It is the only job
that compiles `nbd-ftl.rs` and exercises a real block device.

Codacy runs markdownlint, which is the gate for any line this document
touches. Where those six jobs are declared in the workflow, Codacy is
configured outside the tree.

## `cfg(test)` seams

A seam is a production type that a test replaces. Each one exists because the
real dependency cannot run on every machine.

| Seam | Where | Stands in for |
| --- | --- | --- |
| `module_init_with(table, ...)` | `src/module.rs` | the submodule factory table |
| `NandApi` | `src/device/raspberry.rs` | the libnand entry points |
| `MemioApi` | `src/device/bluedbm.rs` | the libmemio entry points |
| libmemio symbols | `src/device/bluedbm.rs` | the library in a test build |
| `TestBackend` and `TestFaults` | `src/ftl/test_support.rs` | a failing device backend |

`module_init_with` takes its table as a parameter, so the shipped table and a
mock table run the same code. `NandApi` and `MemioApi` are structs of function
pointers filled from the real symbols in `system` and from fakes in
`fake_api`. `TestBackend` wraps a real ramdisk and injects read, erase, open
and short-write failures for the page FTL tests.

`page_core::open_without_collector` is the one test-only variant of a
production entry point. It runs the same setup as `open` and leaves the
collector unspawned, for the tests that call the internals directly and so
could not share the FTL with a live thread (`src/ftl/page_core.rs`).

These compile only with `cargo test`, and the `#[cfg(test)]` attribute is what
keeps a fake out of the release archive. Verified by `make test` and, for the
backend features, the matching job or `cargo test --features <name>`.

## Compiler gates

Four gates treat warnings as errors. `cargo clippy --all-targets -- -D
warnings` is the Rust policy now that no C source is compiled
(`Makefile:303-304`), and the lint set lives in `[lints]` in `Cargo.toml`.
`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps` is `make cargo-doc`; it keeps
intra-doc links and public docs compiling. `make consumer-check` compiles the
consumer with `-Wall -Wextra -Werror` (`Makefile:283`), which is what keeps a
header line clean. `make check` runs cppcheck, flawfinder and lizard over the
headers (`Makefile:222-228`), and `make flow` runs cflow over the inline
helpers (`Makefile:233-234`). CI runs all of them, and `bluedbm-feature` and
`nbd` also run clippy with their features.

## Backend selection

One representative flow: how a build picks a device backend from a `USE_*`
switch and lands in the device table.

```mermaid
flowchart TD
    A["make USE_ZONE_DEVICE=1"] --> B["Makefile: RUST_FEATURES += zone"]
    B --> C["cargo feature zone"]
    C --> D["src/ftl/page_interface.rs<br/>init_module matches DeviceModule::Zone"]
    D --> E["PageFtl over Device with ZoneBackend"]
    E --> F["Boxed as dyn Ftl in FlashHandle"]
```

The ramdisk arm is always compiled. Each other arm is gated by its cargo
feature, and a build without the feature returns `-ENODEV`. There is no C
symbol per backend.
