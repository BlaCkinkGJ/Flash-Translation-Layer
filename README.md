# Flash Translation Layer

![build-and-test](https://github.com/BlaCkinkGJ/Flash-Translation-Layer/actions/workflows/build.yml/badge.svg)
[![Codacy Badge](https://app.codacy.com/project/badge/Grade/9b16f37d8a314e14a049312b5cfad674)](https://www.codacy.com/gh/BlaCkinkGJ/Flash-Translation-Layer/dashboard?utm_source=github.com&utm_medium=referral&utm_content=BlaCkinkGJ/Flash-Translation-Layer&utm_campaign=Badge_Grade)

A NAND flash translation layer for Linux userspace, written in Rust, with a
page-mapping module and a block-mapping module. C and C++ programs link one
static library, `libftl_rust.a`, through the headers in `include/`. The device
backend is pluggable: a ramdisk by default, with zoned, bluedbm and raspberry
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
| `src/` | Rust crate: device layer, four backends, page and block FTLs |
| `include/` | C ABI headers |
| `ftl.yaml` | GC tuning and per-backend geometry |
| `tools/` | generator from `ftl.yaml` and its tests |
| `tests/`, `example/` | cargo integration test and `rw_example` |
| `benchmark.rs`, `integration-test.rs` | cargo bins at the crate root |
| `nbd-ftl.rs` | NBD block device front end behind the `nbd` feature |
| `Makefile` | authoritative targets and `USE_*` switches |
| `docs/` | architecture, C ABI, guards, build matrix, permissions |

## Installation

Requirements: Linux (Ubuntu >= 16.04) with `git`, `make`, `gcc` and a Rust
toolchain from [rustup](https://rustup.rs/). `python3` is needed by `make
config`, `make check-config` and `make check`.

Clone the repository and build:

```bash
git clone https://github.com/BlaCkinkGJ/Flash-Translation-Layer.git
cd Flash-Translation-Layer
make
```

`make` produces `target/release/libftl_rust.a`, `integration-test.out` and
`benchmark.out`.
Pass switches on the command line, for example `make USE_ZONE_DEVICE=1`.
The `Makefile` is the authoritative list, and [docs/guards.md](docs/guards.md)
says what each switch enables:

| Switch | Effect |
| --- | --- |
| `USE_ZONE_DEVICE=1` | zoned backend, needs `libzbd` |
| `USE_BLUEDBM_DEVICE=1` | bluedbm backend, needs `libmemio` |
| `USE_RASPBERRY_DEVICE=1` | raspberry backend, needs `libnand` and `wiringPi` |
| `USE_LOG_SILENT=1` | silences info, warning and error logs |
| `USE_LEGACY_RANDOM=1` | uses the legacy random generator |
| `USE_DEBUG=1` | builds the debug cargo profile |

`ftl.yaml` is the source of truth for GC tuning and backend geometry.
`make config` regenerates `src/ftl_config.rs` and `include/ftl-config.h`, and
`make check-config` fails on drift between the YAML and the committed files.
Do not edit the generated files by hand.

To use the library from C, install the archive and headers under `/usr/local`:

```bash
sudo make install
gcc -I/usr/local/include/ftl -DFTL_BACKEND_RAMDISK consumer.c \
    -L/usr/local/lib -lftl_rust -lm -lpthread
```

Pass the `FTL_BACKEND_*` macro (`RAMDISK`, `ZONE`, `BLUEDBM` or `RASPBERRY`)
that matches the archive. Leaving it out selects the bluedbm geometry, which
does not match the default build. Add the backend library to the link line too:
`-lzbd` for zone, `-lmemio` for bluedbm, or `-lnand -lwiringPi` for raspberry.
`make consumer-check` compiles and runs a consumer against a staging install.

`make install` depends on the archive, so it runs cargo. Run it as root only
where root's `PATH` and rustup environment reach the toolchain, or stage the
files with `make install DESTDIR=<dir>`.

## Usage

A caller passes a byte offset and a length. The module selected by
`ffi_module_init` owns the translation:

- `PAGE_FTL_MODULE` (`0`) maps every logical page through a page-level L2P
  table and runs garbage collection in a background thread.
- `BLOCK_FTL_MODULE` (`1`) maps each logical block to a segment, sends updates
  to per-LBN append-only log blocks, and merges log blocks synchronously into
  fresh data segments. It has no background thread.

Both modules expose the same `open` / `read` / `write` / `ioctl` / `close`
flash hooks and drive the backend one NAND page operation at a time. A clean
`close` writes each module's own checkpoint file (`<name>.ckpt` or
`<name>.bftl.ckpt`). Power-loss recovery and journaling are tracked in issue
#177.

Run the Rust example over the ramdisk:

```bash
pushd example
make
./rw_example
popd
```

Run the benchmark, which takes the module, device, workload, jobs, block size
and block count:

```bash
./benchmark.out -m pgftl -d ramdisk -t write -j 4 -b 1048576 -n 100
./benchmark.out -m bftl -d ramdisk -t randwrite -j 4 -b 8192 -n 1000
```

### NBD block device

Linux systems with the `nbd` driver can expose the page FTL as `/dev/nbdN`,
so standard filesystems and FIO can use it. Attaching needs root or access to
the NBD device node. Build and attach it over the default ramdisk backend:

```bash
cargo build --features nbd --bin nbd-ftl
sudo ./target/debug/nbd-ftl /dev/nbd0
```

The block device exposes four fifths of the FTL page store, with the rest kept
for garbage collection and overwrite allocation, and uses 4096-byte logical
blocks. Format and mount a kernel filesystem on it, or point FIO at
`/dev/nbd0`:

```bash
sudo mkfs.ext4 /dev/nbd0
sudo mount /dev/nbd0 /mnt
```

Send SIGINT or SIGTERM to `nbd-ftl` to disconnect the block device. `-d <device>`
selects the FTL backend (`ramdisk`, `bluedbm`, `zone` or `raspberry`).
`-n <name>` passes the FTL open name, which is also the `<name>.ckpt` checkpoint
base. A zone backend needs its device node as that name, for example
`-n /dev/nullb0`. The checkpoint stores the L2P mapping and segment counters,
not page data. Recovery across runs needs a persistent backend such as zone,
because ramdisk data is lost when the process exits.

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
The NBD binary has unit tests behind the `nbd` feature, and its CI job attaches
a Linux block device and mounts ext4 on it.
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

`make docker-make-<target>` runs any make target in that container. The `USE_*`
switches are not forwarded, so enter the container with `make docker-console`
and pass them there, for example `make test USE_ZONE_DEVICE=1`.

## Documentation

- [Architecture](docs/architecture.md): layers, data paths, GC and locking.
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

Pull requests are welcome. For major changes, open an issue first. Run
`make test`, `make cargo-clippy` and `make cargo-fmt` before sending a change,
and follow [AGENTS.md](AGENTS.md) and
[docs/permissions.md](docs/permissions.md) for the repository rules.

## License

MIT. See [LICENSE](LICENSE).
