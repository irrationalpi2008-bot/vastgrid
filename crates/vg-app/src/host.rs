//! The app's only door to data: a small `DocumentHost` trait (open, edit, sort, filter, search,
//! stats, save, undo/redo, poll) with a demo implementation over `vg_grid::DemoModel` and, behind
//! the `doc` cargo feature, an implementation over `vg_doc::Document`.
//!
//! Every long-running call is non-blocking: it starts a background job and its result arrives
//! later as a [`HostEvent`] from [`DocumentHost::poll`], after the notifier woke the UI.
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vg_core::{
    CellRange, CellRef, Col, ColumnStats, CoreError, GridModel, JobHandle, Notifier, Pred,
    RangeSummary, SearchQuery, SheetId, SortKey,
};
use vg_grid::{parse_tsv, selection_to_tsv, DemoModel, Selection};

/// File format for "Save As".
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SaveKind {
    Csv,
    Xlsx,
}

/// Results of background work, drained by the UI with [`DocumentHost::poll`].
#[derive(Clone, Debug, PartialEq)]
pub enum HostEvent {
    /// Sort or filter finished: the view changed shape.
    ViewChanged,
    /// The document was re-opened on the file it saved and its sheets have other ids:
    /// [`DocumentHost::grid`] is another one (of the same sheet).
    SheetsRenumbered,
    Stats {
        col: Col,
        stats: Box<ColumnStats>,
    },
    Summary(RangeSummary),
    /// Search results in view coordinates; `done` is false while more may follow.
    ///
    /// `sheets` holds the sheet of each hit for a Workbook-scope search (parallel to `hits`);
    /// empty means every hit is on the sheet that is active.
    SearchHits {
        hits: Vec<CellRef>,
        sheets: Vec<u32>,
        done: bool,
    },
    /// Clipboard text for a copy request, built off the UI thread (shared so a pending cut can
    /// keep it without copying), and the number of cells it holds. `html` is the host's own
    /// HTML table flavour when it has one (the `vg-doc` host does; the app builds it from the
    /// text otherwise). `cut` is set when a native cut ([`DocumentHost::native_cut`]) produced
    /// it: the cells move on the next paste and the app keeps no cut state of its own.
    Copied {
        text: Arc<str>,
        cells: u64,
        html: Option<Arc<str>>,
        cut: bool,
    },
    /// A replace-all finished: `cells` changed; `skipped` matching cells could not be changed
    /// (formula-column cells, invalid results).
    Replaced {
        cells: u64,
        skipped: u64,
    },
    Saved(PathBuf),
    /// Sent right after `Saved` of an XLSX save when the file lost features (charts, pivot
    /// tables, ...). Computed only once the save finished (it has loaded every sheet by then),
    /// never on the UI thread before or while saving.
    Dropped(Vec<String>),
    /// Sent right after `Saved` of an XLSX save that changed or could not write something (a
    /// text cut to Excel's length limit, too many cell formats, ...).
    SaveWarnings(Vec<String>),
    /// Reported once the whole file has loaded, for a dismissible info bar: features this
    /// version cannot keep when saving (charts, pivot tables, ...) and formulas it cannot
    /// recalculate. At least one list is non-empty.
    Warnings {
        dropped: Vec<String>,
        not_recalculated: Vec<String>,
    },
    /// Background indexing progress (0..=1) of a file still being opened.
    IndexProgress(f32),
    /// A short, non-blocking message (a toast): the workbook has links, a link was updated.
    Notice(String),
    /// How many formulas read each link (index = link number - 1), counted in the background
    /// after [`DocumentHost::request_link_counts`].
    LinkCounts(Vec<usize>),
    Error(String),
}

/// Whether the file a link points at can be read ([`LinkRow`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LinkState {
    Found,
    NotFound,
    /// A network location: not looked at (that alone contacts the host) until the user
    /// confirms an update.
    Network,
    /// Not a local file (a URL, an unusable path): never opened.
    Unsupported,
}

impl LinkState {
    pub fn label(self) -> &'static str {
        match self {
            LinkState::Found => "Found",
            LinkState::NotFound => "Not found",
            LinkState::Network => "Network path, not checked",
            LinkState::Unsupported => "Not a local file",
        }
    }
}

/// One entry of the Edit Links dialog.
#[derive(Clone, Debug)]
pub struct LinkRow {
    /// The `n` of `[n]` in formulas.
    pub index: usize,
    pub file: String,
    /// The target as stored (shown on hover).
    pub target: String,
    /// The absolute path an update would read.
    pub path: Option<String>,
    pub state: LinkState,
    /// Formulas reading the link, when known.
    pub formulas: Option<usize>,
    /// Updated or re-pointed since the file was opened.
    pub changed: bool,
}

/// Optional editing operations a [`DocumentHost`] may support.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum EditOp {
    Replace,
    FillDown,
    FillRight,
    /// Insert/delete entire rows and columns.
    InsertDelete,
    /// Fill-handle drags (series fill).
    FillSeries,
    /// Paste Special (values / formulas / formats only).
    PasteSpecial,
    /// Inserting and deleting charts.
    Charts,
    /// Inserting, changing and refreshing pivot tables.
    Pivots,
    /// Adding, renaming, moving, hiding and deleting sheets.
    Sheets,
}

/// A change of the document's sheets, by the ids of [`SheetTab`]. One undo step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SheetOp {
    /// An empty sheet after this one; it becomes the active one.
    AddAfter(u32),
    Rename(u32, String),
    /// A copy after it; it becomes the active one.
    Duplicate(u32),
    /// To this position among the visible tabs.
    Move(u32, usize),
    Hide(u32),
    Unhide(u32),
    Delete(u32),
}

/// A pivot table of the document: its sheet and its name there. (Its index changes when another
/// pivot goes.)
pub type PivotKey = (SheetId, String);

/// A pivot table being set up (from a selection) or changed (an existing one).
#[derive(Clone, Debug)]
pub struct PivotDraft {
    pub source: vg_core::PivotSource,
    /// The source as shown (`Data!$A$1:$C$6`, or a table's name).
    pub source_text: String,
    /// The source's field names.
    pub fields: Vec<String>,
    /// The sheet and name of the pivot being changed; `None` for a new one.
    pub existing: Option<PivotKey>,
    /// Its current layout (empty for a new one).
    pub spec: vg_core::PivotSpec,
}

impl EditOp {
    /// Menu-style name.
    pub fn label(self) -> &'static str {
        match self {
            EditOp::Replace => "Replace",
            EditOp::FillDown => "Fill down",
            EditOp::FillRight => "Fill right",
            EditOp::InsertDelete => "Insert/delete rows and columns",
            EditOp::FillSeries => "Fill series",
            EditOp::PasteSpecial => "Paste Special",
            EditOp::Charts => "Charts",
            EditOp::Sheets => "Sheets",
            EditOp::Pivots => "PivotTables",
        }
    }
}

/// The error for an operation this document does not support (yet).
pub fn unsupported(op: EditOp) -> String {
    format!("{} is not available for this document yet", op.label())
}

/// What Paste Special pastes (Excel's "Paste" radio group).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum PasteKind {
    /// Everything (plain Ctrl+V).
    #[default]
    All,
    /// Computed values only; formats untouched.
    Values,
    /// Formulas and constants; formats untouched.
    Formulas,
    /// Formats only (number format, fonts, colours, borders, alignment); contents untouched.
    Formats,
}

impl PasteKind {
    /// The choices in dialog order.
    pub const CHOICES: [PasteKind; 4] = [
        PasteKind::All,
        PasteKind::Values,
        PasteKind::Formulas,
        PasteKind::Formats,
    ];

    /// Radio-button label.
    pub fn label(self) -> &'static str {
        match self {
            PasteKind::All => "All",
            PasteKind::Values => "Values",
            PasteKind::Formulas => "Formulas",
            PasteKind::Formats => "Formats",
        }
    }
}

/// Find's "Within" option.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum FindWithin {
    #[default]
    Sheet,
    Workbook,
}

/// Find's "Look in" option.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum FindLookIn {
    /// The formula-bar text (Excel's default).
    #[default]
    Formulas,
    /// The displayed text.
    Values,
}

/// Find options beyond the text and the Match case / Entire cell switches.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FindOptions {
    pub within: FindWithin,
    pub look_in: FindLookIn,
}

/// The format of one cell: everything but its content.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CellFormat {
    pub xf: vg_core::CellXf,
    /// Number-format code; `None` = General.
    pub numfmt: Option<String>,
}

pub use vg_core::Border;
pub use vg_doc::{BorderOp, MergeKind, StylePatch};

/// A visible sheet of the open document (for the tab strip).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SheetTab {
    /// Sheet id, as taken by [`DocumentHost::set_active_sheet`].
    pub id: u32,
    pub name: String,
}

/// A running background job, for the status bar.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct JobStatus {
    pub label: &'static str,
    pub fraction: Option<f32>,
}

/// What the UI needs from a document. Implementations never block the caller on IO.
pub trait DocumentHost {
    /// Short name for the window title ("data.csv", "Demo 100M x 30").
    fn title(&self) -> String;
    /// File on disk, if any.
    fn path(&self) -> Option<&Path>;
    /// The model the grid draws (through `vg_grid::ViewportService`).
    fn grid(&self) -> Arc<dyn GridModel>;
    /// Applies typed input (Excel entry rules) at a view cell; undoable.
    fn set_cell(&mut self, row: u64, col: Col, input: &str) -> Result<(), String>;
    /// Pastes clipboard TSV with its top-left at `at`; one undo step.
    fn paste_tsv(&mut self, at: (u64, Col), tsv: &str) -> Result<(), String>;
    /// Clears the contents of every range. How many undo steps that takes is up to the
    /// backend: [`DemoHost`] records one step for all ranges, the `vg-doc` host one step per
    /// range (so undoing a multi-range clear takes one undo per range there).
    fn clear_ranges(&mut self, ranges: &[CellRange]) -> Result<(), String>;
    fn undo(&mut self) -> bool;
    fn redo(&mut self) -> bool;
    /// Unsaved edits exist.
    fn is_dirty(&self) -> bool;
    fn sort(&mut self, keys: Vec<SortKey>);
    fn filter(&mut self, pred: Pred);
    /// Removes sort and filter.
    fn clear_view(&mut self);
    /// A sort or filter is active.
    fn view_active(&self) -> bool;
    fn search(&mut self, q: SearchQuery);
    /// Stops the running search; hits it has not reported yet are never reported.
    fn cancel_search(&mut self) {}
    fn column_stats(&mut self, col: Col);
    /// Count/sum/min/max over all `ranges` (answered by `Summary`); replaces a pending one.
    fn selection_summary(&mut self, ranges: &[CellRange]);
    /// Builds clipboard TSV for the selection's primary range in the background (answered by
    /// `Copied`, or `Error` above [`COPY_LIMIT`] cells). An empty range answers nothing (the
    /// system clipboard stays as it is).
    fn copy(&mut self, sel: &Selection);
    /// Tells the host whether the system clipboard takes an HTML flavour
    /// (`SystemClipboard::supports_html`); the app calls it before every copy and cut. A host
    /// that builds its own HTML table skips that work when `false`.
    fn set_html_clipboard(&mut self, _on: bool) {}
    /// Whether [`DocumentHost::cut`] moves the cells itself on the next paste. When true the app
    /// keeps no cut bookkeeping (no clear-source-then-paste) for this host.
    fn native_cut(&self) -> bool {
        false
    }
    /// Cuts the selection's primary range (only called when [`DocumentHost::native_cut`]);
    /// answered like `copy`, with `Copied { cut: true, .. }`.
    fn cut(&mut self, sel: &Selection) {
        self.copy(sel);
    }
    /// Whether [`DocumentHost::paste`] wants the clipboard's raw HTML flavour (the app then
    /// does not convert it to TSV itself).
    fn wants_html_paste(&self) -> bool {
        false
    }
    /// Pastes the clipboard with its top-left at `at`: `text` is the plain-text flavour and
    /// `html` the raw HTML flavour when the platform has one that belongs to it. The default
    /// ignores the HTML and pastes the text. One undo step.
    ///
    /// Hosts with a richer internal clipboard (the `vg-doc` host) decide between "our own last
    /// copy" and "foreign data" by comparing `text` with the text of their last copy: the
    /// platform offers no clipboard ownership API across systems, so foreign text identical to
    /// our last copy pastes our snapshot (formulas included).
    fn paste(&mut self, at: (u64, Col), text: &str, _html: Option<&str>) -> Result<(), String> {
        self.paste_tsv(at, text)
    }
    /// Paste Special: like [`DocumentHost::paste`] but writing only what `kind` selects. The
    /// default pastes the text for `All`, `Values` and `Formulas` (a plain table has nothing
    /// else) and refuses `Formats`.
    fn paste_with(
        &mut self,
        at: (u64, Col),
        text: &str,
        html: Option<&str>,
        kind: PasteKind,
    ) -> Result<(), String> {
        match kind {
            PasteKind::Formats => Err(unsupported(EditOp::PasteSpecial)),
            _ => self.paste(at, text, html),
        }
    }
    /// A formula recalculation is running in the background (status bar "Calculating…").
    fn calculating(&self) -> bool {
        false
    }
    /// Whether [`DocumentHost::set_find_options`] does anything (the Find panel hides its
    /// "Within" and "Look in" options otherwise).
    fn supports_find_options(&self) -> bool {
        false
    }
    /// Sets the options of the next searches and replacements.
    fn set_find_options(&mut self, _opts: FindOptions) {}
    /// The visible sheets, in tab order; empty for single-sheet documents.
    fn sheets(&self) -> Vec<SheetTab> {
        Vec::new()
    }
    /// The sheet the grid shows.
    fn active_sheet(&self) -> u32 {
        0
    }
    /// Switches the sheet the grid, edits, sort, filter and Find act on; the app re-reads
    /// [`DocumentHost::grid`] afterwards. `false` for an unknown sheet.
    fn set_active_sheet(&mut self, _id: u32) -> bool {
        false
    }
    /// Changes the sheets. The active sheet may be another one afterwards (as after an undo or
    /// redo of it): see [`DocumentHost::active_sheet`].
    fn sheet_op(&mut self, _op: SheetOp) -> Result<(), String> {
        Err(unsupported(EditOp::Sheets))
    }
    /// The hidden sheets the user can show again, in tab order.
    fn hidden_sheets(&self) -> Vec<SheetTab> {
        Vec::new()
    }
    /// What is wrong with `name` as the name of sheet `id`.
    fn check_sheet_name(&self, _id: u32, _name: &str) -> Result<(), String> {
        Ok(())
    }
    /// Whether deleting sheet `id` loses anything (then the app asks first).
    fn sheet_has_data(&self, _id: u32) -> bool {
        true
    }
    /// Fill-handle drag: extends `source` to `target` (see `vg_grid::fill_target`) following
    /// Excel's AutoFill rules, or by plain copying when `copy` (Ctrl held). One undo step.
    fn fill_series(
        &mut self,
        _source: CellRange,
        _target: CellRange,
        _copy: bool,
    ) -> Result<(), String> {
        Err(unsupported(EditOp::FillSeries))
    }
    /// The value the drag would write into the last cell of `target`, for the tooltip next to
    /// the pointer; `None` when it cannot be told cheaply. Never blocks.
    fn fill_preview(&self, _source: CellRange, _target: CellRange, _copy: bool) -> Option<String> {
        None
    }
    /// What a save of `kind` would drop or lose (features, missing rows), when that is known
    /// without waiting for the file to finish loading, so the app can ask before saving;
    /// `None` when not known yet (an XLSX save then reports afterwards, as
    /// `HostEvent::Dropped`). For CSV only lost rows count.
    fn dropped_before_save(&self, _kind: SaveKind) -> Option<Vec<String>> {
        None
    }
    /// What an XLSX save would split into several worksheets because a sheet has more rows
    /// than Excel's 1,048,576 ("Sheet1 has 3,200,000 rows; it will be saved as 4 worksheets"),
    /// and the formulas that split cannot keep right; empty for CSV, when nothing is split, or
    /// when not known yet (the file is still loading).
    fn split_before_save(&self, _kind: SaveKind) -> Vec<String> {
        Vec::new()
    }
    /// [`DocumentHost::save`] after the user accepted that rows the file has but that were
    /// not loaded will be missing from the saved file. Writing over the open file is still
    /// refused (the caller must pick another name). Defaults to a plain save.
    fn save_allowing_row_loss(&mut self, path: &Path, kind: SaveKind) {
        self.save(path, kind);
    }
    fn save(&mut self, path: &Path, kind: SaveKind);
    /// A fast model-specific Ctrl+Arrow search for `vg_grid::EdgeSeeker` (run on its thread);
    /// `None` uses the generic `vg_grid::scan_edge` over the grid model.
    fn edge_fn(&self) -> Option<vg_grid::EdgeFn> {
        None
    }
    /// Which optional editing operations this document supports (menus grey out the rest).
    fn supports(&self, _op: EditOp) -> bool {
        false
    }
    /// Replaces `q`'s matches inside the cell at a view position; `Ok(false)` when the cell
    /// does not match. One undo step.
    fn replace_in_cell(
        &mut self,
        _row: u64,
        _col: Col,
        _q: &SearchQuery,
        _with: &str,
    ) -> Result<bool, String> {
        Err(unsupported(EditOp::Replace))
    }
    /// Replaces every match of `q` in the background (answered by `HostEvent::Replaced`). One
    /// undo step.
    fn replace_all(&mut self, _q: SearchQuery, _with: String) -> Result<(), String> {
        Err(unsupported(EditOp::Replace))
    }
    /// Ctrl+D: copies the top row of `range` into the rows below it. One undo step.
    fn fill_down(&mut self, _range: CellRange) -> Result<(), String> {
        Err(unsupported(EditOp::FillDown))
    }
    /// Ctrl+R: copies the left column of `range` into the columns right of it. One undo step.
    fn fill_right(&mut self, _range: CellRange) -> Result<(), String> {
        Err(unsupported(EditOp::FillRight))
    }
    /// Charts of the active sheet with their ids, in drawing order. An id names a chart as long
    /// as the document is open, also after others are deleted or its deletion is undone. Asked again when
    /// [`DocumentHost::charts_generation`] changes.
    fn charts(&self) -> Vec<(usize, vg_core::Chart)> {
        Vec::new()
    }
    /// Changes whenever the chart list or the active sheet changes.
    fn charts_generation(&self) -> u64 {
        0
    }
    /// Changes whenever the values charts read may have changed (edits, recalculation,
    /// loading).
    fn data_generation(&self) -> u64 {
        0
    }
    /// A snapshot of the sheets' values for loading chart data on a background thread.
    fn chart_values(&self) -> Option<Arc<dyn vg_core::ChartValues>> {
        None
    }
    /// Changes whenever a sort or filter takes effect or is cleared (asked every frame while
    /// the active sheet has charts).
    fn views_generation(&self) -> u64 {
        0
    }
    /// The rows of the active sheet its filter leaves on screen.
    fn shown_rows(&self) -> vg_core::ShownRows {
        vg_core::ShownRows::new(None, 0)
    }
    /// Replaces chart `id` with an edited copy of it (`vg_doc::Document::set_chart`). One
    /// undo step.
    fn set_chart(&mut self, _id: usize, _chart: vg_core::Chart) -> Result<(), String> {
        Err(unsupported(EditOp::Charts))
    }
    /// Moves or resizes chart `id`. One undo step.
    fn set_chart_anchor(&mut self, _id: usize, _to: vg_core::ChartAnchor) -> Result<(), String> {
        Err(unsupported(EditOp::Charts))
    }
    /// Inserts a chart of `kind` over `range` (view coordinates of the active sheet; the
    /// sheet must not be sorted). One undo step.
    fn insert_chart(&mut self, _kind: vg_core::ChartKind, _range: CellRange) -> Result<(), String> {
        Err(unsupported(EditOp::Charts))
    }
    /// Deletes chart `id`. One undo step.
    fn delete_chart(&mut self, _id: usize) -> Result<(), String> {
        Err(unsupported(EditOp::Charts))
    }
    /// The pivot table whose cells hold the view cell `at` of the active sheet.
    fn pivot_at(&self, _at: CellRef) -> Option<usize> {
        None
    }
    /// A draft for Insert > PivotTable: the pivot under the active cell `at` (to change it),
    /// or a new one over the selection `range` (view coordinates of the active sheet).
    fn pivot_draft(&self, _at: CellRef, _range: CellRange) -> Result<PivotDraft, String> {
        Err(unsupported(EditOp::Pivots))
    }
    /// Starts computing `spec` over `source` on a background thread.
    fn pivot_job(
        &self,
        _source: &vg_core::PivotSource,
        _spec: &vg_core::PivotSpec,
    ) -> Result<JobHandle<vg_core::PivotOutput>, String> {
        Err(unsupported(EditOp::Pivots))
    }
    /// Writes a computed pivot: changes `draft.existing`, or inserts a new one on a new sheet
    /// or with its top-left cell at `at` of the active sheet. One undo step. Returns the
    /// pivot's key and the new sheet's id, if one was added.
    fn pivot_apply(
        &mut self,
        _draft: &PivotDraft,
        _spec: vg_core::PivotSpec,
        _out: &vg_core::PivotOutput,
        _new_sheet: bool,
        _at: CellRef,
    ) -> Result<(PivotKey, Option<u32>), String> {
        Err(unsupported(EditOp::Pivots))
    }
    /// Inserts `count` empty rows before view row `at`. One undo step.
    fn insert_rows(&mut self, _at: u64, _count: u64) -> Result<(), String> {
        Err(unsupported(EditOp::InsertDelete))
    }
    /// Deletes `count` rows starting at view row `at`. One undo step.
    fn delete_rows(&mut self, _at: u64, _count: u64) -> Result<(), String> {
        Err(unsupported(EditOp::InsertDelete))
    }
    /// Inserts `count` empty columns before `at`. One undo step.
    fn insert_cols(&mut self, _at: Col, _count: Col) -> Result<(), String> {
        Err(unsupported(EditOp::InsertDelete))
    }
    /// Deletes `count` columns starting at `at`. One undo step.
    fn delete_cols(&mut self, _at: Col, _count: Col) -> Result<(), String> {
        Err(unsupported(EditOp::InsertDelete))
    }
    /// Whether cells can be formatted (fonts, colours, borders, alignment, number formats,
    /// merged cells); the formatting toolbar and the Format Cells dialog grey out otherwise.
    fn supports_formatting(&self) -> bool {
        false
    }
    /// The format of a view cell (what the toolbar buttons show for the active cell).
    fn cell_format(&self, _row: u64, _col: Col) -> CellFormat {
        CellFormat::default()
    }
    /// Applies a partial format to every range. One undo step.
    fn format_cells(&mut self, _ranges: &[CellRange], _patch: &StylePatch) -> Result<(), String> {
        Err("Formatting is not available for this document".into())
    }
    /// Draws or removes borders on every range.
    fn format_borders(
        &mut self,
        _ranges: &[CellRange],
        _op: BorderOp,
        _border: Border,
    ) -> Result<(), String> {
        Err("Formatting is not available for this document".into())
    }
    /// Sets the number-format code of every range ("General" resets it).
    fn format_number(&mut self, _ranges: &[CellRange], _code: &str) -> Result<(), String> {
        Err("Formatting is not available for this document".into())
    }
    /// Whether `code` is a valid number-format code; the error says why not.
    fn check_number_format(&self, _code: &str) -> Result<(), String> {
        Ok(())
    }
    /// Merges the cells of `range`.
    fn merge_cells(&mut self, _range: CellRange, _kind: MergeKind) -> Result<(), String> {
        Err("Merging cells is not available for this document".into())
    }
    /// Unmerges the merged cells `range` touches.
    fn unmerge_cells(&mut self, _range: CellRange) -> Result<(), String> {
        Err("Merging cells is not available for this document".into())
    }
    /// Whether `range` touches a merged cell (the Merge button shows as pressed).
    fn is_merged(&self, _range: CellRange) -> bool {
        false
    }
    /// Gives every range the whole format `fmt` (format painter).
    fn paint_format(&mut self, _ranges: &[CellRange], _fmt: &CellFormat) -> Result<(), String> {
        Err("Formatting is not available for this document".into())
    }
    /// Removes the formatting (not the contents) of every range.
    fn clear_formats(&mut self, ranges: &[CellRange]) -> Result<(), String> {
        self.paint_format(ranges, &CellFormat::default())
    }
    /// The most important running job, if any (shown with a progress bar and Cancel).
    fn job_status(&self) -> Option<JobStatus>;
    /// Whether background work is running or its result is still to be delivered by
    /// [`DocumentHost::poll`]: everything [`DocumentHost::job_status`] shows plus the work it
    /// leaves out of the status bar (selection summaries, loading a file). Tests and headless
    /// tools wait for this to turn false; the UI never waits. Defaults to `job_status`.
    fn busy(&self) -> bool {
        self.job_status().is_some()
    }
    fn cancel_jobs(&mut self);
    fn poll(&mut self) -> Vec<HostEvent>;

    /// The workbooks this document's formulas link to (Data > Edit Links); empty without
    /// links.
    fn links(&self) -> Vec<LinkRow> {
        Vec::new()
    }
    /// Starts refreshing the cached values of link `index` from its file in the background;
    /// the outcome arrives as a [`HostEvent::Notice`] or [`HostEvent::Error`]. Never
    /// automatic: only the user asks for it.
    ///
    /// `allow_network`: the user confirmed contacting a network location.
    fn update_link(&mut self, _index: usize, _allow_network: bool) -> Result<(), String> {
        Err("this document has no links".into())
    }
    /// Stops the update started by [`DocumentHost::update_link`], if any.
    fn cancel_link_update(&mut self) {}
    /// Starts counting, in the background, the formulas that read each link
    /// ([`HostEvent::LinkCounts`]).
    fn request_link_counts(&mut self) {}
    /// Re-points link `index` at `path` (the cached values stay until updated).
    fn change_link_source(&mut self, _index: usize, _path: &Path) -> Result<(), String> {
        Err("this document has no links".into())
    }
    /// Replaces the formulas reading link `index` with their values (one undo step); how many.
    fn break_link(&mut self, _index: usize) -> Result<usize, String> {
        Err("this document has no links".into())
    }
    /// Drops the links no formula or defined name reads any more (not undoable; a save drops
    /// them too); how many.
    fn remove_unused_links(&mut self) -> Result<usize, String> {
        Err("this document has no links".into())
    }
}

/// One undoable cell change at a SOURCE row and SOURCE column id (survives sort/filter and
/// row/column inserts and deletes).
#[derive(Clone, Debug)]
struct CellChange {
    src: u64,
    col: Col,
    before: Option<String>,
    after: Option<String>,
}

/// `DemoModel` row and column layouts (see `DemoModel::row_runs`).
type Runs = (Vec<(u64, u64)>, Vec<(u64, u64)>);

/// One undo step of the demo host.
#[derive(Clone, Debug)]
enum Step {
    Cells(Vec<CellChange>),
    /// Rows/columns inserted or deleted: the layouts before and after. Edits in deleted cells
    /// stay in the model's overlay, so restoring `before` brings them back exactly.
    Layout {
        before: Runs,
        after: Runs,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum JobKind {
    View,
    Search,
    Stats(Col),
    Summary,
    Copy,
    Save,
    Replace,
}

impl JobKind {
    fn label(self) -> &'static str {
        match self {
            JobKind::View => "Sorting / filtering",
            JobKind::Search => "Searching",
            JobKind::Stats(_) => "Column statistics",
            JobKind::Summary => "Summing selection",
            JobKind::Copy => "Copying",
            JobKind::Save => "Saving",
            JobKind::Replace => "Replacing",
        }
    }

    /// Jobs whose progress is worth showing in the status bar.
    fn visible(self) -> bool {
        !matches!(self, JobKind::Summary)
    }
}

enum JobOut {
    View,
    Hits(Vec<CellRef>),
    Stats(Box<ColumnStats>),
    Summary(RangeSummary),
    Text(Arc<str>, u64),
    Saved(PathBuf),
    /// Replace-all plan: (source row, source column, edit text seen, replacement).
    Replace(Vec<(u64, Col, String, String)>),
}

struct Running {
    kind: JobKind,
    handle: JobHandle<JobOut>,
    /// The host's `edit_seq` when the job started: a save only marks the document clean if
    /// nothing changed since its own start (concurrent saves each keep their own).
    seq: u64,
    /// Superseded by a newer job of the same kind or cancelled by the user: whatever it still
    /// returns (it may have finished just before the cancel) is discarded in `poll`.
    dropped: bool,
}

/// Search hits reported at most (the Find panel shows "10,000+").
pub const DEMO_SEARCH_LIMIT: usize = 10_000;
/// Undo steps kept.
const UNDO_LIMIT: usize = 1000;
/// Cell changes kept across the undo and redo stacks; the oldest steps go first (the newest
/// step is always kept).
const UNDO_CELL_LIMIT: usize = 20_000_000;
/// Largest copy, in cells (the clipboard text of more would not fit in memory comfortably).
pub const COPY_LIMIT: u64 = 10_000_000;
/// Most cells the `vg-doc` host snapshots (`Document::copy`/`cut`, which evaluates formulas)
/// on the UI thread. Larger copies build plain TSV on a worker, keep no snapshot (no formulas
/// or formats on paste) and cannot be cut.
pub const SNAPSHOT_LIMIT: u64 = 100_000;
/// Largest clipboard text (bytes) that also gets an HTML table flavour.
pub const HTML_CLIPBOARD_LIMIT: usize = 4 << 20;
/// Largest paste (also fill and clear) the demo accepts, in cells.
const PASTE_LIMIT: usize = 1_000_000;
/// Most cells one demo replace-all changes; with more matches it fails without changing anything
/// (the scan itself visits the whole view, cancellable, like a search).
pub const DEMO_REPLACE_LIMIT: usize = PASTE_LIMIT;

/// `DocumentHost` over the procedural `DemoModel` (`vastgrid --demo [ROWS] [COLS]`).
pub struct DemoHost {
    model: Arc<DemoModel>,
    rows: u64,
    cols: Col,
    notify: Arc<dyn Notifier>,
    undo: VecDeque<Step>,
    redo: Vec<Step>,
    /// Cell changes held by `undo` and `redo` together.
    undo_cells: usize,
    /// [`UNDO_CELL_LIMIT`] (lowered by tests).
    undo_cell_limit: usize,
    dirty: bool,
    /// Bumped by every edit, undo and redo.
    edit_seq: u64,
    /// `edit_seq` right after the row layout last changed: a sort/filter job started before
    /// that computed its view over rows that no longer exist and is dropped in `poll`.
    layout_seq: u64,
    jobs: Vec<Running>,
    /// Events produced outside jobs (undo removing a view), delivered by the next `poll`.
    pending: Vec<HostEvent>,
}

impl DemoHost {
    pub fn new(rows: u64, cols: Col, notify: Arc<dyn Notifier>) -> Self {
        DemoHost {
            model: Arc::new(DemoModel::new(rows, cols)),
            rows,
            cols,
            notify,
            undo: VecDeque::new(),
            redo: Vec::new(),
            undo_cells: 0,
            undo_cell_limit: UNDO_CELL_LIMIT,
            dirty: false,
            edit_seq: 0,
            layout_seq: 0,
            jobs: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn touched(&mut self) {
        self.dirty = true;
        self.edit_seq += 1;
    }

    /// The underlying model (tests and benches).
    pub fn model(&self) -> &Arc<DemoModel> {
        &self.model
    }

    /// Whether no background job is running (tests).
    pub fn idle(&self) -> bool {
        self.jobs.is_empty()
    }

    fn spawn<F>(&mut self, kind: JobKind, f: F)
    where
        F: FnOnce(&vg_core::JobCtl) -> vg_core::Result<JobOut> + Send + 'static,
    {
        // A new job supersedes a running one of the same kind (sort/filter supersede each other).
        // Its late result is dropped, except a sort/filter's: one that finished just before
        // the cancel has installed its view, which the UI must hear about.
        for j in self.jobs.iter_mut().filter(|j| same_slot(j.kind, kind)) {
            j.handle.cancel();
            j.dropped |= j.kind != JobKind::View;
        }
        let handle = JobHandle::spawn(kind.label(), self.notify.clone(), f);
        self.jobs.push(Running {
            kind,
            handle,
            seq: self.edit_seq,
            dropped: false,
        });
    }

    fn apply(&mut self, changes: Vec<CellChange>) {
        if changes.is_empty() {
            return;
        }
        for ch in &changes {
            self.model
                .restore_at_source(ch.src, ch.col, ch.after.as_deref());
        }
        self.push_step(Step::Cells(changes));
    }

    fn push_step(&mut self, step: Step) {
        for s in self.redo.drain(..) {
            self.undo_cells -= step_cells(&s);
        }
        self.push_undo(step);
        self.touched();
    }

    /// Pushes onto the undo stack, then drops the oldest steps beyond [`UNDO_LIMIT`] steps or
    /// the cell budget.
    fn push_undo(&mut self, step: Step) {
        self.undo_cells += step_cells(&step);
        self.undo.push_back(step);
        while self.undo.len() > UNDO_LIMIT
            || (self.undo_cells > self.undo_cell_limit && self.undo.len() > 1)
        {
            match self.undo.pop_front() {
                Some(old) => self.undo_cells -= step_cells(&old),
                None => break,
            }
        }
    }

    fn runs(&self) -> Runs {
        (self.model.row_runs(), self.model.col_runs())
    }

    /// Applies one side of a layout step (undo or redo).
    fn restore_runs(&mut self, runs: &Runs) {
        let had_view = self.model.has_view();
        if self.model.set_runs(&runs.0, &runs.1) {
            for j in self.jobs.iter().filter(|j| j.kind == JobKind::View) {
                j.handle.cancel();
            }
            self.layout_seq = self.edit_seq + 1; // the value `touched` is about to set
            if had_view {
                self.pending.push(HostEvent::ViewChanged);
            }
        }
    }

    /// Runs a structural edit on the model and records it as one undo step.
    fn structural(
        &mut self,
        rows: bool,
        f: impl FnOnce(&DemoModel) -> vg_core::Result<()>,
    ) -> Result<(), String> {
        // A cancelled sort/filter can no longer install its view (see `DemoModel::sort`).
        let view_job = self
            .jobs
            .iter()
            .any(|j| j.kind == JobKind::View && !j.handle.ctl().cancelled());
        if rows && (self.model.has_view() || view_job) {
            return Err(
                "Rows cannot be inserted or deleted while the table is sorted or filtered. \
                 Clear the sort/filter first."
                    .into(),
            );
        }
        let before = self.runs();
        f(&self.model).map_err(|e| e.to_string())?;
        let after = self.runs();
        if before != after {
            let rows_changed = before.0 != after.0;
            self.push_step(Step::Layout { before, after });
            if rows_changed {
                self.layout_seq = self.edit_seq;
            }
        }
        Ok(())
    }

    /// Fill: `top_left` cells of each line are copied along it (down: per column; right: per
    /// row). Values are copied as their edit text (the demo has no formulas to shift).
    fn fill(&mut self, range: CellRange, down: bool) -> Result<(), String> {
        let s = self.model.shape();
        if s.rows == 0 || s.cols == 0 {
            return Ok(());
        }
        if range.r0 >= s.rows || range.c0 >= s.cols || range.r1 < range.r0 || range.c1 < range.c0 {
            return Err("That range is outside the table.".into());
        }
        let (r1, c1) = (range.r1.min(s.rows - 1), range.c1.min(s.cols - 1));
        let (rows, cols) = (r1 - range.r0 + 1, (c1 - range.c0 + 1) as u64);
        let cells = if down {
            (rows - 1).saturating_mul(cols)
        } else {
            rows.saturating_mul(cols - 1)
        };
        if cells == 0 {
            return Ok(());
        }
        if cells > PASTE_LIMIT as u64 {
            return Err(format!(
                "Filling {} cells is too large for the demo (limit {}).",
                crate::fmt::group_digits(cells),
                crate::fmt::group_digits(PASTE_LIMIT as u64)
            ));
        }
        let mut changes = Vec::with_capacity(cells as usize);
        if down {
            for c in range.c0..=c1 {
                let top = self.model.edit_text(range.r0, c);
                for r in range.r0 + 1..=r1 {
                    changes.push(self.change(r, c, Some(top.clone())));
                }
            }
        } else {
            for r in range.r0..=r1 {
                let left = self.model.edit_text(r, range.c0);
                for c in range.c0 + 1..=c1 {
                    changes.push(self.change(r, c, Some(left.clone())));
                }
            }
        }
        self.apply(changes);
        Ok(())
    }

    fn change(&self, view_row: u64, col: Col, after: Option<String>) -> CellChange {
        let src = self.model.source_row(view_row);
        let col = self.model.source_col(col);
        CellChange {
            src,
            col,
            before: self.model.edit_at_source(src, col),
            after,
        }
    }

    fn in_table(&self, row: u64, col: Col) -> bool {
        let s = self.model.shape();
        row < s.rows && col < s.cols
    }
}

/// Memory weight of an undo step, in cells (a layout step counts as one).
fn step_cells(step: &Step) -> usize {
    match step {
        Step::Cells(c) => c.len(),
        Step::Layout { .. } => 1,
    }
}

fn same_slot(a: JobKind, b: JobKind) -> bool {
    match (a, b) {
        (JobKind::Stats(_), JobKind::Stats(_)) => true,
        (JobKind::Save, JobKind::Save) => false,
        _ => a == b,
    }
}

impl DocumentHost for DemoHost {
    fn title(&self) -> String {
        format!(
            "Demo {} x {}",
            crate::fmt::group_digits(self.rows),
            self.cols
        )
    }

    fn path(&self) -> Option<&Path> {
        None
    }

    fn grid(&self) -> Arc<dyn GridModel> {
        self.model.clone()
    }

    fn set_cell(&mut self, row: u64, col: Col, input: &str) -> Result<(), String> {
        if !self.in_table(row, col) {
            return Err("That cell is outside the table.".into());
        }
        let after = if input.is_empty() {
            Some(String::new())
        } else {
            Some(input.to_string())
        };
        let ch = self.change(row, col, after);
        self.apply(vec![ch]);
        Ok(())
    }

    fn paste_tsv(&mut self, at: (u64, Col), tsv: &str) -> Result<(), String> {
        let rows = parse_tsv(tsv);
        let cells: usize = rows.iter().map(Vec::len).sum();
        if cells > PASTE_LIMIT {
            return Err(format!(
                "Paste of {} cells is too large for the demo (limit {}).",
                crate::fmt::group_digits(cells as u64),
                crate::fmt::group_digits(PASTE_LIMIT as u64)
            ));
        }
        let mut changes = Vec::with_capacity(cells);
        for (dr, fields) in rows.iter().enumerate() {
            for (dc, field) in fields.iter().enumerate() {
                let (r, c) = (at.0 + dr as u64, at.1 + dc as Col);
                if self.in_table(r, c) {
                    changes.push(self.change(r, c, Some(field.clone())));
                }
            }
        }
        self.apply(changes);
        Ok(())
    }

    fn clear_ranges(&mut self, ranges: &[CellRange]) -> Result<(), String> {
        let s = self.model.shape();
        if s.rows == 0 || s.cols == 0 {
            return Ok(());
        }
        let clipped = |r: &CellRange| (r.r1.min(s.rows - 1), r.c1.min(s.cols - 1));
        let cells: u64 = ranges
            .iter()
            .map(|r| {
                let (r1, c1) = clipped(r);
                (r1.saturating_sub(r.r0) + 1).saturating_mul((c1.saturating_sub(r.c0) + 1) as u64)
            })
            .fold(0u64, u64::saturating_add);
        if cells > PASTE_LIMIT as u64 {
            return Err(format!(
                "Clearing {} cells is too large for the demo (limit {}).",
                crate::fmt::group_digits(cells),
                crate::fmt::group_digits(PASTE_LIMIT as u64)
            ));
        }
        let mut changes = Vec::new();
        for range in ranges {
            let (r1, c1) = clipped(range);
            for r in range.r0..=r1 {
                for c in range.c0..=c1 {
                    changes.push(self.change(r, c, Some(String::new())));
                }
            }
        }
        self.apply(changes);
        Ok(())
    }

    fn undo(&mut self) -> bool {
        let Some(step) = self.undo.pop_back() else {
            return false;
        };
        match &step {
            Step::Cells(changes) => {
                for ch in changes.iter().rev() {
                    self.model
                        .restore_at_source(ch.src, ch.col, ch.before.as_deref());
                }
            }
            Step::Layout { before, .. } => self.restore_runs(before),
        }
        self.redo.push(step);
        self.touched();
        true
    }

    fn redo(&mut self) -> bool {
        let Some(step) = self.redo.pop() else {
            return false;
        };
        match &step {
            Step::Cells(changes) => {
                for ch in changes {
                    self.model
                        .restore_at_source(ch.src, ch.col, ch.after.as_deref());
                }
            }
            Step::Layout { after, .. } => self.restore_runs(after),
        }
        // Moves back from `redo`: the cells were already counted.
        self.undo_cells -= step_cells(&step);
        self.push_undo(step);
        self.touched();
        true
    }

    fn is_dirty(&self) -> bool {
        self.dirty
    }

    fn sort(&mut self, keys: Vec<SortKey>) {
        let m = self.model.clone();
        self.spawn(JobKind::View, move |ctl| {
            m.sort(&keys, ctl)?;
            Ok(JobOut::View)
        });
    }

    fn filter(&mut self, pred: Pred) {
        let m = self.model.clone();
        self.spawn(JobKind::View, move |ctl| {
            m.filter(&pred, ctl)?;
            Ok(JobOut::View)
        });
    }

    fn clear_view(&mut self) {
        for j in self.jobs.iter().filter(|j| j.kind == JobKind::View) {
            j.handle.cancel();
        }
        self.model.clear_view();
    }

    fn view_active(&self) -> bool {
        self.model.has_view()
    }

    fn search(&mut self, q: SearchQuery) {
        let m = self.model.clone();
        self.spawn(JobKind::Search, move |ctl| {
            Ok(JobOut::Hits(m.search(&q, DEMO_SEARCH_LIMIT, ctl)?))
        });
    }

    fn cancel_search(&mut self) {
        for j in self.jobs.iter_mut().filter(|j| j.kind == JobKind::Search) {
            j.handle.cancel();
            j.dropped = true;
        }
    }

    fn column_stats(&mut self, col: Col) {
        let m = self.model.clone();
        self.spawn(JobKind::Stats(col), move |ctl| {
            Ok(JobOut::Stats(Box::new(m.column_stats(col, ctl)?)))
        });
    }

    fn selection_summary(&mut self, ranges: &[CellRange]) {
        let m = self.model.clone();
        let ranges = ranges.to_vec();
        self.spawn(JobKind::Summary, move |ctl| {
            let mut total: Option<RangeSummary> = None;
            for r in ranges {
                let s = m.range_summary(r, ctl)?;
                total = Some(match total {
                    Some(t) => merge_summary(t, s),
                    None => s,
                });
            }
            Ok(JobOut::Summary(total.unwrap_or_default()))
        });
    }

    fn copy(&mut self, sel: &Selection) {
        let m = self.model.clone();
        let sel = sel.clone();
        let cells = copy_cells(&*m, &sel);
        self.spawn(JobKind::Copy, move |ctl| {
            check_copy_size(cells)?;
            ctl.check()?;
            Ok(JobOut::Text(selection_to_tsv(&*m, &sel).into(), cells))
        });
    }

    fn save(&mut self, path: &Path, kind: SaveKind) {
        let m = self.model.clone();
        let path = path.to_path_buf();
        self.spawn(JobKind::Save, move |ctl| {
            if kind == SaveKind::Xlsx {
                return Err(CoreError::Unsupported(
                    "XLSX export needs the document layer (vg-doc); the demo saves CSV only".into(),
                ));
            }
            let tmp = path.with_extension("vastgrid-tmp");
            let result = (|| {
                let f = std::fs::File::create(&tmp)?;
                let mut w = std::io::BufWriter::new(f);
                m.write_csv(&mut w, ctl)?;
                std::io::Write::flush(&mut w)?;
                drop(w);
                std::fs::rename(&tmp, &path)?;
                Ok(JobOut::Saved(path.clone()))
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            result
        });
    }

    fn edge_fn(&self) -> Option<vg_grid::EdgeFn> {
        let m = self.model.clone();
        Some(Arc::new(move |from, key, cancel| {
            m.data_edge_cancellable(from, key, cancel)
        }))
    }

    fn supports(&self, op: EditOp) -> bool {
        !matches!(
            op,
            EditOp::FillSeries
                | EditOp::PasteSpecial
                | EditOp::Charts
                | EditOp::Pivots
                | EditOp::Sheets
        )
    }

    fn replace_in_cell(
        &mut self,
        row: u64,
        col: Col,
        q: &SearchQuery,
        with: &str,
    ) -> Result<bool, String> {
        if !self.in_table(row, col) {
            return Err("That cell is outside the table.".into());
        }
        if q.col.is_some_and(|c| c != col) {
            return Ok(false);
        }
        let text = self.model.edit_text(row, col);
        match DemoModel::replace_text(&text, q, with) {
            None => Ok(false),
            Some(after) => {
                let ch = self.change(row, col, Some(after));
                self.apply(vec![ch]);
                Ok(true)
            }
        }
    }

    fn replace_all(&mut self, q: SearchQuery, with: String) -> Result<(), String> {
        if q.needle.is_empty() {
            return Err("Type something to find first.".into());
        }
        let m = self.model.clone();
        self.spawn(JobKind::Replace, move |ctl| {
            Ok(JobOut::Replace(m.replace_scan(
                &q,
                &with,
                DEMO_REPLACE_LIMIT,
                ctl,
            )?))
        });
        Ok(())
    }

    fn fill_down(&mut self, range: CellRange) -> Result<(), String> {
        self.fill(range, true)
    }

    fn fill_right(&mut self, range: CellRange) -> Result<(), String> {
        self.fill(range, false)
    }

    fn insert_rows(&mut self, at: u64, count: u64) -> Result<(), String> {
        self.structural(true, |m| m.insert_rows(at, count))
    }

    fn delete_rows(&mut self, at: u64, count: u64) -> Result<(), String> {
        self.structural(true, |m| m.delete_rows(at, count))
    }

    fn insert_cols(&mut self, at: Col, count: Col) -> Result<(), String> {
        self.structural(false, |m| m.insert_cols(at, count))
    }

    fn delete_cols(&mut self, at: Col, count: Col) -> Result<(), String> {
        self.structural(false, |m| m.delete_cols(at, count))
    }

    fn busy(&self) -> bool {
        !self.jobs.is_empty() || !self.pending.is_empty()
    }

    fn job_status(&self) -> Option<JobStatus> {
        self.jobs
            .iter()
            .rev()
            .find(|j| j.kind.visible())
            .map(|j| JobStatus {
                label: j.kind.label(),
                fraction: {
                    let p = j.handle.ctl().progress();
                    (p.total > 0).then(|| p.fraction())
                },
            })
    }

    fn cancel_jobs(&mut self) {
        for j in &mut self.jobs {
            j.handle.cancel();
            // A finished save happened and a finished sort/filter installed its view: those
            // are still reported. Anything else that finished just before Cancel is dropped.
            j.dropped |= !matches!(j.kind, JobKind::Save | JobKind::View);
        }
    }

    fn poll(&mut self) -> Vec<HostEvent> {
        let mut events = std::mem::take(&mut self.pending);
        let mut i = 0;
        while i < self.jobs.len() {
            match self.jobs[i].handle.try_take() {
                None => i += 1,
                Some(result) => {
                    let job = self.jobs.swap_remove(i);
                    if job.dropped {
                        continue;
                    }
                    match result {
                        // `DemoModel` only installs a view computed over the current rows (and
                        // never once its job was cancelled), so a finished view is valid.
                        Ok(JobOut::View) => events.push(HostEvent::ViewChanged),
                        Ok(JobOut::Replace(_)) if job.seq < self.layout_seq => {
                            events.push(HostEvent::Error(
                                "Replace all was cancelled because rows were inserted or deleted \
                                 while it ran; run it again."
                                    .into(),
                            ))
                        }
                        Ok(JobOut::Replace(plan)) => {
                            // Skip cells edited since the scan saw them.
                            let changes: Vec<CellChange> = plan
                                .into_iter()
                                .filter(|(src, col, seen, _)| {
                                    self.model.edit_text_at_source(*src, *col) == *seen
                                })
                                .map(|(src, col, _, after)| CellChange {
                                    src,
                                    col,
                                    before: self.model.edit_at_source(src, col),
                                    after: Some(after),
                                })
                                .collect();
                            let n = changes.len() as u64;
                            self.apply(changes);
                            events.push(HostEvent::Replaced {
                                cells: n,
                                skipped: 0,
                            });
                        }
                        Ok(JobOut::Hits(hits)) => events.push(HostEvent::SearchHits {
                            hits,
                            sheets: Vec::new(),
                            done: true,
                        }),
                        Ok(JobOut::Stats(stats)) => {
                            if let JobKind::Stats(col) = job.kind {
                                events.push(HostEvent::Stats { col, stats });
                            }
                        }
                        Ok(JobOut::Summary(s)) => events.push(HostEvent::Summary(s)),
                        Ok(JobOut::Text(text, cells)) => events.push(HostEvent::Copied {
                            text,
                            cells,
                            html: None,
                            cut: false,
                        }),
                        Ok(JobOut::Saved(p)) => {
                            // Clean only if no edit happened while the file was written.
                            if job.seq == self.edit_seq {
                                self.dirty = false;
                            }
                            events.push(HostEvent::Saved(p))
                        }
                        Err(CoreError::Cancelled) => {}
                        Err(e) => events.push(HostEvent::Error(format!(
                            "{} failed: {e}",
                            job.kind.label()
                        ))),
                    }
                }
            }
        }
        events
    }
}

/// Cells a copy of `sel` holds (its primary range, clipped to the table).
fn copy_cells(model: &dyn GridModel, sel: &Selection) -> u64 {
    let s = model.shape();
    let (a, b) = sel.bounds();
    if s.rows == 0 || s.cols == 0 || a.row >= s.rows || a.col >= s.cols {
        return 0;
    }
    let rows = b.row.min(s.rows - 1) - a.row + 1;
    let cols = (b.col.min(s.cols - 1) - a.col + 1) as u64;
    rows.saturating_mul(cols)
}

/// Refuses copies above [`COPY_LIMIT`] cells.
fn check_copy_size(cells: u64) -> vg_core::Result<()> {
    if cells > COPY_LIMIT {
        return Err(CoreError::Unsupported(format!(
            "copying {} cells is not supported (limit {})",
            crate::fmt::group_digits(cells),
            crate::fmt::group_digits(COPY_LIMIT)
        )));
    }
    Ok(())
}

/// Whether pasted text is the text we put on the clipboard (platforms may rewrite line ends):
/// equal once `\r\n` counts as `\n` and trailing line ends are ignored. Compares in one pass
/// without allocating (clipboard texts can be hundreds of megabytes).
pub(crate) fn same_clipboard(ours: &str, pasted: &str) -> bool {
    fn trim(mut s: &str) -> &str {
        loop {
            if let Some(t) = s.strip_suffix("\r\n") {
                s = t;
            } else if let Some(t) = s.strip_suffix('\n') {
                s = t;
            } else {
                return s;
            }
        }
    }
    fn norm(s: &str) -> impl Iterator<Item = char> + '_ {
        let mut it = s.chars().peekable();
        std::iter::from_fn(move || {
            let c = it.next()?;
            if c == '\r' && it.peek() == Some(&'\n') {
                return it.next();
            }
            Some(c)
        })
    }
    norm(trim(ours)).eq(norm(trim(pasted)))
}

/// Combines the summaries of two ranges (overlapping cells count twice, as in Excel).
pub fn merge_summary(a: RangeSummary, b: RangeSummary) -> RangeSummary {
    let pick = |x: Option<f64>, y: Option<f64>, f: fn(f64, f64) -> f64| match (x, y) {
        (Some(x), Some(y)) => Some(f(x, y)),
        (x, None) => x,
        (None, y) => y,
    };
    RangeSummary {
        count: a.count + b.count,
        numeric: a.numeric + b.numeric,
        sum: a.sum + b.sum,
        min: pick(a.min, b.min, f64::min),
        max: pick(a.max, b.max, f64::max),
        approximate: a.approximate || b.approximate,
    }
}

/// `DocumentHost` over `vg_doc::Document` (default cargo feature `doc`).
#[cfg(feature = "doc")]
pub mod doc {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use vg_core::SheetId;
    use vg_core::Value;
    use vg_doc::{
        Clipboard, DocEvent, Document, FillMode, FillSeed, FindQuery, FindScope, JobId, JobResult,
        LookIn, NumKind, PasteMode, SaveFormat, SaveScope,
    };

    /// Most rows or columns a fill-handle tooltip looks at, and the most cells it previews.
    const PREVIEW_SEEDS: u64 = 200;
    const PREVIEW_CELLS: u64 = 100_000;

    /// The vg-doc paste mode for a Paste Special choice.
    pub fn paste_mode(kind: PasteKind) -> PasteMode {
        match kind {
            PasteKind::All => PasteMode::All,
            PasteKind::Values => PasteMode::Values,
            PasteKind::Formulas => PasteMode::Formulas,
            PasteKind::Formats => PasteMode::Formats,
        }
    }

    /// The vg-doc query for an app search: `sheet` (or the whole workbook, per `opts.within`),
    /// `q.col` as a one-column range over `rows` rows. Excel wildcards (`*`, `?`, `~`) are
    /// always on in vg-doc.
    pub fn build_find_query(
        q: &SearchQuery,
        opts: FindOptions,
        sheet: SheetId,
        rows: u64,
    ) -> FindQuery {
        let scope = match opts.within {
            FindWithin::Sheet => FindScope::Sheet(sheet),
            FindWithin::Workbook => FindScope::Workbook,
        };
        let mut fq = FindQuery::new(q.needle.clone(), scope);
        fq.match_case = q.case_sensitive;
        fq.entire_cell = q.whole_cell;
        // Replace always looks in formulas, so it ignores this.
        fq.look_in = match opts.look_in {
            FindLookIn::Formulas => LookIn::Formulas,
            FindLookIn::Values => LookIn::Values,
        };
        fq.within = q.col.map(|c| CellRange {
            r0: 0,
            c0: c,
            r1: rows.saturating_sub(1),
            c1: c,
        });
        fq
    }

    /// Fill seed for a cell's edit text; `None` for a formula (its preview would need the
    /// shifted formula's value).
    fn seed_of(text: &str) -> Option<FillSeed> {
        if text.starts_with('=') {
            return None;
        }
        let t = text.trim();
        let value = if t.is_empty() {
            Value::Empty
        } else if let Ok(n) = t.parse::<f64>() {
            Value::Number(n)
        } else if t.eq_ignore_ascii_case("true") {
            Value::Bool(true)
        } else if t.eq_ignore_ascii_case("false") {
            Value::Bool(false)
        } else {
            Value::Text(text.into())
        };
        Some(FillSeed::new(value, NumKind::Plain))
    }

    fn value_text(v: &Value) -> String {
        match v {
            Value::Empty => String::new(),
            Value::Number(n) if n.fract() == 0.0 && n.abs() < 1e15 => format!("{}", *n as i64),
            Value::Number(n) => {
                let t = format!("{n:.10}");
                t.trim_end_matches('0').trim_end_matches('.').to_string()
            }
            Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
            Value::Text(t) => t.to_string(),
            _ => "#VALUE!".to_string(),
        }
    }

    /// The text of the last cell a fill of `added` cells would write after (before, when
    /// `backward`) the seeds, from the seeds' edit texts; `None` for formula seeds, no seeds,
    /// nothing added or a huge fill.
    pub fn fill_preview_text(
        seed_texts: &[String],
        added: u64,
        copy: bool,
        backward: bool,
    ) -> Option<String> {
        if added == 0 || added > PREVIEW_CELLS || seed_texts.is_empty() {
            return None;
        }
        let seeds: Vec<FillSeed> = seed_texts
            .iter()
            .map(|t| seed_of(t))
            .collect::<Option<_>>()?;
        let mode = if copy { FillMode::Copy } else { FillMode::Auto };
        let sys = vg_core::DateSystem::default();
        let out = vg_doc::series_preview(&seeds, added as usize, mode, backward, sys);
        out.last().map(value_text)
    }

    /// Part of vg-doc's refusal to paste a cut that a later edit cancelled.
    const STALE_CUT: &str = "cancelled by a later edit";

    /// Refused while a CSV is still being indexed: a column restriction would fix the last row
    /// at the current row count and miss the rows that follow.
    const STILL_LOADING: &str = "Still loading the file: try again when indexing finishes";

    /// A finished copy/cut.
    struct CopyOut {
        /// The snapshot; only for copies of at most [`SNAPSHOT_LIMIT`] cells.
        clip: Option<Clipboard>,
        text: Arc<str>,
        /// The HTML table flavour, when the clipboard wants one and the text is small enough.
        html: Option<Arc<str>>,
        cells: u64,
        cut: bool,
    }

    /// Whether a find/replace restricted to a column must wait for the row count to be exact.
    fn needs_exact_rows(q: &SearchQuery, rows_exact: bool) -> bool {
        q.col.is_some() && !rows_exact
    }

    /// A link update in the background: the link, its cancel flag and its result.
    type LinkJob = (
        usize,
        vg_core::Cancel,
        std::sync::mpsc::Receiver<Result<vg_doc::LinkRefresh, vg_doc::DocError>>,
    );

    /// Wraps a `vg_doc::Document` (first sheet only in v1).
    pub struct DocHost {
        doc: Document,
        sheet: SheetId,
        jobs: HashMap<JobId, (JobKind, f32)>,
        view_active: bool,
        /// Loading progress (below 1.0) of each sheet still loading.
        indexing: HashMap<SheetId, f32>,
        notify: Arc<dyn Notifier>,
        /// Builds the text/HTML flavours of a copy off the UI thread. Up to
        /// [`SNAPSHOT_LIMIT`] cells it works from a `Document::copy`/`cut` snapshot (taken on
        /// the caller's thread, hence the limit); above it, from the grid model alone.
        copy_job: Option<JobHandle<CopyOut>>,
        /// Whether the system clipboard takes HTML ([`DocumentHost::set_html_clipboard`]).
        html_clipboard: bool,
        /// XLSX saves in flight: their finished save reports the features it dropped.
        xlsx_saves: HashSet<JobId>,
        /// The last internal copy/cut (at most [`SNAPSHOT_LIMIT`] cells) and its `to_tsv()` text:
        /// a paste of exactly that text pastes the snapshot (keeps formulas, does a real
        /// cut-move). Identical text from another program also matches (no clipboard ownership
        /// API exists across platforms).
        last_clip: Option<(Clipboard, Arc<str>)>,
        /// Events produced outside jobs, delivered by the next `poll`.
        pending: Vec<HostEvent>,
        /// Hits reported by the running search (capped at [`DEMO_SEARCH_LIMIT`]).
        search_hits: usize,
        /// Outstanding per-range summary jobs and the merged result so far.
        summary_parts: (usize, Option<RangeSummary>),
        /// Find options of the next search / replace.
        find_opts: FindOptions,
        /// Hits of the running Workbook-scope search already reported (index into
        /// `Document::find_hits`).
        reported: usize,
        /// Sort/filter state of the sheets that are not active (`view_active` is the active one's).
        other_views: HashMap<u32, bool>,
        /// The open-time feature check has not run yet (it waits for every sheet to load).
        warn_pending: bool,
        /// A link update running in the background (link index, its result).
        link_job: Option<LinkJob>,
        /// A background count of the formulas reading each link.
        link_counts: Option<std::sync::mpsc::Receiver<Vec<usize>>>,
        /// Tell the user once that the workbook has links (never updated automatically).
        links_notice_pending: bool,
        /// An XLSX save finished; its dropped-features list is computed once the reloaded file
        /// is ready (never waiting on the UI thread).
        save_warn_pending: bool,
    }

    impl DocHost {
        /// Makes sheet `to` the one shown, with the sort/filter state it had.
        fn show(&mut self, to: SheetId) {
            if to != self.sheet {
                self.other_views.insert(self.sheet.0, self.view_active);
                self.view_active = self.other_views.remove(&to.0).unwrap_or(false);
                self.sheet = to;
            }
        }

        /// Runs `f`, which may add, delete or hide sheets, and shows the sheet that is active
        /// then.
        fn changing_sheets<T>(&mut self, f: impl FnOnce(&mut Document) -> T) -> T {
            self.doc.set_active_sheet(self.sheet);
            let gen = self.doc.sheets_generation();
            let r = f(&mut self.doc);
            if self.doc.sheets_generation() != gen {
                self.show(self.doc.active_sheet());
            }
            r
        }

        fn tabs(&self, keep: impl Fn(&vg_core::SheetMeta) -> bool) -> Vec<SheetTab> {
            let all = self.doc.sheets();
            self.doc
                .tab_order()
                .into_iter()
                .filter_map(|s| all.get(s.0 as usize).map(|m| (s, m)))
                .filter(|(_, m)| keep(m))
                .map(|(s, m)| SheetTab {
                    id: s.0,
                    name: m.name.clone(),
                })
                .collect()
        }

        fn chart_index(&self, id: usize) -> Result<usize, String> {
            self.doc
                .chart_index(id)
                .ok_or_else(|| "this chart is no longer there".to_string())
        }

        /// Opens `path` (CSV/TSV return immediately and keep indexing in the background).
        pub fn open(path: &Path, notify: Arc<dyn Notifier>) -> Result<Self, String> {
            let doc = Document::open(path, notify.clone()).map_err(|e| e.to_string())?;
            // The sheet the file opens on: never a hidden one, which has no tab.
            let sheet = doc.active_sheet();
            // Loading until the document's first `poll` reports each sheet's progress (it
            // reports every sheet once), so `busy` is right before then too.
            let indexing = (0..doc.sheets().len() as u32)
                .map(SheetId)
                .filter(|&s| !doc.grid(s).shape().rows_exact)
                .map(|s| (s, 0.0))
                .collect();
            Ok(DocHost {
                doc,
                sheet,
                jobs: HashMap::new(),
                view_active: false,
                indexing,
                notify,
                copy_job: None,
                html_clipboard: true,
                xlsx_saves: HashSet::new(),
                last_clip: None,
                pending: Vec::new(),
                search_hits: 0,
                summary_parts: (0, None),
                find_opts: FindOptions::default(),
                reported: 0,
                other_views: HashMap::new(),
                warn_pending: true,
                link_job: None,
                link_counts: None,
                links_notice_pending: true,
                save_warn_pending: false,
            })
        }

        /// Every sheet has finished loading, so `Document::dropped_on_save` returns at once
        /// (it otherwise waits for the sheets, which must never happen on the UI thread).
        fn all_loaded(&self) -> bool {
            (0..self.doc.sheets().len())
                .all(|i| self.doc.grid(SheetId(i as u32)).shape().rows_exact)
        }

        /// Reports the hits of the running Workbook-scope search `id` that were not reported
        /// yet, with their sheets (`find_hits` is authoritative; the streamed
        /// `DocEvent::SearchHits` carry no sheet).
        fn drain_workbook_hits(&mut self, id: JobId, out: &mut Vec<HostEvent>, done: bool) {
            let fresh = self.doc.find_hits(id, self.reported);
            self.reported += fresh.len();
            let room = DEMO_SEARCH_LIMIT.saturating_sub(self.search_hits);
            let fresh: Vec<_> = fresh.into_iter().take(room).collect();
            self.search_hits += fresh.len();
            if self.search_hits >= DEMO_SEARCH_LIMIT {
                self.doc.cancel(id);
            }
            if !fresh.is_empty() || done {
                out.push(HostEvent::SearchHits {
                    hits: fresh
                        .iter()
                        .map(|h| CellRef {
                            row: h.row,
                            col: h.col,
                        })
                        .collect(),
                    sheets: fresh.iter().map(|h| h.sheet.0).collect(),
                    done,
                });
            }
        }

        /// The `vg-doc` query for an app search with the current find options.
        fn find_query(&self, q: &SearchQuery) -> FindQuery {
            build_find_query(q, self.find_opts, self.sheet, self.grid().shape().rows)
        }

        /// The sheets a CSV save of the sheet shown leaves out.
        fn other_sheets_lost(&self) -> Option<String> {
            self.doc.dropped_on_csv_save(self.sheet)
        }

        fn start_save(&mut self, path: &Path, kind: SaveKind, allow_row_loss: bool) {
            // The sheet a CSV holds, and the one an XLSX opens on: an edit (a replacement in
            // the whole workbook) may have made another one active.
            self.doc.set_active_sheet(self.sheet);
            let format = match kind {
                SaveKind::Csv => SaveFormat::Csv {
                    delimiter: b',',
                    bom: false,
                },
                SaveKind::Xlsx => SaveFormat::Xlsx,
            };
            let id = if allow_row_loss {
                self.doc
                    .save_allowing_row_loss(path, format, SaveScope::WholeSheet)
            } else {
                self.doc.save(path, format, SaveScope::WholeSheet)
            };
            if kind == SaveKind::Xlsx {
                self.xlsx_saves.insert(id);
            }
            self.track(id, JobKind::Save);
        }

        fn fail(&mut self, msg: String) {
            self.pending.push(HostEvent::Error(msg));
            self.notify.wake();
        }

        /// Copies the selection's primary range; the flavours are built on a worker and reported
        /// as `Copied`. Up to [`SNAPSHOT_LIMIT`] cells the range is snapshotted with
        /// `Document::copy`/`cut` (formulas and formats survive an internal paste); above it only
        /// plain TSV is built from the grid model, and a cut is refused.
        fn start_copy(&mut self, sel: &Selection, cut: bool) {
            let grid = self.grid();
            let cells = copy_cells(&*grid, sel);
            if cells == 0 {
                // Nothing to copy: leave the system clipboard and our last copy alone.
                return;
            }
            if let Some(j) = self.copy_job.take() {
                j.cancel();
            }
            if cut && cells > SNAPSHOT_LIMIT {
                return self.fail(format!(
                    "Cut is limited to {} cells; use Copy",
                    crate::fmt::group_digits(SNAPSHOT_LIMIT)
                ));
            }
            if let Err(e) = check_copy_size(cells) {
                return self.fail(format!("Copy failed: {e}"));
            }
            let want_html = self.html_clipboard;
            if cells > SNAPSHOT_LIMIT {
                let sel = sel.clone();
                self.copy_job = Some(JobHandle::spawn("copy", self.notify.clone(), move |ctl| {
                    let text: Arc<str> = selection_to_tsv(&*grid, &sel).into();
                    ctl.check()?;
                    Ok(CopyOut {
                        clip: None,
                        text,
                        html: None, // the app builds one when it wants it and the text is small
                        cells,
                        cut: false,
                    })
                }));
                return;
            }
            let shape = grid.shape();
            let (a, b) = sel.bounds();
            let range = CellRange {
                r0: a.row,
                c0: a.col,
                r1: b.row.min(shape.rows - 1),
                c1: b.col.min(shape.cols - 1),
            };
            let clip = if cut {
                self.doc.cut(self.sheet, range)
            } else {
                self.doc.copy(self.sheet, range)
            };
            match clip {
                Ok(clip) => {
                    self.copy_job =
                        Some(JobHandle::spawn("copy", self.notify.clone(), move |ctl| {
                            let text: Arc<str> = clip.to_tsv().into();
                            ctl.check()?;
                            let html = (want_html && text.len() <= HTML_CLIPBOARD_LIMIT)
                                .then(|| Arc::<str>::from(clip.to_html()));
                            ctl.check()?;
                            Ok(CopyOut {
                                clip: Some(clip),
                                text,
                                html,
                                cells,
                                cut,
                            })
                        }));
                }
                Err(e) => self.fail(format!("{} failed: {e}", if cut { "Cut" } else { "Copy" })),
            }
        }

        fn track(&mut self, id: JobId, kind: JobKind) {
            self.jobs.insert(id, (kind, 0.0));
        }

        /// Loading progress of the least loaded sheet (1.0 once every sheet has loaded), so
        /// one sheet finishing does not end "Indexing" while another is still loading.
        fn index_fraction(&self) -> f32 {
            self.indexing
                .values()
                .copied()
                .reduce(f32::min)
                .unwrap_or(1.0)
        }

        fn cancel_kind(&mut self, kind: JobKind) {
            let old: Vec<JobId> = self
                .jobs
                .iter()
                .filter(|(_, (k, _))| *k == kind)
                .map(|(id, _)| *id)
                .collect();
            for id in old {
                self.doc.cancel(id);
                self.jobs.remove(&id);
            }
        }

        /// A per-range summary job ended without a result: stop waiting for it, so the parts
        /// that did finish are still reported (or the next request starts cleanly).
        fn summary_part_lost(&mut self, kind: Option<JobKind>) {
            if kind == Some(JobKind::Summary) {
                self.summary_parts.0 = self.summary_parts.0.saturating_sub(1);
                if self.summary_parts.0 == 0 {
                    self.summary_parts.1 = None;
                }
            }
        }
    }

    impl DocumentHost for DocHost {
        fn title(&self) -> String {
            self.doc
                .path()
                .and_then(|p| p.file_name())
                .map_or_else(|| "Untitled".into(), |n| n.to_string_lossy().into_owned())
        }
        fn path(&self) -> Option<&Path> {
            self.doc.path()
        }
        fn grid(&self) -> Arc<dyn GridModel> {
            self.doc.grid(self.sheet)
        }
        fn set_cell(&mut self, row: u64, col: Col, input: &str) -> Result<(), String> {
            self.doc
                .set_cell(self.sheet, row, col, input)
                .map_err(|e| e.to_string())
        }
        fn paste_tsv(&mut self, at: (u64, Col), tsv: &str) -> Result<(), String> {
            self.doc
                .paste_tsv(self.sheet, at, tsv)
                .map_err(|e| e.to_string())
        }
        fn clear_ranges(&mut self, ranges: &[CellRange]) -> Result<(), String> {
            // vg-doc clears one range per call (one undo step each).
            for &range in ranges {
                self.doc
                    .clear_range(self.sheet, range)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        fn undo(&mut self) -> bool {
            self.changing_sheets(Document::undo)
        }
        fn redo(&mut self) -> bool {
            self.changing_sheets(Document::redo)
        }
        fn is_dirty(&self) -> bool {
            self.doc.is_dirty()
        }
        fn sort(&mut self, keys: Vec<SortKey>) {
            let id = self.doc.sort(self.sheet, keys);
            self.track(id, JobKind::View);
        }
        fn filter(&mut self, pred: Pred) {
            let id = self.doc.filter(self.sheet, pred);
            self.track(id, JobKind::View);
        }
        fn clear_view(&mut self) {
            self.doc.clear_view(self.sheet);
            self.view_active = false;
        }
        fn view_active(&self) -> bool {
            self.view_active
        }
        fn search(&mut self, q: SearchQuery) {
            // A new search replaces the running one (its late hits are ignored in `poll`).
            self.cancel_kind(JobKind::Search);
            self.search_hits = 0;
            self.reported = 0;
            if needs_exact_rows(&q, self.grid().shape().rows_exact) {
                self.fail(STILL_LOADING.into());
                self.pending.push(HostEvent::SearchHits {
                    hits: Vec::new(),
                    sheets: Vec::new(),
                    done: true,
                });
                return;
            }
            let id = self.doc.find_all(self.find_query(&q));
            self.track(id, JobKind::Search);
        }
        fn cancel_search(&mut self) {
            self.cancel_kind(JobKind::Search);
        }
        fn column_stats(&mut self, col: Col) {
            let id = self.doc.column_stats(self.sheet, col);
            self.track(id, JobKind::Stats(col));
        }
        fn selection_summary(&mut self, ranges: &[CellRange]) {
            // One vg-doc job per range, merged as they finish; a new request replaces them.
            self.cancel_kind(JobKind::Summary);
            self.summary_parts = (ranges.len(), None);
            for &range in ranges {
                let id = self.doc.selection_summary(self.sheet, range);
                self.track(id, JobKind::Summary);
            }
        }
        fn copy(&mut self, sel: &Selection) {
            self.start_copy(sel, false);
        }
        fn native_cut(&self) -> bool {
            true
        }
        fn cut(&mut self, sel: &Selection) {
            self.start_copy(sel, true);
        }
        fn set_html_clipboard(&mut self, on: bool) {
            self.html_clipboard = on;
        }
        fn wants_html_paste(&self) -> bool {
            true
        }
        fn paste(&mut self, at: (u64, Col), text: &str, html: Option<&str>) -> Result<(), String> {
            self.paste_with(at, text, html, PasteKind::All)
        }
        fn paste_with(
            &mut self,
            at: (u64, Col),
            text: &str,
            html: Option<&str>,
            kind: PasteKind,
        ) -> Result<(), String> {
            let mode = paste_mode(kind);
            let target = CellRange {
                r0: at.0,
                c0: at.1,
                r1: at.0,
                c1: at.1,
            };
            // The text of our own last copy/cut: paste the snapshot (formulas, real cut-move).
            // Excel empties the clipboard once a cut was pasted; we paste the values again on
            // a second paste (unverified difference), as plain text.
            let internal = self
                .last_clip
                .as_ref()
                .filter(|(clip, ours)| !clip.cut_consumed() && same_clipboard(ours, text));
            if let Some((clip, _)) = internal {
                match self.doc.paste(self.sheet, target, clip, mode) {
                    Err(e) if e.to_string().contains(STALE_CUT) => {
                        // A later edit cancelled the cut: what is left is its text.
                        self.last_clip = None;
                    }
                    r => return r.map(|_| ()).map_err(|e| e.to_string()),
                }
            }
            self.doc
                .paste_external(self.sheet, target, Some(text), html, mode)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        fn calculating(&self) -> bool {
            self.doc.is_recalculating()
        }
        fn supports_formatting(&self) -> bool {
            true
        }
        fn cell_format(&self, row: u64, col: Col) -> CellFormat {
            CellFormat {
                xf: self.doc.cell_xf(self.sheet, row, col),
                numfmt: self
                    .doc
                    .cell_numfmt(self.sheet, row, col)
                    .map(|c| c.to_string()),
            }
        }
        fn format_cells(&mut self, ranges: &[CellRange], patch: &StylePatch) -> Result<(), String> {
            self.doc
                .set_style_ranges(self.sheet, ranges, patch)
                .map_err(|e| e.to_string())
        }
        fn format_borders(
            &mut self,
            ranges: &[CellRange],
            op: BorderOp,
            border: Border,
        ) -> Result<(), String> {
            for r in ranges {
                self.doc
                    .set_borders(self.sheet, *r, op, border)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        fn format_number(&mut self, ranges: &[CellRange], code: &str) -> Result<(), String> {
            for r in ranges {
                self.doc
                    .set_numfmt(self.sheet, *r, code)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        fn check_number_format(&self, code: &str) -> Result<(), String> {
            self.doc.check_numfmt(code)
        }
        fn merge_cells(&mut self, range: CellRange, kind: MergeKind) -> Result<(), String> {
            self.doc
                .merge(self.sheet, range, kind)
                .map_err(|e| e.to_string())
        }
        fn unmerge_cells(&mut self, range: CellRange) -> Result<(), String> {
            self.doc
                .unmerge(self.sheet, range)
                .map_err(|e| e.to_string())
        }
        fn is_merged(&self, range: CellRange) -> bool {
            self.doc.is_merged(self.sheet, range)
        }
        fn paint_format(&mut self, ranges: &[CellRange], fmt: &CellFormat) -> Result<(), String> {
            self.doc
                .set_xf_ranges(self.sheet, ranges, &fmt.xf)
                .map_err(|e| e.to_string())?;
            let code = fmt.numfmt.as_deref().unwrap_or("General");
            for r in ranges {
                self.doc
                    .set_numfmt(self.sheet, *r, code)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        fn supports_find_options(&self) -> bool {
            true
        }
        fn set_find_options(&mut self, opts: FindOptions) {
            self.find_opts = opts;
        }
        fn sheets(&self) -> Vec<SheetTab> {
            self.tabs(|m| !m.hidden)
        }
        fn hidden_sheets(&self) -> Vec<SheetTab> {
            self.tabs(|m| m.hidden && !m.very_hidden)
        }
        fn check_sheet_name(&self, id: u32, name: &str) -> Result<(), String> {
            self.doc.check_sheet_name(Some(SheetId(id)), name)
        }
        fn sheet_has_data(&self, id: u32) -> bool {
            self.doc.sheet_has_data(SheetId(id))
        }
        fn sheet_op(&mut self, op: SheetOp) -> Result<(), String> {
            let place = match &op {
                // Among the tabs shown -> among all, hidden sheets included.
                SheetOp::Move(id, to) => {
                    let mut others = self.sheets();
                    others.retain(|t| t.id != *id);
                    let mut order = self.doc.tab_order();
                    order.retain(|s| s.0 != *id);
                    let at = |t: &SheetTab| order.iter().position(|s| s.0 == t.id);
                    match others.get(*to) {
                        Some(next) => at(next).unwrap_or(order.len()),
                        None => others.last().and_then(at).map_or(0, |i| i + 1),
                    }
                }
                _ => 0,
            };
            self.changing_sheets(|d| match op {
                SheetOp::AddAfter(id) => d.add_sheet(Some(SheetId(id))).map(|_| ()),
                SheetOp::Rename(id, name) => d.rename_sheet(SheetId(id), &name),
                SheetOp::Duplicate(id) => d.duplicate_sheet(SheetId(id)).map(|_| ()),
                SheetOp::Move(id, _) => d.move_sheet(SheetId(id), place),
                SheetOp::Hide(id) => d.set_sheet_hidden(SheetId(id), true),
                SheetOp::Unhide(id) => d.set_sheet_hidden(SheetId(id), false),
                SheetOp::Delete(id) => d.delete_sheet(SheetId(id)),
            })
            .map_err(|e| e.to_string())
        }
        fn active_sheet(&self) -> u32 {
            self.sheet.0
        }
        fn set_active_sheet(&mut self, id: u32) -> bool {
            let metas = self.doc.sheets();
            if metas.get(id as usize).is_none_or(|m| m.hidden) {
                return false;
            }
            if id == self.sheet.0 {
                return true;
            }
            // Hits of a one-sheet search belong to the sheet that is left.
            if self.find_opts.within == FindWithin::Sheet {
                self.cancel_kind(JobKind::Search);
            }
            self.show(SheetId(id));
            self.doc.set_active_sheet(self.sheet);
            true
        }
        fn fill_series(
            &mut self,
            source: CellRange,
            target: CellRange,
            copy: bool,
        ) -> Result<(), String> {
            let mode = if copy { FillMode::Copy } else { FillMode::Auto };
            self.doc
                .fill_series(self.sheet, source, target, mode)
                .map_err(|e| e.to_string())
        }
        fn fill_preview(&self, source: CellRange, target: CellRange, copy: bool) -> Option<String> {
            let dir = vg_grid::fill_dir(source, target)?;
            let grid = self.grid();
            let texts: Vec<String> = if dir.vertical() {
                if source.rows() > PREVIEW_SEEDS {
                    return None;
                }
                (source.r0..=source.r1)
                    .map(|r| grid.edit_text(r, source.c0))
                    .collect()
            } else {
                if source.cols() as u64 > PREVIEW_SEEDS {
                    return None;
                }
                (source.c0..=source.c1)
                    .map(|c| grid.edit_text(source.r0, c))
                    .collect()
            };
            fill_preview_text(
                &texts,
                vg_grid::fill_added(source, target),
                copy,
                dir.backward(),
            )
        }
        fn dropped_before_save(&self, kind: SaveKind) -> Option<Vec<String>> {
            if !self.all_loaded() {
                return None;
            }
            let mut d = self.doc.dropped_on_save();
            if kind == SaveKind::Csv {
                // Charts and the like are not a CSV's business; lost rows are.
                d.retain(|e| crate::save_guard::is_row_loss(e));
                if self.doc.has_formatting() {
                    d.push(crate::save_guard::CSV_FORMATTING_LOSS.to_string());
                }
                d.extend(self.other_sheets_lost());
            }
            Some(d)
        }
        fn split_before_save(&self, kind: SaveKind) -> Vec<String> {
            if kind == SaveKind::Csv || !self.all_loaded() {
                return Vec::new();
            }
            self.doc.split_on_save()
        }
        fn save(&mut self, path: &Path, kind: SaveKind) {
            self.start_save(path, kind, false);
        }
        fn save_allowing_row_loss(&mut self, path: &Path, kind: SaveKind) {
            self.start_save(path, kind, true);
        }
        // `edge_fn` stays `None`: the generic `vg_grid::scan_edge` over the grid model is used.
        fn supports(&self, _op: EditOp) -> bool {
            true
        }
        fn fill_down(&mut self, range: CellRange) -> Result<(), String> {
            self.doc
                .fill_down(self.sheet, range)
                .map_err(|e| e.to_string())
        }
        fn fill_right(&mut self, range: CellRange) -> Result<(), String> {
            self.doc
                .fill_right(self.sheet, range)
                .map_err(|e| e.to_string())
        }
        fn replace_in_cell(
            &mut self,
            row: u64,
            col: Col,
            q: &SearchQuery,
            with: &str,
        ) -> Result<bool, String> {
            let fq = self.find_query(q);
            self.doc
                .replace_one(&fq, with, (self.sheet, row, col))
                .map_err(|e| e.to_string())
        }
        fn replace_all(&mut self, q: SearchQuery, with: String) -> Result<(), String> {
            self.cancel_kind(JobKind::Replace);
            if needs_exact_rows(&q, self.grid().shape().rows_exact) {
                return Err(STILL_LOADING.into());
            }
            let id = self.doc.replace_all(self.find_query(&q), &with);
            self.track(id, JobKind::Replace);
            Ok(())
        }
        fn charts(&self) -> Vec<(usize, vg_core::Chart)> {
            self.doc
                .charts()
                .iter()
                .filter(|c| c.sheet == self.sheet)
                .map(|c| (c.id, c.chart.clone()))
                .collect()
        }
        fn charts_generation(&self) -> u64 {
            self.doc
                .charts_generation()
                .wrapping_mul(65_537)
                .wrapping_add(u64::from(self.sheet.0))
        }
        fn data_generation(&self) -> u64 {
            self.doc
                .values_generation()
                .wrapping_mul(1_000_003)
                .wrapping_add(self.doc.recalc_generation().wrapping_mul(131))
                .wrapping_add(self.doc.views_generation().wrapping_mul(8_191))
                .wrapping_add(self.indexing.len() as u64)
        }
        fn chart_values(&self) -> Option<Arc<dyn vg_core::ChartValues>> {
            Some(Arc::new(self.doc.chart_reader()))
        }
        fn insert_chart(
            &mut self,
            kind: vg_core::ChartKind,
            range: CellRange,
        ) -> Result<(), String> {
            let Some(range) = self.doc.charted_range(self.sheet, range) else {
                return Err(
                    "The cells selected are not next to each other in the sheet: clear the sort \
                     first"
                        .into(),
                );
            };
            self.doc
                .insert_chart(self.sheet, kind, range)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        fn views_generation(&self) -> u64 {
            self.doc.views_generation()
        }
        fn shown_rows(&self) -> vg_core::ShownRows {
            self.doc.shown_rows(self.sheet)
        }
        fn set_chart(&mut self, id: usize, chart: vg_core::Chart) -> Result<(), String> {
            let index = self.chart_index(id)?;
            self.doc.set_chart(index, chart).map_err(|e| e.to_string())
        }
        fn set_chart_anchor(&mut self, id: usize, to: vg_core::ChartAnchor) -> Result<(), String> {
            let index = self.chart_index(id)?;
            self.doc
                .set_chart_anchor(index, to)
                .map_err(|e| e.to_string())
        }
        fn delete_chart(&mut self, id: usize) -> Result<(), String> {
            let index = self.chart_index(id)?;
            self.doc.delete_chart(index).map_err(|e| e.to_string())
        }
        fn pivot_at(&self, at: CellRef) -> Option<usize> {
            if self.view_active {
                return None;
            }
            self.doc.pivot_at(self.sheet, at)
        }
        fn pivot_draft(&self, at: CellRef, range: CellRange) -> Result<PivotDraft, String> {
            if self.view_active {
                return Err(
                    "PivotTables read cells by their place in the sheet: clear the sort or \
                     filter first"
                        .into(),
                );
            }
            let text = |s: &vg_core::PivotSource| match s {
                vg_core::PivotSource::Range(r) => r.to_formula(),
                vg_core::PivotSource::Named(n) => n.clone(),
            };
            if let Some(i) = self.doc.pivot_at(self.sheet, at) {
                let p = &self.doc.pivots()[i];
                let Some(spec) = p.pivot.spec.clone() else {
                    return Err(format!(
                        "PivotTable '{}' uses features this version cannot change; it is \
                         kept as it is",
                        p.pivot.name
                    ));
                };
                let fields = self
                    .doc
                    .pivot_fields(&p.pivot.source)
                    .map_err(|e| e.to_string())?;
                return Ok(PivotDraft {
                    source_text: text(&p.pivot.source),
                    source: p.pivot.source.clone(),
                    fields,
                    existing: Some((p.sheet, p.pivot.name.clone())),
                    spec,
                });
            }
            let source = self
                .doc
                .pivot_source_for(self.sheet, range)
                .map_err(|e| e.to_string())?;
            let fields = self.doc.pivot_fields(&source).map_err(|e| e.to_string())?;
            if fields.iter().all(|f| f.trim().is_empty()) {
                return Err("The source has no headings: its first row names the fields".into());
            }
            Ok(PivotDraft {
                source_text: text(&source),
                source,
                fields,
                existing: None,
                // Excel's layout of a new pivot.
                spec: vg_core::PivotSpec {
                    form: vg_core::PivotForm::Compact,
                    ..Default::default()
                },
            })
        }
        fn pivot_job(
            &self,
            source: &vg_core::PivotSource,
            spec: &vg_core::PivotSpec,
        ) -> Result<JobHandle<vg_core::PivotOutput>, String> {
            self.doc
                .start_pivot(source, spec)
                .map_err(|e| e.to_string())
        }
        fn pivot_apply(
            &mut self,
            draft: &PivotDraft,
            spec: vg_core::PivotSpec,
            out: &vg_core::PivotOutput,
            new_sheet: bool,
            at: CellRef,
        ) -> Result<(PivotKey, Option<u32>), String> {
            if let Some(key) = &draft.existing {
                let i = self
                    .doc
                    .pivots()
                    .iter()
                    .position(|p| p.sheet == key.0 && p.pivot.name == key.1)
                    .ok_or_else(|| format!("PivotTable '{}' is no longer there", key.1))?;
                self.doc
                    .update_pivot(i, spec, out)
                    .map_err(|e| e.to_string())?;
                return Ok((key.clone(), None));
            }
            let target = if new_sheet {
                vg_doc::PivotTarget::NewSheet
            } else {
                if self.view_active {
                    return Err("clear the sort or filter of the sheet first".into());
                }
                vg_doc::PivotTarget::Cell(self.sheet, at)
            };
            let before = self.doc.sheets().len();
            // The app shows the new sheet (`Some` below).
            let i = self
                .doc
                .insert_pivot(draft.source.clone(), spec, out, target)
                .map_err(|e| e.to_string())?;
            let added = (self.doc.sheets().len() > before).then_some(before as u32);
            let p = &self.doc.pivots()[i];
            Ok(((p.sheet, p.pivot.name.clone()), added))
        }
        fn insert_rows(&mut self, at: u64, count: u64) -> Result<(), String> {
            self.doc
                .insert_rows(self.sheet, at, count)
                .map_err(|e| e.to_string())
        }
        fn delete_rows(&mut self, at: u64, count: u64) -> Result<(), String> {
            self.doc
                .delete_rows(self.sheet, at, count)
                .map_err(|e| e.to_string())
        }
        fn insert_cols(&mut self, at: Col, count: Col) -> Result<(), String> {
            self.doc
                .insert_cols(self.sheet, at, count)
                .map_err(|e| e.to_string())
        }
        fn delete_cols(&mut self, at: Col, count: Col) -> Result<(), String> {
            self.doc
                .delete_cols(self.sheet, at, count)
                .map_err(|e| e.to_string())
        }
        fn busy(&self) -> bool {
            !self.jobs.is_empty()
                || self.copy_job.is_some()
                || !self.indexing.is_empty()
                || self.link_job.is_some()
                || self.link_counts.is_some()
                || self.save_warn_pending
                || !self.pending.is_empty()
        }
        fn job_status(&self) -> Option<JobStatus> {
            if self.copy_job.is_some() {
                return Some(JobStatus {
                    label: JobKind::Copy.label(),
                    fraction: None,
                });
            }
            if !self.indexing.is_empty() {
                return Some(JobStatus {
                    label: "Indexing",
                    fraction: Some(self.index_fraction()),
                });
            }
            self.jobs
                .values()
                .find(|(k, _)| k.visible())
                .map(|(k, f)| JobStatus {
                    label: k.label(),
                    fraction: Some(*f),
                })
        }
        fn cancel_jobs(&mut self) {
            // A cancelled copy or cut reports nothing (the app drops its pending-cut state).
            if let Some(j) = self.copy_job.take() {
                j.cancel();
            }
            for id in self.jobs.keys() {
                self.doc.cancel(*id);
            }
        }
        fn links(&self) -> Vec<LinkRow> {
            self.doc
                .external_links()
                .into_iter()
                .map(|l| LinkRow {
                    index: l.index,
                    file: l.file,
                    target: l.target,
                    path: l.path.map(|p| p.display().to_string()),
                    state: match l.status {
                        vg_doc::LinkStatus::Found => LinkState::Found,
                        vg_doc::LinkStatus::NotFound => LinkState::NotFound,
                        vg_doc::LinkStatus::Network => LinkState::Network,
                        vg_doc::LinkStatus::Unsupported => LinkState::Unsupported,
                    },
                    formulas: l.formulas,
                    changed: l.changed,
                })
                .collect()
        }
        fn update_link(&mut self, index: usize, allow_network: bool) -> Result<(), String> {
            if self.link_job.is_some() {
                return Err("a link is already being updated".into());
            }
            let plan = if allow_network {
                self.doc.plan_link_update_confirmed(index)
            } else {
                self.doc.plan_link_update(index)
            }
            .map_err(|e| e.to_string())?;
            let (tx, rx) = std::sync::mpsc::channel();
            let notify = self.notify.clone();
            let cancel = vg_core::Cancel::new();
            let c = cancel.clone();
            std::thread::Builder::new()
                .name("vg-link-update".into())
                .spawn(move || {
                    let _ = tx.send(plan.run(&c));
                    notify.wake();
                })
                .map_err(|e| e.to_string())?;
            self.link_job = Some((index, cancel, rx));
            Ok(())
        }
        fn cancel_link_update(&mut self) {
            if let Some((_, c, _)) = &self.link_job {
                c.cancel();
            }
        }
        fn request_link_counts(&mut self) {
            let Some(counter) = self.doc.link_formula_counter() else {
                return;
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let notify = self.notify.clone();
            let spawned = std::thread::Builder::new()
                .name("vg-link-count".into())
                .spawn(move || {
                    let _ = tx.send(counter.run());
                    notify.wake();
                });
            if spawned.is_ok() {
                self.link_counts = Some(rx);
            }
        }
        fn change_link_source(&mut self, index: usize, path: &Path) -> Result<(), String> {
            self.doc
                .change_link_source(index, path)
                .map_err(|e| e.to_string())
        }
        fn break_link(&mut self, index: usize) -> Result<usize, String> {
            self.doc.break_link(index).map_err(|e| e.to_string())
        }
        fn remove_unused_links(&mut self) -> Result<usize, String> {
            self.doc.remove_unused_links().map_err(|e| e.to_string())
        }
        fn poll(&mut self) -> Vec<HostEvent> {
            let mut out = std::mem::take(&mut self.pending);
            if self.links_notice_pending {
                self.links_notice_pending = false;
                if let Some(n) = self.doc.links_notice() {
                    out.push(HostEvent::Notice(n));
                }
            }
            if let Some(rx) = &self.link_counts {
                match rx.try_recv() {
                    Ok(c) => {
                        self.link_counts = None;
                        out.push(HostEvent::LinkCounts(c));
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => self.link_counts = None,
                }
            }
            if let Some((index, _, rx)) = &self.link_job {
                let index = *index;
                match rx.try_recv() {
                    Ok(Ok(refresh)) => {
                        self.link_job = None;
                        match self.doc.apply_link_update(refresh) {
                            Ok(r) => {
                                let mut msg = format!("Link {index} updated ({} cells)", r.cells);
                                if !r.missing_sheets.is_empty() {
                                    msg += &format!(
                                        "; sheets not in the linked file: {}",
                                        r.missing_sheets.join(", ")
                                    );
                                }
                                if !r.missing_names.is_empty() {
                                    msg += &format!(
                                        "; names not in the linked file: {}",
                                        r.missing_names.join(", ")
                                    );
                                }
                                if r.truncated {
                                    msg += "; the linked file was only partly read";
                                }
                                out.push(HostEvent::Notice(msg));
                            }
                            Err(e) => out.push(HostEvent::Error(format!("Update failed: {e}"))),
                        }
                    }
                    Ok(Err(vg_doc::DocError::Core(CoreError::Cancelled))) => {
                        self.link_job = None;
                        out.push(HostEvent::Notice("Update cancelled".into()));
                    }
                    Ok(Err(e)) => {
                        self.link_job = None;
                        out.push(HostEvent::Error(format!("Update failed: {e}")));
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => self.link_job = None,
                }
            }
            if let Some(r) = self.copy_job.as_ref().and_then(|j| j.try_take()) {
                self.copy_job = None;
                match r {
                    Ok(CopyOut {
                        clip,
                        text,
                        html,
                        cells,
                        cut,
                    }) => {
                        // A snapshot only exists for small copies; a large copy replaces the
                        // clipboard, so the older snapshot is stale (and not kept alive).
                        self.last_clip = clip.map(|c| (c, text.clone()));
                        out.push(HostEvent::Copied {
                            text,
                            cells,
                            html,
                            cut,
                        });
                    }
                    Err(CoreError::Cancelled) => {}
                    Err(e) => out.push(HostEvent::Error(format!("Copy failed: {e}"))),
                }
            }
            let events = self.doc.poll();
            if let Some(was) = self.doc.take_sheet_map() {
                // The saved file has the sheets in tab order, without the deleted ones.
                let now = |id: u32| was.iter().position(|s| s.0 == id).map(|i| i as u32);
                let views = std::mem::take(&mut self.other_views);
                self.other_views = views
                    .into_iter()
                    .filter_map(|(id, v)| now(id).map(|id| (id, v)))
                    .collect();
                self.sheet = now(self.sheet.0).map_or(self.doc.active_sheet(), SheetId);
                self.doc.set_active_sheet(self.sheet);
                self.indexing.clear();
                out.push(HostEvent::SheetsRenumbered);
            }
            // Once every sheet has loaded and its formulas are registered, so neither list
            // waits for the file (both would otherwise block the UI thread).
            if self.save_warn_pending && self.all_loaded() && self.doc.dropped_on_save_ready() {
                self.save_warn_pending = false;
                // What the save lost was known to the document it was saved from; the
                // reopened file no longer has it.
                let mut dropped = self.doc.dropped_by_last_save();
                for d in self.doc.dropped_on_save() {
                    if !dropped.contains(&d) {
                        dropped.push(d);
                    }
                }
                if !dropped.is_empty() {
                    out.push(HostEvent::Dropped(dropped));
                }
            }
            if self.warn_pending
                && self.all_loaded()
                && self.doc.dropped_on_save_ready()
                && self.doc.source_formulas_ready()
            {
                self.warn_pending = false;
                let dropped = self.doc.dropped_on_save();
                let not_recalculated = self.doc.formulas_not_recalculated();
                if !dropped.is_empty() || !not_recalculated.is_empty() {
                    out.push(HostEvent::Warnings {
                        dropped,
                        not_recalculated,
                    });
                }
            }
            if !self.indexing.is_empty() {
                // A sheet deleted (or a document reloaded with fewer sheets) while loading
                // reports no more progress.
                let n = self.doc.sheets().len();
                self.indexing.retain(|s, _| (s.0 as usize) < n);
            }
            for ev in events {
                match ev {
                    DocEvent::IndexProgress { sheet, fraction } => {
                        if fraction < 1.0 {
                            self.indexing.insert(sheet, fraction);
                        } else {
                            self.indexing.remove(&sheet);
                        }
                        // The app shows one progress: 1.0 once every sheet has loaded.
                        out.push(HostEvent::IndexProgress(self.index_fraction()));
                    }
                    DocEvent::RowsGrown(_) | DocEvent::Invalidated(_) => {}
                    DocEvent::JobProgress { id, fraction } => {
                        if let Some(j) = self.jobs.get_mut(&id) {
                            j.1 = fraction;
                        }
                    }
                    DocEvent::SearchHits { id, .. }
                        if self.jobs.get(&id).is_some_and(|j| j.0 == JobKind::Search)
                            && self.find_opts.within == FindWithin::Workbook =>
                    {
                        self.drain_workbook_hits(id, &mut out, false);
                    }
                    DocEvent::SearchHits { id, hits } => {
                        if self.jobs.get(&id).is_some_and(|j| j.0 == JobKind::Search) {
                            // Display cap: stop the scan once enough hits were reported.
                            let room = DEMO_SEARCH_LIMIT.saturating_sub(self.search_hits);
                            let hits: Vec<CellRef> = hits.into_iter().take(room).collect();
                            self.search_hits += hits.len();
                            if self.search_hits >= DEMO_SEARCH_LIMIT {
                                self.doc.cancel(id);
                            }
                            if !hits.is_empty() {
                                out.push(HostEvent::SearchHits {
                                    hits,
                                    sheets: Vec::new(),
                                    done: false,
                                })
                            }
                        }
                    }
                    DocEvent::JobDone { id, result } => {
                        let kind = self.jobs.remove(&id).map(|j| j.0);
                        let xlsx_save = self.xlsx_saves.remove(&id);
                        match result {
                            // vg-doc also ends a search with `ViewChanged`; only sort/filter jobs
                            // move rows.
                            JobResult::ViewChanged if kind == Some(JobKind::View) => {
                                self.view_active = true;
                                out.push(HostEvent::ViewChanged);
                            }
                            JobResult::ViewChanged if kind == Some(JobKind::Replace) => {
                                let (cells, skipped) = self
                                    .doc
                                    .find_status(id)
                                    .map_or((0, 0), |s| (s.replaced, s.skipped));
                                out.push(HostEvent::Replaced { cells, skipped });
                            }
                            JobResult::ViewChanged => {}
                            JobResult::Stats(stats) => {
                                if let Some(JobKind::Stats(col)) = kind {
                                    out.push(HostEvent::Stats { col, stats });
                                }
                            }
                            JobResult::Summary(s) if kind == Some(JobKind::Summary) => {
                                let (left, acc) = &mut self.summary_parts;
                                *left = left.saturating_sub(1);
                                let total = match acc.take() {
                                    Some(t) => merge_summary(t, s),
                                    None => s,
                                };
                                if *left == 0 {
                                    out.push(HostEvent::Summary(total));
                                } else {
                                    *acc = Some(total);
                                }
                            }
                            JobResult::Summary(_) => {}
                            JobResult::Saved(p) => {
                                out.push(HostEvent::Saved(p));
                                if xlsx_save {
                                    // The saved file is being reopened: ask once that is done.
                                    self.save_warn_pending = true;
                                    let w = self.doc.take_save_warnings();
                                    if !w.is_empty() {
                                        out.push(HostEvent::SaveWarnings(w));
                                    }
                                }
                            }
                            JobResult::Failed(msg) => {
                                self.summary_part_lost(kind);
                                out.push(HostEvent::Error(msg));
                            }
                            JobResult::Cancelled => self.summary_part_lost(kind),
                        }
                        if kind == Some(JobKind::Search) {
                            if self.find_opts.within == FindWithin::Workbook {
                                self.drain_workbook_hits(id, &mut out, true);
                            } else {
                                out.push(HostEvent::SearchHits {
                                    hits: Vec::new(),
                                    sheets: Vec::new(),
                                    done: true,
                                });
                            }
                        }
                    }
                }
            }
            out
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::{Duration, Instant};
        use vg_core::{CmpOp, NoopNotifier, SortKind, Value};

        /// Polls until no tracked job or indexing is left.
        fn wait(h: &mut DocHost) -> Vec<HostEvent> {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut all = Vec::new();
            while Instant::now() < deadline {
                all.extend(h.poll());
                if h.jobs.is_empty()
                    && h.indexing.is_empty()
                    && h.copy_job.is_none()
                    && !h.save_warn_pending
                {
                    // One more poll picks up anything emitted after the last job finished.
                    all.extend(h.poll());
                    return all;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!("jobs did not finish: {all:?}");
        }

        #[test]
        fn edit_links_list_notice_and_break() {
            let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../testdata/xlsx/external_link.xlsx");
            let mut h = DocHost::open(&fixture, Arc::new(NoopNotifier)).unwrap();
            // Told once, never updated by itself.
            let mut notices = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut ready = false;
            while Instant::now() < deadline && !ready {
                for e in h.poll() {
                    if let HostEvent::Notice(n) = e {
                        notices.push(n);
                    }
                }
                ready = h.doc.source_formulas_ready();
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(ready);
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert!(notices[0].contains("Edit Links"));
            assert!(h.poll().iter().all(|e| !matches!(e, HostEvent::Notice(_))));
            let rows = h.links();
            assert_eq!(rows.len(), 1);
            assert_eq!((rows[0].index, rows[0].file.as_str()), (1, "Book2.xlsx"));
            // A Windows path from the fixture is not a file here.
            assert_eq!(rows[0].state, LinkState::NotFound);
            assert!(h.update_link(1, false).is_err());
            assert!(h.update_link(7, false).is_err());
            // Counting is a background step.
            h.request_link_counts();
            let mut counts = None;
            let end = Instant::now() + Duration::from_secs(20);
            while counts.is_none() && Instant::now() < end {
                for e in h.poll() {
                    if let HostEvent::LinkCounts(c) = e {
                        counts = Some(c);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(counts, Some(vec![5]));
            // Break Link works through the host, and undo takes it back.
            assert_eq!(h.break_link(1).unwrap(), 5);
            assert!(h.undo());
            assert_eq!(h.break_link(1).unwrap(), 5);
            // Nothing is left that reads the link now: Remove Unused drops it.
            assert_eq!(h.remove_unused_links().unwrap(), 1);
            assert_eq!(h.remove_unused_links().unwrap(), 0);
        }

        /// A file still loading is `busy` from the moment it is opened (before any `poll`)
        /// until it has loaded.
        #[test]
        fn loading_is_busy_from_open_until_done() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("big.csv");
            let mut body = String::from("a,b,c\n");
            for i in 0..100_000 {
                body.push_str(&format!("{i},{},text {i}\n", i * 2));
            }
            std::fs::write(&path, body).unwrap();
            let mut h = DocHost::open(&path, Arc::new(NoopNotifier)).unwrap();
            if !h.busy() {
                // Only when it had already finished inside `open`.
                assert!(h.grid().shape().rows_exact);
            }
            wait(&mut h);
            assert!(!h.busy());
            assert!(h.grid().shape().rows_exact, "loaded once no longer busy");
            assert_eq!(h.grid().shape().rows, 100_000);
        }

        /// Loading is tracked per sheet: the status shows the least loaded one, one sheet
        /// finishing does not end it for another, and a sheet that no longer exists does not
        /// keep it going.
        #[test]
        fn loading_progress_is_per_sheet() {
            let (_d, mut h) = open_csv("data.csv", "a,b\n1,2\n");
            assert!(!h.busy() && h.job_status().is_none());
            h.indexing.insert(SheetId(0), 0.5);
            h.indexing.insert(SheetId(7), 0.25);
            assert!(h.busy());
            let st = h.job_status().unwrap();
            assert_eq!((st.label, st.fraction), ("Indexing", Some(0.25)));
            // Sheet 7 does not exist: the next poll drops it.
            h.poll();
            let st = h.job_status().unwrap();
            assert_eq!((st.label, st.fraction), ("Indexing", Some(0.5)));
            assert_eq!(h.index_fraction(), 0.5);
            h.indexing.clear();
            assert_eq!(h.index_fraction(), 1.0);
            assert!(!h.busy());
        }

        fn open_csv(name: &str, body: &str) -> (tempfile::TempDir, DocHost) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            let mut h = DocHost::open(&path, Arc::new(NoopNotifier)).unwrap();
            wait(&mut h);
            // Row edits are refused until the row count is exact.
            let deadline = Instant::now() + Duration::from_secs(20);
            while !h.grid().shape().rows_exact && Instant::now() < deadline {
                h.poll();
                std::thread::sleep(Duration::from_millis(2));
            }
            (dir, h)
        }

        fn find_row(h: &DocHost, col: Col, text: &str) -> Option<u64> {
            let g = h.grid();
            (0..g.shape().rows).find(|&r| g.edit_text(r, col) == text)
        }

        #[test]
        fn paste_special_kinds_map_to_vg_doc_modes() {
            assert_eq!(paste_mode(PasteKind::All), PasteMode::All);
            assert_eq!(paste_mode(PasteKind::Values), PasteMode::Values);
            assert_eq!(paste_mode(PasteKind::Formulas), PasteMode::Formulas);
            assert_eq!(paste_mode(PasteKind::Formats), PasteMode::Formats);
        }

        #[test]
        fn find_options_become_the_find_query() {
            let q = SearchQuery {
                needle: "x*".into(),
                case_sensitive: true,
                whole_cell: true,
                col: Some(3),
            };
            let sheet = SheetId(2);
            let sheet_formulas = FindOptions::default();
            let fq = build_find_query(&q, sheet_formulas, sheet, 50);
            assert_eq!(fq.text, "x*");
            assert!(fq.match_case && fq.entire_cell);
            assert!(matches!(fq.scope, FindScope::Sheet(s) if s == sheet));
            assert!(matches!(fq.look_in, LookIn::Formulas));
            let w = fq.within.unwrap();
            assert_eq!((w.r0, w.r1, w.c0, w.c1), (0, 49, 3, 3));

            let wb_values = FindOptions {
                within: FindWithin::Workbook,
                look_in: FindLookIn::Values,
            };
            let q = SearchQuery {
                needle: "a".into(),
                case_sensitive: false,
                whole_cell: false,
                col: None,
            };
            let fq = build_find_query(&q, wb_values, sheet, 50);
            assert!(matches!(fq.scope, FindScope::Workbook));
            assert!(matches!(fq.look_in, LookIn::Values));
            assert!(!fq.match_case && !fq.entire_cell && fq.within.is_none());
        }

        #[test]
        fn fill_preview_shows_the_last_value_of_the_series() {
            let t = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
            assert_eq!(
                fill_preview_text(&t(&["1", "2"]), 3, false, false),
                Some("5".into())
            );
            // Ctrl held: copies repeat the seeds.
            assert_eq!(
                fill_preview_text(&t(&["1", "2"]), 3, true, false),
                Some("1".into())
            );
            // Filling up continues the series backwards.
            assert_eq!(
                fill_preview_text(&t(&["3", "4"]), 2, false, true),
                Some("1".into())
            );
            // Formulas, nothing to add and huge fills have no cheap preview.
            assert_eq!(fill_preview_text(&t(&["=A1+1"]), 3, false, false), None);
            assert_eq!(fill_preview_text(&t(&["1"]), 0, false, false), None);
            assert_eq!(fill_preview_text(&t(&["1"]), 1_000_000, false, false), None);
            assert_eq!(fill_preview_text(&[], 3, false, false), None);
        }

        #[test]
        fn fill_handle_fill_and_paste_special_values() {
            let (_dir, mut h) = open_csv("f.csv", "a\n1\n2\n\n\n\n");
            let src = CellRange {
                r0: 0,
                c0: 0,
                r1: 1,
                c1: 0,
            };
            let target = CellRange {
                r0: 0,
                c0: 0,
                r1: 4,
                c1: 0,
            };
            assert_eq!(h.fill_preview(src, target, false), Some("5".into()));
            h.fill_series(src, target, false).unwrap();
            assert_eq!(h.grid().edit_text(4, 0), "5");
            // Ctrl held copies the two seeds over and over: 1, 2, 1, 2, 1.
            h.fill_series(src, target, true).unwrap();
            assert_eq!(h.grid().edit_text(4, 0), "1");
            // Paste Special > Values writes the text, formats untouched.
            h.paste_with((0, 0), "9", None, PasteKind::Values).unwrap();
            assert_eq!(h.grid().edit_text(0, 0), "9");
        }

        #[test]
        fn opened_file_reports_what_it_cannot_keep_once_loaded() {
            let src =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/dropped.xlsx");
            let mut h = DocHost::open(&src, Arc::new(NoopNotifier)).unwrap();
            let mut ev = wait(&mut h);
            // Formula registration finishes a little after loading does.
            let deadline = Instant::now() + Duration::from_secs(20);
            while !ev.iter().any(|e| matches!(e, HostEvent::Warnings { .. }))
                && Instant::now() < deadline
            {
                ev.extend(h.poll());
                std::thread::sleep(Duration::from_millis(2));
            }
            let warn = ev.iter().find_map(|e| match e {
                HostEvent::Warnings { dropped, .. } => Some(dropped.clone()),
                _ => None,
            });
            assert!(
                warn.is_some_and(|d| d.iter().any(|f| f == "1 chart")),
                "{ev:?}"
            );
            // Known without waiting, for the pre-save dialog; CSV does not care about charts.
            assert!(h
                .dropped_before_save(SaveKind::Xlsx)
                .is_some_and(|d| d.iter().any(|f| f == "1 chart")));
            // A CSV holds values only: no chart warning, but the file's formats are named.
            let csv = h.dropped_before_save(SaveKind::Csv).unwrap();
            assert!(csv.iter().all(|e| e.contains("formatting")), "{csv:?}");
        }

        #[test]
        fn xlsx_save_of_a_big_sheet_names_the_split_before_saving() {
            let (_d, mut h) = open_csv("big.csv", "a,b\n1,2\n3,4\n5,6\n7,8\n9,10\n");
            // Fits one worksheet: nothing to confirm.
            assert!(h.split_before_save(SaveKind::Xlsx).is_empty());
            h.doc.set_xlsx_row_limit(3);
            assert_eq!(
                h.split_before_save(SaveKind::Xlsx),
                vec!["big has 5 rows; it will be saved as 3 worksheets"]
            );
            // A CSV is one file of any length.
            assert!(h.split_before_save(SaveKind::Csv).is_empty());
            // The split is not a lost feature: the "will not keep" list stays empty.
            assert!(h
                .dropped_before_save(SaveKind::Xlsx)
                .is_some_and(|d| d.is_empty()));
        }

        #[test]
        fn xlsx_save_of_a_big_sheet_splits_and_reopens_as_several_sheets() {
            let (dir, mut h) = open_csv("big.csv", "a,b\n1,2\n3,4\n5,6\n7,8\n9,10\n");
            h.doc.set_xlsx_row_limit(3);
            h.save(&dir.path().join("out.xlsx"), SaveKind::Xlsx);
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut saved = false;
            while !saved && Instant::now() < deadline {
                saved = h.poll().iter().any(|e| matches!(e, HostEvent::Saved(_)));
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(saved, "the save finished");
            let names: Vec<String> = h.doc.sheets().into_iter().map(|m| m.name).collect();
            assert_eq!(names, vec!["big", "big (2)", "big (3)"]);
        }

        #[test]
        fn opens_edits_and_saves_a_csv() {
            let (dir, mut h) = open_csv("data.csv", "name,qty\na,1\nb,2\nc,3\n");
            assert_eq!(h.title(), "data.csv");
            let g = h.grid();
            assert_eq!(g.shape().cols, 2);
            let r = find_row(&h, 0, "b").unwrap();
            assert_eq!(g.edit_text(r, 1), "2");
            assert!(!h.is_dirty());
            h.set_cell(r, 1, "20").unwrap();
            assert!(h.is_dirty());
            assert_eq!(h.grid().edit_text(r, 1), "20");
            assert!(h.undo());
            assert_eq!(h.grid().edit_text(r, 1), "2");
            assert!(h.redo());

            let out = dir.path().join("out.csv");
            h.save(&out, SaveKind::Csv);
            let ev = wait(&mut h);
            assert!(ev.contains(&HostEvent::Saved(out.clone())), "{ev:?}");
            assert!(!h.is_dirty());
            let text = std::fs::read_to_string(&out).unwrap();
            assert!(text.contains("b,20"), "{text}");
        }

        #[test]
        fn search_does_not_report_a_view_change() {
            let (_dir, mut h) = open_csv("s.csv", "k\nx\ny\nx\n");
            h.search(SearchQuery {
                needle: "x".into(),
                case_sensitive: false,
                whole_cell: true,
                col: None,
            });
            let ev = wait(&mut h);
            assert!(!ev.contains(&HostEvent::ViewChanged), "{ev:?}");
            assert!(!h.view_active());
            let hits: usize = ev
                .iter()
                .map(|e| match e {
                    HostEvent::SearchHits { hits, .. } => hits.len(),
                    _ => 0,
                })
                .sum();
            assert_eq!(hits, 2, "{ev:?}");
            assert!(ev
                .iter()
                .any(|e| matches!(e, HostEvent::SearchHits { done: true, .. })));
        }

        fn rng(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
            CellRange { r0, c0, r1, c1 }
        }

        fn query(needle: &str) -> SearchQuery {
            SearchQuery {
                needle: needle.into(),
                case_sensitive: false,
                whole_cell: false,
                col: None,
            }
        }

        fn sel(r0: u64, c0: Col, r1: u64, c1: Col) -> Selection {
            let mut s = Selection::cell(r0, c0);
            s.click(r1, c1, true, false);
            s
        }

        /// Copies/cuts and returns the `Copied` event.
        fn copied(h: &mut DocHost, ev: Vec<HostEvent>) -> (Arc<str>, Option<Arc<str>>, bool) {
            let _ = h;
            ev.into_iter()
                .find_map(|e| match e {
                    HostEvent::Copied {
                        text, html, cut, ..
                    } => Some((text, html, cut)),
                    _ => None,
                })
                .expect("a Copied event")
        }

        #[test]
        fn fill_down_and_right() {
            let (_dir, mut h) = open_csv("f.csv", "a,b\n1,x\n2,y\n3,z\n");
            for op in [
                EditOp::FillDown,
                EditOp::FillRight,
                EditOp::Replace,
                EditOp::InsertDelete,
            ] {
                assert!(h.supports(op), "{op:?}");
            }
            assert!(h.edge_fn().is_none());
            let g = h.grid();
            let top = find_row(&h, 0, "1").unwrap();
            h.fill_down(rng(top, 0, top + 2, 1)).unwrap();
            for r in top..=top + 2 {
                assert_eq!(g.edit_text(r, 0), "1");
                assert_eq!(g.edit_text(r, 1), "x");
            }
            assert!(h.undo());
            assert_eq!(h.grid().edit_text(top + 1, 1), "y");
            h.fill_right(rng(top, 0, top + 1, 1)).unwrap();
            assert_eq!(g.edit_text(top, 1), "1");
            assert_eq!(g.edit_text(top + 1, 1), "2");
            assert!(h.undo());
            assert_eq!(h.grid().edit_text(top + 1, 1), "y");
        }

        #[test]
        fn replace_in_cell_and_all() {
            let (_dir, mut h) = open_csv("r.csv", "k,v\nfoo,foo bar\nbar,foo foo\nbaz,x\n");
            let r = find_row(&h, 0, "foo").unwrap();
            assert_eq!(h.replace_in_cell(r, 1, &query("foo"), "qux"), Ok(true));
            assert_eq!(h.grid().edit_text(r, 1), "qux bar");
            assert_eq!(h.replace_in_cell(r, 1, &query("zzz"), "-"), Ok(false));
            assert!(h.undo());
            assert_eq!(h.grid().edit_text(r, 1), "foo bar");

            h.replace_all(query("foo"), "Q".into()).unwrap();
            let ev = wait(&mut h);
            // Three cells hold "foo": A2, B2 and B3.
            assert!(
                ev.contains(&HostEvent::Replaced {
                    cells: 3,
                    skipped: 0
                }),
                "{ev:?}"
            );
            let g = h.grid();
            assert_eq!(g.edit_text(r, 0), "Q");
            let r2 = find_row(&h, 0, "bar").unwrap();
            assert_eq!(g.edit_text(r2, 1), "Q Q");
            // One undo step.
            assert!(h.undo());
            assert_eq!(h.grid().edit_text(r2, 1), "foo foo");
            assert_eq!(h.grid().edit_text(r, 0), "foo");

            // Entire-cell and case options reach vg-doc.
            let mut q = query("FOO");
            q.case_sensitive = true;
            h.replace_all(q, "n".into()).unwrap();
            assert!(wait(&mut h).contains(&HostEvent::Replaced {
                cells: 0,
                skipped: 0
            }));
            let mut q = query("foo");
            q.whole_cell = true;
            h.replace_all(q, "n".into()).unwrap();
            assert!(wait(&mut h).contains(&HostEvent::Replaced {
                cells: 1,
                skipped: 0
            }));
        }

        #[test]
        fn search_uses_wildcards_and_column_filter() {
            let (_dir, mut h) = open_csv("w.csv", "a,b\nfoo,xfoo\nfab,food\n");
            let hits = |ev: &[HostEvent]| -> usize {
                ev.iter()
                    .map(|e| match e {
                        HostEvent::SearchHits { hits, .. } => hits.len(),
                        _ => 0,
                    })
                    .sum()
            };
            let mut q = query("f?o*");
            q.whole_cell = true;
            h.search(q.clone());
            assert_eq!(hits(&wait(&mut h)), 2); // foo, food
            q.col = Some(1);
            h.search(q);
            assert_eq!(hits(&wait(&mut h)), 1); // food only
        }

        #[test]
        fn cancel_search_stops_the_find_job() {
            let (_dir, mut h) = open_csv("c.csv", "k\nx\nx\n");
            h.search(query("x"));
            h.cancel_search();
            assert!(h.jobs.is_empty());
            // Nothing is reported after the cancel, however long we wait.
            let until = Instant::now() + Duration::from_millis(300);
            while Instant::now() < until {
                let ev = h.poll();
                assert!(
                    !ev.iter().any(|e| matches!(e, HostEvent::SearchHits { .. })),
                    "{ev:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        #[test]
        fn insert_and_delete_rows_and_cols_with_undo() {
            let (_dir, mut h) = open_csv("i.csv", "a,b\n1,x\n2,y\n");
            let g = h.grid();
            let rows = g.shape().rows;
            let t = find_row(&h, 0, "1").unwrap();
            h.insert_rows(t, 2).unwrap();
            assert_eq!(h.grid().shape().rows, rows + 2);
            assert_eq!(h.grid().edit_text(t, 0), "");
            assert_eq!(h.grid().edit_text(t + 2, 0), "1");
            assert!(h.undo());
            assert_eq!(h.grid().shape().rows, rows);
            assert_eq!(h.grid().edit_text(t, 0), "1");
            h.delete_rows(t, 1).unwrap();
            assert_eq!(h.grid().edit_text(t, 0), "2");
            assert!(h.undo());
            assert_eq!(h.grid().edit_text(t, 0), "1");

            let cols = h.grid().shape().cols;
            h.insert_cols(0, 1).unwrap();
            assert_eq!(h.grid().shape().cols, cols + 1);
            assert_eq!(h.grid().edit_text(t, 1), "1");
            assert!(h.undo());
            h.delete_cols(0, 1).unwrap();
            assert_eq!(h.grid().edit_text(t, 0), "x");
            assert!(h.undo());
            assert_eq!(h.grid().edit_text(t, 0), "1");
        }

        #[test]
        fn structure_edits_are_refused_while_sorted() {
            let (_dir, mut h) = open_csv("s.csv", "n\n3\n1\n2\n");
            h.sort(vec![SortKey {
                col: 0,
                descending: false,
                kind: SortKind::Auto,
            }]);
            wait(&mut h);
            let err = h.insert_rows(1, 1).unwrap_err();
            assert!(err.starts_with("unsupported:"), "{err}");
            assert!(h.delete_rows(1, 1).is_err());
            h.clear_view();
            h.insert_rows(1, 1).unwrap();
        }

        #[test]
        fn copy_paste_keeps_formulas() {
            let (_dir, mut h) = open_csv("p.csv", "a,b\n1,\n2,\n3,\n");
            let top = find_row(&h, 0, "1").unwrap();
            h.set_cell(top, 1, &format!("=A{}*2", top + 1)).unwrap();
            assert_eq!(h.grid().edit_text(top, 1), format!("=A{}*2", top + 1));
            h.copy(&sel(top, 1, top, 1));
            let ev = wait(&mut h);
            let (text, html, cut) = copied(&mut h, ev);
            assert_eq!(&*text, "2\r\n");
            assert!(!cut);
            assert!(html.is_some_and(|h| h.contains("<table")));
            // Pasting our own text uses the snapshot: the formula shifts one row down.
            h.paste((top + 1, 1), &text, None).unwrap();
            assert_eq!(h.grid().edit_text(top + 1, 1), format!("=A{}*2", top + 2));
            assert!(h.undo());
            assert_eq!(h.grid().edit_text(top + 1, 1), "");
            // A foreign text with the same shape is just a value.
            h.paste((top + 1, 1), "7\r\n", None).unwrap();
            assert_eq!(h.grid().edit_text(top + 1, 1), "7");
        }

        #[test]
        fn cut_paste_moves_once_then_pastes_values() {
            let (_dir, mut h) = open_csv("m.csv", "a,b\n1,x\n2,y\n,\n");
            assert!(h.native_cut());
            let top = find_row(&h, 0, "1").unwrap();
            // Typed numbers (CSV fields are untyped text until entered).
            h.set_cell(top, 0, "1").unwrap();
            h.set_cell(top + 1, 0, "2").unwrap();
            h.cut(&sel(top, 0, top + 1, 0));
            let ev = wait(&mut h);
            let (text, _html, cut) = copied(&mut h, ev);
            assert!(cut);
            // Nothing changes until the paste.
            assert_eq!(h.grid().edit_text(top, 0), "1");
            h.paste((top + 2, 1), &text, None).unwrap();
            let g = h.grid();
            assert_eq!(g.edit_text(top, 0), "");
            assert_eq!(g.edit_text(top + 1, 0), "");
            assert_eq!(g.edit_text(top + 2, 1), "1");
            assert_eq!(g.edit_text(top + 3, 1), "2");
            // One undo step puts everything back.
            assert!(h.undo());
            assert_eq!(h.grid().edit_text(top, 0), "1");
            assert_eq!(h.grid().edit_text(top + 2, 1), "");
            assert!(h.redo());
            // Known difference (unverified): Excel empties the clipboard once a cut was pasted;
            // we paste the values again, as plain text, and the source stays empty.
            h.paste((top + 2, 0), &text, None).unwrap();
            assert_eq!(h.grid().edit_text(top, 0), "");
            assert_eq!(h.grid().edit_text(top + 2, 0), "1");
        }

        #[test]
        fn paste_external_prefers_an_html_table() {
            let (_dir, mut h) = open_csv("e.csv", "a,b\n,\n,\n");
            let html = "<html><body><table><tr><td>h1</td><td>h2</td></tr>\
                        <tr><td>3</td><td>4</td></tr></table></body></html>";
            h.paste((0, 0), "ignored", Some(html)).unwrap();
            let g = h.grid();
            assert_eq!(g.edit_text(0, 0), "h1");
            assert_eq!(g.edit_text(0, 1), "h2");
            assert_eq!(g.edit_text(1, 0), "3");
            // Without HTML the text flavour is used.
            h.paste((2, 0), "p\tq\r\n", None).unwrap();
            assert_eq!(h.grid().edit_text(2, 1), "q");
        }

        #[test]
        fn xlsx_save_reports_dropped_features_after_saving() {
            let src =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/dropped.xlsx");
            let dir = tempfile::tempdir().unwrap();
            let mut h = DocHost::open(&src, Arc::new(NoopNotifier)).unwrap();
            wait(&mut h);
            let out = dir.path().join("out.xlsx");
            h.save(&out, SaveKind::Xlsx);
            let ev = wait(&mut h);
            let saved = ev.iter().position(|e| *e == HostEvent::Saved(out.clone()));
            let dropped = ev.iter().position(|e| matches!(e, HostEvent::Dropped(_)));
            assert!(saved.is_some() && dropped > saved, "{ev:?}");
            let Some(HostEvent::Dropped(d)) = ev.get(dropped.unwrap()) else {
                unreachable!()
            };
            assert!(d.iter().any(|f| f == "1 chart"), "{d:?}");
            // A CSV save never reports dropped features.
            let csv = dir.path().join("o.csv");
            h.save(&csv, SaveKind::Csv);
            let ev = wait(&mut h);
            assert!(
                !ev.iter().any(|e| matches!(e, HostEvent::Dropped(_))),
                "{ev:?}"
            );
        }

        #[test]
        fn find_looks_in_formulas_like_replace() {
            let (_dir, mut h) = open_csv("f.csv", "a,b\n1,\n2,\n");
            let top = find_row(&h, 0, "1").unwrap();
            h.set_cell(top, 1, &format!("=A{}*2", top + 1)).unwrap();
            let mut q = query("A");
            q.whole_cell = false;
            q.col = Some(1);
            h.search(q.clone());
            let ev = wait(&mut h);
            let n: usize = ev
                .iter()
                .map(|e| match e {
                    HostEvent::SearchHits { hits, .. } => hits.len(),
                    _ => 0,
                })
                .sum();
            assert_eq!(n, 1, "{ev:?}");
            assert!(h.replace_in_cell(top, 1, &q, "B").unwrap());
            assert_eq!(h.grid().edit_text(top, 1), format!("=B{}*2", top + 1));
        }

        #[test]
        fn column_restriction_is_refused_while_rows_are_inexact() {
            let mut q = query("x");
            assert!(!needs_exact_rows(&q, false));
            q.col = Some(0);
            assert!(needs_exact_rows(&q, false));
            assert!(!needs_exact_rows(&q, true));
        }

        #[test]
        fn empty_copy_leaves_the_clipboard_alone() {
            let (_dir, mut h) = open_csv("z.csv", "a\n1\n");
            h.copy(&sel(0, 0, 0, 0));
            let ev = wait(&mut h);
            let _ = copied(&mut h, ev);
            assert!(h.last_clip.is_some());
            h.copy(&sel(500, 5, 500, 5));
            let ev = wait(&mut h);
            assert!(ev.is_empty(), "{ev:?}");
            assert!(h.last_clip.is_some());
        }

        #[test]
        fn stale_cut_pastes_the_text_instead_of_failing() {
            let (_dir, mut h) = open_csv("s.csv", "a,b\n1,x\n,\n");
            let top = find_row(&h, 0, "1").unwrap();
            h.set_cell(top, 0, "1").unwrap();
            h.cut(&sel(top, 0, top, 0));
            let ev = wait(&mut h);
            let (text, _, _) = copied(&mut h, ev);
            h.set_cell(top + 1, 1, "edit").unwrap(); // cancels the cut
            h.paste((top + 1, 0), &text, None).unwrap();
            assert_eq!(h.grid().edit_text(top + 1, 0), "1");
            assert_eq!(h.grid().edit_text(top, 0), "1", "source is not cleared");
            assert!(h.last_clip.is_none());
        }

        #[test]
        fn large_copy_is_plain_tsv_and_cut_is_refused() {
            let mut body = String::from("a\n");
            for i in 0..=SNAPSHOT_LIMIT {
                body.push_str(&format!("{i}\n"));
            }
            let (_dir, mut h) = open_csv("big.csv", &body);
            let big = sel(0, 0, SNAPSHOT_LIMIT, 0);
            h.cut(&big);
            let ev = wait(&mut h);
            assert!(
                ev.iter()
                    .any(|e| matches!(e, HostEvent::Error(m) if m.contains("Cut is limited"))),
                "{ev:?}"
            );
            h.copy(&sel(0, 0, 0, 0));
            wait(&mut h);
            assert!(h.last_clip.is_some());
            h.copy(&big);
            assert_eq!(
                h.job_status().map(|j| j.label),
                Some("Copying"),
                "the copy runs on a worker"
            );
            let ev = wait(&mut h);
            match ev.as_slice() {
                [HostEvent::Copied {
                    cells, html, cut, ..
                }] => {
                    assert_eq!(*cells, SNAPSHOT_LIMIT + 1);
                    assert!(html.is_none() && !cut);
                }
                e => panic!("{e:?}"),
            }
            assert!(
                h.last_clip.is_none(),
                "no snapshot is kept for a large copy"
            );
            // Cancelling a running copy reports nothing.
            h.copy(&big);
            h.cancel_jobs();
            assert!(h.copy_job.is_none());
            assert!(wait(&mut h).is_empty());
        }

        #[test]
        fn small_copy_skips_html_when_the_clipboard_has_none() {
            let (_dir, mut h) = open_csv("h.csv", "a\n1\n");
            h.set_html_clipboard(false);
            h.copy(&sel(0, 0, 0, 0));
            let ev = wait(&mut h);
            let (_, html, _) = copied(&mut h, ev);
            assert!(html.is_none());
        }

        #[test]
        fn sort_and_filter_change_the_view() {
            let (_dir, mut h) = open_csv("v.csv", "n\n3\n1\n2\n");
            let rows = h.grid().shape().rows;
            h.sort(vec![SortKey {
                col: 0,
                descending: false,
                kind: SortKind::Auto,
            }]);
            assert!(wait(&mut h).contains(&HostEvent::ViewChanged));
            assert!(h.view_active());
            h.filter(Pred::Cmp(0, CmpOp::Gt, Value::Number(1.5)));
            assert!(wait(&mut h).contains(&HostEvent::ViewChanged));
            assert!(h.grid().shape().rows < rows);
            h.clear_view();
            assert!(!h.view_active());
            assert_eq!(h.grid().shape().rows, rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use vg_core::{CmpOp, NoopNotifier, SortKind, Value};
    use vg_grid::{Cursor, NavKey};

    fn host() -> DemoHost {
        DemoHost::new(100, 5, Arc::new(NoopNotifier))
    }

    fn wait(h: &mut DemoHost) -> Vec<HostEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while Instant::now() < deadline {
            all.extend(h.poll());
            if h.idle() {
                return all;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("jobs did not finish");
    }

    #[test]
    fn edit_undo_redo() {
        let mut h = host();
        assert!(!h.is_dirty());
        h.set_cell(1, 1, "42").unwrap();
        assert!(h.is_dirty());
        assert_eq!(h.model().value(1, 1), Value::Number(42.0));
        h.paste_tsv((0, 0), "a\tb\r\nc\td\r\n").unwrap();
        assert_eq!(h.model().value(1, 1), Value::Text("d".into()));
        assert!(h.undo());
        assert_eq!(h.model().value(1, 1), Value::Number(42.0));
        assert!(h.undo());
        assert_eq!(h.model().value(1, 1), Value::Number(1.5));
        assert!(!h.undo());
        assert!(h.redo());
        assert_eq!(h.model().value(1, 1), Value::Number(42.0));
        // Several ranges clear as one undo step.
        h.clear_ranges(&[
            CellRange {
                r0: 0,
                c0: 0,
                r1: 1,
                c1: 1,
            },
            CellRange {
                r0: 5,
                c0: 2,
                r1: 6,
                c1: 2,
            },
        ])
        .unwrap();
        assert_eq!(h.model().value(1, 1), Value::Empty);
        assert_eq!(h.model().value(5, 2), Value::Empty);
        assert!(!h.redo());
        assert!(h.undo());
        assert_eq!(h.model().value(1, 1), Value::Number(42.0));
        assert_eq!(h.model().value(5, 2), Value::Number(6.75));
        assert!(h.redo());
        assert!(h.set_cell(1000, 0, "x").is_err());
    }

    #[test]
    fn jobs_report_events() {
        let mut h = host();
        h.sort(vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Auto,
        }]);
        assert!(wait(&mut h).contains(&HostEvent::ViewChanged));
        assert!(h.view_active());
        h.filter(Pred::Cmp(0, CmpOp::Gt, Value::Number(90.0)));
        wait(&mut h);
        assert_eq!(h.grid().shape().rows, 24);
        h.clear_view();
        assert_eq!(h.grid().shape().rows, 100);
        h.search(SearchQuery {
            needle: "row 7 col".into(),
            case_sensitive: false,
            whole_cell: false,
            col: None,
        });
        h.column_stats(0);
        h.selection_summary(&[
            CellRange {
                r0: 1,
                c0: 0,
                r1: 1,
                c1: 0,
            },
            CellRange {
                r0: 2,
                c0: 0,
                r1: 2,
                c1: 0,
            },
        ]);
        h.copy(&Selection::cell(1, 3));
        let ev = wait(&mut h);
        assert!(ev.iter().any(
            |e| matches!(e, HostEvent::SearchHits { hits, done: true, .. } if hits.len() == 1)
        ));
        assert!(ev
            .iter()
            .any(|e| matches!(e, HostEvent::Stats { col: 0, .. })));
        assert!(ev
            .iter()
            .any(|e| matches!(e, HostEvent::Summary(s) if s.sum == 3.75)));
        assert!(ev.contains(&HostEvent::Copied {
            text: "row 1 col 3\r\n".into(),
            cells: 1,
            html: None,
            cut: false,
        }));
        let edge = h.edge_fn().expect("demo has a fast edge search");
        assert_eq!(
            edge(Cursor::new(1, 0), NavKey::CtrlDown, &vg_core::Cancel::new()),
            Some(Cursor::new(10, 0))
        );
    }

    /// `busy` covers selection summaries, which `job_status` leaves out of the status bar: a
    /// test (or tool) waiting on `job_status` alone missed them.
    #[test]
    fn busy_includes_the_hidden_summary_job() {
        let mut h = host();
        assert!(!h.busy());
        h.selection_summary(&[CellRange {
            r0: 1,
            c0: 0,
            r1: 2,
            c1: 1,
        }]);
        assert!(h.job_status().is_none(), "not shown in the status bar");
        assert!(h.busy(), "but running");
        let ev = wait(&mut h);
        assert!(ev.iter().any(|e| matches!(e, HostEvent::Summary(_))));
        assert!(!h.busy());
    }

    #[test]
    fn save_csv_and_reject_xlsx() {
        let dir = std::env::temp_dir().join(format!("vastgrid-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.csv");
        let mut h = host();
        h.set_cell(0, 0, "x").unwrap();
        h.save(&path, SaveKind::Csv);
        let ev = wait(&mut h);
        assert!(ev.contains(&HostEvent::Saved(path.clone())));
        assert!(!h.is_dirty());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("Col1,Col2,Col3,Col4,Col5\r\nx,"));
        h.save(&dir.join("out.xlsx"), SaveKind::Xlsx);
        let ev = wait(&mut h);
        assert!(ev.iter().any(|e| matches!(e, HostEvent::Error(_))));
        // Nothing changed since the CSV save.
        assert!(!h.is_dirty());
        // An edit made while a save runs keeps the document dirty.
        h.set_cell(0, 0, "y").unwrap();
        h.save(&path, SaveKind::Csv);
        h.set_cell(0, 1, "z").unwrap();
        let ev = wait(&mut h);
        assert!(ev.contains(&HostEvent::Saved(path.clone())));
        assert!(h.is_dirty());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(h.job_status().is_none());
    }

    #[test]
    fn cancelled_save_stays_dirty() {
        let dir = std::env::temp_dir().join(format!("vastgrid-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut h = DemoHost::new(20_000_000, 26, Arc::new(NoopNotifier));
        h.set_cell(0, 0, "x").unwrap();
        h.save(&dir.join("big.csv"), SaveKind::Csv);
        h.cancel_jobs();
        let ev = wait(&mut h);
        assert!(
            !ev.iter().any(|e| matches!(e, HostEvent::Saved(_))),
            "{ev:?}"
        );
        assert!(h.is_dirty());
        assert!(!dir.join("big.csv").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn q(needle: &str, case_sensitive: bool, whole_cell: bool) -> SearchQuery {
        SearchQuery {
            needle: needle.into(),
            case_sensitive,
            whole_cell,
            col: None,
        }
    }

    fn range(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
        CellRange { r0, c0, r1, c1 }
    }

    fn text(h: &DemoHost, r: u64, c: Col) -> String {
        h.grid().edit_text(r, c)
    }

    #[test]
    fn demo_supports_everything_and_edge_fn_matches() {
        let mut h = host();
        for op in [
            EditOp::Replace,
            EditOp::FillDown,
            EditOp::FillRight,
            EditOp::InsertDelete,
        ] {
            assert!(h.supports(op));
        }
        h.insert_rows(20, 5).unwrap();
        let f = h.edge_fn().unwrap();
        let cancel = vg_core::Cancel::new();
        for row in [0, 1, 19, 20, 24, 50, 104] {
            for col in 0..5 {
                for key in [
                    NavKey::CtrlUp,
                    NavKey::CtrlDown,
                    NavKey::CtrlLeft,
                    NavKey::CtrlRight,
                ] {
                    let from = Cursor::new(row, col);
                    let model: &dyn GridModel = &**h.model();
                    assert_eq!(
                        f(from, key, &cancel),
                        vg_grid::scan_edge(model, from, key, &cancel)
                    );
                }
            }
        }
    }

    #[test]
    fn fill_down_and_right_undo_redo() {
        let mut h = host();
        h.set_cell(2, 0, "top").unwrap();
        h.fill_down(range(2, 0, 5, 1)).unwrap();
        for r in 2..=5 {
            assert_eq!(text(&h, r, 0), "top");
            assert_eq!(text(&h, r, 1), "2.75"); // row 2 col 1 = (2*5+1)/4
        }
        assert_eq!(text(&h, 6, 0), "7.5");
        assert!(h.undo());
        assert_eq!(text(&h, 3, 0), "3.75");
        assert_eq!(text(&h, 3, 1), "4");
        assert_eq!(text(&h, 2, 0), "top");
        assert!(h.redo());
        assert_eq!(text(&h, 5, 1), "2.75");

        h.fill_right(range(7, 1, 8, 3)).unwrap();
        assert_eq!(text(&h, 7, 2), "9");
        assert_eq!(text(&h, 7, 3), "9");
        assert_eq!(text(&h, 8, 3), "10.25");
        assert_eq!(text(&h, 7, 4), ""); // untouched (synthetic blank)
        assert!(h.undo());
        assert_eq!(text(&h, 7, 3), "row 7 col 3");
        // Blank tops fill blanks; a one-row fill down is a no-op; ranges are clipped.
        h.fill_down(range(0, 0, 1, 0)).unwrap();
        assert_eq!(text(&h, 1, 0), "");
        let steps = h.undo.len();
        h.fill_down(range(3, 0, 3, 4)).unwrap();
        assert_eq!(h.undo.len(), steps);
        h.fill_down(range(98, 0, 500, 0)).unwrap();
        assert_eq!(text(&h, 99, 0), text(&h, 98, 0));
        assert!(h.fill_down(range(100, 0, 101, 0)).is_err());
        let mut big = DemoHost::new(3_000_000, 2, Arc::new(NoopNotifier));
        assert!(big.fill_down(range(0, 0, 2_000_000, 0)).is_err());
        assert!(big.fill_right(range(0, 0, 999_999, 1)).is_ok());
        assert!(big.fill_right(range(0, 0, 1_000_000, 1)).is_err());
    }

    #[test]
    fn replace_in_cell_and_undo() {
        let mut h = host();
        assert_eq!(
            h.replace_in_cell(1, 3, &q("nope", false, false), "x"),
            Ok(false)
        );
        assert_eq!(
            h.replace_in_cell(1, 3, &q("COL", false, false), "c"),
            Ok(true)
        );
        assert_eq!(text(&h, 1, 3), "row 1 c 3");
        assert_eq!(
            h.replace_in_cell(1, 3, &q("ROW", true, false), "x"),
            Ok(false)
        );
        assert_eq!(
            h.replace_in_cell(2, 3, &q("ROW 2 COL 3", false, true), "w"),
            Ok(true)
        );
        assert_eq!(text(&h, 2, 3), "w");
        assert_eq!(
            h.replace_in_cell(4, 3, &q("row 4", false, true), "w"),
            Ok(false)
        );
        let only0 = SearchQuery {
            col: Some(0),
            ..q("row", false, false)
        };
        assert_eq!(h.replace_in_cell(5, 3, &only0, "x"), Ok(false));
        assert!(h.undo());
        assert!(h.undo());
        assert_eq!(text(&h, 1, 3), "row 1 col 3");
        assert!(h
            .replace_in_cell(500, 0, &q("1", false, false), "x")
            .is_err());
    }

    #[test]
    fn replace_all_runs_in_the_background_as_one_step() {
        let mut h = host();
        h.set_cell(0, 0, "Row zero").unwrap();
        h.replace_all(q("ROW 1", false, false), "R1".into())
            .unwrap();
        let ev = wait(&mut h);
        // "row 1 col 3", "row 10..19 col 3" (minus the blank row 19: (19+3)%11 == 0).
        assert!(
            ev.contains(&HostEvent::Replaced {
                cells: 10,
                skipped: 0
            }),
            "{ev:?}"
        );
        assert_eq!(text(&h, 1, 3), "R1 col 3");
        assert_eq!(text(&h, 12, 3), "R12 col 3");
        assert_eq!(text(&h, 0, 0), "Row zero");
        assert!(h.undo());
        assert_eq!(text(&h, 12, 3), "row 12 col 3");
        assert!(h.redo());
        assert_eq!(text(&h, 12, 3), "R12 col 3");
        // Whole-cell, case-insensitive.
        h.replace_all(q("ROW ZERO", false, true), "0".into())
            .unwrap();
        assert!(wait(&mut h).contains(&HostEvent::Replaced {
            cells: 1,
            skipped: 0
        }));
        assert_eq!(text(&h, 0, 0), "0");
        // Case-sensitive miss.
        h.replace_all(q("ROW", true, false), "x".into()).unwrap();
        assert!(wait(&mut h).contains(&HostEvent::Replaced {
            cells: 0,
            skipped: 0
        }));
        assert!(h.replace_all(q("", false, false), "x".into()).is_err());
    }

    #[test]
    fn insert_delete_rows_undo_redo() {
        let mut h = host();
        h.set_cell(10, 1, "ten").unwrap();
        h.insert_rows(0, 3).unwrap();
        assert_eq!(h.grid().shape().rows, 103);
        assert_eq!(text(&h, 13, 1), "ten");
        assert_eq!(text(&h, 1, 1), "");
        // Edit an inserted row, then undo everything step by step.
        h.set_cell(1, 1, "new").unwrap();
        h.insert_rows(103, 2).unwrap(); // append
        assert_eq!(h.grid().shape().rows, 105);
        h.delete_rows(13, 1).unwrap();
        assert_eq!(text(&h, 13, 1), "14"); // source row 11
        h.delete_rows(100, 1000).unwrap(); // more than remain
        assert_eq!(h.grid().shape().rows, 100);
        assert!(h.delete_rows(100, 1).is_err());
        assert!(h.insert_rows(101, 1).is_err());

        assert!(h.undo());
        assert_eq!(h.grid().shape().rows, 104);
        assert!(h.undo());
        assert_eq!(text(&h, 13, 1), "ten");
        assert!(h.undo());
        assert_eq!(h.grid().shape().rows, 103);
        assert!(h.undo());
        assert_eq!(text(&h, 1, 1), "");
        assert!(h.undo());
        assert_eq!(h.grid().shape().rows, 100);
        assert_eq!(text(&h, 10, 1), "ten");
        // Redo replays the same rows: the edit in the inserted row comes back too.
        assert!(h.redo());
        assert!(h.redo());
        assert_eq!(text(&h, 1, 1), "new");
        assert!(h.redo());
        assert!(h.redo());
        assert_eq!(text(&h, 13, 1), "14");
        assert!(h.is_dirty());
        // Count 0 is a no-op, not an undo step.
        let steps = h.undo.len();
        h.insert_rows(0, 0).unwrap();
        assert_eq!(h.undo.len(), steps);
    }

    #[test]
    fn insert_delete_cols_undo_redo() {
        let mut h = host();
        h.set_cell(1, 2, "c").unwrap();
        h.insert_cols(0, 2).unwrap();
        let g = h.grid();
        assert_eq!(g.shape().cols, 7);
        assert_eq!(g.col_header(0), "");
        assert_eq!(g.col_header(2), "Col1");
        assert_eq!(text(&h, 1, 4), "c");
        h.set_cell(1, 0, "in new col").unwrap();
        h.delete_cols(4, 1).unwrap();
        assert_eq!(g.col_header(4), "Col4");
        h.delete_cols(5, 9).unwrap();
        assert_eq!(g.shape().cols, 5);
        assert!(h.undo());
        assert!(h.undo());
        assert_eq!(text(&h, 1, 4), "c");
        assert!(h.undo());
        assert!(h.undo());
        assert_eq!(g.shape().cols, 5);
        assert_eq!(g.col_header(0), "Col1");
        assert!(h.redo());
        assert!(h.redo());
        assert_eq!(text(&h, 1, 0), "in new col");
    }

    #[test]
    fn superseded_and_cancelled_results_are_dropped() {
        let mut h = host();
        h.search(q("row 7 col", false, false));
        // Let it finish without polling: its result is waiting when the next search starts.
        std::thread::sleep(Duration::from_millis(300));
        h.search(q("row 8 col", false, false));
        let ev = wait(&mut h);
        let hits: Vec<&Vec<CellRef>> = ev
            .iter()
            .filter_map(|e| match e {
                HostEvent::SearchHits { hits, .. } => Some(hits),
                _ => None,
            })
            .collect();
        assert_eq!(hits.len(), 1, "{ev:?}");
        assert!(hits[0].iter().all(|c| c.row == 8), "{ev:?}");
        // A finished job is dropped when the user cancels before it is polled.
        h.column_stats(0);
        h.search(q("row", false, false));
        std::thread::sleep(Duration::from_millis(300));
        h.cancel_jobs();
        let ev = wait(&mut h);
        assert!(ev.is_empty(), "{ev:?}");
        // Same for an explicit search cancel.
        h.search(q("row", false, false));
        std::thread::sleep(Duration::from_millis(300));
        h.cancel_search();
        assert!(wait(&mut h).is_empty());
    }

    #[test]
    fn cancelled_sort_never_installs_and_does_not_block_row_edits() {
        let mut h = DemoHost::new(300_000, 2, Arc::new(NoopNotifier));
        h.sort(vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Auto,
        }]);
        h.clear_view();
        // The cancelled job cannot install its view any more: rows can change at once.
        h.insert_rows(0, 1).unwrap();
        wait(&mut h);
        assert!(!h.view_active());
        assert_eq!(h.grid().shape().rows, 300_001);
    }

    #[test]
    fn undo_history_is_capped_by_cells() {
        let mut h = host();
        h.undo_cell_limit = 10;
        for v in ["1", "2", "3"] {
            h.paste_tsv((0, 0), &format!("{v}\t{v}\r\n{v}\t{v}\r\n"))
                .unwrap();
        }
        // 12 cells in three steps: the oldest step went.
        assert_eq!(h.undo.len(), 2);
        assert_eq!(h.undo_cells, 8);
        assert!(h.undo());
        assert!(h.undo());
        assert!(!h.undo());
        assert_eq!(text(&h, 0, 0), "1");
        // Redo then a new edit: the redo steps are released from the budget.
        assert!(h.redo());
        h.set_cell(5, 0, "x").unwrap();
        assert_eq!(h.undo_cells, 5);
        // A single step above the budget is still kept (the newest step always is).
        h.paste_tsv((10, 0), "a\tb\tc\r\nd\te\tf\r\ng\th\ti\r\nj\tk\tl\r\n")
            .unwrap();
        assert_eq!(h.undo.len(), 1);
        assert_eq!(h.undo_cells, 12);
        assert!(h.undo());
        assert!(!h.undo());
        assert_eq!(h.undo_cells, 12, "now held by the redo stack");
    }

    #[test]
    fn structural_edits_and_views() {
        let mut h = host();
        h.filter(Pred::Cmp(0, CmpOp::Gt, Value::Number(50.0)));
        wait(&mut h);
        assert!(h.insert_rows(0, 1).is_err());
        assert!(h.delete_rows(0, 1).is_err());
        // Columns are fine under a view.
        h.insert_cols(0, 1).unwrap();
        assert!(h.view_active());
        assert!(h.undo());
        assert!(h.view_active());
        h.clear_view();
        h.insert_rows(0, 1).unwrap();
        h.sort(vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Auto,
        }]);
        wait(&mut h);
        assert!(h.view_active());
        // Undoing a row insert under a view removes the view and reports it.
        assert!(h.undo());
        assert!(!h.view_active());
        assert_eq!(h.grid().shape().rows, 100);
        assert!(h.poll().contains(&HostEvent::ViewChanged));
    }
}
