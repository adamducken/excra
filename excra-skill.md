# excra Skill

Use `excra` for Markdown documentation from the crate versions resolved by the
local Cargo project. Prefer these local docs over docs for another release.

## Query

Pass a complete external `use` declaration as one shell argument:

```bash
excra 'use crate_name::module::Item;'
excra 'use syn::{parse_file, File};' --root /path/to/project
```

Use dependency renames as imported by the consumer. Leading `::` extern-prelude
paths, crate-root and top-level `self` imports (`use serde_json;`,
`use ropey::{self, Rope};`), nested braces, renames, module imports, raw
identifiers, disjoint-namespace items (such as a trait and derive macro with the
same name), public re-exports inside the requested crate, and named external
facade re-exports are supported. Variant queries return the containing enum's
page. Mixed concrete-and-glob brace imports resolve their concrete items and
note skipped glob arms on stderr.

## Filter sections or select exact methods to save tokens

When you know the type or trait and exact method name(s), select just those
methods with their enclosing trait/impl header, generics, bounds, deprecation,
and source links (full Markdown still stays cached on disk):

```bash
excra 'itertools::Itertools' --member intersperse --signatures-only
excra 'jiff::Timestamp' --member from_second --member as_second
excra 'pretty_assertions::StrComparison' --include-dev --member new
```

- `--member MEMBERS`: select exact inherent methods (including on type aliases via rustdoc `type.impl` data) or a trait's own required/provided methods on one owner (comma/space-separated, repeatable). Respects `--signatures-only`, shows each matching inherent `impl` separately, appends distinct rustdoc type identities (`## Referenced Types (rustdoc identities)`) from the selected signatures when present (note: rustdoc identities can point into private/internal modules and are not guaranteed import paths), ignores trait/foreign/blanket/deref impls, and exits nonzero naming the searched sections, active dependency/provider features, and bounded declared inactive feature candidates if any requested member is missing. Cannot be combined with `--section`, `--exclude`, or `--no-blanket`.

Filter stdout along official `rustdoc` HTML section boundaries while keeping full
Markdown cached on disk:

```bash
excra 'use tokio::sync::Mutex;' --section declaration,implementations
excra 'use clap::Arg;' --section declaration,implementations --signatures-only
excra 'use rayon::iter::ParallelIterator;' --section declaration,required
excra 'use bytes::BytesMut;' --exclude deref-methods,blanket-implementations
excra 'use serde_json;' --section items
excra 'use tokio::sync::Mutex;' --no-blanket
```

- `--section SECTIONS`: include only the listed official rustdoc sections (always keeps the 1-line item heading). Comma/space-separated, repeatable.
- `--exclude SECTIONS`: omit the listed sections from stdout (composable with `--section`). Comma/space-separated, repeatable.
- `--signatures-only`: omit docblocks (prose descriptions and examples) and module item summaries, keeping item declarations, field/variant/method/impl signatures, and module item links.
- `--no-blanket`: shorthand for `--exclude blanket-implementations`.

Official rustdoc section names (and composite groups):
- **Core:** `declaration`, `doc`
- **Type structure:** `fields`, `variants`, `aliased-type`
- **Implementations:** `implementations`, `deref-methods`, `trait-implementations`, `auto-trait-implementations`, `blanket-implementations`
- **Traits:** `required` (`required-associated-consts`, `required-associated-types`, `required-methods`), `provided` (`provided-associated-consts`, `provided-associated-types`, `provided-methods`), `dyn-compatibility`, `foreign-impls`, `implementors`, `auto-implementors`
- **Modules / crates:** `items` (`reexports`, `modules`, `macros`, `structs`, `enums`, `unions`, `traits`, `trait-aliases`, `functions`, `types`, `constants`, `statics`, `derives`, `attributes`, `foreign-types`, `extern-crates`, `primitives`, `keywords`, `attribute-docs`)

Filtered reports include `sections:` and `omitted sections:` header lines so you can see at a glance what other sections exist on a page before fetching more.

## Match Cargo selection

```bash
excra 'use dependency::Item;' --package workspace-member
excra 'use dependency::Extra;' --features extra
excra 'use dependency::Extra;' --all-features
excra 'use dependency::Item;' --no-default-features
excra 'use dependency::Item;' --target x86_64-unknown-linux-gnu
excra 'use dev_dependency::Item;' --include-dev
excra 'use build_dependency::Item;' --include-build
```

`--features` accepts comma- or space-separated names and may be repeated.
Virtual workspace roots require `--package`. Dev/build dependencies are
excluded by default. Requested dev/build packages use Cargo-resolved features;
normal/dev documentation shares Cargo's docs, while build documentation uses
a separate host-target invocation. Build-only packages outside the workspace
are supported.

## Read the result

The report contains the resolved version, selected package, dependency context,
root feature selection, resolved `dependency features:` (and `provider features:`
when resolved via an external re-export), `source:` HTML path, `markdown:` path,
and converted Markdown. Read signatures, docs, fields, variants, methods, and
implementations from that page. Markdown preserves relative links to generated
HTML and source pages. On item or member misses, excra prints active features
and a bounded list of declared inactive features as candidates (never claiming a
specific `cfg` gate without evidence or silently enabling features).

Excra generates complete rustdoc HTML for each requested crate and converts the
requested API pages to Markdown on demand (pass `--all-markdown` to convert
every HTML page of the crate), then prints only the requested item pages. It
uses an isolated Cargo manifest with the resolved local source, selected
features, mirrored workspace `[profile.dev]` settings, and a copy of the
project's lockfile, running `cargo doc --offline --no-deps --lib`. Required
crate dependencies share Cargo's project build directory (`target/` or the
configured `build-dir` on Cargo 1.91+; Cargo `< 1.91` prints a one-time note and
keeps intermediates isolated under `target/excra`) so artifacts from
`cargo check` / `cargo build` are reused directly; the consuming app and
unrelated dependencies are not built or documented.

Stable Rust 1.89 or newer suffices. Every subprocess uses `cargo` from `PATH`,
including metadata; `CARGO` does not select the executable. Cargo uses the queried
project's toolchain and configuration; root manifest patch overrides are not
copied. Rendered HTML and Markdown remain isolated under Cargo's
`target/excra/docs-*`. Matching selections reuse shared build artifacts and
unchanged Markdown. Cargo progress appears on stderr.

## Scope and failures

- Query direct external dependencies. Pure glob imports, local paths, and
  `std`/`core`/`alloc` are unsupported.
- Public pages follow rustdoc semantics, including `cfg(doc)`—rustdoc may
  include items gated by `cfg(doc)` that ordinary builds exclude; output is not
  checked against a separate compiler expansion.
- Hidden items without public HTML pages are unavailable. Enum variants share
  their parent enum's Markdown.
- Named external re-exports of Cargo-resolved dependencies are followed lazily
  across crates; unresolvable external re-exports (e.g. `std`) are unavailable.
- Same-namespace ambiguous names are errors; disjoint namespaces (e.g. trait +
  derive macro) return all matched pages.
- Non-inlined glob re-exports are unavailable when source inspection cannot
  rule out shadowing, including unknown attributes, expansions, conditional
  selection, or missing source.
- The requested crate must successfully document. Inspect
  reported Cargo/rustdoc diagnostics when generation fails.
- A missing/stale `Cargo.lock` must be refreshed explicitly with `cargo check`
  or `cargo build`. Excra leaves the project's lockfile unchanged.
