# AGENTS.md

Machine-readable guide for AI coding assistants. For human-facing docs see
[README.md](README.md). Per-directory notes may exist in nested `AGENTS.md`
files (nearest file wins).

## Project

A NAND flash translation layer for Linux userspace, written in Rust, with
page-mapping and block-mapping FTL modules. The five device backends (ramdisk
by default, file, zoned, bluedbm and raspberry) are Rust behind cargo features,
and the `nbd` feature builds `nbd-ftl.rs`, an NBD block device front end over
the page FTL. The C surface is the headers in `include/`, which declare the C
ABI `libftl_rust.a` exports. How the layers, the page journal and collector,
and the block merge path fit together is in
[docs/architecture.md](docs/architecture.md), and the boundary a C or C++
consumer sees is in [docs/c-abi.md](docs/c-abi.md).

## Where the rules live

- [docs/build-and-test.md](docs/build-and-test.md): prerequisites, the backend
  build matrix, every make target, and the testing details.
- [docs/permissions.md](docs/permissions.md): what you may do, what needs
  approval, and the `Never` list.
- [docs/orchestrator.md](docs/orchestrator.md): the orchestrating agent's
  workflow.
- [docs/guards.md](docs/guards.md): which guard, feature, `USE_*` switch and
  CI job protects what.
- [src/AGENTS.md](src/AGENTS.md), [include/AGENTS.md](include/AGENTS.md),
  [tools/AGENTS.md](tools/AGENTS.md): the rules for the code beside them.

## Build and check

The `Makefile` is authoritative for every target and `USE_*` switch. The
essential non-standard commands:

```bash
make test            # cargo test --all-targets with the derived feature flags
make check           # cppcheck, flawfinder and lizard over the headers
make consumer-check  # the C ABI gate, -Wall -Wextra -Werror
make cargo-clippy    # = cargo clippy --all-targets -- -D warnings
make cargo-fmt       # = cargo fmt --all -- --check
make config          # regenerate src/ftl_config.rs
make check-config    # drift gate over the generated file
```

`make cargo-loom` model-checks the completion handshake and `make cargo-miri`
checks the pointer paths under Miri. The full matrix, from the backend
libraries to Docker and install, is in
[docs/build-and-test.md](docs/build-and-test.md).

## Code quality

Follow the [Karpathy coding
guidelines](https://github.com/multica-ai/andrej-karpathy-skills/blob/main/CLAUDE.md)
on every change:

- State assumptions and tradeoffs before coding, and ask when the request has
  more than one reading.
- Change only what the request needs. Match the surrounding style, remove
  what your change orphans, and mention unrelated dead code instead of
  deleting it.
- Turn the task into a verifiable check and loop until it passes.

Keep the code simple. The minimum that solves the request beats speculative
flexibility, a single-caller abstraction, or handling for a state that
cannot occur. If a 200 line change fits in 50, rewrite it. Check SOLID on
every changed module: one responsibility, open to extension, substitutable
implementations, narrow interfaces, dependencies pointed at the seam. Add a
trait, generic, or factory only for a real second implementation. If a
senior engineer would call the change overcomplicated, simplify it.

## Code style and writing

C headers follow [include/AGENTS.md](include/AGENTS.md), everything under
`src/` follows [src/AGENTS.md](src/AGENTS.md), and `ftl.yaml` follows
[tools/AGENTS.md](tools/AGENTS.md). All three are normative, and the nearest
file wins over this one where the two speak. The recipes for a new device
backend, a new FTL policy and mixing Rust live in [src/AGENTS.md](src/AGENTS.md).

Rust follows a functional-first style:

- Prefer immutability. Avoid `let mut` and use shadowing or expression-based
  transforms instead.
- Iterate declaratively. Replace `for` and `while` loops with iterator chains
  (`iter()`, `into_iter()`, `map`, `filter`, `fold`, `try_fold`, `collect`).
- Compose with combinators. Use `Option` and `Result` methods (`and_then`,
  `or_else`, `map_err`, `unwrap_or_else`, `transpose`) in place of nested
  `match` or `if let` chains.
- Keep functions pure. Separate business logic from side effects such as I/O
  and state mutation, and keep functions deterministic.
- Write expressions. Return values from `if/else` and `match` instead of
  declaring mutable variables for conditional branches.

Name with the domain's own vocabulary. Use the concrete words of the FTL model
(`page`, `block`, `journal`, `checkpoint`, `segment`) and avoid generic fillers
such as `Slot`, `Item`, `Entry` or `Manager` when a specific word exists. A
generic term earns its place only where the code is genuinely generic.

No semicolons and no em dashes in prose, comments or commit messages. Run the
`humanizer` skill over the prose you write before committing it: commit
messages, issue bodies, pull request descriptions, pull request and issue
comments, the parts of `docs/**`, `README.md` and the `AGENTS.md` files you
change, and the prose blocks of code comments.

Write English plainly and keep only the essential point. Use short, direct
sentences and cut filler, repeated context, and detail the reader already has.

Issue bodies MUST follow the design-doc outline in
[Design Docs at Google](https://www.industrialempathy.com/posts/design-docs-at-google/):
context and scope, goals and non-goals, the design and its trade-offs, and
alternatives considered. Write them in plain words and keep only the core.

`README.md` MUST follow [Make a README](https://www.makeareadme.com/) and keep
only the core: what the project is, installation, usage, testing, support and
contributing, and license. Move detail into `docs/` and link it.

## Permissions

Never: commit secrets or user-specific paths, commit build artifacts (`*.o`,
`*.out`, `*.a`, `target/`, `doxygen/`), bypass `-Werror` (clippy `-D warnings`
or the consumer check's flags), hand-edit generated files, or commit device
paths from the maintainer's environment. One focused, formatted change per
pull request.

Ask before: `make install`, a full slow build or test, `git commit` or
`git push`, branch or history rewrites, editing the `Makefile`, `Cargo.toml`,
`.clang-format`, `Doxyfile` or the CI workflow, adding or removing
dependencies, deleting files, and anything touching the real hardware backends
(zoned, bluedbm, raspberry). The allowed list and the reasons behind each item
are in [docs/permissions.md](docs/permissions.md).
