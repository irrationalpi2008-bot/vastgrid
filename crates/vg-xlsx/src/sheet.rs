//! One worksheet: the streaming loader (quick-xml pull parser into the columnar store) and the
//! `TableSource` implementation over the store.
use crate::book::MAX_TEXT_BYTES;
use crate::budget::{BudgetStop, ESTIMATE_PER_CELL, ESTIMATE_PER_FORMULA, RESERVE_STEP};
use crate::datefmt::iso8601_to_serial;
use crate::keep::{
    parse_validation, Capture, KeptHyperlink, KeptValidation, RawCapture, CF_STOP, DV_STOP,
    MAX_CF_BYTES, MAX_DV_BYTES, MAX_LINK_BYTES,
};
use crate::lines::{LineFormat, MAX_LEVEL};
use crate::opc::{xml_err, Package};
use crate::reader::BookShared;
use crate::scan::{Kind, Pipe, ScanError, Scanner};
use crate::shift::{shared_formula_shift, strip_xlfn};
use crate::sst::Lookup;
use crate::store::{unkey, Cell, FormulaRef, SheetData, StringPool, CHUNK, EMPTY};
use crate::tables::SheetFilter;
use crate::util::{decode_text, parse_cell_ref, utf16_len};
use parking_lot::{Condvar, Mutex, RwLock};
use quick_xml::events::{BytesCData, BytesStart, BytesText, Event};
use quick_xml::Reader;
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::io::Read;
use std::ops::Range;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use vg_core::{
    col_name, ArrayFormula, Cancel, CellRange, Col, ColType, CoreError, ErrorKind, Progress, Raw,
    Result, Row, StyleId, TableInfo, TableSource, MAX_CELL_CHARS, MAX_COLS_XLSX, MAX_ROWS_XLSX,
};

/// `open_workbook` returns once this many rows of sheet 0 are readable (or the sheet is done).
pub(crate) const FIRST_ROWS: u32 = 256;
const BATCH_ROWS: u32 = 2048;
const BATCH_CELLS: usize = 1 << 16;
const WAKE_EVERY: Duration = Duration::from_millis(33);
/// Once the memory budget is exhausted, sheet parts at least this big are not read at all;
/// smaller ones are parsed (cheap) so that an empty sheet is not reported as lost.
const TINY_PART: u64 = 2048;
/// Sheet parts smaller than this are inflated on the parsing thread.
const INLINE_PART: u64 = 256 * 1024;

/// Error kept by a finished load (CoreError is not Clone).
#[derive(Clone, Debug)]
pub(crate) enum LoadErr {
    Cancelled,
    Unsupported(String),
    Parse(String),
    Io(String),
}

impl LoadErr {
    pub(crate) fn from_core(e: &CoreError) -> LoadErr {
        match e {
            CoreError::Cancelled => LoadErr::Cancelled,
            CoreError::Unsupported(s) => LoadErr::Unsupported(s.clone()),
            CoreError::Parse(s) => LoadErr::Parse(s.clone()),
            CoreError::Io(e) => LoadErr::Io(e.to_string()),
        }
    }
    pub(crate) fn to_core(&self) -> CoreError {
        match self {
            LoadErr::Cancelled => CoreError::Cancelled,
            LoadErr::Unsupported(s) => CoreError::Unsupported(s.clone()),
            LoadErr::Parse(s) => CoreError::Parse(s.clone()),
            LoadErr::Io(s) => CoreError::Io(std::io::Error::other(s.clone())),
        }
    }
}

#[derive(Clone, Debug)]
enum LoadState {
    Loading { first_rows: bool },
    Done(Option<LoadErr>),
}

/// Sheet-level formatting found while loading: complete only once the sheet finished loading.
#[derive(Default)]
struct Layout {
    merges: Vec<CellRange>,
    col_styles: Vec<(Col, Col, StyleId)>,
    row_styles: Vec<(Row, StyleId)>,
    col_widths: Vec<(Col, Col, f32)>,
}

/// Most merged ranges kept per sheet (the rest is dropped with a warning).
const MAX_MERGES: usize = 1_000_000;
/// Most bytes of extended (x14) rules held per sheet; more is dropped (and reported).
const MAX_EXT_HELD: usize = 32 << 20;

/// Drops single-cell and overlapping ranges (the earlier one in `(r0, c0)` order wins) and
/// returns the rest sorted by `(r0, c0)`. Sweeps the rows with the ranges that still reach the
/// current row (pairwise disjoint in columns), so it is `O(n log n)` whatever the input.
pub(crate) fn clean_merges(mut v: Vec<CellRange>) -> (Vec<CellRange>, usize) {
    use std::cmp::Reverse;
    use std::collections::{BTreeMap, BinaryHeap};
    v.sort_unstable_by_key(|m| (m.r0, m.c0, m.r1, m.c1));
    let mut out = Vec::with_capacity(v.len());
    let mut active: BTreeMap<Col, Col> = BTreeMap::new();
    let mut ends: BinaryHeap<Reverse<(Row, Col)>> = BinaryHeap::new();
    let mut dropped = 0usize;
    for m in v {
        if m.r0 == m.r1 && m.c0 == m.c1 {
            dropped += 1;
            continue;
        }
        while let Some(&Reverse((r1, c0))) = ends.peek() {
            if r1 >= m.r0 {
                break;
            }
            ends.pop();
            active.remove(&c0);
        }
        let before = active
            .range(..=m.c0)
            .next_back()
            .is_some_and(|(_, &c1)| c1 >= m.c0);
        let after = active.range(m.c0..=m.c1).next().is_some();
        if before || after {
            dropped += 1;
            continue;
        }
        active.insert(m.c0, m.c1);
        ends.push(Reverse((m.r1, m.c0)));
        out.push(m);
    }
    (out, dropped)
}

/// Sorts column style runs, clips overlaps (the earlier run wins) and merges equal neighbours.
pub(crate) fn clean_col_runs(mut v: Vec<(Col, Col, StyleId)>) -> Vec<(Col, Col, StyleId)> {
    v.sort_by_key(|r| (r.0, r.1));
    let mut out: Vec<(Col, Col, StyleId)> = Vec::with_capacity(v.len());
    for (a, b, st) in v {
        let a = out.last().map_or(a, |l| a.max(l.1.saturating_add(1)));
        if a > b {
            continue;
        }
        match out.last_mut() {
            Some(l) if l.2 == st && l.1 + 1 == a => l.1 = b,
            _ => out.push((a, b, st)),
        }
    }
    out
}

/// A worksheet of an [`crate::XlsxBook`]. Rows become readable progressively while the
/// background loader streams the sheet XML; `info().rows_exact` flips to true when it finishes.
///
/// `info().rows_exact` stays false for good when the load ended early: after an error
/// (`load_error`) or when the workbook memory budget truncated the sheet (`truncated`). In both
/// cases `rows` is final and counts the rows actually loaded, which are all readable.
pub struct XlsxSheet {
    name: String,
    book: Arc<BookShared>,
    data: RwLock<SheetData>,
    rows: AtomicU64,
    cols: AtomicU32,
    progress_done: Arc<AtomicU64>,
    progress_total: AtomicU64,
    state: Mutex<LoadState>,
    cv: Condvar,
    features: Mutex<Vec<&'static str>>,
    /// Conditional formatting and the legacy-drawing relationship id found while loading.
    kept: Mutex<SheetKeep>,
    /// Merged ranges and whole-column / whole-row styles, stored when the load ends.
    layout: Mutex<Layout>,
    truncated: OnceLock<BudgetStop>,
    /// Cells holding rich text: [`rich_key`] -> entry of `book.sst.rich`.
    rich: Mutex<rustc_hash::FxHashMap<u64, u32>>,
}

#[inline]
fn rich_key(row: u32, col: u32) -> u64 {
    ((row as u64) << 32) | col as u64
}

impl XlsxSheet {
    pub(crate) fn new(name: String, book: Arc<BookShared>) -> XlsxSheet {
        XlsxSheet {
            name,
            book,
            data: RwLock::new(SheetData::default()),
            rows: AtomicU64::new(0),
            cols: AtomicU32::new(0),
            progress_done: Arc::new(AtomicU64::new(0)),
            progress_total: AtomicU64::new(0),
            state: Mutex::new(LoadState::Loading { first_rows: false }),
            cv: Condvar::new(),
            features: Mutex::new(Vec::new()),
            kept: Mutex::new(SheetKeep::default()),
            layout: Mutex::new(Layout::default()),
            truncated: OnceLock::new(),
            rich: Mutex::new(Default::default()),
        }
    }

    pub(crate) fn finish(&self, r: Result<()>) {
        let err = r.as_ref().err().map(LoadErr::from_core);
        if let Some(e) = &err {
            if !matches!(e, LoadErr::Cancelled) {
                self.book.warnings.lock().push(format!(
                    "sheet '{}' failed to load: {}",
                    self.name,
                    e.to_core()
                ));
            }
        }
        let total = self.progress_total.load(Ordering::Relaxed);
        self.progress_done.store(total, Ordering::Relaxed);
        *self.state.lock() = LoadState::Done(err);
        self.cv.notify_all();
        self.book.notify.wake();
    }

    /// Ends the load because the memory budget was reached: not an error, but the sheet never
    /// claims to be complete (`rows_exact` stays false, progress stays below 1.0).
    fn finish_truncated(&self, stop: BudgetStop) {
        let total = self.progress_total.load(Ordering::Relaxed);
        if total == 0 {
            // Never started reading: 0 of 1.
            self.progress_total.store(1, Ordering::Relaxed);
            self.progress_done.store(0, Ordering::Relaxed);
        } else {
            let done = self.progress_done.load(Ordering::Relaxed);
            self.progress_done
                .store(done.min(total - 1), Ordering::Relaxed);
        }
        self.note_budget_stop(stop);
        *self.state.lock() = LoadState::Done(None);
        self.cv.notify_all();
        self.book.notify.wake();
    }

    /// Records a budget stop (warning, book-level first stop, `truncated()`).
    fn note_budget_stop(&self, stop: BudgetStop) {
        self.book.warnings.lock().push(stop.message());
        self.book.budget.record_stop(&stop);
        let _ = self.truncated.set(stop);
    }

    /// `Some` when `ReadOptions::memory_budget` stopped this sheet's load: the sheet holds only
    /// `rows_loaded` rows of the file. Set when the load ends, so check it after `wait_loaded`
    /// (or once `is_loaded`).
    pub fn truncated(&self) -> Option<BudgetStop> {
        self.truncated.get().cloned()
    }

    fn mark_first_rows(&self) {
        let mut st = self.state.lock();
        if let LoadState::Loading { first_rows } = &mut *st {
            if !*first_rows {
                *first_rows = true;
                self.cv.notify_all();
            }
        }
    }

    /// Blocks until the first rows are readable or loading ended; returns the load error if it
    /// already failed.
    pub(crate) fn wait_first_rows(&self) -> Option<LoadErr> {
        let mut st = self.state.lock();
        loop {
            match &*st {
                LoadState::Loading { first_rows: true } => return None,
                LoadState::Done(e) => return e.clone(),
                LoadState::Loading { .. } => self.cv.wait(&mut st),
            }
        }
    }

    /// Blocks until the sheet has finished loading. Returns the error that stopped the load
    /// (rows loaded before the error stay readable). A stop by the memory budget is not an
    /// error (`Ok`); see [`XlsxSheet::truncated`].
    pub fn wait_loaded(&self) -> Result<()> {
        let mut st = self.state.lock();
        loop {
            match &*st {
                LoadState::Done(None) => return Ok(()),
                LoadState::Done(Some(e)) => return Err(e.to_core()),
                LoadState::Loading { .. } => self.cv.wait(&mut st),
            }
        }
    }

    /// True once the background load has ended (successfully or not).
    pub fn is_loaded(&self) -> bool {
        matches!(*self.state.lock(), LoadState::Done(_))
    }

    /// The error that stopped loading, if any, as text.
    pub fn load_error(&self) -> Option<String> {
        match &*self.state.lock() {
            LoadState::Done(Some(e)) => Some(e.to_core().to_string()),
            _ => None,
        }
    }

    /// Approximate heap bytes of this sheet's cell store (strings are counted per workbook).
    pub fn memory_bytes(&self) -> usize {
        self.data.read_recursive().bytes()
            + self
                .kept
                .lock()
                .cond_formats
                .as_ref()
                .map_or(0, |c| c.len())
    }

    /// What loading found that the writer can carry over (see [`crate::KeptParts`]).
    /// The conditional formats are moved out (asked for once), not copied.
    pub(crate) fn keep_info(&self) -> SheetKeep {
        let mut k = self.kept.lock();
        SheetKeep {
            cond_formats: k.cond_formats.take(),
            cf_overflow: k.cf_overflow,
            legacy_rid: k.legacy_rid.clone(),
            validations: std::mem::take(&mut k.validations),
            dv_lost: k.dv_lost,
            ext_formats: std::mem::take(&mut k.ext_formats),
            ext_validations: std::mem::take(&mut k.ext_validations),
            links: std::mem::take(&mut k.links),
            link_rids: std::mem::take(&mut k.link_rids),
            link_lost: k.link_lost,
            layout: k.layout.clone(),
        }
    }

    /// Sheet-level features found while loading that the writer drops (merged cells, ...).
    pub(crate) fn features(&self) -> Vec<&'static str> {
        self.features.lock().clone()
    }

    fn sample_cells(&self, col: Col, limit: usize) -> (Vec<Cell>, FxHashMap<StyleId, usize>) {
        let d = self.data.read_recursive();
        let rows = self.rows.load(Ordering::Acquire).min(u32::MAX as u64) as u32;
        let mut cells = Vec::new();
        let mut styles: FxHashMap<StyleId, usize> = FxHashMap::default();
        let Some(column) = d.cols.get(col as usize) else {
            return (cells, styles);
        };
        for r in 0..rows {
            let c = Cell::decode(column.get(r));
            if c != Cell::Empty {
                cells.push(c);
                *styles.entry(column.style(r)).or_default() += 1;
                if cells.len() >= limit {
                    break;
                }
            }
        }
        (cells, styles)
    }
}

#[inline]
fn to_raw<'p>(v: u64, pool: &'p StringPool) -> Raw<'p> {
    match Cell::decode(v) {
        Cell::Empty => Raw::Empty,
        Cell::Number(x) => Raw::Number(x),
        Cell::Text(id) => Raw::Text(Cow::Borrowed(pool.get(id))),
        Cell::Bool(b) => Raw::Bool(b),
        Cell::Error(e) => Raw::Error(e),
    }
}

impl TableSource for XlsxSheet {
    fn has_rich_text(&self) -> bool {
        self.book.sst.rich.any()
    }

    fn rich_text(&self, row: Row, col: Col) -> Option<Arc<str>> {
        if !self.book.sst.rich.any() {
            return None;
        }
        let id = *self
            .rich
            .lock()
            .get(&rich_key(u32::try_from(row).ok()?, col))?;
        self.book.sst.rich.get(id)
    }

    fn info(&self) -> TableInfo {
        // A load that ended in an error is incomplete: rows stay inexact for good, so consumers
        // never mistake a truncated sheet for the whole one (the error is in `load_error`,
        // `wait_loaded` and `dropped_on_save`). So is one stopped by the memory budget
        // (`truncated`).
        let (exact, finished) = {
            let st = self.state.lock();
            (
                matches!(*st, LoadState::Done(None)) && self.truncated.get().is_none(),
                // Finished, failed, cancelled or stopped by the memory budget: no more growth.
                matches!(*st, LoadState::Done(_)),
            )
        };
        TableInfo {
            name: self.name.clone(),
            rows: self.rows.load(Ordering::Acquire),
            rows_exact: exact,
            done: finished,
            cols: self.cols.load(Ordering::Acquire),
            has_header: false,
            date_system: self.book.date_system,
            progress: Progress {
                done: self.progress_done.load(Ordering::Relaxed),
                total: self.progress_total.load(Ordering::Relaxed),
            },
        }
    }

    fn header(&self, col: Col) -> Cow<'_, str> {
        Cow::Owned(col_name(col))
    }

    /// Merged ranges; complete only after the sheet finished loading (`wait_loaded`).
    fn merges(&self) -> Vec<CellRange> {
        self.layout.lock().merges.clone()
    }

    /// Whole-column default styles; complete only after the sheet finished loading.
    fn col_styles(&self) -> Vec<(Col, Col, StyleId)> {
        self.layout.lock().col_styles.clone()
    }

    /// Column widths the file sets; complete only after the sheet finished loading.
    fn col_widths(&self) -> Vec<(Col, Col, f32)> {
        self.layout.lock().col_widths.clone()
    }

    /// Whole-row default styles; complete only after the sheet finished loading.
    fn row_styles(&self) -> Vec<(Row, StyleId)> {
        self.layout.lock().row_styles.clone()
    }

    /// Dominant style of the first 1000 populated cells decides `Date`; otherwise the value types.
    fn col_hint(&self, col: Col) -> ColType {
        let (cells, styles) = self.sample_cells(col, 1000);
        if cells.is_empty() {
            return ColType::Empty;
        }
        let numbers = cells
            .iter()
            .filter(|c| matches!(c, Cell::Number(_)))
            .count();
        let texts = cells.iter().filter(|c| matches!(c, Cell::Text(_))).count();
        let bools = cells.iter().filter(|c| matches!(c, Cell::Bool(_))).count();
        let dominant = styles
            .iter()
            .max_by_key(|(s, n)| (**n, std::cmp::Reverse(**s)));
        if let Some((s, _)) = dominant {
            if numbers * 2 > cells.len() && self.book.styles.is_date.get(*s as usize) == Some(&true)
            {
                return ColType::Date;
            }
        }
        let non_err = numbers + texts + bools;
        if non_err == 0 {
            ColType::Mixed
        } else if numbers == non_err {
            ColType::Number
        } else if texts == non_err {
            ColType::Text
        } else if bools == non_err {
            ColType::Bool
        } else {
            ColType::Mixed
        }
    }

    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        let end = rows.end.min(self.rows.load(Ordering::Acquire));
        let mut r = rows.start;
        while r < end {
            // Re-take the locks per chunk so a long read does not stall the loader.
            let stop = ((r / CHUNK as u64 + 1) * CHUNK as u64).min(end);
            let d = self.data.read_recursive();
            let pool = self.book.pool.read_recursive();
            let mut buf: Vec<Raw<'_>> = Vec::with_capacity(cols.len());
            while r < stop {
                buf.clear();
                for c in cols.clone() {
                    let v = if c < MAX_COLS_XLSX {
                        d.get(r as u32, c)
                    } else {
                        EMPTY
                    };
                    buf.push(to_raw(v, &pool));
                }
                f(r, &buf);
                r += 1;
            }
        }
        Ok(())
    }

    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()> {
        let end = rows.end.min(self.rows.load(Ordering::Acquire));
        let mut r = rows.start;
        while r < end {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let stop = ((r / CHUNK as u64 + 1) * CHUNK as u64).min(end);
            let d = self.data.read_recursive();
            let pool = self.book.pool.read_recursive();
            let column = d.cols.get(col as usize);
            while r < stop {
                let v = column.map_or(EMPTY, |c| c.get(r as u32));
                f(r, &to_raw(v, &pool));
                r += 1;
            }
        }
        Ok(())
    }

    /// Ranges aligned to the 4096-row storage chunks.
    fn partition(&self, n: usize) -> Vec<Range<Row>> {
        let rows = self.info().rows;
        let n = (n.max(1) as u64).min(rows.max(1));
        let chunk = CHUNK as u64;
        let step = rows.div_ceil(n).div_ceil(chunk).max(1) * chunk;
        let mut out = Vec::new();
        let mut s = 0;
        while s < rows {
            out.push(s..(s + step).min(rows));
            s += step;
        }
        if out.is_empty() {
            out.push(0..0);
        }
        out
    }

    fn formula(&self, row: Row, col: Col) -> Option<Cow<'_, str>> {
        if row >= MAX_ROWS_XLSX || col >= MAX_COLS_XLSX {
            return None;
        }
        let d = self.data.read_recursive();
        match d.formula(row as u32, col)? {
            FormulaRef::Own(t) => Some(Cow::Owned(t.to_string())),
            FormulaRef::Shared {
                text,
                row: mr,
                col: mc,
            } => {
                if (mr as u64, mc) == (row, col) {
                    Some(Cow::Owned(text.to_string()))
                } else {
                    Some(Cow::Owned(shared_formula_shift(
                        text,
                        row as i64 - mr as i64,
                        col as i64 - mc as i64,
                    )))
                }
            }
        }
    }

    fn array_formula(&self, row: Row, col: Col) -> Option<ArrayFormula> {
        if row >= MAX_ROWS_XLSX || col >= MAX_COLS_XLSX {
            return None;
        }
        let (lr, lc, dynamic) = self.data.read_recursive().array(row as u32, col)?;
        Some(ArrayFormula {
            first_row: row,
            first_col: col,
            last_row: lr as Row,
            last_col: lc,
            dynamic,
        })
    }

    fn array_formulas(&self) -> Vec<ArrayFormula> {
        let d = self.data.read_recursive();
        d.arrays()
            .map(|(k, (lr, lc, dynamic))| {
                let (row, col) = unkey(k);
                ArrayFormula {
                    first_row: row as Row,
                    first_col: col,
                    last_row: lr as Row,
                    last_col: lc,
                    dynamic,
                }
            })
            .collect()
    }

    fn for_each_formula(
        &self,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, Col, &str),
    ) -> Option<Result<()>> {
        if !self.is_loaded() {
            return None;
        }
        let d = self.data.read_recursive();
        let keys = d.formula_positions();
        for (i, k) in keys.into_iter().enumerate() {
            if i % 4096 == 0 && cancel.is_cancelled() {
                return Some(Err(CoreError::Cancelled));
            }
            let (row, col) = unkey(k);
            match d.formula(row, col) {
                Some(FormulaRef::Own(t)) => f(row as Row, col, t),
                Some(FormulaRef::Shared {
                    text,
                    row: mr,
                    col: mc,
                }) => {
                    if (mr, mc) == (row, col) {
                        f(row as Row, col, text);
                    } else {
                        let t = shared_formula_shift(
                            text,
                            row as i64 - mr as i64,
                            col as i64 - mc as i64,
                        );
                        f(row as Row, col, &t);
                    }
                }
                None => {}
            }
        }
        Some(Ok(()))
    }

    fn style(&self, row: Row, col: Col) -> StyleId {
        if row >= MAX_ROWS_XLSX {
            return 0;
        }
        self.data.read_recursive().style(row as u32, col)
    }
}

// ---------------------------------------------------------------------------------------------
// Loader
// ---------------------------------------------------------------------------------------------

/// True when a loader should stop: the load was cancelled, or its own handle of the sheet is the
/// last one, so nobody can read the sheet any more.
fn given_up(sheet: &Arc<XlsxSheet>) -> bool {
    sheet.book.cancel.is_cancelled() || Arc::strong_count(sheet) == 1
}

/// Starts the background load of `part` into `sheet`.
pub(crate) fn spawn_load(sheet: Arc<XlsxSheet>, part: String) {
    let s2 = sheet.clone();
    let spawned = std::thread::Builder::new()
        .name("vg-xlsx-sheet".into())
        .spawn(move || match load(&s2, &part) {
            // A sheet is complete only once the shared strings are fully read too (a consumer
            // that sees every sheet complete may then ask `dropped_on_save` without blocking).
            Ok(None) => {
                s2.book.sst.wait_finished(|| given_up(&s2));
                match s2.book.sst.failure() {
                    Some(e) => s2.finish(Err(e.to_core())),
                    // Cancelled while the strings were still being read.
                    None if s2.book.sst.summary().is_none() => s2.finish(Err(CoreError::Cancelled)),
                    None => s2.finish(Ok(())),
                }
            }
            Ok(Some(stop)) => s2.finish_truncated(stop),
            Err(e) => s2.finish(Err(e)),
        });
    if let Err(e) = spawned {
        sheet.finish(Err(CoreError::Io(e)));
    }
}

/// Loads the sheet; `Ok(Some(stop))` when the memory budget truncated it.
fn load(sheet: &Arc<XlsxSheet>, part: &str) -> Result<Option<BudgetStop>> {
    let book = sheet.book.clone();
    if book.cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    let mut pkg = Package::open(&book.src)?;
    let (r, size) = pkg
        .open_part(part, Some(sheet.progress_done.clone()))?
        .ok_or_else(|| CoreError::Parse(format!("worksheet part '{part}' is missing")))?;
    sheet.progress_total.store(size.max(1), Ordering::Relaxed);
    if book.budget.is_exhausted() && size >= TINY_PART {
        // Another sheet used up the budget: do not read the part. (A tiny part is parsed: if it
        // holds no cells the sheet loads completely, otherwise its first batch is refused.)
        return Ok(Some(BudgetStop {
            sheet: sheet.name.clone(),
            rows_loaded: 0,
            rows_estimate: None,
            budget: book.budget.limit().unwrap_or(0),
        }));
    }
    let mut p = Parser::new(sheet);
    if size < INLINE_PART {
        // Small part: not worth a thread (or the buffers).
        return p.run(r, size);
    }
    // Inflate on its own thread so decompression overlaps with parsing. A failure to start the
    // thread is an error of this sheet (never a hang).
    std::thread::scope(|sc| {
        let pipe = Pipe::spawn(sc, r, size).map_err(CoreError::Io)?;
        p.run(pipe, size)
    })
}

/// Why the parser stopped early: an error, or the memory budget (a clean truncation).
enum Stop {
    Core(CoreError),
    Budget,
}

impl From<CoreError> for Stop {
    fn from(e: CoreError) -> Stop {
        Stop::Core(e)
    }
}

type PResult = std::result::Result<(), Stop>;

#[derive(Copy, Clone, PartialEq, Eq)]
enum CellT {
    N,
    S,
    Str,
    B,
    E,
    Inline,
    D,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum FKind {
    Normal,
    Shared,
    Array,
    DataTable,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Cap {
    None,
    V,
    F,
    IsT,
    /// A page header or footer (which one).
    Header(usize),
}

/// Most bytes of the settings of a sheet's AutoFilter that are kept.
const MAX_FILTER_BYTES: usize = 4 << 20;

/// Reads an attribute of a `<row>` or `<col>` that hides or groups it.
fn line_attr(f: &mut LineFormat, key: &[u8], value: &[u8]) {
    let on = matches!(value, b"1" | b"true");
    match key {
        b"hidden" => f.hidden = on,
        b"collapsed" => f.collapsed = on,
        b"outlineLevel" => {
            f.level = attr_u32(value).map_or(0, |l| l.min(u32::from(MAX_LEVEL)) as u8)
        }
        _ => {}
    }
}

enum FStage {
    Own(Box<str>),
    Master(u32, Box<str>),
    Dep(u32),
}

struct Staged {
    row: u32,
    col: u32,
    val: u64,
    style: StyleId,
}

struct Parser<'a> {
    /// The loader's own handle; when it is the last one, nobody can read the sheet any more.
    sheet: &'a Arc<XlsxSheet>,
    book: Arc<BookShared>,
    // current row / cell
    next_row: u32,
    cur_row: u32,
    next_col: u32,
    in_cell: bool,
    c_row: u32,
    c_col: u32,
    c_t: CellT,
    c_style: u32,
    has_v: bool,
    has_is: bool,
    has_f: bool,
    f_kind: FKind,
    f_si: Option<u32>,
    /// `ref` of the current `<f t="array">` (0-based, inclusive).
    f_ref: Option<(u32, u32, u32, u32)>,
    /// `cm` attribute of the current cell (0 = none).
    c_cm: u32,
    cap: Cap,
    rph: u32,
    v: Vec<u8>,
    f: Vec<u8>,
    is: Vec<u8>,
    // batching
    staged: Vec<Staged>,
    fstaged: Vec<(u32, u32, FStage)>,
    /// Array-formula anchors of the staged batch: (row, col, last row, last col, dynamic).
    astaged: Vec<(u32, u32, u32, u32, bool)>,
    si_map: FxHashMap<u32, u32>,
    batch_rows: u32,
    rows_seen: u32,
    max_row: u64,
    max_col: u32,
    first_done: bool,
    last_wake: Instant,
    // diagnostics
    too_long: u64,
    truncated: u64,
    /// The current cell's over-long text has been counted in `truncated`.
    trunc_counted: bool,
    bad_sst: u64,
    /// This loader's copy of the published shared-string blocks (lock-free lookups).
    sst_cache: Vec<Arc<[u32]>>,
    /// Cells skipped because their reference or row was malformed or outside the grid.
    bad_cells: u64,
    /// Set by `begin_row` when the row element itself is unusable; its cells without an explicit
    /// reference are skipped.
    skip_row: bool,
    /// Shared-formula dependents whose master was not seen yet (resolved at the end).
    pending_deps: Vec<(u32, u32, u32)>,
    features: Vec<&'static str>,
    /// `<mergeCell>` ranges as read (cleaned when the sheet ends).
    merges: Vec<CellRange>,
    merges_over: bool,
    bad_merge_refs: usize,
    col_runs: Vec<(Col, Col, StyleId)>,
    col_widths: Vec<(Col, Col, f32)>,
    row_styles: Vec<(Row, StyleId)>,
    /// The format of the current row.
    row_style: StyleId,
    /// Depth of `extLst` elements around the current position.
    ext_depth: u32,
    /// Capture of the `<conditionalFormatting>` element being read.
    cf_cap: Option<RawCapture>,
    /// Capture of the `<dataValidation>` element being read.
    dv_cap: Option<RawCapture>,
    /// The `<autoFilter>` being captured.
    filter_cap: Option<RawCapture>,
    /// The place that is at.
    filter_at: Option<CellRange>,
    /// Capture of the extended (x14) conditional formats or validations being read.
    ext_cap: Option<crate::x14::ExtCapture>,
    /// Namespaces in scope in the worksheet, its extension list and the extension being read.
    root_ns: crate::x14::Scope,
    ext_list_ns: crate::x14::Scope,
    ext_ns: crate::x14::Scope,
    /// The next element is the content of a worksheet extension.
    ext_content: bool,
    /// What `ext_cap` reads, as `features` words, and the bytes of extended rules kept so far.
    ext_kind: &'static str,
    ext_bytes: usize,
    /// Bytes held by `keep.validations` / `keep.links` so far.
    dv_bytes: usize,
    link_bytes: usize,
    keep: SheetKeep,
    view: crate::layout::LayoutReader,
    /// Text of the page header or footer being read.
    header: Vec<u8>,
    /// Conditional formats captured so far (becomes `keep.cond_formats` when the sheet ends).
    cf_bytes: Vec<u8>,
    /// Last row (1-based) of the `<dimension>` element, for the budget-stop estimate.
    dim_rows: Option<u64>,
    /// Admission estimate of the staged batch ([`ESTIMATE_PER_CELL`] per cell plus formulas).
    batch_bytes: usize,
    /// Part of `batch_bytes` already reserved against the budget (reserved every
    /// [`RESERVE_STEP`], so a batch never holds much unaccounted memory).
    batch_reserved: usize,
    /// The budget refused a new string while parsing the current cell.
    pool_refused: bool,
    /// Formatted runs of the current inline string.
    runs: crate::rich::RunCollector,
}

/// What loading a sheet found that the writer can carry over.
#[derive(Clone, Default)]
pub(crate) struct SheetKeep {
    /// The sheet's `<conditionalFormatting>` elements, concatenated.
    pub cond_formats: Option<Arc<[u8]>>,
    /// They were too large to keep.
    pub cf_overflow: bool,
    /// `r:id` of the sheet's `<legacyDrawing>` (the comments' VML drawing).
    pub legacy_rid: Option<String>,
    /// The sheet's `<dataValidation>` elements.
    pub validations: Vec<KeptValidation>,
    /// Some validations were too large to keep or could not be read.
    pub dv_lost: bool,
    /// The sheet's extended (x14) conditional formats and validations; what of them cannot be
    /// kept is among the sheet's features.
    pub ext_formats: Vec<crate::KeptExtFormat>,
    pub ext_validations: Vec<KeptValidation>,
    /// The sheet's `<hyperlink>` elements; an external one still carries its `r:id` in
    /// `link_rids` (same index) until the sheet's relationships resolve it.
    pub links: Vec<KeptHyperlink>,
    pub link_rids: Vec<Option<String>>,
    /// Some hyperlinks were too large to keep or could not be read.
    pub link_lost: bool,
    /// How the sheet is shown and printed.
    pub layout: crate::KeptLayout,
}

/// `A1:B3` or `A1` -> (first row, first col, last row, last col), 0-based.
fn parse_range_ref(v: &[u8]) -> Option<(u32, u32, u32, u32)> {
    let (a, b) = match v.iter().position(|&c| c == b':') {
        Some(i) => (&v[..i], &v[i + 1..]),
        None => (v, v),
    };
    let (r1, c1) = parse_cell_ref(a)?;
    let (r2, c2) = parse_cell_ref(b)?;
    if r1 >= MAX_ROWS_XLSX || r2 >= MAX_ROWS_XLSX || c1 >= MAX_COLS_XLSX || c2 >= MAX_COLS_XLSX {
        return None;
    }
    Some((r1 as u32, c1, r2 as u32, c2))
}

/// `t` attribute of a cell.
fn cell_type(v: &[u8]) -> CellT {
    match v {
        b"s" => CellT::S,
        b"str" => CellT::Str,
        b"b" => CellT::B,
        b"e" => CellT::E,
        b"inlineStr" => CellT::Inline,
        b"d" => CellT::D,
        _ => CellT::N,
    }
}

/// An I/O error from the input, in the shape `xml_err` gives quick-xml's.
fn scan_err(e: ScanError) -> Stop {
    match e {
        ScanError::Io(e) => io_err(e),
        ScanError::Syntax(m) => CoreError::Parse(format!("xml: {m}")).into(),
    }
}

fn io_err(e: std::io::Error) -> Stop {
    xml_err(quick_xml::Error::Io(Arc::new(e))).into()
}

fn attr_u32(v: &[u8]) -> Option<u32> {
    if v.is_empty() || v.len() > 10 {
        return None;
    }
    let mut n: u64 = 0;
    for &b in v {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n * 10 + (b - b'0') as u64;
    }
    u32::try_from(n).ok()
}

impl<'a> Parser<'a> {
    fn new(sheet: &'a Arc<XlsxSheet>) -> Parser<'a> {
        Parser {
            sheet,
            book: sheet.book.clone(),
            next_row: 0,
            cur_row: 0,
            next_col: 0,
            in_cell: false,
            c_row: 0,
            c_col: 0,
            c_t: CellT::N,
            c_style: 0,
            has_v: false,
            has_is: false,
            has_f: false,
            f_kind: FKind::Normal,
            f_si: None,
            f_ref: None,
            c_cm: 0,
            cap: Cap::None,
            rph: 0,
            v: Vec::new(),
            f: Vec::new(),
            is: Vec::new(),
            staged: Vec::with_capacity(BATCH_CELLS),
            fstaged: Vec::new(),
            astaged: Vec::new(),
            si_map: FxHashMap::default(),
            batch_rows: 0,
            rows_seen: 0,
            max_row: 0,
            max_col: 0,
            first_done: false,
            last_wake: Instant::now(),
            too_long: 0,
            truncated: 0,
            trunc_counted: false,
            bad_sst: 0,
            sst_cache: Vec::new(),
            bad_cells: 0,
            skip_row: false,
            pending_deps: Vec::new(),
            features: Vec::new(),
            merges: Vec::new(),
            merges_over: false,
            bad_merge_refs: 0,
            col_runs: Vec::new(),
            col_widths: Vec::new(),
            row_styles: Vec::new(),
            row_style: 0,
            ext_depth: 0,
            cf_cap: None,
            dv_cap: None,
            filter_cap: None,
            filter_at: None,
            ext_cap: None,
            root_ns: Vec::new(),
            ext_list_ns: Vec::new(),
            ext_ns: Vec::new(),
            ext_content: false,
            ext_kind: "",
            ext_bytes: 0,
            dv_bytes: 0,
            link_bytes: 0,
            keep: SheetKeep::default(),
            view: Default::default(),
            header: Vec::new(),
            cf_bytes: Vec::new(),
            dim_rows: None,
            batch_bytes: 0,
            batch_reserved: 0,
            runs: Default::default(),
            pool_refused: false,
        }
    }

    fn feature(&mut self, f: &'static str) {
        if !self.features.contains(&f) {
            self.features.push(f);
        }
    }

    /// Parses the whole sheet. On an error the rows staged so far are still committed (unless the
    /// load was cancelled, hit the cell limit or the memory budget refuses them) and warnings and
    /// features are recorded, so the sheet holds everything read before the failure. When the
    /// memory budget refuses a batch, the rows committed before it stay and the stop is returned
    /// as `Ok(Some(..))`.
    pub(crate) fn run<R: Read>(&mut self, r: R, size_hint: u64) -> Result<Option<BudgetStop>> {
        let res = match self.parse(r, size_hint).and_then(|()| self.commit()) {
            Ok(()) => Ok(None),
            Err(Stop::Budget) => {
                self.discard();
                Ok(Some(self.budget_stop()))
            }
            Err(Stop::Core(e)) => {
                if matches!(e, CoreError::Cancelled | CoreError::Unsupported(_)) {
                    self.discard();
                } else if !self.apply_if_admitted() {
                    // The rows staged before the error do not fit: say so, as for a clean stop.
                    let stop = self.budget_stop();
                    self.sheet.note_budget_stop(stop);
                }
                Err(e)
            }
        };
        if !matches!(res, Err(CoreError::Cancelled)) {
            self.resolve_pending();
            self.finish_diagnostics();
        }
        // Strings interned for rows that were not committed are still in the pool.
        self.book.budget.charge_pool(&mut self.book.pool.write());
        res
    }

    /// Describes a budget stop after the rows committed so far.
    fn budget_stop(&self) -> BudgetStop {
        let loaded = self.sheet.rows.load(Ordering::Acquire);
        let estimate = match self.dim_rows {
            Some(d) => Some(d.max(loaded)),
            None => {
                // Extrapolate the rows parsed so far over the share of the part read.
                let done = self.sheet.progress_done.load(Ordering::Relaxed);
                let total = self.sheet.progress_total.load(Ordering::Relaxed);
                let parsed = self.max_row.max(loaded);
                (done > 0 && parsed > 0).then(|| {
                    ((parsed as f64 * total as f64 / done as f64) as u64)
                        .clamp(loaded, MAX_ROWS_XLSX)
                })
            }
        };
        BudgetStop {
            sheet: self.sheet.name.clone(),
            rows_loaded: loaded,
            rows_estimate: estimate,
            budget: self.book.budget.limit().unwrap_or(0),
        }
    }

    fn parse<R: Read>(&mut self, r: R, size_hint: u64) -> PResult {
        let mut sc = Scanner::new(r, size_hint);
        // Open elements (start tags not yet closed), for the unmatched-end-tag check.
        let mut depth = 0usize;
        loop {
            // Fast path: the common cell element is recognised directly in the buffer.
            if self.cf_cap.is_none()
                && self.dv_cap.is_none()
                && !self.in_cell
                && self.cap == Cap::None
                && !sc.in_cdata()
            {
                let w = sc.window().map_err(io_err)?;
                if w.starts_with(b"<c ") {
                    if let Some(n) = self.fast_cell(w)? {
                        sc.consume(n);
                        continue;
                    }
                }
            }
            let Some(unit) = sc.next_unit().map_err(scan_err)? else {
                return Ok(());
            };
            let bytes = sc.slice(unit);
            match unit.kind {
                // Character data is used as is (entities are resolved later, per cell), so no
                // reader is needed; a reader would also strip a leading byte order mark.
                Kind::Text => {
                    if self.runs.capturing() {
                        let t = BytesText::from_escaped(String::from_utf8_lossy(bytes));
                        self.runs.feed(&Event::Text(t));
                    }
                    if self.capturing() {
                        let t = BytesText::from_escaped(String::from_utf8_lossy(bytes));
                        self.event(Event::Text(t))?;
                    } else if self.cap != Cap::None {
                        self.push_text(bytes);
                    }
                }
                Kind::CData => {
                    if self.runs.capturing() {
                        let t = BytesCData::new(String::from_utf8_lossy(bytes));
                        self.runs.feed(&Event::CData(t));
                    }
                    if self.capturing() {
                        let t = BytesCData::new(String::from_utf8_lossy(bytes));
                        self.event(Event::CData(t))?;
                    } else if self.cap != Cap::None {
                        self.cdata_text(bytes);
                    }
                }
                // Markup goes through quick-xml, one unit at a time, so its handling of
                // attributes, namespaces and malformed input is unchanged.
                Kind::Markup => {
                    let mut x = Reader::from_reader(bytes);
                    let c = x.config_mut();
                    c.trim_text(false);
                    c.check_end_names = false;
                    c.check_comments = false;
                    // A fresh reader knows no open elements: say when an end tag is stray.
                    c.allow_unmatched_ends = depth > 0;
                    let ev = x.read_event().map_err(xml_err)?;
                    // The unit is exactly one construct: never drop bytes silently.
                    if x.buffer_position() != bytes.len() as u64 {
                        return Err(CoreError::Parse(
                            "xml: unexpected content after a markup construct".into(),
                        )
                        .into());
                    }
                    match ev {
                        Event::Start(_) => depth += 1,
                        Event::End(_) => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                    self.event(ev)?;
                }
            }
        }
    }

    /// Whether an element is being captured whole, its text included.
    fn capturing(&self) -> bool {
        self.cf_cap.is_some() || self.dv_cap.is_some() || self.ext_cap.is_some()
    }

    /// Appends CDATA content to the captured text, escaped like the rest of the raw text.
    fn cdata_text(&mut self, content: &[u8]) {
        let esc = quick_xml::escape::escape(String::from_utf8_lossy(content)).into_owned();
        self.push_text(esc.as_bytes());
    }

    /// Handles one XML event.
    fn event(&mut self, ev: Event<'_>) -> PResult {
        if self.in_cell && self.has_is && self.rph == 0 {
            self.runs.feed(&ev);
        }
        if self.cf_cap.is_some() {
            // An abandoned capture (malformed or truncated input) falls through: the event
            // that ended it is handled like any other, so nothing after it is missed.
            if self.cf_event(&ev) != Capture::Abort {
                return Ok(());
            }
        }
        if self.dv_cap.is_some() && self.dv_event(&ev) != Capture::Abort {
            return Ok(());
        }
        if self.filter_cap.is_some() && self.filter_event(&ev) != Capture::Abort {
            return Ok(());
        }
        if self.ext_cap.is_some() && self.ext_event(&ev) != Capture::Abort {
            return Ok(());
        }
        if let Event::Start(ref e) | Event::Empty(ref e) = ev {
            if self.ext_start(e) {
                self.ext_cap = Some(crate::x14::ExtCapture::new(&self.ext_ns));
                self.ext_event(&ev);
                return Ok(());
            }
            if self.ext_depth == 0 && e.local_name().as_ref() == b"autoFilter" && self.view.is_own()
            {
                self.filter_cap = Some(RawCapture::new(MAX_FILTER_BYTES, DV_STOP));
                self.filter_at = SheetFilter::place(e);
                self.filter_event(&ev);
                return Ok(());
            }
            if self.ext_depth == 0 && e.local_name().as_ref() == b"dataValidation" {
                let mut c = RawCapture::new(MAX_DV_BYTES, DV_STOP);
                if c.feed(&ev) == Capture::Done {
                    self.dv_cap = Some(c);
                    self.dv_done();
                } else {
                    self.dv_cap = Some(c);
                }
                return Ok(());
            }
        }
        match ev {
            Event::Start(ref e)
                if self.ext_depth == 0 && e.local_name().as_ref() == b"conditionalFormatting" =>
            {
                let mut c = RawCapture::new(MAX_CF_BYTES, CF_STOP);
                c.feed(&ev);
                self.cf_cap = Some(c);
            }
            Event::Start(ref e) => self.start(e, false)?,
            Event::Empty(ref e) => self.start(e, true)?,
            Event::End(ref e) => {
                let ln = e.local_name();
                match ln.as_ref() {
                    b"v" | b"f" => self.cap = Cap::None,
                    b"t" => {
                        if self.cap == Cap::IsT {
                            self.cap = Cap::None
                        }
                    }
                    b"rPh" => self.rph = self.rph.saturating_sub(1),
                    name if matches!(self.cap, Cap::Header(_)) => {
                        if let Cap::Header(i) = std::mem::replace(&mut self.cap, Cap::None) {
                            if !self.view.header(i, &self.header) {
                                self.feature("a page header or footer (longer than Excel allows)");
                            }
                        }
                        self.view.end(name);
                    }
                    b"customSheetViews" => self.view.end(ln.as_ref()),
                    b"extLst" => self.ext_depth = self.ext_depth.saturating_sub(1),
                    b"c" => self.end_cell()?,
                    b"row" => self.end_row()?,
                    _ => {}
                }
            }
            Event::Text(ref t) => {
                if self.cap != Cap::None {
                    self.push_text(t.as_ref());
                }
            }
            Event::CData(ref t) if self.cap != Cap::None => self.cdata_text(t.as_ref()),
            _ => {}
        }
        Ok(())
    }

    /// Fast path for `<c r=".." s=".." t=".."/>` and `<c r=".." s=".." t=".."><v>..</v></c>`
    /// (attributes in any order, only `r`, `s` and `t`, plain double-quoted values). Returns the
    /// bytes consumed, or `None` (nothing touched) when the cell is anything else (formulas,
    /// inline strings, other attributes, namespaces, whitespace variants ...), which the generic
    /// path then handles. For these shapes it performs exactly the steps of the generic path:
    /// `begin_cell`, the `<v>` text capture, `end_cell`.
    fn fast_cell(&mut self, w: &[u8]) -> std::result::Result<Option<usize>, Stop> {
        let mut pos = None;
        let mut bad_ref = false;
        let mut t: &[u8] = b"";
        let mut style = 0;
        let mut i = 3;
        // Attributes.
        let empty = loop {
            let (Some(&name), Some(b'='), Some(b'"')) = (w.get(i), w.get(i + 1), w.get(i + 2))
            else {
                return Ok(None);
            };
            let vs = i + 3;
            let Some(len) = memchr::memchr(b'"', &w[vs..]) else {
                return Ok(None);
            };
            let v = &w[vs..vs + len];
            if v.contains(&b'&') || v.contains(&b'<') {
                return Ok(None);
            }
            match name {
                b'r' => match parse_cell_ref(v) {
                    Some(p) => pos = Some(p),
                    None => bad_ref = true,
                },
                b't' => t = v,
                b's' => style = attr_u32(v).unwrap_or(0),
                _ => return Ok(None),
            }
            i = vs + len + 1;
            match w.get(i) {
                Some(b' ') => i += 1,
                Some(b'>') => break false,
                Some(b'/') if w.get(i + 1) == Some(&b'>') => break true,
                _ => return Ok(None),
            }
        };
        // Content.
        let (text, used) = if empty {
            (None, i + 2)
        } else {
            let body = &w[i + 1..];
            if !body.starts_with(b"<v>") {
                return Ok(None);
            }
            let Some(l) = memchr::memchr(b'<', &body[3..]) else {
                return Ok(None);
            };
            let text = &body[3..3 + l];
            if !body[3 + l..].starts_with(b"</v></c>") || text.len() > MAX_TEXT_BYTES {
                return Ok(None);
            }
            (Some(text), i + 1 + 3 + l + 8)
        };
        // Committed: same steps as the generic path.
        self.begin_cell_with(pos, bad_ref, cell_type(t), style, 0);
        if self.in_cell {
            if let Some(text) = text {
                self.has_v = true;
                self.v.clear();
                self.v.extend_from_slice(text);
            }
        }
        self.end_cell()?;
        Ok(Some(used))
    }

    /// Links shared-formula dependents that appeared before their master cell.
    fn resolve_pending(&mut self) {
        if self.pending_deps.is_empty() {
            return;
        }
        let mut lost = 0u64;
        {
            let mut d = self.sheet.data.write();
            let b0 = d.bytes();
            for (row, col, si) in self.pending_deps.drain(..) {
                match self.si_map.get(&si) {
                    Some(&g) => d.set_formula_group(row, col, g),
                    None => lost += 1,
                }
            }
            self.book.budget.charge(d.bytes() as isize - b0 as isize);
        }
        if lost > 0 {
            self.book.warnings.lock().push(format!(
                "sheet '{}': {lost} shared-formula cells reference a missing master formula \
                 (kept as values)",
                self.sheet.name
            ));
        }
    }

    fn finish_diagnostics(&mut self) {
        let mut w = Vec::new();
        if self.too_long > 0 {
            w.push(format!(
                "sheet '{}': {} cells longer than {} characters (kept; Excel truncates them)",
                self.sheet.name, self.too_long, MAX_CELL_CHARS
            ));
        }
        if self.truncated > 0 {
            w.push(format!(
                "sheet '{}': {} cells over {} MB were truncated",
                self.sheet.name,
                self.truncated,
                MAX_TEXT_BYTES >> 20
            ));
        }
        // With an incomplete shared-string table (budget) the missing ids are expected.
        if self.bad_sst > 0 && !self.book.sst.budget_stopped() {
            w.push(format!(
                "sheet '{}': {} cells reference missing shared strings",
                self.sheet.name, self.bad_sst
            ));
        }
        if self.bad_cells > 0 {
            w.push(format!(
                "sheet '{}': {} cells with a malformed or out-of-grid reference were skipped",
                self.sheet.name, self.bad_cells
            ));
            self.feature("unreadable cells (skipped while loading)");
        }
        // The part ended inside them.
        if self.ext_cap.take().is_some() {
            self.feature(self.ext_kind);
        }
        let (merges, bad_merges) = clean_merges(std::mem::take(&mut self.merges));
        if bad_merges + self.bad_merge_refs > 0 || self.merges_over {
            w.push(format!(
                "sheet '{}': {} invalid, overlapping or excess merged ranges were ignored",
                self.sheet.name,
                bad_merges + self.bad_merge_refs + self.merges_over as usize
            ));
        }
        let mut rows = std::mem::take(&mut self.row_styles);
        rows.sort_by_key(|r| r.0);
        rows.dedup_by_key(|r| r.0);
        *self.sheet.layout.lock() = Layout {
            merges,
            col_styles: clean_col_runs(std::mem::take(&mut self.col_runs)),
            row_styles: rows,
            col_widths: std::mem::take(&mut self.col_widths),
        };
        self.book.warnings.lock().extend(w);
        *self.sheet.features.lock() = std::mem::take(&mut self.features);
        let cf = std::mem::take(&mut self.cf_bytes);
        let mut keep = std::mem::take(&mut self.keep);
        keep.layout = std::mem::take(&mut self.view).finish();
        if !cf.is_empty() && !keep.cf_overflow {
            keep.cond_formats = Some(Arc::from(cf));
        }
        *self.sheet.kept.lock() = keep;
    }

    fn push_text(&mut self, t: &[u8]) {
        let dst = match self.cap {
            Cap::V => &mut self.v,
            Cap::F => &mut self.f,
            Cap::IsT => {
                if self.rph > 0 {
                    return;
                }
                &mut self.is
            }
            Cap::Header(_) => &mut self.header,
            Cap::None => return,
        };
        if dst.len() + t.len() > MAX_TEXT_BYTES {
            // Once per cell, however many pieces the text arrives in.
            if !self.trunc_counted {
                self.truncated += 1;
                self.trunc_counted = true;
            }
            let room = MAX_TEXT_BYTES.saturating_sub(dst.len());
            dst.extend_from_slice(&t[..room.min(t.len())]);
        } else {
            dst.extend_from_slice(t);
        }
    }

    fn start(&mut self, e: &BytesStart<'_>, empty: bool) -> PResult {
        let ln = e.local_name();
        match ln.as_ref() {
            b"c" => {
                self.begin_cell(e)?;
                if empty {
                    self.end_cell()?;
                }
            }
            b"v" if self.in_cell => {
                self.has_v = true;
                self.v.clear();
                if !empty {
                    self.cap = Cap::V;
                }
            }
            b"f" if self.in_cell => self.begin_formula(e, empty),
            b"is" if self.in_cell => {
                self.has_is = true;
                self.is.clear();
                self.runs.reset();
            }
            b"t" if self.in_cell && self.has_is && !empty => self.cap = Cap::IsT,
            b"rPh" if !empty => self.rph += 1,
            b"row" => {
                self.begin_row(e)?;
                if empty {
                    self.end_row()?;
                }
            }
            b"col" => {
                let (mut min, mut max, mut style) = (None, None, 0);
                let (mut width, mut custom) = (None::<f32>, false);
                let mut fmt = LineFormat::default();
                for a in e.attributes().with_checks(false).flatten() {
                    match a.key.local_name().as_ref() {
                        b"min" => min = attr_u32(&a.value),
                        b"max" => max = attr_u32(&a.value),
                        b"width" => {
                            width = std::str::from_utf8(&a.value)
                                .ok()
                                .and_then(|v| v.trim().parse::<f32>().ok())
                                .filter(|w| w.is_finite() && *w > 0.0 && *w < 1000.0)
                        }
                        b"customWidth" => custom = matches!(a.value.as_ref(), b"1" | b"true"),
                        b"style" => style = attr_u32(&a.value).unwrap_or(0),
                        k => line_attr(&mut fmt, k, &a.value),
                    }
                }
                if let (Some(min @ 1..=MAX_COLS_XLSX), Some(max)) = (min, max) {
                    if min <= max {
                        self.view.cols(min - 1, max.min(MAX_COLS_XLSX) - 1, fmt);
                    }
                }
                // Some writers do not say that a width is set by hand: one that differs from
                // the default is, except on the last columns, which only carry a format.
                let other = |w: f32| {
                    max.is_some_and(|m| m < MAX_COLS_XLSX)
                        && (w - self.view.default_width()).abs() > 0.05
                };
                let width = width.filter(|w| custom || other(*w));
                if let (Some(min), Some(max), Some(w)) = (min, max, width) {
                    if min >= 1
                        && min <= max
                        && min - 1 < MAX_COLS_XLSX
                        && self.col_widths.len() < MAX_COLS_XLSX as usize
                    {
                        self.col_widths
                            .push((min - 1, (max - 1).min(MAX_COLS_XLSX - 1), w));
                    }
                }
                if let (Some(min), Some(max)) = (min, max) {
                    let st = self.book.styles.map(style);
                    let last = MAX_COLS_XLSX - 1;
                    if st != 0
                        && min >= 1
                        && min <= max
                        && min - 1 <= last
                        && self.col_runs.len() < MAX_COLS_XLSX as usize
                    {
                        self.col_runs.push((min - 1, (max - 1).min(last), st));
                    }
                }
            }
            b"mergeCell" if self.ext_depth == 0 => {
                let range = e
                    .attributes()
                    .with_checks(false)
                    .flatten()
                    .find(|a| a.key.local_name().as_ref() == b"ref")
                    .and_then(|a| parse_range_ref(&a.value));
                match range {
                    Some((r0, c0, r1, c1)) if self.merges.len() < MAX_MERGES => {
                        self.merges.push(CellRange {
                            r0: r0.min(r1) as Row,
                            c0: c0.min(c1),
                            r1: r0.max(r1) as Row,
                            c1: c0.max(c1),
                        });
                    }
                    Some(_) => self.merges_over = true,
                    None => self.bad_merge_refs += 1,
                }
            }
            b"dimension" => {
                // `ref="A1:T1048576"` (or a single cell): the last row, 1-based.
                if let Some(v) = e
                    .attributes()
                    .with_checks(false)
                    .flatten()
                    .find(|a| a.key.local_name().as_ref() == b"ref")
                {
                    let v = v.value.as_ref();
                    let last = v.rsplit(|&b| b == b':').next().unwrap_or(v);
                    self.dim_rows = parse_cell_ref(last).map(|(r, _)| r + 1);
                }
            }
            b"extLst" => {
                if !empty {
                    self.ext_depth += 1;
                }
            }
            // An empty block has no rules. Extended (x14) rules are captured before this; those
            // that get here are not where they belong, or their capture was given up.
            b"conditionalFormatting" if self.ext_depth == 0 => {}
            b"conditionalFormatting" | b"conditionalFormattings" => {
                self.feature("conditional formatting (extended rules)")
            }
            b"legacyDrawing" => {
                self.keep.legacy_rid = e
                    .attributes()
                    .with_checks(false)
                    .flatten()
                    .find(|a| a.key.local_name().as_ref() == b"id")
                    .map(|a| String::from_utf8_lossy(&a.value).into_owned());
            }
            // Like the extended conditional formats above.
            b"dataValidations" | b"dataValidation" if self.ext_depth > 0 => {
                self.feature("data validation (extended rules)")
            }
            b"hyperlink" if self.ext_depth == 0 => self.read_hyperlink(e),
            b"sheetProtection" | b"protectedRanges" => self.feature("sheet protection"),
            b"sparklineGroups" => self.feature("sparklines"),
            // Excel tables are read from their parts and written back (`crate::tables`).
            _ if self.ext_depth == 0 && !self.in_cell => {
                if let Some(i) = self.view.start(e, empty) {
                    self.header.clear();
                    self.cap = Cap::Header(i);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Follows the namespaces and the nesting of the worksheet's extensions; whether `e` starts
    /// the extended conditional formats or validations. Other extensions are reported here.
    fn ext_start(&mut self, e: &BytesStart<'_>) -> bool {
        let ln = e.local_name();
        let name = ln.as_ref();
        let content = std::mem::take(&mut self.ext_content);
        match name {
            b"worksheet" if self.ext_depth == 0 => {
                crate::x14::declare(&mut self.root_ns, e);
                return false;
            }
            b"extLst" if self.ext_depth == 0 && !self.in_cell => {
                self.ext_ns.clone_from(&self.root_ns);
                crate::x14::declare(&mut self.ext_ns, e);
                self.ext_list_ns.clone_from(&self.ext_ns);
                return false;
            }
            b"ext" if self.ext_depth == 1 => {
                self.ext_ns.clone_from(&self.ext_list_ns);
                crate::x14::declare(&mut self.ext_ns, e);
                self.ext_content = true;
                return false;
            }
            _ => {}
        }
        if self.ext_depth != 1 || !content {
            return false;
        }
        match name {
            b"conditionalFormattings" => {
                self.ext_kind = "conditional formatting (extended rules)";
                true
            }
            b"dataValidations" => {
                self.ext_kind = "data validation (extended rules)";
                true
            }
            // Reported where they are met, or with the parts they need.
            b"sparklineGroups" | b"slicerList" | b"timelineRefs" => false,
            _ => {
                self.feature("worksheet extensions this version does not know");
                false
            }
        }
    }

    /// Feeds one event to the running capture of extended rules; reads them when it is done.
    fn ext_event(&mut self, ev: &Event<'_>) -> Capture {
        let Some(cap) = self.ext_cap.as_mut() else {
            return Capture::Abort;
        };
        let res = cap.feed(ev);
        if res == Capture::More {
            return res;
        }
        let raw = self.ext_cap.take().filter(|_| res == Capture::Done);
        let rules = raw
            .and_then(|c| c.finish())
            .map(|raw| crate::x14::parse(&raw));
        let formats = rules
            .as_ref()
            .map_or(0, |r| r.formats.iter().map(|f| f.size()).sum::<usize>());
        let vals = rules
            .as_ref()
            .map_or(0, |r| r.validations.iter().map(|v| v.size()).sum::<usize>());
        self.ext_bytes += formats + vals;
        match rules {
            Some(r) if self.ext_bytes <= MAX_EXT_HELD => {
                self.keep.ext_formats.extend(r.formats);
                self.keep.ext_validations.extend(r.validations);
                if r.lost {
                    self.feature(self.ext_kind);
                }
                if r.cut {
                    self.feature(
                        "some settings of extended rules (this version does not know them)",
                    );
                }
            }
            _ => self.feature(self.ext_kind),
        }
        res
    }

    /// Feeds one event to the running `<autoFilter>` capture; stores it when done.
    fn filter_event(&mut self, ev: &Event<'_>) -> Capture {
        let Some(cap) = self.filter_cap.as_mut() else {
            return Capture::Abort;
        };
        let res = cap.feed(ev);
        if res != Capture::More {
            let raw = self.filter_cap.take().map(|c| c.out).unwrap_or_default();
            let f = SheetFilter::read(&raw);
            // Nothing is left of one that is too long, and one cut short may lack a setting.
            let f = f
                .ok()
                .filter(|_| res == Capture::Done)
                .ok_or(self.filter_at);
            if f.is_err() {
                self.feature("autofilter");
            }
            self.view.filter(f);
        }
        res
    }

    /// Feeds one event to the running `<dataValidation>` capture; stores it when done.
    fn dv_event(&mut self, ev: &Event<'_>) -> Capture {
        let Some(cap) = self.dv_cap.as_mut() else {
            return Capture::Abort;
        };
        let res = cap.feed(ev);
        match res {
            Capture::More => {}
            Capture::Abort => {
                self.dv_cap = None;
                self.keep.dv_lost = true;
            }
            Capture::Done => self.dv_done(),
        }
        res
    }

    /// The captured `<dataValidation>` is complete: parse and keep it.
    fn dv_done(&mut self) {
        let Some(cap) = self.dv_cap.take() else {
            return;
        };
        if cap.overflow {
            self.keep.dv_lost = true;
            return;
        }
        match parse_validation(&cap.out) {
            Some(v) => {
                self.dv_bytes += v.size();
                if self.dv_bytes > MAX_DV_BYTES {
                    self.keep.dv_lost = true;
                } else {
                    self.keep.validations.push(v);
                }
            }
            // No readable range: nothing it applies to.
            None => self.keep.dv_lost = true,
        }
    }

    /// Reads one `<hyperlink>` (attributes only).
    fn read_hyperlink(&mut self, e: &BytesStart<'_>) {
        let (mut range, mut rid) = (None, None);
        let (mut location, mut display, mut tooltip) = (None, None, None);
        for a in e.attributes().with_checks(false).flatten() {
            let Ok(v) = a.unescape_value() else {
                continue;
            };
            let v = v.into_owned();
            match a.key.local_name().as_ref() {
                b"ref" => range = crate::util::parse_rect(v.as_bytes()),
                b"id" => rid = Some(v),
                b"location" => location = Some(v),
                b"display" => display = Some(v),
                b"tooltip" => tooltip = Some(v),
                _ => {}
            }
        }
        let Some(range) = range else {
            self.keep.link_lost = true;
            return;
        };
        let link = KeptHyperlink {
            range,
            target: None,
            location,
            display,
            tooltip,
        };
        self.link_bytes += link.size();
        if self.link_bytes > MAX_LINK_BYTES {
            self.keep.link_lost = true;
            return;
        }
        self.keep.links.push(link);
        self.keep.link_rids.push(rid);
    }

    /// Feeds one event to the running `<conditionalFormatting>` capture; stores it when done.
    /// An abandoned capture drops the sheet's conditional formats (and reports it).
    fn cf_event(&mut self, ev: &Event<'_>) -> Capture {
        let Some(cap) = self.cf_cap.as_mut() else {
            return Capture::Abort;
        };
        let res = cap.feed(ev);
        match res {
            Capture::More => {}
            Capture::Abort => {
                self.cf_cap = None;
                self.keep.cf_overflow = true;
                self.feature("conditional formatting");
            }
            Capture::Done => {
                let cap = self
                    .cf_cap
                    .take()
                    .unwrap_or_else(|| RawCapture::new(0, CF_STOP));
                if cap.overflow || self.cf_bytes.len() + cap.out.len() > MAX_CF_BYTES {
                    self.keep.cf_overflow = true;
                    self.cf_bytes = Vec::new();
                    self.feature("conditional formatting");
                } else if !self.keep.cf_overflow {
                    self.cf_bytes.extend_from_slice(&cap.out);
                }
            }
        }
        res
    }

    fn begin_row(&mut self, e: &BytesStart<'_>) -> PResult {
        let mut row = None;
        let (mut rstyle, mut custom) = (0, false);
        let (mut ht, mut custom_ht) = (None, false);
        let mut fmt = LineFormat::default();
        for a in e.attributes().with_checks(false).flatten() {
            match a.key.local_name().as_ref() {
                b"r" => row = attr_u32(&a.value),
                b"s" => rstyle = attr_u32(&a.value).unwrap_or(0),
                b"customFormat" => custom = matches!(a.value.as_ref(), b"1" | b"true"),
                b"ht" => ht = Some(a.value),
                b"customHeight" => custom_ht = matches!(a.value.as_ref(), b"1" | b"true"),
                k => line_attr(&mut fmt, k, &a.value),
            }
        }
        // A malformed `r` (row 0, garbage) or a row past the grid skips the row's unreferenced
        // cells instead of failing the whole sheet.
        let r = match row {
            Some(r) if r >= 1 => Some(r - 1),
            Some(_) => None,
            None => Some(self.next_row),
        };
        match r.filter(|&r| (r as u64) < MAX_ROWS_XLSX) {
            Some(r) => {
                self.cur_row = r;
                self.next_row = r + 1;
                self.skip_row = false;
                self.row_style = 0;
                self.view.row(r, ht.as_deref().filter(|_| custom_ht), fmt);
                if custom && rstyle != 0 && self.row_styles.len() < MAX_ROWS_XLSX as usize {
                    let st = self.book.styles.map(rstyle);
                    if st != 0 {
                        self.row_style = st;
                        self.row_styles.push((r as Row, st));
                    }
                }
            }
            None => self.skip_row = true,
        }
        self.next_col = 0;
        Ok(())
    }

    fn end_row(&mut self) -> PResult {
        self.rows_seen += 1;
        self.batch_rows += 1;
        let limit = if self.first_done {
            BATCH_ROWS
        } else {
            FIRST_ROWS
        };
        if self.batch_rows >= limit || self.staged.len() >= BATCH_CELLS {
            self.commit()?;
        }
        Ok(())
    }

    fn begin_cell(&mut self, e: &BytesStart<'_>) -> PResult {
        let mut pos = None;
        let mut bad_ref = false;
        let mut t = CellT::N;
        let mut style = 0;
        let mut cm = 0;
        for a in e.attributes().with_checks(false).flatten() {
            match a.key.local_name().as_ref() {
                b"r" => match parse_cell_ref(&a.value) {
                    Some(p) => pos = Some(p),
                    None => bad_ref = true,
                },
                b"t" => t = cell_type(&a.value),
                b"s" => style = attr_u32(&a.value).unwrap_or(0),
                b"cm" => cm = attr_u32(&a.value).unwrap_or(0),
                _ => {}
            }
        }
        self.begin_cell_with(pos, bad_ref, t, style, cm);
        Ok(())
    }

    /// Starts a cell from its parsed attributes (shared by the generic and the fast path).
    fn begin_cell_with(
        &mut self,
        pos: Option<(Row, Col)>,
        bad_ref: bool,
        t: CellT,
        style: u32,
        cm: u32,
    ) {
        self.trunc_counted = false;
        self.c_t = t;
        self.c_style = style;
        self.c_cm = cm;
        let (row, col) = match pos {
            Some((r, c)) => (r, c),
            None if self.skip_row => (MAX_ROWS_XLSX, 0),
            None => (self.cur_row as u64, self.next_col),
        };
        self.has_v = false;
        self.has_is = false;
        self.has_f = false;
        self.cap = Cap::None;
        if bad_ref || row >= MAX_ROWS_XLSX || col >= MAX_COLS_XLSX {
            // Skip the cell (its children are parsed but `end_cell` ignores them).
            self.bad_cells += 1;
            self.in_cell = false;
            self.next_col = self.next_col.saturating_add(1);
            return;
        }
        self.c_row = row as u32;
        self.c_col = col;
        self.next_col = col + 1;
        self.in_cell = true;
        self.f_si = None;
        self.f_kind = FKind::Normal;
    }

    fn begin_formula(&mut self, e: &BytesStart<'_>, empty: bool) {
        self.has_f = true;
        self.f.clear();
        self.f_kind = FKind::Normal;
        self.f_si = None;
        self.f_ref = None;
        for a in e.attributes().with_checks(false).flatten() {
            match a.key.local_name().as_ref() {
                b"t" => {
                    self.f_kind = match a.value.as_ref() {
                        b"shared" => FKind::Shared,
                        b"array" => FKind::Array,
                        b"dataTable" => FKind::DataTable,
                        _ => FKind::Normal,
                    }
                }
                b"si" => self.f_si = attr_u32(&a.value),
                b"ref" => self.f_ref = parse_range_ref(&a.value),
                _ => {}
            }
        }
        if !empty {
            self.cap = Cap::F;
        }
    }

    /// Interns a cell's text within the memory budget. When the budget refuses it, the cell is
    /// left empty and `end_cell` stops the load (the batch is discarded).
    /// Remembers that the text cell at (`row`, `col`) holds rich-text entry `rid`.
    fn keep_rich(&mut self, row: u32, col: u32, rid: u32) {
        if self.book.sst.rich.admit_cell() {
            self.sheet.rich.lock().insert(rich_key(row, col), rid);
        }
    }

    fn text_cell(&mut self, s: String) -> Cell {
        let id = self.book.budget.intern(&mut self.book.pool.write(), &s);
        match id {
            Some(id) => {
                if utf16_len(&s) > MAX_CELL_CHARS {
                    self.too_long += 1;
                }
                Cell::Text(id)
            }
            None => {
                self.pool_refused = true;
                Cell::Empty
            }
        }
    }

    fn number_cell(&mut self) -> Cell {
        let raw = self.v.trim_ascii();
        match fast_float2::parse::<f64, _>(raw) {
            Ok(x) if x.is_finite() => Cell::Number(x),
            _ => {
                let s = decode_text(&self.v);
                self.text_cell(s)
            }
        }
    }

    fn end_cell(&mut self) -> PResult {
        if !self.in_cell {
            return Ok(());
        }
        self.in_cell = false;
        self.cap = Cap::None;
        let (row, col) = (self.c_row, self.c_col);
        let cell = match self.c_t {
            CellT::N if self.has_v => self.number_cell(),
            CellT::N => Cell::Empty,
            CellT::S if self.has_v => {
                let idx = attr_u32(self.v.trim_ascii());
                let hit = idx.map(|i| {
                    self.book
                        .sst
                        .get(i as usize, &mut self.sst_cache, || given_up(self.sheet))
                });
                match hit {
                    Some(Lookup::Id(id)) => {
                        if self.book.sst.rich.any() {
                            match idx.and_then(|i| self.book.sst.rich.for_sst(i)) {
                                Some(crate::rich::NOT_KEPT) => self.book.sst.rich.note_dropped(),
                                Some(rid) => self.keep_rich(row, col, rid),
                                None => {}
                            }
                        }
                        Cell::Text(id)
                    }
                    // The shared strings are cut short (still parsing, then ended) by the
                    // memory budget: the rest of the sheet cannot be shown, as if the budget
                    // had refused this row.
                    Some(Lookup::Missing) if self.book.sst.budget_stopped() => {
                        return Err(Stop::Budget)
                    }
                    Some(Lookup::Failed(e)) => return Err(Stop::Core(e.to_core())),
                    Some(Lookup::Missing) | None => {
                        self.bad_sst += 1;
                        Cell::Empty
                    }
                }
            }
            CellT::S => Cell::Empty,
            CellT::Str if self.has_v => {
                let s = decode_text(&self.v);
                self.text_cell(s)
            }
            CellT::Str => Cell::Empty,
            CellT::B if self.has_v => match self.v.trim_ascii() {
                b"1" => Cell::Bool(true),
                b"0" => Cell::Bool(false),
                t if t.eq_ignore_ascii_case(b"true") => Cell::Bool(true),
                t if t.eq_ignore_ascii_case(b"false") => Cell::Bool(false),
                _ => {
                    let s = decode_text(&self.v);
                    self.text_cell(s)
                }
            },
            CellT::B => Cell::Empty,
            CellT::E if self.has_v => {
                let s = decode_text(&self.v);
                match ErrorKind::parse(s.trim()) {
                    Some(k) => Cell::Error(k),
                    None => self.text_cell(s),
                }
            }
            CellT::E => Cell::Empty,
            CellT::Inline if self.has_is => {
                let s = decode_text(&self.is);
                let cell = self.text_cell(s);
                if matches!(cell, Cell::Text(_)) && self.runs.formatted {
                    match self.runs.runs().and_then(|r| self.book.sst.rich.add(r)) {
                        Some(rid) => self.keep_rich(row, col, rid),
                        None => self.book.sst.rich.note_dropped(),
                    }
                }
                cell
            }
            CellT::Inline if self.has_v => {
                let s = decode_text(&self.v);
                self.text_cell(s)
            }
            CellT::Inline => Cell::Empty,
            CellT::D if self.has_v => {
                let s = decode_text(&self.v);
                match iso8601_to_serial(&s, self.book.date_system) {
                    Some(x) => Cell::Number(x),
                    None => self.text_cell(s),
                }
            }
            CellT::D => Cell::Empty,
        };
        let mut has_formula = false;
        if self.has_f {
            let text: Box<str> = if self.f.is_empty() {
                "".into()
            } else {
                strip_xlfn(&decode_text(&self.f)).into_boxed_str()
            };
            let stage = match (self.f_kind, self.f_si) {
                (FKind::DataTable, _) => {
                    self.feature("data tables (what-if analysis)");
                    None
                }
                (FKind::Shared, Some(si)) if !text.is_empty() => Some(FStage::Master(si, text)),
                (FKind::Shared, Some(si)) => Some(FStage::Dep(si)),
                _ if !text.is_empty() => Some(FStage::Own(text)),
                _ => None,
            };
            if let (FKind::Array, Some((_, _, r2, c2)), Some(FStage::Own(_))) =
                (self.f_kind, self.f_ref, &stage)
            {
                // Only the anchor carries the text; Excel writes the anchor at the range's
                // top-left, so the cell's own position is authoritative.
                let dynamic = self.c_cm != 0
                    && self
                        .book
                        .dynamic_cm
                        .get(self.c_cm as usize - 1)
                        .copied()
                        .unwrap_or(false);
                self.astaged
                    .push((row, col, r2.max(row), c2.max(col), dynamic));
            }
            if let Some(s) = stage {
                has_formula = true;
                self.batch_bytes += ESTIMATE_PER_FORMULA
                    + match &s {
                        FStage::Own(t) | FStage::Master(_, t) => t.len(),
                        FStage::Dep(_) => 0,
                    };
                self.fstaged.push((row, col, s));
            }
        }
        if self.pool_refused {
            return Err(Stop::Budget);
        }
        let mut style = self.book.styles.map(self.c_style);
        if style == 0 && cell == Cell::Empty && !has_formula && self.line_is_styled(col) {
            style = self.book.styles.own_default;
        }
        if cell != Cell::Empty || style != 0 || has_formula {
            self.staged.push(Staged {
                row,
                col,
                val: cell.encode(),
                style,
            });
            self.batch_bytes += ESTIMATE_PER_CELL;
            self.max_row = self.max_row.max(row as u64 + 1);
            self.max_col = self.max_col.max(col + 1);
        }
        if self.batch_bytes - self.batch_reserved >= RESERVE_STEP && !self.admit() {
            return Err(Stop::Budget);
        }
        Ok(())
    }

    /// Whether the current row, or column `col`, has a format for its empty cells.
    fn line_is_styled(&self, col: Col) -> bool {
        // The runs of columns are in order.
        let i = self.col_runs.partition_point(|r| r.1 < col);
        self.row_style != 0 || self.col_runs.get(i).is_some_and(|r| r.0 <= col)
    }

    /// Reserves the unreserved part of the staged batch against the memory budget (one CAS).
    /// Nothing to reserve (an empty batch) always succeeds, so a sheet whose remaining rows are
    /// empty is not reported truncated.
    fn admit(&mut self) -> bool {
        let need = self.batch_bytes - self.batch_reserved;
        if need == 0 || self.book.budget.try_reserve(need) {
            self.batch_reserved = self.batch_bytes;
            true
        } else {
            false
        }
    }

    /// Applies the (fully reserved) staged batch and settles its reservation exactly.
    fn apply_reserved(&mut self) {
        let actual = self.apply();
        self.book.budget.settle(self.batch_reserved, actual);
        self.batch_bytes = 0;
        self.batch_reserved = 0;
    }

    /// Drops the staged batch and releases its reservation.
    fn discard(&mut self) {
        self.staged.clear();
        self.fstaged.clear();
        self.astaged.clear();
        self.book.budget.settle(self.batch_reserved, 0);
        self.batch_bytes = 0;
        self.batch_reserved = 0;
    }

    /// Error path: commits the staged rows if the budget admits them, else drops them (false).
    fn apply_if_admitted(&mut self) -> bool {
        if self.admit() {
            self.apply_reserved();
            true
        } else {
            self.discard();
            false
        }
    }

    fn commit(&mut self) -> PResult {
        // Cancelled, or the book and every handle to this sheet were dropped.
        if given_up(self.sheet) {
            return Err(CoreError::Cancelled.into());
        }
        let n = self.staged.len() as u64;
        if let Some(max) = self.book.max_cells {
            let total = self.book.cells.fetch_add(n, Ordering::Relaxed) + n;
            if total > max {
                return Err(CoreError::Unsupported(format!(
                    "workbook has more than {max} populated cells (ReadOptions::max_cells)"
                ))
                .into());
            }
        }
        // Memory budget: charge the strings interned since the last step, reserve the rest of
        // the batch's estimate and settle the exact store growth once applied.
        self.book.budget.charge_pool(&mut self.book.pool.write());
        if !self.admit() {
            return Err(Stop::Budget);
        }
        self.apply_reserved();
        if !self.first_done {
            self.first_done = true;
            self.sheet.mark_first_rows();
        }
        if self.last_wake.elapsed() >= WAKE_EVERY {
            self.last_wake = Instant::now();
            self.book.notify.wake();
        }
        Ok(())
    }

    /// Moves the staged cells and formulas into the sheet and publishes the new extent. Returns
    /// the store's growth in bytes.
    fn apply(&mut self) -> isize {
        let grown;
        {
            let mut d = self.sheet.data.write();
            let b0 = d.bytes();
            for s in self.staged.drain(..) {
                if s.val != EMPTY {
                    d.set(s.row, s.col, s.val);
                }
                if s.style != 0 {
                    d.set_style(s.row, s.col, s.style);
                }
            }
            for (row, col, f) in self.fstaged.drain(..) {
                match f {
                    FStage::Own(t) => d.set_formula_text(row, col, t),
                    FStage::Master(si, t) => {
                        let g = d.add_group(row, col, t);
                        self.si_map.insert(si, g);
                    }
                    FStage::Dep(si) => match self.si_map.get(&si) {
                        Some(&g) => d.set_formula_group(row, col, g),
                        None => self.pending_deps.push((row, col, si)),
                    },
                }
            }
            for (row, col, lr, lc, dynamic) in self.astaged.drain(..) {
                d.set_array(row, col, lr, lc, dynamic);
            }
            grown = d.bytes() as isize - b0 as isize;
        }
        self.sheet.rows.fetch_max(self.max_row, Ordering::AcqRel);
        self.sheet.cols.fetch_max(self.max_col, Ordering::AcqRel);
        self.batch_rows = 0;
        grown
    }
}
