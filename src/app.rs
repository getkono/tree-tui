//! Application state and the update reducer.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(feature = "raster")]
use crate::ui::fileview::FileDoc;
use crate::ui::fileview::{FileViewState, Stamp};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hangshu::Counts;
use ratatui::layout::{Constraint, Rect};
use ratatui::widgets::{Row, TableState};

use crate::action::{self, Action};
use crate::collect::{LayerResult, Nested};
use crate::model::{
    self, ChurnData, CodeData, Facet, Hidden, Layer, Lens, NodeId, NodeKind, SortDir, StatusData,
    SubKey, Tree,
};
use crate::scan::ScanOutcome;
use crate::ui::HelpScroll;
use crate::ui::preview::Preview;
use crate::ui::reader::{Handoff, Reader, ReaderExit};

/// Rows the tree selection moves per wheel notch.
const WHEEL_TREE_ROWS: i64 = 1;
/// Lines a scrollable view (preview / reader) moves per wheel notch.
const WHEEL_PREVIEW_LINES: i32 = 3;

/// Scroll a file view by `delta` rows (positive = down). Clamped to the document
/// when the view is next rendered.
fn scroll_view(state: &mut FileViewState, delta: i32) {
    if delta >= 0 {
        state.scroll_down(delta as u32);
    } else {
        state.scroll_up(delta.unsigned_abs());
    }
}

/// Which pane receives Normal-mode navigation keys and is drawn focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    Tree,
    Preview,
}

/// The pane rectangles from the last render, for mouse hit-testing. Only the
/// focusable panes answer [`PaneRects::hit`]; a point over chrome hits neither
/// and leaves focus unchanged.
#[derive(Debug, Clone, Copy, Default)]
pub struct PaneRects {
    /// The whole body region, which the divider drag reads to turn a screen
    /// column back into a split percentage.
    pub body: Rect,
    pub tree: Rect,
    pub preview: Option<Rect>,
    /// The seam between the tree and the preview — the divider's grab target.
    /// `None` whenever the preview is not on screen, which is also what makes
    /// the drag impossible to start then.
    pub divider: Option<Rect>,
}

impl PaneRects {
    /// Which focusable pane (if any) contains the point.
    pub fn hit(&self, col: u16, row: u16) -> Option<Focus> {
        if self.preview.is_some_and(|r| contains(r, col, row)) {
            Some(Focus::Preview)
        } else if contains(self.tree, col, row) {
            Some(Focus::Tree)
        } else {
            None
        }
    }

    /// Whether the point is on the divider. Checked before [`hit`](Self::hit),
    /// since the seam's two columns lie inside the panes' own rects.
    pub fn on_divider(&self, col: u16, row: u16) -> bool {
        self.divider.is_some_and(|r| contains(r, col, row))
    }
}

fn contains(r: Rect, col: u16, row: u16) -> bool {
    col >= r.x
        && col < r.x.saturating_add(r.width)
        && row >= r.y
        && row < r.y.saturating_add(r.height)
}

/// Cached, fully-built tree-table render inputs (rows + resolved columns) for a
/// given content revision, width, and computing state. Reused on pure
/// navigation frames: selection and scroll changes don't alter row *content*
/// (ratatui applies the row highlight from `table_state` at render time), so the
/// rows are rebuilt only when content changes (`rebuild_rev`), the pane is
/// resized (`width`), or the active lens's computing state flips (the `…`
/// placeholder). Built and populated by `ui::tree_view::render`.
pub struct RowCache {
    pub(crate) rows: Vec<Row<'static>>,
    pub(crate) header: Row<'static>,
    pub(crate) widths: Vec<Constraint>,
    pub(crate) width: u16,
    pub(crate) rev: u64,
    pub(crate) computing: bool,
}

/// Which screen the app is currently showing.
pub enum Screen {
    Loading,
    // Boxed: `Loaded` is much larger than the other variants.
    Loaded(Box<Loaded>),
    /// The full-screen file reader; owns the suspended tree, restored on exit.
    Reader(Box<Reader>),
    Error(String),
}

/// Input mode: normal navigation, or typing into the filter box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Filter,
}

/// State for the loaded, interactive tree.
pub struct Loaded {
    pub tree: Tree,
    /// Flattened list of visible node ids (the table's rows). Cached; rebuilt
    /// only when expansion/sort/filter/lens changes — never on plain movement.
    pub visible: Vec<NodeId>,
    pub table_state: TableState,
    /// Rows of tree visible on screen, updated each render; drives paging.
    pub viewport_rows: usize,
    pub duration: Duration,
    /// Whether the preview pane is enabled (it still folds away when the
    /// terminal is too narrow or short — see the renderer's thresholds).
    pub show_preview: bool,
    /// The preview pane's share of the body width, in thousandths (see
    /// [`ui::SPLIT_SCALE`](crate::ui::SPLIT_SCALE)). Moved by dragging the
    /// divider; kept as a *share* rather than a column count so a terminal
    /// resize preserves the proportion the user chose.
    pub split_share: u16,
    /// A divider drag in flight, holding the offset from the grabbed column to
    /// the preview's left edge.
    ///
    /// The seam is two columns wide, so without the offset a grab on its left
    /// half would ask for a pane one column wider than the one already there
    /// and the divider would jump before the mouse moved.
    pub split_drag: Option<u16>,
    /// The path whose preview is currently cached, to skip reloading on every
    /// frame; refreshed when the selection changes.
    ///
    /// Keyed on `rel_path` rather than `NodeId` because ids are not an identity:
    /// `build_skeleton` numbers the arena from the sorted dir list then the
    /// sorted file list, so adding or removing any path renumbers everything
    /// after it. A `NodeId` key silently aliases across a rescan — the cached
    /// document of one file painted under another file's row — and would have
    /// to be re-resolved in `reload`. A path survives the swap untouched.
    pub preview_for: Option<PathBuf>,
    /// Cached preview content (document, scroll state, yank text) for the
    /// selected node.
    pub preview: Preview,
    /// Whether the cached preview describes a file that has since changed on
    /// disk. Set by `mark_preview_stale_if_changed`, cleared by
    /// `ensure_preview`.
    ///
    /// A separate flag rather than clearing `preview_for`, so `ensure_preview`
    /// can still tell a *content* refresh from a *moved selection* — the two
    /// want different scroll behavior.
    pub preview_stale: bool,
    /// Which pane has keyboard focus (and the highlighted border).
    pub focus: Focus,
    /// Pane rectangles from the last render, for mouse hit-testing.
    pub panes: PaneRects,
    /// Active name filter (empty = no filter).
    pub filter: String,
    /// Hide rows whose value is zero under the active lens.
    pub hide_zeros: bool,
    /// Nodes the user has explicitly **excluded** from the aggregate statistics,
    /// keyed by `rel_path` so the choice survives rescans (ids are not stable
    /// across walks). Exclusion is inherited by the whole subtree unless a
    /// descendant is re-included via `included`. Excluded subtrees stay visible
    /// but are subtracted from every ancestor total; see
    /// [`Loaded::effective_value`].
    pub excluded: HashSet<PathBuf>,
    /// Nodes the user has explicitly **re-included** as exceptions carved out of
    /// an otherwise-excluded subtree, also keyed by `rel_path`. Tracking
    /// exclusion and inclusion as independent, directory-level intents — rather
    /// than lowering "exclude this directory except that file" into "exclude
    /// each of the directory's current files" — is lossless: files that appear
    /// later under an excluded directory stay excluded, and only the named
    /// exceptions keep counting.
    pub included: HashSet<PathBuf>,
    /// Resolved node ids where the effective exclusion state *flips* going down
    /// the tree: `exclude_boundaries` are excluded nodes whose inherited state
    /// is included, `include_boundaries` the reverse. Derived from
    /// `excluded`/`included` by [`Loaded::refresh_exclusion`] and cached so the
    /// read-time arithmetic in [`Loaded::effective_value`] never re-resolves
    /// paths per query. Redundant markers (matching their inherited state) are
    /// omitted, so these hold only the genuine transitions.
    exclude_boundaries: HashSet<NodeId>,
    include_boundaries: HashSet<NodeId>,
    /// The active lens (which metric drives the view).
    pub active_lens: Lens,
    /// The sort sub-key (scoped to the active lens).
    pub sort_key: SubKey,
    pub sort_dir: SortDir,
    /// Whether the (computed) code layer could not read some source file, so
    /// its lines are missing from the totals.
    pub inaccurate: bool,
    /// The line facets hidden from the code lens. View state over the cached
    /// code layer, which holds every facet's lines: toggling one re-sorts and
    /// redraws, and never recomputes. Survives rescans like `excluded` does.
    pub hidden: Hidden,
    /// The header's facet chips from the last render, for mouse hit-testing.
    pub facet_chips: Vec<(Rect, Facet)>,
    /// Bumped on every content rebuild; part of the row-cache key so navigation
    /// frames reuse the built rows but any content change rebuilds them.
    pub rebuild_rev: u64,
    /// Cached tree-table render inputs reused across navigation frames; see
    /// [`RowCache`].
    pub row_cache: Option<RowCache>,
    // Lazily-computed, cached per-lens metric layers.
    pub code: Layer<CodeData>,
    pub churn: Layer<ChurnData>,
    pub status: Layer<StatusData>,
}

/// Top-level application state.
pub struct App {
    pub root: PathBuf,
    pub root_label: String,
    pub screen: Screen,
    pub mode: Mode,
    pub show_help: bool,
    /// How far the help overlay is scrolled (it scrolls on a short terminal).
    pub help_scroll: HelpScroll,
    pub spinner: usize,
    pub elapsed: Duration,
    pub should_quit: bool,
    /// A file the user asked to edit in `$EDITOR` (Shift+Enter / `e`), drained by
    /// the event loop (which owns the terminal) after each key press. Viewing now
    /// opens the in-TUI reader instead of shelling out to `$PAGER`.
    pub pending_edit: Option<PathBuf>,
    /// A lens whose data must be computed; drained by the event loop, which
    /// spawns the background collector.
    pub pending_compute: Option<Lens>,
    /// A requested mouse-capture change (the release-capture toggle); drained by
    /// the event loop, which owns the terminal. `Some(false)` releases capture
    /// for native selection, `Some(true)` re-grabs it.
    pub pending_capture: Option<bool>,
    /// Whether the root is inside a git repository (gates the git lenses).
    pub repo: bool,
    /// Short hash of the repository's current `HEAD`, shown in the header. `None`
    /// outside a git repository or on an unborn `HEAD`.
    pub head_hash: Option<String>,
    /// The nested checkouts every walk of the root descends into.
    pub nested: Nested,
    /// The facets hidden when the tree first loads (`--hide`).
    pub start_hidden: Hidden,
    /// The nodes excluded when the tree first loads (`--exclude`), keyed like
    /// [`Loaded::excluded`]. Read once: from then on the user's toggles govern.
    pub start_excluded: HashSet<PathBuf>,
}

impl App {
    pub fn new(root: PathBuf, root_label: String) -> Self {
        Self {
            root,
            root_label,
            screen: Screen::Loading,
            mode: Mode::Normal,
            show_help: false,
            help_scroll: HelpScroll::default(),
            spinner: 0,
            elapsed: Duration::ZERO,
            should_quit: false,
            pending_edit: None,
            pending_compute: None,
            pending_capture: None,
            repo: false,
            head_hash: None,
            nested: Nested::default(),
            start_hidden: Hidden::default(),
            start_excluded: HashSet::new(),
        }
    }

    /// Whether the app has work in flight (initial walk or a computing lens),
    /// which keeps the spinner ticking.
    pub fn is_busy(&self) -> bool {
        match &self.screen {
            Screen::Loading => true,
            Screen::Loaded(loaded) => loaded.any_computing(),
            Screen::Reader(reader) => reader.loaded.any_computing(),
            Screen::Error(_) => false,
        }
    }

    /// The interactive tree state, whether shown directly or behind the reader.
    fn loaded_mut(&mut self) -> Option<&mut Loaded> {
        match &mut self.screen {
            Screen::Loaded(loaded) => Some(loaded),
            Screen::Reader(reader) => Some(&mut reader.loaded),
            _ => None,
        }
    }

    /// The walked files (paths relative to the root), which the code lens
    /// counts. Empty before the first walk completes.
    pub fn file_paths(&self) -> Vec<PathBuf> {
        let loaded = match &self.screen {
            Screen::Loaded(loaded) => loaded,
            Screen::Reader(reader) => &reader.loaded,
            Screen::Loading | Screen::Error(_) => return Vec::new(),
        };
        loaded
            .tree
            .nodes
            .iter()
            .filter(|node| !node.is_dir())
            .map(|node| node.rel_path.clone())
            .collect()
    }

    /// The file list handed to `collect::compute` for `lens`: the walked files
    /// for the code lens, which counts exactly them, and nothing for the
    /// history and status lenses, which read the repository themselves.
    pub fn files_for(&self, lens: Lens) -> Vec<PathBuf> {
        if lens == Lens::Code {
            self.file_paths()
        } else {
            Vec::new()
        }
    }

    /// Transition from `Loading` to `Loaded` once the walk completes, and request
    /// the default lens's data.
    pub fn on_scan(&mut self, outcome: ScanOutcome) {
        self.repo = outcome.repo;
        self.head_hash = outcome.head;
        let mut loaded = Loaded::new(outcome.tree, outcome.duration);
        loaded.hidden = self.start_hidden;
        loaded.excluded.clone_from(&self.start_excluded);
        loaded.refresh_exclusion();
        loaded.apply_sort();
        // The default lens (code) reads a layer; kick off its computation.
        loaded.mark_computing(loaded.active_lens);
        self.pending_compute = Some(loaded.active_lens);
        self.screen = Screen::Loaded(Box::new(loaded));
    }

    pub fn on_scan_failed(&mut self, message: impl Into<String>) {
        self.screen = Screen::Error(message.into());
    }

    /// Re-apply a fresh walk after a filesystem change.
    ///
    /// A no-op when the visible skeleton (paths + sizes) is unchanged, so
    /// spurious events — builds, git internals, and other gitignored paths
    /// absent from the walk — cost only a cheap re-walk. (Dot-entries are no
    /// longer absent, so editing `.gitignore` itself now moves the skeleton.)
    /// Otherwise the tree is rebuilt (preserving expansion and selection by
    /// path) and the cached metric layers are invalidated, with the active lens
    /// re-requested.
    ///
    /// The preview's freshness check runs **before** the skeleton gate. That
    /// gate compares paths and sizes only, so it is exactly what swallows an
    /// in-place edit of the same length — checking after it would fix nothing.
    ///
    /// `loaded_mut` also reaches the tree suspended behind the full-screen
    /// reader, so a rescan while reading marks that preview stale too and the
    /// pane is current on the way back out. The reader's own document is
    /// deliberately left alone (see `ui::reader`).
    pub fn on_rescan(&mut self, outcome: ScanOutcome) {
        // Hoisted: `loaded_mut` holds `&mut *self`, so `&self.root` alongside it
        // is E0502. One `PathBuf` clone per filesystem event, next to a re-walk.
        let root = self.root.clone();
        let Some(loaded) = self.loaded_mut() else {
            // Still loading: treat this as the initial scan.
            self.on_scan(outcome);
            return;
        };
        loaded.mark_preview_stale_if_changed(&root);
        if loaded.same_skeleton(&outcome.tree) {
            return;
        }
        loaded.reload(outcome.tree, outcome.duration);
        let active = loaded.active_lens;
        let needs_layer = active.has_layer();
        if needs_layer {
            loaded.mark_computing(active);
        }
        self.repo = outcome.repo;
        self.head_hash = outcome.head;
        if needs_layer {
            self.pending_compute = Some(active);
        }
    }

    /// Apply a freshly-computed lens layer (from a background collector).
    pub fn on_layer(&mut self, result: LayerResult) {
        if let Some(loaded) = self.loaded_mut() {
            loaded.apply_layer(result);
        }
    }

    /// Route a key press: help overlay and filter editing intercept input;
    /// otherwise it maps to a navigation [`Action`].
    pub fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        // The full-screen reader owns all input while it is open.
        if let Screen::Reader(reader) = &mut self.screen {
            if matches!(reader.handle_key(key), ReaderExit::ToTree) {
                self.close_reader();
            }
            return;
        }

        if self.show_help {
            self.handle_help_key(key);
            return;
        }

        if self.mode == Mode::Filter {
            self.handle_filter_key(key);
            return;
        }

        match key.code {
            KeyCode::Char('?') => {
                self.show_help = true;
                self.help_scroll.reset();
            }
            KeyCode::Char('/') => self.mode = Mode::Filter,
            KeyCode::Esc => self.clear_filter(),
            _ => self.update(action::map_key(key)),
        }
    }

    /// The help overlay owns input while it is open: `?`, `q` and Esc close it,
    /// and the tree's movement keys scroll it. Anything else is swallowed, so
    /// nothing changes behind the popup.
    fn handle_help_key(&mut self, key: KeyEvent) {
        if matches!(key.code, KeyCode::Char('?' | 'q') | KeyCode::Esc) {
            self.show_help = false;
            return;
        }
        let scroll = &mut self.help_scroll;
        match action::map_key(key) {
            Action::Down => scroll.scroll_by(1),
            Action::Up => scroll.scroll_by(-1),
            Action::PageDown => scroll.page_by(1),
            Action::PageUp => scroll.page_by(-1),
            Action::First => scroll.reset(),
            Action::Last => scroll.jump_to_bottom(),
            _ => {}
        }
    }

    fn handle_filter_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.set_filter(String::new());
                self.mode = Mode::Normal;
            }
            KeyCode::Enter => self.mode = Mode::Normal,
            KeyCode::Backspace => {
                if let Screen::Loaded(loaded) = &self.screen {
                    let mut filter = loaded.filter.clone();
                    filter.pop();
                    self.set_filter(filter);
                }
            }
            KeyCode::Char(c) => {
                if let Screen::Loaded(loaded) = &self.screen {
                    let mut filter = loaded.filter.clone();
                    filter.push(c);
                    self.set_filter(filter);
                }
            }
            _ => {}
        }
    }

    fn toggle_preview(&mut self) {
        let root = self.root.clone();
        if let Screen::Loaded(loaded) = &mut self.screen {
            loaded.show_preview = !loaded.show_preview;
            // Paint the first preview immediately on enable; later selection
            // changes are debounced off the navigation hot path (event loop).
            if loaded.show_preview {
                loaded.ensure_preview(&root);
            }
        }
    }

    /// The selected node whose preview is on screen but not yet cached — the
    /// target the event loop debounces a refresh toward. `None` when the preview
    /// is hidden, folded away, or already current; used to keep the syntax
    /// highlight off the per-frame navigation path.
    pub fn preview_target_id(&self) -> Option<NodeId> {
        let Screen::Loaded(loaded) = &self.screen else {
            return None;
        };
        if loaded.show_preview && loaded.panes.preview.is_some() {
            let sel = loaded.selected_id();
            let key = sel.map(|id| &loaded.tree.nodes[id].rel_path);
            if loaded.preview_stale || key != loaded.preview_for.as_ref() {
                return sel;
            }
        }
        None
    }

    #[cfg(feature = "raster")]
    /// The file view painted this frame — the reader's body, or the preview pane
    /// — as the pair the post-draw Kitty flush needs. `None` when no file is on
    /// screen, which is itself the signal to clear a previously drawn image.
    ///
    /// The help overlay counts as nothing on screen: a Kitty placement is drawn
    /// above the cell buffer, so an image left up would cover the popup that is
    /// supposed to be covering *it*.
    pub fn active_file_view(&self) -> Option<(&FileDoc, &FileViewState)> {
        if self.show_help {
            return None;
        }
        match &self.screen {
            Screen::Reader(reader) => Some(reader.file_view()),
            Screen::Loaded(loaded) => loaded
                .preview
                .doc
                .as_ref()
                .map(|doc| (doc, &loaded.preview.state)),
            _ => None,
        }
    }

    /// Load the preview for the current selection. Driven by the event loop's
    /// debounce timer so the file read + highlight never runs on a nav frame.
    pub fn refresh_preview(&mut self) {
        let root = self.root.clone();
        if let Screen::Loaded(loaded) = &mut self.screen {
            loaded.ensure_preview(&root);
        }
    }

    /// Re-check the previewed file against disk, out of band from the watcher.
    ///
    /// The event loop calls this after suspending for `$EDITOR`: editing the
    /// previewed file is the most common way it changes, and this is the only
    /// path that works at all where `watch::spawn` returned `None` (the inotify
    /// limit, say), which otherwise leaves the session with no live refresh.
    pub fn recheck_preview(&mut self) {
        let root = self.root.clone();
        if let Some(loaded) = self.loaded_mut() {
            loaded.mark_preview_stale_if_changed(&root);
        }
    }

    /// Move keyboard focus between the tree and the preview pane. Only focuses
    /// the preview when it is actually on screen.
    fn cycle_focus(&mut self) {
        if let Screen::Loaded(loaded) = &mut self.screen {
            loaded.focus = match loaded.focus {
                Focus::Tree if loaded.panes.preview.is_some() => Focus::Preview,
                _ => Focus::Tree,
            };
        }
    }

    /// Copy the focused pane's content to the system clipboard via OSC 52: the
    /// visible preview text, or the selected node's path when the tree is focused.
    fn yank(&mut self) {
        let Screen::Loaded(loaded) = &self.screen else {
            return;
        };
        let text = match loaded.focus {
            Focus::Preview => loaded.preview.yank.clone().unwrap_or_default(),
            Focus::Tree => loaded
                .selected_id()
                .map(|id| loaded.tree.nodes[id].rel_path.display().to_string())
                .unwrap_or_default(),
        };
        if !text.is_empty() {
            crate::clipboard::osc52_copy(&text);
        }
    }

    /// Queue a mouse-capture flip for the event loop: releasing capture lets the
    /// terminal's native click-drag selection work; toggling again re-grabs it.
    fn toggle_mouse_capture(&mut self) {
        self.pending_capture = Some(!crate::tui::mouse_captured());
    }

    /// A wheel scroll at a screen position. The wheel acts on the pane under the
    /// cursor and focuses it (interact-to-focus). `delta` is signed steps
    /// (positive = down); the event loop passes ±1 per wheel event, moving 1
    /// tree row / 3 preview lines per notch. Every target clamps, so a scroll
    /// can't run off the edge.
    pub fn handle_scroll(&mut self, col: u16, row: u16, delta: i32) {
        // The help overlay covers the panes, so the wheel scrolls it instead.
        if self.show_help {
            self.help_scroll.scroll_by(delta as isize);
            return;
        }
        match &mut self.screen {
            Screen::Loaded(loaded) => match loaded.panes.hit(col, row) {
                Some(Focus::Preview) => {
                    loaded.focus = Focus::Preview;
                    scroll_view(&mut loaded.preview.state, delta * WHEEL_PREVIEW_LINES);
                }
                Some(Focus::Tree) => {
                    loaded.focus = Focus::Tree;
                    loaded.move_by(delta as i64 * WHEEL_TREE_ROWS);
                }
                None => {}
            },
            // The full-screen reader scrolls its view with the wheel too.
            Screen::Reader(reader) => reader.scroll(delta * WHEEL_PREVIEW_LINES),
            _ => {}
        }
    }

    /// A left click focuses the pane under the cursor (interact-to-focus). An
    /// idle hover never changes focus — only deliberate interaction does. In the
    /// tree it also moves the selection to the clicked row; clicking the
    /// already-selected row activates it (like Enter: expand/descend a dir, open
    /// a file). A click on the border, header, or blank rows only focuses.
    ///
    /// A click on the divider grabs it instead, starting a resize drag without
    /// moving focus or the selection.
    pub fn handle_click(&mut self, col: u16, row: u16) {
        let mut activate = false;
        if let Screen::Loaded(loaded) = &mut self.screen {
            // A button-up that landed outside the terminal never reached us, so
            // any drag still marked in flight is stale by the time a new press
            // arrives. Clearing here is what keeps one from wedging on.
            loaded.split_drag = None;
            if let Some(facet) = loaded.facet_chip_at(col, row) {
                loaded.toggle_facet(facet);
                return;
            }
            if let Some(preview) = loaded.panes.preview
                && loaded.panes.on_divider(col, row)
            {
                loaded.split_drag = Some(preview.x.saturating_sub(col));
                return;
            }
        }
        if let Screen::Loaded(loaded) = &mut self.screen
            && let Some(focus) = loaded.panes.hit(col, row)
        {
            loaded.focus = focus;
            if focus == Focus::Tree
                && let Some(index) = loaded.row_at(row)
            {
                if loaded.table_state.selected() == Some(index) {
                    activate = true;
                } else {
                    loaded.move_to(index);
                }
            }
        }
        // The `loaded` borrow above has ended; activation re-borrows `self`.
        if activate {
            self.open_selected();
        }
    }

    /// Move the divider to `col` while a drag is in flight, reporting whether
    /// the split actually changed (a drag that stays within the same cell asks
    /// for no repaint).
    ///
    /// The cursor names the *preview's* left edge, so the split follows the
    /// pointer directly; both panes clamp at [`ui::PANE_MIN`](crate::ui::PANE_MIN),
    /// so dragging to an edge parks the divider rather than dismissing a pane.
    pub fn handle_drag(&mut self, col: u16) -> bool {
        // The tree screen only. The reader takes the whole terminal but keeps
        // the suspended tree — pane rects and all — so reaching through to it
        // would let a drag move a divider that is not on screen, against rects
        // no frame can correct while the reader owns the draw.
        let Screen::Loaded(loaded) = &mut self.screen else {
            return false;
        };
        let Some(offset) = loaded.split_drag else {
            return false;
        };
        // The seam can vanish under a held button — a resize past the fold
        // threshold, or `Tab` — and a drag against one nobody can see would
        // only surface when the pane came back.
        let body = loaded.panes.body;
        if loaded.panes.divider.is_none() || body.width == 0 {
            loaded.split_drag = None;
            return false;
        }
        // `offset` anchors the drag to the edge as it was grabbed, so the seam
        // tracks the pointer instead of snapping to it.
        let edge = col.saturating_add(offset);
        let wanted = body.right().saturating_sub(edge);
        let width = crate::ui::clamp_preview_width(body.width, wanted);
        let share = crate::ui::width_to_share(body.width, width);
        let changed = share != loaded.split_share;
        loaded.split_share = share;
        changed
    }

    /// End a divider drag, reporting whether one was in flight.
    ///
    /// Reaches the suspended tree as well, so a button-up that arrives after
    /// the reader has opened still clears the grab it would otherwise leave
    /// behind.
    pub fn end_drag(&mut self) -> bool {
        self.loaded_mut()
            .is_some_and(|loaded| loaded.split_drag.take().is_some())
    }

    fn clear_filter(&mut self) {
        if matches!(&self.screen, Screen::Loaded(l) if !l.filter.is_empty()) {
            self.set_filter(String::new());
        }
    }

    fn set_filter(&mut self, filter: String) {
        if let Screen::Loaded(loaded) = &mut self.screen {
            loaded.filter = filter;
            loaded.rebuild();
        }
    }

    /// Apply an action to the current state.
    pub fn update(&mut self, action: Action) {
        match action {
            Action::None => {}
            Action::Quit => self.should_quit = true,
            Action::Open => self.open_selected(),
            Action::Edit => self.edit_selected(),
            Action::TogglePreview => self.toggle_preview(),
            Action::CycleLens => self.cycle_lens(),
            Action::JumpLens(n) => self.jump_lens(n),
            Action::CycleFocus => self.cycle_focus(),
            Action::Yank => self.yank(),
            Action::ToggleMouseCapture => self.toggle_mouse_capture(),
            other => {
                if let Screen::Loaded(loaded) = &mut self.screen {
                    loaded.handle(other);
                }
            }
        }
    }

    fn cycle_lens(&mut self) {
        if let Some(lens) = self.next_available_lens() {
            self.set_lens(lens);
        }
    }

    fn jump_lens(&mut self, n: u8) {
        let idx = (n as usize).wrapping_sub(1);
        if let Some(&lens) = Lens::ALL.get(idx)
            && lens.is_available(self.repo)
        {
            self.set_lens(lens);
        }
    }

    /// The next lens after the active one that has data to show, or `None` if no
    /// other lens is available.
    fn next_available_lens(&self) -> Option<Lens> {
        let Screen::Loaded(loaded) = &self.screen else {
            return None;
        };
        let mut lens = loaded.active_lens;
        for _ in 0..Lens::ALL.len() {
            lens = lens.next();
            if lens != loaded.active_lens && lens.is_available(self.repo) {
                return Some(lens);
            }
        }
        None
    }

    /// Switch the active lens, requesting its layer if not yet computed.
    fn set_lens(&mut self, lens: Lens) {
        if let Screen::Loaded(loaded) = &mut self.screen {
            loaded.set_lens(lens);
            if lens.has_layer() && loaded.layer_not_computed(lens) {
                loaded.mark_computing(lens);
                self.pending_compute = Some(lens);
            }
        }
    }

    /// Enter on the selection: expand/descend a directory, or open the selected
    /// file in the full-screen reader.
    fn open_selected(&mut self) {
        let Screen::Loaded(loaded) = &mut self.screen else {
            return;
        };
        let Some(id) = loaded.selected_id() else {
            return;
        };
        if loaded.tree.nodes[id].is_dir() {
            loaded.expand_or_descend();
            return;
        }
        let rel_path = loaded.tree.nodes[id].rel_path.clone();
        self.open_reader(self.root.join(rel_path));
    }

    /// Replace the loaded tree with a full-screen reader over `path`, moving the
    /// boxed tree state into the reader so exiting restores it whole.
    fn open_reader(&mut self, path: PathBuf) {
        let Screen::Loaded(loaded) = std::mem::replace(&mut self.screen, Screen::Loading) else {
            return; // unreachable: only called from the loaded screen
        };
        let reader = Reader::open(loaded, path);
        self.screen = Screen::Reader(Box::new(reader));
    }

    /// Close the reader, restoring the tree it was holding.
    fn close_reader(&mut self) {
        if let Screen::Reader(reader) = std::mem::replace(&mut self.screen, Screen::Loading) {
            self.screen = Screen::Loaded(reader.loaded);
        }
    }

    /// Take a pending external handoff (`$EDITOR`/`$PAGER`) requested from inside
    /// the reader, for the event loop to run while the TUI is suspended.
    pub fn take_reader_handoff(&mut self) -> Option<Handoff> {
        match &mut self.screen {
            Screen::Reader(reader) => reader.pending_handoff.take(),
            _ => None,
        }
    }

    /// Shift+Enter / `e` on the selection: queue the selected file to edit in the
    /// user's editor. A no-op on directories.
    fn edit_selected(&mut self) {
        if let Some(path) = self.selected_file_path() {
            self.pending_edit = Some(path);
        }
    }

    /// The absolute path of the selected node when it is a file, else `None`
    /// (no side effects).
    fn selected_file_path(&self) -> Option<PathBuf> {
        let Screen::Loaded(loaded) = &self.screen else {
            return None;
        };
        let id = loaded.selected_id()?;
        if loaded.tree.nodes[id].is_dir() {
            return None;
        }
        let rel_path = loaded.tree.nodes[id].rel_path.clone();
        Some(self.root.join(rel_path))
    }
}

impl Loaded {
    fn new(tree: Tree, duration: Duration) -> Self {
        Self {
            tree,
            visible: Vec::new(),
            table_state: TableState::default(),
            viewport_rows: 1,
            duration,
            show_preview: true,
            split_share: crate::ui::DEFAULT_SPLIT_SHARE,
            split_drag: None,
            preview_for: None,
            preview: Preview::default(),
            preview_stale: false,
            focus: Focus::Tree,
            panes: PaneRects::default(),
            filter: String::new(),
            hide_zeros: false,
            excluded: HashSet::new(),
            included: HashSet::new(),
            exclude_boundaries: HashSet::new(),
            include_boundaries: HashSet::new(),
            active_lens: Lens::Code,
            sort_key: Lens::Code.default_sub_key(),
            sort_dir: SortDir::Desc,
            inaccurate: false,
            hidden: Hidden::default(),
            facet_chips: Vec::new(),
            rebuild_rev: 0,
            row_cache: None,
            code: Layer::NotComputed,
            churn: Layer::NotComputed,
            status: Layer::NotComputed,
        }
    }

    /// The id of the currently selected node, if any.
    pub fn selected_id(&self) -> Option<NodeId> {
        self.table_state
            .selected()
            .and_then(|i| self.visible.get(i).copied())
    }

    /// Load the preview for the current selection if it isn't already cached.
    ///
    /// Called from the event loop's debounce arm (via `App::refresh_preview`)
    /// and on enabling the pane — never from the renderer — so the bounded file
    /// read and the tree-sitter parse stay off the navigation frames.
    pub fn ensure_preview(&mut self, root: &Path) {
        let id = self.selected_id();
        let key = id.map(|id| self.tree.nodes[id].rel_path.clone());
        if !self.preview_stale && key == self.preview_for {
            return;
        }
        // Same file, rebuilt because its content changed — as opposed to the
        // selection having moved to a different one. The two want opposite
        // scroll behavior, and only this comparison can tell them apart.
        let same_file = self.preview_stale && key == self.preview_for;
        self.preview_stale = false;
        self.preview_for = key;
        // A fresh `Preview` also resets scroll state for the new content.
        let mut next = match id {
            None => Preview::default(),
            Some(id) if self.tree.nodes[id].is_dir() => {
                Preview::note(format!("{} — directory", self.display_name(id)))
            }
            Some(id) => {
                let path = root.join(&self.tree.nodes[id].rel_path);
                crate::ui::preview::load(&path)
            }
        };
        // ...which is wrong when the file merely changed under a stationary
        // selection: a tailed log would snap back to line one on every append,
        // and a PDF back to page one.
        if same_file {
            next.state.adopt_position(&self.preview.state);
        }
        self.preview = next;
    }

    /// Mark the preview stale when the file it was built from has changed on
    /// disk.
    ///
    /// This is the only place a *stationary* selection can notice new content.
    /// The watcher's signal is a bare "something under the root changed" and
    /// `ensure_preview` keys on identity, not freshness, so without this an
    /// in-place edit is invisible to the pane until the selection moves away
    /// and back — the defect this exists to close.
    ///
    /// One `stat` per call, on the event-loop thread. `ui::preview::load`
    /// already blocks that thread on I/O so this is consistent, but note it now
    /// happens on *every* filesystem event rather than only on selection
    /// moves — a hung network mount is felt sooner than it used to be.
    fn mark_preview_stale_if_changed(&mut self, root: &Path) {
        // Only a real document has content a stamp can describe. A note-only
        // preview — a directory, an unreadable file — must be skipped, and a
        // directory is the case that bites: `stat` succeeds on one, so
        // comparing it against the note's absent stamp would report "changed"
        // on every single event. Notes are refreshed by `reload` instead, which
        // fires exactly when their text (the chained display name) can change.
        if self.preview.doc.is_none() {
            return;
        }
        let Some(rel) = &self.preview_for else {
            return;
        };
        if Stamp::of(&root.join(rel)) != self.preview.stamp {
            self.preview_stale = true;
        }
    }

    /// The value of `key` for node `id`, reading the node fields or the relevant
    /// cached layer (zero until that layer is `Ready`).
    ///
    /// The code keys read the layer through [`Loaded::hidden`]: every column
    /// drops lines with a hidden role, and `lines` also drops the hidden
    /// kinds (comments, blanks) — whose own columns keep showing them. Share,
    /// sort, zero-hiding and exclusion all read through here, so they follow.
    pub fn value(&self, key: SubKey, id: NodeId) -> u128 {
        let code = || {
            self.code_at(id)
                .map_or_else(Counts::default, |c| c.visible(self.hidden.roles()))
        };
        match key {
            SubKey::Bytes => self.tree.nodes[id].bytes as u128,
            SubKey::Files => self.tree.nodes[id].files as u128,
            SubKey::Name => 0,
            SubKey::Lines => self.hidden.counted(code()) as u128,
            SubKey::Code => code().code as u128,
            SubKey::Comments => code().comments as u128,
            SubKey::Docs => code().docs as u128,
            SubKey::Docstrings => code().docstrings as u128,
            SubKey::Blanks => code().blanks as u128,
            SubKey::Added => self.churn_at(id).map_or(0, |c| c.added) as u128,
            SubKey::Deleted => self.churn_at(id).map_or(0, |c| c.deleted) as u128,
            SubKey::Churn => self.churn_at(id).map_or(0, |c| c.churn()) as u128,
            SubKey::Commits => self.churn_at(id).map_or(0, |c| c.commits) as u128,
            SubKey::StatusAdded => self.status_at(id).map_or(0, |s| s.added) as u128,
            SubKey::StatusModified => self.status_at(id).map_or(0, |s| s.modified) as u128,
            SubKey::StatusDeleted => self.status_at(id).map_or(0, |s| s.deleted) as u128,
            SubKey::StatusTotal => self.status_at(id).map_or(0, |s| s.total()) as u128,
        }
    }

    /// Hide or show a line facet (code lens only, where its chips and figures
    /// are). Only the view moves: the values re-read the
    /// cached layer, so the rows re-sort and rebuild and nothing recomputes.
    fn toggle_facet(&mut self, facet: Facet) {
        if self.active_lens != Lens::Code {
            return;
        }
        self.hidden.toggle(facet);
        self.apply_sort();
    }

    /// The facet chip under a screen cell, if any.
    fn facet_chip_at(&self, col: u16, row: u16) -> Option<Facet> {
        self.facet_chips
            .iter()
            .find(|(rect, _)| contains(*rect, col, row))
            .map(|&(_, facet)| facet)
    }

    /// The active lens's headline value for node `id` (the bar / zero-test value).
    pub fn primary_value(&self, id: NodeId) -> u128 {
        self.effective_value(self.active_lens.primary().key, id)
    }

    /// The value of `key` for node `id` with excluded subtrees subtracted and
    /// re-included exceptions added back.
    ///
    /// Aggregation is a pure bottom-up sum, so an excluded subtree's
    /// contribution to `id` equals that subtree root's stored value. Because
    /// exclusion and inclusion boundaries strictly alternate down any path,
    /// subtracting each `exclude_boundaries` subtree and adding back each
    /// `include_boundaries` subtree telescopes to exactly the included leaves —
    /// no re-aggregation and no retained per-file maps. A boundary nested inside
    /// another makes the running subtotal dip below zero mid-sum (an excluded
    /// directory's value is subtracted before its re-included child is added),
    /// so we accumulate signed and clamp only at the end. An *excluded* `id`'s
    /// own row still shows its full total (it's only dimmed).
    pub fn effective_value(&self, key: SubKey, id: NodeId) -> u128 {
        if self.is_excluded(id) {
            return self.value(key, id);
        }
        // A chain's segments all hold the same value, and its tail is the one
        // `is_excluded` just answered for: only boundaries below it still count.
        let id = self.chain_tail(id);
        let mut total = self.value(key, id) as i128;
        for &boundary in &self.exclude_boundaries {
            if self.is_ancestor(id, boundary) {
                total -= self.value(key, boundary) as i128;
            }
        }
        for &boundary in &self.include_boundaries {
            if self.is_ancestor(id, boundary) {
                total += self.value(key, boundary) as i128;
            }
        }
        total.max(0) as u128
    }

    /// Whether `id` is effectively excluded: the nearest exclusion/inclusion
    /// boundary on the path from `id` up to the root is an exclusion (with no
    /// boundary at all, the default is included). Drives the dimmed/struck-
    /// through styling of the subtree.
    ///
    /// A chained row (`a/b/c`) answers for its tail, which holds everything the
    /// row counts: a marker on any segment decides the whole row.
    pub fn is_excluded(&self, id: NodeId) -> bool {
        if self.exclude_boundaries.is_empty() && self.include_boundaries.is_empty() {
            return false;
        }
        let mut cur = Some(self.chain_tail(id));
        while let Some(node) = cur {
            if self.exclude_boundaries.contains(&node) {
                return true;
            }
            if self.include_boundaries.contains(&node) {
                return false;
            }
            cur = self.tree.nodes[node].parent;
        }
        false
    }

    /// The last segment of the chained row `id` belongs to, or `id` itself when
    /// it is not chained. The root never is: it has no row, so it must not
    /// answer for a sole top-level directory.
    fn chain_tail(&self, id: NodeId) -> NodeId {
        if id == self.tree.root {
            id
        } else {
            model::view::segment_tail(&self.tree, id)
        }
    }

    /// Drop the explicit markers on every segment of the row headed by `id`, so
    /// none of them is left behind to override the row's next state.
    fn clear_markers(&mut self, id: NodeId) {
        let mut segment = self.chain_tail(id);
        loop {
            let node = &self.tree.nodes[segment];
            self.excluded.remove(&node.rel_path);
            self.included.remove(&node.rel_path);
            match node.parent {
                Some(parent) if segment != id => segment = parent,
                _ => break,
            }
        }
    }

    /// Whether `ancestor` is a strict ancestor of `descendant`.
    fn is_ancestor(&self, ancestor: NodeId, descendant: NodeId) -> bool {
        let mut cur = self.tree.nodes[descendant].parent;
        while let Some(node) = cur {
            if node == ancestor {
                return true;
            }
            cur = self.tree.nodes[node].parent;
        }
        false
    }

    /// The effective exclusion state at `start` (walk up, nearest resolved
    /// marker wins; default included), evaluated against explicit resolved
    /// marker id-sets. Used by [`Loaded::refresh_exclusion`] to classify each
    /// marker as a real boundary or a redundant no-op.
    fn resolved_excluded(
        &self,
        start: Option<NodeId>,
        excluded: &HashSet<NodeId>,
        included: &HashSet<NodeId>,
    ) -> bool {
        let mut cur = start;
        while let Some(node) = cur {
            if excluded.contains(&node) {
                return true;
            }
            if included.contains(&node) {
                return false;
            }
            cur = self.tree.nodes[node].parent;
        }
        false
    }

    /// Recompute the boundary caches from the `excluded`/`included` rel-paths
    /// against the current arena: resolve each path to its id (dropping any not
    /// in this walk), then keep only the markers that actually flip the
    /// inherited state — an excluded node under an included parent, or an
    /// included node under an excluded parent. Redundant markers are ignored
    /// (they stay in the path sets so they survive rescans, but contribute
    /// nothing). Call after mutating `excluded`/`included` or swapping the tree.
    fn refresh_exclusion(&mut self) {
        let excluded_ids: HashSet<NodeId> = self
            .excluded
            .iter()
            .filter_map(|path| self.tree.index.get(path).copied())
            .collect();
        let included_ids: HashSet<NodeId> = self
            .included
            .iter()
            .filter_map(|path| self.tree.index.get(path).copied())
            .collect();
        self.exclude_boundaries = excluded_ids
            .iter()
            .copied()
            .filter(|&id| {
                !self.resolved_excluded(self.tree.nodes[id].parent, &excluded_ids, &included_ids)
            })
            .collect();
        self.include_boundaries = included_ids
            .iter()
            .copied()
            .filter(|&id| {
                self.resolved_excluded(self.tree.nodes[id].parent, &excluded_ids, &included_ids)
            })
            .collect();
    }

    /// The concatenated display name for a row (a chain of sole sub-directories,
    /// e.g. `src/main/java`); just the node's own name otherwise.
    pub fn display_name(&self, id: NodeId) -> String {
        model::view::row_name(&self.tree, id)
    }

    /// A row's indentation level, counted in displayed ancestors so a chained
    /// child sits one level under its concatenated row.
    pub fn display_depth(&self, id: NodeId) -> usize {
        model::view::display_depth(&self.tree, id)
    }

    /// The code layer entry for a node, if the code layer is computed.
    pub fn code_at(&self, id: NodeId) -> Option<&CodeData> {
        self.code.ready().map(|values| &values[id])
    }

    /// The churn layer entry for a node, if the churn layer is computed.
    pub fn churn_at(&self, id: NodeId) -> Option<&ChurnData> {
        self.churn.ready().map(|values| &values[id])
    }

    /// The status layer entry for a node, if the status layer is computed.
    pub fn status_at(&self, id: NodeId) -> Option<&StatusData> {
        self.status.ready().map(|values| &values[id])
    }

    /// Whether any lens layer is still being computed (keeps the spinner alive).
    pub fn any_computing(&self) -> bool {
        self.code.is_computing() || self.churn.is_computing() || self.status.is_computing()
    }

    /// Whether the active lens's layer is still being computed.
    pub fn active_computing(&self) -> bool {
        match self.active_lens {
            Lens::Code => self.code.is_computing(),
            Lens::Churn => self.churn.is_computing(),
            Lens::Status => self.status.is_computing(),
            Lens::Size => false,
        }
    }

    fn layer_not_computed(&self, lens: Lens) -> bool {
        match lens {
            Lens::Code => matches!(self.code, Layer::NotComputed),
            Lens::Churn => matches!(self.churn, Layer::NotComputed),
            Lens::Status => matches!(self.status, Layer::NotComputed),
            Lens::Size => false,
        }
    }

    fn mark_computing(&mut self, lens: Lens) {
        match lens {
            Lens::Code => self.code = Layer::Computing,
            Lens::Churn => self.churn = Layer::Computing,
            Lens::Status => self.status = Layer::Computing,
            Lens::Size => {}
        }
    }

    fn apply_layer(&mut self, result: LayerResult) {
        let lens = result.lens();
        match result {
            LayerResult::Code { files, inaccurate } => {
                self.code = Layer::Ready(model::aggregate_code(&self.tree, &files));
                self.inaccurate = inaccurate;
            }
            LayerResult::Churn(files) => {
                self.churn = Layer::Ready(model::aggregate(&self.tree, &files));
            }
            LayerResult::Status(files) => {
                self.status = Layer::Ready(model::aggregate(&self.tree, &files));
            }
        }
        // Re-sort if the data we just got drives the current view.
        if lens == self.active_lens {
            self.apply_sort();
        }
    }

    fn set_lens(&mut self, lens: Lens) {
        self.active_lens = lens;
        self.sort_key = lens.default_sub_key();
        self.apply_sort();
    }

    /// Whether `other` has the same paths and per-node sizes as the current
    /// tree — i.e. nothing the walk can see has changed.
    ///
    /// Deliberately *not* an mtime comparison, though the walk already stats
    /// every file and could supply one. This gate decides whether to rebuild the
    /// arena and reset all three metric layers, so widening it would make a bare
    /// `touch` anywhere in the tree re-run the code, churn and status
    /// collectors. Content freshness for the one file on screen is a much
    /// cheaper question, answered separately by
    /// `mark_preview_stale_if_changed`.
    fn same_skeleton(&self, other: &Tree) -> bool {
        if self.tree.nodes.len() != other.nodes.len() || self.tree.index.len() != other.index.len()
        {
            return false;
        }
        self.tree.index.iter().all(|(path, &id)| {
            other
                .index
                .get(path)
                .is_some_and(|&oid| other.nodes[oid].bytes == self.tree.nodes[id].bytes)
        })
    }

    /// Swap in a freshly-walked `tree`, preserving expansion and selection by
    /// path (node ids are not stable across walks) and invalidating the cached
    /// metric layers.
    fn reload(&mut self, tree: Tree, duration: Duration) {
        let expanded: HashSet<PathBuf> = self
            .tree
            .nodes
            .iter()
            .filter(|n| n.is_dir() && n.expanded)
            .map(|n| n.rel_path.clone())
            .collect();
        let selected_path = self
            .selected_id()
            .map(|id| self.tree.nodes[id].rel_path.clone());

        // A note-only preview (a directory, an unreadable file) is a `format!`
        // over the *chained* display name — `src/main/java` — so adding a file
        // under `src/main` breaks the chain and the note goes wrong. Nothing
        // downstream can notice that, since `mark_preview_stale_if_changed`
        // skips notes, so a structural rescan drops it here. Drop the content
        // along with the key: leaving it would paint a name that no longer
        // exists in the tree until the debounce comes round. Rebuilding is a
        // `format!`. A real document is left alone.
        if self.preview.doc.is_none() {
            self.preview_for = None;
            self.preview = Preview::default();
        }

        self.tree = tree;
        self.duration = duration;
        self.inaccurate = false;
        self.code = Layer::NotComputed;
        self.churn = Layer::NotComputed;
        self.status = Layer::NotComputed;

        // Re-apply expansion (the root is already expanded by build_skeleton).
        for node in &mut self.tree.nodes {
            if node.is_dir() && expanded.contains(&node.rel_path) {
                node.expanded = true;
            }
        }

        // Re-resolve exclusion roots against the new arena (paths persist).
        self.refresh_exclusion();

        self.apply_sort(); // rebuilds the visible list

        // Restore the selection on the same path when it still exists.
        if let Some(path) = selected_path
            && let Some(&id) = self.tree.index.get(&path)
            && let Some(pos) = self.visible.iter().position(|&n| n == id)
        {
            self.table_state.select(Some(pos));
        }
    }

    /// Re-order siblings by the current sort key/direction, then rebuild the
    /// visible list.
    fn apply_sort(&mut self) {
        if self.sort_key == SubKey::Name {
            model::view::sort_by_name(&mut self.tree, self.sort_dir);
        } else {
            let values: Vec<u128> = (0..self.tree.nodes.len())
                .map(|id| self.effective_value(self.sort_key, id))
                .collect();
            model::view::sort_by_values(&mut self.tree, &values, self.sort_dir);
        }
        self.rebuild();
    }

    /// Recompute the visible list (honoring filter + declutter), keeping the
    /// selection on the same node when possible.
    fn rebuild(&mut self) {
        // Content is changing: invalidate the cached table rows (the renderer
        // keys its row cache on this counter).
        self.rebuild_rev = self.rebuild_rev.wrapping_add(1);
        let previous_id = self.selected_id();
        let previous_index = self.table_state.selected();
        let mut visible = if self.filter.is_empty() {
            model::view::flatten_visible(&self.tree)
        } else {
            model::view::flatten_filtered(&self.tree, &self.filter)
        };
        if self.hide_zeros {
            visible.retain(|&id| self.primary_value(id) > 0);
        }
        self.visible = visible;
        if self.visible.is_empty() {
            self.table_state.select(None);
            return;
        }
        let index = previous_id
            .and_then(|id| self.visible.iter().position(|&n| n == id))
            .or(previous_index)
            .unwrap_or(0)
            .min(self.visible.len() - 1);
        self.table_state.select(Some(index));
    }

    fn handle(&mut self, action: Action) {
        // When the preview pane is focused, navigation scrolls it instead of
        // the tree; unhandled actions fall through to the tree below.
        if self.focus == Focus::Preview && self.handle_preview_action(action) {
            return;
        }
        match action {
            Action::Down => self.move_by(1),
            Action::Up => self.move_by(-1),
            Action::First => self.move_to(0),
            Action::Last => self.move_to(self.visible.len().saturating_sub(1)),
            Action::PageDown => self.move_by(self.viewport_rows.max(1) as i64),
            Action::PageUp => self.move_by(-(self.viewport_rows.max(1) as i64)),
            Action::Expand => self.expand_or_descend(),
            Action::Collapse => self.collapse_or_parent(),
            Action::Toggle => self.toggle(),
            Action::ExpandAll => self.set_all_expanded(true),
            Action::CollapseAll => self.collapse_all(),
            Action::CycleSort => {
                self.sort_key = self.active_lens.next_sub_key(self.sort_key);
                self.apply_sort();
            }
            Action::ReverseSort => {
                self.sort_dir = self.sort_dir.flip();
                self.apply_sort();
            }
            Action::ToggleZeros => {
                self.hide_zeros = !self.hide_zeros;
                self.rebuild();
            }
            Action::ToggleFacet(facet) => self.toggle_facet(facet),
            Action::ToggleExclude => {
                if let Some(id) = self.selected_id() {
                    let path = self.tree.nodes[id].rel_path.clone();
                    // Flip the row's *effective* state. We only keep an explicit
                    // marker when it overrides what the node would otherwise
                    // inherit; when the target state already matches the parent,
                    // clearing both markers is enough (e.g. re-including a file
                    // whose directory is not excluded restores the plain
                    // default, and re-excluding it needs no marker either).
                    let want_excluded = !self.is_excluded(id);
                    let parent = self.tree.nodes[id].parent;
                    let inherited_excluded = parent.is_some_and(|p| self.is_excluded(p));
                    self.clear_markers(id);
                    if want_excluded != inherited_excluded {
                        if want_excluded {
                            self.excluded.insert(path);
                        } else {
                            self.included.insert(path);
                        }
                    }
                    self.refresh_exclusion();
                    self.apply_sort();
                }
            }
            _ => {}
        }
    }

    /// Route a navigation action to the focused preview pane. Returns whether it
    /// was consumed (movement keys scroll the preview; anything else falls
    /// through to the tree).
    fn handle_preview_action(&mut self, action: Action) -> bool {
        let state = &mut self.preview.state;
        match action {
            Action::Down => state.scroll_down(1),
            Action::Up => state.scroll_up(1),
            Action::PageDown => state.page_down(),
            Action::PageUp => state.page_up(),
            Action::First => state.scroll_to_top(),
            Action::Last => {
                let rows = self.preview.doc.as_ref().map_or(0, |d| d.row_count());
                self.preview.state.scroll_down(rows as u32);
            }
            // The read-only view has no horizontal pan; swallow these so a
            // preview-focused Collapse/Expand never drives the tree instead.
            Action::Collapse | Action::Expand => {}
            _ => return false,
        }
        true
    }

    fn move_by(&mut self, delta: i64) {
        if self.visible.is_empty() {
            return;
        }
        let last = self.visible.len() as i64 - 1;
        let current = self.table_state.selected().unwrap_or(0) as i64;
        let next = (current + delta).clamp(0, last);
        self.table_state.select(Some(next as usize));
    }

    fn move_to(&mut self, index: usize) {
        if self.visible.is_empty() {
            return;
        }
        self.table_state
            .select(Some(index.min(self.visible.len() - 1)));
    }

    /// Map a screen `row` to a visible-list index, or `None` if it lands on the
    /// border/header/blank rows. Data rows begin at `panes.tree.y + 2` (the top
    /// border + the header) and span `viewport_rows`; the scroll offset comes
    /// from ratatui's `table_state` (read-only — the table still owns scroll).
    fn row_at(&self, row: u16) -> Option<usize> {
        let first = self.panes.tree.y.saturating_add(2);
        if row < first {
            return None; // border or header
        }
        let in_view = (row - first) as usize;
        if in_view >= self.viewport_rows {
            return None; // below the last drawn data row
        }
        let index = self.table_state.offset() + in_view;
        (index < self.visible.len()).then_some(index)
    }

    fn expand_or_descend(&mut self) {
        let Some(id) = self.selected_id() else {
            return;
        };
        if !self.tree.nodes[id].is_dir() {
            return;
        }
        if !self.tree.nodes[id].expanded {
            self.tree.nodes[id].expanded = true;
            self.rebuild();
        } else {
            // Descend into the chain's tail children, not the head's.
            let tail = model::view::segment_tail(&self.tree, id);
            if let Some(&first) = self.tree.nodes[tail].children.first()
                && let Some(pos) = self.visible.iter().position(|&n| n == first)
            {
                self.table_state.select(Some(pos));
            }
        }
    }

    fn collapse_or_parent(&mut self) {
        let Some(id) = self.selected_id() else {
            return;
        };
        if self.tree.nodes[id].is_dir() && self.tree.nodes[id].expanded {
            self.tree.nodes[id].expanded = false;
            self.rebuild();
        } else if let Some(parent) = self.tree.nodes[id].parent {
            // Jump to the row that owns the parent — the head of its chain, which
            // may be several path segments up from the raw parent node.
            let target = model::view::segment_head(&self.tree, parent);
            if target != self.tree.root
                && let Some(pos) = self.visible.iter().position(|&n| n == target)
            {
                self.table_state.select(Some(pos));
            }
        }
    }

    fn toggle(&mut self) {
        let Some(id) = self.selected_id() else {
            return;
        };
        if self.tree.nodes[id].is_dir() {
            self.tree.nodes[id].expanded = !self.tree.nodes[id].expanded;
            self.rebuild();
        }
    }

    fn set_all_expanded(&mut self, expanded: bool) {
        for node in &mut self.tree.nodes {
            if node.kind == NodeKind::Dir {
                node.expanded = expanded;
            }
        }
        self.tree.nodes[self.tree.root].expanded = true;
        self.rebuild();
    }

    fn collapse_all(&mut self) {
        let root = self.tree.root;
        for (id, node) in self.tree.nodes.iter_mut().enumerate() {
            if node.kind == NodeKind::Dir {
                node.expanded = id == root;
            }
        }
        self.rebuild();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::Action;
    use crate::collect::LayerResult;
    use crate::model::{CodeData, build_skeleton};
    use std::collections::HashMap;
    use std::path::PathBuf;

    /// The Kitty flush must find nothing to draw while the help overlay is up:
    /// a placement sits above the cell buffer, so it would cover the popup.
    #[cfg(feature = "raster")]
    #[test]
    fn the_help_overlay_hides_the_active_file_view() {
        use crate::ui::fileview::{FileDoc, Limits};

        let mut app = sample_app();
        let Screen::Loaded(loaded) = &mut app.screen else {
            unreachable!("sample_app is loaded")
        };
        let src = b"fn main() {}\n";
        loaded.preview = crate::ui::preview::Preview::from_doc(FileDoc::prepare(
            Path::new("main.rs"),
            src,
            src.len() as u64,
            &Limits::default(),
        ));
        assert!(app.active_file_view().is_some());

        app.show_help = true;
        assert!(
            app.active_file_view().is_none(),
            "an image must be cleared while the help overlay is up"
        );
    }

    /// While the help overlay is open, the movement keys and the wheel scroll
    /// it and leave the tree behind it alone; reopening starts at the top.
    #[test]
    fn movement_keys_scroll_the_open_help_overlay() {
        let mut app = sample_app();
        let selected = app_selected(&app);
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.show_help);

        let mut expected = HelpScroll::default();
        for (code, step) in [
            (KeyCode::Char('j'), 1),
            (KeyCode::Down, 1),
            (KeyCode::Up, -1),
        ] {
            app.handle_key(key(code));
            expected.scroll_by(step);
            assert_eq!(app.help_scroll, expected, "{code:?}");
        }
        app.handle_key(key(KeyCode::PageDown));
        expected.page_by(1);
        assert_eq!(app.help_scroll, expected);
        app.handle_key(key(KeyCode::Char('k')));
        expected.scroll_by(-1);
        assert_eq!(app.help_scroll, expected);
        app.handle_scroll(0, 0, 1);
        expected.scroll_by(1);
        assert_eq!(app.help_scroll, expected);
        assert_ne!(app.help_scroll, HelpScroll::default());
        assert_eq!(app_selected(&app), selected, "the tree must not move");

        app.handle_key(key(KeyCode::Esc));
        assert!(!app.show_help);
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.help_scroll, HelpScroll::default());
    }

    fn app_selected(app: &App) -> Option<NodeId> {
        let Screen::Loaded(loaded) = &app.screen else {
            unreachable!("sample_app is loaded")
        };
        loaded.selected_id()
    }

    /// A real directory under the system temp dir, removed on drop.
    ///
    /// Every other fixture here roots at `/proj`, which does not exist — fine
    /// for tree logic, but it makes `Stamp::of` answer `None` for everything,
    /// so a stamp comparison against it is vacuously true. Anything asserting
    /// on freshness needs a filesystem that actually answers.
    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tree-tui-test-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("src")).expect("create the temp root");
            let root = Self(dir);
            root.write("README.md", "# readme\n");
            root.write("src/main.rs", "fn main() {}\n");
            root
        }

        fn write(&self, rel: &str, body: &str) {
            std::fs::write(self.0.join(rel), body).expect("write a fixture file");
        }

        /// An app over this root, with the same shape as [`sample_app`].
        fn app(&self) -> App {
            let mut app = App::new(self.0.clone(), "proj".into());
            app.on_scan(ScanOutcome {
                tree: self.tree(),
                duration: Duration::ZERO,
                repo: false,
                head: None,
            });
            app.pending_compute = None;
            set_panes(&mut app);
            app
        }

        /// A walk of this root, as the scanner would report it.
        fn tree(&self) -> Tree {
            let files = vec![
                (
                    PathBuf::from("README.md"),
                    std::fs::metadata(self.0.join("README.md")).unwrap().len(),
                ),
                (
                    PathBuf::from("src/main.rs"),
                    std::fs::metadata(self.0.join("src/main.rs")).unwrap().len(),
                ),
            ];
            build_skeleton(&files, &[PathBuf::from("src")], "proj".into())
        }

        fn rescan(&self, app: &mut App) {
            app.on_rescan(ScanOutcome {
                tree: self.tree(),
                duration: Duration::ZERO,
                repo: false,
                head: None,
            });
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn is_stale(app: &App) -> bool {
        let Screen::Loaded(loaded) = &app.screen else {
            unreachable!("loaded")
        };
        loaded.preview_stale
    }

    /// A loaded app for `/proj` with `src/main.rs` and a top-level `README.md`.
    fn sample_app() -> App {
        let files = vec![
            (PathBuf::from("src/main.rs"), 1000),
            (PathBuf::from("README.md"), 200),
        ];
        let dirs = vec![PathBuf::from("src")];
        let tree = build_skeleton(&files, &dirs, "proj".into());
        let mut app = App::new(PathBuf::from("/proj"), "proj".into());
        app.on_scan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        // Simulate the event loop draining the initial code request.
        app.pending_compute = None;
        app
    }

    /// A loaded app whose tree contains the sole-subdirectory chain
    /// `a/b/c/deep.rs` plus a top-level `top.rs`.
    fn chained_app() -> App {
        let files = vec![
            (PathBuf::from("a/b/c/deep.rs"), 1000),
            (PathBuf::from("top.rs"), 10),
        ];
        let dirs = vec![
            PathBuf::from("a"),
            PathBuf::from("a/b"),
            PathBuf::from("a/b/c"),
        ];
        let tree = build_skeleton(&files, &dirs, "proj".into());
        let mut app = App::new(PathBuf::from("/proj"), "proj".into());
        app.on_scan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        app.pending_compute = None;
        app
    }

    fn select(app: &mut App, name: &str) {
        let Screen::Loaded(loaded) = &mut app.screen else {
            panic!("expected a loaded screen");
        };
        let index = loaded
            .visible
            .iter()
            .position(|&id| loaded.tree.nodes[id].name == name)
            .unwrap_or_else(|| panic!("{name} is not visible"));
        loaded.table_state.select(Some(index));
    }

    fn is_visible(app: &App, name: &str) -> bool {
        let Screen::Loaded(loaded) = &app.screen else {
            return false;
        };
        loaded
            .visible
            .iter()
            .any(|&id| loaded.tree.nodes[id].name == name)
    }

    fn active_lens(app: &App) -> Lens {
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        loaded.active_lens
    }

    /// Give the loaded screen a tree pane on the left and a preview on the
    /// right, with the divider on the preview's left edge. The panes are set a
    /// gap apart (unlike the real layout, where they abut) so the hit tests can
    /// also exercise a point belonging to neither.
    fn set_panes(app: &mut App) {
        if let Screen::Loaded(loaded) = &mut app.screen {
            loaded.panes = test_panes();
        }
    }

    fn test_panes() -> PaneRects {
        PaneRects {
            body: Rect::new(0, 0, 120, 20),
            tree: Rect::new(0, 0, 40, 20),
            preview: Some(Rect::new(80, 0, 40, 20)),
            divider: Some(Rect::new(79, 0, 2, 20)),
        }
    }

    /// Pane rects as the renderer would actually lay them out for the default
    /// split: abutting, with the seam straddling their shared edge. The drag
    /// tests need this rather than [`test_panes`], whose deliberate gap would
    /// otherwise disagree with the width `split_share` renders.
    const LAID_OUT_BODY: u16 = 120;

    fn set_laid_out_panes(app: &mut App) {
        let Screen::Loaded(loaded) = &mut app.screen else {
            panic!("not loaded")
        };
        let body = Rect::new(0, 0, LAID_OUT_BODY, 20);
        let width = crate::ui::preview_width(body.width, loaded.split_share);
        let edge = body.right() - width;
        loaded.panes = PaneRects {
            body,
            tree: Rect::new(0, 0, edge, 20),
            preview: Some(Rect::new(edge, 0, width, 20)),
            divider: Some(Rect::new(edge - 1, 0, 2, 20)),
        };
    }

    /// The column of the preview's left edge in [`set_laid_out_panes`] — the
    /// seam's right half, and what a drag anchors to.
    fn laid_out_edge(app: &App) -> u16 {
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded")
        };
        loaded.panes.preview.expect("preview recorded").x
    }

    fn split_share(app: &App) -> u16 {
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded")
        };
        loaded.split_share
    }

    /// The preview width the recorded body would render at the current share.
    fn preview_cols(app: &App) -> u16 {
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded")
        };
        crate::ui::preview_width(loaded.panes.body.width, loaded.split_share)
    }

    fn show_preview(app: &App) -> bool {
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded")
        };
        loaded.show_preview
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Set the visible-rows count the renderer normally records each frame, so
    /// `row_at` accepts clicks below the first data row in unit tests.
    fn set_viewport(app: &mut App, rows: usize) {
        if let Screen::Loaded(loaded) = &mut app.screen {
            loaded.viewport_rows = rows;
        }
    }

    fn focus(app: &App) -> Focus {
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        loaded.focus
    }

    fn selected_index(app: &App) -> usize {
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        loaded.table_state.selected().unwrap()
    }

    fn rebuild_rev(app: &App) -> u64 {
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        loaded.rebuild_rev
    }

    /// The root node's effective value for `key` (totals after exclusions).
    fn root_effective(app: &App, key: SubKey) -> u128 {
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        loaded.effective_value(key, loaded.tree.root)
    }

    /// Whether the node named `name` is currently marked excluded.
    fn is_excluded(app: &App, name: &str) -> bool {
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        let id = loaded
            .tree
            .nodes
            .iter()
            .position(|n| n.name == name)
            .unwrap_or_else(|| panic!("no node named {name}"));
        loaded.is_excluded(id)
    }

    #[test]
    fn excluding_a_directory_subtracts_its_subtree_from_totals() {
        // /proj = src/main.rs (1000 bytes) + README.md (200 bytes) → 1200, 2 files.
        let mut app = sample_app();
        assert_eq!(root_effective(&app, SubKey::Bytes), 1200);
        assert_eq!(root_effective(&app, SubKey::Files), 2);

        // Excluding src drops its subtree (main.rs) from the root totals, and the
        // whole subtree reads as excluded for styling.
        select(&mut app, "src");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 200);
        assert_eq!(root_effective(&app, SubKey::Files), 1);
        assert!(is_excluded(&app, "src"));
        assert!(is_excluded(&app, "main.rs"), "subtree inherits exclusion");
        assert!(!is_excluded(&app, "README.md"));

        // Re-toggling restores the full totals.
        select(&mut app, "src");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 1200);
        assert_eq!(root_effective(&app, SubKey::Files), 2);
        assert!(!is_excluded(&app, "src"));
    }

    /// A loaded app with two files under `src` plus a top-level README, for
    /// exercising re-inclusion exceptions carved out of an excluded directory.
    /// `/proj` = src/main.rs (1000) + src/lib.rs (500) + README.md (200).
    fn exclusion_app() -> App {
        let files = vec![
            (PathBuf::from("src/main.rs"), 1000),
            (PathBuf::from("src/lib.rs"), 500),
            (PathBuf::from("README.md"), 200),
        ];
        let dirs = vec![PathBuf::from("src")];
        let tree = build_skeleton(&files, &dirs, "proj".into());
        let mut app = App::new(PathBuf::from("/proj"), "proj".into());
        app.on_scan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        app.pending_compute = None;
        app
    }

    #[test]
    fn re_including_a_file_keeps_only_that_exception_out_of_the_exclusion() {
        let mut app = exclusion_app();
        assert_eq!(root_effective(&app, SubKey::Bytes), 1700);
        assert_eq!(root_effective(&app, SubKey::Files), 3);

        // Exclude the whole src directory: only README.md is left counted.
        select(&mut app, "src");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 200);
        assert_eq!(root_effective(&app, SubKey::Files), 1);

        // Re-include main.rs as an exception. src stays excluded (lib.rs with
        // it), but main.rs counts again: 200 + 1000 bytes across 2 files.
        app.update(Action::Expand); // reveal main.rs / lib.rs under src
        select(&mut app, "main.rs");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 1200);
        assert_eq!(root_effective(&app, SubKey::Files), 2);
        assert!(is_excluded(&app, "src"), "the directory stays excluded");
        assert!(is_excluded(&app, "lib.rs"), "siblings stay excluded");
        assert!(
            !is_excluded(&app, "main.rs"),
            "only the exception is included"
        );

        // Toggling main.rs again folds it back under src's exclusion.
        select(&mut app, "main.rs");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 200);
        assert_eq!(root_effective(&app, SubKey::Files), 1);
        assert!(is_excluded(&app, "main.rs"));
    }

    /// Re-walk `app` onto a tree of `files` (their directories are implied).
    fn rescan(app: &mut App, files: &[(&str, u64)]) {
        let files: Vec<_> = files.iter().map(|&(p, n)| (PathBuf::from(p), n)).collect();
        app.on_rescan(ScanOutcome {
            tree: build_skeleton(&files, &[], "proj".into()),
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
    }

    /// Exclude `b` while `a` still branches, then drop `a`'s own file so the two
    /// fold into one `a/b` row with the marker on its inner segment.
    fn chained_onto_a_marker() -> App {
        let mut app = sample_app();
        rescan(&mut app, &[("a/b/x.rs", 100), ("a/y.rs", 10), ("z.rs", 1)]);
        select(&mut app, "a");
        app.update(Action::Expand);
        select(&mut app, "b");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 11);
        assert!(!is_excluded(&app, "a"), "a still counts its own file");
        rescan(&mut app, &[("a/b/x.rs", 100), ("z.rs", 1)]);
        app
    }

    #[test]
    fn a_marker_inside_a_chain_excludes_the_row_and_toggles_off() {
        let mut app = chained_onto_a_marker();
        assert_eq!(root_effective(&app, SubKey::Bytes), 1);
        assert!(is_excluded(&app, "a"), "the row is headed by `a`");

        select(&mut app, "a");
        app.update(Action::ToggleExclude);
        assert!(!is_excluded(&app, "a"));
        assert!(!is_excluded(&app, "x.rs"));
        assert_eq!(root_effective(&app, SubKey::Bytes), 101);

        app.update(Action::ToggleExclude);
        assert!(is_excluded(&app, "a"));
        assert_eq!(root_effective(&app, SubKey::Bytes), 1);
    }

    #[test]
    fn an_exception_inside_a_chain_counts_once() {
        let mut app = sample_app();
        rescan(&mut app, &[("a/b/x.rs", 100), ("a/y.rs", 10), ("z.rs", 1)]);
        select(&mut app, "a");
        app.update(Action::ToggleExclude);
        app.update(Action::Expand);
        select(&mut app, "b");
        app.update(Action::ToggleExclude); // re-include b under a
        rescan(&mut app, &[("a/b/x.rs", 100), ("z.rs", 1)]);

        assert!(!is_excluded(&app, "a"));
        let a = loaded(&app).tree.index[Path::new("a")];
        assert_eq!(loaded(&app).effective_value(SubKey::Bytes, a), 100);
        assert_eq!(root_effective(&app, SubKey::Bytes), 101);
    }

    #[test]
    fn the_root_does_not_answer_for_a_sole_top_level_directory() {
        let mut app = sample_app();
        rescan(&mut app, &[("a/x.rs", 100)]);
        select(&mut app, "a");
        app.update(Action::ToggleExclude);
        assert!(is_excluded(&app, "a"));
        assert!(!is_excluded(&app, "proj"));
        assert_eq!(root_effective(&app, SubKey::Bytes), 0);
    }

    #[test]
    fn un_excluding_a_directory_folds_a_lingering_exception_back_in() {
        let mut app = exclusion_app();
        select(&mut app, "src");
        app.update(Action::ToggleExclude);
        app.update(Action::Expand);
        select(&mut app, "main.rs");
        app.update(Action::ToggleExclude); // re-include main.rs as an exception
        assert_eq!(root_effective(&app, SubKey::Bytes), 1200);

        // Re-include src itself. The whole subtree is counted again and the
        // now-redundant main.rs exception is inert (it matches its parent state).
        select(&mut app, "src");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 1700);
        assert_eq!(root_effective(&app, SubKey::Files), 3);
        assert!(!is_excluded(&app, "src"));
        assert!(!is_excluded(&app, "lib.rs"));
        assert!(!is_excluded(&app, "main.rs"));
    }

    #[test]
    fn exclusion_and_inclusion_alternate_down_the_tree() {
        // /proj
        //   a/               (excluded)
        //     keep.rs   100   (excluded via a)
        //     b/             (re-included exception)
        //       inc.rs  10    (included via b)
        //       c/           (excluded again)
        //         deep.rs 1000 (excluded via c)
        let files = vec![
            (PathBuf::from("a/keep.rs"), 100),
            (PathBuf::from("a/b/inc.rs"), 10),
            (PathBuf::from("a/b/c/deep.rs"), 1000),
        ];
        let dirs = vec![
            PathBuf::from("a"),
            PathBuf::from("a/b"),
            PathBuf::from("a/b/c"),
        ];
        let tree = build_skeleton(&files, &dirs, "proj".into());
        let mut app = App::new(PathBuf::from("/proj"), "proj".into());
        app.on_scan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        app.pending_compute = None;
        app.update(Action::ExpandAll);

        assert_eq!(root_effective(&app, SubKey::Bytes), 1110);

        // Exclude a → nothing under it counts.
        select(&mut app, "a");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 0);

        // Re-include a/b → inc.rs and (for now) deep.rs come back.
        select(&mut app, "b");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 1010);

        // Exclude a/b/c → deep.rs drops out again, leaving only inc.rs. The two
        // nested exclusions (a, then c) must not double-count the shared subtree.
        select(&mut app, "c");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 10);
        assert!(is_excluded(&app, "a"));
        assert!(is_excluded(&app, "keep.rs"));
        assert!(!is_excluded(&app, "b"));
        assert!(!is_excluded(&app, "inc.rs"));
        assert!(is_excluded(&app, "c"));
        assert!(is_excluded(&app, "deep.rs"));
    }

    #[test]
    fn pane_hit_test_maps_point_to_focus() {
        let panes = test_panes();
        assert_eq!(panes.hit(5, 5), Some(Focus::Tree));
        assert_eq!(panes.hit(90, 5), Some(Focus::Preview));
        assert_eq!(panes.hit(60, 5), None); // the gap between the panes
        assert_eq!(panes.hit(5, 50), None); // below both panes
    }

    #[test]
    fn click_focuses_the_pane_under_the_cursor() {
        let mut app = sample_app();
        set_panes(&mut app);
        app.handle_click(90, 5);
        assert_eq!(focus(&app), Focus::Preview);
        app.handle_click(5, 5);
        assert_eq!(focus(&app), Focus::Tree);
        // A click over neither pane leaves focus unchanged.
        app.handle_click(90, 5);
        app.handle_click(60, 5);
        assert_eq!(focus(&app), Focus::Preview);
    }

    #[test]
    fn click_selects_the_clicked_tree_row() {
        let mut app = sample_app();
        set_panes(&mut app);
        set_viewport(&mut app, 17);
        select(&mut app, "src");
        app.update(Action::Expand); // ≥3 visible rows
        app.update(Action::First); // selection (and offset) at the top
        // Data rows start at screen row 2 (top border + header); the third data
        // row is screen row 4 → visible index 2.
        app.handle_click(5, 4);
        assert_eq!(selected_index(&app), 2);
        assert_eq!(focus(&app), Focus::Tree);
    }

    #[test]
    fn click_on_the_header_or_border_only_focuses() {
        let mut app = sample_app();
        set_panes(&mut app);
        set_viewport(&mut app, 17);
        app.update(Action::First);
        let before = selected_index(&app);
        app.handle_click(5, 0); // top border
        assert_eq!(focus(&app), Focus::Tree);
        assert_eq!(selected_index(&app), before);
        app.handle_click(5, 1); // header row
        assert_eq!(selected_index(&app), before);
    }

    #[test]
    fn clicking_the_selected_directory_row_activates_it() {
        let mut app = sample_app();
        set_panes(&mut app);
        set_viewport(&mut app, 17);
        select(&mut app, "src");
        assert!(!is_visible(&app, "main.rs"));
        // Clicking the already-selected row activates it (like Enter) → expands.
        let row = 2 + selected_index(&app) as u16;
        app.handle_click(5, row);
        assert!(is_visible(&app, "main.rs"));
    }

    #[test]
    fn clicking_the_selected_file_row_opens_the_reader() {
        let mut app = sample_app();
        set_panes(&mut app);
        set_viewport(&mut app, 17);
        select(&mut app, "README.md");
        // Clicking the already-selected file row activates it → opens the reader.
        let row = 2 + selected_index(&app) as u16;
        app.handle_click(5, row);
        assert!(matches!(app.screen, Screen::Reader(_)));
    }

    #[test]
    fn content_changes_bump_the_rebuild_rev_but_navigation_does_not() {
        let mut app = sample_app();
        select(&mut app, "src");
        let base = rebuild_rev(&app);

        // Plain navigation never rebuilds content, so the rev is stable (the
        // renderer reuses its cached rows on these frames).
        app.update(Action::Down);
        app.update(Action::Up);
        assert_eq!(rebuild_rev(&app), base, "navigation must not bump the rev");

        // Expansion, sorting, and filtering each change content → rebuild.
        select(&mut app, "src");
        app.update(Action::Expand);
        let after_expand = rebuild_rev(&app);
        assert!(after_expand > base, "expansion should bump the rev");
        app.update(Action::CycleSort);
        let after_sort = rebuild_rev(&app);
        assert!(after_sort > after_expand, "sorting should bump the rev");
        app.set_filter("rs".into());
        assert!(
            rebuild_rev(&app) > after_sort,
            "filtering should bump the rev"
        );
    }

    #[test]
    fn clicking_a_new_tree_row_selects_without_activating() {
        let mut app = sample_app();
        set_panes(&mut app);
        set_viewport(&mut app, 17);
        select(&mut app, "src");
        // Click README.md's row (a different, not-yet-selected row): it selects
        // but does not activate, so the reader never opens.
        let readme = {
            let Screen::Loaded(loaded) = &app.screen else {
                panic!("not loaded");
            };
            loaded
                .visible
                .iter()
                .position(|&id| loaded.tree.nodes[id].name == "README.md")
                .unwrap()
        };
        app.handle_click(5, 2 + readme as u16);
        assert!(matches!(app.screen, Screen::Loaded(_)));
        assert_eq!(selected_index(&app), readme);
    }

    #[test]
    fn wheel_moves_by_notch_count_and_focuses_the_pane() {
        let mut app = sample_app();
        set_panes(&mut app);
        select(&mut app, "src");
        app.update(Action::Expand); // reveal main.rs / app.rs so there is room
        app.update(Action::First); // start at the top
        let top = selected_index(&app);

        // Over the tree, the wheel moves by the coalesced notch count: a spin of
        // N notches moves N rows, and focuses the pane it acts on.
        app.handle_scroll(5, 5, 2);
        assert_eq!(selected_index(&app), top + 2);
        assert_eq!(focus(&app), Focus::Tree);

        // A big spin clamps to the last row rather than running off the end.
        app.update(Action::Last);
        let last = selected_index(&app);
        app.update(Action::First);
        app.handle_scroll(5, 5, 99);
        assert_eq!(selected_index(&app), last);

        // Scrolling up by a big spin clamps back to the top.
        app.handle_scroll(5, 5, -99);
        assert_eq!(selected_index(&app), top);

        // Over the preview, the wheel scrolls the preview view (not the tree
        // selection) and focuses the preview.
        let now = selected_index(&app);
        app.handle_scroll(90, 5, 1);
        assert_eq!(selected_index(&app), now);
        assert_eq!(focus(&app), Focus::Preview);
    }

    #[test]
    fn preview_refresh_is_gated_until_the_selection_settles() {
        let mut app = sample_app();
        set_panes(&mut app);
        select(&mut app, "src");

        // The selection differs from the cached preview, so a refresh is due —
        // this is the signal the event loop debounces on, keeping the file read
        // + syntax highlight off the per-frame navigation path.
        assert!(app.preview_target_id().is_some());

        // Once loaded the target clears, so nav frames request no more work.
        app.refresh_preview();
        assert_eq!(app.preview_target_id(), None);

        // With the preview hidden there is never a target to refresh.
        app.update(Action::TogglePreview);
        select(&mut app, "README.md");
        assert_eq!(app.preview_target_id(), None);
    }

    #[test]
    fn navigation_scrolls_the_preview_when_it_is_focused() {
        let mut app = sample_app();
        select(&mut app, "src");
        app.update(Action::Expand);
        select(&mut app, "src");
        let before = selected_index(&app);

        if let Screen::Loaded(loaded) = &mut app.screen {
            loaded.focus = Focus::Preview;
        }
        app.update(Action::Down);
        assert_eq!(
            selected_index(&app),
            before,
            "tree selection must not move while the preview is focused"
        );

        if let Screen::Loaded(loaded) = &mut app.screen {
            loaded.focus = Focus::Tree;
        }
        app.update(Action::Down);
        assert_eq!(selected_index(&app), before + 1);
    }

    /// Grabbing the divider is a resize, not a click: it must not move focus or
    /// the selection out from under the drag. Both columns of the seam lie
    /// inside a pane's own rect, so each would otherwise focus that pane.
    #[test]
    fn grabbing_the_divider_starts_a_drag_without_moving_focus() {
        // The seam's right column belongs to the preview's rect.
        let mut app = sample_app();
        set_laid_out_panes(&mut app);
        select(&mut app, "README.md");
        let before = selected_index(&app);
        if let Screen::Loaded(loaded) = &mut app.screen {
            loaded.focus = Focus::Preview;
        }
        let edge = laid_out_edge(&app);

        app.handle_click(edge, 5);
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded")
        };
        assert_eq!(loaded.split_drag, Some(0), "grabbed at the preview's edge");
        assert_eq!(loaded.focus, Focus::Preview, "focus must not move");
        assert_eq!(selected_index(&app), before);

        // The left column belongs to the tree's, and is one short of the edge.
        let mut app = sample_app();
        set_laid_out_panes(&mut app);
        app.handle_click(edge - 1, 5);
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded")
        };
        assert_eq!(loaded.split_drag, Some(1));
        assert_eq!(loaded.focus, Focus::Tree);
    }

    /// Whichever column of the two-wide seam is grabbed, the divider must stay
    /// put until the pointer actually moves.
    #[test]
    fn grabbing_either_column_of_the_seam_does_not_move_the_divider() {
        for offset in [0, 1] {
            let mut app = sample_app();
            set_laid_out_panes(&mut app);
            let before = preview_cols(&app);
            let grab = laid_out_edge(&app) - offset;
            app.handle_click(grab, 5);
            app.handle_drag(grab);
            assert_eq!(
                preview_cols(&app),
                before,
                "grabbing the seam at offset {offset} jumped the divider"
            );
        }
    }

    #[test]
    fn dragging_the_divider_follows_the_cursor_and_clamps_both_panes() {
        let mut app = sample_app();
        set_laid_out_panes(&mut app);
        app.handle_click(laid_out_edge(&app), 5);

        // The cursor carries the preview's left edge: at column 90 the preview
        // is the 30 columns to its right.
        assert!(app.handle_drag(90));
        assert_eq!(preview_cols(&app), 30);

        // Dragging past either end parks at PANE_MIN rather than dismissing a
        // pane, from both directions.
        assert!(app.handle_drag(0));
        assert_eq!(preview_cols(&app), LAID_OUT_BODY - crate::ui::PANE_MIN);
        assert!(app.handle_drag(LAID_OUT_BODY - 1));
        assert_eq!(preview_cols(&app), crate::ui::PANE_MIN);

        // Staying inside the same cell asks for no repaint.
        assert!(!app.handle_drag(LAID_OUT_BODY - 1));
    }

    /// The share is stored in thousandths, and rounded on the way in, so that
    /// every column of a wide body is reachable — at one part in 100 the seam
    /// would quantize into 4-column steps on a 400-column terminal.
    #[test]
    fn every_column_of_a_wide_body_is_reachable_by_the_drag() {
        let mut app = sample_app();
        if let Screen::Loaded(loaded) = &mut app.screen {
            loaded.panes = PaneRects {
                body: Rect::new(0, 0, 400, 20),
                tree: Rect::new(0, 0, 240, 20),
                preview: Some(Rect::new(240, 0, 160, 20)),
                divider: Some(Rect::new(239, 0, 2, 20)),
            };
        }
        app.handle_click(240, 5);
        for col in 100..350 {
            app.handle_drag(col);
            assert_eq!(preview_cols(&app), 400 - col, "column {col} unreachable");
        }
    }

    #[test]
    fn a_drag_does_nothing_until_the_divider_is_grabbed() {
        let mut app = sample_app();
        set_laid_out_panes(&mut app);
        let before = split_share(&app);

        // Motion with no grab, and a click that landed in a pane rather than on
        // the seam, both leave the split alone.
        assert!(!app.handle_drag(60));
        app.handle_click(5, 5);
        assert!(!app.handle_drag(60));
        assert_eq!(split_share(&app), before);
    }

    /// The seam can vanish under a held button — `Tab`, or a resize past the
    /// fold threshold. Motion after that must not keep moving a split whose
    /// divider is no longer on screen.
    #[test]
    fn a_drag_ends_when_the_preview_folds_away_beneath_it() {
        let mut app = sample_app();
        set_laid_out_panes(&mut app);
        app.handle_click(laid_out_edge(&app), 5);
        let before = split_share(&app);

        if let Screen::Loaded(loaded) = &mut app.screen {
            loaded.panes.preview = None;
            loaded.panes.divider = None;
        }
        assert!(!app.handle_drag(30), "dragged against a folded pane");
        assert_eq!(split_share(&app), before, "the split moved invisibly");
        assert!(!app.end_drag(), "the drag should already be over");
    }

    /// The reader takes the whole terminal but keeps the suspended tree, pane
    /// rects included. A drag must not act on those: no frame can correct them
    /// while the reader owns the draw, so the split would move unseen and only
    /// surface on the way back.
    #[test]
    fn a_drag_cannot_move_the_split_behind_the_reader() {
        let mut app = sample_app();
        set_laid_out_panes(&mut app);
        set_viewport(&mut app, 17);
        select(&mut app, "README.md");
        let edge = laid_out_edge(&app);
        let before = split_share(&app);

        app.update(Action::Open);
        assert!(matches!(app.screen, Screen::Reader(_)), "reader is open");

        // Nothing to grab while reading, so motion has nothing to act on.
        app.handle_click(edge, 5);
        assert!(
            !app.handle_drag(30),
            "grabbed the divider behind the reader"
        );
        let Screen::Reader(reader) = &app.screen else {
            panic!("not reading")
        };
        assert_eq!(reader.loaded.split_share, before, "the split moved unseen");
        assert_eq!(reader.loaded.split_drag, None, "a grab was taken");

        // And the other order: grabbed on the tree, then the reader opens
        // under the held button. The grab travels with the suspended tree, so
        // only the motion itself can refuse to act on it.
        let mut app = sample_app();
        set_laid_out_panes(&mut app);
        set_viewport(&mut app, 17);
        select(&mut app, "README.md");
        app.handle_click(laid_out_edge(&app), 5);
        assert!(app.handle_drag(90), "the drag works on the tree");
        let held = split_share(&app);

        app.update(Action::Open);
        assert!(matches!(app.screen, Screen::Reader(_)), "reader is open");
        assert!(!app.handle_drag(30), "dragged behind the reader");
        let Screen::Reader(reader) = &app.screen else {
            panic!("not reading")
        };
        assert_eq!(reader.loaded.split_share, held, "the split moved unseen");

        // A release still reaches the suspended tree, so no grab is left over
        // to fire when the reader closes.
        assert!(app.end_drag(), "the held grab is still there to clear");
        let Screen::Reader(reader) = &app.screen else {
            panic!("not reading")
        };
        assert_eq!(reader.loaded.split_drag, None);
    }

    #[test]
    fn releasing_ends_the_drag_and_a_later_press_cannot_inherit_it() {
        let mut app = sample_app();
        set_laid_out_panes(&mut app);
        let edge = laid_out_edge(&app);
        app.handle_click(edge, 5);
        assert!(app.end_drag(), "a drag was in flight");
        assert!(!app.end_drag(), "and only reported once");
        assert!(!app.handle_drag(60), "the release stopped the drag");

        // A button-up lost outside the terminal never arrives; the next press
        // must still not resume the old drag.
        app.handle_click(edge, 5);
        app.handle_click(5, 5);
        assert!(!app.handle_drag(60), "stale drag wedged on");
    }

    #[test]
    fn tab_toggles_the_preview_pane_and_d_is_unbound() {
        let mut app = sample_app();
        assert!(show_preview(&app));
        app.handle_key(key(KeyCode::Tab));
        assert!(!show_preview(&app));
        app.handle_key(key(KeyCode::Tab));
        assert!(show_preview(&app));

        // `d` used to toggle the retired detail panel; it now maps to nothing
        // at all, rather than merely to something other than the preview.
        assert_eq!(action::map_key(key(KeyCode::Char('d'))), Action::None);
    }

    #[test]
    fn cycle_focus_requires_a_visible_preview() {
        let mut app = sample_app();
        app.update(Action::CycleFocus);
        assert_eq!(focus(&app), Focus::Tree); // no preview rect recorded yet
        set_panes(&mut app);
        app.update(Action::CycleFocus);
        assert_eq!(focus(&app), Focus::Preview);
        app.update(Action::CycleFocus);
        assert_eq!(focus(&app), Focus::Tree);
    }

    #[test]
    fn toggle_mouse_capture_queues_a_flip() {
        let mut app = sample_app();
        app.update(Action::ToggleMouseCapture);
        // Capture starts off in tests (tui::init never ran), so this requests on.
        assert_eq!(app.pending_capture, Some(true));
    }

    #[test]
    fn on_scan_requests_the_default_code_lens() {
        let tree = build_skeleton(&[(PathBuf::from("a.rs"), 1)], &[], "p".into());
        let mut app = App::new(PathBuf::from("/p"), "p".into());
        app.on_scan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        assert_eq!(app.pending_compute, Some(Lens::Code));
        assert!(app.is_busy());
    }

    /// The code collector is handed the walked files — files only, as paths
    /// relative to the root — and nothing before the first walk.
    #[test]
    fn file_paths_lists_the_walked_files() {
        let mut app = App::new(PathBuf::from("/p"), "p".into());
        assert!(app.file_paths().is_empty());
        let tree = build_skeleton(
            &[(PathBuf::from("src/a.rs"), 1), (PathBuf::from("b.md"), 1)],
            &[PathBuf::from("empty")],
            "p".into(),
        );
        app.on_scan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        let mut files = app.file_paths();
        files.sort();
        assert_eq!(
            files,
            vec![PathBuf::from("b.md"), PathBuf::from("src/a.rs")]
        );
    }

    /// The event loop hands `compute` the walked files only for the code
    /// lens; an empty list there would leave the code lens empty.
    #[test]
    fn files_for_gives_the_walked_files_to_the_code_lens_only() {
        let mut app = App::new(PathBuf::from("/p"), "p".into());
        let tree = build_skeleton(
            &[(PathBuf::from("src/a.rs"), 1), (PathBuf::from("b.md"), 1)],
            &[],
            "p".into(),
        );
        app.on_scan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        let mut code = app.files_for(Lens::Code);
        code.sort();
        assert_eq!(code, vec![PathBuf::from("b.md"), PathBuf::from("src/a.rs")]);
        for lens in [Lens::Churn, Lens::Status, Lens::Size] {
            assert!(app.files_for(lens).is_empty(), "{lens:?}");
        }
    }

    #[test]
    fn enter_on_a_file_opens_the_reader() {
        let mut app = sample_app();
        select(&mut app, "README.md");
        app.update(Action::Open);
        assert!(app.pending_edit.is_none(), "should not shell out to $PAGER");
        match &app.screen {
            Screen::Reader(reader) => {
                assert_eq!(reader.path, PathBuf::from("/proj/README.md"));
            }
            _ => panic!("expected the reader screen"),
        }
    }

    #[test]
    fn closing_the_reader_restores_the_tree() {
        let mut app = sample_app();
        // Expand `src` so the restored tree must remember the expansion.
        select(&mut app, "src");
        app.update(Action::Expand);
        assert!(is_visible(&app, "main.rs"));

        select(&mut app, "README.md");
        app.update(Action::Open);
        assert!(matches!(app.screen, Screen::Reader(_)));

        // `q` in the reader returns to the tree with state intact.
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(matches!(app.screen, Screen::Loaded(_)));
        assert!(is_visible(&app, "main.rs"), "expansion should be preserved");
    }

    #[test]
    fn edit_on_a_file_queues_it_for_editing() {
        let mut app = sample_app();
        select(&mut app, "README.md");
        app.update(Action::Edit);
        assert_eq!(app.pending_edit, Some(PathBuf::from("/proj/README.md")));
    }

    #[test]
    fn edit_on_a_directory_is_a_noop() {
        let mut app = sample_app();
        select(&mut app, "src");
        app.update(Action::Edit);
        assert!(app.pending_edit.is_none());
        // Unlike Enter, editing a directory does not expand it.
        assert!(!is_visible(&app, "main.rs"));
    }

    #[test]
    fn enter_on_a_directory_expands_without_opening_the_reader() {
        let mut app = sample_app();
        assert!(!is_visible(&app, "main.rs"));
        select(&mut app, "src");
        app.update(Action::Open);
        assert!(matches!(app.screen, Screen::Loaded(_)));
        assert!(is_visible(&app, "main.rs"));
    }

    #[test]
    fn cycle_lens_advances_to_size_and_does_not_recompute() {
        let mut app = sample_app(); // repo = false
        app.update(Action::CycleLens);
        assert_eq!(active_lens(&app), Lens::Size);
        // Size needs no layer, so nothing is requested.
        assert!(app.pending_compute.is_none());
    }

    #[test]
    fn jump_to_unavailable_git_lens_is_a_noop() {
        let mut app = sample_app(); // repo = false → churn (3) unavailable
        app.update(Action::JumpLens(3));
        assert_eq!(active_lens(&app), Lens::Code);
    }

    #[test]
    fn git_lens_is_available_and_requested_in_a_repo() {
        let mut app = sample_app();
        app.repo = true;
        app.pending_compute = None;
        app.update(Action::JumpLens(3)); // churn
        assert_eq!(active_lens(&app), Lens::Churn);
        assert_eq!(app.pending_compute, Some(Lens::Churn));
    }

    #[test]
    fn reactivating_a_computed_lens_does_not_request_again() {
        let mut app = sample_app();
        // Code is currently Computing (from on_scan). Switch to Size and back.
        app.update(Action::CycleLens); // -> Size
        app.update(Action::JumpLens(1)); // -> Code (still Computing, not NotComputed)
        assert_eq!(active_lens(&app), Lens::Code);
        assert!(app.pending_compute.is_none());
    }

    #[test]
    fn on_layer_caches_code_and_sorts_by_lines() {
        let mut app = sample_app();
        let mut files = HashMap::new();
        let main = CodeData::sample(&[("a.rs", 100, 0, 0)]);
        files.insert(PathBuf::from("src/main.rs"), main);
        app.on_layer(LayerResult::Code {
            files,
            inaccurate: false,
        });
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        assert!(loaded.code_at(loaded.tree.root).is_some());
        // src (100 lines) sorts above README.md (0) under the code lens.
        let src_id = loaded.tree.index[&PathBuf::from("src")];
        assert_eq!(loaded.value(SubKey::Lines, src_id), 100);
    }

    #[test]
    fn chained_segment_expands_and_collapses_as_one_unit() {
        let mut app = chained_app();
        // `a/b/c` is a single row: b and c never appear on their own.
        assert!(is_visible(&app, "a"));
        assert!(!is_visible(&app, "b"));
        assert!(!is_visible(&app, "c"));
        assert!(!is_visible(&app, "deep.rs"));

        // The row reads as the concatenated path.
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        let a = loaded.tree.index[&PathBuf::from("a")];
        assert_eq!(loaded.display_name(a), "a/b/c");

        // Expanding the chain reveals the tail's child directly — no b/c rows.
        select(&mut app, "a");
        app.update(Action::Expand);
        assert!(is_visible(&app, "deep.rs"));
        assert!(!is_visible(&app, "b"));
        assert!(!is_visible(&app, "c"));

        // Collapsing the same row hides it again.
        select(&mut app, "a");
        app.update(Action::Collapse);
        assert!(!is_visible(&app, "deep.rs"));
    }

    #[test]
    fn collapse_from_chained_child_jumps_to_the_segment_row() {
        let mut app = chained_app();
        select(&mut app, "a");
        app.update(Action::Expand);
        select(&mut app, "deep.rs");
        // Left on a file jumps to the parent *row* — the `a/b/c` chain head.
        app.update(Action::Collapse);
        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        let selected = loaded.selected_id().unwrap();
        assert_eq!(loaded.tree.nodes[selected].name, "a");
    }

    #[test]
    fn toggle_zeros_hides_zero_value_rows() {
        let mut app = sample_app(); // code not ready → all lines zero
        // Under the code lens with no data, decluttering hides everything.
        app.update(Action::ToggleZeros);
        assert!(!is_visible(&app, "src"));
        app.update(Action::ToggleZeros);
        assert!(is_visible(&app, "src"));
    }

    #[test]
    fn on_rescan_preserves_view_and_invalidates_layers() {
        let mut app = sample_app();
        // Expand `src` and select `main.rs` within it.
        select(&mut app, "src");
        app.update(Action::Expand);
        select(&mut app, "main.rs");

        // A new walk that adds `src/new.rs` (so the skeleton differs).
        let files = vec![
            (PathBuf::from("src/main.rs"), 1000),
            (PathBuf::from("README.md"), 200),
            (PathBuf::from("src/new.rs"), 50),
        ];
        let tree = build_skeleton(&files, &[PathBuf::from("src")], "proj".into());
        app.on_rescan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });

        // Expansion preserved (main.rs still visible) and the new file appears.
        assert!(is_visible(&app, "main.rs"));
        assert!(is_visible(&app, "new.rs"));

        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        // Selection preserved by path.
        let selected = loaded.selected_id().unwrap();
        assert_eq!(loaded.tree.nodes[selected].name, "main.rs");
        // The active (code) layer was invalidated and re-requested.
        assert!(loaded.code.is_computing());
        assert_eq!(app.pending_compute, Some(Lens::Code));
    }

    #[test]
    fn on_rescan_is_a_noop_when_the_skeleton_is_unchanged() {
        let mut app = sample_app();
        // Make the code layer Ready, then clear the pending request.
        let mut files = HashMap::new();
        files.insert(
            PathBuf::from("src/main.rs"),
            CodeData::sample(&[("a.rs", 10, 0, 0)]),
        );
        app.on_layer(LayerResult::Code {
            files,
            inaccurate: false,
        });
        app.pending_compute = None;

        // Re-walk with an identical skeleton (same paths + sizes).
        let files = vec![
            (PathBuf::from("src/main.rs"), 1000),
            (PathBuf::from("README.md"), 200),
        ];
        let tree = build_skeleton(&files, &[PathBuf::from("src")], "proj".into());
        app.on_rescan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });

        let Screen::Loaded(loaded) = &app.screen else {
            panic!("not loaded");
        };
        // Nothing changed: the layer stays Ready and no recompute is requested,
        // and the preview check that now runs ahead of the gate finds nothing.
        assert!(loaded.code_at(loaded.tree.root).is_some());
        assert!(!loaded.preview_stale);
        assert!(app.pending_compute.is_none());
    }

    /// A refresh caused by the file changing keeps the viewport where it was —
    /// otherwise tailing a log snaps back to line one on every append. A refresh
    /// caused by the selection moving still starts at the top.
    #[test]
    fn a_content_refresh_keeps_the_scroll_position_but_a_new_selection_does_not() {
        let mut app = sample_app();
        set_panes(&mut app);
        select(&mut app, "README.md");
        app.refresh_preview();

        let Screen::Loaded(loaded) = &mut app.screen else {
            unreachable!("sample_app is loaded")
        };
        loaded.preview.state.scroll_down(40);
        assert_eq!(loaded.preview.state.top(), 40);
        // Make the cached stamp disagree with disk, then take the same path the
        // event loop takes after `$EDITOR` returns.
        loaded.preview.stamp = Stamp::of(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"));
        app.recheck_preview();
        app.refresh_preview();

        let Screen::Loaded(loaded) = &app.screen else {
            unreachable!("still loaded")
        };
        assert_eq!(
            loaded.preview.state.top(),
            40,
            "a same-file refresh must not scroll the reader back to the top"
        );

        // Moving the selection is a different document: start at the top.
        select(&mut app, "src");
        app.update(Action::Expand);
        select(&mut app, "main.rs");
        app.refresh_preview();
        let Screen::Loaded(loaded) = &app.screen else {
            unreachable!("still loaded")
        };
        assert_eq!(loaded.preview.state.top(), 0);
    }

    /// The converse, against a real filesystem: the check is a comparison, not
    /// "always invalidate". Without this a `cargo build` in the tree would
    /// re-read and re-highlight the previewed file on every batch of events.
    #[test]
    fn a_rescan_leaves_an_unchanged_file_preview_alone() {
        let root = TempRoot::new("unchanged");
        let mut app = root.app();
        select(&mut app, "README.md");
        app.refresh_preview();
        assert!(!is_stale(&app));

        root.rescan(&mut app);
        assert!(!is_stale(&app), "an untouched file must not be re-read");
        assert_eq!(app.preview_target_id(), None);
    }

    /// #52 itself, against a real filesystem: an in-place edit under a
    /// stationary selection, rewritten to an identical length so only the mtime
    /// half of the stamp can carry it.
    ///
    /// The walk therefore reports the same paths and the same sizes, so
    /// `same_skeleton` short-circuits the rescan — this passes only while the
    /// freshness check runs *ahead* of that gate.
    #[test]
    fn a_rescan_marks_a_real_same_length_edit_stale() {
        let root = TempRoot::new("edited");
        let mut app = root.app();
        select(&mut app, "README.md");
        app.refresh_preview();
        assert!(!is_stale(&app));

        root.write("README.md", "# README\n"); // same byte length
        root.rescan(&mut app);
        assert!(
            is_stale(&app),
            "a same-length rewrite must still be noticed"
        );
    }

    /// A directory's own `stat` moves on churn that says nothing about the note
    /// on screen, and the note carries no stamp to compare — so the freshness
    /// check must skip it. Otherwise selecting a directory makes every single
    /// filesystem event rebuild the preview and force a redraw.
    #[test]
    fn a_rescan_leaves_a_directory_preview_alone() {
        let root = TempRoot::new("directory");
        let mut app = root.app();
        select(&mut app, "src");
        app.refresh_preview();
        assert!(!is_stale(&app));

        root.rescan(&mut app);
        assert!(
            !is_stale(&app),
            "a directory note must not be invalidated by its own stat"
        );
        assert_eq!(app.preview_target_id(), None);
    }

    /// Node ids are renumbered by any added or removed path, so the preview
    /// cache keys on the previewed *path*. A rescan that inserts a file ahead of
    /// the cached one must leave the cache pointing at the same file — with a
    /// `NodeId` key it would silently alias onto whatever took that slot.
    #[test]
    fn the_preview_cache_key_survives_renumbering() {
        use crate::ui::fileview::{FileDoc, Limits};

        let mut app = sample_app();
        set_panes(&mut app);
        select(&mut app, "README.md");
        let Screen::Loaded(loaded) = &mut app.screen else {
            unreachable!("sample_app is loaded")
        };
        // A real document, so `reload`'s note-only drop does not fire.
        let src = b"# readme\n";
        loaded.preview = crate::ui::preview::Preview::from_doc(FileDoc::prepare(
            Path::new("README.md"),
            src,
            src.len() as u64,
            &Limits::default(),
        ));
        loaded.preview_for = Some(PathBuf::from("README.md"));
        let before = loaded.selected_id().unwrap();

        // `A.md` sorts ahead of `README.md`, so every file id after it shifts.
        let files = vec![
            (PathBuf::from("A.md"), 1),
            (PathBuf::from("README.md"), 200),
            (PathBuf::from("src/main.rs"), 1000),
        ];
        let tree = build_skeleton(&files, &[PathBuf::from("src")], "proj".into());
        app.on_rescan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });

        let Screen::Loaded(loaded) = &app.screen else {
            unreachable!("still loaded")
        };
        assert_ne!(
            before,
            loaded.selected_id().unwrap(),
            "the fixture must actually renumber the arena"
        );
        assert_eq!(loaded.preview_for.as_deref(), Some(Path::new("README.md")));
        // The cache is still current for the selection, so nothing is re-read.
        assert_eq!(app.preview_target_id(), None);
    }

    /// The direction a `NodeId` key actually aliased in: cache a preview for a
    /// file, delete it, and let another file inherit its arena slot. With an id
    /// key `preview_for` would equal `selected_id()` by coincidence and
    /// `ensure_preview` would early-return, painting the deleted file's document
    /// under the surviving file's row.
    #[test]
    fn the_preview_cache_does_not_alias_onto_an_inherited_slot() {
        use crate::ui::fileview::{FileDoc, Limits};

        // `A.md` sorts first among the files, so it takes the lowest file id.
        let files = vec![
            (PathBuf::from("A.md"), 1),
            (PathBuf::from("B.md"), 2),
            (PathBuf::from("src/main.rs"), 1000),
        ];
        let tree = build_skeleton(&files, &[PathBuf::from("src")], "proj".into());
        let mut app = App::new(PathBuf::from("/proj"), "proj".into());
        app.on_scan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        app.pending_compute = None;
        set_panes(&mut app);

        let Screen::Loaded(loaded) = &mut app.screen else {
            unreachable!("loaded")
        };
        let doomed = loaded.tree.index[&PathBuf::from("A.md")];
        // A real document cached for `A.md`, so `reload`'s note drop stays out.
        let src = b"# a\n";
        loaded.preview = crate::ui::preview::Preview::from_doc(FileDoc::prepare(
            Path::new("A.md"),
            src,
            src.len() as u64,
            &Limits::default(),
        ));
        loaded.preview_for = Some(PathBuf::from("A.md"));

        // `A.md` is deleted; `B.md` inherits its arena slot exactly.
        let files = vec![
            (PathBuf::from("B.md"), 2),
            (PathBuf::from("src/main.rs"), 1000),
        ];
        let tree = build_skeleton(&files, &[PathBuf::from("src")], "proj".into());
        app.on_rescan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });

        let Screen::Loaded(loaded) = &app.screen else {
            unreachable!("still loaded")
        };
        assert_eq!(
            loaded.tree.index[&PathBuf::from("B.md")],
            doomed,
            "the fixture must actually hand B.md the deleted file's slot"
        );
        assert_eq!(
            loaded.selected_id(),
            Some(doomed),
            "and the selection must land on it"
        );
        // The cache still names the file it was built from, which no longer
        // exists — so the pane must reload rather than reuse it for `B.md`.
        assert_eq!(loaded.preview_for.as_deref(), Some(Path::new("A.md")));
        assert_eq!(app.preview_target_id(), Some(doomed));
    }

    /// A note-only preview has no stamp to check against disk and is a
    /// `format!` away from correct, so a rescan simply drops it.
    #[test]
    fn a_rescan_drops_a_note_only_preview() {
        let mut app = sample_app();
        set_panes(&mut app);
        select(&mut app, "src");
        app.refresh_preview();
        let Screen::Loaded(loaded) = &app.screen else {
            unreachable!("sample_app is loaded")
        };
        assert_eq!(loaded.preview_for.as_deref(), Some(Path::new("src")));
        assert!(loaded.preview.doc.is_none(), "a directory yields a note");

        let files = vec![
            (PathBuf::from("src/main.rs"), 1000),
            (PathBuf::from("README.md"), 200),
            (PathBuf::from("src/new.rs"), 50),
        ];
        let tree = build_skeleton(&files, &[PathBuf::from("src")], "proj".into());
        app.on_rescan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });

        let Screen::Loaded(loaded) = &app.screen else {
            unreachable!("still loaded")
        };
        assert!(
            loaded.preview_for.is_none(),
            "the note must be rebuilt: its text is the chained display name"
        );
    }

    // --- Line facets.

    /// A loaded app with the code layer ready:
    /// - `src/a.rs`: 10 code, 50 comments, 0 blanks (60 lines)
    /// - `src/b.rs`: 30 code (30 lines)
    /// - `notes.md`: 5 blanks only
    fn facet_app() -> App {
        let files = vec![
            (PathBuf::from("src/a.rs"), 600),
            (PathBuf::from("src/b.rs"), 300),
            (PathBuf::from("notes.md"), 5),
        ];
        let tree = build_skeleton(&files, &[PathBuf::from("src")], "proj".into());
        let mut app = App::new(PathBuf::from("/proj"), "proj".into());
        app.on_scan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        app.pending_compute = None;
        let files = HashMap::from([
            (
                PathBuf::from("src/a.rs"),
                CodeData::sample(&[("a.rs", 10, 50, 0)]),
            ),
            (
                PathBuf::from("src/b.rs"),
                CodeData::sample(&[("b.rs", 30, 0, 0)]),
            ),
            (
                PathBuf::from("notes.md"),
                CodeData::sample(&[("notes.md", 0, 0, 5)]),
            ),
        ]);
        app.on_layer(LayerResult::Code {
            files,
            inaccurate: false,
        });
        app.update(Action::ExpandAll);
        app
    }

    fn loaded(app: &App) -> &Loaded {
        match &app.screen {
            Screen::Loaded(loaded) => loaded,
            _ => panic!("not loaded"),
        }
    }

    fn value_of(app: &App, key: SubKey, name: &str) -> u128 {
        let loaded = loaded(app);
        let id = loaded
            .tree
            .nodes
            .iter()
            .position(|n| n.name == name)
            .unwrap_or_else(|| panic!("no node {name}"));
        loaded.effective_value(key, id)
    }

    fn visible_names(app: &App) -> Vec<String> {
        let loaded = loaded(app);
        loaded
            .visible
            .iter()
            .map(|&id| loaded.tree.nodes[id].name.clone())
            .collect()
    }

    fn char_key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn hiding_comments_drops_them_from_lines_but_not_their_column() {
        let mut app = facet_app();
        assert_eq!(root_effective(&app, SubKey::Lines), 95);

        app.handle_key(char_key('c'));
        assert!(loaded(&app).hidden.contains(Facet::Comment));
        assert_eq!(root_effective(&app, SubKey::Lines), 45);
        assert_eq!(value_of(&app, SubKey::Lines, "a.rs"), 10);
        assert_eq!(
            root_effective(&app, SubKey::Comments),
            50,
            "the column keeps it"
        );
        assert_eq!(root_effective(&app, SubKey::Code), 40);

        app.handle_key(char_key('b'));
        assert_eq!(root_effective(&app, SubKey::Lines), 40);
        assert_eq!(root_effective(&app, SubKey::Blanks), 5);

        // A second press restores the exact figures.
        app.handle_key(char_key('c'));
        app.handle_key(char_key('b'));
        assert_eq!(root_effective(&app, SubKey::Lines), 95);
    }

    /// Documentation is a part of the comments, never added to the lines again.
    #[test]
    fn docs_and_docstrings_are_parts_of_the_comments() {
        let mut app = facet_app();
        let count = |path: &str, text: &str| {
            let file = hangshu::Counter::new().count(path.as_ref(), text.as_bytes());
            CodeData {
                tally: file.unwrap().tally().clone(),
                primary_lang: None,
            }
        };
        app.on_layer(LayerResult::Code {
            files: HashMap::from([
                (
                    PathBuf::from("src/a.rs"),
                    count("a.rs", "/// Doc.\n// Note.\nfn a() {}\n"),
                ),
                (
                    PathBuf::from("src/b.rs"),
                    count("b.py", "def b():\n    \"\"\"Doc.\"\"\"\n    # Note.\n"),
                ),
            ]),
            inaccurate: false,
        });
        assert_eq!(root_effective(&app, SubKey::Lines), 6);
        assert_eq!(root_effective(&app, SubKey::Comments), 4);
        assert_eq!(root_effective(&app, SubKey::Docs), 2);
        assert_eq!(root_effective(&app, SubKey::Docstrings), 1);
        assert_eq!(value_of(&app, SubKey::Docstrings, "a.rs"), 0);

        // `docs` is a sort key like any other column.
        for _ in 0..3 {
            app.handle_key(char_key('s'));
        }
        assert_eq!(loaded(&app).sort_key, SubKey::Docs);

        // Hiding comments takes the docs out of `lines` along with them.
        app.handle_key(char_key('c'));
        assert_eq!(root_effective(&app, SubKey::Lines), 2);
        assert_eq!(root_effective(&app, SubKey::Docs), 2);
    }

    /// The layer caches every facet's lines: a toggle never asks for a
    /// recompute and leaves the layer `Ready`.
    #[test]
    fn toggling_a_facet_does_not_recompute() {
        let mut app = facet_app();
        app.handle_key(char_key('c'));
        assert_eq!(app.pending_compute, None);
        assert!(loaded(&app).code.ready().is_some());
    }

    #[test]
    fn hiding_a_kind_resorts_the_rows() {
        let mut app = facet_app();
        let pos = |app: &App, name: &str| visible_names(app).iter().position(|n| n == name);
        assert!(pos(&app, "a.rs") < pos(&app, "b.rs"), "60 lines before 30");
        app.handle_key(char_key('c'));
        assert!(pos(&app, "b.rs") < pos(&app, "a.rs"), "30 lines before 10");
    }

    #[test]
    fn zero_hiding_follows_the_facets() {
        let mut app = facet_app();
        app.update(Action::ToggleZeros);
        assert!(visible_names(&app).contains(&"notes.md".to_string()));
        app.handle_key(char_key('b'));
        assert!(
            !visible_names(&app).contains(&"notes.md".to_string()),
            "a blanks-only file has no lines left"
        );
    }

    #[test]
    fn facets_combine_with_exclusion() {
        let mut app = facet_app();
        select(&mut app, "b.rs");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Lines), 65);
        app.handle_key(char_key('c'));
        assert_eq!(root_effective(&app, SubKey::Lines), 15);
    }

    #[test]
    fn hidden_facets_survive_a_rescan() {
        let mut app = facet_app();
        app.handle_key(char_key('c'));
        let tree = build_skeleton(
            &[
                (PathBuf::from("src/a.rs"), 600),
                (PathBuf::from("src/c.rs"), 1),
            ],
            &[PathBuf::from("src")],
            "proj".into(),
        );
        app.on_rescan(ScanOutcome {
            tree,
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        assert!(loaded(&app).hidden.contains(Facet::Comment));
    }

    #[test]
    fn the_start_state_comes_from_the_app() {
        let mut app = App::new(PathBuf::from("/p"), "p".into());
        app.start_hidden.insert(Facet::Blank);
        app.on_scan(ScanOutcome {
            tree: build_skeleton(&[(PathBuf::from("a.rs"), 1)], &[], "p".into()),
            duration: Duration::ZERO,
            repo: false,
            head: None,
        });
        assert!(loaded(&app).hidden.contains(Facet::Blank));
        assert!(!loaded(&app).hidden.contains(Facet::Comment));
    }

    /// An app scanned over `files` with `excluded` given on the command line.
    fn started_excluding(excluded: &[&str], files: &[(&str, u64)]) -> App {
        let mut app = App::new(PathBuf::from("/proj"), "proj".into());
        app.start_excluded = excluded.iter().map(PathBuf::from).collect();
        // While loading, a rescan stands in for the first scan.
        rescan(&mut app, files);
        app
    }

    #[test]
    fn start_exclusions_hold_across_rescans_until_toggled_off() {
        let mut app = started_excluding(&["src"], &[("src/a.rs", 100), ("z.rs", 1)]);
        assert!(is_excluded(&app, "src"));
        assert!(is_excluded(&app, "a.rs"));
        assert!(is_visible(&app, "src"), "dimmed, not removed");
        assert_eq!(root_effective(&app, SubKey::Bytes), 1);

        rescan(&mut app, &[("src/a.rs", 200), ("z.rs", 1)]);
        assert_eq!(root_effective(&app, SubKey::Bytes), 1);

        select(&mut app, "src");
        app.update(Action::ToggleExclude);
        assert_eq!(root_effective(&app, SubKey::Bytes), 201);
        rescan(&mut app, &[("src/a.rs", 300), ("z.rs", 1)]);
        assert!(!is_excluded(&app, "src"), "a rescan must not re-seed it");
        assert_eq!(root_effective(&app, SubKey::Bytes), 301);
    }

    #[test]
    fn a_start_exclusion_on_any_chain_segment_owns_the_row() {
        let files = [("a/b/c/deep.rs", 1000), ("top.rs", 10)];
        for segment in ["a", "a/b", "a/b/c"] {
            let mut app = started_excluding(&[segment], &files);
            assert!(is_excluded(&app, "a"), "{segment}: the row is dimmed");
            assert_eq!(root_effective(&app, SubKey::Bytes), 10, "{segment}");

            select(&mut app, "a");
            app.update(Action::ToggleExclude);
            assert!(!is_excluded(&app, "a"), "{segment}: x re-includes it");
            assert_eq!(root_effective(&app, SubKey::Bytes), 1010, "{segment}");
        }
    }

    #[test]
    fn a_start_exclusion_applies_once_its_path_appears() {
        let mut app = started_excluding(&["out"], &[("z.rs", 1)]);
        assert_eq!(root_effective(&app, SubKey::Bytes), 1);
        rescan(&mut app, &[("out/a.o", 50), ("z.rs", 1)]);
        assert!(is_excluded(&app, "out"));
        assert_eq!(root_effective(&app, SubKey::Bytes), 1);
    }

    /// Every facet answers to its key.
    #[test]
    fn every_facet_has_a_key() {
        for facet in Facet::ALL {
            let action = action::map_key(char_key(facet.key()));
            assert_eq!(action, Action::ToggleFacet(facet));
        }
    }

    /// Hiding a *role* drops its lines from every code column and from the
    /// per-language split, not just from `lines`.
    #[test]
    fn hiding_a_role_drops_its_lines_from_every_column() {
        let mut app = facet_app();
        let data = CodeData::sample(&[
            ("a.rs", 10, 2, 1),
            ("tests/a.rs", 20, 4, 3),
            ("tests/a.md", 0, 7, 0),
        ]);
        app.on_layer(LayerResult::Code {
            files: HashMap::from([(PathBuf::from("src/a.rs"), data)]),
            inaccurate: false,
        });
        assert_eq!(value_of(&app, SubKey::Lines, "a.rs"), 47);

        if let Screen::Loaded(loaded) = &mut app.screen {
            loaded.hidden.insert(Facet::Test);
        }
        assert_eq!(value_of(&app, SubKey::Lines, "a.rs"), 13);
        assert_eq!(value_of(&app, SubKey::Code, "a.rs"), 10);
        assert_eq!(value_of(&app, SubKey::Comments, "a.rs"), 2);
        assert_eq!(value_of(&app, SubKey::Blanks, "a.rs"), 1);
        assert_eq!(root_effective(&app, SubKey::Lines), 13);

        let loaded = loaded(&app);
        let id = loaded.tree.index[Path::new("src/a.rs")];
        let langs = loaded.code_at(id).unwrap().counted_langs(loaded.hidden);
        assert_eq!(
            langs
                .iter()
                .map(|&(lang, lines)| (lang.name(), lines))
                .collect::<Vec<_>>(),
            [("Rust", 13)],
            "Markdown held only test lines"
        );
    }

    /// The facets belong to the code lens: elsewhere their keys do nothing.
    #[test]
    fn facet_keys_do_nothing_outside_the_code_lens() {
        let mut app = facet_app();
        app.update(Action::JumpLens(2)); // size
        app.handle_key(char_key('c'));
        assert!(loaded(&app).hidden.is_empty());
    }

    #[test]
    fn clicking_a_facet_chip_toggles_it() {
        let mut app = facet_app();
        if let Screen::Loaded(loaded) = &mut app.screen {
            loaded.facet_chips = vec![(Rect::new(50, 2, 9, 1), Facet::Comment)];
        }
        app.handle_click(55, 2);
        assert!(loaded(&app).hidden.contains(Facet::Comment));
        app.handle_click(49, 2); // just left of the chip
        assert!(loaded(&app).hidden.contains(Facet::Comment));
        app.handle_click(58, 2);
        assert!(!loaded(&app).hidden.contains(Facet::Comment));
    }
}
