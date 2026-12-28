//! Integration layer (owned by WP5): the only crate vg-app talks to.
//! Owns the source, the sparse edit overlay (keyed by LOGICAL row/column, so edits survive
//! sort/filter; row/column axis maps translate logical to source positions after structural
//! edits), the view stack (RowMap), the formula Engine + CellProvider adapter, undo/redo as a
//! command log, background jobs, open dispatch and the save pipeline (SheetFeed over
//! source+overlay+view, temp file + atomic rename; on Windows drop the mmap before replacing).
//!
//! Editing features: cell entry, clear, number formats, fill (copy and Excel fill-handle series,
//! `fill.rs`), clipboard copy/cut/paste with TSV/HTML interchange (`clipboard.rs`), find and
//! replace (`find.rs`), insert/delete of rows and columns with Excel reference updates
//! (`structure.rs`, `refs.rs`). Every edit is one undo step.
//!
//! Limitations (documented): structural edits are refused while a sheet is sorted/filtered or
//! still loading; edits to a sort-key column do not re-sort; sort/filter see typed edits and
//! computed values of formula cells but not the virtual cells of a filled formula column;
//! formulas stored in an XLSX source display their cached values and are only re-registered
//! with the engine when a structural edit rewrites them.
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;
use vg_core::{
    CellRange, CellRef, Col, ColumnStats, CoreError, DefinedName, GridModel, JobHandle, ListObject,
    MemTable, Notifier, Pred, RangeSummary, Row, RowMap, SearchQuery, SheetId, SheetMeta, SortKey,
    TableSource, Value, WorkbookProps, WorkbookSource,
};
use vg_numfmt::Entry;

mod arrays;
mod autoexpand;
mod backend;
mod calc;
mod charts;
pub use charts::{ChartReader, DocChart};
mod pivots;
pub use pivots::{DocPivot, PivotTarget};
mod links;
mod numbers;
pub use links::{
    is_network_path, is_network_target, resolve_link_path, LinkCounter, LinkInfo, LinkRefresh,
    LinkStatus, LinkUpdatePlan, LinkUpdateReport, LINK_MEMORY_BUDGET, MAX_LINK_CELLS,
};
mod clipboard;
mod feed;
mod fill;
mod find;
mod format;
mod grid;
mod keep_remap;
mod overlay;
mod refs;
mod shared;
mod sheets;
pub use sheets::MAX_SHEET_NAME;
mod source;
mod split;
mod structure;
#[doc(hidden)]
pub mod testkit;
mod undo;

use backend::{Backend, Opened, RealBackend, SourceKind};
use calc::{Calc, RecalcWorker};
use overlay::{CellEdit, Key};
use shared::{Block, DocShared, Sheet};
use undo::{Change, Command};

pub use clipboard::*;
pub use fill::*;
pub use find::*;
pub use format::{
    border_style_name, merge_containing, BorderOp, MergeKind, StyleChange, StylePatch,
    MAX_SHEET_COL, MAX_SHEET_ROW, MAX_STYLE_CELLS,
};
pub use structure::*;

/// Largest number of cells one paste/clear/fill/format operation may touch cell by cell.
pub const MAX_CELL_OP: u64 = 4_000_000;
/// Fill-down of a formula over more rows than this becomes a virtual calculated column.
pub const BLOCK_MIN_ROWS: u64 = 10_000;

/// The largest `DocEvent::IndexProgress` fraction of a sheet that is still loading (1.0 is
/// reported only once it is done).
const LOADING_MAX_FRACTION: f32 = 0.999;

#[derive(Debug)]
pub enum DocError {
    Core(vg_core::CoreError),
    Parse(String),
    Unsupported(String),
    /// An edit that would change part of a multi-cell array formula (Ctrl+Shift+Enter), which
    /// Excel refuses too: change or clear the whole array instead.
    PartOfArray,
}
impl fmt::Display for DocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DocError::Core(e) => write!(f, "{e}"),
            DocError::Parse(s) => write!(f, "{s}"),
            DocError::Unsupported(s) => write!(f, "unsupported: {s}"),
            DocError::PartOfArray => write!(f, "You can't change part of an array."),
        }
    }
}
impl std::error::Error for DocError {}
impl From<vg_core::CoreError> for DocError {
    fn from(e: vg_core::CoreError) -> Self {
        DocError::Core(e)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct JobId(pub u64);

/// Length of `s` in UTF-16 code units (what Excel counts), or None when it fits a cell.
/// A string of at most `MAX_CELL_CHARS` bytes always fits, so ordinary input costs O(1).
pub(crate) fn text_too_long(s: &str) -> Option<usize> {
    if s.len() <= vg_core::MAX_CELL_CHARS {
        return None;
    }
    let n: usize = s.chars().map(char::len_utf16).sum();
    (n > vg_core::MAX_CELL_CHARS).then_some(n)
}

/// The error for text Excel would refuse: more than 32,767 characters in one cell.
pub(crate) fn too_long_error(units: usize) -> DocError {
    DocError::Parse(format!(
        "Text is too long: {units} characters, but a cell holds at most {} (Excel's limit). \
         Nothing was changed.",
        vg_core::MAX_CELL_CHARS
    ))
}

/// Refuses text longer than a cell holds.
pub(crate) fn check_cell_text(s: &str) -> Result<(), DocError> {
    text_too_long(s).map_or(Ok(()), |n| Err(too_long_error(n)))
}

#[derive(Clone, Debug)]
pub enum SaveFormat {
    Csv { delimiter: u8, bom: bool },
    Xlsx,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SaveScope {
    /// All rows, source order, edits applied.
    WholeSheet,
    /// Only rows in the current filter, in current sort order.
    CurrentView,
}

#[derive(Debug, Clone)]
pub enum JobResult {
    /// A sort/filter finished and the view changed, or a search delivered all its hits.
    ViewChanged,
    Stats(Box<ColumnStats>),
    Summary(RangeSummary),
    Saved(PathBuf),
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone)]
pub enum DocEvent {
    /// Loading progress of a sheet: `fraction` is 1.0 exactly when the sheet finished loading
    /// (and below 1.0 until then, even once every byte was read).
    IndexProgress {
        sheet: SheetId,
        fraction: f32,
    },
    RowsGrown(SheetId),
    JobProgress {
        id: JobId,
        fraction: f32,
    },
    JobDone {
        id: JobId,
        result: JobResult,
    },
    /// New search hits in VIEW coordinates (appended; discovery order).
    SearchHits {
        id: JobId,
        hits: Vec<CellRef>,
    },
    Invalidated(SheetId),
}

/// Desired view of a sheet: filter first, then sort over the filter result.
#[derive(Default, Clone)]
struct ViewSpec {
    filter: Option<Pred>,
    sort: Vec<SortKey>,
    /// Result of `filter` (over the identity view) once computed.
    filter_map: Option<RowMap>,
    /// The pipeline last ran while the source was still loading (re-run once it is done).
    partial: bool,
}

impl ViewSpec {
    fn is_empty(&self) -> bool {
        self.filter.is_none() && self.sort.is_empty()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Kind {
    View(SheetId),
    Search,
    Stats,
    Summary,
    Save,
    /// Find (all / next / previous) over a sheet or the workbook.
    Find,
    /// Replace-all scan (edits are applied on the UI thread when it finishes).
    Replace,
}

/// What an extension job reports from [`ExtJob::poll`] when it has finished.
pub(crate) enum ExtOutcome {
    /// Finished with this result.
    Done(JobResult),
    /// Finished; the closure runs on the UI thread inside `poll` (to apply edits as one undo
    /// step) and returns the job's result.
    Apply(ApplyFn),
}

/// Deferred UI-thread step of an extension job (see [`ExtOutcome::Apply`]).
pub(crate) type ApplyFn = Box<dyn FnOnce(&mut Document) -> JobResult + Send>;

/// A background job implemented outside this file (find/replace). Polled on the UI thread.
pub(crate) trait ExtJob: Send {
    /// Pushes any events it has (e.g. `DocEvent::SearchHits`); `Some` when finished.
    fn poll(&mut self, id: JobId, out: &mut Vec<DocEvent>) -> Option<ExtOutcome>;
    fn cancel(&self);
    /// Progress in 0..=1, if known.
    fn fraction(&self) -> Option<f32>;
}

struct SaveDone {
    /// Final destination.
    target: PathBuf,
    /// Where the bytes were written when the destination is the open source (renamed in poll).
    staged: Option<PathBuf>,
    reopen: bool,
    /// `Document::edit_gen` when the save took its snapshot.
    gen: u64,
    /// The sheets of the saved file, in its order.
    slots: Vec<SheetId>,
}

/// Which sheets an XLSX save writes, and what they are called.
struct SheetLayout {
    /// In the order of the file.
    order: Vec<SheetId>,
    /// What the opened file calls its sheets.
    file_names: Vec<String>,
    /// What the saved file calls the sheets, by `SheetId`; `None` for a deleted one.
    written: Vec<Option<String>>,
    /// The sheet the file opens on.
    active: SheetId,
}

enum Work {
    Filter {
        sheet: SheetId,
        handle: JobHandle<RowMap>,
    },
    Sort {
        sheet: SheetId,
        handle: JobHandle<RowMap>,
    },
    Search {
        job: vg_query::SearchJob,
        sent: usize,
        /// The view hits are reported in (as it was when the search started).
        view: RowMap,
        /// Builds the view's row -> position index off the UI thread before hits are mapped.
        warm: Option<JobHandle<()>>,
    },
    Stats(JobHandle<ColumnStats>),
    Summary(JobHandle<RangeSummary>),
    Save(JobHandle<SaveDone>),
    /// Find/replace and other jobs implemented in their own modules.
    Ext(Box<dyn ExtJob>),
    /// Already finished (result delivered at the next poll).
    Ready(JobResult),
}

struct Job {
    id: JobId,
    kind: Kind,
    work: Work,
    last_frac: f32,
}

impl Job {
    fn cancel(&self) {
        match &self.work {
            Work::Filter { handle, .. } | Work::Sort { handle, .. } => handle.cancel(),
            Work::Search { job, warm, .. } => {
                job.job.cancel();
                if let Some(w) = warm {
                    w.cancel();
                }
            }
            Work::Stats(h) => h.cancel(),
            Work::Summary(h) => h.cancel(),
            Work::Save(h) => h.cancel(),
            Work::Ext(e) => e.cancel(),
            Work::Ready(_) => {}
        }
    }
    fn fraction(&self) -> Option<f32> {
        let p = match &self.work {
            Work::Filter { handle, .. } | Work::Sort { handle, .. } => handle.ctl().progress(),
            Work::Search { job, .. } => job.job.ctl().progress(),
            Work::Stats(h) => h.ctl().progress(),
            Work::Summary(h) => h.ctl().progress(),
            Work::Save(h) => h.ctl().progress(),
            Work::Ext(e) => return e.fraction(),
            Work::Ready(_) => return None,
        };
        Some(p.fraction())
    }
}

fn job_result<T>(r: vg_core::Result<T>, ok: impl FnOnce(T) -> JobResult) -> JobResult {
    match r {
        Ok(v) => ok(v),
        Err(CoreError::Cancelled) => JobResult::Cancelled,
        Err(e) => JobResult::Failed(e.to_string()),
    }
}

/// Wakes the UI ~10x per second while jobs run so progress events get polled.
struct Ticker {
    active: Arc<AtomicUsize>,
}

impl Ticker {
    fn start(notify: Weak<DocShared>) -> Ticker {
        let active = Arc::new(AtomicUsize::new(0));
        let a = active.clone();
        let _ = std::thread::Builder::new()
            .name("vg-doc-ticker".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_millis(100));
                let Some(doc) = notify.upgrade() else { return };
                if a.load(Ordering::Relaxed) > 0 {
                    doc.notify.wake();
                }
            });
        Ticker { active }
    }
}

pub struct Document {
    shared: Arc<DocShared>,
    recalc: RecalcWorker,
    ticker: Ticker,
    path: Option<PathBuf>,
    kind: SourceKind,
    meta: Vec<SheetMeta>,
    props: WorkbookProps,
    names: Vec<DefinedName>,
    /// Excel tables (ranges follow structural edits; see `structure.rs`).
    tables: Vec<ListObject>,
    dropped: Vec<String>,
    /// What the last XLSX save could not keep, taken from the source it was saved from (the
    /// reopened copy of the saved file no longer knows).
    last_save_lost: Arc<Mutex<Vec<String>>>,
    keep: Option<Arc<dyn WorkbookSource>>,
    /// The opened XLSX reader (same object as `keep`), for the parts a save carries over.
    xlsx: Option<Arc<vg_xlsx::XlsxBook>>,
    undo: Vec<Command>,
    redo: Vec<Command>,
    /// Undo depth at the last save/open; None = the clean state is unreachable.
    clean: Option<usize>,
    /// Bumped by every edit, undo and redo (a save compares it with its snapshot's).
    edit_gen: u64,
    views: Vec<ViewSpec>,
    jobs: Vec<Job>,
    next_job: u64,
    /// Per sheet: (rows, done, last reported index fraction).
    seen_rows: Vec<(u64, bool, f32)>,
    xlsx_split: bool,
    /// Rows one XLSX sheet holds, header row included (Excel's limit; lower only in tests).
    xlsx_row_limit: u64,
    active: SheetId,
    /// State of recent find/replace jobs (see `find.rs`).
    find_jobs: find::FindJobs,
    /// Charts (see `charts.rs`).
    charts: charts::ChartSet,
    /// Bumped whenever `charts` changes.
    charts_gen: u64,
    /// The id the next new chart gets.
    next_chart_id: usize,
    /// How many of the edits counted by `edit_gen` only changed charts.
    chart_edits: u64,
    /// Bumped whenever a sheet's sort or filter takes effect or is cleared.
    views_gen: std::sync::atomic::AtomicU64,
    /// Pivot tables (see `pivots.rs`).
    pivots: pivots::PivotSet,
    /// Bumped whenever `pivots` changes.
    pivots_gen: u64,
    /// The names of the opened file's sheets, which are the first ones (see `sheets.rs`): what
    /// the parts carried over from it call them.
    file_names: Vec<String>,
    /// See [`Document::take_sheet_map`].
    sheet_map: Option<Vec<SheetId>>,
    /// Bumped whenever a sheet is added, renamed, moved, hidden, shown or deleted.
    sheets_gen: u64,
}

fn empty_source() -> Arc<dyn TableSource> {
    Arc::new(MemTable::from_rows(None, Vec::new()))
}

impl Document {
    /// How the guards find the file's arrays: published ones, plus (until the file's formulas
    /// are registered) a cached scan of the source (see `arrays`).
    pub(crate) fn array_scan(&self) -> arrays::Scan<'_> {
        if self.source_formulas_ready() {
            if let Ok(mut c) = self.shared.array_scans.lock() {
                c.clear();
            }
            arrays::Scan(None)
        } else {
            arrays::Scan(Some(&self.shared.array_scans))
        }
    }

    /// By extension + magic. CSV/TSV return immediately (index continues in background).
    pub fn open(path: &Path, notify: Arc<dyn Notifier>) -> Result<Document, DocError> {
        Self::open_with(Arc::new(RealBackend::default()), path, notify)
    }

    pub fn new_empty(notify: Arc<dyn Notifier>) -> Document {
        Self::new_empty_with(Arc::new(RealBackend::default()), notify)
    }

    pub(crate) fn open_with(
        backend: Arc<dyn Backend>,
        path: &Path,
        notify: Arc<dyn Notifier>,
    ) -> Result<Document, DocError> {
        let opened = backend.open(path, notify.clone())?;
        let mut d = Self::build(backend, notify, opened, (0, 0));
        d.path = Some(path.to_path_buf());
        Ok(d)
    }

    pub(crate) fn new_empty_with(backend: Arc<dyn Backend>, notify: Arc<dyn Notifier>) -> Document {
        let opened = Opened {
            sheets: vec![(
                SheetMeta {
                    name: "Sheet1".into(),
                    hidden: false,
                    very_hidden: false,
                },
                empty_source(),
            )],
            styles: Arc::default(),
            props: WorkbookProps::default(),
            names: Vec::new(),
            tables: Vec::new(),
            dropped: Vec::new(),
            kind: SourceKind::New,
            keep: None,
            xlsx: None,
        };
        Self::build(backend, notify, opened, (100, 26))
    }

    fn build(
        backend: Arc<dyn Backend>,
        notify: Arc<dyn Notifier>,
        opened: Opened,
        pad: (u64, Col),
    ) -> Document {
        let mut calc = Calc::new(backend.new_formulas(&opened.props));
        calc.f.set_names(&opened.names);
        calc.f.set_tables(&opened.tables);
        let externals = external_books_of(&opened);
        calc.f.set_externals(&externals);
        let shared = Arc::new_cyclic(|weak: &Weak<DocShared>| {
            let sheets = opened
                .sheets
                .iter()
                .enumerate()
                .map(|(i, (_, src))| {
                    Arc::new(Sheet::new(
                        SheetId(i as u32),
                        src.clone(),
                        weak.clone(),
                        pad,
                    ))
                })
                .collect();
            DocShared {
                array_scans: Mutex::new(Default::default()),
                sheets: RwLock::new(sheets),
                names: RwLock::new(opened.sheets.iter().map(|(m, _)| m.name.clone()).collect()),
                order: RwLock::new(Arc::new(
                    (0..opened.sheets.len() as u32).map(SheetId).collect(),
                )),
                calc: Mutex::new(calc),
                backend,
                styles: RwLock::new(opened.styles.clone()),
                sys: RwLock::new(opened.props.date_system),
                csv: RwLock::new(numbers::CsvRule::of(&opened.kind)),
                events: Mutex::new(Vec::new()),
                notify,
                recalc_wanted: std::sync::atomic::AtomicBool::new(false),
                calc_epoch: std::sync::atomic::AtomicU64::new(0),
                table_text: RwLock::new(Arc::new(shared::TableText::new(&opened.tables))),
                range_names: RwLock::new(Arc::new(source::RangeNames::new(&opened.names))),
                xf_index: Mutex::default(),
                src_xfs: std::sync::atomic::AtomicUsize::new(opened.styles.xfs.len()),
                link_dirty: RwLock::new(vec![false; externals.len()]),
                externals: RwLock::new(Arc::new(externals)),
            }
        });
        let n = opened.sheets.len();
        let chart_set = charts::ChartSet::of_book(opened.xlsx.as_deref(), n);
        let pivot_set = pivots::PivotSet::of_book(opened.xlsx.as_deref(), n);
        let active = opened.active();
        Document {
            file_names: opened.sheets.iter().map(|(m, _)| m.name.clone()).collect(),
            sheet_map: None,
            sheets_gen: 0,
            recalc: RecalcWorker::start(Arc::downgrade(&shared)),
            ticker: Ticker::start(Arc::downgrade(&shared)),
            shared,
            path: None,
            kind: opened.kind,
            meta: opened.sheets.into_iter().map(|(m, _)| m).collect(),
            props: opened.props,
            names: opened.names,
            tables: opened.tables,
            dropped: opened.dropped,
            last_save_lost: Arc::default(),
            keep: opened.keep,
            xlsx: {
                warm_kept(&opened.xlsx);
                opened.xlsx
            },
            undo: Vec::new(),
            redo: Vec::new(),
            clean: Some(0),
            edit_gen: 0,
            views: vec![ViewSpec::default(); n],
            jobs: Vec::new(),
            next_job: 1,
            seen_rows: vec![(u64::MAX, false, -1.0); n],
            xlsx_split: true,
            xlsx_row_limit: vg_core::MAX_ROWS_XLSX,
            active,
            find_jobs: Vec::new(),
            next_chart_id: chart_set.list.len(),
            charts: chart_set,
            charts_gen: 0,
            chart_edits: 0,
            views_gen: Default::default(),
            pivots: pivot_set,
            pivots_gen: 0,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The sheets, indexed by [`SheetId`]. The tabs are in [`Self::tab_order`]; an entry that is
    /// not in it is of a deleted sheet, and hidden.
    pub fn sheets(&self) -> Vec<SheetMeta> {
        self.meta.clone()
    }

    /// The workbook's defined names (formulas use them; they are saved with an XLSX).
    /// References to renamed table columns read with their current names, to deleted ones
    /// `#REF!` (as saved).
    pub fn defined_names(&self) -> std::borrow::Cow<'_, [DefinedName]> {
        let edits = vg_formula::column_edits(&self.tables);
        if edits.is_empty() {
            return std::borrow::Cow::Borrowed(&self.names);
        }
        let mut names = self.names.clone();
        let sheets = self
            .shared
            .names
            .read()
            .map(|n| n.clone())
            .unwrap_or_default();
        structure::rewrite_name_columns(&mut names, &sheets, &edits);
        std::borrow::Cow::Owned(names)
    }

    /// The workbook's Excel tables, in sheet coordinates (formulas reference them by name;
    /// they are saved with an XLSX).
    pub fn tables(&self) -> &[ListObject] {
        &self.tables
    }

    /// Publishes how formula text reads with the current tables (`shared::TableText`).
    pub(crate) fn tables_changed(&self) {
        if let Ok(mut t) = self.shared.table_text.write() {
            *t = Arc::new(shared::TableText::new(&self.tables));
        }
    }

    pub fn grid(&self, sheet: SheetId) -> Arc<dyn GridModel> {
        match self.shared.sheet(sheet) {
            Some(s) => s,
            None => Arc::new(Sheet::new(sheet, empty_source(), Weak::new(), (0, 0))),
        }
    }

    /// Whether the carried-over parts of the opened XLSX were collected in the background, so
    /// that `dropped_on_save` does not wait for them (always true for other sources).
    pub fn dropped_on_save_ready(&self) -> bool {
        self.xlsx.as_ref().is_none_or(|x| x.kept_ready())
    }

    /// What the last XLSX save did not keep, as `dropped_on_save` listed it from the source the
    /// file was saved from. Unlike `dropped_on_save`, it is still known after the document
    /// reopened the saved file (which no longer has the lost features). Empty until a save
    /// finished.
    pub fn dropped_by_last_save(&self) -> Vec<String> {
        self.last_save_lost
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    /// Features the file has that this version will drop when saving as XLSX (show before save).
    /// Cell comments, conditional formatting, data validation, hyperlinks and charts are
    /// carried over and follow inserted and deleted rows and columns, the formulas of formats
    /// and validations also those of the other sheets they name. Comments, formats and
    /// validations an edit removed (their cells, or cells their formulas read, were deleted) are
    /// listed, and so are charts of the file (all the cells under them or all the cells they
    /// plot were deleted). See also [`Self::dropped_by_last_save`].
    ///
    /// For an XLSX source this waits until every sheet has finished loading (sheet-level
    /// features are only known then), so call it when the user saves, not while opening.
    pub fn dropped_on_save(&self) -> Vec<String> {
        self.dropped_on_save_as(SaveScope::WholeSheet)
    }

    /// [`Self::dropped_on_save`] for a save with `scope`. An export of the current view writes
    /// the rows of a sorted or filtered sheet in another order: its comments go with their rows,
    /// the other things tied to its cells are left out and listed.
    pub fn dropped_on_save_as(&self, scope: SaveScope) -> Vec<String> {
        let mut v = self.dropped.clone();
        // Data a source changed while reading it (CSV text cut to a cell's capacity).
        for sh in self.shared.live_sheets() {
            for note in sh.data().src.read_notes() {
                if !v.contains(&note) {
                    v.push(note);
                }
            }
        }
        if let Some(book) = &self.keep {
            v.extend(book.dropped_on_save());
        }
        // Charts and pivot tables of the file that row or column edits removed.
        v.extend(self.lost_charts());
        v.extend(self.lost_pivots());
        for t in &self.tables {
            for l in &t.filter.lost {
                let name = self
                    .meta
                    .get(t.sheet.0 as usize)
                    .map_or("", |m| m.name.as_str());
                v.push(format!("{l} of table '{}' on {name}", t.name));
            }
        }
        v.extend(self.not_in_view_export(scope));
        // The reader assumes comments, conditional formats, validations and hyperlinks are
        // carried over. They are tied to cell addresses, so what `save_job` drops is listed here.
        if let Some(book) = &self.xlsx {
            let kept = keep_remap::kept_of(book, &self.shared.sheet_list());
            let moves = self
                .shared
                .sheet_list()
                .iter()
                .map(|sh| {
                    sh.state
                        .read()
                        .map(|st| keep_remap::SheetMoves::of(&st, scope))
                        .unwrap_or_default()
                })
                .collect();
            let remap = keep_remap::BookRemap::new(moves, &self.file_names, self.written_names());
            v.extend(remap.losses(&kept, &remap.adjust(&kept)));
        }
        // Sheets that stopped loading short of their file lose the missing rows on save,
        // whether or not the source's own warnings say so.
        let names: Vec<String> = self.meta.iter().map(|m| m.name.clone()).collect();
        for sh in self.shared.live_sheets() {
            let info = sh.data().src.info();
            if info.done && !info.rows_exact {
                let name = names.get(sh.id.0 as usize).map_or("", |n| n.as_str());
                let msg = format!(
                    "{name}: {} rows loaded; the file has more; saving will lose rows",
                    info.rows
                );
                if !v.contains(&msg) {
                    v.push(msg);
                }
            }
        }
        v
    }

    /// What an export of the current view leaves out whatever the view is.
    fn not_in_view_export(&self, scope: SaveScope) -> Vec<String> {
        if scope == SaveScope::WholeSheet {
            return Vec::new();
        }
        [
            ("charts", self.charts.list.is_empty()),
            ("pivot tables", self.pivots.list.is_empty()),
            ("Excel tables", self.tables.is_empty()),
        ]
        .into_iter()
        .filter(|(_, none)| !none)
        .map(|(what, _)| format!("{what} (they are not part of an exported view)"))
        .collect()
    }

    /// XLSX saves above 1,048,576 rows: true (the default) = continue in extra sheets
    /// ("Name (2)", "Name (3)", ...), false = fail the save. [`Self::split_on_save`] says
    /// which sheets that splits.
    pub fn set_xlsx_split(&mut self, split: bool) {
        self.xlsx_split = split;
    }

    /// Lowers the rows one XLSX sheet holds (header row included; clamped to 2..=1,048,576)
    /// so that tests exercise the split without million-row fixtures.
    pub fn set_xlsx_row_limit(&mut self, rows: u64) {
        self.xlsx_row_limit = rows.clamp(2, vg_core::MAX_ROWS_XLSX);
    }

    /// What an XLSX save of the whole document will split into several worksheets, for the
    /// confirmation shown before saving: one entry per sheet with more rows than a worksheet
    /// holds ("Sheet1 has 3,200,000 rows; it will be saved as 4 worksheets"), then one per
    /// such sheet that has formulas (their references cannot stay right across parts). A
    /// header row (a CSV opened with headers) is repeated on every part, so each holds one
    /// data row less. Empty when nothing is split, or splitting is off.
    pub fn split_on_save(&self) -> Vec<String> {
        if !self.xlsx_split {
            return Vec::new();
        }
        let plan = self.split_plan(true);
        let mut out = Vec::new();
        for s in &plan.sheets {
            out.push(format!(
                "{} has {} rows; {SPLIT_MARK} {} worksheets",
                s.name,
                group_digits(s.rows),
                s.parts
            ));
        }
        let sheets = self.shared.live_sheets();
        for s in &plan.sheets {
            let Some(sh) = sheets.iter().find(|x| x.id == s.id) else {
                continue;
            };
            let has_blocks = sh.state.read().is_ok_and(|st| !st.blocks.is_empty());
            if has_blocks || sheet_has_formulas(&sh.data()) {
                out.push(format!(
                    "{}: formulas keep their cell references in every worksheet it is split \
                     into, so those that refer to rows in another worksheet will be wrong",
                    s.name
                ));
            }
        }
        // What is tied to addresses of the file and cannot follow the rows to their worksheet.
        if let Some(book) = &self.xlsx {
            let kept = keep_remap::kept_of(book, &self.shared.sheet_list());
            for s in &plan.sheets {
                let i = s.id.0 as usize;
                let mut lost = Vec::new();
                if kept.has_comments(i) {
                    lost.push("comments");
                }
                if kept.has_cond_formats(i) {
                    lost.push("conditional formatting");
                }
                if kept.has_validations(i) {
                    lost.push("data validation");
                }
                if kept.has_hyperlinks(i) {
                    lost.push("hyperlinks");
                }
                if kept.object_count(i) > 0 {
                    lost.push("pictures and shapes");
                }
                if !lost.is_empty() {
                    out.push(format!(
                        "{}: {} are not saved (their cells move to other worksheets)",
                        s.name,
                        lost.join(", ")
                    ));
                }
            }
        }
        for s in &plan.sheets {
            for p in &self.pivots.list {
                if p.pivot.source.range().is_some_and(|r| r.is_on(&s.name)) {
                    out.push(format!(
                        "pivot table '{}' is not saved (it reads {}, which is split into several \
                         worksheets)",
                        p.pivot.name, s.name
                    ));
                }
            }
            if self.pivots.list.iter().any(|p| p.sheet == s.id) {
                out.push(format!(
                    "{}: its pivot tables are not saved (their cells move to other worksheets)",
                    s.name
                ));
            }
            if self.charts.list.iter().any(|c| c.sheet == s.id) {
                out.push(format!(
                    "{}: its charts are not saved (their cells move to other worksheets)",
                    s.name
                ));
            }
        }
        if !plan.dropped_names.is_empty() {
            let names: Vec<&str> = plan
                .dropped_names
                .iter()
                .map(|&i| self.names[i].name.as_str())
                .collect();
            out.push(format!(
                "defined names that refer to rows past the first worksheet of a split sheet \
                 are not saved: {}",
                names.join(", ")
            ));
        }
        for &i in &plan.unfit_tables {
            let t = &self.tables[i];
            let sheet = self
                .meta
                .get(t.sheet.0 as usize)
                .map_or("", |m| m.name.as_str());
            out.push(format!(
                "table '{}' on {sheet} does not fit its first worksheet and is not saved",
                t.name
            ));
        }
        let names: Vec<String> = self.meta.iter().map(|m| m.name.clone()).collect();
        out.extend(split::dependants(
            &plan,
            &sheets,
            &names,
            &self.names,
            &self.tables,
        ));
        out
    }

    /// The sheets an XLSX save of the whole document splits (or, with `whole` false, of the
    /// current views), and the names and tables that cannot be kept.
    fn split_plan(&self, whole: bool) -> split::Plan {
        let sheets: Vec<(SheetId, String, u64, bool)> = self
            .shared
            .live_sheets()
            .iter()
            .map(|s| {
                let data = s.data();
                let rows = if whole {
                    data.rows()
                } else {
                    s.state.read().map_or(0, |st| st.view_len())
                };
                let name = self
                    .meta
                    .get(s.id.0 as usize)
                    .map_or_else(|| format!("Sheet{}", s.id.0 + 1), |m| m.name.clone());
                (s.id, name, rows, data.src.info().has_header)
            })
            .collect();
        let names: Vec<String> = self.meta.iter().map(|m| m.name.clone()).collect();
        let (defined, tables) = if whole {
            (&self.names[..], &self.tables[..])
        } else {
            (&[][..], &[][..])
        };
        split::plan(&sheets, self.xlsx_row_limit, defined, tables, &names)
    }

    /// Sheet written by CSV saves (defaults to the last sheet that was edited, sorted or filtered).
    pub fn set_active_sheet(&mut self, sheet: SheetId) {
        if self.has_sheet(sheet) {
            self.active = sheet;
        }
    }

    fn sheet(&mut self, id: SheetId) -> Result<Arc<Sheet>, DocError> {
        let s = self
            .shared
            .sheet(id)
            .filter(|_| self.has_sheet(id))
            .ok_or_else(|| DocError::Unsupported(format!("no sheet {}", id.0)))?;
        self.active = id;
        Ok(s)
    }

    // ---------------------------------------------------------------- edits

    /// Builds the edit for typed `input` at logical cell `key` (no side effects).
    /// A cleared cell keeps an explicit empty edit when something underneath would show through
    /// (a non-empty source cell, or a filled formula column).
    fn make_edit(
        &self,
        data: &overlay::LogicalTable,
        key: Key,
        input: &str,
        in_block: bool,
    ) -> (Option<CellEdit>, Option<Arc<str>>) {
        let old_fmt = data.overlay.fmt.get(&key).cloned();
        if input.is_empty() {
            let src_empty =
                key.0 >= data.src_rows() || data.src_value(key.0, key.1) == Value::Empty;
            return ((!src_empty || in_block).then(CellEdit::cleared), old_fmt);
        }
        let (value, formula, fmt) = match self
            .shared
            .backend
            .parse_entry(input, self.shared.date_system())
        {
            Entry::Formula(f) => {
                return (
                    Some(CellEdit {
                        input: format!("={f}").into(),
                        value: Value::Empty,
                        formula: true,
                        array: None,
                    }),
                    old_fmt,
                )
            }
            Entry::Number(n, auto) => (Value::Number(n), false, auto),
            Entry::Bool(b) => (Value::Bool(b), false, None),
            Entry::Error(e) => (Value::Error(e), false, None),
            Entry::Text(s) => (Value::Text(s.into()), false, None),
        };
        let fmt = match (old_fmt, fmt) {
            (Some(o), _) => Some(o),
            (None, Some(auto)) if !data.overlay.col_fmt.contains_key(&key.1) => Some(auto.into()),
            (None, _) => None,
        };
        (
            Some(CellEdit {
                input: input.into(),
                value,
                formula,
                array: None,
            }),
            fmt,
        )
    }

    fn record(&mut self, cmd: Command) {
        // An edit of a table's header cells renames its columns (one undo step with it).
        let cmd = match self.header_followup(&cmd) {
            Some(follow) => Command::Group(vec![cmd, follow]),
            None => cmd,
        };
        if let Some(c) = self.clean {
            if c > self.undo.len() {
                self.clean = None;
            }
        }
        self.undo.push(cmd);
        self.redo.clear();
        self.edit_gen += 1;
    }

    /// `input` with the linked files a formula names (`[Book2.xlsx]Sheet1!A1`) turned into
    /// the `[n]` of the existing link, the form formulas are stored in. Typing a formula never
    /// creates a link: naming a file the workbook has no link to is an error. A cell
    /// formatted as Text (`key`, logical) keeps what was typed.
    fn with_link_numbers<'a>(
        &self,
        data: &overlay::LogicalTable,
        key: Key,
        input: &'a str,
    ) -> Result<std::borrow::Cow<'a, str>, DocError> {
        let text_cell = data
            .overlay
            .fmt
            .get(&key)
            .or_else(|| data.overlay.col_fmt.get(&key.1))
            .is_some_and(|f| &**f == "@");
        let Some(f) = input
            .strip_prefix('=')
            .filter(|f| !text_cell && (f.contains('[') || f.contains('!')))
        else {
            return Ok(input.into());
        };
        let books = self.shared.externals();
        if let Some(n) = links::removed_link_in(f, &books) {
            return Err(DocError::Parse(format!(
                "this workbook has no link '[{n}]' (it was removed)"
            )));
        }
        match vg_formula::resolve_external_books(f, &books) {
            Ok(t) if t == f => Ok(input.into()),
            Ok(t) => Ok(format!("={t}").into()),
            Err(e) => Err(DocError::Parse(e)),
        }
    }

    /// `input` follows Excel entry rules (vg_numfmt::parse_entry): '=' starts a formula.
    ///
    /// Typing a value right below a table, or right of it, grows the table as Excel does
    /// (see the `autoexpand` module); the growth is part of the same undo step.
    pub fn set_cell(
        &mut self,
        sheet: SheetId,
        view_row: u64,
        col: Col,
        input: &str,
    ) -> Result<(), DocError> {
        check_cell_text(input)?;
        let sh = self.sheet(sheet)?;
        let r = sh
            .state
            .read()
            .map_err(|_| poisoned())?
            .logical_row(view_row);
        let growth = self.table_growth(sheet, r, col, input);
        let mut pre = Vec::new();
        let (data, r, in_block) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            let r = st.logical_row(view_row);
            (st.data.clone(), r, st.block_at(r, col).is_some())
        };
        arrays::guard(&data, self.array_scan(), &[r], col..=col)?;
        let input = &*self.with_link_numbers(&data, (r, col), input)?;
        let appended = self.appended_for(&data, r)?;
        let (new, new_fmt) = self.make_edit(&data, (r, col), input, in_block);
        if let Some(e) = new.as_ref().filter(|e| e.formula) {
            let mut calc = self.shared.calc.lock().map_err(|_| poisoned())?;
            calc.f
                .set_formula(sheet, CellRef { row: r, col }, &e.input[1..])
                .map_err(DocError::Parse)?;
        }
        let change = Change {
            key: (r, col),
            old: data.edit(r, col).cloned(),
            new,
            old_fmt: data.overlay.fmt.get(&(r, col)).cloned(),
            new_fmt,
        };
        let cmd = Command::Cells {
            sheet,
            changes: vec![change],
            appended: (data.overlay.appended, appended),
        };
        self.apply(&cmd, true);
        pre.push(cmd);
        if let Some(g) = &growth {
            pre.extend(self.grow_table(sheet, g, (r, col))?);
        }
        let cmd = if pre.len() == 1 {
            pre.remove(0)
        } else {
            Command::Group(pre)
        };
        self.record(cmd);
        Ok(())
    }

    /// Appended-row count needed to address logical row `r`.
    fn appended_for(&self, data: &overlay::LogicalTable, r: Row) -> Result<u64, DocError> {
        // Rows a spill covers exist without being appended: addressing one still appends.
        if r < data.src_rows() + data.overlay.appended {
            return Ok(data.overlay.appended);
        }
        if !data.src.info().done {
            return Err(DocError::Unsupported(
                "rows can be added below the data once the file has finished loading".into(),
            ));
        }
        Ok(r + 1 - data.src_rows())
    }

    pub fn paste_tsv(&mut self, sheet: SheetId, at: (u64, Col), tsv: &str) -> Result<(), DocError> {
        let sh = self.sheet(sheet)?;
        let grid = parse_tsv(tsv);
        for text in grid.iter().flatten() {
            check_cell_text(text)?;
        }
        let cells: u64 = grid.iter().map(|r| r.len() as u64).sum();
        if cells > MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "pasting {cells} cells (limit {MAX_CELL_OP})"
            )));
        }
        let (data, rows, blocks): (_, Vec<Row>, _) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            let rows = (0..grid.len() as u64)
                .map(|i| st.logical_row(at.0 + i))
                .collect();
            (st.data.clone(), rows, st.blocks.clone())
        };
        let width = grid.iter().map(|l| l.len()).max().unwrap_or(0) as Col;
        if width > 0 {
            arrays::guard(&data, self.array_scan(), &rows, at.1..=at.1 + width - 1)?;
        }
        // Pasting next to a table grows it (see the `autoexpand` module).
        let growth = (width > 0 && !grid.is_empty())
            .then(|| {
                self.bulk_growth(
                    sheet,
                    CellRange {
                        r0: at.0,
                        r1: at.0 + grid.len() as u64 - 1,
                        c0: at.1,
                        c1: at.1 + width - 1,
                    },
                )
            })
            .flatten();
        let mut appended = data.overlay.appended;
        for &r in &rows {
            appended = appended.max(self.appended_for(&data, r)?);
        }
        let mut changes = Vec::new();
        {
            let mut calc = self.shared.calc.lock().map_err(|_| poisoned())?;
            for (line, &r) in grid.iter().zip(&rows) {
                for (j, text) in line.iter().enumerate() {
                    // File-form names are turned into link numbers, or the paste is refused
                    // as a whole (nothing has been applied yet).
                    let c = at.1 + j as Col;
                    let text = &*self.with_link_numbers(&data, (r, c), text)?;
                    let in_block = blocks
                        .iter()
                        .any(|b| b.range.contains(CellRef { row: r, col: c }));
                    let (mut new, new_fmt) = self.make_edit(&data, (r, c), text, in_block);
                    if let Some(e) = new.as_mut().filter(|e| e.formula) {
                        if calc
                            .f
                            .set_formula(sheet, CellRef { row: r, col: c }, &e.input[1..])
                            .is_err()
                        {
                            // Unparseable formula text is kept as text, like a typed '-prefix.
                            e.formula = false;
                            e.value = Value::Text(e.input.clone());
                        }
                    }
                    changes.push(Change {
                        key: (r, c),
                        old: data.edit(r, c).cloned(),
                        new,
                        old_fmt: data.overlay.fmt.get(&(r, c)).cloned(),
                        new_fmt,
                    });
                }
            }
        }
        let cmd = Command::Cells {
            sheet,
            changes,
            appended: (data.overlay.appended, appended),
        };
        self.apply(&cmd, true);
        self.record_with_growth(sheet, growth, cmd)
    }

    pub fn clear_range(&mut self, sheet: SheetId, range: CellRange) -> Result<(), DocError> {
        let sh = self.sheet(sheet)?;
        let (data, rows, blocks) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            let last = st.view_len().saturating_sub(1);
            if range.r0 > last || st.view_len() == 0 {
                return Ok(());
            }
            let r1 = range.r1.min(last);
            if (r1 - range.r0 + 1).saturating_mul(range.cols() as u64) > MAX_CELL_OP {
                return Err(DocError::Unsupported(format!(
                    "clearing more than {MAX_CELL_OP} cells at once"
                )));
            }
            let rows: Vec<Row> = (range.r0..=r1).map(|r| st.logical_row(r)).collect();
            (st.data.clone(), rows, st.blocks.clone())
        };
        let mut cmds = Vec::new();
        if rows.is_empty() {
            return Ok(());
        }
        arrays::guard(&data, self.array_scan(), &rows, range.c0..=range.c1)?;
        // Formula blocks inside the cleared area are removed as a whole.
        let contiguous = rows.windows(2).all(|w| w[1] == w[0] + 1);
        let (rmin, rmax) = (rows[0], rows[rows.len() - 1]);
        for b in &blocks {
            let cols_overlap = b.range.c0 <= range.c1 && range.c0 <= b.range.c1;
            let touches =
                cols_overlap && rows.iter().any(|&r| (b.range.r0..=b.range.r1).contains(&r));
            if !touches {
                continue;
            }
            let covered = contiguous
                && range.c0 <= b.range.c0
                && b.range.c1 <= range.c1
                && rmin <= b.range.r0
                && b.range.r1 <= rmax;
            if !covered {
                return Err(DocError::Unsupported(
                    "clearing part of a filled formula column (undo the fill or clear all of it)"
                        .into(),
                ));
            }
            cmds.push(Command::Block {
                sheet,
                block: b.clone(),
                removed: Vec::new(),
                add: false,
            });
        }
        let mut changes = Vec::new();
        let cols = range.c0..range.c1 + 1;
        for &r in &rows {
            for c in cols.clone() {
                let old = data.edit(r, c).cloned();
                let src_nonempty = r < data.src_rows() && data.src_value(r, c) != Value::Empty;
                let new = src_nonempty.then(CellEdit::cleared);
                if old.is_none() && !src_nonempty {
                    continue;
                }
                if old == new {
                    continue;
                }
                changes.push(Change {
                    key: (r, c),
                    old,
                    new,
                    old_fmt: data.overlay.fmt.get(&(r, c)).cloned(),
                    new_fmt: data.overlay.fmt.get(&(r, c)).cloned(),
                });
            }
        }
        if !changes.is_empty() {
            cmds.push(Command::Cells {
                sheet,
                changes,
                appended: (data.overlay.appended, data.overlay.appended),
            });
        }
        if cmds.is_empty() {
            return Ok(());
        }
        let cmd = Command::Group(cmds);
        self.apply(&cmd, true);
        self.record(cmd);
        Ok(())
    }

    pub fn fill_down(&mut self, sheet: SheetId, range: CellRange) -> Result<(), DocError> {
        let sh = self.sheet(sheet)?;
        if range.r1 <= range.r0 {
            return Ok(());
        }
        let n = range.r1 - range.r0;
        let (data, identity, top, rows, blocks) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            let identity = st.view.is_none();
            let top = st.logical_row(range.r0);
            let rows: Vec<Row> = if identity && n > BLOCK_MIN_ROWS {
                Vec::new()
            } else {
                if n.saturating_mul(range.cols() as u64) > MAX_CELL_OP {
                    return Err(DocError::Unsupported(format!(
                        "filling more than {MAX_CELL_OP} cells of a filtered or sorted view"
                    )));
                }
                (range.r0 + 1..=range.r1)
                    .map(|r| st.logical_row(r))
                    .collect()
            };
            (st.data.clone(), identity, top, rows, st.blocks.clone())
        };
        {
            // The cells written: the rows below the seed (a filled column writes them all).
            let written: Vec<Row> = if rows.is_empty() {
                (top + 1..=top + n).collect()
            } else {
                rows.clone()
            };
            arrays::guard(&data, self.array_scan(), &written, range.c0..=range.c1)?;
        }
        let last_needed = if rows.is_empty() {
            top + n
        } else {
            rows.iter().copied().max().unwrap_or(top)
        };
        let tops: Vec<(Col, Option<String>, String)> = (range.c0..=range.c1)
            .map(|c| {
                let formula = match data.edit(top, c) {
                    Some(e) if e.formula => Some(e.input[1..].to_string()),
                    Some(_) => None,
                    // A cell of a filled formula column: its template shifted to this cell.
                    None => match blocks
                        .iter()
                        .rev()
                        .find(|b| b.range.contains(CellRef { row: top, col: c }))
                    {
                        Some(b) => self
                            .shared
                            .backend
                            .shift_formula(
                                &b.anchor,
                                top as i64 - b.range.r0 as i64,
                                c as i64 - b.range.c0 as i64,
                            )
                            .ok(),
                        None => data
                            .formula_shown(top, c, sheet, &self.shared.range_names())
                            .map(|f| f.into_owned()),
                    },
                };
                let input = match data.edit(top, c) {
                    Some(e) => e.input.to_string(),
                    None => grid::plain_text(&data.value(top, c)),
                };
                (c, formula, input)
            })
            .collect();
        // Only formula columns of an unsorted view become calculated blocks; everything else
        // is one overlay edit per cell, so it must stay under the per-operation limit.
        let as_block = |f: &Option<String>| f.is_some() && identity && rows.is_empty();
        let per_cell = tops.iter().filter(|(_, f, _)| !as_block(f)).count() as u64;
        if n.saturating_mul(per_cell) > MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "filling more than {MAX_CELL_OP} cells (only formulas fill down as a \
                 calculated column)"
            )));
        }
        let appended = self.appended_for(&data, last_needed)?;
        // Filling next to a table grows it (see the `autoexpand` module).
        let growth = self.bulk_growth(
            sheet,
            CellRange {
                r0: range.r0 + 1,
                ..range
            },
        );
        let backend = self.shared.backend.clone();
        let mut cmds = Vec::new();
        let mut changes = Vec::new();
        let mut style_items: rustc_hash::FxHashMap<Key, vg_core::StyleId> = Default::default();
        for (c, formula, input) in tops {
            if let (Some(f), true) = (&formula, as_block(&formula)) {
                let anchor = backend.shift_formula(f, 1, 0).map_err(DocError::Parse)?;
                let br = CellRange {
                    r0: top + 1,
                    c0: c,
                    r1: top + n,
                    c1: c,
                };
                let removed: Vec<Change> = data
                    .overlay
                    .cells
                    .iter()
                    .filter(|(k, _)| br.contains(CellRef { row: k.0, col: k.1 }))
                    .map(|(k, e)| Change {
                        key: *k,
                        old: Some(e.clone()),
                        new: None,
                        old_fmt: None,
                        new_fmt: None,
                    })
                    .collect();
                cmds.push(Command::Block {
                    sheet,
                    block: Block { range: br, anchor },
                    removed,
                    add: true,
                });
                continue;
            }
            let rows_here: Vec<Row> = if rows.is_empty() {
                (top + 1..=top + n).collect()
            } else {
                rows.clone()
            };
            let top_style = vg_core::TableSource::style(&*data, top, c);
            let mut constant: Option<(Option<CellEdit>, Option<Arc<str>>)> = None;
            for &r in &rows_here {
                style_items.insert((r, c), top_style);
                let text = match &formula {
                    Some(f) => format!(
                        "={}",
                        backend
                            .shift_formula(f, r as i64 - top as i64, 0)
                            .map_err(DocError::Parse)?
                    ),
                    None => input.clone(),
                };
                // The same constant in every row parses once (rows with a format entry of their
                // own are looked at on their own).
                let (new, new_fmt) = if formula.is_none()
                    && !text.is_empty()
                    && !data.overlay.fmt.contains_key(&(r, c))
                {
                    constant
                        .get_or_insert_with(|| self.make_edit(&data, (r, c), &text, false))
                        .clone()
                } else {
                    self.make_edit(&data, (r, c), &text, false)
                };
                changes.push(Change {
                    key: (r, c),
                    old: data.edit(r, c).cloned(),
                    new,
                    old_fmt: data.overlay.fmt.get(&(r, c)).cloned(),
                    new_fmt: new_fmt.or_else(|| data.overlay.fmt.get(&(top, c)).cloned()),
                });
            }
        }
        {
            let mut calc = self.shared.calc.lock().map_err(|_| poisoned())?;
            for ch in &changes {
                if let Some(e) = ch.new.as_ref().filter(|e| e.formula) {
                    calc.f
                        .set_formula(
                            sheet,
                            CellRef {
                                row: ch.key.0,
                                col: ch.key.1,
                            },
                            &e.input[1..],
                        )
                        .map_err(DocError::Parse)?;
                }
            }
        }
        if !changes.is_empty() || appended != data.overlay.appended {
            cmds.insert(
                0,
                Command::Cells {
                    sheet,
                    changes,
                    appended: (data.overlay.appended, appended),
                },
            );
        }
        let change = self.style_assign(&data, &style_items);
        if !change.cells.is_empty() {
            cmds.push(Command::Style { sheet, change });
        }
        let cmd = Command::Group(cmds);
        self.apply(&cmd, true);
        // Let go of the snapshot so that a table growth can edit the overlay in place.
        drop(data);
        self.record_with_growth(sheet, growth, cmd)
    }

    pub fn set_numfmt(
        &mut self,
        sheet: SheetId,
        range: CellRange,
        code: &str,
    ) -> Result<(), DocError> {
        let sh = self.sheet(sheet)?;
        self.shared
            .backend
            .check_format(code)
            .map_err(DocError::Parse)?;
        let code: Arc<str> = code.into();
        let (data, whole, rows, range) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            let len = st.view_len();
            let mut range = range;
            if range.c1 >= MAX_SHEET_COL {
                // Whole rows: the columns that exist.
                range.c1 = st.data.cols().saturating_sub(1).max(range.c0);
            }
            let whole = range.r0 == 0 && range.r1 >= MAX_SHEET_ROW;
            let rows: Vec<Row> = if whole {
                Vec::new()
            } else {
                let r1 = range.r1.min(len.saturating_sub(1).max(range.r0));
                if (r1 - range.r0 + 1).saturating_mul(range.cols() as u64) > MAX_CELL_OP {
                    return Err(DocError::Unsupported(format!(
                        "formatting more than {MAX_CELL_OP} cells of a partial range"
                    )));
                }
                (range.r0..=r1).map(|r| st.logical_row(r)).collect()
            };
            (st.data.clone(), whole, rows, range)
        };
        let cmd = if whole {
            let cols = (range.c0..=range.c1)
                .map(|c| (c, data.overlay.col_fmt.get(&c).cloned(), Some(code.clone())))
                .collect();
            Command::ColFmt { sheet, cols }
        } else {
            let mut changes = Vec::new();
            for &r in &rows {
                for c in range.c0..=range.c1 {
                    let e = data.edit(r, c).cloned();
                    changes.push(Change {
                        key: (r, c),
                        old: e.clone(),
                        new: e,
                        old_fmt: data.overlay.fmt.get(&(r, c)).cloned(),
                        new_fmt: Some(code.clone()),
                    });
                }
            }
            Command::Cells {
                sheet,
                changes,
                appended: (data.overlay.appended, data.overlay.appended),
            }
        };
        self.apply(&cmd, true);
        self.record(cmd);
        Ok(())
    }

    pub fn undo(&mut self) -> bool {
        match self.undo.pop() {
            Some(cmd) => {
                self.apply(&cmd, false);
                self.after_apply(&cmd, false);
                self.redo.push(cmd);
                self.edit_gen += 1;
                true
            }
            None => false,
        }
    }

    pub fn redo(&mut self) -> bool {
        match self.redo.pop() {
            Some(cmd) => {
                self.apply(&cmd, true);
                self.after_apply(&cmd, true);
                self.undo.push(cmd);
                self.edit_gen += 1;
                true
            }
            None => false,
        }
    }

    /// True while formulas are still being recalculated after an edit, undo or redo (values
    /// shown may be stale). The notifier is woken when it turns false.
    pub fn is_recalculating(&self) -> bool {
        self.recalc.busy()
    }

    /// Counts completed recalculations: it increases each time the document finishes
    /// recalculating with nothing left pending (compare with a value read earlier).
    pub fn recalc_generation(&self) -> u64 {
        self.recalc.generation()
    }

    /// What the last XLSX save changed in the data or could not write (a text cut to Excel's
    /// limit, merges dropped, too many cell formats ...); read once after the save finished.
    pub fn take_save_warnings(&self) -> Vec<String> {
        self.shared.backend.take_write_warnings()
    }

    pub fn is_dirty(&self) -> bool {
        self.clean != Some(self.undo.len())
    }

    fn apply(&self, cmd: &Command, forward: bool) {
        undo::apply(&self.shared, cmd, forward);
        self.recalc.kick();
    }

    // ---------------------------------------------------------------- jobs

    fn new_id(&mut self) -> JobId {
        let id = JobId(self.next_job);
        self.next_job += 1;
        id
    }

    /// Cancels the active job of `kind` (it reports JobDone Cancelled).
    fn supersede(&mut self, kind: Kind) -> Option<JobId> {
        let mut old = None;
        for j in self.jobs.iter_mut().filter(|j| j.kind == kind) {
            j.cancel();
            old = Some(j.id);
            if !matches!(j.work, Work::Ready(_)) {
                j.work = Work::Ready(JobResult::Cancelled);
            }
        }
        old
    }

    fn push_job(&mut self, id: JobId, kind: Kind, work: Work) -> JobId {
        self.jobs.push(Job {
            id,
            kind,
            work,
            last_frac: -1.0,
        });
        self.ticker.active.store(self.jobs.len(), Ordering::Relaxed);
        self.shared.notify.wake();
        id
    }

    fn view_of(&self, sh: &Sheet) -> (Arc<overlay::LogicalTable>, RowMap) {
        let st = sh.state.read().unwrap_or_else(|e| e.into_inner());
        let view = st.view.clone().unwrap_or(RowMap::Identity(st.data.rows()));
        (st.data.clone(), view)
    }

    /// Starts (or restarts) the filter -> sort pipeline of a sheet.
    fn start_view_job(&mut self, sheet: SheetId) -> JobId {
        self.supersede(Kind::View(sheet));
        let id = self.new_id();
        self.launch_view(sheet, id)
    }

    /// Re-runs a sheet's view pipeline from scratch, under the id of its running view job
    /// when there is one (so the caller still gets exactly one JobDone for it).
    fn relaunch_view(&mut self, sheet: SheetId) {
        if let Some(v) = self.views.get_mut(sheet.0 as usize) {
            v.filter_map = None;
        }
        let running = self
            .jobs
            .iter()
            .position(|j| j.kind == Kind::View(sheet) && !matches!(j.work, Work::Ready(_)));
        match running {
            Some(i) => {
                let j = self.jobs.remove(i);
                j.cancel();
                self.launch_view(sheet, j.id);
            }
            None => {
                self.start_view_job(sheet);
            }
        }
    }

    fn launch_view(&mut self, sheet: SheetId, id: JobId) -> JobId {
        let Some(sh) = self.shared.sheet(sheet) else {
            return self.push_job(
                id,
                Kind::View(sheet),
                Work::Ready(JobResult::Failed("no such sheet".into())),
            );
        };
        let data = sh.data();
        let src: Arc<dyn TableSource> = data.clone();
        let partial = !data.src.info().done;
        self.views[sheet.0 as usize].partial = partial;
        let spec = self.views[sheet.0 as usize].clone();
        let notify = self.shared.notify.clone();
        let identity = RowMap::Identity(data.rows());
        let rules = numbers::DocCells::new(&self.shared, data.clone());
        let work = match (&spec.filter, &spec.filter_map) {
            (Some(p), None) => Work::Filter {
                sheet,
                handle: vg_query::filter_with(src, identity, p.clone(), rules, notify),
            },
            _ if !spec.sort.is_empty() => Work::Sort {
                sheet,
                handle: vg_query::sort(
                    src,
                    spec.filter_map.clone().unwrap_or(identity),
                    spec.sort.clone(),
                    notify,
                ),
            },
            _ => {
                self.publish_view(sheet, spec.filter_map.clone());
                Work::Ready(JobResult::ViewChanged)
            }
        };
        self.push_job(id, Kind::View(sheet), work)
    }

    fn publish_view(&self, sheet: SheetId, view: Option<RowMap>) {
        if let Some(sh) = self.shared.sheet(sheet) {
            if let Ok(mut st) = sh.state.write() {
                st.shown = self
                    .views
                    .get(sheet.0 as usize)
                    .filter(|_| view.is_some())
                    .and_then(|v| v.filter_map.clone());
                st.view = view;
            }
            self.views_gen.fetch_add(1, Ordering::Relaxed);
            sh.bump();
            if let Ok(mut q) = self.shared.events.lock() {
                q.push(DocEvent::Invalidated(sheet));
            }
        }
    }

    pub fn sort(&mut self, sheet: SheetId, keys: Vec<SortKey>) -> JobId {
        if self.sheet(sheet).is_err() {
            let id = self.new_id();
            return self.push_job(
                id,
                Kind::View(sheet),
                Work::Ready(JobResult::Failed("no such sheet".into())),
            );
        }
        self.views[sheet.0 as usize].sort = keys;
        self.start_view_job(sheet)
    }

    pub fn filter(&mut self, sheet: SheetId, pred: Pred) -> JobId {
        if self.sheet(sheet).is_err() {
            let id = self.new_id();
            return self.push_job(
                id,
                Kind::View(sheet),
                Work::Ready(JobResult::Failed("no such sheet".into())),
            );
        }
        let v = &mut self.views[sheet.0 as usize];
        v.filter = Some(pred);
        v.filter_map = None;
        self.start_view_job(sheet)
    }

    pub fn clear_view(&mut self, sheet: SheetId) {
        if (sheet.0 as usize) >= self.views.len() {
            return;
        }
        self.supersede(Kind::View(sheet));
        self.views[sheet.0 as usize] = ViewSpec::default();
        self.publish_view(sheet, None);
        self.shared.notify.wake();
    }

    pub fn search(&mut self, sheet: SheetId, q: SearchQuery) -> JobId {
        self.supersede(Kind::Search);
        let id = self.new_id();
        let Ok(sh) = self.sheet(sheet) else {
            return self.push_job(
                id,
                Kind::Search,
                Work::Ready(JobResult::Failed("no such sheet".into())),
            );
        };
        let (data, view) = self.view_of(&sh);
        let rules = numbers::DocCells::new(&self.shared, data.clone());
        let src: Arc<dyn TableSource> = data;
        let job = vg_query::search_with(src, q, rules, self.shared.notify.clone());
        // Mapping a hit to a sorted view needs the permutation's inverse: build it on a
        // worker, never inside poll() on the UI thread.
        let warm = match &view {
            RowMap::Mapped(m) => {
                let m = m.clone();
                Some(JobHandle::spawn(
                    "vg-search-map",
                    self.shared.notify.clone(),
                    move |_| {
                        let _ = m.position(0);
                        Ok(())
                    },
                ))
            }
            RowMap::Identity(_) => None,
        };
        self.push_job(
            id,
            Kind::Search,
            Work::Search {
                job,
                sent: 0,
                view,
                warm,
            },
        )
    }

    pub fn column_stats(&mut self, sheet: SheetId, col: Col) -> JobId {
        self.supersede(Kind::Stats);
        let id = self.new_id();
        let Ok(sh) = self.sheet(sheet) else {
            return self.push_job(
                id,
                Kind::Stats,
                Work::Ready(JobResult::Failed("no such sheet".into())),
            );
        };
        let (data, view) = self.view_of(&sh);
        let rules = numbers::DocCells::new(&self.shared, data.clone());
        let h = vg_query::column_stats_with(data, view, col, rules, self.shared.notify.clone());
        self.push_job(id, Kind::Stats, Work::Stats(h))
    }

    pub fn selection_summary(&mut self, sheet: SheetId, range: CellRange) -> JobId {
        self.supersede(Kind::Summary);
        let id = self.new_id();
        let Ok(sh) = self.sheet(sheet) else {
            return self.push_job(
                id,
                Kind::Summary,
                Work::Ready(JobResult::Failed("no such sheet".into())),
            );
        };
        let (data, view) = self.view_of(&sh);
        let rules = numbers::DocCells::new(&self.shared, data.clone());
        let h = vg_query::range_summary_with(data, view, range, rules, self.shared.notify.clone());
        self.push_job(id, Kind::Summary, Work::Summary(h))
    }

    /// Saves the document. Refused (the job fails with a message) when a sheet it writes stopped
    /// loading short of its file (`done && !rows_exact`: a read error, or the XLSX memory
    /// budget): the saved file would silently lack those rows. See
    /// [`Self::save_allowing_row_loss`] for the explicit "save anyway".
    ///
    /// Excel tables are written by a whole-workbook XLSX save only; an exported view writes
    /// none, the formulas reading them (directly or through a defined name) as their values
    /// (their references would dangle), and not the defined names reading them. Formulas and
    /// defined names are saved with renamed table columns by their current names and deleted
    /// ones as `#REF!`.
    pub fn save(&mut self, path: &Path, format: SaveFormat, scope: SaveScope) -> JobId {
        self.save_with(path, format, scope, false)
    }

    /// [`Self::save`] after the user confirmed that the rows a truncated sheet is missing
    /// (listed by [`Self::dropped_on_save`]) will not be in the saved file. Writing over the
    /// open file is still refused, so the original keeps every row: save to another name.
    pub fn save_allowing_row_loss(
        &mut self,
        path: &Path,
        format: SaveFormat,
        scope: SaveScope,
    ) -> JobId {
        self.save_with(path, format, scope, true)
    }

    fn save_with(
        &mut self,
        path: &Path,
        format: SaveFormat,
        scope: SaveScope,
        allow_row_loss: bool,
    ) -> JobId {
        self.supersede(Kind::Save);
        let id = self.new_id();
        match self.prepare_save(path, format, scope, allow_row_loss) {
            Ok(work) => self.push_job(id, Kind::Save, work),
            Err(msg) => self.push_job(id, Kind::Save, Work::Ready(JobResult::Failed(msg))),
        }
    }

    fn prepare_save(
        &mut self,
        path: &Path,
        format: SaveFormat,
        scope: SaveScope,
        allow_row_loss: bool,
    ) -> Result<Work, String> {
        let sheets = self.shared.live_sheets();
        let same_path = self.path.as_deref().is_some_and(|p| same_file(p, path));
        if scope == SaveScope::CurrentView {
            if same_path {
                return Err(
                    "exporting the current view over the open file would drop the rows \
                            it hides; choose another file name"
                        .into(),
                );
            }
            if sheets.iter().any(|s| !s.data().src.info().done) {
                return Err(
                    "the file is still loading; export the view when it has finished".into(),
                );
            }
        }
        let gen = self.edit_gen;
        // The sheets of the file written, in its order.
        let slots = match &format {
            SaveFormat::Csv { .. } => vec![self.active],
            SaveFormat::Xlsx => self.tab_order(),
        };
        let views_identity = sheets
            .iter()
            .all(|s| s.state.read().map(|st| st.view.is_none()).unwrap_or(true));
        let unchanged = !self.is_dirty()
            && !self.any_formulas()
            && (scope == SaveScope::WholeSheet || views_identity);
        let format_matches = match (&format, &self.kind) {
            (
                SaveFormat::Csv { delimiter, bom },
                SourceKind::Csv {
                    delimiter: d,
                    bom: b,
                    ..
                },
            ) => delimiter == d && bom == b,
            (SaveFormat::Xlsx, SourceKind::Xlsx) => true,
            _ => false,
        };
        if unchanged && format_matches {
            if let Some(src_path) = self.path.clone() {
                let target = path.to_path_buf();
                if same_path {
                    return Ok(Work::Ready(JobResult::Saved(target)));
                }
                // Whole-file copy fast path.
                let h = JobHandle::spawn("vg-save-copy", self.shared.notify.clone(), move |ctl| {
                    ctl.set_total(1);
                    let tmp = tmp_path(&target);
                    std::fs::copy(&src_path, &tmp)?;
                    std::fs::rename(&tmp, &target)?;
                    ctl.add(1);
                    Ok(SaveDone {
                        target,
                        staged: None,
                        reopen: scope == SaveScope::WholeSheet,
                        gen,
                        slots,
                    })
                });
                return Ok(Work::Save(h));
            }
        }
        let csv_sheet = match &format {
            SaveFormat::Csv { .. } => Some(self.active),
            SaveFormat::Xlsx => None,
        };
        let names: Vec<String> = self.meta.iter().map(|m| m.name.clone()).collect();
        let states: Vec<vg_core::SheetState> = self.meta.iter().map(|m| m.state()).collect();
        if let Some(msg) = incomplete_save(&sheets, &names, csv_sheet) {
            if !allow_row_loss {
                return Err(msg);
            }
            if same_path {
                return Err(format!(
                    "{msg}; writing over the original would lose them for good, \
                     so save to another file name"
                ));
            }
        }
        let row_limit = self.xlsx_row_limit;
        if matches!(format, SaveFormat::Xlsx) && !self.xlsx_split {
            for s in &sheets {
                let st = s.state.read().map_err(|_| "poisoned".to_string())?;
                let rows = match scope {
                    SaveScope::WholeSheet => st.data.rows(),
                    SaveScope::CurrentView => st.view_len(),
                };
                if rows > row_limit {
                    return Err(format!(
                        "{} has {rows} rows; XLSX holds at most {row_limit} rows per sheet. Save as CSV, \
                         or enable splitting into several sheets.",
                        self.meta[s.id.0 as usize].name
                    ));
                }
            }
        }
        // The document would re-open on a file that has none of the other sheets.
        if same_path && csv_sheet.is_some() && scope == SaveScope::WholeSheet && sheets.len() > 1 {
            return Err(
                "a CSV file holds one sheet, so saving over the open one would lose the other \
                 sheets; save the workbook as XLSX, or this sheet as a CSV with another name"
                    .into(),
            );
        }
        // Writing over the open file: stage next to it, swap in poll() after the source is dropped.
        let staged = same_path.then(|| tmp_path(path));
        // Only a save that holds the whole document becomes its new source; an exported view
        // (or one sheet of several as CSV) leaves the document as it is.
        let reopen = scope == SaveScope::WholeSheet && (csv_sheet.is_none() || sheets.len() == 1);
        let shared = self.shared.clone();
        let target = path.to_path_buf();
        let mut defined = self.names.clone();
        // Tables sit at fixed sheet rows: only a save that writes every sheet's rows in place
        // can keep them (an exported view writes other rows at those positions).
        let mut tables = if scope == SaveScope::WholeSheet && csv_sheet.is_none() {
            self.tables.clone()
        } else {
            Vec::new()
        };
        // Formulas name renamed table columns by their current names, deleted ones `#REF!`.
        let table_text = self
            .shared
            .table_text
            .read()
            .map(|t| t.clone())
            .unwrap_or_default();
        let edits = vg_formula::column_edits(&self.tables);
        structure::rewrite_name_columns(&mut defined, &names, &edits);
        structure::rewrite_table_formulas(&mut tables, &names, &edits);
        // Without its tables, a file keeps the results of formulas reading them, not the
        // formulas (whose references would dangle), and loses the defined names that read
        // them.
        // Names and tables that refer to rows past the first worksheet of a sheet this save
        // splits cannot be written right: left out (see `split_on_save`, which lists them).
        let plan = if self.xlsx_split && matches!(format, SaveFormat::Xlsx) {
            self.split_plan(scope == SaveScope::WholeSheet)
        } else {
            split::Plan::default()
        };
        let split_sheets: Vec<SheetId> = plan.sheets.iter().map(|s| s.id).collect();
        let no_tables_saved = tables.is_empty();
        let unfit: Vec<ListObject> = plan
            .unfit_tables
            .iter()
            .map(|&i| self.tables[i].clone())
            .collect();
        tables.retain(|t| !unfit.iter().any(|u| u.name == t.name));
        let dropped_names: Vec<(String, Option<SheetId>)> = plan
            .dropped_names
            .iter()
            .map(|&i| (self.names[i].name.to_uppercase(), self.names[i].scope))
            .collect();
        defined.retain(|d| !dropped_names.contains(&(d.name.to_uppercase(), d.scope)));
        // Without its tables, a file keeps the results of formulas reading them, not the
        // formulas (whose references would dangle), and loses the defined names that read
        // them.
        let lost_tables: &[ListObject] = if no_tables_saved {
            &self.tables
        } else {
            &unfit
        };
        let values_for_tables = (!lost_tables.is_empty())
            .then(|| feed::TableReaders::new(lost_tables, &self.names, &names));
        if let Some(r) = &values_for_tables {
            defined.retain(|d| !r.name_reads(&d.name));
        }
        let split = self.xlsx_split;
        let xlsx = self.xlsx.clone();
        let is_xlsx = matches!(format, SaveFormat::Xlsx);
        let lost_slot = self.last_save_lost.clone();
        if let Ok(mut l) = lost_slot.lock() {
            l.clear();
        }
        let mut pre_dropped = self.dropped.clone();
        pre_dropped.extend(self.not_in_view_export(scope));
        let chart_set = self.charts.clone();
        let pivot_set = self.pivots.clone();
        let mut lost_charts = self.lost_charts();
        lost_charts.extend(self.lost_pivots());
        let links_ready = self.source_formulas_ready();
        let layout = SheetLayout {
            order: slots.clone(),
            file_names: self.file_names.clone(),
            written: self.written_names(),
            active: self.active,
        };
        let h = JobHandle::spawn("vg-save", self.shared.notify.clone(), move |ctl| {
            let out = staged.clone().unwrap_or_else(|| target.clone());
            let moved_lost = save_job(
                &shared,
                ctl,
                &out,
                &format,
                scope,
                csv_sheet,
                &names,
                &states,
                &defined,
                &tables,
                values_for_tables.as_ref(),
                table_text,
                split,
                row_limit,
                &split_sheets,
                allow_row_loss,
                xlsx.as_deref(),
                links_ready,
                &chart_set,
                &pivot_set,
                &layout,
            )?;
            if is_xlsx {
                let mut lost = pre_dropped;
                lost.extend(lost_charts);
                if let Some(b) = &xlsx {
                    lost.extend(WorkbookSource::dropped_on_save(&**b));
                }
                lost.extend(moved_lost);
                if let Ok(mut l) = lost_slot.lock() {
                    *l = lost;
                }
            }
            Ok(SaveDone {
                target,
                staged,
                reopen,
                gen,
                slots,
            })
        });
        Ok(Work::Save(h))
    }

    fn any_formulas(&self) -> bool {
        self.shared.calc.lock().map(|c| c.any).unwrap_or(true)
    }

    /// Completes a save on the UI thread: swap the staged file in and re-open it.
    ///
    /// The document is only re-targeted (and marked clean) when nothing was edited since the
    /// save took its snapshot; otherwise it keeps its overlay and stays dirty. A failed
    /// replace never loses the open data.
    fn finish_save(&mut self, done: SaveDone) -> JobResult {
        let changed = self.edit_gen != done.gen;
        let backend = self.shared.backend.clone();
        if let Some(staged) = &done.staged {
            // Windows cannot replace a mapped file: release the source first, but keep the
            // edits so they can be put back if the replace fails. With edits made during the
            // save the source cannot be released (they would be lost), so only try once.
            let parked = (!changed && backend.release_before_replace()).then(|| self.park());
            let attempts = if parked.is_some() { 40 } else { 3 };
            let mut last = None;
            for _ in 0..attempts {
                match backend.replace_file(staged, &done.target) {
                    Ok(()) => {
                        last = None;
                        break;
                    }
                    Err(e) => {
                        last = Some(e);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
            if let Some(e) = last {
                if let Some(p) = parked {
                    // Put the edits back on the original file; failing that, on the staged
                    // copy (it holds the same content), which is then kept.
                    if let Err((_, p)) = self.unpark(p, &done.target, None) {
                        if let Err((msg, _)) = self.unpark(*p, staged, Some(&done.slots)) {
                            return JobResult::Failed(msg);
                        }
                        return JobResult::Failed(format!(
                            "could not replace or re-open {}: {e}. Your data is kept, backed \
                             by {}",
                            done.target.display(),
                            staged.display()
                        ));
                    }
                }
                let _ = std::fs::remove_file(staged);
                return JobResult::Failed(format!(
                    "could not replace {}: {e}. Your edits are kept; save again or choose \
                     another name",
                    done.target.display()
                ));
            }
            if let Some(p) = parked {
                return self.reopen_after_save(&done.target, Some(p), &done.slots);
            }
        }
        if changed {
            // Edits arrived while saving: the file holds the snapshot, the document holds
            // more. Keep the overlay; the document stays dirty.
            self.clean = None;
            if done.reopen {
                self.path = Some(done.target.clone());
            }
            return JobResult::Saved(done.target);
        }
        if done.reopen {
            // Release the old sources before re-opening, so the old and the new copy of a
            // large workbook are never in memory together (the edits are parked, and put back
            // over the saved file if re-opening fails).
            let parked = self.park();
            return self.reopen_after_save(&done.target, Some(parked), &done.slots);
        }
        JobResult::Saved(done.target)
    }

    fn reopen_after_save(
        &mut self,
        target: &Path,
        parked: Option<Parked>,
        slots: &[SheetId],
    ) -> JobResult {
        match self.shared.backend.open(target, self.shared.notify.clone()) {
            Ok(opened) => {
                self.replace_source(opened, parked, slots);
                self.path = Some(target.to_path_buf());
                JobResult::Saved(target.to_path_buf())
            }
            Err(e) => {
                // The sources were released: put the parked edits back (the saved file holds
                // the same content, so re-applying them over it changes nothing).
                if let Some(p) = parked {
                    let _ = self.unpark(p, target, Some(slots));
                }
                JobResult::Failed(format!("saved, but re-opening failed: {e}"))
            }
        }
    }

    /// Stops every job that reads the sources before they are replaced. View jobs are
    /// returned so they can be restarted on the new source under the same id; the others
    /// report `Cancelled` at the next poll.
    fn interrupt_jobs(&mut self) -> Vec<(JobId, SheetId)> {
        let mut views = Vec::new();
        for j in &mut self.jobs {
            if j.kind == Kind::Save || matches!(j.work, Work::Ready(_)) {
                continue;
            }
            j.cancel();
            if let Kind::View(s) = j.kind {
                views.push((j.id, s));
            }
            j.work = Work::Ready(JobResult::Cancelled);
        }
        self.jobs
            .retain(|j| !views.iter().any(|(id, _)| *id == j.id));
        self.shared.notify.wake();
        views
    }

    /// Releases every reference to the open sources (keeping overlays, blocks and views).
    fn park(&mut self) -> Parked {
        let jobs = self.interrupt_jobs();
        let mut sheets = Vec::new();
        let mut views = Vec::new();
        let mut rows = Vec::new();
        for s in self.shared.sheet_list() {
            if let Ok(mut st) = s.state.write() {
                rows.push(st.data.rows());
                let old = std::mem::replace(
                    &mut st.data,
                    Arc::new(overlay::LogicalTable::new(
                        empty_source(),
                        Arc::default(),
                        None,
                    )),
                );
                sheets.push((
                    old.overlay.clone(),
                    old.append_base,
                    std::mem::take(&mut st.blocks),
                ));
                views.push(st.view.take());
            }
            s.bump();
        }
        Parked {
            sheets,
            views,
            rows,
            jobs,
            keep: self.keep.take(),
            xlsx: self.xlsx.take(),
        }
    }

    /// Puts parked state back on the original file after a failed replace, or on the file saved
    /// (which holds the sheets `slots`).
    fn unpark(
        &mut self,
        p: Parked,
        path: &Path,
        slots: Option<&[SheetId]>,
    ) -> Result<(), (String, Box<Parked>)> {
        let opened = match self.shared.backend.open(path, self.shared.notify.clone()) {
            Ok(o) => o,
            Err(e) => {
                let msg = format!("could not replace or re-open {}: {e}", path.display());
                return Err((msg, Box::new(p)));
            }
        };
        // The sheets are not where they were: that file is the document now, as after a save
        // that went well, except that it is not saved.
        let all = self.shared.sheet_list().len() as u32;
        if slots.is_some_and(|v| !v.iter().copied().eq((0..all).map(SheetId))) {
            self.replace_source(opened, Some(p), slots.unwrap_or_default());
            self.clean = None;
            return Ok(());
        }
        for (i, (s, (overlay, base, blocks))) in
            self.shared.sheet_list().iter().zip(p.sheets).enumerate()
        {
            // A sheet added since has nothing but its edits, or the cells of the sheet it was
            // duplicated from.
            let origin = s.state.read().ok().and_then(|st| st.origin);
            let from = origin
                .filter(|_| i >= opened.sheets.len())
                .map_or(i, |o| o.0 as usize);
            let src = match opened.sheets.get(from) {
                Some((_, src)) => src.clone(),
                None => empty_source(),
            };
            if let Ok(mut st) = s.state.write() {
                st.data = Arc::new(overlay::LogicalTable::new(src, overlay, base));
                st.blocks = blocks;
                st.view = p.views.get(i).cloned().flatten();
            }
            s.bump();
        }
        self.keep = opened.keep.or(p.keep);
        warm_kept(&opened.xlsx);
        self.xlsx = opened.xlsx.or(p.xlsx);
        for (id, sheet) in p.jobs {
            self.launch_view(sheet, id);
        }
        for i in 0..self.shared.sheet_list().len() {
            self.shared.invalidate(SheetId(i as u32));
        }
        Ok(())
    }

    /// Re-targets the document at a freshly opened file (after save): clean, no overlay.
    /// Views carry over when the new source has exactly the rows the document had (a
    /// whole-document save keeps every row in place); otherwise they are recomputed.
    /// `slots`: which sheet of the document each sheet of the file was.
    fn replace_source(&mut self, opened: Opened, parked: Option<Parked>, slots: &[SheetId]) {
        let mut interrupted = self.interrupt_jobs();
        let (parked_views, parked_rows) = match parked {
            Some(p) => {
                interrupted.extend(p.jobs);
                (Some(p.views), Some(p.rows))
            }
            None => (None, None),
        };
        if let Ok(mut calc) = self.shared.calc.lock() {
            self.shared.calc_epoch.fetch_add(1, Ordering::AcqRel);
            let old = std::mem::replace(
                &mut *calc,
                Calc::new(self.shared.backend.new_formulas(&opened.props)),
            );
            calc.f.set_names(&opened.names);
            calc.f.set_tables(&opened.tables);
            let externals = external_books_of(&opened);
            calc.f.set_externals(&externals);
            if let Ok(mut d) = self.shared.link_dirty.write() {
                *d = vec![false; externals.len()];
            }
            if let Ok(mut e) = self.shared.externals.write() {
                *e = Arc::new(externals);
            }
            // An engine holding the formulas of a big file takes a while to free: not on the
            // UI thread.
            if old.any {
                std::thread::spawn(move || drop(old));
            }
        }
        let weak = Arc::downgrade(&self.shared);
        let old = self.shared.sheet_list();
        let n = opened.sheets.len();
        // Sheets get the ids of their places in the file.
        let was = |i: usize| match slots.get(i) {
            Some(s) => s.0 as usize,
            // The further worksheets a split sheet was saved as.
            None => old.len().max(i),
        };
        let now = |s: SheetId| slots.iter().position(|x| *x == s);
        self.views = (0..n)
            .map(|i| self.views.get(was(i)).cloned().unwrap_or_default())
            .collect();
        for (_, s) in &mut interrupted {
            *s = SheetId(now(*s).unwrap_or(n) as u32);
        }
        for c in &mut self.charts.list {
            c.sheet = SheetId(now(c.sheet).unwrap_or(n) as u32);
        }
        self.active = SheetId(now(self.active).unwrap_or(0) as u32);
        self.sheet_map =
            (!slots.iter().copied().eq((0..old.len() as u32).map(SheetId))).then(|| slots.to_vec());
        if self.sheet_map.is_some() {
            // Cells cut before name their sheet by its old id: that cut is over.
            self.edit_gen += 1;
        }
        let mut rerun = Vec::new();
        let mut sheets = Vec::new();
        for (i, (_, src)) in opened.sheets.iter().enumerate() {
            let at = was(i);
            match old.get(at) {
                Some(s) => {
                    let (mut rows, mut view, mut shown) = (0, None, None);
                    if let Ok(mut st) = s.state.write() {
                        rows = match &parked_rows {
                            Some(r) => r.get(at).copied().unwrap_or(0),
                            None => st.data.rows(),
                        };
                        view = match &parked_views {
                            Some(v) => v.get(at).cloned().flatten(),
                            None => st.view.take(),
                        };
                        shown = st.shown.clone();
                    }
                    let s = if at == i {
                        s.clone()
                    } else {
                        let id = SheetId(i as u32);
                        Arc::new(Sheet::new(id, src.clone(), weak.clone(), s.pad))
                    };
                    if let Ok(mut st) = s.state.write() {
                        let info = src.info();
                        let same_rows = info.rows_exact && info.rows == rows;
                        st.data = Arc::new(overlay::LogicalTable::new(
                            src.clone(),
                            Arc::default(),
                            None,
                        ));
                        st.blocks.clear();
                        st.origin = None;
                        st.view = if same_rows { view } else { None };
                        st.shown = shown;
                        if !same_rows && !self.views[i].is_empty() {
                            rerun.push(SheetId(i as u32));
                        }
                    }
                    s.bump();
                    sheets.push(s);
                }
                None => sheets.push(Arc::new(Sheet::new(
                    SheetId(i as u32),
                    src.clone(),
                    weak.clone(),
                    (0, 0),
                ))),
            }
        }
        if let Ok(mut s) = self.shared.sheets.write() {
            *s = sheets;
        }
        if let Ok(mut n) = self.shared.names.write() {
            *n = opened.sheets.iter().map(|(m, _)| m.name.clone()).collect();
        }
        if let Ok(mut o) = self.shared.order.write() {
            *o = Arc::new((0..n as u32).map(SheetId).collect());
        }
        self.file_names = opened.sheets.iter().map(|(m, _)| m.name.clone()).collect();
        self.sheets_gen += 1;
        if let Ok(mut s) = self.shared.styles.write() {
            *s = opened.styles.clone();
        }
        self.shared.src_xfs.store(
            opened.styles.xfs.len(),
            std::sync::atomic::Ordering::Relaxed,
        );
        if let Ok(mut s) = self.shared.sys.write() {
            *s = opened.props.date_system;
        }
        self.meta = opened.sheets.into_iter().map(|(m, _)| m).collect();
        self.kind = opened.kind;
        if let Ok(mut c) = self.shared.csv.write() {
            *c = numbers::CsvRule::of(&self.kind);
        }
        self.props = opened.props;
        self.names = opened.names;
        self.shared.set_range_names(&self.names);
        self.tables = opened.tables;
        self.tables_changed();
        self.dropped = opened.dropped;
        self.keep = opened.keep;
        warm_kept(&opened.xlsx);
        self.xlsx = opened.xlsx;
        // The saved file's charts (the ones saved, with their new parts).
        self.rebase_charts(charts::ChartSet::of_book(self.xlsx.as_deref(), n));
        self.pivots = pivots::PivotSet::of_book(self.xlsx.as_deref(), n);
        self.pivots_gen += 1;
        self.undo.clear();
        self.redo.clear();
        self.clean = Some(0);
        self.seen_rows = vec![(u64::MAX, false, -1.0); n];
        if (self.active.0 as usize) >= n {
            self.active = SheetId(0);
        }
        for (id, sheet) in interrupted {
            if (sheet.0 as usize) < n {
                if let Some(v) = self.views.get_mut(sheet.0 as usize) {
                    v.filter_map = None;
                }
                self.launch_view(sheet, id);
            } else {
                self.push_job(id, Kind::View(sheet), Work::Ready(JobResult::Cancelled));
            }
        }
        for sheet in rerun {
            if !self.jobs.iter().any(|j| j.kind == Kind::View(sheet)) {
                self.relaunch_view(sheet);
            }
        }
        for i in 0..n {
            self.shared.invalidate(SheetId(i as u32));
        }
    }

    pub fn cancel(&self, job: JobId) {
        if let Some(j) = self.jobs.iter().find(|j| j.id == job) {
            j.cancel();
        }
    }

    /// Drained by the UI every frame in which it was woken.
    /// Spills computed while a source was still loading were checked against the rows loaded
    /// so far only: re-register the sheets' formulas so blocking is re-evaluated against the
    /// complete data (and kick a recalculation).
    fn recheck_spills(&self, sheets: &[SheetId]) {
        let mut any = false;
        if let Ok(mut calc) = self.shared.calc.lock() {
            for &id in sheets {
                let Some(sh) = self.shared.sheet(id) else {
                    continue;
                };
                for (&(r, c), e) in sh.data().overlay.cells.iter().filter(|(_, e)| e.formula) {
                    let at = CellRef { row: r, col: c };
                    any |= crate::undo::register_edit(&mut calc, id, at, e);
                }
            }
        }
        if any {
            self.recalc.kick();
        }
    }

    pub fn poll(&mut self) -> Vec<DocEvent> {
        self.start_formula_scans();
        if self.shared.recalc_wanted.swap(false, Ordering::AcqRel) {
            self.recalc.kick();
        }
        let mut out: Vec<DocEvent> = self
            .shared
            .events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        // Index progress / row growth.
        let mut finished_loading = Vec::new();
        let mut just_loaded = Vec::new();
        for (i, sh) in self.shared.sheet_list().iter().enumerate() {
            let info = sh.data().src.info();
            let Some(seen) = self.seen_rows.get_mut(i) else {
                continue;
            };
            let id = SheetId(i as u32);
            if seen.0 != u64::MAX && (info.rows != seen.0 || info.done != seen.1) {
                sh.bump();
                out.push(DocEvent::RowsGrown(id));
            }
            if !info.done || !seen.1 {
                // 1.0 means "loaded": a source may have read every byte before it is done
                // (vg-csv publishes the byte count before its done flag), so hold just below
                // until it is. That also makes `done` itself always change the fraction, and so
                // always reported.
                let f = if info.done {
                    1.0
                } else {
                    info.progress.fraction().min(LOADING_MAX_FRACTION)
                };
                if (f - seen.2).abs() > f32::EPSILON {
                    out.push(DocEvent::IndexProgress {
                        sheet: id,
                        fraction: f,
                    });
                    seen.2 = f;
                }
            }
            if info.done && !seen.1 {
                just_loaded.push(id);
            }
            seen.0 = info.rows;
            seen.1 = info.done;
            if info.done
                && self
                    .views
                    .get(i)
                    .is_some_and(|v| v.partial && !v.is_empty())
            {
                finished_loading.push(id);
            }
        }
        self.recheck_spills(&just_loaded);
        // Views computed while the file was still loading miss the later rows: redo them.
        for sheet in finished_loading {
            self.relaunch_view(sheet);
        }
        // Jobs.
        let mut jobs = std::mem::take(&mut self.jobs);
        let mut keep = Vec::new();
        let mut restart: Vec<(JobId, SheetId, RowMap)> = Vec::new();
        let mut saves = Vec::new();
        let mut applies: Vec<(JobId, ApplyFn)> = Vec::new();
        for mut j in jobs.drain(..) {
            let mut done: Option<JobResult> = None;
            match &mut j.work {
                Work::Ready(r) => done = Some(r.clone()),
                Work::Filter { sheet, handle } => {
                    if let Some(r) = handle.try_take() {
                        match r {
                            Ok(map) => restart.push((j.id, *sheet, map)),
                            Err(e) => {
                                done = Some(job_result::<()>(Err(e), |_| JobResult::ViewChanged))
                            }
                        }
                    }
                }
                Work::Sort { sheet, handle } => {
                    if let Some(r) = handle.try_take() {
                        let sheet = *sheet;
                        done = Some(job_result(r, |map| {
                            self.publish_view(sheet, Some(map));
                            JobResult::ViewChanged
                        }));
                    }
                }
                Work::Search {
                    job,
                    sent,
                    view,
                    warm,
                } => {
                    let ready = match warm {
                        Some(w) => {
                            let done = w.try_take().is_some();
                            if done {
                                *warm = None;
                            }
                            done
                        }
                        None => true,
                    };
                    if ready {
                        // Taken before the hits so none found after the snapshot are lost.
                        let finished = job.job.try_take();
                        let fresh = job.hits.snapshot(*sent);
                        *sent += fresh.len();
                        let hits: Vec<CellRef> = fresh
                            .iter()
                            .filter_map(|h| {
                                view_position(view, h.row).map(|row| CellRef { row, col: h.col })
                            })
                            .collect();
                        if !hits.is_empty() {
                            out.push(DocEvent::SearchHits { id: j.id, hits });
                        }
                        if let Some(r) = finished {
                            done = Some(job_result(r, |_| JobResult::ViewChanged));
                        }
                    }
                }
                Work::Stats(h) => {
                    if let Some(r) = h.try_take() {
                        done = Some(job_result(r, |s| JobResult::Stats(Box::new(s))));
                    }
                }
                Work::Summary(h) => {
                    if let Some(r) = h.try_take() {
                        done = Some(job_result(r, JobResult::Summary));
                    }
                }
                Work::Ext(e) => match e.poll(j.id, &mut out) {
                    Some(ExtOutcome::Done(r)) => done = Some(r),
                    Some(ExtOutcome::Apply(f)) => {
                        applies.push((j.id, f));
                        continue;
                    }
                    None => {}
                },
                Work::Save(h) => {
                    if let Some(r) = h.try_take() {
                        match r {
                            Ok(d) => saves.push((j.id, d)),
                            Err(e) => {
                                done = Some(job_result::<()>(Err(e), |_| JobResult::ViewChanged))
                            }
                        }
                    }
                }
            }
            if let Some(result) = done {
                out.push(DocEvent::JobDone { id: j.id, result });
                continue;
            }
            if restart.last().is_some_and(|r| r.0 == j.id)
                || saves.last().is_some_and(|s| s.0 == j.id)
            {
                continue;
            }
            if let Some(f) = j.fraction() {
                if (f - j.last_frac).abs() >= 0.01 {
                    j.last_frac = f;
                    out.push(DocEvent::JobProgress {
                        id: j.id,
                        fraction: f,
                    });
                }
            }
            keep.push(j);
        }
        self.jobs = keep;
        for (id, sheet, map) in restart {
            let spec = &mut self.views[sheet.0 as usize];
            spec.filter_map = Some(map.clone());
            if spec.sort.is_empty() {
                self.publish_view(sheet, Some(map));
                out.push(DocEvent::JobDone {
                    id,
                    result: JobResult::ViewChanged,
                });
            } else if let Some(sh) = self.shared.sheet(sheet) {
                // Filter done: sort the filtered rows under the same job id.
                let src: Arc<dyn TableSource> = sh.data();
                let handle =
                    vg_query::sort(src, map, spec.sort.clone(), self.shared.notify.clone());
                self.jobs.push(Job {
                    id,
                    kind: Kind::View(sheet),
                    work: Work::Sort { sheet, handle },
                    last_frac: -1.0,
                });
            }
        }
        for (id, d) in saves {
            let result = self.finish_save(d);
            out.push(DocEvent::JobDone { id, result });
        }
        for (id, f) in applies {
            let result = f(self);
            out.push(DocEvent::JobDone { id, result });
        }
        // Events published while handling jobs (view changes, save re-open).
        if let Ok(mut q) = self.shared.events.lock() {
            out.append(&mut q);
        }
        self.ticker.active.store(self.jobs.len(), Ordering::Relaxed);
        out
    }
}

/// Document state set aside while the open file is replaced (see `Document::park`).
struct Parked {
    sheets: Vec<(Arc<overlay::Overlay>, Option<Row>, Vec<Block>)>,
    views: Vec<Option<RowMap>>,
    /// Logical rows of each sheet before it was released.
    rows: Vec<u64>,
    jobs: Vec<(JobId, SheetId)>,
    keep: Option<Arc<dyn WorkbookSource>>,
    xlsx: Option<Arc<vg_xlsx::XlsxBook>>,
}

/// The workbooks external references of the opened file point into.
fn external_books_of(opened: &Opened) -> Vec<vg_core::ExternalBook> {
    opened
        .keep
        .as_ref()
        .map(|k| k.external_books())
        .unwrap_or_default()
}

/// Collects the carried-over parts of a freshly opened XLSX on a background thread, so that
/// asking what a save drops (on the UI thread) finds them ready.
fn warm_kept(xlsx: &Option<Arc<vg_xlsx::XlsxBook>>) {
    if let Some(x) = xlsx.clone() {
        let _ = std::thread::Builder::new()
            .name("vg-keep".into())
            .spawn(move || {
                let _ = x.kept_parts();
            });
    }
}

/// Position of a source row in a view (identity views accept every row).
fn view_position(view: &RowMap, row: Row) -> Option<u64> {
    match view {
        RowMap::Identity(_) => Some(row),
        RowMap::Mapped(m) => m.position(row),
    }
}

fn poisoned() -> DocError {
    DocError::Unsupported("internal lock poisoned".into())
}

fn tmp_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".vgsave");
    PathBuf::from(s)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Clipboard TSV (Excel style: fields may be quoted with "" escapes and embedded newlines).
pub(crate) fn parse_tsv(s: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = s.chars().peekable();
    let mut at_start = true;
    let mut quoted = false;
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if at_start => {
                quoted = true;
                at_start = false;
            }
            '\t' => {
                row.push(std::mem::take(&mut field));
                at_start = true;
            }
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                at_start = true;
            }
            c => {
                field.push(c);
                at_start = false;
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

/// The charts as an XLSX save writes them: a sheet saved with a header row (a CSV opened with
/// headers) has its data one row lower, so charts on it and references into it move down one
/// row; references name the sheets as the writer names them.
fn charts_for_save(set: &charts::ChartSet, names: &[String], headers: &[bool]) -> charts::ChartSet {
    let mut out = set.clone();
    for (i, name) in names.iter().enumerate() {
        if !headers.get(i).copied().unwrap_or(false) {
            continue;
        }
        let down = charts::EditSpans(structure::AxisEdit {
            rows: true,
            insert: true,
            at: 0,
            n: 1,
        });
        for c in &mut out.list {
            if let vg_core::ChartMove::Moved(m) =
                c.chart.moved(c.sheet.0 as usize == i, name, &down)
            {
                c.chart = *m;
            }
        }
    }
    for name in names {
        let written = vg_xlsx::sanitize_sheet_name(name);
        if written == *name {
            continue;
        }
        for c in &mut out.list {
            c.chart.rename_sheet(name, &written);
        }
    }
    out
}

/// Writes the file; what an XLSX save left out of what the file's sheets carry over.
#[allow(clippy::too_many_arguments)]
fn save_job(
    shared: &Arc<DocShared>,
    ctl: &vg_core::JobCtl,
    out: &Path,
    format: &SaveFormat,
    scope: SaveScope,
    csv_sheet: Option<SheetId>,
    names: &[String],
    states: &[vg_core::SheetState],
    defined: &[DefinedName],
    tables: &[ListObject],
    values_for_tables: Option<&feed::TableReaders>,
    table_text: Arc<shared::TableText>,
    split: bool,
    row_limit: u64,
    split_sheets: &[SheetId],
    allow_row_loss: bool,
    xlsx: Option<&vg_xlsx::XlsxBook>,
    links_ready: bool,
    charts: &charts::ChartSet,
    pivots: &pivots::PivotSet,
    layout: &SheetLayout,
) -> vg_core::Result<Vec<String>> {
    // A whole-sheet save of a file that is still indexing waits for the rest of its rows
    // (the feeds read the row count once; writing early would truncate the file).
    if scope == SaveScope::WholeSheet {
        loop {
            ctl.check()?;
            let loading = shared
                .live_sheets()
                .iter()
                .filter(|s| csv_sheet.is_none_or(|c| c == s.id))
                .any(|s| !s.data().src.info().done);
            if !loading {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    // The source stopped growing but is missing rows of the file: refuse rather than
    // write a file that silently lacks them.
    if !allow_row_loss {
        if let Some(msg) = incomplete_save(&shared.live_sheets(), names, csv_sheet) {
            return Err(CoreError::Unsupported(msg));
        }
    }
    // Bring every formula value up to date first (slices, so the UI keeps the engine).
    loop {
        ctl.check()?;
        let Ok(mut calc) = shared.calc.lock() else {
            break;
        };
        if !calc.any {
            break;
        }
        let p = shared.provider();
        let done = calc
            .f
            .recalc(&p, Duration::from_millis(50), ctl.cancel_token());
        if done {
            shared.write_back(&mut calc, true);
            break;
        }
    }
    let backend = &*shared.backend;
    let styles = shared.style_sheet();
    let mut out_styles = feed::OutStyles::new(&styles);
    // Formats whole-column and whole-row operations create while the writer streams (they are
    // resolved lazily) are found through this.
    out_styles.styles.live = Some(Arc::new(shared::LiveStyles(shared.clone())));
    let sheets = shared.sheet_list();
    let mut parts = Vec::new();
    // Per sheet: where the file's rows and columns went, to move what is tied to them.
    let moves = match (format, xlsx) {
        (SaveFormat::Xlsx, Some(_)) => sheets
            .iter()
            .map(|s| {
                let st = s.state.read();
                st.map_or_else(
                    |_| keep_remap::SheetMoves::default(),
                    |st| keep_remap::SheetMoves::of(&st, scope),
                )
            })
            .collect(),
        _ => Vec::new(),
    };
    for id in &layout.order {
        let Some(s) = sheets.get(id.0 as usize) else {
            continue;
        };
        let st = s
            .state
            .read()
            .map_err(|_| CoreError::Unsupported("poisoned".into()))?;
        let order = match (scope, &st.view) {
            (SaveScope::CurrentView, Some(m)) => feed::Order::View(m.clone()),
            _ => feed::Order::All,
        };
        let src_rows = st.data.src_rows();
        for (&(r, c), code) in &st.data.overlay.fmt {
            let base = st.data.style_with(src_rows, r, c, None);
            out_styles.add_over(base, code, backend);
        }
        for (c, code) in &st.data.overlay.col_fmt {
            out_styles.add(code, backend);
            // Cells of that column the user formatted keep their own format under it.
            for (&(r, cc), &s) in &st.data.overlay.style.cells {
                if cc == *c && s != 0 {
                    let _ = r;
                    out_styles.add_over(s, code, backend);
                }
            }
            if let Some(l) = st.data.overlay.style.cols.get(c) {
                out_styles.add_over(l.apply(0), code, backend);
            }
        }
        parts.push((s.id, st.data.clone(), order, st.blocks.clone()));
    }
    // Comments (threaded ones too), conditional formats, data validations and hyperlinks are tied
    // to cell addresses: they follow rows and columns that moved, and comments the rows of an
    // exported view. What cannot follow is dropped and listed by `dropped_on_save_as`.
    let (kept, mut lost) = match (format, xlsx) {
        (SaveFormat::Xlsx, Some(book)) => {
            let file = keep_remap::kept_of(book, &sheets);
            let remap =
                keep_remap::BookRemap::new(moves, &layout.file_names, layout.written.clone());
            let mut kept = remap.adjust(&file);
            let lost = remap.losses(&file, &kept);
            // Charts and pivot tables are not part of a view's export.
            for s in &mut kept.sheets {
                s.charts.clear();
                s.pivots.clear();
            }
            (Some(kept), lost)
        }
        _ => (None, Vec::new()),
    };
    // Charts: the document's list, at the places they are now (a whole-workbook XLSX save).
    // It replaces the file's charts on every sheet, also when it is empty: charts the user
    // deleted, or that row and column edits removed, must not come back from the file.
    let kept = match (format, scope) {
        (SaveFormat::Xlsx, SaveScope::WholeSheet)
            if kept.is_some() || !charts.list.is_empty() || !pivots.list.is_empty() =>
        {
            let mut k = kept.unwrap_or_default();
            if k.sheets.len() < names.len() {
                k.sheets.resize(names.len(), vg_xlsx::KeptSheet::default());
            }
            let headers: Vec<bool> = sheets
                .iter()
                .map(|s| s.data().src.info().has_header)
                .collect();
            let placed = charts_for_save(charts, names, &headers);
            let placed_pivots = pivots::pivots_for_save(pivots, names, &headers);
            for (i, s) in k.sheets.iter_mut().enumerate() {
                s.charts = placed.sheet_charts(i);
                s.pivots = placed_pivots.sheet_pivots(i);
            }
            Some(k)
        }
        _ => kept,
    };
    // What is tied to the addresses of a sheet split into worksheets cannot follow its rows.
    let kept = kept.map(|k| k.without_sheets(|i| split_sheets.contains(&SheetId(i as u32))));
    // From here on it is in the order of the file written, without the deleted sheets.
    let kept = kept.map(|mut k| {
        let mut by_id: Vec<_> = std::mem::take(&mut k.sheets);
        k.sheets = layout
            .order
            .iter()
            .map(|s| {
                by_id
                    .get_mut(s.0 as usize)
                    .map(std::mem::take)
                    .unwrap_or_default()
            })
            .collect();
        k
    });
    // Links nothing reads any more are left out of an XLSX; the others move up to fill the gaps.
    let prune = match format {
        SaveFormat::Xlsx => links::plan_prune(shared, links_ready, defined, kept.as_ref()),
        SaveFormat::Csv { .. } => None,
    };
    let kept = links::kept_with_links(shared, kept, format, xlsx, prune.as_deref());
    let renumbered_names: Vec<DefinedName>;
    let defined = match &prune {
        Some(p) if defined.iter().any(|d| d.refers_to.contains('[')) => {
            renumbered_names = defined
                .iter()
                .map(|d| DefinedName {
                    refers_to: p.renumber(&d.refers_to),
                    ..d.clone()
                })
                .collect();
            &renumbered_names[..]
        }
        _ => defined,
    };
    // A CSV holds text only: what it reads as numbers is written as numbers.
    let is_xlsx = matches!(format, SaveFormat::Xlsx);
    let numbers = shared.csv_rule().filter(|_| is_xlsx).map(|rule| {
        let builtin = |code: &str| (0..164).find(|&id| backend.builtin_code(id) == Some(code));
        let styles = numbers::NumberStyles::install(&mut out_styles.styles, &builtin);
        (rule, styles)
    });
    // A header row moves the cells of its sheet down: references follow them.
    let file_refs = is_xlsx.then(|| {
        Arc::new(feed::FileRefs {
            sheets: parts
                .iter()
                .filter(|p| p.1.src.info().has_header)
                .map(|p| p.0)
                .collect(),
            names: names.to_vec(),
            order: layout.order.clone(),
            values_written: Default::default(),
        })
    });
    let shifted_names: Vec<DefinedName>;
    let defined = match &file_refs {
        Some(s) if !defined.is_empty() => {
            shifted_names = s.defined_names(defined);
            &shifted_names[..]
        }
        _ => defined,
    };
    let any_blocks = parts.iter().any(|p| !p.3.is_empty());
    let provider = any_blocks.then(|| shared.provider());
    let total: u64 = parts
        .iter()
        .map(|(_, d, o, _)| match o {
            feed::Order::All => d.rows(),
            feed::Order::View(m) => m.len(),
        })
        .sum::<u64>()
        .max(1);
    ctl.set_total(total);
    let range_names = Arc::new(source::RangeNames::new(defined));
    let feeds: Vec<feed::SaveFeed<'_>> = parts
        .into_iter()
        .map(|(id, data, order, blocks)| {
            let with_header = data.src.info().has_header;
            feed::SaveFeed {
                name: names
                    .get(id.0 as usize)
                    .cloned()
                    .unwrap_or_else(|| format!("Sheet{}", id.0 + 1)),
                state: states.get(id.0 as usize).copied().unwrap_or_default(),
                sheet: id,
                data,
                order,
                calc: (!blocks.is_empty()).then_some(&shared.calc),
                blocks,
                provider: provider.as_ref().map(|p| calc::Provider {
                    sheets: p.sheets.clone(),
                    names: p.names.clone(),
                    order: p.order.clone(),
                    sys: p.sys,
                    csv: p.csv,
                }),
                styles: Some(&out_styles),
                backend,
                with_header,
                values_for_tables,
                table_text: table_text.clone(),
                range_names: range_names.clone(),
                link_prune: prune.clone(),
                ctx: vg_formula::ParseCtx {
                    sheet: id,
                    sheet_names: names.to_vec(),
                },
                numbers: numbers.clone().map(|(rule, styles)| feed::CsvNumbers {
                    rule,
                    styles,
                    keep_text: tables
                        .iter()
                        .filter(|t| t.sheet == id && t.header_rows > 0)
                        .map(|t| CellRange {
                            r1: t.range.r0,
                            ..t.range
                        })
                        .collect(),
                }),
                file_refs: file_refs.clone(),
            }
        })
        .collect();
    let progress = |f: f32| {
        let p = ctl.progress();
        let target = (f.clamp(0.0, 1.0) as f64 * p.total as f64) as u64;
        if target > p.done {
            ctl.add(target - p.done);
        }
    };
    match format {
        SaveFormat::Csv { delimiter, bom } => {
            let Some(feed) = feeds.first() else {
                return Err(CoreError::Unsupported("nothing to save".into()));
            };
            backend.write_csv(
                feed,
                out,
                *delimiter,
                *bom,
                vg_core::Eol::CrLf,
                ctl.cancel_token(),
                &progress,
            )
        }
        SaveFormat::Xlsx => {
            let refs: Vec<&dyn vg_core::SheetFeed> =
                feeds.iter().map(|f| f as &dyn vg_core::SheetFeed).collect();
            // The writer counts sheets by their places in the file.
            let place = |s: SheetId| layout.order.iter().position(|x| *x == s);
            let defined: Vec<DefinedName> = defined
                .iter()
                .filter_map(|d| {
                    let scope = match d.scope {
                        Some(s) => Some(SheetId(place(s)? as u32)),
                        None => None,
                    };
                    Some(DefinedName { scope, ..d.clone() })
                })
                .collect();
            let tables: Vec<ListObject> = tables
                .iter()
                .filter_map(|t| {
                    let sheet = SheetId(place(t.sheet)? as u32);
                    Some(ListObject { sheet, ..t.clone() })
                })
                .collect();
            let book = backend::XlsxWrite {
                sheets: &refs,
                styles: &out_styles.styles,
                names: &defined,
                tables: &tables,
                date_system: shared.date_system(),
                split,
                max_rows: row_limit,
                keep: kept.as_ref(),
                active: place(layout.active),
            };
            backend.write_xlsx(out, &book, ctl.cancel_token(), &progress)
        }
    }?;
    if file_refs.is_some_and(|f| f.values_written.load(Ordering::Relaxed)) {
        lost.push(
            "formulas over several sheets of which one gets a header row (saved as their values)"
                .into(),
        );
    }
    Ok(lost)
}

/// What `Document::split_on_save` says about a sheet that is split; the app tells these
/// entries from "will not keep" ones by it (see `vg-app`'s `save_guard`).
pub const SPLIT_MARK: &str = "it will be saved as";

/// `3200000` as `3,200,000`.
fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Whether the sheet holds a formula: typed or filled in, or stored in its source.
fn sheet_has_formulas(data: &overlay::LogicalTable) -> bool {
    if data.overlay.cells.values().any(|e| e.formula) {
        return true;
    }
    let cancel = vg_core::Cancel::new();
    let mut found = false;
    let stop = cancel.clone();
    // The first formula ends the walk (cancelled, so nothing past it is read).
    // A source that cannot enumerate its formulas (CSV has none) answers None.
    let _ = data.src.for_each_formula(&cancel, &mut |_, _, _| {
        found = true;
        stop.cancel();
    });
    found
}

/// Why saving would lose rows: a sheet (of those the save writes) whose source stopped
/// loading (`done`) without holding every row of its file (`!rows_exact`).
fn incomplete_save(
    sheets: &[Arc<Sheet>],
    names: &[String],
    only: Option<SheetId>,
) -> Option<String> {
    for s in sheets {
        if only.is_some_and(|o| o != s.id) {
            continue;
        }
        let info = s.data().src.info();
        if info.done && !info.rows_exact {
            let name = names.get(s.id.0 as usize).map_or("", |n| n.as_str());
            return Some(format!(
                "{name}: {} rows loaded; the file has more; saving will lose rows",
                info.rows
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wave2_tests;
