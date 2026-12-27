# Architecture

`tree` is a directory visualizer: one navigable tree, viewed through swappable **lenses** (code,
size, churn, status). The design separates a **shared, metric-agnostic core** from **modular
per-tool pieces**, and computes expensive metrics **lazily** (on first use) and **caches** them.

## Data flow

```
walk (ignore, parallel)  ──►  build_skeleton  ──►  Tree (skeleton + bytes + files, + path index)
                                          │
   open a lens ──► request compute ──► collector (blocking thread) ──► per-file map
                                          │
                          aggregate (bottom-up) ──► cached Layer<T>
                                          │
                       value_of / sort ──► flatten ──► render (ratatui)
```

- The **walk** (`collect::walk`, via the `ignore` crate) is cheap (structure + file sizes, no
  contents). Its rule is "what git would show you": every tracked file (unioned in from the git
  index, so a tracked-but-gitignored one still gets a node) plus every untracked file git wouldn't
  ignore. Hidden-filtering is off — a dot-entry is an ordinary file — so `.git`/`.jj` are pruned
  explicitly. Non-code files appear too.
- The walk **stops at nested checkouts**. A directory below the root with a `.git` of its own is
  pruned, unless `collect::Nested` (`--worktrees`, `--submodules`) includes its kind. A `.git` file
  whose git directory has a `commondir` is a linked worktree; any other valid `.git` counts as a
  submodule, independent clones included. The root itself is exempt, and so is everything when the
  root is in no repository (`--no-git`). Tracked files are unioned in afterwards, so one tracked by
  the enclosing repository appears even below a nested checkout.
- The walk **traverses in parallel** (`ignore`'s `build_parallel`, one accumulator per thread
  merged once at the end). It is the app's only eager cost, and it runs on more than startup: every
  debounced batch of filesystem events that holds a change (anything but a read: a create, modify,
  remove, close after writing, or unclassified event; see `watch::is_change`) re-walks the whole
  tree. A batch of reads alone (opens and closes without a write) is dropped and re-walks nothing.
  `walk_with_sequential` is the same walk over the single-threaded iterator, kept as the oracle for the differential tests and as the benchmark
  baseline (`cargo bench`); both share the walk's `builder` and `record`, so they can differ in how
  an entry is reached and never in what is recorded for it.
- The walk's output **order is unspecified** — `build_skeleton` sorts both lists before building
  the arena, and `App::same_skeleton` compares a path-to-bytes map, so only the set matters.
- A **lens** is opened on demand. If its data isn't cached, the event loop spawns the lens's
  **collector** on a blocking thread; the result comes back over an `mpsc` channel, is **aggregated**
  bottom-up into a per-node `Layer`, and cached for the session.

## Crate layout

The crate is a library (`src/lib.rs`) plus a thin binary (`src/main.rs`, the `tree` executable,
which only wraps `run_cli` in `#[tokio::main]`). The split exists so `benches/` can link against
the walk; a binary-only crate has no target to link to. Only `collect` and `model` are `pub` —
everything else is a private module, and the library is an internal detail of the binary with no
API-stability promise.

## Shared core vs modular tools

**Shared core (metric-agnostic):**

- `model::node` — the arena `Tree` / `TreeNode` skeleton, the always-on `bytes`/`files`, the cached
  `Layer<T>` type, and the per-lens data structs (`CodeData`, `ChurnData`, `StatusData`).
- `model::build` — `build_skeleton` plus the generic bottom-up folds `aggregate` / `aggregate_code`.
- `model::view` — `sort_by_values` / `sort_by_name` and the visible/filtered flattening. A
  directory whose only child is a single sub-directory is **concatenated** with it into one row
  (`src/main/java`); the chain expands/collapses as a unit (see `segment_tail` / `segment_head`).
- `app` — state, the reducer, the lazy-compute request/cache wiring, and `Loaded::value` (the one
  place that maps a `SubKey` to the node field or layer it reads).
- `event` — the `tokio::select!` loop: input, walk completion, lens results, spinner ticks.
- `ui` — the render scaffold (header / tree table / preview / footer / help) driven by the active
  lens. The tree/preview split is state (`Loaded::split_share`, in thousandths of the body width),
  not a constant: the seam between the panes is a two-column drag handle, which is why `tui` enables
  xterm mouse mode 1002 (motion while a button is held) but still not 1003 (all motion).

File viewing is not part of the metric core. The inline **preview** pane (`ui::preview`) and the
full-screen **reader** (`ui::reader`) both render through **`ui::fileview`**, which composes the
karet toolkit into one "render any file" widget: `FileDoc::prepare` classifies the bytes and
decodes / parses / highlights them once per opened file, and `FileView` dispatches that payload to
a primitive every frame — `karet-editor`'s read-only editor for text, `karet-fileview`'s `HexView`
for binaries, its terminal image renderer for images and rasterized PDF pages, and its placeholder
for everything else. `FileViewState` carries the scroll position across frames, so the two callers
keep only their own glue: bounded reads, search state, the `$EDITOR`/`$PAGER` handoffs, and the
suspended-tree ownership.

Three things the dispatch owns are worth knowing about:

- **The highlight budget.** Parsing is `O(file)`, so `prepare` skips it above a line budget (500
  lines for the preview, 20 000 for the reader) and renders the text unhighlighted. Nothing in
  karet enforces this; without it the preview pane stalls the loop on a large file.
- **The Kitty handshake.** A Kitty graphics placement is not part of the cell buffer, so the
  widget only *reserves* a rect during the frame and `event::draw` transmits the pixels after
  `terminal.draw`. The same seam clears the placement whenever a frame stops showing one — a new
  selection, the help overlay, the pane folding away, teardown — since redrawing the cells
  underneath would not remove it. Terminals without Kitty get truecolor half-blocks instead, and
  detection is env-only so it never races crossterm's event reader.
- **Freshness.** A prepared document is a snapshot, so something has to notice when the file it
  came from changes. `ui::preview::load` records the file's length and mtime as a `Stamp`, and
  `App::on_rescan` re-stats the previewed path on every watcher signal — *before* the
  `same_skeleton` gate, which compares paths and sizes and so would otherwise swallow an
  in-place edit of the same length. A mismatch marks the preview stale, which arms the same
  80 ms debounce a selection move does, so the read and the parse stay off the navigation
  frames. The reader's document is deliberately exempt: it holds its snapshot rather than
  discarding a scrolled, folded, mid-search view.

**Modular tools:**

- **Collectors** (`collect::{walk, code, git}`) — independent data sources keyed by relative path.
  The code collector counts exactly the walked files (the event loop hands it the tree's file
  list), so a force-added ignored file is counted like any other. hangshu does
  the counting; `CodeData` reads the tallies with a bare comment marker as **blank**
  (`model::LINE_RULE`). A notebook counts by its cells, and a file that could not be read marks the
  result inaccurate. A wrong count or a missed test is a hangshu bug, to fix there rather than
  correct here.
- **Lens presentation** (`model::lens`) — each lens is a variant of the `Lens` enum, with its
  behavior localized to `match` arms (`columns`, `primary`, `sub_keys`, …).

## Why `Lens` is an enum, not a trait

The whole point is *one* shared core. An enum keeps a single `Tree`, a single aggregation, and a
single sort; lenses only *select and present*. It also matches the codebase's existing style
(`SortDir`, `SubKey`). Crucially, with `clippy -D warnings` and **no `_` arms over `Lens`/`SubKey`**,
adding a variant turns every site that must handle it into a compile error — a compiler-enforced
checklist. (The genuine plug-in seam is the **collectors**, which are independent modules.)

## Lazy computation & caching

- Each lens with a layer tracks state via `Layer<T>` = `NotComputed` → `Computing` → `Ready(Box<[T]>)`.
- Activating a lens whose layer is `NotComputed` sets `App.pending_compute`; the event loop drains
  it and spawns `collect::compute(lens, root, files)` on a blocking thread.
- The result (`LayerResult`) returns over an `mpsc` channel; `Loaded::apply_layer` aggregates and
  caches it, then re-sorts if it's the active lens.
- `Size` needs no layer — it reads `TreeNode.bytes` directly, so it's instant.
- The spinner ticks while any layer is `Computing`; an idle, fully-loaded tree consumes no CPU.

## Line facets (code lens)

A **facet** (`model::facet::Facet`) is a kind of line the code lens can hide. There are two sorts:

- **Roles** (test, generated, bench/example) mark *which lines*. `CodeData` holds a
  `hangshu::Tally`, which keeps every line's language and `Roles`. `aggregate_code` adds the tallies
  up the tree, so every directory can leave out a role's lines.
- **Kinds** (comment, blank) mark *which column* to leave out of `lines`. Their own columns keep
  showing them, struck through in the header.

Hidden facets are view state (`Loaded::hidden`). They are set at startup by `--hide`, and toggled
on the code lens by key or by clicking a header chip. A toggle only re-sorts and rebuilds the rows
(bumping `rebuild_rev`). It **never invalidates or recomputes the code layer**, because the layer
already holds every line.

The chips shrink as the header narrows (`ui::header::fit_chips`): every chip labelled, then only
the hidden ones labelled, then bare keys. While a facet is hidden its chip never disappears: when
even the keys do not fit, they replace the recap's trailing fields, cut at a field boundary.

`Loaded::value` is the single source of the numeric values. Every code column drops hidden roles,
and `lines` also drops hidden kinds. Share, sort, `z`, exclusion and the header totals all read
through it. `CodeData::counted_langs` applies the same rule per language, for the legend and the
header's language count.

`docs` is the part of `comments` that is documentation, and docstrings are the part of `docs` that
are string literals. They are never added to `lines` again. The header names both beside the
comments, and drops them before it shrinks a chip.

Adding a facet means adding a `Facet` variant, whose match arms the compiler then demands (label,
key, bit, and the `Roles` it hides). hangshu decides which lines have a role. Keys,
chips, help rows, the footer hint, and `--hide` values are all generated from `Facet::ALL`.

A line can have several roles (a `#[test]` inside `benches/`). It is hidden once, by any facet that
covers one of them.

## How to add a lens

1. Add a variant to `Lens` in `model::lens` and to `Lens::ALL`.
2. Fill the `match` arms the compiler now flags: `label`, `sub_keys`, `has_layer`, `is_available`,
   `columns`, `primary` (and `SubKey::label` for any new sub-keys). A lens's `columns` list runs
   `Rank::Core` first (its own breakdown), then `Rank::Detail` (a split of a core column, shown only
   where nothing is cut for it), then `Rank::Extra`; end it with `FILES_COL`, `SIZE_COL`,
   and `share(<the lens's primary key>)` so every lens carries the universals. Columns drop from
   the right as the pane narrows, and `Extra` ones also yield to the code lens's language legend.
3. If it needs new data: add fields to a per-node data struct (or a new one) in `model::node`, map
   the new `SubKey`s in `Loaded::value` (`app`), and add a collector (below). Add a `LayerResult`
   variant + `Loaded::apply_layer` arm + `Layer` field on `Loaded`.
4. Add any colors the new columns need in `ui::theme` (`Tint` → color).
5. Add tests (the model layer is pure): `value_of` mapping, sorting, aggregation.

## How to add a collector

1. Add a module under `collect/` exposing a function `(root) -> HashMap<PathBuf, T>` (keyed by path
   relative to the scan root). Keep all I/O and external-crate types inside it.
2. Wire it into `collect::compute` for the relevant `Lens` arm.
3. Aggregate its result with the generic `model::aggregate` (any `Copy + Default + AddAssign` type)
   or a dedicated fold if it carries non-`Copy` data (see `aggregate_code`).
4. Keep tests hermetic — unit-test the pure parts (parsing, path mapping), not live I/O.
