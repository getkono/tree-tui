# tree

An interactive terminal directory visualizer for large, polyglot repos. `tree` walks a directory
once into a navigable **directory tree**, then lets you view it through swappable **lenses** — lines
of code, on-disk size, git churn, git working-tree status — each aggregated up every folder so you
can see *where* things actually concentrate.

```
tree [dir]   # dir defaults to the current directory
```

Press `m` to cycle lenses (or `1`–`4` to jump). Every file git would show you shows up — source,
binaries, images, lockfiles, dotfiles like `.github/` — not just code, so the size and git lenses are
meaningful too.

<p align="center">
  <img src="https://raw.githubusercontent.com/getkono/tree-tui/master/assets/tree.svg"
       alt="tree-tui on the code lens: src/ expanded with a per-file line breakdown and a syntax-highlighted preview pane"
       width="900">
</p>

## Lenses

| Key | Lens | Shows |
| --- | --- | --- |
| `1` | **code** | lines of code / comments / blanks, with a per-language breakdown (via [hangshu](https://github.com/getkono/hangshu)). Doc comments and docstrings are comments, and `docs` says how many. A line of only whitespace or a bare comment marker (`//`, `#`) is blank |
| `2` | **size** | on-disk size in bytes, human-readable — find what's bloating the repo |
| `3` | **churn** | lines added/deleted and how often files change, over recent git history |
| `4` | **status** | uncommitted working-tree changes (added / modified / deleted), rolled up per folder |

The git lenses (`churn`, `status`) appear only inside a git repository; elsewhere they're skipped
when cycling.

### Lazy + cached

Opening a directory does only the cheap filesystem walk (structure + size), so it's instant even on
huge trees. Each lens's data is computed the **first time you open that lens**, on a background
thread (a brief `computing …` shows in the footer), then **cached** for the session — switching back
is instant, and you never pay for git history unless you ask for it.

## Features

- **One tree, many lenses** — the same directory tree, re-measured on demand; switch with a keypress.
- **Everything appears** — every file git tracks, plus every untracked file it wouldn't ignore.
  Dot-entries (`.github/`, `.gitignore`) are ordinary files; `.git/` itself and anything gitignored
  stay out. Not only code, so size and git data have something to attach to.
- **Aggregated bottom-up** — every directory totals its subtree under the active lens.
- **Navigate & drill in** — expand/collapse, jump to parent/child, page, go to top/bottom.
- **Sort** — by the active lens's columns (or by name / file count); reverse on demand.
- **Declutter** — `z` hides rows that are zero under the active lens (e.g. non-code files in `code`).
- **Line facets** — in `code`, hide kinds of lines: `t` test code, `n` generated files, `o` benchmarks and examples, `c` comments, `b` blanks (or
  click their chips in the header, or start with `--hide test,blank`). Every figure follows
  — totals, share, sort, the language legend — and nothing is recounted.
  [hangshu](https://github.com/getkono/hangshu) finds these lines: by path (`tests/`, `*_test.go`,
  `benches/`), by name (lockfiles, `*.pb.go`), by a header comment (`@generated`, `DO NOT EDIT`),
  by being minified, by
  `linguist-generated` in `.gitattributes`, and in the source itself (`#[cfg(test)]`).
- **Filter** — live name filter that reveals matches together with their parent path.
- **The whole row** — every row carries its own breakdown: the lens's numbers plus the file count,
  the on-disk size, and the row's share of the tree under the active lens.
- **File-type icons** — every row carries a glyph for its type, in whichever tier your terminal can
  render (`--icons nerd|unicode|ascii`).
- **Preview & read anything** — highlighted code, inline images, PDF pages, or a hex dump, in a side
  pane or a full-screen reader with search, folds, and soft wrap.
- **Responsive** — drag the divider to resize the panes; columns drop gracefully as the terminal
  narrows, with the code lens keeping its language breakdown longest. Works on any Unicode terminal.

## Install

With [mise](https://mise.jdx.dev) (macOS and Linux) — grabs the prebuilt binary from the
GitHub release:

```bash
mise use -g github:getkono/tree-tui   # installs the `tree` binary
```

Homebrew (macOS and Linux):

```bash
brew install getkono/tap/tree-tui   # installs the `tree` binary
```

From source (with [mise](https://mise.jdx.dev)):

```bash
mise run install   # cargo install --path . --force  →  installs the `tree` binary
```

> **Note:** the binary is named `tree`, so once installed it shadows the classic `tree` command on
> your `PATH`. That's intentional (`tree [dir]` is the spec); rename the binary in `Cargo.toml`
> (`[[bin]]`) if you'd rather keep both. The Homebrew formula declares `conflicts_with "tree"` for
> the same reason.

## Usage

```bash
tree [dir]           # explore [dir] (default: .) through swappable lenses
tree --icons <tier>  # glyph tier: unicode (default), nerd, or ascii
tree --hide <list>   # start with line facets hidden in the code lens: test, generated, bench, comment, blank
tree -e <path>       # start with <path> excluded from the totals; repeatable (long form: --exclude)
tree --worktrees     # include linked git worktrees nested in [dir]
tree --submodules    # include submodules and other repositories nested in [dir]
tree --no-git        # allow a [dir] that is not in a git repository
tree -V, --version   # print version + build info (commit, build time, profile, rustc, target)
tree -h, --help      # print usage
```

The syntax is strict: at most one directory, no unknown flags. Anything else prints usage and exits 2.

`--icons` defaults to **unicode** — geometric glyphs that need no font support, so a first run
renders on any terminal. `--icons nerd` gives per-file-type icons but needs a
[Nerd Font](https://www.nerdfonts.com), and shows tofu without one; `--icons ascii` drops to plain
characters. Set `TREE_TUI_ICONS` to make the choice stick.

`--exclude` is the `x` key applied at startup: the file or directory stays in the tree, dimmed and
subtracted from every total, until `x` brings it back. Paths are relative to `[dir]`, one per flag:
`tree ~/repo -e docs/ -e vendor/`. One that does not exist, or is not inside `[dir]`, is an error.

`tree` describes one git repository: `[dir]` must be a repository or any directory inside one, and
anything else is an error unless you pass `--no-git`. (Up to 0.3.3, any directory opened without a
flag.) Checkouts nested below `[dir]` are left out, so a worktree kept inside the repository does not
count the same source twice. `--worktrees` brings back linked worktrees; `--submodules` brings back
submodules and independent clones. A worktree or submodule you open directly is shown as usual, and
with `--no-git` outside a repository nothing nested is left out. The churn and status lenses only
ever cover the repository `[dir]` is in.

### Keybindings

| Key | Action |
| --- | --- |
| `j` / `k`, `↓` / `↑` | move selection |
| `g` / `G` | jump to top / bottom |
| `Ctrl-d` / `Ctrl-u`, `PgDn` / `PgUp` | page down / up |
| `l` / `→` | expand a directory, or descend into it |
| `Enter` | open the selected file in `$EDITOR` (`$VISUAL`, then `vi`), or expand a directory |
| `h` / `←` | collapse a directory, or jump to its parent |
| `Space` | toggle the selected directory |
| `E` / `C` | expand all / collapse all |
| `m` | cycle the active lens |
| `1` – `4` | jump to a lens (code / size / churn / status) |
| `s` | cycle the sort column (within the lens) |
| `r` | reverse the sort order |
| `z` | hide rows that are zero under the active lens |
| `x` | exclude the selected row from the totals, or include it again |
| `t` / `n` / `o` / `c` / `b` | hide / show test / generated / bench+example / comment / blank lines in the code lens (or click the header chip) |
| `p` / `Tab` | toggle the preview pane |
| drag | drag the divider between the tree and the preview to resize them |
| `/` | filter by name (`Esc` clears) |
| `?` | toggle help |
| `q` / `Ctrl-c` | quit |

In the full-screen reader (`Enter` on a file), `/` and `n` search, `:` and `<n>G` go to a line,
`w` toggles soft wrap, and `za` / `zM` / `zR` fold the region under the top line, everything, or
nothing — folding everything turns the reader into an outline of the file. Images and PDF pages
render inline through the Kitty graphics protocol where the terminal supports it, and as truecolor
half-blocks where it doesn't.

### Logging

The TUI owns the terminal, so logs go to a file and only when asked. Set `TREE_LOG=path.log`
(and optionally `RUST_LOG=debug`) to enable file logging.

## How it works

`tree` separates a **shared, metric-agnostic core** from **modular per-lens tools**:

1. **Walk** — an `ignore`-based filesystem walk (the same crate hangshu uses), unioned with the git
   index so a tracked-but-gitignored file still appears, builds the arena-backed tree skeleton and
   records each file's size. It stops at nested worktrees and repositories unless asked to include
   them. This runs once, eagerly.
2. **Lenses** — a `Lens` is an exhaustive enum that decides *what* is shown and *how* (columns, the
   primary value, sortable sub-keys). Sorting reads a precomputed per-node value slice, so one
   routine serves every lens.
3. **Collectors** — each expensive metric has an independent collector (`hangshu`, run over the
   walked files, for code; `gix` for churn/status). When a lens is first opened, the event loop runs its collector on a blocking thread
   and reports the per-file result over a channel.
4. **Aggregate + cache** — the result is folded bottom-up into a per-node *layer* and cached; the
   active lens re-sorts and re-renders. The `tokio::select!` event loop redraws only on change.

See [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for the full design and recipes for adding a lens
or a collector.

## Tech Stack

- **Language:** Rust (edition 2024)
- **TUI:** ratatui + crossterm · **Async:** tokio
- **Walk:** ignore · **Code stats:** hangshu · **Git:** gix (pure-Rust)
- **File view:** karet (fileview, editor, syntax, treesitter, filetype, theme, pdf)
- **Errors:** color-eyre / eyre, thiserror · **Logging:** tracing + tracing-appender
- **Tooling & tasks:** mise · **Git hooks:** hk

## Development

| Command             | Description                          |
| ------------------- | ------------------------------------ |
| `mise run dev`      | Build and run (`cargo run`)          |
| `mise run install`  | Install the `tree` binary            |
| `mise run test`     | Run the test suite                   |
| `mise run fmt`      | Format code                          |
| `mise run lint`     | Lint with Clippy (deny warnings)     |
| `mise run lint-fix` | Lint and auto-fix                    |
| `mise run check`    | Format check + lint + test           |
| `mise run svg`      | Regenerate the README preview SVG    |

### Prerequisites

- [Rust (rustup)](https://rustup.rs) — toolchain, pinned via `rust-toolchain.toml`
- [mise](https://mise.jdx.dev) — manages dev tools and tasks
- [hk](https://hk.jdx.dev) — git hooks manager (`mise install` then `hk install`)
- The `svg` task additionally needs [freeze](https://github.com/charmbracelet/freeze) (provisioned by
  `mise install`) and `tmux` (a system package; it captures a frame of the running TUI — see
  `scripts/gen-svg.sh`)

## Git Hooks

This project uses [hk](https://hk.jdx.dev). The pre-commit hook auto-fixes formatting and Clippy
lints on staged Rust files and re-stages them; the pre-push hook runs format checks, Clippy (deny
warnings), and the test suite. Run `hk install` once after cloning to activate them.

## CI/CD

GitHub Actions runs format checks, Clippy, tests, and a build check for each released target
on pushes to `master` and pull requests.

Pull requests also run [vibe-check](https://github.com/getkono/vibe-check), on trial beside that
workflow and not a required check. It adds checks that `mise run check` does not run, such as rustdoc,
cargo-deny, typos and workflow linting; see `vibe-check.toml`.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
