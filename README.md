# Excra

**Cargo-resolved Rust documentation for coding agents.**

Excra takes a Rust `use` declaration, resolves its direct dependency in your
Cargo project, generates ordinary rustdoc HTML with stable Cargo, and converts
the requested API pages to Markdown with
[html-to-markdown-rs](https://crates.io/crates/html-to-markdown-rs) (pass
`--all-markdown` to convert every HTML API page of the requested crate).

```bash
excra 'use syn::{parse_file, File};' --root /path/to/project
```

Each report includes the resolved crate version, selected package, dependency
context, root feature selection, resolved `dependency features:` (and
`provider features:` for external re-exports), HTML and Markdown paths, and
only the requested items' converted pages. Signatures, documentation, fields,
variants, methods, and implementations come directly from rustdoc's HTML. On
item or member misses, Excra reports active features and bounded declared
inactive feature candidates.

## Install

Rust 1.89 or newer is required. Use your ordinary stable Rust installation:

```bash
cargo install excra --locked
```

The queried project must have a current `Cargo.lock`. Excra resolves it with
`cargo metadata --locked`; it never creates or updates the project's lockfile.
Refresh a missing or stale lockfile with `cargo check` or `cargo build`, then retry.

## Query a project

Pass a complete external `use` declaration as one shell argument. The current
directory is the default root.

```bash
excra 'use syn::parse_file;'
excra 'use tokio::sync::{Mutex, RwLock, Semaphore};' --root /path/to/project
excra 'use tokio::sync::Mutex;' --section declaration,implementations
excra 'use bytes::BytesMut;' --exclude deref-methods,blanket-implementations
excra 'use clap::Arg;' --section declaration,implementations --signatures-only
excra 'use tokio::sync::Mutex;' --no-blanket
excra 'itertools::Itertools' --member intersperse --signatures-only
excra 'jiff::Timestamp' --member from_second --member as_second
excra 'use dependency::Extra;' --features extra
excra 'use dependency::Extra;' --all-features
excra 'use dependency::DefaultApi;' --no-default-features
excra 'use dependency::Item;' --package workspace-member
excra 'use dependency::Item;' --target x86_64-unknown-linux-gnu
```

`--features` accepts comma- or space-separated names and may be repeated.
Virtual workspace roots require `--package`. Dependency renames use the name
imported by the consumer.

Normal direct dependencies are queried by default. Additional contexts are
opt-in:

```bash
excra 'use dev_dependency::Item;' --include-dev
excra 'use build_dependency::Item;' --include-build
```

Requested crates use features from Cargo's selected package, dependency context,
and effective target. Dev features join normal documentation with `--include-dev`;
build features stay separate under resolvers 2 and 3. Build documentation uses
the compiler host. Build-only dependencies outside the workspace are supported.

When a package contains both a proc-macro library and a binary, use
`--consumer lib` for the library's host dependencies or `--consumer bin` for
the binary's target dependencies.

## How it works

The normal pipeline is:

```text
cargo metadata --locked
cargo tree --offline --locked --package <consumer>
cargo doc --offline --locked --no-deps --lib --package <requested-crate>
requested HTML API pages (or all crate pages with --all-markdown) → html-to-markdown-rs → .md files
requested item pages → stdout
```

Excra creates a small isolated Cargo manifest preserving the resolved crate's
source identity, workspace resolver, applicable features throughout its dependency
closure, and a copy of the project's lockfile. It verifies the isolated package,
host/target, and feature contexts before documentation, including locked Git revisions.
Only that crate is documented. Its required dependencies may be compiled;
the consuming application and unrelated dependencies are not built or documented.
Workspace compiler wrappers retain their original package membership and compose
inside a general compiler wrapper, as in the queried workspace.
Every subprocess uses `cargo` from `PATH`, including metadata; the `CARGO`
environment variable does not select the executable. Cargo runs from the queried
project's directory, using its installed toolchain and Cargo configuration.
With no `--target`, Cargo handles its configured target.
The isolated manifest mirrors the workspace root's `[profile.dev]` settings
(filtering `[profile.dev.package]` overrides to crates in the documented closure)
so compiled dependency artifacts match `cargo check` and `cargo build`; root
manifest patch overrides are not copied.

Compiled dependency artifacts share Cargo's project build directory
(`CARGO_BUILD_BUILD_DIR`, defaulting to Cargo's target directory on Cargo 1.91+),
so dependencies already compiled by `cargo check` or `cargo build` are reused
directly without duplicating a separate build cache or invalidating subsequent
builds (on Cargo `< 1.91`, which predates `CARGO_BUILD_BUILD_DIR`, or when
workspace compiler wrappers or `@response` files are active, intermediates stay
isolated under `target/excra`). Rendered HTML and Markdown
stay isolated under `target/excra/docs-*`, platform probes under
`target/excra/platform`, and validated workspace resolution caches under
`target/excra/session-*`, relative to Cargo's target directory.
Matching crate, feature, target, closure lockfile, Cargo configuration, compiler,
profile, and rustdoc flag selections reuse resolution metadata, shared build
artifacts, immutable external docs, and unchanged Markdown. Other selections use
separate doc directories. Each crate's cache stays locked until its requested
reports have been copied into memory. Cargo progress is displayed on stderr.
Remove `target/excra` when you no longer need the generated docs and session
caches.

Markdown files sit beside their HTML pages, keeping relative source and API
links usable. Navigation and interface controls are omitted from Markdown.

## Supported scope

Concrete paths, leading `::` extern-prelude paths, crate-root and top-level
`self` imports (`use serde_json;`, `use ropey::{self, Rope};`), nested brace
imports, renames, modules, enum variants, raw identifiers, disjoint-namespace
multi-item imports (such as a trait and derive macro sharing a name), public
re-exports within the requested crate, and named external facade re-exports
(`pub use ::other_crate as alias;` / `pub extern crate ...;`) are supported.
Enum variant queries return the containing enum page. Mixed concrete-and-glob
brace imports resolve their concrete items and report skipped glob arms on
stderr. Pass `--member MEMBERS` (comma- or space-separated, repeatable) on a single owner
to retrieve only exact inherent methods (including on type aliases via rustdoc
`type.impl` data) or a trait's own required/provided methods
with their enclosing trait or `impl` header, generics, bounds, deprecation,
source links, and distinct rustdoc type identities (`## Referenced Types (rustdoc identities)`)
from the selected signatures (respects `--signatures-only`, shows each matching
inherent `impl` separately, and exits nonzero naming searched sections, active
features, and bounded declared inactive feature candidates on misses). Pass
`--section SECTIONS` or `--exclude SECTIONS` (comma- or space-separated,
repeatable) to filter stdout along official rustdoc page boundaries while
keeping full Markdown cached on disk (`--no-blanket` is shorthand for
`--exclude blanket-implementations`). Pass `--signatures-only` to omit
docblocks and module item summaries, keeping declarations, signatures, and
item links. Filtered reports include `sections:` and `omitted sections:`
metadata lines showing which sections exist on the page. Run `excra --help`
for the full list of official rustdoc section names and composite groups
(`required`, `provided`, `items`). Same-namespace ambiguous item names are
reported as errors.

Pure glob imports, local paths (`crate`, `self`, `super`), standard-library
crates (`std`, `core`, `alloc`), and dependencies not exposed through a direct
dependency are outside the query scope. Hidden items without a public rustdoc
page cannot be reported. Unresolvable external re-exports (such as `std`
modules without a local page) remain unavailable. Cargo failures are reported
as errors.

Output follows ordinary rustdoc semantics, including `cfg(doc)`. Excra does
not reconstruct or validate a separate compiler-expanded API. The requested
crate must successfully document with `cargo doc`. Invalid documentation
HTML is rejected before API lookup, even if the crate suppresses that lint.
`--document-private-items` is incompatible with public API lookup.

Following a non-inlined glob re-export requires source evidence that its
bindings are not shadowed. Unknown attributes, macro expansions, conditional
selection, or missing source can make that lookup unavailable.

For agent instructions, see [excra-skill.md](excra-skill.md).

## License

Licensed under either Apache License 2.0 or MIT, at your option.
