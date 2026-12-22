//! The app's only door to data: a small `DocumentHost` trait (open, edit, sort, filter, search,
//! stats, save, undo/redo, poll) with a demo implementation over `vg_grid::DemoModel` and, behind
//! the `doc` cargo feature, an implementation over `vg_doc::Document`.
//!
//! Every long-running call is non-blocking: it starts a background job and its result arrives
//! later as a [`HostEvent`] from [`DocumentHost::poll`], after the notifier woke the UI.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vg_core::{
    CellRange, CellRef, Col, ColumnStats, CoreError, GridModel, JobHandle, Notifier, Pred,
    RangeSummary, SearchQuery, SortKey,
};
use vg_grid::{parse_tsv, selection_to_tsv, Cursor, DemoModel, NavKey, Selection};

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
    Stats {
        col: Col,
        stats: Box<ColumnStats>,
    },
    Summary(RangeSummary),
    /// Search results in view coordinates; `done` is false while more may follow.
    SearchHits {
        hits: Vec<CellRef>,
        done: bool,
    },
    /// Clipboard text for a copy request.
    Copied(String),
    /// A replace-all finished: cells changed.
    Replaced(u64),
    Saved(PathBuf),
    /// Background indexing progress (0..=1) of a file still being opened.
    IndexProgress(f32),
    Error(String),
}

/// Optional editing operations a [`DocumentHost`] may support.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum EditOp {
    Replace,
    FillDown,
    FillRight,
    /// Insert/delete entire rows and columns.
    InsertDelete,
}

impl EditOp {
    /// Menu-style name.
    pub fn label(self) -> &'static str {
        match self {
            EditOp::Replace => "Replace",
            EditOp::FillDown => "Fill down",
            EditOp::FillRight => "Fill right",
            EditOp::InsertDelete => "Insert/delete rows and columns",
        }
    }
}

/// The error for an operation this document does not support (yet).
pub fn unsupported(op: EditOp) -> String {
    format!("{} is not available for this document yet", op.label())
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
    /// Clears the contents of a range; one undo step.
    /// Clears every range as one undo step (where the backend allows).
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
    fn column_stats(&mut self, col: Col);
    /// Count/sum/min/max over all `ranges` (answered by `Summary`); replaces a pending one.
    fn selection_summary(&mut self, ranges: &[CellRange]);
    /// Builds clipboard TSV for the selection in the background (answered by `Copied`).
    fn copy(&mut self, sel: &Selection);
    fn save(&mut self, path: &Path, kind: SaveKind);
    /// Ctrl+Arrow target (Excel data-edge semantics).
    fn data_edge(&self, from: Cursor, key: NavKey) -> Cursor;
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
    /// The most important running job, if any (shown with a progress bar and Cancel).
    fn job_status(&self) -> Option<JobStatus>;
    fn cancel_jobs(&mut self);
    fn poll(&mut self) -> Vec<HostEvent>;
}

/// One undoable cell change at a SOURCE row (survives sort/filter).
#[derive(Clone, Debug)]
struct CellChange {
    src: u64,
    col: Col,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum JobKind {
    View,
    Search,
    Stats(Col),
    Summary,
    Copy,
    Save,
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
    Text(String),
    Saved(PathBuf),
}

struct Running {
    kind: JobKind,
    handle: JobHandle<JobOut>,
    /// The host's `edit_seq` when the job started: a save only marks the document clean if
    /// nothing changed since its own start (concurrent saves each keep their own).
    seq: u64,
}

/// Search hits reported at most (the find bar shows "10,000+").
pub const DEMO_SEARCH_LIMIT: usize = 10_000;
/// Undo steps kept.
const UNDO_LIMIT: usize = 1000;
/// Largest paste the demo accepts, in cells.
const PASTE_LIMIT: usize = 1_000_000;

/// `DocumentHost` over the procedural `DemoModel` (`vastgrid --demo [ROWS] [COLS]`).
pub struct DemoHost {
    model: Arc<DemoModel>,
    rows: u64,
    cols: Col,
    notify: Arc<dyn Notifier>,
    undo: Vec<Vec<CellChange>>,
    redo: Vec<Vec<CellChange>>,
    dirty: bool,
    /// Bumped by every edit, undo and redo.
    edit_seq: u64,
    jobs: Vec<Running>,
}

impl DemoHost {
    pub fn new(rows: u64, cols: Col, notify: Arc<dyn Notifier>) -> Self {
        DemoHost {
            model: Arc::new(DemoModel::new(rows, cols)),
            rows,
            cols,
            notify,
            undo: Vec::new(),
            redo: Vec::new(),
            dirty: false,
            edit_seq: 0,
            jobs: Vec::new(),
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
        for j in self.jobs.iter().filter(|j| same_slot(j.kind, kind)) {
            j.handle.cancel();
        }
        let handle = JobHandle::spawn(kind.label(), self.notify.clone(), f);
        self.jobs.push(Running {
            kind,
            handle,
            seq: self.edit_seq,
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
        self.undo.push(changes);
        if self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.touched();
    }

    fn change(&self, view_row: u64, col: Col, after: Option<String>) -> CellChange {
        let src = self.model.source_row(view_row);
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
        let Some(changes) = self.undo.pop() else {
            return false;
        };
        for ch in changes.iter().rev() {
            self.model
                .restore_at_source(ch.src, ch.col, ch.before.as_deref());
        }
        self.redo.push(changes);
        self.touched();
        true
    }

    fn redo(&mut self) -> bool {
        let Some(changes) = self.redo.pop() else {
            return false;
        };
        for ch in &changes {
            self.model
                .restore_at_source(ch.src, ch.col, ch.after.as_deref());
        }
        self.undo.push(changes);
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
        let cells = sel.range().rows().saturating_mul(sel.range().cols() as u64);
        if cells > 10_000_000 {
            self.jobs.push(Running {
                seq: self.edit_seq,
                kind: JobKind::Copy,
                handle: JobHandle::spawn("copy", self.notify.clone(), move |_| {
                    Err(CoreError::Unsupported(format!(
                        "copying {} cells is not supported",
                        crate::fmt::group_digits(cells)
                    )))
                }),
            });
            return;
        }
        self.spawn(JobKind::Copy, move |ctl| {
            ctl.check()?;
            Ok(JobOut::Text(selection_to_tsv(&*m, &sel)))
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

    fn data_edge(&self, from: Cursor, key: NavKey) -> Cursor {
        self.model.data_edge(from, key)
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
        for j in &self.jobs {
            j.handle.cancel();
        }
    }

    fn poll(&mut self) -> Vec<HostEvent> {
        let mut events = Vec::new();
        let mut i = 0;
        while i < self.jobs.len() {
            match self.jobs[i].handle.try_take() {
                None => i += 1,
                Some(result) => {
                    let job = self.jobs.swap_remove(i);
                    match result {
                        Ok(JobOut::View) => events.push(HostEvent::ViewChanged),
                        Ok(JobOut::Hits(hits)) => {
                            events.push(HostEvent::SearchHits { hits, done: true })
                        }
                        Ok(JobOut::Stats(stats)) => {
                            if let JobKind::Stats(col) = job.kind {
                                events.push(HostEvent::Stats { col, stats });
                            }
                        }
                        Ok(JobOut::Summary(s)) => events.push(HostEvent::Summary(s)),
                        Ok(JobOut::Text(t)) => events.push(HostEvent::Copied(t)),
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
    use std::collections::HashMap;
    use vg_core::SheetId;
    use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

    /// Wraps a `vg_doc::Document` (first sheet only in v1).
    pub struct DocHost {
        doc: Document,
        sheet: SheetId,
        jobs: HashMap<JobId, (JobKind, f32)>,
        view_active: bool,
        indexing: Option<f32>,
        notify: Arc<dyn Notifier>,
        copy_job: Option<JobHandle<String>>,
        /// Outstanding per-range summary jobs and the merged result so far.
        summary_parts: (usize, Option<RangeSummary>),
    }

    impl DocHost {
        /// Opens `path` (CSV/TSV return immediately and keep indexing in the background).
        pub fn open(path: &Path, notify: Arc<dyn Notifier>) -> Result<Self, String> {
            let doc = Document::open(path, notify.clone()).map_err(|e| e.to_string())?;
            let sheet = SheetId(0);
            Ok(DocHost {
                doc,
                sheet,
                jobs: HashMap::new(),
                view_active: false,
                indexing: None,
                notify,
                copy_job: None,
                summary_parts: (0, None),
            })
        }

        fn track(&mut self, id: JobId, kind: JobKind) {
            self.jobs.insert(id, (kind, 0.0));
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
            self.doc.undo()
        }
        fn redo(&mut self) -> bool {
            self.doc.redo()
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
            let id = self.doc.search(self.sheet, q);
            self.track(id, JobKind::Search);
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
            // vg-doc has no copy job: build the TSV on a background thread.
            let grid = self.grid();
            let sel = sel.clone();
            if let Some(j) = &self.copy_job {
                j.cancel();
            }
            self.copy_job = Some(JobHandle::spawn("copy", self.notify.clone(), move |_| {
                Ok(selection_to_tsv(&*grid, &sel))
            }));
        }
        fn save(&mut self, path: &Path, kind: SaveKind) {
            let format = match kind {
                SaveKind::Csv => SaveFormat::Csv {
                    delimiter: b',',
                    bom: false,
                },
                SaveKind::Xlsx => SaveFormat::Xlsx,
            };
            let id = self.doc.save(path, format, SaveScope::WholeSheet);
            self.track(id, JobKind::Save);
        }
        fn data_edge(&self, from: Cursor, key: NavKey) -> Cursor {
            let s = self.grid().shape();
            let last = Cursor::new(s.rows.saturating_sub(1), s.cols.saturating_sub(1));
            match key {
                NavKey::CtrlUp => Cursor::new(0, from.col),
                NavKey::CtrlDown => Cursor::new(last.row, from.col),
                NavKey::CtrlLeft => Cursor::new(from.row, 0),
                NavKey::CtrlRight => Cursor::new(from.row, last.col),
                _ => from,
            }
        }
        fn job_status(&self) -> Option<JobStatus> {
            if let Some(f) = self.indexing {
                return Some(JobStatus {
                    label: "Indexing",
                    fraction: Some(f),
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
            for id in self.jobs.keys() {
                self.doc.cancel(*id);
            }
        }
        fn poll(&mut self) -> Vec<HostEvent> {
            let mut out = Vec::new();
            if let Some(r) = self.copy_job.as_ref().and_then(|j| j.try_take()) {
                self.copy_job = None;
                match r {
                    Ok(t) => out.push(HostEvent::Copied(t)),
                    Err(CoreError::Cancelled) => {}
                    Err(e) => out.push(HostEvent::Error(format!("Copy failed: {e}"))),
                }
            }
            for ev in self.doc.poll() {
                match ev {
                    DocEvent::IndexProgress { fraction, .. } => {
                        self.indexing = (fraction < 1.0).then_some(fraction);
                        out.push(HostEvent::IndexProgress(fraction));
                    }
                    DocEvent::RowsGrown(_) | DocEvent::Invalidated(_) => {}
                    DocEvent::JobProgress { id, fraction } => {
                        if let Some(j) = self.jobs.get_mut(&id) {
                            j.1 = fraction;
                        }
                    }
                    DocEvent::SearchHits { id, hits } => {
                        if self.jobs.get(&id).is_some_and(|j| j.0 == JobKind::Search) {
                            out.push(HostEvent::SearchHits { hits, done: false })
                        }
                    }
                    DocEvent::JobDone { id, result } => {
                        let kind = self.jobs.remove(&id).map(|j| j.0);
                        match result {
                            // vg-doc also ends a search with `ViewChanged`; only sort/filter jobs
                            // move rows.
                            JobResult::ViewChanged if kind == Some(JobKind::View) => {
                                self.view_active = true;
                                out.push(HostEvent::ViewChanged);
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
                            JobResult::Saved(p) => out.push(HostEvent::Saved(p)),
                            JobResult::Failed(msg) => {
                                self.summary_part_lost(kind);
                                out.push(HostEvent::Error(msg));
                            }
                            JobResult::Cancelled => self.summary_part_lost(kind),
                        }
                        if kind == Some(JobKind::Search) {
                            out.push(HostEvent::SearchHits {
                                hits: Vec::new(),
                                done: true,
                            });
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
                if h.jobs.is_empty() && h.indexing.is_none() && h.copy_job.is_none() {
                    // One more poll picks up anything emitted after the last job finished.
                    all.extend(h.poll());
                    return all;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!("jobs did not finish: {all:?}");
        }

        fn open_csv(name: &str, body: &str) -> (tempfile::TempDir, DocHost) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            let mut h = DocHost::open(&path, Arc::new(NoopNotifier)).unwrap();
            wait(&mut h);
            (dir, h)
        }

        fn find_row(h: &DocHost, col: Col, text: &str) -> Option<u64> {
            let g = h.grid();
            (0..g.shape().rows).find(|&r| g.edit_text(r, col) == text)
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
        assert!(ev
            .iter()
            .any(|e| matches!(e, HostEvent::SearchHits { hits, done: true } if hits.len() == 1)));
        assert!(ev
            .iter()
            .any(|e| matches!(e, HostEvent::Stats { col: 0, .. })));
        assert!(ev
            .iter()
            .any(|e| matches!(e, HostEvent::Summary(s) if s.sum == 3.75)));
        assert!(ev.contains(&HostEvent::Copied("row 1 col 3\r\n".into())));
        assert_eq!(
            h.data_edge(Cursor::new(1, 0), NavKey::CtrlDown),
            Cursor::new(10, 0)
        );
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
}
