# Build and test

The agent-facing rules for building and testing. [README.md](../README.md) has
the human walkthrough for installation, macOS, the example and the benchmark.
This file holds the normative targets and the backend matrix an agent needs.

## Prerequisites

- Linux (Ubuntu >= 16.04) needs `git make gcc` and the Rust toolchain
  (`cargo`), where `gcc` is only used by `make consumer-check`, the one C
  compile left.
- CI installs the release `docker/Dockerfile` pins, so the compiler and its
  lints are fixed rather than following the runner image.
- `make check` needs `cppcheck`, `flawfinder` and `lizard==1.17.0`. `make
  flow` needs `cflow`, and `make documents` needs `doxygen`.
- `make config` and `make check-config` run `python3`, and `make check` reaches
  it through `lizard`, so install Python before either.
- The ramdisk backend builds and tests with cargo on macOS, while Docker
  (`make docker-builder`, `make docker-make-test`) covers the Linux-only parts.
- The optional `nbd-ftl` binary needs the Linux `nbd` driver and permission to
  open `/dev/nbdN`, normally as root. Build it with
  `cargo build --features nbd --bin nbd-ftl` and test its protocol loop with
  `cargo test --features nbd --bin nbd-ftl`. Add the `file` feature, as in
  `--features 'nbd file'`, for a persistent backing store across NBD runs.

## Backend build matrix

Each optional backend binds its library by hand, so a consumer of that build
links it too:

- `USE_FILE_DEVICE=1` is the file-backed persistent device and links no extra
  library. `backend.file.direct: true` in `ftl.yaml` opens it with `O_DIRECT` on
  Linux and `F_NOCACHE` on macOS, and `false` keeps buffered I/O. Linux
  filesystems must support direct I/O, and the file page size must be a multiple
  of 4096 bytes.
- `USE_ZONE_DEVICE=1` needs
  [libzbd](https://github.com/westerndigitalcorporation/libzbd).
- `USE_BLUEDBM_DEVICE=1` needs
  [libmemio](https://github.com/pnuoslab/Flash-Board-Tester) at `afb9e5a` or
  later, where `memio_trim` takes the erase callback's context.
- `USE_RASPBERRY_DEVICE=1` needs `libnand` and `wiringPi`.

Each `USE_*_DEVICE` switch enables the cargo feature of the same name (`file`,
`zone`, `bluedbm`, `raspberry`), which selects that backend into the Rust
device table and names the library it needs in `DEVICE_LIBS`. `USE_DEBUG=1`
builds the debug cargo profile, `USE_LOG_SILENT=1` silences the info logs
(`silent`) and `USE_LEGACY_RANDOM=1` takes the legacy generator
(`legacy-random`). `USE_NO_JOURNAL=1` enables the `no-journal` feature, which
turns journal entry points into no-ops and disables checkpoints for volatile
performance runs. That mode has no recovery or persistence guarantee and
should use a fresh ramdisk device. The switches live in the `Makefile`, which
is authoritative, and [docs/guards.md](guards.md) has the table of what each
one enables.

## Targets

```bash
make clean && make -j$(nproc)   # archive, integration-test.out, benchmark.out
make config                       # regenerate src/ftl_config.rs from ftl.yaml
make check-config                 # drift gate plus the generator's tests
make clean && make test USE_LOG_SILENT=1  # Rust tests
make integration-test                     # end-to-end, takes minutes
make zone-smoke                           # zoned backend vs the null_blk emulator
make clean && make benchmark.out          # USE_LEGACY_RANDOM=1 on random errors
make consumer-check                       # C consumer vs a staging install
sudo make install                         # archive + headers under /usr/local
make documents | make flow | make check   # docs, call graph, static analysis
make cargo-clippy   # = cargo clippy --all-targets -- -D warnings
make cargo-fmt      # = cargo fmt --all -- --check
make cargo-doc      # = cargo doc --no-deps with -D warnings
make cargo-coverage # cargo llvm-cov --lcov (llvm-tools + cargo-llvm-cov)
make cargo-loom     # model check the completion handshake (--cfg loom)
make cargo-miri     # pointer paths under Miri with Tree Borrows (nightly)
cargo build --features nbd --bin nbd-ftl        # NBD block device front end
cargo test --features nbd --bin nbd-ftl         # its unit tests
```

`ftl.yaml` is the source of truth the generator reads. Its rules, and the
`make config` / `make check-config` contract over the generated file, are in
[tools/AGENTS.md](../tools/AGENTS.md).

## Testing

Rust tests are unit tests beside the code plus `tests/integration.rs` and
`tests/power_loss.rs`, run by `make test` (`cargo test --all-targets` with the
derived feature flags). `tests/integration.rs` drives the native `FlashHandle`
API over the ramdisk. The `integration-test` binary exercises the exported C
table through `flash->f_op` and is run by `make integration-test`. The page FTL
unit tests run over the ramdisk and the in-memory fault backend in
`src/device/test_flash.rs`, which checks every journal, write and GC boundary.
`tests/block_ftl.rs` drives the block module over the module dispatch path
against a reference model, and block unit tests in `src/ftl/block/` cover log
merges, trim, on-device journal recovery, checkpoint validation and injected
failures.
The feature-gated file backend adds `cargo test --features file` coverage for
its own persistence and for Page FTL journal and checkpoint recovery over the
file. `tests/power_loss.rs` keeps
flash contents in a formatted file across processes and kills real child
processes with `SIGKILL` at every mutating device operation, then reopens the
file in a verifier child and checks every acknowledged page.
`make consumer-check` is the C ABI gate: it installs into a staging prefix,
compiles a consumer against the installed headers with
`-Wall -Wextra -Werror`, links the archive and runs it over the ramdisk.

`make cargo-loom` puts Loom in place of the thread scheduler and explores the
interleavings of `completion::finish` and `completion::wait`, where a lost
wakeup would hang rather than fail. `make cargo-miri` runs the page and block
FTL paths (read, write, GC, merge, map, core, interface and journal) and the
CRC32 and bit helpers under Miri with Tree Borrows, which is what checks that
a buffer tag never outlives the borrow it came from. The `device::` tests are
not in the loop. The `nbd` CI job runs the `nbd-ftl` unit tests and attaches
`/dev/nbd0` to format and mount ext4 on the FTL-backed device.
