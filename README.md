# Flash Translation Layer

![build-and-test](https://github.com/BlaCkinkGJ/Flash-Translation-Layer/actions/workflows/build.yml/badge.svg)
[![Codacy Badge](https://app.codacy.com/project/badge/Grade/9b16f37d8a314e14a049312b5cfad674)](https://www.codacy.com/gh/BlaCkinkGJ/Flash-Translation-Layer/dashboard?utm_source=github.com&utm_medium=referral&utm_content=BlaCkinkGJ/Flash-Translation-Layer&utm_campaign=Badge_Grade)

A NAND flash translation layer for Linux userspace, written in Rust, with
page-mapping and block-mapping modules. C and C++ programs link one static
library, `libftl_rust.a`, through the headers in `include/`. The device backend
is pluggable: a ramdisk by default, with file, zoned, bluedbm and raspberry
backends behind cargo features.

## Structure

```mermaid
flowchart TB
    consumer["C / C++ consumer or Rust binary"]
    storage[("NAND / device")]
    subgraph crate["crate (src/)"]
        module["module: entry point"]
        flash["flash: vtable handle"]
        ftl["ftl/page: page core, interface, read, write, gc, map"]
        block["ftl/block: block map, log blocks, merge, checkpoint"]
        device["device: geometry and backend table"]
        ramdisk["ramdisk (in-memory, default)"]
        file["file (persistent, feature)"]
        zone["zone (feature)"]
        bluedbm["bluedbm (feature)"]
        raspberry["raspberry (feature)"]
        shared["bits, log"]
        crc["crc32, completion"]

        module --> flash
        module --> ftl
        module --> block
        ftl -->|"installs PAGE_FOPS"| flash
        block -->|"installs BLOCK_FOPS"| flash
        ftl --> device
        block --> device
        ftl --> shared
        block --> shared
        ftl --> crc
        block --> crc
        device --> ramdisk
        device --> file
        device --> zone
        device --> bluedbm
        device --> raspberry
        device --> shared
    end

    consumer -->|"ffi_* calls"| module
    zone --> storage
    bluedbm --> storage
    raspberry --> storage
```

| Path | Contents |
| --- | --- |
| `src/` | Rust crate: device layer, five backends, page and block FTLs |
| `include/` | C ABI headers |
| `ftl.yaml` | GC tuning and per-backend geometry |
| `tools/` | generator from `ftl.yaml` and its tests |
| `tests/`, `example/` | cargo integration test and `rw_example` |
| `benchmark.rs`, `integration-test.rs` | cargo bins at the crate root |
| `nbd-ftl.rs` | NBD block device front end behind the `nbd` feature |
| `Makefile` | authoritative targets and `USE_*` switches |
| `docs/` | architecture, journal, C ABI, guards, build matrix, permissions |

## Installation

Requirements: Linux (Ubuntu >= 16.04) with `git`, `make`, `gcc`, a Rust
toolchain from [rustup](https://rustup.rs/), and `python3` for the config and
check targets.

```bash
git clone https://github.com/BlaCkinkGJ/Flash-Translation-Layer.git
cd Flash-Translation-Layer
make
```

`make` produces `target/release/libftl_rust.a`, `integration-test.out` and
`benchmark.out`. Pass switches such as `USE_ZONE_DEVICE=1` on the command
line. The [Makefile](Makefile) lists them, [docs/guards.md](docs/guards.md)
says what each enables, and
[docs/build-and-test.md](docs/build-and-test.md) lists each backend's library
requirement.

`ftl.yaml` is the source of truth for GC tuning and backend geometry.
`make config` regenerates `src/ftl_config.rs` and `include/ftl-config.h`, and
`make check-config` fails on drift. Do not edit the generated files by hand.

To use the library from C:

```bash
sudo make install
gcc -I/usr/local/include/ftl -DFTL_BACKEND_RAMDISK consumer.c \
    -L/usr/local/lib -lftl_rust -lm -lpthread
```

Pass the `FTL_BACKEND_*` macro matching the archive and put the matching
backend library on the link line. `make consumer-check` compiles and runs a
consumer against a staging install. `make install` depends on the archive, so
`DESTDIR=<dir>` stages the files without root.

## Usage

A caller passes a byte offset and a length. `PAGE_FTL_MODULE` maps pages
through an L2P table and collects garbage in a background thread.
`BLOCK_FTL_MODULE` maps logical blocks to segments and merges per-LBN log
blocks synchronously. Both drive the backend one NAND operation at a time.

Run the Rust example over the ramdisk:

```bash
pushd example
make
./rw_example
popd
```

Run the benchmark over the module, device, workload, jobs, block size and
block count:

```bash
./benchmark.out -m pgftl -d ramdisk -t write -j 4 -b 1048576 -n 100
./benchmark.out -m bftl -d ramdisk -t randwrite -j 4 -b 8192 -n 1000
```

For volatile performance measurements, build with `--features no-journal` or
`make USE_NO_JOURNAL=1` to disable the journal and checkpoints. That mode has
no recovery or persistence guarantee and should use a fresh ramdisk device.

### NBD block device

Linux systems with the `nbd` driver can expose the page FTL as `/dev/nbdN`.
Attaching needs root or access to the device node. Build and attach it over
the default ramdisk backend:

```bash
cargo build --features nbd --bin nbd-ftl
sudo ./target/debug/nbd-ftl /dev/nbd0
```

`-d` selects the FTL backend, and `file` needs `--features 'nbd file'`. `-n`
sets the FTL open name, for example `-n /dev/nullb0` for zone or the backing
file path for `file`. The block device uses 4096-byte logical blocks and
exposes four fifths of the device. The rest leaves room for the reserved
journal and checkpoint segments, garbage collection and overwrite allocation.
Recovery uses the on-device journal and checkpoints,
so persistence across runs needs `file` or `zone`. Send SIGINT or SIGTERM to
disconnect.

Format and mount a kernel filesystem on it, or point FIO at `/dev/nbd0`:

```bash
sudo mkfs.ext4 /dev/nbd0
sudo mount /dev/nbd0 /mnt
```

See [docs/architecture.md](docs/architecture.md) for the page and block FTL
paths and [docs/c-abi.md](docs/c-abi.md) for the C surface and ownership.

## Testing

```bash
make test USE_LOG_SILENT=1
make cargo-clippy
make cargo-fmt
make check
make consumer-check
make cargo-loom
make cargo-miri
cargo test --features nbd --bin nbd-ftl
```

`make test` runs `cargo test --all-targets` with the selected feature flags.
`make check` runs cppcheck, flawfinder and lizard over `include/`. The
[build and test guide](docs/build-and-test.md) lists every target and the
backend build matrix.

### macOS and Docker

The project targets Linux. `make test` and the benchmark run on macOS with
cargo, and Docker provides the reproducible Linux build:

```bash
make docker-builder
make docker-make-test
```

`make docker-make-<target>` runs any make target in that container. `USE_*`
switches are not forwarded, so pass them inside `make docker-console`.

## Documentation

- [Architecture](docs/architecture.md): layers, data paths, GC and locking.
- [Journal and checkpoints](docs/journal.md): device layout, records and
  recovery.
- [C ABI](docs/c-abi.md): the header surface and ownership across it.
- [Build and test](docs/build-and-test.md): targets, requirements and backend
  matrix.
- [Guards](docs/guards.md): what each guard, feature and CI job protects.
- [Permissions](docs/permissions.md): what needs approval.
- [Orchestrator](docs/orchestrator.md): the agent workflow for landing pull
  requests.
- [AGENTS.md](AGENTS.md): the guide for AI coding agents.

## Support

Open an issue on the
[issue tracker](https://github.com/BlaCkinkGJ/Flash-Translation-Layer/issues)
or email the maintainer at <ss5kijun@gmail.com>.

## Contributing

Pull requests are welcome. Open an issue first for major changes. Run
`make test`, `make cargo-clippy` and `make cargo-fmt` before sending a change,
and follow [AGENTS.md](AGENTS.md) and
[docs/permissions.md](docs/permissions.md).

## License

MIT. See [LICENSE](LICENSE).
