//! Find & Replace (Excel's dialog) over one sheet or the whole workbook.
//!
//! Patterns are [`vg_query::FindPattern`]s: Excel wildcards are always active (`*`, `?`, and
//! `~*` `~?` `~~` escapes), matching is case-insensitive unless `match_case`, and without
//! `entire_cell` the pattern may match anywhere in a cell. Blank cells are never found, and an
//! empty pattern finds nothing (Excel's "replace blanks" trick is not supported).
//!
//! What a cell is compared with ([`LookIn`]):
//! - `Values`: the text the grid displays (number formats applied, computed formula values),
//!   the same logic as `GridModel::fetch`. Cells of filled formula columns (virtual formula
//!   blocks) are evaluated in small time-boxed batches under the formula engine lock.
//! - `Formulas`: what the formula bar shows (`GridModel::edit_text`): `=` + formula text for
//!   formula cells (block cells: the block's formula shifted to the row), otherwise the typed
//!   input of an edited cell or the source cell's text (numbers in General format).
//!
//! Jobs and coordinates: every search is a background job (chunks of at most 64K rows, cell
//! reads spread over a few threads, cancellable between chunks). Hits are VIEW coordinates of
//! the view as it was when the job started; rows hidden by a filter are not searched. Hits come
//! in search order: sheets in workbook order (hidden sheets are skipped in Workbook scope), then
//! row-major, or column-major with `by_columns`. While a CSV is still being indexed (identity
//! view), the job searches the rows that exist and keeps polling for more until the file is
//! fully indexed.
//!
//! Delivery: [`Document::find_hits`] is the authoritative, append-only hit list of a job (in
//! search order) and [`Document::find_status`] its state. `DocEvent::SearchHits` events carry
//! exactly the same hits in the same order, without the sheet; for Workbook scope the k-th hit
//! of all `SearchHits` events of a job is `find_hits(id, 0)[k]`. Hits of a sorted view (and all
//! hits of a by-columns search) are published per sheet once that sheet has been searched,
//! because their order is only known then; otherwise they stream as they are found. The
//! notifier is woken at most ~30 times per second. Jobs finish with `JobDone { ViewChanged }`
//! (also when nothing matched). A find supersedes the previous find (find_all/find_next);
//! replace_all supersedes the previous replace_all. At most [`MAX_FIND_HITS`] hits are kept
//! (`FindStatus::truncated`).
//!
//! Replace (Excel's Replace always looks in formulas, whatever `look_in` says): each matched
//! span is replaced (with entire-cell matching the whole content), the replacement is taken
//! literally, and the new text is re-entered with Excel entry rules (`=...` becomes a formula,
//! numbers re-parse, an empty result clears the cell). A result that is not a valid formula is
//! never stored: `replace_one` returns `DocError::Parse` and leaves the cell alone,
//! `replace_all` skips the cell and counts it in `FindStatus::skipped`. Cells of filled formula
//! columns cannot be replaced (they are virtual): `replace_one` returns
//! `DocError::Unsupported`, `replace_all` skips and counts them. `replace_all` scans in the
//! background and applies every replacement as ONE undo step on the UI thread; a cell edited
//! after the scan saw it is re-checked and skipped if its content changed. More than
//! [`MAX_CELL_OP`] replacements fail the job with a message and change nothing. Like find,
//! replace only touches rows of the current view.
//!
//! Memory: only the two newest jobs keep their hit lists; older finished jobs and superseded or
//! cancelled jobs free them (`find_hits` returns nothing for them) but keep their counts in
//! `find_status`. Formula-block evaluation and the initial recalculation hold the engine lock
//! for a few milliseconds at a time and pause in between, so the grid keeps rendering.
//!
//! Limitations: the view (sort/filter) is captured when a job starts, so hits refer to that
//! view; a backwards `find_next` on a file that is still being indexed (unsorted, unfiltered
//! sheet) waits until indexing has finished, because the last rows are searched first; a
//! filtered/sorted view of a file that is still loading is searched as it is (only an
//! unfiltered, unsorted sheet follows the growing file). By-columns searches and searches over
//! a sorted view read the whole sheet before reporting (no early exit for `find_next`).
use crate::backend::Backend;
use crate::grid::{display, plain_text, style_code};
use crate::overlay::{CellEdit, LogicalTable};
use crate::shared::{Block, DocShared, Sheet};
use crate::undo::{Change, Command};
use crate::{
    poisoned, DocError, DocEvent, Document, ExtJob, ExtOutcome, JobId, JobResult, Kind, Work,
    MAX_CELL_OP,
};
use std::collections::BTreeMap;
use std::ops::{Bound, ControlFlow, Range, RangeBounds};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellRange, CellRef, Col, CoreError, DateSystem, Raw, Row, RowMap, SheetId, StyleSheet,
    TableSource, Value,
};
use vg_numfmt::Entry;
use vg_query::FindPattern;

/// Most hits one find job keeps (further hits are dropped and the status says `truncated`).
pub const MAX_FIND_HITS: usize = MAX_CELL_OP as usize;

const WAKE_EVERY: Duration = Duration::from_millis(33);
const GROW_POLL: Duration = Duration::from_millis(15);
const MAX_CHUNK_ROWS: u64 = 1 << 16;
/// Retained finished jobs per document (for `find_status`).
const KEEP_JOBS: usize = 8;
/// Newest jobs whose full hit lists are kept (older finished jobs keep only their counts).
const KEEP_HITS: usize = 2;
/// Engine-lock batch length for evaluating formula-block cells, and the pause after each
/// batch so the grid's `try_lock` and UI-thread callers get the lock in between.
const EVAL_BATCH: Duration = Duration::from_millis(2);
const EVAL_YIELD: Duration = Duration::from_millis(3);

/// What Find compares the pattern with (Excel's "Look in").
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum LookIn {
    /// The text the grid displays (number formats applied, computed formula results).
    #[default]
    Values,
    /// The formula bar text: `=` + formula for formula cells, else the cell's input text.
    Formulas,
}

/// Where Find searches (Excel's "Within").
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FindScope {
    /// One sheet.
    Sheet(SheetId),
    /// Every visible sheet, in workbook order.
    Workbook,
}

/// A Find / Replace request (the options of Excel's dialog).
#[derive(Clone, Debug, PartialEq)]
pub struct FindQuery {
    /// Pattern with Excel wildcards (`*`, `?`, `~` escapes).
    pub text: String,
    /// Case-sensitive matching.
    pub match_case: bool,
    /// The pattern must match the whole cell content.
    pub entire_cell: bool,
    /// Displayed values or formulas (ignored by replace, which always looks in formulas).
    pub look_in: LookIn,
    /// One sheet or the whole workbook.
    pub scope: FindScope,
    /// Only search this range (VIEW coordinates, e.g. the selection). Sheet scope only;
    /// ignored for Workbook scope.
    pub within: Option<CellRange>,
    /// Search column by column (Excel's "By Columns") instead of row by row.
    pub by_columns: bool,
}

impl FindQuery {
    /// A query with Excel's default options (case-insensitive, part of cell, look in values,
    /// by rows, no range restriction).
    pub fn new(text: impl Into<String>, scope: FindScope) -> FindQuery {
        FindQuery {
            text: text.into(),
            match_case: false,
            entire_cell: false,
            look_in: LookIn::Values,
            scope,
            within: None,
            by_columns: false,
        }
    }

    /// The compiled pattern of this query.
    pub fn pattern(&self) -> FindPattern {
        FindPattern::new(&self.text, self.match_case, self.entire_cell)
    }
}

/// One found cell (VIEW coordinates of its sheet).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FindHit {
    /// Sheet of the cell.
    pub sheet: SheetId,
    /// View row.
    pub row: u64,
    /// Column.
    pub col: Col,
}

/// State of a find / replace job (see [`Document::find_status`]).
#[derive(Clone, Debug)]
pub struct FindStatus {
    /// The job is over (its `JobDone` has been or is about to be delivered).
    pub finished: bool,
    /// The job's result once finished.
    pub result: Option<JobResult>,
    /// Hits found so far (`find_hits(id, 0).len()` while the job still keeps its list).
    pub hits: usize,
    /// Cells changed by a replace.
    pub replaced: u64,
    /// Matching cells a replace could not change (formula-column cells, invalid formulas).
    pub skipped: u64,
    /// More than [`MAX_FIND_HITS`] hits: the list is incomplete.
    pub truncated: bool,
}

// ---------------------------------------------------------------- shared job state

/// A replace-all candidate found by the scan.
struct Cand {
    sheet: SheetId,
    row: Row,
    col: Col,
    old: OldEdit,
    pre: PreEdit,
}

/// The new content of a replaced cell, prepared by the background scan (entry parsing and
/// source reads happen there) so applying on the UI thread is O(1) per cell.
///
/// Mirrors `Document::make_edit`: the number format is resolved at apply time from the
/// overlay as it is then (cheap hash lookups).
#[derive(Clone, Debug)]
enum PreEdit {
    /// The replaced text is empty; whether the source cell underneath is empty.
    Clear { src_empty: bool },
    /// The new edit and, for numbers, the format Excel would auto-apply.
    Edit(CellEdit, Option<Arc<str>>),
}

#[derive(Default)]
pub(crate) struct FindShared {
    cancel: Cancel,
    /// Cancelled through the document (Document::cancel or superseded).
    cancelled: AtomicBool,
    hits: Mutex<Vec<FindHit>>,
    /// Hits found (kept when the list itself is released).
    hit_count: AtomicUsize,
    /// The hit list / candidates were freed (superseded, cancelled or too old).
    released: AtomicBool,
    /// Worker finished; its result.
    scanned: AtomicBool,
    scan: Mutex<Option<JobResult>>,
    /// Final result (set when the document reports JobDone).
    done: Mutex<Option<JobResult>>,
    cands: Mutex<Vec<Cand>>,
    replaced: AtomicU64,
    skipped: AtomicU64,
    truncated: AtomicBool,
    rows_done: AtomicU64,
    rows_total: AtomicU64,
    last_wake: Mutex<Option<Instant>>,
}

impl FindShared {
    /// Frees the hit list and replace candidates (counts stay for `find_status`).
    fn release(&self) {
        // Under the hits lock, so `publish` cannot add to a released list.
        if let Ok(mut h) = self.hits.lock() {
            self.released.store(true, Ordering::Release);
            *h = Vec::new();
        }
        if let Ok(mut c) = self.cands.lock() {
            *c = Vec::new();
        }
    }

    fn is_done(&self) -> bool {
        self.done.lock().map_or(true, |d| d.is_some())
    }

    fn set_done(&self, r: JobResult) {
        if let Ok(mut d) = self.done.lock() {
            if d.is_none() {
                *d = Some(r);
            }
        }
    }
}

/// Find jobs whose state `find_hits`/`find_status` can still report (newest last).
pub(crate) type FindJobs = Vec<(JobId, Arc<FindShared>)>;

impl Document {
    /// Remembers a job's state so `find_hits`/`find_status` work after it finished; keeps the
    /// last `KEEP_JOBS` jobs.
    fn register_find(&mut self, id: JobId, st: Arc<FindShared>) {
        if self.find_jobs.len() >= KEEP_JOBS {
            let drop_n = self.find_jobs.len() + 1 - KEEP_JOBS;
            self.find_jobs.drain(..drop_n);
        }
        self.find_jobs.push((id, st));
        // Only the newest jobs keep their (possibly millions of) hits.
        let old = self.find_jobs.len().saturating_sub(KEEP_HITS);
        for (_, st) in &self.find_jobs[..old] {
            if st.is_done() {
                st.release();
            }
        }
    }

    fn lookup_find(&self, id: JobId) -> Option<Arc<FindShared>> {
        self.find_jobs
            .iter()
            .find(|(j, _)| *j == id)
            .map(|(_, st)| st.clone())
    }
}

/// The `ExtJob` polled by the document on the UI thread.
struct FindJob {
    st: Arc<FindShared>,
    sent: usize,
    emit: bool,
    /// Replace all: the replacement is applied when the scan is done.
    replace: bool,
}

impl ExtJob for FindJob {
    fn poll(&mut self, id: JobId, out: &mut Vec<DocEvent>) -> Option<ExtOutcome> {
        if self.st.cancelled.load(Ordering::Acquire) {
            self.st.set_done(JobResult::Cancelled);
            return Some(ExtOutcome::Done(JobResult::Cancelled));
        }
        // Read before the hits so none published before the end are missed.
        let scanned = self.st.scanned.load(Ordering::Acquire);
        if self.emit {
            if let Ok(h) = self.st.hits.lock() {
                if h.len() > self.sent {
                    let hits = h[self.sent..]
                        .iter()
                        .map(|x| CellRef {
                            row: x.row,
                            col: x.col,
                        })
                        .collect();
                    self.sent = h.len();
                    out.push(DocEvent::SearchHits { id, hits });
                }
            }
        }
        if !scanned {
            return None;
        }
        let res = self
            .st
            .scan
            .lock()
            .ok()
            .and_then(|s| s.clone())
            .unwrap_or(JobResult::ViewChanged);
        if self.replace && matches!(res, JobResult::ViewChanged) {
            self.replace = false;
            let st = self.st.clone();
            return Some(ExtOutcome::Apply(Box::new(move |doc: &mut Document| {
                let r = doc.apply_replace(&st);
                st.set_done(r.clone());
                r
            })));
        }
        self.st.set_done(res.clone());
        Some(ExtOutcome::Done(res))
    }

    fn cancel(&self) {
        // The document reports JobDone Cancelled for this job whatever the worker did.
        self.st.cancel.cancel();
        self.st.cancelled.store(true, Ordering::Release);
        self.st.set_done(JobResult::Cancelled);
        self.st.release();
    }

    fn fraction(&self) -> Option<f32> {
        let done = self.st.rows_done.load(Ordering::Relaxed);
        let total = self.st.rows_total.load(Ordering::Relaxed).max(done).max(1);
        Some((done as f64 / total as f64) as f32)
    }
}

impl Drop for FindJob {
    fn drop(&mut self) {
        // The document dropped the job (finished, superseded or closed): stop the worker.
        self.st.cancel.cancel();
    }
}

// ---------------------------------------------------------------- cell text

/// How one cell reads for matching.
enum Txt<'s> {
    Skip,
    /// Text, and whether the cell is a virtual formula-block cell.
    Text(&'s str, bool),
    /// A block cell in Values mode: evaluate under the engine lock (number format code).
    Pending(Option<Arc<str>>),
}

struct CellCtx<'a> {
    data: &'a LogicalTable,
    blocks: &'a [Block],
    backend: &'a dyn Backend,
    styles: &'a StyleSheet,
    sys: DateSystem,
    /// The sheet is a CSV's: its numbers show the format the user gave them, as in the grid.
    csv: Option<crate::numbers::CsvRule>,
    look_in: LookIn,
    edits: bool,
    fmts: bool,
    /// Formula text reads with renamed table columns' current names (as the formula bar
    /// shows it); None when it reads as written.
    tables: Option<(Arc<crate::shared::TableText>, vg_formula::ParseCtx)>,
}

impl<'a> CellCtx<'a> {
    fn block(&self, r: Row, c: Col) -> Option<&'a Block> {
        if self.blocks.is_empty() {
            return None;
        }
        self.blocks
            .iter()
            .rev()
            .find(|b| b.range.contains(CellRef { row: r, col: c }))
    }

    /// `buf` (`=` + formula text of logical cell (r, c)) as the formula bar shows it.
    fn shown(&self, r: Row, c: Col, buf: &mut String) {
        if let Some((tt, ctx)) = &self.tables {
            if let Some(t) = tt.rewrite(&buf[1..], ctx, CellRef { row: r, col: c }) {
                buf.truncate(1);
                buf.push_str(&t);
            }
        }
    }

    fn show<'s>(&self, v: &Value, code: Option<&str>, buf: &'s mut String) -> Txt<'s> {
        let (t, _, _) = display(v, code, self.backend, self.sys);
        if t.is_empty() {
            return Txt::Skip;
        }
        *buf = t;
        Txt::Text(buf, false)
    }

    /// Text of logical cell (r, c) whose overlaid raw value is `raw`.
    fn text<'s>(&self, r: Row, c: Col, raw: &'s Raw<'_>, buf: &'s mut String) -> Txt<'s> {
        let edit = if self.edits {
            self.data.edit(r, c)
        } else {
            None
        };
        match self.look_in {
            LookIn::Formulas => {
                if let Some(e) = edit {
                    if e.input.is_empty() {
                        return Txt::Skip;
                    }
                    buf.clear();
                    buf.push_str(&e.input);
                    if e.formula {
                        self.shown(r, c, buf);
                    }
                    return Txt::Text(buf, false);
                }
                // Excel's Formulas look-in does not find spilled values (and replacing one
                // would type over the spill).
                if self.edits && self.data.is_spilled(r, c) {
                    return Txt::Skip;
                }
                if let Some(b) = self.block(r, c) {
                    let shifted = self.backend.shift_formula(
                        &b.anchor,
                        r as i64 - b.range.r0 as i64,
                        c as i64 - b.range.c0 as i64,
                    );
                    buf.clear();
                    buf.push('=');
                    match &shifted {
                        Ok(f) => buf.push_str(f),
                        Err(_) => buf.push_str(&b.anchor),
                    }
                    self.shown(r, c, buf);
                    return Txt::Text(buf, true);
                }
                if let Some(f) = self.data.formula(r, c) {
                    let mut s = String::with_capacity(f.len() + 1);
                    s.push('=');
                    s.push_str(&f);
                    *buf = s;
                    self.shown(r, c, buf);
                    return Txt::Text(buf, false);
                }
                match raw {
                    Raw::Empty => Txt::Skip,
                    Raw::Text(s) if s.is_empty() => Txt::Skip,
                    Raw::Text(s) => Txt::Text(s, false),
                    Raw::Number(n) => {
                        *buf = self
                            .backend
                            .format(&Value::Number(*n), "General", self.sys)
                            .text;
                        Txt::Text(buf, false)
                    }
                    other => {
                        *buf = plain_text(&other.to_value());
                        Txt::Text(buf, false)
                    }
                }
            }
            LookIn::Values => {
                let block = match edit {
                    Some(_) => None,
                    None => self.block(r, c),
                };
                let is_formula = match edit {
                    Some(e) => e.formula,
                    None => block.is_some(),
                };
                let code: Option<Arc<str>> = if self.fmts {
                    self.data.fmt_override(r, c).cloned()
                } else {
                    None
                }
                .or_else(|| style_code(self.styles, self.backend, self.data.style(r, c)));
                if is_formula {
                    return match edit {
                        Some(e) => self.show(&e.value, code.as_deref(), buf),
                        None => Txt::Pending(code),
                    };
                }
                match raw {
                    Raw::Empty => Txt::Skip,
                    Raw::Text(s) if code.is_none() => {
                        if s.is_empty() {
                            Txt::Skip
                        } else {
                            Txt::Text(s, false)
                        }
                    }
                    Raw::Text(s) => {
                        let n = self.csv.and_then(|rule| rule.cell(self.data, r, c, s));
                        let v = n.map_or_else(|| raw.to_value(), |n| Value::Number(n.0));
                        self.show(&v, code.as_deref(), buf)
                    }
                    other => self.show(&other.to_value(), code.as_deref(), buf),
                }
            }
        }
    }
}

// ---------------------------------------------------------------- scanner (worker side)

type Key = (u64, u64);

#[derive(Clone, Debug)]
struct Hit {
    pos: u64,
    col: Col,
    row: Row,
    virt: bool,
    /// Replace all: what the cell becomes.
    repl: Option<Box<Repl>>,
}

/// The cell's edit (input, is formula) when scanned; re-checked when applying.
type OldEdit = Option<(Arc<str>, bool)>;

/// A replacement computed by the replace-all scan.
#[derive(Clone, Debug)]
struct Repl {
    old: OldEdit,
    pre: PreEdit,
}

enum PosMap {
    /// View row == logical row.
    Same,
    /// View rows of the unit's logical rows, in order.
    List(Vec<u64>),
    /// Look the row up in the view (None = filtered out).
    View,
}

struct Unit {
    rows: Range<Row>,
    map: PosMap,
}

struct Pending {
    hit: Hit,
    code: Option<Arc<str>>,
}

enum Stop {
    Cancelled,
    Failed(String),
}

impl From<CoreError> for Stop {
    fn from(e: CoreError) -> Stop {
        match e {
            CoreError::Cancelled => Stop::Cancelled,
            e => Stop::Failed(e.to_string()),
        }
    }
}

/// One sheet of the scope, with the view captured when the job started.
struct Plan {
    id: SheetId,
    sheet: Arc<Sheet>,
    /// None = identity over the live (possibly growing) row count.
    view: Option<RowMap>,
    /// View order equals source order (identity or a plain filter).
    monotone: bool,
}

enum Task {
    All,
    Next {
        from: (SheetId, u64, Col),
        forward: bool,
    },
    Replace(String),
}

type Sink<'a> = dyn FnMut(Vec<Hit>) -> ControlFlow<()> + 'a;

struct Scanner {
    shared: Arc<DocShared>,
    st: Arc<FindShared>,
    pat: FindPattern,
    look_in: LookIn,
    within: Option<CellRange>,
    by_columns: bool,
    plans: Vec<Plan>,
    threads: usize,
    replacement: Option<String>,
}

fn split_units(units: Vec<Unit>, piece: u64) -> Vec<Unit> {
    let mut out = Vec::new();
    for u in units {
        let n = u.rows.end - u.rows.start;
        if n <= piece {
            out.push(u);
            continue;
        }
        let mut start = u.rows.start;
        let by_view = matches!(u.map, PosMap::View);
        let mut list = match u.map {
            PosMap::List(v) => Some(v),
            _ => None,
        };
        while start < u.rows.end {
            let end = (start + piece).min(u.rows.end);
            let map = match &mut list {
                Some(v) => {
                    let rest = v.split_off((end - start) as usize);
                    PosMap::List(std::mem::replace(v, rest))
                }
                None if by_view => PosMap::View,
                None => PosMap::Same,
            };
            out.push(Unit {
                rows: start..end,
                map,
            });
            start = end;
        }
    }
    out
}

impl Scanner {
    fn check(&self) -> Result<(), Stop> {
        if self.st.cancel.is_cancelled() {
            Err(Stop::Cancelled)
        } else {
            Ok(())
        }
    }

    fn key(&self, h: &Hit) -> Key {
        self.key_of(h.pos, h.col)
    }

    fn key_of(&self, pos: u64, col: Col) -> Key {
        if self.by_columns {
            (col as u64, pos)
        } else {
            (pos, col as u64)
        }
    }

    /// Searchable by walking view rows in order (identity view, or a bounded selection).
    fn walkable(&self, plan: &Plan) -> bool {
        plan.view.is_none() || self.within.is_some()
    }

    fn chunk_rows(&self, cols: usize) -> u64 {
        (1_000_000 / cols.max(1) as u64).clamp(256, MAX_CHUNK_ROWS)
    }

    fn view_len(plan: &Plan, data: &LogicalTable) -> u64 {
        plan.view.as_ref().map_or_else(|| data.rows(), |v| v.len())
    }

    fn cols(&self, data: &LogicalTable) -> Range<Col> {
        let n = data.cols();
        match self.within {
            Some(w) => w.c0.min(n)..w.c1.saturating_add(1).min(n),
            None => 0..n,
        }
    }

    fn progress(&self, rows: u64) {
        self.st.rows_done.fetch_add(rows, Ordering::Relaxed);
    }

    fn wake(&self, force: bool) {
        let now = Instant::now();
        let due = self.st.last_wake.lock().map(|mut l| {
            let due = force || l.is_none_or(|t| now.duration_since(t) >= WAKE_EVERY);
            if due {
                *l = Some(now);
            }
            due
        });
        if due.unwrap_or(true) {
            self.shared.notify.wake();
        }
    }

    /// Appends hits to the job's list; false once the hit cap is reached.
    fn publish(&self, sheet: SheetId, hits: &[Hit]) -> bool {
        if hits.is_empty() {
            return true;
        }
        let complete = match self.st.hits.lock() {
            // Cancelled or superseded: the list was freed; the scan stops at its next check.
            Ok(_) if self.st.released.load(Ordering::Acquire) => return true,
            Ok(mut v) => {
                let room = MAX_FIND_HITS.saturating_sub(v.len());
                let take = hits.len().min(room);
                v.extend(hits[..take].iter().map(|h| FindHit {
                    sheet,
                    row: h.pos,
                    col: h.col,
                }));
                self.st.hit_count.store(v.len(), Ordering::Relaxed);
                take == hits.len()
            }
            Err(_) => false,
        };
        if !complete {
            self.st.truncated.store(true, Ordering::Relaxed);
        }
        self.wake(false);
        complete
    }

    /// Brings formula values up to date (as the save does) so Values mode sees results.
    fn recalc(&self) -> Result<(), Stop> {
        loop {
            self.check()?;
            let Ok(mut calc) = self.shared.calc.lock() else {
                return Ok(());
            };
            if !calc.any {
                return Ok(());
            }
            let p = self.shared.provider();
            if calc.f.recalc(&p, crate::calc::SLICE, &self.st.cancel) {
                self.shared.write_back(&mut calc, true);
                return Ok(());
            }
            drop(calc);
            // Let the grid and the UI thread take the engine lock between slices.
            std::thread::sleep(EVAL_YIELD);
        }
    }

    fn wait_loaded(&self, plan: &Plan) -> Result<(), Stop> {
        if plan.view.is_some() {
            return Ok(());
        }
        while !plan.sheet.data().src.info().done {
            self.check()?;
            std::thread::sleep(GROW_POLL);
        }
        Ok(())
    }

    /// Units covering view rows `range` (mapped views: runs of consecutive logical rows).
    fn units(&self, plan: &Plan, range: Range<u64>) -> Vec<Unit> {
        let Some(view) = &plan.view else {
            return vec![Unit {
                rows: range,
                map: PosMap::Same,
            }];
        };
        let mut pairs: Vec<(Row, u64)> = range.map(|p| (view.get(p), p)).collect();
        pairs.sort_unstable();
        let mut units: Vec<Unit> = Vec::new();
        for (r, p) in pairs {
            if let Some(u) = units.last_mut() {
                if u.rows.end == r {
                    u.rows.end += 1;
                    if let PosMap::List(v) = &mut u.map {
                        v.push(p);
                    }
                    continue;
                }
            }
            units.push(Unit {
                rows: r..r + 1,
                map: PosMap::List(vec![p]),
            });
        }
        units
    }

    fn scan_piece(
        &self,
        plan: &Plan,
        cc: &CellCtx<'_>,
        unit: &Unit,
        cols: &Range<Col>,
    ) -> vg_core::Result<(Vec<Hit>, Vec<Pending>)> {
        let mut hits = Vec::new();
        let mut pend = Vec::new();
        let mut buf = String::new();
        let within = self.within;
        let replacing = self.replacement.as_deref();
        cc.data
            .read(unit.rows.clone(), cols.clone(), &mut |r, cells| {
                let pos = match &unit.map {
                    PosMap::Same => Some(r),
                    PosMap::List(v) => v.get((r - unit.rows.start) as usize).copied(),
                    PosMap::View => plan.view.as_ref().and_then(|v| v.position(r)),
                };
                let Some(pos) = pos else { return };
                if within.is_some_and(|w| pos < w.r0 || pos > w.r1) {
                    return;
                }
                for (k, raw) in cells.iter().enumerate() {
                    let col = cols.start + k as Col;
                    match cc.text(r, col, raw, &mut buf) {
                        Txt::Skip => {}
                        Txt::Text(t, virt) => {
                            if !self.pat.is_match(t) {
                                continue;
                            }
                            let repl = match replacing {
                                Some(with) if !virt => self
                                    .pat
                                    .replace(t, with)
                                    .filter(|n| crate::text_too_long(n).is_none())
                                    .map(|n| {
                                        let edit = cc.data.edit(r, col);
                                        let old = edit.map(|e| (e.input.clone(), e.formula));
                                        let pre =
                                            self.pre_edit(cc.data, r, col, &n, edit.is_some());
                                        Box::new(Repl { old, pre })
                                    }),
                                _ => None,
                            };
                            hits.push(Hit {
                                pos,
                                col,
                                row: r,
                                virt,
                                repl,
                            });
                        }
                        Txt::Pending(code) => pend.push(Pending {
                            hit: Hit {
                                pos,
                                col,
                                row: r,
                                virt: true,
                                repl: None,
                            },
                            code,
                        }),
                    }
                }
            })?;
        Ok((hits, pend))
    }

    fn run_pieces(
        &self,
        plan: &Plan,
        cc: &CellCtx<'_>,
        pieces: &[Unit],
        cols: &Range<Col>,
    ) -> Result<(Vec<Hit>, Vec<Pending>), Stop> {
        let workers = self.threads.min(pieces.len());
        if workers <= 1 {
            let (mut hits, mut pend) = (Vec::new(), Vec::new());
            for u in pieces {
                self.check()?;
                let (h, p) = self.scan_piece(plan, cc, u, cols)?;
                hits.extend(h);
                pend.extend(p);
            }
            return Ok((hits, pend));
        }
        type PieceOut = Option<vg_core::Result<(Vec<Hit>, Vec<Pending>)>>;
        let next = AtomicUsize::new(0);
        let results: Vec<Mutex<PieceOut>> = pieces.iter().map(|_| Mutex::new(None)).collect();
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= pieces.len() || self.st.cancel.is_cancelled() {
                        break;
                    }
                    let r = self.scan_piece(plan, cc, &pieces[i], cols);
                    if let Ok(mut slot) = results[i].lock() {
                        *slot = Some(r);
                    }
                });
            }
        });
        self.check()?;
        let (mut hits, mut pend) = (Vec::new(), Vec::new());
        for r in results {
            let r = r
                .into_inner()
                .map_err(|_| Stop::Failed("find worker failed".into()))?;
            match r {
                Some(Ok((h, p))) => {
                    hits.extend(h);
                    pend.extend(p);
                }
                Some(Err(e)) => return Err(e.into()),
                None => return Err(Stop::Cancelled),
            }
        }
        Ok((hits, pend))
    }

    /// Evaluates formula-block cells (Values mode) in short batches under the engine lock.
    fn eval_pending(
        &self,
        sheet: SheetId,
        cc: &CellCtx<'_>,
        pend: Vec<Pending>,
        hits: &mut Vec<Hit>,
    ) -> Result<(), Stop> {
        let mut i = 0;
        while i < pend.len() {
            self.check()?;
            let mut vals = Vec::new();
            {
                let Ok(mut calc) = self.shared.calc.lock() else {
                    return Err(Stop::Failed(poisoned().to_string()));
                };
                let p = self.shared.provider();
                let t0 = Instant::now();
                while i < pend.len() {
                    let h = &pend[i].hit;
                    let at = CellRef {
                        row: h.row,
                        col: h.col,
                    };
                    vals.push((i, calc.f.ensure(&p, sheet, at)));
                    i += 1;
                    if t0.elapsed() >= EVAL_BATCH {
                        break;
                    }
                }
            }
            if i < pend.len() {
                // Back off so the grid's try_lock (and UI-thread lock() callers) get through.
                std::thread::sleep(EVAL_YIELD);
            }
            for (k, v) in vals {
                let (t, _, _) = display(&v, pend[k].code.as_deref(), cc.backend, cc.sys);
                if self.pat.is_match(&t) {
                    hits.push(pend[k].hit.clone());
                }
            }
        }
        Ok(())
    }

    /// Searches `units` of a sheet; hits sorted row-major by view position.
    fn scan_units(&self, plan: &Plan, units: Vec<Unit>) -> Result<Vec<Hit>, Stop> {
        self.check()?;
        let (data, blocks) = match plan.sheet.state.read() {
            Ok(st) => (st.data.clone(), st.blocks.clone()),
            Err(_) => return Err(Stop::Failed(poisoned().to_string())),
        };
        let cols = self.cols(&data);
        if cols.is_empty() || units.is_empty() {
            return Ok(Vec::new());
        }
        let styles = self.shared.style_sheet();
        let cc = CellCtx {
            data: &data,
            blocks: &blocks,
            backend: &*self.shared.backend,
            styles: &styles,
            sys: self.shared.date_system(),
            csv: self.shared.csv_rule(),
            look_in: self.look_in,
            edits: data.has_cell_edits(),
            fmts: !(data.overlay.fmt.is_empty() && data.overlay.col_fmt.is_empty()),
            tables: if self.look_in == LookIn::Formulas {
                self.shared.table_text_of(plan.sheet.id)
            } else {
                None
            },
        };
        let piece = (self.chunk_rows(cols.len()) / (self.threads as u64 * 2)).max(64);
        let pieces = split_units(units, piece);
        let (mut hits, pending) = self.run_pieces(plan, &cc, &pieces, &cols)?;
        if !pending.is_empty() {
            self.eval_pending(plan.id, &cc, pending, &mut hits)?;
        }
        hits.sort_unstable_by_key(|h| (h.pos, h.col));
        Ok(hits)
    }

    /// Walks view rows `start..end` (end None = to the end, following a growing file) in
    /// chunks, forwards or backwards, handing each chunk's hits (row-major) to `f`.
    fn walk(
        &self,
        plan: &Plan,
        start: u64,
        end: Option<u64>,
        rev: bool,
        f: &mut Sink<'_>,
    ) -> Result<(), Stop> {
        let (lo, hi) = match self.within {
            Some(w) => (
                start.max(w.r0),
                Some(end.map_or(w.r1.saturating_add(1), |e| e.min(w.r1.saturating_add(1)))),
            ),
            None => (start, end),
        };
        if rev {
            self.wait_loaded(plan)?;
            let data = plan.sheet.data();
            let n = Self::view_len(plan, &data);
            let cr = self.chunk_rows(data.cols() as usize);
            let mut top = hi.map_or(n, |h| h.min(n));
            self.st
                .rows_total
                .fetch_add(top.saturating_sub(lo), Ordering::Relaxed);
            while top > lo {
                let bot = top.saturating_sub(cr).max(lo);
                let hits = self.scan_units(plan, self.units(plan, bot..top))?;
                self.progress(top - bot);
                if f(hits).is_break() {
                    return Ok(());
                }
                top = bot;
            }
            return Ok(());
        }
        let mut next = lo;
        let mut known = 0;
        loop {
            self.check()?;
            let data = plan.sheet.data();
            // Read before the row count: once exact, the count read after it is final.
            let exact = data.src.info().done;
            let n = Self::view_len(plan, &data);
            if n > known {
                self.st.rows_total.fetch_add(n - known, Ordering::Relaxed);
                known = n;
            }
            let lim = hi.map_or(n, |h| h.min(n));
            if next < lim {
                let top = (next + self.chunk_rows(data.cols() as usize)).min(lim);
                let hits = self.scan_units(plan, self.units(plan, next..top))?;
                self.progress(top - next);
                if f(hits).is_break() {
                    return Ok(());
                }
                next = top;
                continue;
            }
            if exact || plan.view.is_some() || hi.is_some_and(|h| next >= h) {
                return Ok(());
            }
            std::thread::sleep(GROW_POLL);
        }
    }

    /// Reads a mapped view's rows in source order (sequential IO), mapping hits to the view.
    fn source_scan(&self, plan: &Plan, f: &mut Sink<'_>) -> Result<(), Stop> {
        if plan.view.is_none() {
            return self.walk(plan, 0, None, false, f);
        }
        let data = plan.sheet.data();
        let total = data.rows();
        self.st.rows_total.fetch_add(total, Ordering::Relaxed);
        let cr = self.chunk_rows(data.cols() as usize);
        let mut next = 0;
        while next < total {
            let top = (next + cr).min(total);
            let hits = self.scan_units(
                plan,
                vec![Unit {
                    rows: next..top,
                    map: PosMap::View,
                }],
            )?;
            self.progress(top - next);
            if f(hits).is_break() {
                return Ok(());
            }
            next = top;
        }
        Ok(())
    }

    fn scan_sheet(&self, plan: &Plan, f: &mut Sink<'_>) -> Result<(), Stop> {
        if self.walkable(plan) {
            self.walk(plan, 0, None, false, f)
        } else {
            self.source_scan(plan, f)
        }
    }

    fn run_all(&self) -> Result<(), Stop> {
        for plan in &self.plans {
            let stream = !self.by_columns && (self.walkable(plan) || plan.monotone);
            let mut buf: Vec<Hit> = Vec::new();
            let mut full = false;
            self.scan_sheet(plan, &mut |hits| {
                if stream {
                    if !self.publish(plan.id, &hits) {
                        full = true;
                        return ControlFlow::Break(());
                    }
                } else {
                    buf.extend(hits);
                    if buf.len() > MAX_FIND_HITS {
                        full = true;
                        return ControlFlow::Break(());
                    }
                }
                ControlFlow::Continue(())
            })?;
            if !stream {
                buf.sort_unstable_by_key(|h| self.key(h));
                if !self.publish(plan.id, &buf) {
                    full = true;
                }
            }
            if full {
                self.st.truncated.store(true, Ordering::Relaxed);
                break;
            }
        }
        Ok(())
    }

    /// First (forward) or last hit of a sheet whose key lies within (lo, hi).
    fn extreme(
        &self,
        plan: &Plan,
        lo: Bound<Key>,
        hi: Bound<Key>,
        forward: bool,
    ) -> Result<Option<Hit>, Stop> {
        let ok = |k: Key| (lo, hi).contains(&k);
        let mut best: Option<Hit> = None;
        if !self.by_columns && self.walkable(plan) {
            let start = match lo {
                Bound::Included(k) | Bound::Excluded(k) => k.0,
                Bound::Unbounded => 0,
            };
            let end = match hi {
                Bound::Included(k) | Bound::Excluded(k) => Some(k.0.saturating_add(1)),
                Bound::Unbounded => None,
            };
            self.walk(plan, start, end, !forward, &mut |hits| {
                let found = if forward {
                    hits.iter().find(|h| ok(self.key(h)))
                } else {
                    hits.iter().rev().find(|h| ok(self.key(h)))
                };
                match found {
                    Some(h) => {
                        best = Some(h.clone());
                        ControlFlow::Break(())
                    }
                    None => ControlFlow::Continue(()),
                }
            })?;
            return Ok(best);
        }
        self.scan_sheet(plan, &mut |hits| {
            for h in hits {
                let k = self.key(&h);
                if !ok(k) {
                    continue;
                }
                let better = match &best {
                    None => true,
                    Some(b) => {
                        if forward {
                            k < self.key(b)
                        } else {
                            k > self.key(b)
                        }
                    }
                };
                if better {
                    best = Some(h);
                }
            }
            ControlFlow::Continue(())
        })?;
        Ok(best)
    }

    fn run_next(&self, from: (SheetId, u64, Col), forward: bool) -> Result<(), Stop> {
        let n = self.plans.len();
        let fk = self.key_of(from.1, from.2);
        let all = (Bound::Unbounded, Bound::Unbounded);
        let mut segs: Vec<(usize, Bound<Key>, Bound<Key>)> = Vec::new();
        if forward {
            match self.plans.iter().position(|p| p.id >= from.0) {
                Some(i) if self.plans[i].id == from.0 => {
                    segs.push((i, Bound::Excluded(fk), Bound::Unbounded));
                    segs.extend((i + 1..n).chain(0..i).map(|j| (j, all.0, all.1)));
                    segs.push((i, Bound::Unbounded, Bound::Included(fk)));
                }
                Some(i) => segs.extend((i..n).chain(0..i).map(|j| (j, all.0, all.1))),
                None => segs.extend((0..n).map(|j| (j, all.0, all.1))),
            }
        } else {
            match self.plans.iter().rposition(|p| p.id <= from.0) {
                Some(j) if self.plans[j].id == from.0 => {
                    segs.push((j, Bound::Unbounded, Bound::Excluded(fk)));
                    segs.extend(
                        (0..j)
                            .rev()
                            .chain((j + 1..n).rev())
                            .map(|i| (i, all.0, all.1)),
                    );
                    segs.push((j, Bound::Included(fk), Bound::Unbounded));
                }
                Some(j) => segs.extend(
                    (0..=j)
                        .rev()
                        .chain((j + 1..n).rev())
                        .map(|i| (i, all.0, all.1)),
                ),
                None => segs.extend((0..n).rev().map(|i| (i, all.0, all.1))),
            }
        }
        for (i, lo, hi) in segs {
            let plan = &self.plans[i];
            if let Some(h) = self.extreme(plan, lo, hi, forward)? {
                self.publish(plan.id, &[h]);
                return Ok(());
            }
        }
        Ok(())
    }

    /// Prepares the edit for `input` typed into logical cell (r, c) (Excel entry rules), doing
    /// the parsing and any source read here, off the UI thread. `edited`: the cell has an
    /// overlay edit (otherwise it matched, so its source cell is not empty).
    fn pre_edit(&self, data: &LogicalTable, r: Row, c: Col, input: &str, edited: bool) -> PreEdit {
        if input.is_empty() {
            let src_empty =
                edited && (r >= data.src_rows() || data.src_value(r, c) == Value::Empty);
            return PreEdit::Clear { src_empty };
        }
        let (value, auto) = match self
            .shared
            .backend
            .parse_entry(input, self.shared.date_system())
        {
            Entry::Formula(f) => {
                let e = CellEdit {
                    input: format!("={f}").into(),
                    value: Value::Empty,
                    formula: true,
                    array: None,
                };
                return PreEdit::Edit(e, None);
            }
            Entry::Number(n, auto) => (Value::Number(n), auto.map(Arc::<str>::from)),
            Entry::Bool(b) => (Value::Bool(b), None),
            Entry::Error(e) => (Value::Error(e), None),
            Entry::Text(t) => (Value::Text(t.into()), None),
        };
        let e = CellEdit {
            input: input.into(),
            value,
            formula: false,
            array: None,
        };
        PreEdit::Edit(e, auto)
    }

    fn run_replace(&self) -> Result<(), Stop> {
        let mut cands: Vec<Cand> = Vec::new();
        let mut skipped = 0u64;
        let mut over = false;
        for plan in &self.plans {
            self.scan_sheet(plan, &mut |hits| {
                for h in hits {
                    if h.virt {
                        skipped += 1;
                        continue;
                    }
                    if let Some(rep) = h.repl {
                        let Repl { old, pre } = *rep;
                        cands.push(Cand {
                            sheet: plan.id,
                            row: h.row,
                            col: h.col,
                            old,
                            pre,
                        });
                    }
                }
                if cands.len() as u64 > MAX_CELL_OP {
                    over = true;
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            })?;
            if over {
                return Err(Stop::Failed(format!(
                    "Replace All would change more than {MAX_CELL_OP} cells; select a smaller \
                     range or make the search more specific"
                )));
            }
        }
        self.st.skipped.store(skipped, Ordering::Relaxed);
        if let Ok(mut c) = self.st.cands.lock() {
            *c = cands;
        }
        Ok(())
    }

    fn run(self, task: Task) {
        let r = std::panic::catch_unwind(AssertUnwindSafe(|| {
            if self.pat.is_empty() {
                return Ok(());
            }
            if self.look_in == LookIn::Values {
                self.recalc()?;
            }
            match &task {
                Task::All => self.run_all(),
                Task::Next { from, forward } => self.run_next(*from, *forward),
                Task::Replace(_) => self.run_replace(),
            }
        }));
        let result = match r {
            Ok(Ok(())) => JobResult::ViewChanged,
            Ok(Err(Stop::Cancelled)) => JobResult::Cancelled,
            Ok(Err(Stop::Failed(m))) => JobResult::Failed(m),
            Err(_) => JobResult::Failed("internal error while searching".into()),
        };
        if let Ok(mut s) = self.st.scan.lock() {
            *s = Some(result);
        }
        self.st.scanned.store(true, Ordering::Release);
        self.wake(true);
    }
}

fn worker_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .saturating_sub(1)
        .clamp(1, 8)
}

// ---------------------------------------------------------------- Document API

impl Document {
    /// Finds every match of `q` (Excel's "Find All") in a background job.
    ///
    /// Hits stream as `DocEvent::SearchHits` (VIEW coordinates, search order) and are listed
    /// with their sheet by [`Document::find_hits`]; the job ends with `JobDone { ViewChanged }`.
    /// Supersedes a running find. See the module documentation for the exact semantics.
    pub fn find_all(&mut self, q: FindQuery) -> JobId {
        self.start_find(Kind::Find, q, Task::All)
    }

    /// Finds the first match strictly after (`forward`) or before `from` = (sheet, view row,
    /// column) in search order, wrapping around like Excel (across sheets in Workbook scope;
    /// `from` itself is found last). Delivers at most one hit (SearchHits + `find_hits`), then
    /// `JobDone { ViewChanged }`; no hit means no match.
    pub fn find_next(&mut self, q: FindQuery, from: (SheetId, u64, Col), forward: bool) -> JobId {
        self.start_find(Kind::Find, q, Task::Next { from, forward })
    }

    /// Replaces every match of `q` (looking in formulas) with `replacement` as ONE undo step.
    ///
    /// The scan runs in the background; the edits are applied (after re-checking each cell)
    /// when the document is polled, then `JobDone { ViewChanged }` is reported and
    /// `find_status(id).replaced` holds the number of changed cells. Fails without changing
    /// anything above [`MAX_CELL_OP`] replacements. Supersedes a running replace-all.
    pub fn replace_all(&mut self, q: FindQuery, replacement: &str) -> JobId {
        let q = FindQuery {
            look_in: LookIn::Formulas,
            ..q
        };
        self.start_find(Kind::Replace, q, Task::Replace(replacement.to_string()))
    }

    /// Hits of a find job from index `from` on (search order, VIEW coordinates). Empty for
    /// unknown ids; the hits of the last few jobs stay available after they finished.
    pub fn find_hits(&self, id: JobId, from: usize) -> Vec<FindHit> {
        self.lookup_find(id)
            .and_then(|st| {
                st.hits
                    .lock()
                    .ok()
                    .map(|h| h.iter().skip(from).copied().collect())
            })
            .unwrap_or_default()
    }

    /// State of a find / replace job (None for unknown or long-forgotten ids).
    pub fn find_status(&self, id: JobId) -> Option<FindStatus> {
        let st = self.lookup_find(id)?;
        let result = st.done.lock().ok().and_then(|d| d.clone());
        Some(FindStatus {
            finished: result.is_some(),
            result,
            hits: st.hit_count.load(Ordering::Relaxed),
            replaced: st.replaced.load(Ordering::Relaxed),
            skipped: st.skipped.load(Ordering::Relaxed),
            truncated: st.truncated.load(Ordering::Relaxed),
        })
    }

    /// Replaces the matches of `q` in the cell `at` = (sheet, view row, column) — Excel's
    /// "Replace" button — as one undo step. Looks in formulas; ignores `q.scope`/`q.within`.
    /// Returns Ok(false) when the cell does not match. Errors (and changes nothing) for a cell
    /// of a filled formula column or when the result is not a valid formula.
    pub fn replace_one(
        &mut self,
        q: &FindQuery,
        replacement: &str,
        at: (SheetId, u64, Col),
    ) -> Result<bool, DocError> {
        let (sheet, view_row, col) = at;
        let sh = self.sheet(sheet)?;
        let (data, blocks, r) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            let r = st.logical_row(view_row);
            (st.data.clone(), st.blocks.clone(), r)
        };
        let pat = q.pattern();
        let Some((text, virt)) = self.formulas_text(sheet, &data, &blocks, r, col) else {
            return Ok(false);
        };
        let Some(new_text) = pat.replace(&text, replacement) else {
            return Ok(false);
        };
        crate::check_cell_text(&new_text)?;
        // Excel: "You can't change part of an array."
        let scan = self.array_scan();
        crate::arrays::guard(&data, scan, &[r], col..=col)?;
        if virt {
            return Err(DocError::Unsupported(
                "cells of a filled formula column cannot be replaced one by one (undo the fill \
                 or edit its first cell)"
                    .into(),
            ));
        }
        let in_block = blocks
            .iter()
            .any(|b| b.range.contains(CellRef { row: r, col }));
        let (mut new, new_fmt) = self.make_edit(&data, (r, col), &new_text, in_block);
        if let Some(e) = new.as_mut().filter(|e| e.formula) {
            // A single-cell legacy array stays one (not a dynamic array) when its text changes.
            e.array = crate::arrays::array_at(&data, scan, (r, col));
            let at = CellRef { row: r, col };
            let mut calc = self.shared.calc.lock().map_err(|_| poisoned())?;
            match e.array {
                Some(a) => calc
                    .f
                    .set_formula_mode(sheet, at, &e.input[1..], a.mode(at)),
                None => calc.f.set_formula(sheet, at, &e.input[1..]),
            }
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
            appended: (data.overlay.appended, data.overlay.appended),
        };
        self.apply(&cmd, true);
        self.record(cmd);
        Ok(true)
    }

    /// Formula-bar text of logical cell (r, c) and whether it is a virtual block cell.
    fn formulas_text(
        &self,
        data_sheet: SheetId,
        data: &LogicalTable,
        blocks: &[Block],
        r: Row,
        c: Col,
    ) -> Option<(String, bool)> {
        let styles = self.shared.style_sheet();
        let cc = CellCtx {
            data,
            blocks,
            backend: &*self.shared.backend,
            styles: &styles,
            sys: self.shared.date_system(),
            csv: self.shared.csv_rule(),
            look_in: LookIn::Formulas,
            edits: true,
            fmts: true,
            tables: self.shared.table_text_of(data_sheet),
        };
        let mut out = None;
        let _ = data.read(r..r + 1, c..c + 1, &mut |_, cells| {
            let mut buf = String::new();
            if let Some(raw) = cells.first() {
                if let Txt::Text(t, virt) = cc.text(r, c, raw, &mut buf) {
                    out = Some((t.to_string(), virt));
                }
            }
        });
        out
    }

    /// Sheets searched by `q`, with their current views.
    fn find_plans(&self, q: &FindQuery) -> Result<Vec<Plan>, String> {
        let ids: Vec<SheetId> = match q.scope {
            FindScope::Sheet(s) => vec![s],
            FindScope::Workbook => self
                .tab_order()
                .into_iter()
                .filter(|s| self.meta.get(s.0 as usize).is_some_and(|m| !m.hidden))
                .collect(),
        };
        let mut plans = Vec::new();
        for id in ids {
            let sheet = self
                .shared
                .sheet(id)
                .ok_or_else(|| format!("no sheet {}", id.0))?;
            let view = sheet.state.read().map_err(|_| "poisoned")?.view.clone();
            // A view job still running may leave an older (sorted) map published.
            let view_job = self.jobs.iter().any(|j| j.kind == Kind::View(id));
            let plain_filter = self
                .views
                .get(id.0 as usize)
                .is_some_and(|v| v.sort.is_empty());
            let monotone = view.is_none() || (plain_filter && !view_job);
            plans.push(Plan {
                id,
                sheet,
                view,
                monotone,
            });
        }
        Ok(plans)
    }

    fn start_find(&mut self, kind: Kind, q: FindQuery, task: Task) -> JobId {
        self.supersede(kind);
        let id = self.new_id();
        let st = Arc::new(FindShared::default());
        self.register_find(id, st.clone());
        let plans = match self.find_plans(&q) {
            Ok(p) => p,
            Err(msg) => {
                st.set_done(JobResult::Failed(msg.clone()));
                return self.push_job(id, kind, Work::Ready(JobResult::Failed(msg)));
            }
        };
        let replace = matches!(task, Task::Replace(_));
        let scanner = Scanner {
            shared: self.shared.clone(),
            st: st.clone(),
            pat: q.pattern(),
            look_in: q.look_in,
            within: match q.scope {
                FindScope::Sheet(_) => q.within,
                FindScope::Workbook => None,
            },
            by_columns: q.by_columns,
            plans,
            threads: worker_threads(),
            replacement: match &task {
                Task::Replace(w) => Some(w.clone()),
                _ => None,
            },
        };
        let spawned = std::thread::Builder::new()
            .name("vg-find".into())
            .spawn(move || scanner.run(task));
        if let Err(e) = spawned {
            let msg = format!("could not start the search: {e}");
            st.set_done(JobResult::Failed(msg.clone()));
            return self.push_job(id, kind, Work::Ready(JobResult::Failed(msg)));
        }
        self.push_job(
            id,
            kind,
            Work::Ext(Box::new(FindJob {
                st,
                sent: 0,
                emit: !replace,
                replace,
            })),
        )
    }

    /// Applies a finished replace-all scan as one undo step (UI thread, inside `poll`).
    fn apply_replace(&mut self, st: &FindShared) -> JobResult {
        let cands = st
            .cands
            .lock()
            .map(|mut c| std::mem::take(&mut *c))
            .unwrap_or_default();
        let mut skipped = st.skipped.load(Ordering::Relaxed);
        let mut by_sheet: BTreeMap<SheetId, Vec<Cand>> = BTreeMap::new();
        for c in cands {
            by_sheet.entry(c.sheet).or_default().push(c);
        }
        let mut cmds = Vec::new();
        let mut replaced = 0u64;
        for (sheet, list) in by_sheet {
            let Some(sh) = self.shared.sheet(sheet) else {
                continue;
            };
            let (data, blocks) = match sh.state.read() {
                Ok(s) => (s.data.clone(), s.blocks.clone()),
                Err(_) => return JobResult::Failed(poisoned().to_string()),
            };
            // Pass 1 (no lock): O(1) re-validation and overlay lookups per cell. Cells in
            // part of a multi-cell legacy array are skipped (Excel refuses to change them).
            let scan = self.array_scan();
            let arrays = crate::arrays::arrays_of(&data, scan, true);
            let mut changes: Vec<Change> = Vec::with_capacity(list.len());
            for c in list {
                let in_array = arrays.iter().any(|((r0, c0), (r1, c1))| {
                    (r0, c0) != (r1, c1)
                        && (*r0..=*r1).contains(&c.row)
                        && (*c0..=*c1).contains(&c.col)
                });
                if in_array {
                    skipped += 1;
                    continue;
                }
                let key = (c.row, c.col);
                let at = CellRef {
                    row: c.row,
                    col: c.col,
                };
                let cur = data.edit(c.row, c.col);
                // Source cells never change, so an unchanged edit means unchanged text.
                let same = match (cur, &c.old) {
                    (None, None) => true,
                    (Some(e), Some((input, formula))) => e.input == *input && e.formula == *formula,
                    _ => false,
                };
                if !same {
                    continue;
                }
                let in_block = blocks.iter().any(|b| b.range.contains(at));
                if cur.is_none() && in_block {
                    // Filled over since the scan: the cell is virtual now.
                    skipped += 1;
                    continue;
                }
                let old_fmt = data.overlay.fmt.get(&key).cloned();
                let (new, new_fmt) = match c.pre {
                    PreEdit::Clear { src_empty } => (
                        (!src_empty || in_block).then(CellEdit::cleared),
                        old_fmt.clone(),
                    ),
                    PreEdit::Edit(mut e, auto) => {
                        if e.formula {
                            // A single-cell legacy array stays one.
                            e.array = arrays
                                .iter()
                                .find(|(a, l)| a == l && *a == key)
                                .map(|_| crate::overlay::EditArray {
                                    rows: 0,
                                    cols: 0,
                                    dynamic: false,
                                })
                                .or(cur.and_then(|x| x.array).filter(|a| !a.dynamic));
                        }
                        let fmt = match (&old_fmt, auto) {
                            (Some(o), _) => Some(o.clone()),
                            (None, Some(a))
                                if !e.formula && !data.overlay.col_fmt.contains_key(&c.col) =>
                            {
                                Some(a)
                            }
                            (None, _) => None,
                        };
                        (Some(e), fmt)
                    }
                };
                changes.push(Change {
                    key,
                    old: cur.cloned(),
                    new,
                    old_fmt,
                    new_fmt,
                });
            }
            // Pass 2: register new formulas (the engine lock is held only for these calls);
            // a result that is not a valid formula is dropped.
            if changes
                .iter()
                .any(|ch| ch.new.as_ref().is_some_and(|e| e.formula))
            {
                let Ok(mut calc) = self.shared.calc.lock() else {
                    return JobResult::Failed(poisoned().to_string());
                };
                changes.retain(|ch| match ch.new.as_ref().filter(|e| e.formula) {
                    Some(e) => {
                        let at = CellRef {
                            row: ch.key.0,
                            col: ch.key.1,
                        };
                        let ok = crate::undo::register_edit(&mut calc, sheet, at, e);
                        if !ok {
                            skipped += 1;
                        }
                        ok
                    }
                    None => true,
                });
            }
            if !changes.is_empty() {
                replaced += changes.len() as u64;
                cmds.push(Command::Cells {
                    sheet,
                    changes,
                    appended: (data.overlay.appended, data.overlay.appended),
                });
            }
        }
        st.replaced.store(replaced, Ordering::Relaxed);
        st.skipped.store(skipped, Ordering::Relaxed);
        let cmd = match cmds.len() {
            0 => return JobResult::ViewChanged,
            1 => cmds.remove(0),
            _ => Command::Group(cmds),
        };
        self.apply(&cmd, true);
        self.record(cmd);
        JobResult::ViewChanged
    }
}

#[cfg(test)]
mod tests;
