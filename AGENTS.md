# AGENTS.md

Machine-readable guide for AI coding assistants. For human-facing docs see
[README.md](README.md). Per-directory notes may exist in nested `AGENTS.md`
files (nearest file wins).

## Project Snapshot

- **Domain**: NAND Flash Translation Layer (page-mapping FTL), Linux userspace.
- **Language**: Rust only. Every implementation is Rust, including the four
  device backends (ramdisk by default, zoned, bluedbm and raspberry behind
  cargo features), the example, the end to end program and the benchmark. The C
  surface is the headers in `include/`, which declare the C ABI `libftl_rust.a`
  exports. macOS builds with cargo, and Docker covers the Linux-only parts.

## Repository Layout

```text
include/           Public C headers (installed to $(PREFIX)/include/ftl)
src/               Rust sources (cargo staticlib → libftl_rust.a), src/ftl/
tests/             Rust integration test (integration.rs)
tools/             gen_config.py and its tests
docs/              Architecture, the C ABI and the guards
ftl.yaml           Source of truth for the GC tuning and device geometry
example/           Rust example program (rw_example), a cargo example
benchmark.rs        Performance benchmark → benchmark.out
integration-test.rs End-to-end test → integration-test.out
```

## Setup And Build

Linux (Ubuntu >= 16.04) needs `git make gcc` and the Rust toolchain (`cargo`),
where `gcc` is only used by `make consumer-check`, the one C compile left.
CI installs the release `docker/Dockerfile` pins, so the compiler and its lints
are fixed rather than following the runner image.
Backends and tooling are optional: `USE_ZONE_DEVICE=1` needs
[libzbd](https://github.com/westerndigitalcorporation/libzbd),
`USE_BLUEDBM_DEVICE=1` needs
[libmemio](https://github.com/pnuoslab/Flash-Board-Tester) at `afb9e5a` or
later, where `memio_trim` takes the erase callback's context,
`USE_RASPBERRY_DEVICE=1` needs `libnand` and `wiringPi`. The backends bind
those libraries by hand, so a consumer of that build links them too.
`make check` needs `cppcheck`, `flawfinder` and `lizard==1.17.0`,
`make flow` needs `cflow`, and `make documents` needs `doxygen`.
`make config` and `make check-config` run `python3`, and `make check` reaches
it through `lizard`, so install Python before either. The ramdisk backend
builds and tests with cargo on the macOS, while Docker
(`make docker-builder`, `make docker-make-test`) covers the Linux-only parts.

```bash
make clean && make -j$(nproc)   # archive, integration-test.out, benchmark.out
make config                       # regenerate the two files from ftl.yaml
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
```

Each `USE_*_DEVICE` switch enables the cargo feature of the same name (`zone`,
`bluedbm`, `raspberry`), which selects that backend into the Rust device table,
and names the library it needs in `DEVICE_LIBS`. `USE_DEBUG=1` builds the debug
cargo profile. `USE_LOG_SILENT=1` silences the info logs (`silent`) and
`USE_LEGACY_RANDOM=1` takes the legacy generator (`legacy-random`). The switches
live in the `Makefile`, which is authoritative.

`ftl.yaml` is the source of truth the generator reads. Its rules, and the
`make config` / `make check-config` contract over the two committed files it
generates, are in `tools/AGENTS.md`.

## Code Style

C headers follow [include/AGENTS.md](include/AGENTS.md), everything under `src/`
follows [src/AGENTS.md](src/AGENTS.md), and `ftl.yaml` follows
[tools/AGENTS.md](tools/AGENTS.md). All three are normative, and the nearest
file wins over this one where the two speak.

## Testing

Rust tests are unit tests beside the code plus `tests/integration.rs`, run by
`make test` (`cargo test --all-targets` with the derived feature flags). They
cover success and error paths, and mock nothing device specific: use the
ramdisk backend. `make consumer-check` is the C ABI gate: it installs into a
staging prefix, compiles a consumer against the installed headers with
`-Wall -Wextra -Werror`, links the archive and runs it over the ramdisk.

`make cargo-loom` puts Loom in place of the thread scheduler and explores the
interleavings of `completion::finish` and `completion::wait`, where a lost
wakeup would hang rather than fail. `make cargo-miri` runs the page FTL paths
(read, write, GC, map, core and interface) and the container, module and bit
helpers under Miri with Tree Borrows, which is what checks that a buffer tag
never outlives the borrow it came from. The `device::` tests are not in the
loop.

## Project Conventions

The recipes for a new device backend, a new FTL policy and mixing Rust live in
[src/AGENTS.md](src/AGENTS.md), beside the code they change.

## Permissions

Allowed without prompting: reading any file, compiling one Rust source with the
project flags, `cargo build` / `check` / `test`, editing sources, headers,
manifests and tests, `make check` / `flow` over the headers, `make
consumer-check`, and `clang-format -i` on touched files.

Ask before: `make install` (writes to `/usr/local`), a full `make clean && make
test` / `integration-test` / `benchmark.out` (slow), `git commit`, `git push`,
branch, force-push or history rewrites, modifying `Makefile`, `Cargo.toml`,
`.clang-format`, `Doxyfile` or the CI workflow, adding or removing dependencies,
deleting files or directories, and anything that touches the real hardware
backends (zoned / bluedbm / raspberry).

Never: commit secrets or user-specific paths, commit build artifacts (`*.o`,
`*.out`, `*.a`, `target/`, `doxygen/`), bypass `-Werror` (clippy
`-D warnings` or the consumer check's flags), or hand-edit generated files. One
focused, formatted change per pull request.

This is a local userspace library with no credentials and no network IO. Never
commit device paths from the maintainer's environment: backend configuration is
a build-time concern (`USE_*_DEVICE` flags), not data. `make check` (cppcheck,
flawfinder, lizard) is the first line of review.

## Maintenance

- These files are living documentation. Update the one that owns the rule in
  the same PR that changes a build flag, target, test, or convention.
- Keep this file under ~200 lines. A rule that belongs to one directory goes
  in that directory's `AGENTS.md` (`src/`, `include/`, `tools/` today) rather
  than here. Test the files: ask an AI assistant to do a common task using only
  them, and fix what it gets wrong.

## AI work instructions (orchestrator only)

**These govern the orchestrating agent alone.** A sub agent follows the single
task brief it is handed, plus the rest of this file and the `AGENTS.md` beside
the code it touches. The orchestrator may
commit, push, create branches and worktrees and merge pull requests once the
gates below are met, without asking, as the one exception to `Ask before`.

**Work order.** Land the open pull requests first, then take the rest in
dependency order, running issues that touch disjoint files in parallel, one
worktree and one sub agent each, so that no two agents edit the same file. Tell
every agent still working to rebase onto the new `main` when a pull request
merges, and file an issue the moment the work uncovers one.

**Per issue.** The issue body is the binding spec, not a summary of it, so read
it and read the code it names. For a port, implement against the original and
compare the two behaviours before calling it done, down to return values, error
codes, ownership and free ordering, allocation failure paths, null and out of
range inputs, struct layout and counter updates. CI must pass. Line coverage of
the lines the pull request adds or changes must reach 90 per cent, measured by
intersecting `git diff <base>...HEAD` with the per line hits from
`cargo llvm-cov --all-targets --lcov`. Open the pull request with `Closes #N`
and a title naming the task, then review it with at least three agents, one
axis each: standards (`/skill:code-review` against this file and the
per-directory `AGENTS.md` files), spec (the issue
body against the diff) and correctness and lean (`/skill:ponytail-review`).
Fix what they find, repeat until a round finds nothing meaningful, rejecting a
finding that contradicts a documented convention by quoting it. Squash-merge
the pull request with `gh pr merge --squash` once the checks are green, the
findings are settled and the coverage gate holds, so `main` keeps one commit
per pull request and never carries a merge commit.

**Standing rules.**

- The cutover is done: every implementation is Rust, and the C surface is the
  exported ABI headers in `include/`, whose rules are `include/AGENTS.md`. New C
  ABI symbols carry the `ffi_` prefix, dead C sources and the declarations of
  deleted symbols are deleted with them.
- No semicolons and no em dashes in prose, comments, or commit messages.
- Run the `humanizer` skill over the text you write before posting or
  committing it: commit messages, issue bodies, pull request descriptions,
  pull request and issue comments, the parts of `docs/**`, `README.md` and the
  `AGENTS.md` files you change, and the prose blocks of code comments. It names
  the patterns that make text read as generated.
- Do not hard wrap a pull request description or a comment. The only 80 column
  rule here is `clang-format`'s, for `include/*.h`, and GitHub soft wraps
  anyway, so a hard wrap only turns a one sentence edit into a diff of the
  whole block.
- Keep a pull request description under 1000 characters. If it needs more, write
  it up in `docs/`, add it to the README list, and link the file.
- Never force-push `main`, and never merge a pull request whose checks are red.
- Squash-merge every pull request. Use `gh pr merge --squash` so the branch
  commits fold into one commit on `main`, and never create a merge commit.
