//! The application shell: menu bar, formula bar, Find & Replace panel, grid, stats panel,
//! status bar, dialogs and toasts. Presentation and wiring only; all data work goes through
//! [`DocumentHost`], [`ViewportService`] and the Ctrl+Arrow [`EdgeSeeker`].
use crate::args::Args;
use crate::clipboard::{tsv_to_html, EguiClipboard, SystemClipboard};
use crate::filter::{FilterDialog, FilterOutcome};
use crate::find_replace::{FindOutcome, FindReplace};
use crate::fmt::{group_digits, short_number};
use crate::format_ui::{
    toggle_patch, DialogOutcome, DialogTab, FormatAction, FormatDialog, FormatUi, NumFmtKind,
};
use crate::grid_view::{selected_ranges, GridAction, GridView, Palette, Whole, MAC};
use crate::host::{
    same_clipboard, unsupported, DemoHost, DocumentHost, EditOp, HostEvent, PasteKind, SaveKind,
    SheetOp, HTML_CLIPBOARD_LIMIT,
};
use crate::insert_delete::{
    direct_op, InsDelDialog, InsDelKind, InsDelOp, InsDelOutcome, CONFIRM_LIMIT,
};
use crate::keymap::{grid_command, shortcut_label, Command, FormatCmd};
use crate::links_dialog::{LinksDialog, LinksOutcome};
use crate::native_menu::MenuAction;
#[cfg(target_os = "macos")]
use crate::native_menu::{self, Gate, MenuState, TextKey};
use crate::notifier::EguiNotifier;
use crate::paste_special::{PasteSpecialDialog, PasteSpecialOutcome};
use crate::save_guard::{open_warning, save_action, SaveAction};
use crate::settings::{Settings, ThemeChoice};
use crate::sheet_tabs::{SheetCmd, SheetTabs, SheetsState, TabEvent};
use crate::sort_dialog::{SortDialog, SortOutcome};
use egui::{vec2, Color32, Context, Event, Key, Modifiers, RichText};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{a1, parse_a1, CellRange, CellRef, Col, ColumnStats, RangeSummary, SearchQuery};
use vg_core::{Notifier, SortKey, SortKind};
use vg_grid::{Cursor, EdgeSeeker, NavKey, Selection, ViewportService};

/// A double-click fill waiting for the search for the end of the adjacent data.
#[derive(Copy, Clone)]
struct FillDown {
    source: CellRange,
    /// The right-hand column to try when the left one has no data to follow.
    try_right: Option<Col>,
}

/// The background search for [`FillDown`]: Ctrl+Down semantics that only follow a contiguous run.
fn fill_seeker(model: Arc<dyn vg_core::GridModel>, notify: Arc<dyn Notifier>) -> EdgeSeeker {
    let m = model.clone();
    let fast: vg_grid::EdgeFn =
        Arc::new(move |from, _key, cancel| vg_grid::scan_fill_end(&*m, from, cancel));
    EdgeSeeker::new(model, Some(fast), notify)
}

/// Hands a clipboard or undo chord to the focused text field as the key event egui reads.
#[cfg(target_os = "macos")]
fn replay_in_text_field(ctx: &Context, k: TextKey) {
    let (key, shift) = match k {
        TextKey::Cut => {
            ctx.input_mut(|i| i.events.push(Event::Cut));
            return;
        }
        TextKey::Copy => {
            ctx.input_mut(|i| i.events.push(Event::Copy));
            return;
        }
        TextKey::Paste => {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            return;
        }
        TextKey::SelectAll => (Key::A, false),
        TextKey::Undo => (Key::Z, false),
        TextKey::Redo => (Key::Z, true),
    };
    let modifiers = Modifiers {
        shift,
        ..Modifiers::MAC_CMD
    };
    ctx.input_mut(|i| {
        i.events.push(Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        });
    });
}

const TOAST_TIME: Duration = Duration::from_secs(5);
/// A Ctrl+Arrow jump running longer than this shows "Searching for data edge…".
const JUMP_STATUS_AFTER: Duration = Duration::from_millis(150);
/// Demo sizes offered in the UI.
pub const DEMO_BIG: (u64, Col) = (100_000_000, 30);
pub const DEMO_SMALL: (u64, Col) = (1_000_000, 26);

/// Startup configuration.
#[derive(Clone, Debug, Default)]
pub struct AppOptions {
    pub args: Args,
    pub settings: Settings,
    /// Where settings are saved on exit (`None` in tests).
    pub settings_path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
enum OpenReq {
    Demo(u64, Col),
    File(PathBuf),
}

/// A pending cut: the clipboard copy is being built, or is on the clipboard and the next paste
/// of that text moves the cells.
#[derive(Clone, Debug)]
enum Cut {
    Copying(CellRange),
    /// `text` is shared with the host event that delivered it (never copied).
    Ready {
        range: CellRange,
        text: Arc<str>,
    },
}

#[derive(Clone, Debug)]
struct Toast {
    text: String,
    error: bool,
    until: Instant,
}

/// Find & Replace state: the panel (Ctrl+F / Ctrl+H) and the hits of the last search.
#[derive(Default)]
pub struct FindState {
    pub panel: FindReplace,
    /// Hits of `query`, in the order the host reported them.
    pub hits: Vec<CellRef>,
    /// The sheet of each hit (parallel to `hits`) for a Workbook-scope search; empty when
    /// every hit is on the active sheet.
    pub hit_sheets: Vec<u32>,
    /// Index of the hit the grid is on.
    pub current: Option<usize>,
    /// More hits may still arrive.
    pub searching: bool,
    /// The query `hits` answer; `None` before the first search or once the data changed.
    pub query: Option<SearchQuery>,
    /// After Replace, continue at the first refreshed hit after this cell.
    resume_after: Option<CellRef>,
    /// The sheet `resume_after` is on.
    resume_sheet: u32,
    /// Shown instead of the hit count until the next search ("Replaced 12 cells").
    note: Option<String>,
}

impl FindState {
    /// Forgets the hits (the rows moved or the data changed); the next Enter searches again.
    fn reset_hits(&mut self) {
        self.hits.clear();
        self.hit_sheets.clear();
        self.current = None;
        self.searching = false;
        self.query = None;
        self.resume_after = None;
    }

    /// Status text for the panel: "3 of 1,204", "10,000+" when capped, "No matches".
    pub fn status(&self) -> String {
        if let Some(n) = &self.note {
            return n.clone();
        }
        if self.query.is_none() {
            return String::new();
        }
        if self.searching && self.hits.is_empty() {
            return "Searching…".into();
        }
        let n = self.hits.len();
        if n == 0 {
            return "No matches".into();
        }
        let more = if n >= crate::host::DEMO_SEARCH_LIMIT {
            "+"
        } else {
            ""
        };
        format!(
            "{} of {}{more}",
            self.current.map_or(0, |c| c + 1),
            group_digits(n as u64)
        )
    }
}

/// A save waiting for the user's answer about what it would drop or lose.
struct SavePrompt {
    kind: SaveKind,
    action: SaveAction,
    /// Sheets the save will split into several worksheets (and what that breaks), as
    /// `DocumentHost::split_before_save` lists them; shown apart from what is not kept.
    split: Vec<String>,
}

/// Excel's rows per worksheet, as the split confirmation prints it.
const MAX_XLSX_ROWS: &str = "1,048,576";

/// Lines of a dialog list shown before "and N more".
const LIST_LINES: usize = 8;

/// A paste-special choice not answered by a paste event within this long is forgotten.
const PASTE_KIND_TTL: Duration = Duration::from_secs(5);

struct StatsView {
    col: Col,
    name: String,
    stats: Option<Box<ColumnStats>>,
    /// The data changed since `stats` was requested: ask again (the old numbers stay shown
    /// until the new ones arrive).
    stale: bool,
}

/// Rows or columns an insert/delete changes.
fn insdel_count(op: InsDelOp) -> u64 {
    match op {
        InsDelOp::InsertRows { count, .. } | InsDelOp::DeleteRows { count, .. } => count,
        InsDelOp::InsertCols { count, .. } | InsDelOp::DeleteCols { count, .. } => count as u64,
    }
}

/// The vastgrid application.
pub struct VastgridApp {
    pub grid: GridView,
    host: Option<Box<dyn DocumentHost>>,
    svc: Option<ViewportService>,
    notifier: Option<Arc<EguiNotifier>>,
    pending_open: Option<OpenReq>,
    /// A host handed in by [`VastgridApp::open_host`], installed on the next frame.
    pending_host: Option<Box<dyn DocumentHost>>,
    /// Ctrl+Arrow searches of the open document, off the UI thread.
    seeker: Option<EdgeSeeker>,
    /// Fill-handle double-click searches (end of the adjacent column's data), off the UI thread.
    fill_seeker: Option<EdgeSeeker>,
    /// The double-click fill waiting for `fill_seeker`.
    fill_dbl: Option<FillDown>,
    /// When the running jump started (status-bar notice) and the model epoch it started on.
    jump_since: Option<Instant>,
    jump_epoch: u64,
    /// The row count was exact when the jump started (a file still indexing changes its epoch
    /// constantly, so `jump_epoch` is only compared once indexing has finished).
    jump_exact: bool,
    /// One-time context setup (options) done.
    configured: bool,
    /// An open request waiting for "Discard unsaved changes?".
    confirm_open: Option<OpenReq>,
    /// Recent files found missing by the background check of the Open Recent menu.
    recent_missing: HashSet<PathBuf>,
    /// Answer of that check, while it runs.
    recent_rx: Option<mpsc::Receiver<Vec<PathBuf>>>,
    /// What `name_box` was formatted for: (top-left, bottom-right, active cell).
    name_box_for: Option<(Cursor, Cursor, Cursor)>,
    clipboard: Box<dyn SystemClipboard>,
    pub settings: Settings,
    settings_path: Option<PathBuf>,
    pub find: FindState,
    goto: Option<(String, bool)>,
    filter: Option<FilterDialog>,
    sort: Option<SortDialog>,
    /// Insert > PivotTable: the field list.
    pub pivot: Option<crate::pivot_panel::PivotPanel>,
    /// A pivot being computed in the background (from the field list, or a refresh).
    pivot_run: Option<PivotRun>,
    /// The Edit Links dialog.
    links: Option<LinksDialog>,
    insdel: Option<InsDelDialog>,
    /// Open Recent checked for missing files since its menu last opened.
    recent_checked: bool,
    stats: Option<StatsView>,
    summary: Option<RangeSummary>,
    /// Hash of the selected ranges and model epoch the current summary answers.
    summary_for: Option<u64>,
    toasts: Vec<Toast>,
    actions: Vec<GridAction>,
    /// Charts of the active sheet, floating over the grid.
    pub charts: crate::chart_view::ChartLayer,
    /// The sheet tabs: a name being edited, a tab being dragged, their dialogs.
    pub tabs: SheetTabs,
    /// The Edit Chart window, with the chart generation it last followed.
    pub chart_panel: Option<crate::chart_panel::ChartPanel>,
    chart_panel_gen: u64,
    /// The cell selection while a chart is selected: when it changes, the cells are what the
    /// user works on again.
    chart_cells: Option<Selection>,
    /// Formula-bar text: (cell, ticket it answered, text). Kept while a refresh for the same
    /// cell is pending, cleared when the app itself changes data.
    formula: Option<(Cursor, u64, String)>,
    /// Outstanding edit-text request: (cell, model epoch, ticket).
    formula_req: Option<(Cursor, u64, u64)>,
    name_box: String,
    /// The formula bar's text field while not editing (reused, refilled on change).
    formula_buf: String,
    /// Colour emoji over the formula bar's text.
    bar_emoji: crate::emoji::EmojiLayer,
    cut: Option<Cut>,
    /// The Paste Special dialog.
    paste_special: Option<PasteSpecialDialog>,
    /// Formatting toolbar state, the Format Cells dialog and the format painter.
    format: FormatUi,
    /// The selection the format painter was armed on.
    painter_from: Vec<CellRange>,
    /// What the next paste event pastes (set by the Paste Special dialog, which then asks the
    /// system for the clipboard).
    paste_kind: Option<(PasteKind, Instant)>,
    /// Give the grid the keyboard and ask the system for the clipboard once no modal covers
    /// it (a modal layer keeps focus off the widgets under it), after Paste Special's OK.
    paste_request: bool,
    /// Give the grid the keyboard back once a closed dialog no longer covers it.
    refocus_grid: bool,
    /// Frames spent asking for that focus.
    focus_tries: u8,
    /// Dismissible yellow info bar lines (what the opened file loses or cannot recalculate).
    info_bar: Option<Vec<String>>,
    /// Save waiting for "Save anyway" / "Save As…".
    save_prompt: Option<SavePrompt>,
    /// Tooltip of the fill drag: what it was computed for and the text.
    fill_tip: Option<((CellRange, CellRange, bool), Option<String>)>,
    title: String,
    applied_theme: Option<ThemeChoice>,
    index_progress: Option<f32>,
    show_about: bool,
    confirm_close: bool,
    allow_close: bool,
    /// The native macOS menu bar; `None` where the in-window menu is used.
    #[cfg(target_os = "macos")]
    native_menu: Option<native_menu::NativeMenu>,
}

impl VastgridApp {
    pub fn new(opts: AppOptions) -> Self {
        let pending_open = match (&opts.args.file, opts.args.demo) {
            (Some(p), _) => Some(OpenReq::File(p.clone())),
            (None, Some((r, c))) => Some(OpenReq::Demo(r, c)),
            (None, None) => None,
        };
        VastgridApp {
            grid: GridView::new(),
            host: None,
            svc: None,
            notifier: None,
            pending_open,
            pending_host: None,
            seeker: None,
            fill_seeker: None,
            fill_dbl: None,
            jump_since: None,
            jump_epoch: 0,
            jump_exact: true,
            configured: false,
            confirm_open: None,
            recent_missing: HashSet::new(),
            recent_rx: None,
            name_box_for: None,
            clipboard: Box::new(EguiClipboard),
            settings: opts.settings,
            settings_path: opts.settings_path,
            find: FindState::default(),
            goto: None,
            filter: None,
            sort: None,
            pivot: None,
            pivot_run: None,
            links: None,
            insdel: None,
            recent_checked: false,
            stats: None,
            summary: None,
            summary_for: None,
            toasts: Vec::new(),
            actions: Vec::new(),
            charts: Default::default(),
            tabs: SheetTabs::default(),
            chart_panel: None,
            chart_panel_gen: 0,
            chart_cells: None,
            formula: None,
            formula_req: None,
            name_box: String::new(),
            formula_buf: String::new(),
            bar_emoji: Default::default(),
            cut: None,
            paste_special: None,
            format: FormatUi::default(),
            painter_from: Vec::new(),
            paste_kind: None,
            paste_request: false,
            refocus_grid: false,
            focus_tries: 0,
            info_bar: None,
            save_prompt: None,
            fill_tip: None,
            title: String::new(),
            applied_theme: None,
            index_progress: None,
            show_about: false,
            #[cfg(target_os = "macos")]
            native_menu: None,
            confirm_close: false,
            allow_close: false,
        }
    }

    /// Whether the Format Cells dialog is open (tests).
    pub fn format_dialog_open(&self) -> bool {
        self.format.dialog.is_some()
    }

    /// The open document, if any.
    pub fn host(&self) -> Option<&dyn DocumentHost> {
        self.host.as_deref()
    }

    /// The open document, to change it without the UI (tests).
    pub fn host_mut(&mut self) -> Option<&mut (dyn DocumentHost + 'static)> {
        self.host.as_deref_mut()
    }

    /// The viewport service of the open document, if any.
    pub fn service(&self) -> Option<&ViewportService> {
        self.svc.as_ref()
    }

    /// Blocks until the viewport service has answered the latest request (tests and headless
    /// screenshots only; the UI never waits).
    pub fn wait_for_fetch(&self, timeout: Duration) -> bool {
        match &self.svc {
            Some(s) => s.wait_for(self.grid.last_gen, timeout),
            None => true,
        }
    }

    /// Queues opening the demo table.
    pub fn open_demo(&mut self, rows: u64, cols: Col) {
        self.pending_open = Some(OpenReq::Demo(rows, cols));
    }

    /// Queues opening a file.
    pub fn open_path(&mut self, path: PathBuf) {
        self.pending_open = Some(OpenReq::File(path));
    }

    /// Queues installing an already opened document (embedders and tests with custom hosts).
    pub fn open_host(&mut self, host: Box<dyn DocumentHost>) {
        self.pending_host = Some(host);
    }

    /// Replaces the system clipboard adapter (platform integrations and tests).
    pub fn set_clipboard(&mut self, clipboard: Box<dyn SystemClipboard>) {
        self.clipboard = clipboard;
    }

    /// A cut is waiting for its copy to finish or to be pasted (tests).
    pub fn cut_pending(&self) -> bool {
        self.cut.is_some()
    }

    /// Cancels the host's running jobs. A cancelled copy never reports back, so a cut waiting
    /// for it is dropped here instead of staying in [`Cut::Copying`] forever.
    fn cancel_host_jobs(&mut self) {
        if matches!(self.cut, Some(Cut::Copying(_))) {
            self.cut = None;
        }
        if let Some(h) = &mut self.host {
            h.cancel_jobs();
        }
    }

    /// A fill-handle double click is still searching for the end of the adjacent data (tests).
    pub fn fill_down_pending(&self) -> bool {
        self.fill_dbl.is_some()
    }

    /// A Ctrl+Arrow jump is queued or running.
    pub fn jump_pending(&self) -> bool {
        self.seeker.as_ref().is_some_and(EdgeSeeker::busy)
    }

    /// What the app is still waiting for off the UI thread, if anything: a queued open, the
    /// viewport fetch, the cell text for an editor (F2), a host job (including selection summaries and loading, see
    /// [`DocumentHost::busy`]), a PivotTable being computed, a Ctrl+Arrow jump or a fill-handle search. Tests and headless
    /// tools run frames until this is `None` (the UI never waits); the text names the work for
    /// a timeout message.
    pub fn background_work(&self) -> Option<&'static str> {
        if self.pending_open.is_some() || self.pending_host.is_some() {
            return Some("opening a document");
        }
        if self
            .svc
            .as_ref()
            .is_some_and(|s| s.generation() < self.grid.last_gen)
        {
            return Some("viewport fetch");
        }
        if self.grid.edit_pending() {
            return Some("cell text for the editor");
        }
        if let Some(h) = self.host.as_deref() {
            if h.busy() {
                return Some(h.job_status().map_or("background job", |j| j.label));
            }
        }
        if self.pivot_run.is_some() {
            return Some("PivotTable");
        }
        if self.jump_pending() {
            return Some("Ctrl+Arrow jump");
        }
        if self.fill_down_pending() {
            return Some("fill-handle double click");
        }
        None
    }

    /// Recent toast texts (tests).
    pub fn toast_texts(&self) -> Vec<&str> {
        self.toasts.iter().map(|t| t.text.as_str()).collect()
    }

    fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toasts.push(Toast {
            text: text.into(),
            error,
            until: Instant::now() + TOAST_TIME,
        });
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    fn notifier(&mut self, ctx: &Context) -> Arc<EguiNotifier> {
        self.notifier
            .get_or_insert_with(|| Arc::new(EguiNotifier::new(ctx.clone())))
            .clone()
    }

    fn install(&mut self, host: Box<dyn DocumentHost>, ctx: &Context) {
        let notify: Arc<dyn Notifier> = self.notifier(ctx);
        self.svc = None; // detaches the old worker (it exits once its fetch returns)
        self.seeker = None; // cancels a running jump and detaches its thread (never waits)
                            // Dialogs and panels of the old document.
        self.goto = None;
        self.filter = None;
        self.sort = None;
        self.close_pivot();
        self.insdel = None;
        self.confirm_open = None;
        self.paste_special = None;
        self.paste_kind = None;
        self.paste_request = false;
        self.info_bar = None;
        self.save_prompt = None;
        self.fill_tip = None;
        self.svc = Some(ViewportService::new(host.grid(), notify.clone()));
        self.fill_seeker = Some(fill_seeker(host.grid(), notify.clone()));
        self.fill_dbl = None;
        self.seeker = Some(EdgeSeeker::new(host.grid(), host.edge_fn(), notify));
        self.jump_since = None;
        self.host = Some(host);
        self.charts.reset();
        self.tabs = SheetTabs::default();
        self.chart_panel = None;
        self.grid.reset();
        self.find.reset_hits();
        self.find.note = None;
        self.stats = None;
        self.summary = None;
        self.summary_for = None;
        self.formula = None;
        self.formula_req = None;
        self.cut = None;
        self.index_progress = None;
        self.name_box_for = None;
        ctx.memory_mut(|m| m.request_focus(GridView::id()));
    }

    /// The rows under view coordinates moved (sort, filter, clear): anything that remembers a
    /// view row is now stale.
    fn view_changed(&mut self) {
        let shape = self.shape();
        self.grid.sel.clamp(shape);
        self.grid.vp.clamp(&self.grid.metrics, shape);
        self.formula = None;
        self.formula_req = None;
        self.summary_for = None;
        self.find.reset_hits();
        self.cut = None;
        self.cancel_jump();
        self.mark_stats_stale();
        if !self.host.as_ref().is_some_and(|h| h.view_active()) {
            // The sort/filter is gone (cleared, undone, or it failed): drop the header marks.
            self.grid.sort_mark = None;
            self.grid.filter_mark = false;
        }
        if self.grid.editor.is_some() {
            self.grid.cancel_edit();
            self.toast(
                "The rows changed order while you were editing; the edit was not applied.",
                true,
            );
        }
    }

    fn process_open(&mut self, ctx: &Context) {
        if let Some(host) = self.pending_host.take() {
            self.install(host, ctx);
        }
        let Some(req) = self.pending_open.take() else {
            return;
        };
        // Text typed into the cell editor counts as an edit: commit it first so the document is
        // dirty (and the confirm dialog appears) instead of silently losing the text.
        self.commit_open_editor(ctx);
        if self.host.as_ref().is_some_and(|h| h.is_dirty()) {
            // Ask first (drop, Open, Open Recent, Open Demo); the latest request wins.
            self.confirm_open = Some(req);
            ctx.request_repaint();
            return;
        }
        self.open_req(req, ctx);
    }

    /// Commits the open cell editor, as clicking away would, and applies the resulting edit now
    /// (before an open or a save looks at the document's dirty state or content).
    fn commit_open_editor(&mut self, ctx: &Context) {
        if self.grid.editor.is_none() {
            return;
        }
        let shape = self.shape();
        self.grid.commit_edit(0, 0, shape, &mut self.actions);
        self.apply_actions(ctx);
    }

    /// Opens `req` now, replacing the current document.
    fn open_req(&mut self, req: OpenReq, ctx: &Context) {
        match req {
            OpenReq::Demo(rows, cols) => {
                let host = DemoHost::new(rows, cols, self.notifier(ctx));
                self.install(Box::new(host), ctx);
            }
            OpenReq::File(path) => self.open_file(&path, ctx),
        }
    }

    #[cfg(feature = "doc")]
    fn open_file(&mut self, path: &Path, ctx: &Context) {
        match crate::host::doc::DocHost::open(path, self.notifier(ctx)) {
            Ok(h) => {
                self.install(Box::new(h), ctx);
                self.settings.add_recent(path);
                self.save_settings();
            }
            Err(e) => self.toast(format!("Could not open {}: {e}", path.display()), true),
        }
    }

    #[cfg(not(feature = "doc"))]
    fn open_file(&mut self, path: &Path, _ctx: &Context) {
        self.toast(
            format!(
                "Can't open {}: this build has no file support (built without the `doc` \
                 feature). Try the demo table instead.",
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into()
                ),
            ),
            true,
        );
    }

    fn save_settings(&self) {
        if let Some(p) = &self.settings_path {
            let _ = self.settings.save(p);
        }
    }

    fn apply_theme(&mut self, ctx: &Context) {
        if self.applied_theme == Some(self.settings.theme) {
            return;
        }
        self.applied_theme = Some(self.settings.theme);
        ctx.set_theme(match self.settings.theme {
            ThemeChoice::System => egui::ThemePreference::System,
            ThemeChoice::Light => egui::ThemePreference::Light,
            ThemeChoice::Dark => egui::ThemePreference::Dark,
        });
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let accent = Palette::new(theme == egui::Theme::Dark).accent;
            ctx.style_mut_of(theme, |s| {
                s.spacing.item_spacing = vec2(8.0, 5.0);
                s.spacing.button_padding = vec2(8.0, 3.0);
                s.visuals.selection.bg_fill = accent.gamma_multiply(0.35);
                s.visuals.selection.stroke.color = accent;
                s.visuals.hyperlink_color = accent;
                s.visuals.window_corner_radius = egui::CornerRadius::same(8);
                s.visuals.menu_corner_radius = egui::CornerRadius::same(6);
                s.visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(4);
                s.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(4);
                s.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(4);
                s.visuals.widgets.active.corner_radius = egui::CornerRadius::same(4);
            });
        }
    }

    fn shape(&self) -> vg_core::Shape {
        self.svc
            .as_ref()
            .map(|s| s.model().shape())
            .unwrap_or_default()
    }

    /// Keeps the chart layer in step with the document; Delete removes the selected chart, Esc
    /// stops moving it or deselects it (before the grid sees those keys).
    fn chart_keys(&mut self, ctx: &Context) {
        let notify: Arc<dyn Notifier> = self.notifier(ctx);
        let Some(host) = self.host.as_deref() else {
            return;
        };
        self.charts.sync(host, &notify);
        // Moved by a menu, Go To, Find ... since the chart was selected.
        self.release_chart();
        let Some(index) = self.charts.selected_index() else {
            return;
        };
        let grid_keys = ctx.memory(|m| m.focused().is_none_or(|f| f == GridView::id()));
        if self.modal_open() || self.grid.editor.is_some() || !grid_keys {
            return;
        }
        // Any other key is for the cells (also one that finds the selection where it wants
        // it): the chart lets go, so that the next Delete is theirs. Undo, redo and save work on
        // the document.
        let cells = ctx.input(|i| {
            i.events.iter().any(|e| match e {
                Event::Text(_) | Event::Paste(_) | Event::Cut | Event::Copy => true,
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => match key {
                    Key::Delete | Key::Backspace | Key::Escape => false,
                    Key::Z | Key::Y | Key::S => !modifiers.command,
                    _ => true,
                },
                _ => false,
            })
        });
        if cells {
            self.charts.deselect();
            return;
        }
        let (del, esc) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::Delete)
                    || i.consume_key(Modifiers::NONE, Key::Backspace),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if esc {
            if self.charts.dragging() {
                self.charts.cancel_drag();
            } else {
                self.charts.deselect();
            }
        }
        if del {
            self.chart_action(crate::chart_view::ChartAction::Delete(index));
        }
    }

    /// Either a chart is selected or the cells are: lets go of the chart when the cell
    /// selection changed.
    fn release_chart(&mut self) {
        if self.charts.selected_index().is_none() {
            self.chart_cells = None;
            return;
        }
        match &self.chart_cells {
            None => self.chart_cells = Some(self.grid.sel.clone()),
            Some(s) if *s != self.grid.sel => {
                self.charts.deselect();
                self.chart_cells = None;
            }
            Some(_) => {}
        }
    }

    /// Carries out what the user did to a chart.
    fn chart_action(&mut self, a: crate::chart_view::ChartAction) {
        use crate::chart_view::ChartAction as A;
        let Some(h) = self.host.as_mut() else {
            return;
        };
        let done = match a {
            A::Anchor(index, to) => h.set_chart_anchor(index, to),
            A::Delete(index) => {
                self.charts.deselect();
                h.delete_chart(index)
            }
            A::Edit(index) => {
                self.edit_chart(index);
                Ok(())
            }
        };
        if let Err(e) = done {
            self.toast(e, true);
        }
    }

    /// Opens the Edit Chart window on chart `index` of the document.
    fn edit_chart(&mut self, index: usize) {
        let Some(h) = self.host.as_ref() else {
            return;
        };
        let Some((_, chart)) = h.charts().into_iter().find(|c| c.0 == index) else {
            return;
        };
        let active = h.active_sheet();
        let sheet = h.sheets().into_iter().find(|t| t.id == active);
        let name = sheet.map(|t| t.name).unwrap_or_default();
        self.chart_panel_gen = h.charts_generation();
        self.chart_panel = Some(crate::chart_panel::ChartPanel::new(index, chart, name));
    }

    /// The Edit Chart window, kept in step with the document.
    fn chart_ui(&mut self, ctx: &Context) {
        let Some(panel) = &mut self.chart_panel else {
            return;
        };
        let Some(h) = self.host.as_mut() else {
            return;
        };
        // Its sheet may be renamed while the window is open.
        let active = h.active_sheet();
        if let Some(t) = h.sheets().into_iter().find(|t| t.id == active) {
            panel.sheet = t.name;
        }
        let g = h.charts_generation();
        if self.chart_panel_gen != g {
            self.chart_panel_gen = g;
            match h.charts().into_iter().find(|c| c.0 == panel.index) {
                Some((_, now)) => panel.follow(&now),
                // Deleted, or on another sheet.
                None => {
                    self.chart_panel = None;
                    return;
                }
            }
        }
        let mut open = true;
        let mut outcome = crate::chart_panel::ChartOutcome::None;
        egui::Window::new("Edit Chart")
            .collapsible(true)
            .resizable(true)
            .default_pos(ctx.screen_rect().right_top() + vec2(-520.0, 120.0))
            .open(&mut open)
            .show(ctx, |ui| outcome = panel.ui(ui));
        use crate::chart_panel::ChartOutcome as O;
        match outcome {
            O::Apply(c) => {
                if let Err(e) = h.set_chart(panel.index, *c) {
                    panel.error = Some(e);
                }
            }
            O::Close => self.chart_panel = None,
            O::None if !open => self.chart_panel = None,
            O::None => {}
        }
    }

    /// Insert > chart: a chart of `kind` over the selected cells.
    fn insert_chart(&mut self, kind: vg_core::ChartKind) {
        let Some(range) = selected_ranges(&self.grid.sel).into_iter().next() else {
            return;
        };
        if range.rows() == 1 && range.cols() == 1 {
            self.toast(
                "Select the cells to chart first (with their headings)",
                true,
            );
            return;
        }
        let Some(h) = self.host.as_mut() else {
            return;
        };
        if let Err(e) = h.insert_chart(kind, range) {
            self.toast(e, true);
        }
    }

    /// A dialog that owns the keyboard is open (Go To, Filter, Sort, Insert/Delete, a
    /// confirmation): global shortcuts and grid keys wait until it closes.
    fn modal_open(&self) -> bool {
        self.goto.is_some()
            || self.filter.is_some()
            || self.sort.is_some()
            || self.insdel.is_some()
            || self.paste_special.is_some()
            || self.format.dialog.is_some()
            || self.save_prompt.is_some()
            || self.confirm_close
            || self.confirm_open.is_some()
            || self.tabs.modal_open()
    }

    /// Once per context: egui's built-in Ctrl+Minus / Ctrl+Plus / Ctrl+= zoom would also fire
    /// on Excel's Delete (Ctrl+-) and Insert (Ctrl+Shift+=) shortcuts.
    fn configure(&mut self, ctx: &Context) {
        if !self.configured {
            self.configured = true;
            ctx.options_mut(|o| o.zoom_with_keyboard = false);
        }
    }

    /// Runs one frame of the UI (called by eframe and by the UI tests).
    pub fn ui(&mut self, ctx: &Context) {
        self.configure(ctx);
        self.notifier(ctx);
        self.apply_theme(ctx);
        self.process_open(ctx);
        self.poll(ctx);
        self.poll_recent();
        self.drain_jumps(ctx);
        self.drain_fill_down();
        self.global_shortcuts(ctx);
        self.dropped_files(ctx);
        self.close_guard(ctx);
        let shape = self.shape();
        self.grid
            .commit_if_focus_left(ctx, shape, &mut self.actions);
        let pal = Palette::new(ctx.style().visuals.dark_mode);
        // Open dialogs get the keyboard: Enter / Esc must not also reach the grid.
        self.grid.keys_blocked = self.modal_open();

        if (self.paste_request || self.refocus_grid) && !self.modal_open() {
            // A closing modal keeps focus off the grid for a frame or two: ask until it sticks.
            if ctx.memory(|m| m.has_focus(GridView::id())) || self.focus_tries >= 10 {
                self.refocus_grid = false;
                self.focus_tries = 0;
                if std::mem::take(&mut self.paste_request) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                }
            } else {
                self.focus_tries += 1;
                ctx.memory_mut(|m| m.request_focus(GridView::id()));
                ctx.request_repaint();
            }
        }
        self.pump_native_menu(ctx);
        if !self.native_menu_active() {
            self.menu_bar(ctx);
        }
        self.info_bar(ctx);
        self.grid.fill_enabled = self
            .host
            .as_ref()
            .is_some_and(|h| h.supports(EditOp::FillSeries) && !h.view_active());
        if self.host.is_some() {
            self.format_bar(ctx);
            self.formula_bar(ctx);
            if self.find.panel.open {
                self.find_panel(ctx);
            }
        }
        self.status_bar(ctx, &pal);
        self.sheet_tabs(ctx);
        if self.stats.is_some() {
            self.stats_panel(ctx, &pal);
        }
        self.chart_keys(ctx);
        self.grid.extent = self.charts.extent();
        let can_chart = self.can_edit(EditOp::Charts);
        let mut chart_action = None;
        let dark = ctx.style().visuals.dark_mode;
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(pal.bg))
            .show(ctx, |ui| {
                if let Some(svc) = &self.svc {
                    let rect = ui.available_rect_before_wrap();
                    if let Some((c, _, text)) = &self.formula {
                        self.grid.set_active_formula(*c, text);
                    }
                    self.grid.show(ui, rect, svc, &pal, &mut self.actions);
                    chart_action = self.charts.show(ui, &self.grid, can_chart, dark);
                } else {
                    self.empty_state(ui);
                }
            });
        self.release_chart();
        if let Some(a) = chart_action {
            self.chart_action(a);
        }
        if self.grid.take_cancel_jump() {
            self.cancel_jump();
        }
        self.fill_tooltip(ctx);
        self.dialogs(ctx);
        self.confirm_open_dialog(ctx);
        self.paste_special_dialog(ctx);
        self.format_dialog(ctx);
        self.links_dialog(ctx);
        self.save_prompt_dialog(ctx);
        self.show_toasts(ctx);
        self.apply_actions(ctx);
        self.refresh_stats();
        self.request_summary(ctx);
        self.update_title(ctx);
        self.track_window(ctx);
        let busy = self.host.as_ref().is_some_and(|h| h.job_status().is_some());
        if busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if let Some(t) = self.jump_since {
            // Wake up to show the "Searching for data edge…" notice.
            ctx.request_repaint_after(JUMP_STATUS_AFTER.saturating_sub(t.elapsed()));
        }
    }

    /// Queues a Ctrl+Arrow jump on the background seeker. Without Shift it starts from the
    /// active cell, with Shift from the selection's moving corner.
    fn push_jump(&mut self, key: NavKey, extend: bool) {
        let epoch = self.svc.as_ref().map_or(0, |s| s.model().epoch());
        let Some(seeker) = &mut self.seeker else {
            return;
        };
        let sel = &self.grid.sel;
        let (active, corner) = (sel.active_cell(), sel.active);
        if !seeker.busy() {
            self.jump_since = Some(Instant::now());
        }
        self.jump_epoch = epoch;
        self.jump_exact = self
            .svc
            .as_ref()
            .is_none_or(|s| s.model().shape().rows_exact);
        seeker.push(active, corner, key, extend);
    }

    /// Applies finished Ctrl+Arrow jumps without waiting for running ones. A jump
    /// started on an older model epoch is cancelled (not while a file is still indexing, when
    /// the epoch moves constantly and the target stays meaningful; the epoch indexing ends on
    /// becomes the new baseline).
    ///
    /// Jumps and plain arrow keys are not ordered against each other: Ctrl+Down followed by
    /// Down in the same frame moves Down first and lands the jump when it finishes (the jump
    /// starts from where the selection was when Ctrl+Down was pressed).
    fn drain_jumps(&mut self, ctx: &Context) {
        let Some(svc) = &self.svc else {
            return;
        };
        let shape = svc.model().shape();
        let epoch = svc.model().epoch();
        let Some(seeker) = &mut self.seeker else {
            return;
        };
        if self.jump_since.is_none() {
            return;
        }
        if shape.rows_exact && !self.jump_exact {
            self.jump_exact = true;
            self.jump_epoch = epoch;
        }
        if shape.rows_exact && epoch != self.jump_epoch {
            seeker.cancel();
        }
        let mut moved = false;
        // Never wait on the UI thread for a jump.
        while let Some(m) = seeker.poll(Duration::ZERO) {
            self.grid.sel.jump_to(m.target, m.extend, shape);
            moved = true;
        }
        if moved {
            self.grid.reveal_corner(shape);
            ctx.request_repaint();
        }
        if !seeker.busy() {
            self.jump_since = None;
        }
    }

    /// Starts the search for the end of the data next to `source` (double-click on the fill
    /// handle): the column to its left first, then the one to its right.
    fn start_fill_down(&mut self, source: CellRange) {
        let shape = self.shape();
        let Some(seeker) = &mut self.fill_seeker else {
            return;
        };
        let left = source.c0.checked_sub(1);
        let right = (source.c1 + 1 < shape.cols).then_some(source.c1 + 1);
        let Some(col) = left.or(right) else {
            return;
        };
        seeker.cancel();
        let from = Cursor::new(source.r1, col);
        seeker.push(from, from, NavKey::CtrlDown, false);
        self.fill_dbl = Some(FillDown {
            source,
            try_right: left.and(right),
        });
    }

    /// Applies a finished double-click fill search: fills `source` down to the end of the
    /// adjacent data, or tries the right-hand column when the left one had none.
    fn drain_fill_down(&mut self) {
        let (Some(seeker), Some(f)) = (&mut self.fill_seeker, self.fill_dbl) else {
            return;
        };
        let Some(m) = seeker.poll(Duration::ZERO) else {
            return;
        };
        let source = f.source;
        if m.target.row > source.r1 {
            self.fill_dbl = None;
            let target = CellRange {
                r1: m.target.row,
                ..source
            };
            // Like a finished drag: Excel selects what it filled.
            self.grid.sel = Selection::cell(target.r0, target.c0);
            self.grid.sel.click(target.r1, target.c1, true, false);
            self.cut = None;
            self.formula = None;
            self.find.reset_hits();
            self.summary_for = None;
            self.mark_stats_stale();
            if let Some(host) = &mut self.host {
                if let Err(e) = host.fill_series(source, target, false) {
                    self.toast(e, true);
                }
            }
        } else if let Some(col) = f.try_right {
            self.fill_dbl = Some(FillDown {
                try_right: None,
                ..f
            });
            let from = Cursor::new(source.r1, col);
            seeker.push(from, from, NavKey::CtrlDown, false);
        } else {
            self.fill_dbl = None;
        }
    }

    /// Drops queued and running Ctrl+Arrow jumps (Esc, a click, an edit, a view change).
    fn cancel_jump(&mut self) {
        self.fill_dbl = None;
        if let Some(s) = &mut self.fill_seeker {
            s.cancel();
        }
        if let Some(s) = &mut self.seeker {
            if self.jump_since.is_some() {
                s.cancel();
            }
        }
        self.jump_since = None;
    }

    fn poll(&mut self, ctx: &Context) {
        let Some(host) = &mut self.host else {
            return;
        };
        let mut pending_view = false;
        let mut renumbered = false;
        for ev in host.poll() {
            match ev {
                HostEvent::ViewChanged => pending_view = true,
                HostEvent::SheetsRenumbered => renumbered = true,
                HostEvent::Stats { col, stats } => {
                    if let Some(sv) = &mut self.stats {
                        if sv.col == col {
                            sv.stats = Some(stats);
                        }
                    }
                }
                HostEvent::Summary(s) => self.summary = Some(s),
                HostEvent::SearchHits { hits, sheets, done } => {
                    if self.find.query.is_none() {
                        continue; // results of a search that no longer applies
                    }
                    let f = &mut self.find;
                    f.hits.extend(hits);
                    f.hit_sheets.extend(sheets);
                    f.searching = !done;
                    if f.current.is_none() && !f.hits.is_empty() {
                        let sheet_of = |f: &FindState, i: usize| {
                            f.hit_sheets.get(i).copied().unwrap_or(f.resume_sheet)
                        };
                        f.current = match f.resume_after {
                            // After a replace: the first hit past the replaced cell, wrapping
                            // to the top once every hit is known.
                            Some(after) => (0..f.hits.len())
                                .find(|&i| {
                                    let h = f.hits[i];
                                    (sheet_of(f, i), h.row, h.col)
                                        > (f.resume_sheet, after.row, after.col)
                                })
                                .or(done.then_some(0)),
                            None => Some(0),
                        };
                        if let Some(i) = f.current {
                            f.resume_after = None;
                            self.show_hit(i, ctx);
                        }
                    }
                }
                HostEvent::Copied {
                    text,
                    cells,
                    html: host_html,
                    cut: native_cut,
                } => {
                    // O(1) here apart from the clipboard itself: the host counted the cells and
                    // the cut shares the text.
                    if let Some(Cut::Copying(range)) = self.cut.take() {
                        // Excel semantics: the source is cleared when the cut is pasted.
                        self.cut = Some(Cut::Ready {
                            range,
                            text: text.clone(),
                        });
                        self.toast("Cut: paste to move the cells", false);
                    } else if native_cut {
                        // The host moves the cells itself on the next paste.
                        self.toast("Cut: paste to move the cells", false);
                    } else if cells > 1000 {
                        self.toast("Copied to the clipboard", false);
                    }
                    let html =
                        if self.clipboard.supports_html() && text.len() <= HTML_CLIPBOARD_LIMIT {
                            // The host's own table (formats, raw values) beats one rebuilt from
                            // the text.
                            host_html.map_or_else(|| tsv_to_html(&text), |h| h.to_string())
                        } else {
                            String::new()
                        };
                    self.clipboard.put(ctx, &text, &html);
                }
                HostEvent::Replaced { cells: n, skipped } => {
                    let mut msg = format!(
                        "Replaced {} cell{}",
                        group_digits(n),
                        if n == 1 { "" } else { "s" }
                    );
                    if skipped > 0 {
                        msg = format!(
                            "{msg} ({} skipped: formula-column or invalid results)",
                            group_digits(skipped)
                        );
                    }
                    self.find.reset_hits();
                    self.find.note = Some(msg.clone());
                    self.formula = None;
                    if let Some(sv) = &mut self.stats {
                        sv.stale = true;
                    }
                    self.toast(msg, false);
                }
                HostEvent::Saved(p) => {
                    self.toast(format!("Saved {}", p.display()), false);
                }
                HostEvent::Warnings {
                    dropped,
                    not_recalculated,
                } => self.info_bar = open_warning(&dropped, &not_recalculated),
                HostEvent::Dropped(features) => {
                    self.toast(
                        format!(
                            "Saved. These features were not saved: {}",
                            features.join(", ")
                        ),
                        false,
                    );
                }
                HostEvent::SaveWarnings(w) => {
                    self.toast(format!("Saved with changes: {}", w.join("; ")), true);
                }
                HostEvent::LinkCounts(c) => {
                    if let Some(d) = &mut self.links {
                        d.set_counts(&c);
                    }
                }
                HostEvent::Notice(text) => {
                    self.toast(text, false);
                    // An update that ended: the cells and the dialog show the new state.
                    self.refresh_links_dialog();
                    self.data_changed();
                }
                HostEvent::IndexProgress(f) => {
                    self.index_progress = (f < 1.0).then_some(f);
                    if f >= 1.0 {
                        // Statistics asked for while indexing saw only part of the file.
                        if let Some(sv) = &mut self.stats {
                            sv.stale = true;
                        }
                    }
                }
                HostEvent::Error(e) => {
                    // A failed copy job cannot complete a pending cut.
                    if matches!(self.cut, Some(Cut::Copying(_))) {
                        self.cut = None;
                    }
                    self.toasts.push(Toast {
                        text: e,
                        error: true,
                        until: Instant::now() + TOAST_TIME,
                    });
                }
            }
        }
        if renumbered {
            // The same sheet, but another model of it.
            self.attach_grid(ctx);
            self.find.reset_hits();
            // What is open for a sheet, a pivot or a chart knows it by its old id or index.
            self.tabs = Default::default();
            self.close_pivot();
            self.chart_panel = None;
        }
        if pending_view {
            self.view_changed();
        }
    }

    fn text_focus(ctx: &Context) -> bool {
        ctx.memory(|m| m.focused())
            .is_some_and(|id| id != GridView::id())
    }

    /// Shortcuts that work wherever the keyboard focus is (and with no document open): Open,
    /// Save, Find, Replace, Go To, and Undo / Redo unless a text field has focus (text fields
    /// have their own undo). Their key events are consumed so the grid does not see them.
    fn global_shortcuts(&mut self, ctx: &Context) {
        if self.modal_open() {
            return; // the dialog's own fields get the keys (Ctrl+Z in a text field, ...)
        }
        let has_doc = self.host.is_some();
        let text_focus = Self::text_focus(ctx);
        let cmds: Vec<Command> = ctx.input_mut(|i| {
            let mut out = Vec::new();
            if i.events.is_empty() {
                return out;
            }
            i.events.retain(|e| {
                let Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = e
                else {
                    return true;
                };
                let cmd = grid_command(*key, *modifiers, MAC);
                let global = match cmd {
                    Some(Command::Open | Command::Save) => true,
                    Some(Command::Find | Command::Replace | Command::GoTo) => has_doc,
                    Some(Command::Undo | Command::Redo) => has_doc && !text_focus,
                    _ => false,
                };
                if let (true, Some(c)) = (global, cmd) {
                    out.push(c);
                }
                !global
            });
            out
        });
        for c in cmds {
            self.run_command(c, ctx);
        }
    }

    /// Performs a menu item: the one place both the in-window menu and the native macOS menu
    /// bar end up in. Keyboard commands shared with the grid go through [`Self::run_command`].
    pub fn run_menu_action(&mut self, action: MenuAction, ctx: &Context) {
        match action {
            MenuAction::Open => self.open_dialog(),
            MenuAction::OpenRecent(n) => {
                if let Some(p) = self.settings.recent.get(n) {
                    self.pending_open = Some(OpenReq::File(p.clone()));
                }
            }
            MenuAction::ClearRecent => {
                self.settings.recent.clear();
                self.save_settings();
            }
            MenuAction::OpenDemo(big) => {
                let (rows, cols) = if big { DEMO_BIG } else { DEMO_SMALL };
                self.open_demo(rows, cols);
            }
            MenuAction::SaveCsv => self.save_dialog(SaveKind::Csv, ctx),
            MenuAction::SaveXlsx => self.save_dialog(SaveKind::Xlsx, ctx),
            MenuAction::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            MenuAction::Cut => {
                self.charts.deselect();
                self.actions.push(GridAction::Cut)
            }
            MenuAction::Copy => self.actions.push(GridAction::Copy),
            MenuAction::Paste => {
                self.charts.deselect();
                ctx.memory_mut(|m| m.request_focus(GridView::id()));
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            }
            MenuAction::ClearContents => match self.charts.selected_index() {
                Some(id) => self.chart_action(crate::chart_view::ChartAction::Delete(id)),
                None => self
                    .actions
                    .push(GridAction::Clear(selected_ranges(&self.grid.sel))),
            },
            MenuAction::SelectAll => {
                self.charts.deselect();
                let shape = self.shape();
                self.grid.sel.select_all(shape);
                self.cancel_jump();
            }
            MenuAction::Cmd(cmd) => self.run_command(cmd, ctx),
            MenuAction::Sort => self.open_sort_dialog(),
            MenuAction::Filter => {
                let col = self.grid.sel.active_cell().col;
                self.actions.push(GridAction::OpenFilter(col));
            }
            MenuAction::ClearSortFilter => self.actions.push(GridAction::ClearFilter),
            MenuAction::InsertChart(kind) => self.insert_chart(kind),
            MenuAction::EditChart => {
                if let Some(i) = self.charts.selected_index() {
                    self.edit_chart(i);
                }
            }
            MenuAction::InsertPivot => self.open_pivot(),
            MenuAction::RefreshPivot => self.refresh_pivot(),
            MenuAction::EditLinks => self.open_links_dialog(),
            MenuAction::Sheet(c) => {
                if let Some(id) = self.host.as_ref().map(|h| h.active_sheet()) {
                    self.sheet_command(c, id, ctx);
                }
            }
            MenuAction::SetTheme(t) => {
                if t != self.settings.theme {
                    self.settings.theme = t;
                    self.save_settings();
                }
            }
            MenuAction::ToggleFreezeFirstColumn => {
                let frozen = self.grid.metrics.frozen_cols == 0;
                self.grid.metrics.frozen_cols = u32::from(frozen);
                let f = self.grid.metrics.frozen_cols;
                self.grid.vp.first_col = self.grid.vp.first_col.max(f);
            }
            MenuAction::ToggleColumnStats => {
                if self.stats.is_some() {
                    self.stats = None;
                } else {
                    let col = self.grid.sel.active_cell().col;
                    self.actions.push(GridAction::Stats(col));
                }
            }
            MenuAction::ResetColumnWidths => {
                self.grid.metrics.col_w.clear();
                self.grid.col_log.clear();
            }
            MenuAction::About => self.show_about = true,
        }
        ctx.request_repaint();
    }

    fn can_edit(&self, op: EditOp) -> bool {
        self.host.as_ref().is_some_and(|h| h.supports(op))
    }

    fn can_refresh_pivot(&self) -> bool {
        let cell = self.grid.sel.active_cell();
        let at = CellRef {
            row: cell.row,
            col: cell.col,
        };
        self.pivot_run.is_none() && self.host.as_ref().is_some_and(|h| h.pivot_at(at).is_some())
    }

    /// What the enabled and checked marks of the menu items depend on.
    #[cfg(target_os = "macos")]
    fn menu_state(&self) -> MenuState {
        let supports = |op| self.host.as_ref().is_some_and(|h| h.supports(op));
        MenuState {
            has_doc: self.host.is_some(),
            can_paste_special: supports(EditOp::PasteSpecial),
            can_replace: supports(EditOp::Replace),
            can_fill_down: supports(EditOp::FillDown),
            can_fill_right: supports(EditOp::FillRight),
            can_insert_delete: supports(EditOp::InsertDelete),
            can_format: self.can_format(),
            can_chart: supports(EditOp::Charts),
            can_edit_chart: supports(EditOp::Charts) && self.charts.selected_index().is_some(),
            can_pivot: supports(EditOp::Pivots),
            can_refresh_pivot: self.can_refresh_pivot(),
            view_active: self.host.as_ref().is_some_and(|h| h.view_active()),
            theme: self.settings.theme,
            frozen_first_col: self.grid.metrics.frozen_cols > 0,
            stats_shown: self.stats.is_some(),
            sheets: self.sheets_state(),
        }
    }

    /// The native menu bar is installed, so the in-window one is not drawn.
    fn native_menu_active(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.native_menu.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Installs the native menu bar (macOS; elsewhere a no-op). Call once the event loop runs.
    pub fn install_native_menu(&mut self, ctx: &Context) {
        #[cfg(target_os = "macos")]
        {
            self.native_menu = native_menu::NativeMenu::install(ctx);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = ctx;
    }

    /// Runs what was chosen in the native menu and refreshes its enabled marks.
    fn pump_native_menu(&mut self, ctx: &Context) {
        #[cfg(target_os = "macos")]
        {
            let Some(menu) = &self.native_menu else {
                return;
            };
            let chosen = menu.drain();
            for a in chosen {
                // Asked per action: the one before may have opened a dialog.
                match native_menu::gate(a, self.modal_open(), self.text_field_focused(ctx)) {
                    Gate::Run => self.run_menu_action(a, ctx),
                    Gate::Replay(k) => replay_in_text_field(ctx, k),
                    Gate::Ignore => {}
                }
            }
            let state = self.menu_state();
            let recent = self.settings.recent.clone();
            if let Some(menu) = &mut self.native_menu {
                menu.sync(&state, &recent);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = ctx;
    }

    /// A cell or the formula bar is being edited: the keyboard belongs to a text field.
    #[cfg(target_os = "macos")]
    fn text_field_focused(&self, ctx: &Context) -> bool {
        self.grid.editor.is_some()
            || ctx.memory(|m| m.focused().is_some_and(|id| id != GridView::id()))
    }

    /// Runs an application-level shortcut or menu command.
    fn run_command(&mut self, cmd: Command, ctx: &Context) {
        match cmd {
            Command::Open => self.open_dialog(),
            Command::Save => self.save_dialog(SaveKind::Csv, ctx),
            _ if self.host.is_none() => {}
            Command::Find | Command::Replace | Command::GoTo => {
                // The panel or dialog takes the keyboard: keep what was typed, like Excel.
                let shape = self.shape();
                self.grid.commit_edit(0, 0, shape, &mut self.actions);
                match cmd {
                    Command::GoTo => self.goto = Some((String::new(), true)),
                    _ => {
                        let replace = cmd == Command::Replace
                            && self
                                .host
                                .as_ref()
                                .is_some_and(|h| h.supports(EditOp::Replace));
                        self.find.panel.show(replace);
                    }
                }
            }
            Command::Cancel => {
                // Esc: the marquee of a pending cut goes away (a later paste copies), as does
                // a pending Ctrl+Arrow jump. The selection stays.
                self.cut = None;
                self.format.painter = None;
                self.cancel_jump();
            }
            Command::PasteSpecial => {
                if self
                    .host
                    .as_ref()
                    .is_some_and(|h| h.supports(EditOp::PasteSpecial))
                {
                    let shape = self.shape();
                    self.grid.commit_edit(0, 0, shape, &mut self.actions);
                    self.paste_special = Some(PasteSpecialDialog::default());
                } else {
                    self.toast(unsupported(EditOp::PasteSpecial), true);
                }
            }
            Command::Format(f) => self.format_command(f, ctx),
            Command::Undo => self.undo(ctx),
            Command::Redo => self.redo(ctx),
            Command::FillDown => self.fill(true),
            Command::FillRight => self.fill(false),
            Command::InsertCells => self.insert_delete(InsDelKind::Insert),
            Command::DeleteCells => self.insert_delete(InsDelKind::Delete),
            Command::ToggleFilter => {
                if self.host.as_ref().is_some_and(|h| h.view_active()) {
                    self.actions.push(GridAction::ClearFilter);
                } else {
                    let col = self.grid.sel.active_cell().col;
                    self.actions.push(GridAction::OpenFilter(col));
                }
            }
            // Grid-local commands (navigation, editing) are handled by the grid itself.
            _ => {}
        }
        ctx.request_repaint();
    }

    /// The data changed under view coordinates without a sort/filter (edit, fill, insert or
    /// delete, undo): cached texts and search hits are stale.
    fn data_changed(&mut self) {
        self.formula = None;
        self.cut = None;
        self.summary_for = None;
        self.find.reset_hits();
        self.cancel_jump();
        self.mark_stats_stale();
    }

    /// The column statistics answer data that changed: ask again on this frame.
    fn mark_stats_stale(&mut self) {
        if let Some(sv) = &mut self.stats {
            sv.stale = true;
        }
    }

    /// Re-requests stale column statistics (the old numbers stay until the new ones arrive).
    fn refresh_stats(&mut self) {
        let (Some(sv), Some(svc), Some(host)) = (&mut self.stats, &self.svc, &mut self.host) else {
            return;
        };
        if !sv.stale {
            return;
        }
        sv.stale = false;
        let m = svc.model();
        if sv.col >= m.shape().cols {
            self.stats = None;
            return;
        }
        sv.name = m.col_header(sv.col);
        host.column_stats(sv.col);
    }

    /// Undo and redo restore data and row/column layouts, and custom column widths with them
    /// (see [`crate::col_widths`]).
    fn undo(&mut self, ctx: &Context) {
        let before = self.shape().cols;
        let Some(h) = &mut self.host else { return };
        let sheet = h.active_sheet();
        let done = h.undo();
        if !done {
            self.toast("Nothing to undo", false);
        }
        if !self.sheet_changed(sheet, ctx) {
            let after = self.shape().cols;
            self.grid
                .col_log
                .undone(&mut self.grid.metrics, before, after);
        }
        self.data_changed();
        self.grid.clear_header_cache();
    }

    fn redo(&mut self, ctx: &Context) {
        let before = self.shape().cols;
        let Some(h) = &mut self.host else { return };
        let sheet = h.active_sheet();
        let done = h.redo();
        if !done {
            self.toast("Nothing to redo", false);
        }
        if !self.sheet_changed(sheet, ctx) {
            let after = self.shape().cols;
            self.grid
                .col_log
                .redone(&mut self.grid.metrics, before, after);
        }
        self.data_changed();
        self.grid.clear_header_cache();
    }

    /// Ctrl+D (`down`) / Ctrl+R. As in Excel, a single-row selection copies the row above it
    /// into the selection and a taller one copies its top row down (columns likewise for
    /// Ctrl+R); the host gets the source and target rows together.
    fn fill(&mut self, down: bool) {
        let op = if down {
            EditOp::FillDown
        } else {
            EditOp::FillRight
        };
        let Some(host) = &mut self.host else {
            return;
        };
        if !host.supports(op) {
            self.toast(unsupported(op), true);
            return;
        }
        let r = self.grid.sel.range();
        let range = if down && r.rows() == 1 {
            if r.r0 == 0 {
                return; // nothing above the first row
            }
            CellRange { r0: r.r0 - 1, ..r }
        } else if !down && r.cols() == 1 {
            if r.c0 == 0 {
                return;
            }
            CellRange { c0: r.c0 - 1, ..r }
        } else {
            r
        };
        let result = if down {
            host.fill_down(range)
        } else {
            host.fill_right(range)
        };
        match result {
            Ok(()) => self.data_changed(),
            Err(e) => self.toast(e, true),
        }
    }

    /// Ctrl++ / Ctrl+-: whole-row or whole-column selections are inserted / deleted at once,
    /// anything else asks with the Insert / Delete dialog.
    fn insert_delete(&mut self, kind: InsDelKind) {
        let Some(host) = &self.host else {
            return;
        };
        if !host.supports(EditOp::InsertDelete) {
            self.toast(unsupported(EditOp::InsertDelete), true);
            return;
        }
        let shape = self.shape();
        if shape.rows == 0 || shape.cols == 0 {
            return;
        }
        if !self.grid.sel.extra.is_empty() {
            // Excel's message for Ctrl+- / Ctrl++ on a Ctrl+click multi-selection.
            self.toast("This command cannot be used on multiple selections.", true);
            return;
        }
        let r = self.grid.sel.range();
        let full_rows = r.c0 == 0 && r.c1 + 1 >= shape.cols;
        let full_cols = r.r0 == 0 && r.r1 + 1 >= shape.rows;
        match direct_op(kind, r, full_rows, full_cols) {
            // Huge edits (the whole table, millions of rows) are confirmed with the dialog.
            Some(op) if (full_rows && full_cols) || insdel_count(op) > CONFIRM_LIMIT => {
                let rows = matches!(
                    op,
                    InsDelOp::InsertRows { .. } | InsDelOp::DeleteRows { .. }
                );
                let (verb, what) = match (kind, rows) {
                    (InsDelKind::Insert, true) => ("insert", "rows"),
                    (InsDelKind::Insert, false) => ("insert", "columns"),
                    (InsDelKind::Delete, true) => ("delete", "rows"),
                    (InsDelKind::Delete, false) => ("delete", "columns"),
                };
                let note = format!(
                    "This will {verb} {} {what}{}.",
                    group_digits(insdel_count(op)),
                    if full_rows && full_cols && kind == InsDelKind::Delete {
                        " (the whole table)"
                    } else {
                        ""
                    }
                );
                self.insdel = Some(InsDelDialog::confirm(kind, r, rows, note));
            }
            Some(op) => self.apply_insdel(op),
            None => self.insdel = Some(InsDelDialog::new(kind, r)),
        }
    }

    /// Applies an insert/delete of rows or columns and keeps the selection on the same place.
    fn apply_insdel(&mut self, op: InsDelOp) {
        let Some(host) = &mut self.host else {
            return;
        };
        if self.grid.editor.is_some() {
            self.grid.cancel_edit();
        }
        let result = match op {
            InsDelOp::InsertRows { at, count } => host.insert_rows(at, count),
            InsDelOp::DeleteRows { at, count } => host.delete_rows(at, count),
            InsDelOp::InsertCols { at, count } => host.insert_cols(at, count),
            InsDelOp::DeleteCols { at, count } => host.delete_cols(at, count),
        };
        if let Err(e) = result {
            self.toast(e, true);
            return;
        }
        self.data_changed();
        match op {
            InsDelOp::InsertCols { at, count } => {
                self.grid.col_log.insert(&mut self.grid.metrics, at, count);
            }
            InsDelOp::DeleteCols { at, count } => {
                self.grid.col_log.delete(&mut self.grid.metrics, at, count);
            }
            _ => {}
        }
        if matches!(
            op,
            InsDelOp::InsertCols { .. } | InsDelOp::DeleteCols { .. }
        ) {
            self.grid.clear_header_cache();
            self.grid.sort_mark = None;
            // Keep the statistics panel on the same column (closed when it was deleted).
            if let Some(sv) = &mut self.stats {
                match op {
                    InsDelOp::InsertCols { at, count } if sv.col >= at => sv.col += count,
                    InsDelOp::DeleteCols { at, count } if sv.col >= at => {
                        if sv.col - at < count {
                            self.stats = None;
                        } else {
                            sv.col -= count;
                        }
                    }
                    _ => {}
                }
            }
        }
        let shape = self.shape();
        self.grid.sel.clamp(shape);
    }

    /// Starts checking the recent files for existence on a helper thread (once per opening of
    /// the Open Recent menu): the UI never touches the file system.
    fn check_recent(&mut self, ctx: &Context) {
        let paths = self.settings.recent.clone();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("vg-recent-check".into())
            .spawn(move || {
                let missing: Vec<PathBuf> = paths.into_iter().filter(|p| !p.exists()).collect();
                if tx.send(missing).is_ok() {
                    ctx.request_repaint();
                }
            });
        if spawned.is_ok() {
            self.recent_rx = Some(rx);
        }
    }

    fn poll_recent(&mut self) {
        let Some(rx) = &self.recent_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(missing) => {
                self.recent_missing = missing.into_iter().collect();
                self.recent_rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => self.recent_rx = None,
        }
    }

    /// Recent files the Open Recent menu found missing (shown greyed out, never removed).
    pub fn recent_missing(&self) -> &HashSet<PathBuf> {
        &self.recent_missing
    }

    fn open_dialog(&mut self) {
        if let Some(p) = rfd::FileDialog::new()
            .add_filter("Spreadsheets", &["csv", "tsv", "txt", "xlsx"])
            .add_filter("All files", &["*"])
            .pick_file()
        {
            self.pending_open = Some(OpenReq::File(p));
        }
    }

    fn save_dialog(&mut self, kind: SaveKind, ctx: &Context) {
        // Save what the user sees, including text still in the cell editor.
        self.commit_open_editor(ctx);
        let Some(host) = &self.host else {
            return;
        };
        // Known once the file has loaded; never waits for it (an XLSX save that starts earlier
        // reports what it dropped afterwards).
        let split = host.split_before_save(kind);
        match save_action(host.dropped_before_save(kind).as_deref()) {
            SaveAction::Proceed if split.is_empty() => self.pick_and_save(kind, false),
            // Only a split to confirm: "Save" with nothing listed as lost.
            SaveAction::Proceed => {
                let action = SaveAction::Confirm(Vec::new());
                self.save_prompt = Some(SavePrompt {
                    kind,
                    action,
                    split,
                });
            }
            action => {
                self.save_prompt = Some(SavePrompt {
                    kind,
                    action,
                    split,
                })
            }
        }
    }

    /// Asks for the file name and saves. `allow_row_loss`: the user accepted that rows the
    /// file has but that were not loaded are missing from the new file (never the open file).
    fn pick_and_save(&mut self, kind: SaveKind, allow_row_loss: bool) {
        let Some(host) = &mut self.host else {
            return;
        };
        let (name, ext) = match kind {
            SaveKind::Csv => ("CSV", "csv"),
            SaveKind::Xlsx => ("Excel workbook", "xlsx"),
        };
        let stem = host
            .path()
            .and_then(|p| p.file_stem())
            .map_or_else(|| "vastgrid".to_string(), |s| s.to_string_lossy().into());
        let suggested = if allow_row_loss {
            format!("{stem} (partial).{ext}")
        } else {
            format!("{stem}.{ext}")
        };
        if let Some(p) = rfd::FileDialog::new()
            .add_filter(name, &[ext])
            .set_file_name(suggested)
            .save_file()
        {
            if allow_row_loss {
                if host.path() == Some(p.as_path()) {
                    self.toast(
                        "The open file keeps all its rows: choose another file name.",
                        true,
                    );
                    return;
                }
                host.save_allowing_row_loss(&p, kind);
            } else {
                host.save(&p, kind);
            }
        }
    }

    fn dropped_files(&mut self, ctx: &Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if let Some(p) = dropped.first() {
            self.pending_open = Some(OpenReq::File(p.clone()));
            if dropped.len() > 1 {
                let name = p
                    .file_name()
                    .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into());
                self.toast(
                    format!(
                        "{} files were dropped; only the first ({name}) was opened.",
                        dropped.len()
                    ),
                    false,
                );
            }
            ctx.request_repaint();
        }
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if hovering {
            let screen = ctx.screen_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("drop-overlay"),
            ));
            painter.rect_filled(screen, 0.0, Color32::from_black_alpha(140));
            painter.text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                "Drop to open",
                egui::FontId::proportional(28.0),
                Color32::WHITE,
            );
        }
    }

    fn close_guard(&mut self, ctx: &Context) {
        let requested = ctx.input(|i| i.viewport().close_requested());
        if requested && !self.allow_close && self.host.as_ref().is_some_and(|h| h.is_dirty()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm_close = true;
        }
    }

    fn menu_bar(&mut self, ctx: &Context) {
        let label = |c: Command| shortcut_label(c, MAC).unwrap_or_default();
        let clip = |k: &str| {
            if MAC {
                format!("Cmd+{k}")
            } else {
                format!("Ctrl+{k}")
            }
        };
        egui::TopBottomPanel::top("menu").show(ctx, |ui| {
            egui::menu::bar(ui, |ui| {
                let has_doc = self.host.is_some();
                let supports = |op| self.host.as_ref().is_some_and(|h| h.supports(op));
                let can_paste_special = supports(EditOp::PasteSpecial);
                let (can_replace, can_fill_down, can_fill_right, can_insdel) = (
                    supports(EditOp::Replace),
                    supports(EditOp::FillDown),
                    supports(EditOp::FillRight),
                    supports(EditOp::InsertDelete),
                );
                let item = |ui: &mut egui::Ui, enabled: bool, text: &str, sc: &str| {
                    ui.add_enabled(enabled, egui::Button::new(text).shortcut_text(sc))
                        .clicked()
                };
                ui.menu_button("File", |ui| {
                    if item(ui, true, "Open…", label(Command::Open)) {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::Open, ctx);
                    }
                    let recent = ui.menu_button("Open Recent", |ui| {
                        if !self.recent_checked {
                            // Once per opening: find moved or deleted files off the UI thread.
                            self.recent_checked = true;
                            self.check_recent(ctx);
                        }
                        if self.settings.recent.is_empty() {
                            ui.weak("No recent files");
                        }
                        let mut chosen = None;
                        for p in &self.settings.recent {
                            let name = p.file_name().map_or_else(
                                || p.display().to_string(),
                                |n| n.to_string_lossy().into(),
                            );
                            let missing = self.recent_missing.contains(p);
                            let r = ui
                                .add_enabled(!missing, egui::Button::new(name))
                                .on_hover_text(p.display().to_string())
                                .on_disabled_hover_text(format!("{} was not found", p.display()));
                            if r.clicked() {
                                chosen = Some(p.clone());
                            }
                        }
                        if !self.settings.recent.is_empty() {
                            ui.separator();
                            if ui.button("Clear recent files").clicked() {
                                self.settings.recent.clear();
                                self.save_settings();
                                ui.close_menu();
                            }
                        }
                        if let Some(p) = chosen {
                            ui.close_menu();
                            self.pending_open = Some(OpenReq::File(p));
                        }
                    });
                    if recent.inner.is_none() {
                        self.recent_checked = false;
                    }
                    ui.menu_button("Open Demo", |ui| {
                        if ui.button("1,000,000 rows × 26 columns").clicked() {
                            ui.close_menu();
                            self.run_menu_action(MenuAction::OpenDemo(false), ctx);
                        }
                        if ui.button("100,000,000 rows × 30 columns").clicked() {
                            ui.close_menu();
                            self.run_menu_action(MenuAction::OpenDemo(true), ctx);
                        }
                    });
                    ui.separator();
                    if item(ui, has_doc, "Save As CSV…", label(Command::Save)) {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::SaveCsv, ctx);
                    }
                    if item(ui, has_doc, "Save As Excel Workbook…", "") {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::SaveXlsx, ctx);
                    }
                    ui.separator();
                    if ui.button("Exit").clicked() {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::Quit, ctx);
                    }
                });
                ui.menu_button("Edit", |ui| {
                    let mut run = None;
                    for (cmd, text, enabled) in [
                        (Command::Undo, "Undo", has_doc),
                        (Command::Redo, "Redo", has_doc),
                    ] {
                        if item(ui, enabled, text, label(cmd)) {
                            run = Some(cmd);
                        }
                    }
                    ui.separator();
                    if item(ui, has_doc, "Cut", &clip("X")) {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::Cut, ctx);
                    }
                    if item(ui, has_doc, "Copy", &clip("C")) {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::Copy, ctx);
                    }
                    if item(ui, has_doc, "Paste", &clip("V")) {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::Paste, ctx);
                    }
                    if item(
                        ui,
                        can_paste_special,
                        "Paste Special…",
                        label(Command::PasteSpecial),
                    ) {
                        run = Some(Command::PasteSpecial);
                    }
                    if item(ui, has_doc, "Clear Contents", label(Command::ClearContents)) {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::ClearContents, ctx);
                    }
                    ui.separator();
                    for (cmd, text, enabled) in [
                        (Command::FillDown, "Fill Down", can_fill_down),
                        (Command::FillRight, "Fill Right", can_fill_right),
                    ] {
                        if item(ui, enabled, text, label(cmd)) {
                            run = Some(cmd);
                        }
                    }
                    ui.separator();
                    if item(ui, has_doc, "Select All", label(Command::SelectAll)) {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::SelectAll, ctx);
                    }
                    for (cmd, text, enabled) in [
                        (Command::Find, "Find…", has_doc),
                        (Command::Replace, "Replace…", has_doc && can_replace),
                        (Command::GoTo, "Go To…", has_doc),
                    ] {
                        if item(ui, enabled, text, label(cmd)) {
                            run = Some(cmd);
                        }
                    }
                    ui.separator();
                    for (cmd, text) in [
                        (Command::InsertCells, "Insert…"),
                        (Command::DeleteCells, "Delete…"),
                    ] {
                        if item(ui, can_insdel, text, label(cmd)) {
                            run = Some(cmd);
                        }
                    }
                    let delete = SheetCmd::Delete;
                    if item(ui, delete.enabled(&self.sheets_state()), delete.label(), "") {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::Sheet(delete), ctx);
                    }
                    if let Some(cmd) = run {
                        ui.close_menu();
                        self.run_command(cmd, ctx);
                    }
                });
                let sheets = self.sheets_state();
                let sheet_item = |ui: &mut egui::Ui, c: SheetCmd, run: &mut Option<SheetCmd>| {
                    if item(ui, c.enabled(&sheets), c.label(), "") {
                        ui.close_menu();
                        *run = Some(c);
                    }
                };
                let mut sheet_cmd = None;
                ui.menu_button("Format", |ui| {
                    let can = self.can_format();
                    let mut run = None;
                    for (f, text) in [
                        (FormatCmd::FormatCells, "Format Cells…"),
                        (FormatCmd::Bold, "Bold"),
                        (FormatCmd::Italic, "Italic"),
                        (FormatCmd::Underline, "Underline"),
                        (FormatCmd::Strikethrough, "Strikethrough"),
                        (FormatCmd::General, "General"),
                        (FormatCmd::Number, "Number"),
                        (FormatCmd::Currency, "Currency"),
                        (FormatCmd::Percent, "Percentage"),
                        (FormatCmd::Scientific, "Scientific"),
                        (FormatCmd::Date, "Date"),
                        (FormatCmd::Time, "Time"),
                    ] {
                        if item(ui, can, text, label(Command::Format(f))) {
                            run = Some(Command::Format(f));
                        }
                    }
                    ui.separator();
                    for c in [
                        SheetCmd::Rename,
                        SheetCmd::Duplicate,
                        SheetCmd::MoveLeft,
                        SheetCmd::MoveRight,
                        SheetCmd::Hide,
                        SheetCmd::Unhide,
                    ] {
                        sheet_item(ui, c, &mut sheet_cmd);
                    }
                    if let Some(cmd) = run {
                        ui.close_menu();
                        self.run_command(cmd, ctx);
                    }
                });
                ui.menu_button("Insert", |ui| {
                    let can = self.can_edit(EditOp::Charts);
                    let mut run = None;
                    for (kind, text) in [
                        (vg_core::ChartKind::Column, "Column Chart"),
                        (vg_core::ChartKind::Bar, "Bar Chart"),
                        (vg_core::ChartKind::Line, "Line Chart"),
                        (vg_core::ChartKind::Area, "Area Chart"),
                        (vg_core::ChartKind::Pie, "Pie Chart"),
                        (vg_core::ChartKind::Scatter, "Scatter Chart"),
                    ] {
                        if item(ui, can, text, "") {
                            run = Some(kind);
                        }
                    }
                    if let Some(kind) = run {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::InsertChart(kind), ctx);
                    }
                    let selected = self.charts.selected_index().is_some();
                    if item(ui, can && selected, "Edit Chart…", "") {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::EditChart, ctx);
                    }
                    ui.separator();
                    if item(ui, self.can_edit(EditOp::Pivots), "PivotTable…", "") {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::InsertPivot, ctx);
                    }
                    ui.separator();
                    sheet_item(ui, SheetCmd::Insert, &mut sheet_cmd);
                });
                if let Some(c) = sheet_cmd {
                    self.run_menu_action(MenuAction::Sheet(c), ctx);
                }
                ui.menu_button("Data", |ui| {
                    if item(ui, has_doc, "Sort…", "") {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::Sort, ctx);
                    }
                    if item(ui, has_doc, "Filter…", label(Command::ToggleFilter)) {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::Filter, ctx);
                    }
                    let active = self.host.as_ref().is_some_and(|h| h.view_active());
                    if item(ui, active, "Clear sort/filter", "") {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::ClearSortFilter, ctx);
                    }
                    ui.separator();
                    if item(ui, self.can_refresh_pivot(), "Refresh PivotTable", "") {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::RefreshPivot, ctx);
                    }
                    ui.separator();
                    if item(ui, has_doc, "Edit Links…", "") {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::EditLinks, ctx);
                    }
                });
                ui.menu_button("View", |ui| {
                    ui.label(RichText::new("Theme").weak());
                    let mut theme = self.settings.theme;
                    ui.radio_value(&mut theme, ThemeChoice::System, "Follow system");
                    ui.radio_value(&mut theme, ThemeChoice::Light, "Light");
                    ui.radio_value(&mut theme, ThemeChoice::Dark, "Dark");
                    if theme != self.settings.theme {
                        self.settings.theme = theme;
                        self.save_settings();
                    }
                    ui.separator();
                    ui.add_enabled_ui(has_doc, |ui| {
                        let mut frozen = self.grid.metrics.frozen_cols > 0;
                        if ui.checkbox(&mut frozen, "Freeze first column").changed() {
                            self.grid.metrics.frozen_cols = u32::from(frozen);
                            let f = self.grid.metrics.frozen_cols;
                            self.grid.vp.first_col = self.grid.vp.first_col.max(f);
                        }
                        let mut show = self.stats.is_some();
                        if ui.checkbox(&mut show, "Column statistics").changed() {
                            if show {
                                let col = self.grid.sel.active_cell().col;
                                self.actions.push(GridAction::Stats(col));
                            } else {
                                self.stats = None;
                            }
                        }
                        if ui.button("Reset column widths").clicked() {
                            self.grid.metrics.col_w.clear();
                            self.grid.col_log.clear();
                            ui.close_menu();
                        }
                    });
                });
                ui.menu_button("Help", |ui| {
                    if ui.button("About vastgrid").clicked() {
                        ui.close_menu();
                        self.run_menu_action(MenuAction::About, ctx);
                    }
                });
            });
        });
    }

    /// Data > Sort…: a multi-level sort dialog over every column, starting on the active one.
    fn open_sort_dialog(&mut self) {
        let Some(svc) = &self.svc else {
            return;
        };
        let m = svc.model();
        let headers = (0..m.shape().cols).map(|c| m.col_header(c)).collect();
        self.sort = Some(SortDialog::new(self.grid.sel.active_cell().col, headers));
    }

    fn formula_bar(&mut self, ctx: &Context) {
        let shape = self.shape();
        let active = self.grid.sel.active_cell();
        // The viewport worker answers edit-text requests: the UI thread never reads the model.
        // Ask again when the cell or the model's epoch changes; keep showing the last answer
        // for the same cell meanwhile (a file still indexing changes its epoch constantly).
        if let (Some(svc), true) = (&self.svc, shape.rows > 0) {
            let epoch = svc.model().epoch();
            if self
                .formula_req
                .is_none_or(|(c, e, _)| (c, e) != (active, epoch))
            {
                let ticket = svc.request_edit_text(active.row, active.col);
                self.formula_req = Some((active, epoch, ticket));
            }
            if let Some((c, _, ticket)) = self.formula_req {
                let have = self
                    .formula
                    .as_ref()
                    .is_some_and(|f| (f.0, f.1) == (c, ticket));
                if !have {
                    if let Some(t) = svc.edit_text(c.row, c.col, ticket) {
                        self.formula = Some((c, ticket, t.to_string()));
                    }
                }
            }
        }
        let name_id = egui::Id::new("vastgrid-name-box");
        let bar_id = GridView::formula_bar_id();
        if self.grid.editor.is_some() && ctx.memory(|m| m.has_focus(bar_id)) {
            self.grid.editor_keys(ctx, bar_id, shape, &mut self.actions);
            if self.grid.editor.is_none() {
                self.formula = None;
            }
        }
        // The name box text is formatted only when the selection changes (not every frame).
        let (a, b) = self.grid.sel.bounds();
        let key = if shape.rows == 0 {
            (active, active, active)
        } else {
            (a, b, active)
        };
        if !ctx.memory(|m| m.has_focus(name_id)) && self.name_box_for != Some(key) {
            self.name_box_for = Some(key);
            self.name_box = if a == b || shape.rows == 0 {
                a1(active.row, active.col)
            } else {
                format!("{}:{}", a1(a.row, a.col), a1(b.row, b.col))
            };
        }
        let mut go_to: Option<String> = None;
        let mut start_edit: Option<(String, String)> = None;
        // Disjoint borrows for the panel closure.
        let name_box = &mut self.name_box;
        let name_box_for = &mut self.name_box_for;
        let editor = &mut self.grid.editor;
        let formula_buf = &mut self.formula_buf;
        let bar_emoji = &mut self.bar_emoji;
        let fresh_formula = self
            .formula
            .as_ref()
            .filter(|(c, _, _)| *c == active)
            .map(|f| f.2.as_str());
        egui::TopBottomPanel::top("formula").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let r = ui.add(
                    egui::TextEdit::singleline(name_box)
                        .id(name_id)
                        .desired_width(110.0)
                        .font(egui::TextStyle::Monospace),
                );
                crate::a11y::set_label(ctx, r.id, "Name box");
                r.clone()
                    .on_hover_text("Name box: type a cell like B12 and press Enter");
                if r.lost_focus() {
                    // Show the selection again (also after typing without Enter).
                    *name_box_for = None;
                    if ui.input(|i| i.key_pressed(Key::Enter)) {
                        go_to = Some(name_box.trim().to_string());
                    }
                }
                ui.separator();
                ui.label(RichText::new("fx").italics().weak());
                let width = ui.available_width();
                // Multi-line values: Alt+Enter adds a line (see `GridView::editor_keys`), plain
                // Enter commits.
                fn field(text: &mut String, bar_id: egui::Id, width: f32) -> egui::TextEdit<'_> {
                    egui::TextEdit::multiline(text)
                        .id(bar_id)
                        .desired_width(width)
                        .desired_rows(1)
                        .return_key(None)
                        .lock_focus(true)
                }
                match editor {
                    Some(ed) => {
                        let out = field(&mut ed.text, bar_id, width).show(ui);
                        bar_emoji.paint(ui.painter(), &out.galley, out.galley_pos);
                        let r = out.response;
                        crate::a11y::set_label(ctx, r.id, "Formula bar");
                    }
                    None => {
                        // A reused buffer, refilled only when the text changes (no per-frame
                        // allocation). Until the worker has answered for this cell the bar is
                        // read-only, so an edit never starts from a blank stand-in.
                        let ready = fresh_formula.is_some();
                        let fresh = fresh_formula.unwrap_or_default();
                        if formula_buf.as_str() != fresh {
                            formula_buf.clear();
                            formula_buf.push_str(fresh);
                        }
                        let out = ui
                            .add_enabled_ui(ready, |ui| field(formula_buf, bar_id, width).show(ui))
                            .inner;
                        bar_emoji.paint(ui.painter(), &out.galley, out.galley_pos);
                        let r = out.response;
                        crate::a11y::set_label(ctx, r.id, "Formula bar");
                        if r.gained_focus() || r.changed() {
                            start_edit = Some((formula_buf.clone(), fresh.to_owned()));
                        }
                    }
                }
                crate::grid_view::lock_editor_keys(ctx, bar_id);
            });
            ui.add_space(2.0);
        });
        if let Some((text, original)) = start_edit {
            self.grid.begin_edit(text, false);
            if let Some(ed) = &mut self.grid.editor {
                ed.initial = Some(original);
                ed.typed = false;
            }
        }
        if let Some(target) = go_to {
            self.go_to_text(&target);
            ctx.memory_mut(|m| m.request_focus(GridView::id()));
            // The grid gets focus this frame: it must not also see this Enter (and advance).
            ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        }
    }

    /// Go to "B12", "B12:C20" (selects the range) or a row number.
    fn go_to_text(&mut self, text: &str) {
        let shape = self.shape();
        let t = text.trim();
        if let Some((a, b)) = t.split_once(':') {
            if let (Some(a), Some(b)) = (parse_a1(a), parse_a1(b)) {
                self.grid.go_to(a.row, a.col, shape);
                self.grid.sel.active = Cursor::new(
                    b.row.min(shape.rows.saturating_sub(1)),
                    b.col.min(shape.cols.saturating_sub(1)),
                );
                return;
            }
        }
        if let Some(r) = parse_a1(t) {
            self.grid.go_to(r.row, r.col, shape);
            return;
        }
        let digits: String = t.chars().filter(|c| *c != ',' && *c != '_').collect();
        if let Ok(n) = digits.parse::<u64>() {
            if n >= 1 {
                let col = self.grid.sel.active_cell().col;
                self.grid.go_to(n - 1, col, shape);
                return;
            }
        }
        self.toast(format!("“{t}” is not a cell reference or row number"), true);
    }

    /// The Find & Replace panel (Ctrl+F / Ctrl+H) as a top panel.
    fn find_panel(&mut self, ctx: &Context) {
        self.find.panel.status = self.find.status();
        self.find.panel.replace_unavailable = !self
            .host
            .as_ref()
            .is_some_and(|h| h.supports(EditOp::Replace));
        let options = self.find.panel.options;
        if let Some(h) = &mut self.host {
            self.find.panel.options_available = h.supports_find_options();
            // Before the outcome below starts a search or a replacement with them.
            h.set_find_options(options);
        }
        let mut outcome = FindOutcome::None;
        egui::TopBottomPanel::top("find").show(ctx, |ui| {
            ui.add_space(2.0);
            outcome = self.find.panel.ui(ui);
            ui.add_space(2.0);
        });
        if let Some(h) = &mut self.host {
            h.set_find_options(self.find.panel.options);
        }
        match outcome {
            FindOutcome::None => {}
            FindOutcome::Cleared => {
                self.find.reset_hits();
                self.find.note = None;
                if let Some(h) = &mut self.host {
                    h.cancel_search();
                }
            }
            FindOutcome::Search(q) => self.start_search(q),
            FindOutcome::Next | FindOutcome::Prev => {
                let back = outcome == FindOutcome::Prev;
                match self.find.panel.query() {
                    // The data changed since the last search: search again first.
                    Some(q) if self.find.query.as_ref() != Some(&q) => self.start_search(q),
                    _ => self.step_hit(back, ctx),
                }
            }
            FindOutcome::ReplaceOne { query, with } => self.replace_one(query, &with),
            FindOutcome::ReplaceAll { query, with } => {
                if let Some(h) = &mut self.host {
                    if let Err(e) = h.replace_all(query, with) {
                        self.toast(e, true);
                    }
                }
            }
            FindOutcome::Close => {
                self.find.panel.open = false;
                ctx.memory_mut(|m| m.request_focus(GridView::id()));
                // The grid gets focus this frame: this Esc was the panel's.
                ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
            }
        }
    }

    fn start_search(&mut self, q: SearchQuery) {
        self.find.reset_hits();
        self.find.note = None;
        self.find.searching = true;
        self.find.query = Some(q.clone());
        if let Some(h) = &mut self.host {
            h.search(q);
        }
    }

    /// Next (`back` = previous) search hit, wrapping around.
    fn step_hit(&mut self, back: bool, ctx: &Context) {
        let n = self.find.hits.len();
        if n == 0 {
            return;
        }
        self.find.note = None;
        let i = match self.find.current {
            None => 0,
            Some(c) if back => (c + n - 1) % n,
            Some(c) => (c + 1) % n,
        };
        self.find.current = Some(i);
        self.show_hit(i, ctx);
    }

    /// Moves the grid to hit `i`, first switching to its sheet (Workbook-scope searches).
    fn show_hit(&mut self, i: usize, ctx: &Context) {
        let Some(&h) = self.find.hits.get(i) else {
            return;
        };
        if let Some(&sheet) = self.find.hit_sheets.get(i) {
            self.switch_sheet(sheet, ctx);
        }
        let shape = self.shape();
        self.grid.go_to(h.row, h.col, shape);
    }

    /// Makes `id` the sheet the grid shows (a tab click, or Find stepping to a hit on another
    /// sheet). Per-sheet view state (selection, scroll, column widths, statistics) starts
    /// afresh; Find's hits stay for a Workbook-scope search.
    fn switch_sheet(&mut self, id: u32, ctx: &Context) {
        if self.host.as_ref().is_none_or(|h| h.active_sheet() == id) {
            return;
        }
        self.commit_open_editor(ctx);
        let Some(host) = &mut self.host else {
            return;
        };
        if !host.set_active_sheet(id) {
            return;
        }
        self.show_active_sheet(ctx);
    }

    /// Reads the grid of the host's active sheet from now on.
    fn attach_grid(&mut self, ctx: &Context) {
        let notify: Arc<dyn Notifier> = self.notifier(ctx);
        let Some(host) = &self.host else {
            return;
        };
        self.svc = None;
        self.seeker = None;
        self.svc = Some(ViewportService::new(host.grid(), notify.clone()));
        self.fill_seeker = Some(fill_seeker(host.grid(), notify.clone()));
        self.fill_dbl = None;
        self.seeker = Some(EdgeSeeker::new(host.grid(), host.edge_fn(), notify));
        self.jump_since = None;
        self.formula = None;
        self.formula_req = None;
        self.summary_for = None;
        ctx.request_repaint();
    }

    /// Shows the host's active sheet, which is another one than before.
    fn show_active_sheet(&mut self, ctx: &Context) {
        self.attach_grid(ctx);
        self.grid.reset();
        if self.find.panel.options.within == crate::host::FindWithin::Sheet {
            self.find.reset_hits();
        }
        self.stats = None;
        self.summary = None;
        self.cut = None;
        self.name_box_for = None;
    }

    /// Follows the host when its active sheet is no longer `before` (a sheet was added, deleted,
    /// hidden or brought back). Whether it was.
    fn sheet_changed(&mut self, before: u32, ctx: &Context) -> bool {
        let changed = self
            .host
            .as_ref()
            .is_some_and(|h| h.active_sheet() != before);
        if changed {
            self.show_active_sheet(ctx);
        }
        changed
    }

    /// What the sheet commands of the menus depend on.
    fn sheets_state(&self) -> SheetsState {
        let Some(h) = &self.host else {
            return SheetsState::default();
        };
        let tabs = h.sheets();
        let active = h.active_sheet();
        SheetsState {
            editable: h.supports(EditOp::Sheets),
            visible: tabs.len(),
            hidden: h.hidden_sheets().len(),
            at: tabs.iter().position(|t| t.id == active).unwrap_or(0),
        }
    }

    /// Runs a menu command on sheet `id`.
    fn sheet_command(&mut self, c: SheetCmd, id: u32, ctx: &Context) {
        let Some(h) = &self.host else { return };
        let tabs = h.sheets();
        let Some(at) = tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let op = match c {
            SheetCmd::Insert => SheetOp::AddAfter(id),
            SheetCmd::Rename => {
                self.commit_open_editor(ctx);
                self.tabs.start_rename(&tabs[at]);
                return;
            }
            SheetCmd::Duplicate => SheetOp::Duplicate(id),
            SheetCmd::MoveLeft => SheetOp::Move(id, at.saturating_sub(1)),
            SheetCmd::MoveRight => SheetOp::Move(id, at + 1),
            SheetCmd::Hide => SheetOp::Hide(id),
            SheetCmd::Unhide => {
                self.tabs.unhide = true;
                return;
            }
            SheetCmd::Delete if tabs.len() > 1 && h.sheet_has_data(id) => {
                self.tabs.confirm_delete = Some(tabs[at].clone());
                return;
            }
            SheetCmd::Delete => SheetOp::Delete(id),
        };
        self.sheet_op(op, ctx);
    }

    fn sheet_op(&mut self, op: SheetOp, ctx: &Context) {
        self.commit_open_editor(ctx);
        let Some(h) = &mut self.host else { return };
        let before = h.active_sheet();
        if let Err(e) = h.sheet_op(op) {
            self.toast(e, true);
            return;
        }
        self.sheet_changed(before, ctx);
        self.data_changed();
        self.refocus_grid = true;
    }

    /// The sheet tab strip above the status bar (documents that can have several sheets).
    fn sheet_tabs(&mut self, ctx: &Context) {
        let Some(host) = &self.host else {
            return;
        };
        let state = self.sheets_state();
        let tabs = host.sheets();
        if tabs.len() < 2 && !state.editable {
            return;
        }
        let active = host.active_sheet();
        let mut events = Vec::new();
        let mut error = None;
        let strip = &mut self.tabs;
        egui::TopBottomPanel::bottom("sheet-tabs").show(ctx, |ui| {
            egui::ScrollArea::horizontal().show(ui, |ui| {
                ui.horizontal(|ui| {
                    let check = |id: u32, name: &str| host.check_sheet_name(id, name);
                    events = strip.show(ui, &tabs, active, &state, &check, &mut error);
                });
            });
        });
        if let Some(e) = error {
            self.toast(e, true);
        }
        for e in events {
            match e {
                TabEvent::Switch(id) => self.switch_sheet(id, ctx),
                TabEvent::Cmd(c, id) => self.sheet_command(c, id, ctx),
                TabEvent::Do(op) => self.sheet_op(op, ctx),
            }
        }
    }

    /// The yellow info bar about what the opened file cannot keep or recalculate.
    fn info_bar(&mut self, ctx: &Context) {
        let Some(lines) = &self.info_bar else {
            return;
        };
        let dark = ctx.style().visuals.dark_mode;
        let (fill, text) = if dark {
            (
                Color32::from_rgb(84, 72, 16),
                Color32::from_rgb(255, 240, 180),
            )
        } else {
            (
                Color32::from_rgb(255, 244, 191),
                Color32::from_rgb(70, 56, 0),
            )
        };
        let mut dismiss = false;
        egui::TopBottomPanel::top("info-bar")
            .frame(
                egui::Frame::NONE
                    .fill(fill)
                    .inner_margin(egui::Margin::symmetric(8, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_top(|ui| {
                    ui.colored_label(text, "ⓘ");
                    ui.vertical(|ui| {
                        for l in lines {
                            ui.colored_label(text, l);
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        if ui.small_button("✖").on_hover_text("Dismiss").clicked() {
                            dismiss = true;
                        }
                    });
                });
            });
        if dismiss {
            self.info_bar = None;
        }
    }

    /// Tooltip next to the pointer while the fill handle is dragged: the last value the fill
    /// would write.
    fn fill_tooltip(&mut self, ctx: &Context) {
        let Some(f) = self.grid.fill_drag().filter(|f| f.target != f.source) else {
            self.fill_tip = None;
            return;
        };
        let key = (f.source, f.target, f.copy);
        if self.fill_tip.as_ref().is_none_or(|(k, _)| *k != key) {
            let text = self
                .host
                .as_ref()
                .and_then(|h| h.fill_preview(f.source, f.target, f.copy));
            self.fill_tip = Some((key, text));
        }
        let (Some((_, Some(text))), Some(p)) = (&self.fill_tip, ctx.pointer_latest_pos()) else {
            return;
        };
        egui::Area::new(egui::Id::new("fill-tip"))
            .order(egui::Order::Tooltip)
            .fixed_pos(p + vec2(14.0, 16.0))
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(text));
            });
    }

    /// Whether the open document can be formatted.
    fn can_format(&self) -> bool {
        self.host.as_ref().is_some_and(|h| h.supports_formatting())
    }

    /// The format of the active cell.
    fn active_format(&self) -> crate::host::CellFormat {
        let a = self.grid.sel.active_cell();
        self.host
            .as_ref()
            .map(|h| h.cell_format(a.row, a.col))
            .unwrap_or_default()
    }

    /// A formatting shortcut (Ctrl+B ..., Ctrl+1, Ctrl+Shift+$ ...).
    fn format_command(&mut self, cmd: FormatCmd, ctx: &Context) {
        if !self.can_format() {
            self.toast("Formatting is not available for this document", true);
            return;
        }
        let shape = self.shape();
        self.grid.commit_edit(0, 0, shape, &mut self.actions);
        let active = self.active_format();
        match cmd {
            FormatCmd::FormatCells => {
                let merged = {
                    let r = self.grid.sel.range();
                    self.host.as_ref().is_some_and(|h| h.is_merged(r))
                };
                self.format.dialog = Some(FormatDialog::new(active, merged, DialogTab::Number));
            }
            c => {
                if let Some(p) = toggle_patch(c, &active) {
                    self.run_format(vec![FormatAction::Patch(p)], ctx);
                } else if let Some((k, d)) = NumFmtKind::of_shortcut(c) {
                    if let Some(code) = k.code(d) {
                        self.run_format(vec![FormatAction::Number(code)], ctx);
                    }
                }
            }
        }
    }

    /// The selected ranges for a formatting command: a header or Select All selection means
    /// whole columns / rows (one entry per column or row), a plain range stays a range.
    fn format_ranges(&self) -> Vec<CellRange> {
        let ranges = selected_ranges(&self.grid.sel);
        match self.grid.whole_axis() {
            Some(Whole::Cols) => ranges
                .into_iter()
                .map(|r| CellRange {
                    r0: 0,
                    r1: vg_doc::MAX_SHEET_ROW,
                    ..r
                })
                .collect(),
            // Select All: every column of every row (so a saved row format can hold it).
            Some(Whole::All) => vec![CellRange {
                r0: 0,
                r1: vg_doc::MAX_SHEET_ROW,
                c0: 0,
                c1: vg_doc::MAX_SHEET_COL,
            }],
            Some(Whole::Rows) => ranges
                .into_iter()
                .map(|r| CellRange {
                    c0: 0,
                    c1: vg_doc::MAX_SHEET_COL,
                    ..r
                })
                .collect(),
            None => ranges,
        }
    }

    /// Applies toolbar / dialog actions to the selection.
    fn run_format(&mut self, actions: Vec<FormatAction>, ctx: &Context) {
        let ranges = self.format_ranges();
        let primary = self.grid.sel.range();
        let Some(host) = &mut self.host else {
            return;
        };
        for a in actions {
            let r = match a {
                FormatAction::Patch(p) => host.format_cells(&ranges, &p),
                FormatAction::Borders(op, b) => host.format_borders(&ranges, op, b),
                FormatAction::Number(code) => host.format_number(&ranges, &code),
                FormatAction::Merge(kind) => host.merge_cells(primary, kind),
                FormatAction::Unmerge => host.unmerge_cells(primary),
                FormatAction::ClearFormats => host.clear_formats(&ranges),
                FormatAction::Painter => {
                    if self.format.painter.take().is_none() {
                        let a = self.grid.sel.active_cell();
                        self.format.painter = Some(host.cell_format(a.row, a.col));
                        self.painter_from = ranges.clone();
                    }
                    Ok(())
                }
                FormatAction::OpenDialog => {
                    let merged = host.is_merged(primary);
                    let a = self.grid.sel.active_cell();
                    self.format.dialog = Some(FormatDialog::new(
                        host.cell_format(a.row, a.col),
                        merged,
                        DialogTab::Number,
                    ));
                    Ok(())
                }
            };
            if let Err(e) = r {
                self.toast(e, true);
                break;
            }
        }
        self.refocus_grid = true;
        ctx.request_repaint();
    }

    /// The formatting toolbar (under the menu bar).
    fn format_bar(&mut self, ctx: &Context) {
        if !self.can_format() {
            return;
        }
        // Format painter: the next selection (once the mouse is released) gets the format.
        if let Some(f) = self.format.painter.clone() {
            let now = self.format_ranges();
            let down = ctx.input(|i| i.pointer.any_down());
            if now != self.painter_from && !down {
                self.format.painter = None;
                if let Some(h) = &mut self.host {
                    if let Err(e) = h.paint_format(&now, &f) {
                        self.toast(e, true);
                    }
                }
            }
        }
        let fmt = self.active_format();
        let merged = {
            let r = self.grid.sel.range();
            self.host.as_ref().is_some_and(|h| h.is_merged(r))
        };
        let host = self.host.as_ref();
        let check = |code: &str| host.map_or(Ok(()), |h| h.check_number_format(code));
        let mut acts = Vec::new();
        egui::TopBottomPanel::top("format").show(ctx, |ui| {
            ui.add_space(2.0);
            acts = self.format.bar(ui, &fmt, merged, &check);
            ui.add_space(2.0);
        });
        if !acts.is_empty() {
            self.run_format(acts, ctx);
        }
    }

    fn format_dialog(&mut self, ctx: &Context) {
        let Some(d) = &mut self.format.dialog else {
            return;
        };
        let host = self.host.as_ref();
        let check = |code: &str| host.map_or(Ok(()), |h| h.check_number_format(code));
        let mut out = DialogOutcome::None;
        egui::Modal::new(egui::Id::new("format-cells")).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.heading("Format Cells");
            out = d.ui(ui, &check);
        });
        match out {
            DialogOutcome::None => {}
            DialogOutcome::Cancel => {
                self.format.dialog = None;
                self.refocus_grid = true;
            }
            DialogOutcome::Apply(acts) => {
                self.format.dialog = None;
                self.run_format(acts, ctx);
            }
        }
    }

    /// Opens Data > Edit Links…: lists the links; nothing is read until the user asks.
    fn open_links_dialog(&mut self) {
        let Some(h) = &self.host else { return };
        let rows = h.links();
        if rows.is_empty() {
            self.toast("This workbook has no links.", false);
            return;
        }
        self.links = Some(LinksDialog::new(rows));
        // How many formulas read each link is counted in the background.
        if let Some(h) = self.host.as_mut() {
            h.request_link_counts();
        }
    }

    fn refresh_links_dialog(&mut self) {
        let rows = self.host.as_ref().map(|h| h.links());
        if let (Some(d), Some(rows)) = (&mut self.links, rows) {
            d.updating = false;
            d.refresh(rows);
        }
    }

    fn links_dialog(&mut self, ctx: &Context) {
        let Some(d) = &mut self.links else { return };
        let mut out = LinksOutcome::None;
        egui::Modal::new(egui::Id::new("edit-links")).show(ctx, |ui| {
            ui.set_width(460.0);
            out = d.ui(ui);
        });
        match out {
            LinksOutcome::None => {}
            LinksOutcome::Close => {
                self.links = None;
                self.refocus_grid = true;
            }
            LinksOutcome::CancelUpdate => {
                if let Some(h) = self.host.as_mut() {
                    h.cancel_link_update();
                }
            }
            LinksOutcome::Update(i, allow_network) => {
                let r = self.host.as_mut().map(|h| h.update_link(i, allow_network));
                match r {
                    Some(Ok(())) => {
                        if let Some(d) = &mut self.links {
                            d.updating = true;
                        }
                    }
                    Some(Err(e)) => self.toast(e, true),
                    None => {}
                }
            }
            LinksOutcome::ChangeSource(i) => {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("Spreadsheets", &["xlsx", "csv", "tsv"])
                    .add_filter("All files", &["*"])
                    .pick_file()
                {
                    let r = self.host.as_mut().map(|h| h.change_link_source(i, &p));
                    if let Some(Err(e)) = r {
                        self.toast(e, true);
                    }
                    self.refresh_links_dialog();
                }
            }
            LinksOutcome::RemoveUnused => {
                let r = self.host.as_mut().map(|h| h.remove_unused_links());
                match r {
                    Some(Ok(0)) => self.toast("Every link is still read by a formula", false),
                    Some(Ok(n)) => self.toast(
                        format!(
                            "{n} unused {} removed",
                            if n == 1 { "link" } else { "links" }
                        ),
                        false,
                    ),
                    Some(Err(e)) => self.toast(e, true),
                    None => {}
                }
                self.refresh_links_dialog();
            }
            LinksOutcome::Break(i) => {
                let r = self.host.as_mut().map(|h| h.break_link(i));
                match r {
                    Some(Ok(n)) => {
                        self.toast(format!("Link {i} broken: {n} formulas replaced"), false)
                    }
                    Some(Err(e)) => self.toast(e, true),
                    None => {}
                }
                self.refresh_links_dialog();
                self.data_changed();
            }
        }
    }

    fn paste_special_dialog(&mut self, ctx: &Context) {
        let Some(d) = &mut self.paste_special else {
            return;
        };
        let mut out = PasteSpecialOutcome::None;
        egui::Modal::new(egui::Id::new("paste-special")).show(ctx, |ui| {
            ui.set_width(240.0);
            ui.heading("Paste Special");
            ui.add_space(4.0);
            out = d.ui(ui);
        });
        match out {
            PasteSpecialOutcome::None => {}
            PasteSpecialOutcome::Cancel => {
                self.paste_special = None;
                self.refocus_grid = true;
            }
            PasteSpecialOutcome::Paste(kind) => {
                self.paste_special = None;
                // The clipboard text arrives as a paste event a frame or two after the modal
                // is gone (see `paste_request`).
                self.paste_kind = Some((kind, Instant::now()));
                self.paste_request = true;
                ctx.request_repaint();
            }
        }
    }

    /// "Save anyway" / "Save As… (rows will be lost)" before a save that drops something.
    fn save_prompt_dialog(&mut self, ctx: &Context) {
        let Some(p) = &self.save_prompt else {
            return;
        };
        let split = p.split.clone();
        let (kind, row_loss, issues) = match &p.action {
            SaveAction::RowLoss(i) => (p.kind, true, i.clone()),
            SaveAction::Confirm(i) => (p.kind, false, i.clone()),
            SaveAction::Proceed => {
                self.save_prompt = None;
                return;
            }
        };
        let mut go = false;
        let mut cancel = ctx.input(|i| i.key_pressed(Key::Escape));
        egui::Modal::new(egui::Id::new("save-prompt")).show(ctx, |ui| {
            ui.set_width(420.0);
            if row_loss {
                ui.heading("Not every row can be saved");
                ui.label(
                    "Only part of this file was loaded, so saving it would lose rows. \
                     The open file is never overwritten; you can save the loaded part to \
                     another file.",
                );
            } else if issues.is_empty() {
                ui.heading("Large sheet will be split");
            } else {
                ui.heading("Some content will not be saved");
            }
            if !split.is_empty() {
                ui.add_space(4.0);
                ui.label(format!(
                    "An Excel worksheet holds at most {MAX_XLSX_ROWS} rows, so saving will split:"
                ));
                for line in split.iter().take(LIST_LINES) {
                    ui.label(format!("• {line}"));
                }
                if split.len() > LIST_LINES {
                    ui.weak(format!("… and {} more", split.len() - LIST_LINES));
                }
            }
            if !issues.is_empty() {
                ui.add_space(4.0);
                if !row_loss {
                    ui.label("Saving will not keep:");
                }
                for line in issues.iter().take(LIST_LINES) {
                    ui.label(format!("• {line}"));
                }
                if issues.len() > LIST_LINES {
                    ui.weak(format!("… and {} more", issues.len() - LIST_LINES));
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let label = if row_loss {
                    "Save As… (rows will be lost)"
                } else if issues.is_empty() {
                    "Save"
                } else {
                    "Save anyway"
                };
                if ui.button(label).clicked() {
                    go = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if go {
            self.save_prompt = None;
            self.pick_and_save(kind, row_loss);
        } else if cancel {
            self.save_prompt = None;
            self.refocus_grid = true;
        }
    }

    /// Replace: replaces the matches in the current hit's cell, then searches again and moves to
    /// the next hit after it. Without a current hit for this query it searches first.
    fn replace_one(&mut self, query: SearchQuery, with: &str) {
        let hit = self
            .find
            .current
            .filter(|_| self.find.query.as_ref() == Some(&query))
            .and_then(|i| self.find.hits.get(i).copied());
        // A hit on another sheet is replaced there (stepping to it switched the sheet).
        let Some(h) = hit else {
            self.start_search(query);
            return;
        };
        let Some(host) = &mut self.host else {
            return;
        };
        match host.replace_in_cell(h.row, h.col, &query, with) {
            Ok(changed) => {
                if changed {
                    self.data_changed();
                } else {
                    self.toast("The current match no longer matches", false);
                }
                self.start_search(query);
                self.find.resume_after = Some(h);
                self.find.resume_sheet = self.host.as_ref().map_or(0, |host| host.active_sheet());
            }
            Err(e) => self.toast(e, true),
        }
    }

    fn status_bar(&mut self, ctx: &Context, pal: &Palette) {
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let Some(svc) = &self.svc else {
                    ui.weak("Ready");
                    return;
                };
                let shape = svc.model().shape();
                let approx = if shape.rows_exact { "" } else { "~" };
                ui.label(format!(
                    "{approx}{} rows × {} columns",
                    group_digits(shape.rows),
                    group_digits(shape.cols as u64)
                ));
                if self.host.as_ref().is_some_and(|h| h.view_active()) {
                    ui.label(RichText::new("sorted / filtered").color(pal.accent));
                }
                if let Some(f) = self.index_progress {
                    ui.add(
                        egui::ProgressBar::new(f)
                            .desired_width(120.0)
                            .text(format!("Indexing {:.0}%", f * 100.0)),
                    );
                }
                if self
                    .jump_since
                    .is_some_and(|t| t.elapsed() >= JUMP_STATUS_AFTER)
                {
                    ui.separator();
                    ui.spinner();
                    ui.label("Searching for data edge…");
                }
                if self.host.as_ref().is_some_and(|h| h.calculating()) {
                    ui.separator();
                    ui.spinner();
                    ui.label("Calculating…");
                    // The recalculation ends without a host event: keep polling its flag.
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
                let status = self.host.as_ref().and_then(|h| h.job_status());
                if let Some(js) = status {
                    ui.separator();
                    ui.spinner();
                    match js.fraction {
                        Some(f) => {
                            ui.add(egui::ProgressBar::new(f).desired_width(140.0).text(format!(
                                "{} {:.0}%",
                                js.label,
                                f * 100.0
                            )));
                        }
                        None => {
                            ui.label(js.label);
                        }
                    }
                    if ui.small_button("Cancel").clicked() {
                        self.cancel_host_jobs();
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.grid.sel.cell_count() > 1 {
                        if let Some(s) = &self.summary {
                            let pre = if s.approximate { "≈ " } else { "" };
                            if s.numeric > 0 {
                                ui.label(format!("{pre}Sum: {}", short_number(s.sum)));
                                ui.label(format!(
                                    "{pre}Average: {}",
                                    short_number(s.sum / s.numeric as f64)
                                ));
                            }
                            ui.label(format!("{pre}Count: {}", group_digits(s.count)));
                        }
                    }
                });
            });
        });
    }

    fn stats_panel(&mut self, ctx: &Context, pal: &Palette) {
        let mut close = false;
        egui::SidePanel::right("stats")
            .default_width(290.0)
            .min_width(220.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.strong("Column statistics");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("✖").clicked() {
                            close = true;
                        }
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if let Some(sv) = &self.stats {
                        crate::stats_panel::show(ui, &sv.name, sv.stats.as_deref(), pal.accent);
                    }
                });
            });
        if close {
            self.stats = None;
        }
    }

    fn empty_state(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.22).max(16.0));
            ui.label(RichText::new("vastgrid").size(34.0).strong());
            ui.label(
                RichText::new("Open huge CSV and Excel files instantly")
                    .size(15.0)
                    .weak(),
            );
            ui.add_space(18.0);
            let w = 260.0;
            if ui
                .add_sized(
                    [w, 32.0],
                    egui::Button::new(RichText::new("Open file…").size(14.0)),
                )
                .clicked()
            {
                self.open_dialog();
            }
            ui.add_space(4.0);
            if ui
                .add_sized([w, 30.0], egui::Button::new("Open demo: 100,000,000 rows"))
                .clicked()
            {
                self.open_demo(DEMO_BIG.0, DEMO_BIG.1);
            }
            ui.add_space(4.0);
            if ui
                .add_sized([w, 30.0], egui::Button::new("Open demo: 1,000,000 rows"))
                .clicked()
            {
                self.open_demo(DEMO_SMALL.0, DEMO_SMALL.1);
            }
            ui.add_space(14.0);
            ui.weak("or drop a CSV, TSV or XLSX file here");
            if !self.settings.recent.is_empty() {
                ui.add_space(18.0);
                ui.label(RichText::new("Recent").strong());
                let mut chosen = None;
                for p in self.settings.recent.iter().take(6) {
                    let name = p
                        .file_name()
                        .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into());
                    if ui
                        .link(name)
                        .on_hover_text(p.display().to_string())
                        .clicked()
                    {
                        chosen = Some(p.clone());
                    }
                }
                if let Some(p) = chosen {
                    self.pending_open = Some(OpenReq::File(p));
                }
            }
        });
    }

    /// Insert > PivotTable…: the field list for the pivot under the active cell, or for a new
    /// one over the selection.
    fn open_pivot(&mut self) {
        let Some(range) = selected_ranges(&self.grid.sel).into_iter().next() else {
            return;
        };
        let cell = self.grid.sel.active_cell();
        let at = CellRef {
            row: cell.row,
            col: cell.col,
        };
        let Some(h) = self.host.as_ref() else {
            return;
        };
        match h.pivot_draft(at, range) {
            Ok(d) => {
                let at_text = format!("{}{}", vg_core::col_name(at.col), at.row + 1);
                let mut p = crate::pivot_panel::PivotPanel::new(d, at_text);
                p.new_sheet = true;
                self.pivot = Some(p);
            }
            Err(e) => self.toast(e, true),
        }
    }

    /// Data > Refresh PivotTable: recomputes the pivot under the active cell.
    fn refresh_pivot(&mut self) {
        let cell = self.grid.sel.active_cell();
        let at = CellRef {
            row: cell.row,
            col: cell.col,
        };
        let Some(h) = self.host.as_ref() else {
            return;
        };
        let range = CellRange {
            r0: at.row,
            c0: at.col,
            r1: at.row,
            c1: at.col,
        };
        let started = h.pivot_draft(at, range).and_then(|d| {
            let spec = d.spec.clone();
            h.pivot_job(&d.source, &spec).map(|job| PivotRun {
                job,
                draft: d,
                spec,
                new_sheet: false,
                at,
                from_panel: false,
            })
        });
        match started {
            Ok(r) => self.pivot_run = Some(r),
            Err(e) => self.toast(e, true),
        }
    }

    fn close_pivot(&mut self) {
        self.pivot = None;
        if let Some(r) = self.pivot_run.take() {
            r.job.cancel();
        }
    }

    /// The field list, and the pivot being computed (written once it is done).
    fn pivot_ui(&mut self, ctx: &Context) {
        // Undoing a pivot inserted on a new sheet removes that sheet: show the first one.
        let gone = self.host.as_ref().and_then(|h| {
            let tabs = h.sheets();
            let active = h.active_sheet();
            (!tabs.is_empty() && !tabs.iter().any(|t| t.id == active)).then(|| tabs[0].id)
        });
        if let Some(first) = gone {
            self.switch_sheet(first, ctx);
        }
        if let Some(run) = &self.pivot_run {
            if let Some(p) = self.pivot.as_mut().filter(|_| run.from_panel) {
                p.running = Some(run.job.ctl().progress().fraction());
            }
            if let Some(res) = run.job.try_take() {
                let run = self.pivot_run.take().expect("checked above");
                let result = res.map_err(|e| e.to_string()).and_then(|out| {
                    if let Some(p) = self.pivot.as_mut().filter(|_| run.from_panel) {
                        p.learn_items(&out.layout);
                    }
                    let h = self.host.as_mut().ok_or("no document")?;
                    h.pivot_apply(&run.draft, run.spec.clone(), &out, run.new_sheet, run.at)
                });
                if let Some(p) = self.pivot.as_mut().filter(|_| run.from_panel) {
                    p.running = None;
                }
                match result {
                    Ok((key, sheet)) => {
                        if let Some(p) = self.pivot.as_mut().filter(|_| run.from_panel) {
                            p.error = None;
                            p.draft.existing = Some(key);
                            p.draft.spec = run.spec.clone();
                        }
                        if let Some(id) = sheet {
                            self.switch_sheet(id, ctx);
                        }
                    }
                    Err(e) if e.contains("cancel") => {}
                    Err(e) => match self.pivot.as_mut().filter(|_| run.from_panel) {
                        Some(p) => p.error = Some(e),
                        None => self.toast(e, true),
                    },
                }
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        let Some(panel) = &mut self.pivot else {
            return;
        };
        let mut open = true;
        let mut outcome = crate::pivot_panel::PivotOutcome::None;
        egui::Window::new("PivotTable Fields")
            .collapsible(true)
            .resizable(true)
            .anchor(egui::Align2::RIGHT_TOP, vec2(-16.0, 80.0))
            .open(&mut open)
            .show(ctx, |ui| outcome = panel.ui(ui));
        use crate::pivot_panel::PivotOutcome as O;
        match outcome {
            O::Apply(spec) => {
                let (draft, new_sheet) = (panel.draft.clone(), panel.new_sheet);
                let cell = self.grid.sel.active_cell();
                let started = self
                    .host
                    .as_ref()
                    .ok_or_else(|| "no document".to_string())
                    .and_then(|h| h.pivot_job(&draft.source, &spec));
                match started {
                    Ok(job) => {
                        self.pivot_run = Some(PivotRun {
                            job,
                            draft,
                            spec,
                            new_sheet,
                            at: CellRef {
                                row: cell.row,
                                col: cell.col,
                            },
                            from_panel: true,
                        });
                    }
                    Err(e) => panel.error = Some(e),
                }
            }
            O::Stop => {
                if let Some(r) = self.pivot_run.take() {
                    r.job.cancel();
                }
                panel.running = None;
            }
            O::Close => self.pivot = None,
            O::None if !open => self.pivot = None,
            O::None => {}
        }
    }

    fn dialogs(&mut self, ctx: &Context) {
        self.pivot_ui(ctx);
        self.chart_ui(ctx);
        if self.tabs.modal_open() {
            let hidden = self
                .host
                .as_ref()
                .map_or_else(Vec::new, |h| h.hidden_sheets());
            if let Some(op) = self.tabs.dialogs(ctx, &hidden) {
                self.sheet_op(op, ctx);
            }
            self.refocus_grid = !self.tabs.modal_open();
        }
        if let Some((text, focus)) = &mut self.goto {
            let mut open = true;
            let mut go = false;
            egui::Window::new("Go To")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 80.0))
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label("Cell reference (B12), range (A1:C9) or row number:");
                    let r = ui.add(egui::TextEdit::singleline(text).desired_width(240.0));
                    if *focus {
                        // Repeat until it sticks: a new window is invisible for one frame.
                        r.request_focus();
                        *focus = !r.has_focus();
                    }
                    if (r.lost_focus() || r.has_focus()) && ui.input(|i| i.key_pressed(Key::Enter))
                    {
                        go = true;
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Go").clicked() {
                            go = true;
                        }
                    });
                });
            let esc = ctx.input(|i| i.key_pressed(Key::Escape));
            if go {
                let t = text.clone();
                self.goto = None;
                self.go_to_text(&t);
                ctx.memory_mut(|m| m.request_focus(GridView::id()));
            } else if !open || esc {
                self.goto = None;
                ctx.memory_mut(|m| m.request_focus(GridView::id()));
            }
        }
        if let Some(dlg) = &mut self.filter {
            let mut open = true;
            let mut outcome = FilterOutcome::Open;
            egui::Window::new("Filter")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 80.0))
                .open(&mut open)
                .show(ctx, |ui| outcome = dlg.ui(ui));
            match outcome {
                FilterOutcome::Apply(pred) => {
                    self.filter = None;
                    if let Some(h) = &mut self.host {
                        h.filter(pred);
                        self.grid.filter_mark = true;
                    }
                }
                FilterOutcome::Cancel => self.filter = None,
                FilterOutcome::Open if !open => self.filter = None,
                FilterOutcome::Open => {}
            }
        }
        if let Some(dlg) = &mut self.sort {
            let mut open = true;
            let mut outcome = SortOutcome::None;
            egui::Window::new("Sort")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 80.0))
                .open(&mut open)
                .show(ctx, |ui| outcome = dlg.ui(ui));
            match outcome {
                SortOutcome::Apply(keys) => {
                    self.sort = None;
                    if let (Some(h), Some(first)) = (&mut self.host, keys.first().copied()) {
                        h.sort(keys);
                        self.grid.sort_mark = Some((first.col, first.descending));
                    }
                    ctx.memory_mut(|m| m.request_focus(GridView::id()));
                }
                SortOutcome::Cancel => self.sort = None,
                SortOutcome::None if !open => self.sort = None,
                SortOutcome::None => {}
            }
        }
        if let Some(dlg) = &mut self.insdel {
            let mut open = true;
            let mut outcome = InsDelOutcome::None;
            let title = match dlg.kind {
                InsDelKind::Insert => "Insert",
                InsDelKind::Delete => "Delete",
            };
            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 80.0))
                .open(&mut open)
                .show(ctx, |ui| outcome = dlg.ui(ui));
            match outcome {
                InsDelOutcome::Apply(op) => {
                    self.insdel = None;
                    self.apply_insdel(op);
                }
                InsDelOutcome::Cancel => self.insdel = None,
                InsDelOutcome::None if !open => self.insdel = None,
                InsDelOutcome::None => {}
            }
        }
        if self.show_about {
            egui::Window::new("About vastgrid")
                .collapsible(false)
                .resizable(false)
                .open(&mut self.show_about)
                .show(ctx, |ui| {
                    ui.label(format!("vastgrid {}", env!("CARGO_PKG_VERSION")));
                    ui.label("A fast desktop spreadsheet for huge CSV and XLSX files.");
                    ui.weak("MIT OR Apache-2.0");
                });
        }
        if self.confirm_close {
            egui::Modal::new(egui::Id::new("confirm-close")).show(ctx, |ui| {
                ui.set_width(320.0);
                ui.heading("Discard unsaved changes?");
                ui.label("Your edits have not been saved.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Discard and quit").clicked() {
                        self.allow_close = true;
                        self.confirm_close = false;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_close = false;
                    }
                });
            });
        }
    }

    /// "Discard unsaved changes?" before another document replaces a dirty one.
    fn confirm_open_dialog(&mut self, ctx: &Context) {
        let Some(req) = &self.confirm_open else {
            return;
        };
        let what = match req {
            OpenReq::Demo(..) => "the demo table".to_string(),
            OpenReq::File(p) => p
                .file_name()
                .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into()),
        };
        let mut choice = None;
        egui::Modal::new(egui::Id::new("confirm-open")).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.heading("Discard unsaved changes?");
            ui.label(format!(
                "Your edits have not been saved. Opening {what} discards them."
            ));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Discard and open").clicked() {
                    choice = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(false);
                }
            });
        });
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            choice = choice.or(Some(false));
        }
        match choice {
            Some(true) => {
                if let Some(req) = self.confirm_open.take() {
                    self.open_req(req, ctx);
                }
            }
            Some(false) => self.confirm_open = None,
            None => {}
        }
    }

    fn show_toasts(&mut self, ctx: &Context) {
        let now = Instant::now();
        self.toasts.retain(|t| t.until > now);
        if self.toasts.is_empty() {
            return;
        }
        let next = self.toasts.iter().map(|t| t.until).min().unwrap_or(now);
        ctx.request_repaint_after(next.saturating_duration_since(now));
        let mut dismiss = None;
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, vec2(-16.0, -40.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                for (i, t) in self.toasts.iter().enumerate() {
                    let fill = if t.error {
                        ui.visuals().error_fg_color.gamma_multiply(0.18)
                    } else {
                        ui.visuals().extreme_bg_color
                    };
                    egui::Frame::popup(ui.style()).fill(fill).show(ui, |ui| {
                        ui.set_max_width(380.0);
                        ui.horizontal(|ui| {
                            if t.error {
                                ui.colored_label(ui.visuals().error_fg_color, "⚠");
                            }
                            ui.label(&t.text);
                            if ui.small_button("✖").clicked() {
                                dismiss = Some(i);
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
            });
        if let Some(i) = dismiss {
            self.toasts.remove(i);
        }
    }

    fn apply_actions(&mut self, ctx: &Context) {
        if self.actions.is_empty() {
            return;
        }
        let actions = std::mem::take(&mut self.actions);
        let shape = self.shape();
        if actions.iter().any(|a| {
            matches!(
                a,
                GridAction::SetCell { .. }
                    | GridAction::Clear(_)
                    | GridAction::Paste { .. }
                    | GridAction::FillSeries { .. }
            )
        }) {
            // The formula bar must not offer the pre-edit text as the cell's content, a
            // pending Ctrl+Arrow jump was computed over the old data, Find hits may no longer
            // match and column statistics are out of date. (`cut` stays: a paste uses it.)
            self.formula = None;
            self.cancel_jump();
            self.find.reset_hits();
            self.summary_for = None;
            self.mark_stats_stale();
        }
        let mut jumped = false;
        for a in actions {
            let mut paste_html: Option<String> = None;
            // What this paste pastes: All unless Paste Special asked for the clipboard just now.
            let paste_kind = match (&a, self.paste_kind.take()) {
                (GridAction::Paste { .. }, Some((k, t))) if t.elapsed() < PASTE_KIND_TTL => k,
                (_, Some(keep)) if !matches!(a, GridAction::Paste { .. }) => {
                    self.paste_kind = Some(keep);
                    PasteKind::All
                }
                _ => PasteKind::All,
            };
            let a = match a {
                GridAction::Jump { key, extend } => {
                    self.push_jump(key, extend);
                    jumped = true;
                    continue;
                }
                GridAction::FillDown { source } => {
                    self.start_fill_down(source);
                    continue;
                }
                GridAction::Command(c) => {
                    self.run_command(c, ctx);
                    continue;
                }
                GridAction::InsDel(op) => {
                    self.apply_insdel(op);
                    continue;
                }
                GridAction::Paste { row, col, text } => {
                    if self.host.as_ref().is_some_and(|h| h.wants_html_paste()) {
                        // The host picks between its own snapshot, the HTML table and the text.
                        paste_html = self.clipboard.paste_html(&text);
                        GridAction::Paste { row, col, text }
                    } else {
                        GridAction::Paste {
                            row,
                            col,
                            // A richer clipboard flavour (HTML tables from other spreadsheets)
                            // wins.
                            text: self.clipboard.paste_html_as_tsv(&text).unwrap_or(text),
                        }
                    }
                }
                a => a,
            };
            let Some(host) = &mut self.host else {
                continue;
            };
            let result = match a {
                GridAction::SetCell { row, col, text } => {
                    self.cut = None;
                    host.set_cell(row, col, &text)
                }
                GridAction::Clear(ranges) => {
                    self.cut = None;
                    host.clear_ranges(&ranges)
                }
                GridAction::Copy => {
                    self.cut = None;
                    host.set_html_clipboard(self.clipboard.supports_html());
                    host.copy(&self.grid.sel);
                    Ok(())
                }
                GridAction::Cut if host.native_cut() => {
                    // The host moves the cells on paste: no app-side cut state.
                    self.cut = None;
                    host.set_html_clipboard(self.clipboard.supports_html());
                    host.cut(&self.grid.sel);
                    Ok(())
                }
                GridAction::Cut => {
                    self.cut = Some(Cut::Copying(self.grid.sel.range()));
                    host.set_html_clipboard(self.clipboard.supports_html());
                    host.copy(&self.grid.sel);
                    Ok(())
                }
                GridAction::Paste { row, col, text } if paste_kind != PasteKind::All => {
                    // A pending cut stays pending: only a plain paste moves the cells.
                    host.paste_with((row, col), &text, paste_html.as_deref(), paste_kind)
                }
                GridAction::FillSeries {
                    source,
                    target,
                    copy,
                } => {
                    self.cut = None;
                    host.fill_series(source, target, copy)
                }
                GridAction::Paste { row, col, text } => match self.cut.take() {
                    // Pasting the text of a pending cut moves the cells: clear the source
                    // first so an overlapping destination keeps the pasted values.
                    Some(Cut::Ready { range, text: cut }) if same_clipboard(&cut, &text) => {
                        // Like Excel, refuse a move that would not fit instead of clearing
                        // the source and dropping the overflow.
                        let rows = range.rows();
                        let cols = range.cols() as u64;
                        if row.saturating_add(rows) > shape.rows
                            || (col as u64).saturating_add(cols) > shape.cols as u64
                        {
                            self.cut = Some(Cut::Ready { range, text: cut });
                            Err("The cut cells don't fit here: paste them closer to the \
                                 top-left of the table."
                                .to_string())
                        } else {
                            host.clear_ranges(&[range])
                                .and_then(|()| host.paste((row, col), &text, None))
                        }
                    }
                    _ => host.paste((row, col), &text, paste_html.as_deref()),
                },
                GridAction::Sort { col, descending } => {
                    host.sort(vec![SortKey {
                        col,
                        descending,
                        kind: SortKind::Auto,
                    }]);
                    self.grid.sort_mark = Some((col, descending));
                    Ok(())
                }
                GridAction::OpenFilter(col) => {
                    let name = self
                        .svc
                        .as_ref()
                        .map_or_else(String::new, |s| s.model().col_header(col));
                    self.filter = Some(FilterDialog::new(col, name));
                    Ok(())
                }
                GridAction::ClearFilter => {
                    host.clear_view();
                    self.grid.sort_mark = None;
                    self.grid.filter_mark = false;
                    self.view_changed();
                    Ok(())
                }
                GridAction::Jump { .. }
                | GridAction::FillDown { .. }
                | GridAction::Command(_)
                | GridAction::InsDel(_) => Ok(()),
                GridAction::Stats(col) => {
                    host.column_stats(col);
                    let name = self
                        .svc
                        .as_ref()
                        .map_or_else(String::new, |s| s.model().col_header(col));
                    self.stats = Some(StatsView {
                        col,
                        name,
                        stats: None,
                        stale: false,
                    });
                    Ok(())
                }
            };
            if let Err(e) = result {
                self.toast(e, true);
            }
        }
        let shape = self.shape();
        self.grid.sel.clamp(shape);
        if jumped {
            // Take a jump that is already done without waiting: even a 1 ms timed wait costs a
            // whole scheduler tick (about 15.6 ms) on Windows. Anything slower lands on the next
            // frame, which the seeker's notifier wakes.
            self.drain_jumps(ctx);
        }
        ctx.request_repaint();
    }

    fn request_summary(&mut self, ctx: &Context) {
        let Some(host) = &mut self.host else {
            return;
        };
        if ctx.input(|i| i.pointer.primary_down()) {
            return; // wait until a drag selection is finished
        }
        if self.grid.sel.cell_count() <= 1 {
            self.summary = None;
            self.summary_for = None;
            return;
        }
        // Recompute when any selected range or the data (epoch) changes; hashing avoids
        // building the range list every frame.
        let epoch = self.svc.as_ref().map_or(0, |s| s.model().epoch());
        let mut h = std::collections::hash_map::DefaultHasher::new();
        epoch.hash(&mut h);
        for (a, b) in self.grid.sel.ranges() {
            (a.row, a.col, b.row, b.col).hash(&mut h);
        }
        let key = h.finish();
        if self.summary_for != Some(key) {
            self.summary_for = Some(key);
            self.summary = None;
            host.selection_summary(&selected_ranges(&self.grid.sel));
        }
    }

    fn update_title(&mut self, ctx: &Context) {
        let title = match &self.host {
            Some(h) => format!(
                "{}{} — vastgrid",
                h.title(),
                if h.is_dirty() { " •" } else { "" }
            ),
            None => "vastgrid".to_string(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    fn track_window(&mut self, ctx: &Context) {
        let (outer, inner, maximized) = ctx.input(|i| {
            let v = i.viewport();
            (v.outer_rect, v.inner_rect, v.maximized)
        });
        if let Some(m) = maximized {
            self.settings.maximized = m;
        }
        if let (Some(o), Some(i), Some(false)) = (outer, inner, maximized) {
            self.settings.window = Some([o.min.x, o.min.y, i.width(), i.height()]);
        }
    }

    /// Persist settings (called by eframe on exit).
    pub fn on_exit(&mut self) {
        self.cancel_host_jobs();
        self.save_settings();
    }

    /// Sets the open filter dialog's first condition (UI tests drive the dialog this way
    /// because combo boxes are awkward to click headlessly).
    pub fn set_filter_fields(&mut self, op: crate::filter::FilterOp, value: &str) {
        if let Some(d) = &mut self.filter {
            d.op = op;
            d.value = value.to_string();
        }
    }

    /// Queues a grid action as if the grid had emitted it (menus, tests).
    pub fn grid_action(&mut self, action: GridAction) {
        self.actions.push(action);
    }

    /// Window title as last sent to the platform (tests).
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Selection summary shown in the status bar (tests).
    pub fn summary(&self) -> Option<&RangeSummary> {
        self.summary.as_ref()
    }

    /// Statistics shown in the side panel (tests).
    pub fn stats(&self) -> Option<(Col, Option<&ColumnStats>)> {
        self.stats.as_ref().map(|s| (s.col, s.stats.as_deref()))
    }
}

impl eframe::App for VastgridApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.ui(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        VastgridApp::on_exit(self);
    }
}

/// A pivot being computed in the background.
struct PivotRun {
    job: vg_core::JobHandle<vg_core::PivotOutput>,
    draft: crate::host::PivotDraft,
    spec: vg_core::PivotSpec,
    new_sheet: bool,
    /// The active cell when it started (where a pivot inserted on this sheet goes).
    at: CellRef,
    /// Started from the field list (else a refresh).
    from_panel: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_clipboard_ignores_line_end_rewrites() {
        assert!(same_clipboard("a\tb\r\nc\r\n", "a\tb\nc"));
        assert!(same_clipboard("a\r\n", "a\r\n\r\n"));
        assert!(same_clipboard("", "\n"));
        assert!(!same_clipboard("a\r\nb", "ab"));
        assert!(!same_clipboard("a\rb", "a\nb"), "a lone CR is kept");
        assert!(!same_clipboard("a\tb", "a\tc"));
        assert!(!same_clipboard("a", "a b"));
    }

    #[test]
    fn insdel_counts() {
        assert_eq!(insdel_count(InsDelOp::DeleteRows { at: 3, count: 7 }), 7);
        assert_eq!(insdel_count(InsDelOp::InsertCols { at: 0, count: 2 }), 2);
    }
}
