//! `DemoModel`: a `GridModel` test double for UI development, tests and benches.
//!
//! Cell values follow `vg_core::MemTable::synthetic` exactly (numbers in most columns, text in
//! every 4th, sparse blanks) but are computed on demand, so `DemoModel::new(100_000_000, 30)`
//! costs no memory. Edits live in a sparse overlay keyed by source row; sort and filter install a
//! row permutation (capped at [`DEMO_QUERY_MAX_ROWS`] rows, since a demo should not allocate
//! gigabytes). The query helpers here are deliberately simple stand-ins for vg-query.
//!
//! Inserted and deleted rows/columns live in a layout layer between positions and stable
//! *source ids*: a sorted list of runs of consecutive ids (O(structural edits) memory, O(log runs)
//! lookup). Source ids below the original row/column count show the synthetic values; inserted
//! rows/columns get fresh ids above it (so they start blank) and ids are never reused, so edits,
//! which are keyed by `(source row id, source column id)`, follow their cells through inserts and
//! deletes, and a deleted row's edits come back when the layout is restored (undo). Rows cannot
//! be inserted or deleted while a sort/filter view is active (the view is a list of source row
//! ids computed from the layout); columns can.
use parking_lot::{RwLock, RwLockReadGuard};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use vg_core::{
    Cancel, CellFlags, CellRange, CellRef, CellWindow, CmpOp, Col, ColType, ColumnStats, CoreError,
    ErrorKind, GridModel, HistBin, JobCtl, Pred, RangeSummary, SearchQuery, Shape, SortKey,
    SortKind, Value,
};

use crate::selection::{Cursor, NavKey};

/// Largest view the demo sorts or filters (larger tables return `CoreError::Unsupported`).
pub const DEMO_QUERY_MAX_ROWS: u64 = 5_000_000;
/// Rows sampled by demo statistics on bigger tables (the result is then flagged `partial`).
const DEMO_STATS_SAMPLE: u64 = 2_000_000;
/// Cells scanned by a demo selection summary before it switches to sampling.
const DEMO_SUMMARY_MAX_CELLS: u64 = 4_000_000;
/// Cells a Ctrl+Arrow edge scan visits before giving up and jumping to the table end.
const EDGE_SCAN_LIMIT: u64 = 1_000_000;
/// Cells the cancellable (background) edge scan visits before jumping to the table end.
const EDGE_SCAN_LIMIT_BG: u64 = 100_000_000;
/// Cells an edge scan visits between cancellation checks (and lock releases).
const EDGE_CHUNK: u64 = 65_536;
/// Most rows the demo grows to through row inserts.
const DEMO_MAX_ROWS: u64 = 1 << 50;
/// Most columns the demo grows to through column inserts (Excel's limit).
const DEMO_MAX_COLS: u64 = 16_384;
/// Source row id of a position outside the table (always blank).
const NO_ROW: u64 = u64::MAX;
/// Source column id of a position outside the table (always blank).
const NO_COL: Col = Col::MAX;

/// A run of `len` consecutive source ids starting at `id`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Seg {
    id: u64,
    len: u64,
}

/// Positions -> stable source ids, as runs of consecutive ids in position order.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Layout {
    segs: Vec<Seg>,
    /// `starts[i]` is the position of `segs[i]`'s first id.
    starts: Vec<u64>,
    len: u64,
}

impl Layout {
    fn identity(n: u64) -> Self {
        Self::from_runs(&[(0, n)])
    }

    fn from_runs(runs: &[(u64, u64)]) -> Self {
        let mut l = Layout {
            segs: runs.iter().map(|&(id, len)| Seg { id, len }).collect(),
            starts: Vec::new(),
            len: 0,
        };
        l.reindex();
        l
    }

    fn runs(&self) -> Vec<(u64, u64)> {
        self.segs.iter().map(|s| (s.id, s.len)).collect()
    }

    /// Drops empty runs, merges contiguous neighbours and recomputes `starts`/`len`.
    fn reindex(&mut self) {
        let mut merged: Vec<Seg> = Vec::with_capacity(self.segs.len());
        for s in self.segs.drain(..).filter(|s| s.len > 0) {
            match merged.last_mut() {
                Some(last) if last.id.checked_add(last.len) == Some(s.id) => last.len += s.len,
                _ => merged.push(s),
            }
        }
        self.segs = merged;
        self.starts.clear();
        let mut pos = 0u64;
        for s in &self.segs {
            self.starts.push(pos);
            pos += s.len;
        }
        self.len = pos;
    }

    fn get(&self, pos: u64) -> Option<u64> {
        if pos >= self.len {
            return None;
        }
        let i = self.starts.partition_point(|&s| s <= pos) - 1;
        Some(self.segs[i].id + (pos - self.starts[i]))
    }

    /// Ids from position `pos` on, in order (no allocation).
    fn iter_from(&self, pos: u64) -> LayoutIter<'_> {
        if pos >= self.len {
            return LayoutIter {
                segs: &self.segs,
                i: self.segs.len(),
                off: 0,
            };
        }
        let i = self.starts.partition_point(|&s| s <= pos) - 1;
        LayoutIter {
            segs: &self.segs,
            i,
            off: pos - self.starts[i],
        }
    }

    /// Splits the run containing `pos` so that a run starts exactly at `pos`; returns its index
    /// (`segs.len()` when `pos == len`). Leaves `starts` stale: call `reindex` afterwards.
    fn split(&mut self, pos: u64) -> usize {
        let mut start = 0u64;
        for i in 0..self.segs.len() {
            let s = self.segs[i];
            if pos == start {
                return i;
            }
            if pos < start + s.len {
                let head = pos - start;
                self.segs[i].len = head;
                self.segs.insert(
                    i + 1,
                    Seg {
                        id: s.id + head,
                        len: s.len - head,
                    },
                );
                return i + 1;
            }
            start += s.len;
        }
        self.segs.len()
    }

    fn insert(&mut self, pos: u64, id: u64, count: u64) {
        let i = self.split(pos);
        self.segs.insert(i, Seg { id, len: count });
        self.reindex();
    }

    fn delete(&mut self, pos: u64, count: u64) {
        // Splitting at the later position only inserts after `start`, so `start` stays valid.
        let start = self.split(pos);
        let end = self.split(pos + count);
        self.segs.drain(start..end);
        self.reindex();
    }
}

struct LayoutIter<'a> {
    segs: &'a [Seg],
    i: usize,
    off: u64,
}

impl Iterator for LayoutIter<'_> {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        loop {
            let s = self.segs.get(self.i)?;
            if self.off < s.len {
                let id = s.id + self.off;
                self.off += 1;
                return Some(id);
            }
            self.i += 1;
            self.off = 0;
        }
    }
}

/// A consistent snapshot of the view and layouts (cheap `Arc` clones; no lock held).
struct Snap {
    view: Option<Arc<Vec<u64>>>,
    rows: Arc<Layout>,
    cols: Arc<Layout>,
}

impl Snap {
    fn rows_len(&self) -> u64 {
        match &self.view {
            Some(v) => v.len() as u64,
            None => self.rows.len,
        }
    }

    fn row(&self, view_row: u64) -> u64 {
        match &self.view {
            Some(v) => v.get(view_row as usize).copied().unwrap_or(NO_ROW),
            None => self.rows.get(view_row).unwrap_or(NO_ROW),
        }
    }

    fn col(&self, col: Col) -> Col {
        self.cols
            .get(col as u64)
            .map_or(NO_COL, |id| Col::try_from(id).unwrap_or(NO_COL))
    }

    fn cols_len(&self) -> Col {
        Col::try_from(self.cols.len).unwrap_or(NO_COL)
    }
}

#[derive(Clone, Debug)]
struct Edit {
    text: String,
    value: Value,
}

/// GridModel over `vg_core::MemTable::synthetic` values for UI development, tests and benches
/// (no vg-doc needed).
pub struct DemoModel {
    rows: u64,
    cols: Col,
    /// Keyed by (source row id, source column id).
    edits: RwLock<HashMap<(u64, Col), Edit>>,
    /// Lock order: `view`, `row_layout`, `col_layout`, `edits`.
    view: RwLock<Option<Arc<Vec<u64>>>>,
    row_layout: RwLock<Arc<Layout>>,
    col_layout: RwLock<Arc<Layout>>,
    /// Next fresh source row / column id for inserts (never reused).
    next_row_id: AtomicU64,
    next_col_id: AtomicU64,
    epoch: AtomicU64,
}

/// Interprets typed text the way a simple spreadsheet would: numbers, TRUE/FALSE, error
/// literals, empty, otherwise text (formulas stay text in the demo).
pub fn parse_input(text: &str) -> Value {
    let t = text.trim();
    if t.is_empty() {
        return Value::Empty;
    }
    if let Ok(n) = t.parse::<f64>() {
        if n.is_finite() {
            return Value::Number(if n == 0.0 { 0.0 } else { n });
        }
    }
    if t.eq_ignore_ascii_case("TRUE") {
        return Value::Bool(true);
    }
    if t.eq_ignore_ascii_case("FALSE") {
        return Value::Bool(false);
    }
    if let Some(e) = ErrorKind::parse(t) {
        return Value::Error(e);
    }
    Value::Text(text.into())
}

/// Excel General-style number display for a default-width column: at most 11 characters, so
/// 10 significant digits (9 below 1); integers without decimals; scientific notation with six
/// significant digits, trailing zeros trimmed and a signed two-digit exponent (`1.23457E+11`,
/// `1E-10`) from 1e11 up, below 1e-9, or for small values where it keeps more digits than the
/// fixed form (`0.000012345678` shows as `1.23457E-05`). Writes into `out` without allocating
/// beyond its growth.
pub fn format_number(n: f64, out: &mut String) {
    let a = n.abs();
    if n == 0.0 {
        out.push('0');
        return;
    }
    if !(1e-9..1e11).contains(&a) {
        push_scientific(n, out);
        return;
    }
    let start = out.len();
    if n.fract() == 0.0 {
        let _ = write!(out, "{n:.0}");
        return;
    }
    let int_digits = (a.log10().floor() as i32 + 1).max(1);
    let digits = (10 - int_digits).clamp(0, 10) as usize;
    // Round half away from zero like Excel (`{:.N}` would round half to even). The scaled value
    // stays below 1e10, well inside f64's exact integer range.
    let scale = 10u64.pow(digits as u32);
    let r = (a * scale as f64).round() as u64;
    if n < 0.0 {
        out.push('-');
    }
    if r / scale >= 100_000_000_000 {
        // Rounding carried into a 12th integer digit (99999999999.5): too wide for General.
        out.truncate(start);
        push_scientific(n, out);
        return;
    }
    let _ = write!(out, "{}", r / scale);
    if digits > 0 {
        let _ = write!(out, ".{:0digits$}", r % scale);
    }
    trim_fraction_zeros(out, start);
    if a < 1.0 {
        let fixed_sig = significant_digits(&out[start..]);
        let sci_start = out.len();
        push_scientific(n, out);
        let mant_end = out[sci_start..]
            .find('E')
            .map_or(out.len(), |i| sci_start + i);
        let sci_sig = significant_digits(&out[sci_start..mant_end]);
        if sci_sig > fixed_sig {
            out.replace_range(start..sci_start, "");
        } else {
            out.truncate(sci_start);
        }
    }
}

/// Removes trailing zeros (and a dangling '.') after a decimal point in `out[start..]`.
fn trim_fraction_zeros(out: &mut String, start: usize) {
    if out[start..].contains('.') {
        while out.ends_with('0') {
            out.pop();
        }
        if out.ends_with('.') {
            out.pop();
        }
    }
}

fn significant_digits(s: &str) -> usize {
    s.bytes()
        .filter(u8::is_ascii_digit)
        .skip_while(|&b| b == b'0')
        .count()
}

/// Appends `n` as `d.ddddd` mantissa (trailing zeros trimmed) and `E±XX` exponent, rounding
/// the 15-significant-digit decimal value half away from zero like Excel (`{:.5e}` would
/// round half to even).
fn push_scientific(n: f64, out: &mut String) {
    let start = out.len();
    let _ = write!(out, "{:.14e}", n.abs());
    let Some(e) = out[start..].find('e').map(|i| start + i) else {
        return;
    };
    let mut exp: i32 = out[e + 1..].parse().unwrap_or(0);
    let mut d = [0u8; 15];
    let mut k = 0;
    for b in out[start..e].bytes().filter(u8::is_ascii_digit) {
        if k < d.len() {
            d[k] = b - b'0';
            k += 1;
        }
    }
    out.truncate(start);
    // Keep 6 significant digits, rounding on the 7th.
    if d[6] >= 5 {
        let mut i = 5;
        loop {
            if d[i] < 9 {
                d[i] += 1;
                break;
            }
            d[i] = 0;
            if i == 0 {
                d[0] = 1;
                exp += 1;
                break;
            }
            i -= 1;
        }
    }
    if n < 0.0 {
        out.push('-');
    }
    out.push((b'0' + d[0]) as char);
    let last = (1..6).rev().find(|&i| d[i] != 0).unwrap_or(0);
    if last > 0 {
        out.push('.');
        for &digit in &d[1..=last] {
            out.push((b'0' + digit) as char);
        }
    }
    let sign = if exp < 0 { '-' } else { '+' };
    let _ = write!(out, "E{sign}{:02}", exp.abs());
}

/// Full-precision edit text for a value: what the formula bar and in-cell editor start with.
/// Numbers use the shortest text that parses back to the same `f64`, so committing an
/// unchanged edit never alters the cell.
fn edit_display(v: &Value, out: &mut String) {
    match v {
        Value::Number(n) => {
            let _ = write!(out, "{n}");
        }
        other => {
            display(other, out);
        }
    }
}

fn display(v: &Value, out: &mut String) -> CellFlags {
    match v {
        Value::Empty => CellFlags::default(),
        Value::Number(n) => {
            format_number(*n, out);
            CellFlags::NUMBER
        }
        Value::Bool(b) => {
            out.push_str(if *b { "TRUE" } else { "FALSE" });
            CellFlags::CENTER
        }
        Value::Text(t) => {
            out.push_str(t);
            CellFlags::default()
        }
        Value::Error(e) => {
            out.push_str(e.as_str());
            CellFlags::ERROR
        }
        Value::Array(_) => {
            out.push_str(ErrorKind::Value.as_str());
            CellFlags::ERROR
        }
    }
}

fn type_rank(v: &Value) -> u8 {
    match v {
        Value::Number(_) => 0,
        Value::Text(_) => 1,
        Value::Bool(_) => 2,
        Value::Error(_) | Value::Array(_) => 3,
        Value::Empty => 4,
    }
}

/// Excel-like ordering for sorting: numbers < text (case-insensitive) < booleans < errors <
/// blanks.
fn cmp_values(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.total_cmp(y),
        (Value::Text(x), Value::Text(y)) => cmp_ci(x, y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        _ => type_rank(a).cmp(&type_rank(b)),
    }
}

fn cmp_ci(a: &str, b: &str) -> Ordering {
    a.chars()
        .flat_map(char::to_lowercase)
        .cmp(b.chars().flat_map(char::to_lowercase))
}

/// Excel wildcard match (`?` one char, `*` any run, `~` escapes), case-insensitive.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum Tok {
        Lit(char),
        One,
        Any,
    }
    let mut toks = Vec::new();
    let mut it = pattern.chars().flat_map(char::to_lowercase);
    while let Some(c) = it.next() {
        toks.push(match c {
            '~' => Tok::Lit(it.next().unwrap_or('~')),
            '?' => Tok::One,
            '*' => Tok::Any,
            c => Tok::Lit(c),
        });
    }
    let text: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match toks.get(p) {
            Some(Tok::Any) => {
                star = Some((p, t));
                p += 1;
            }
            Some(Tok::One) => {
                p += 1;
                t += 1;
            }
            Some(Tok::Lit(c)) if *c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => match star {
                Some((sp, st)) => {
                    p = sp + 1;
                    t = st + 1;
                    star = Some((sp, st + 1));
                }
                None => return false,
            },
        }
    }
    toks[p..].iter().all(|t| *t == Tok::Any)
}

/// A `Pred` with `TopN` resolved to a threshold comparison.
enum Prepared {
    Leaf(Pred),
    TopN {
        col: Col,
        threshold: f64,
        largest: bool,
    },
    And(Vec<Prepared>),
    Or(Vec<Prepared>),
    Not(Box<Prepared>),
}

impl DemoModel {
    pub fn new(rows: u64, cols: Col) -> Self {
        DemoModel {
            rows,
            cols,
            edits: RwLock::new(HashMap::new()),
            view: RwLock::new(None),
            row_layout: RwLock::new(Arc::new(Layout::identity(rows))),
            col_layout: RwLock::new(Arc::new(Layout::identity(cols as u64))),
            next_row_id: AtomicU64::new(rows),
            next_col_id: AtomicU64::new(cols as u64),
            epoch: AtomicU64::new(0),
        }
    }

    fn snap(&self) -> Snap {
        let view = self.view.read().clone();
        let rows = self.row_layout.read().clone();
        let cols = self.col_layout.read().clone();
        Snap { view, rows, cols }
    }

    fn bump(&self) {
        self.epoch.fetch_add(1, AtomicOrdering::Release);
    }

    /// Stable source row id shown at view row `view_row` (identity unless sorted, filtered or
    /// rows were inserted/deleted; `u64::MAX`, an always-blank id, outside the table).
    pub fn source_row(&self, view_row: u64) -> u64 {
        if let Some(v) = &*self.view.read() {
            return v.get(view_row as usize).copied().unwrap_or(NO_ROW);
        }
        self.row_layout.read().get(view_row).unwrap_or(NO_ROW)
    }

    /// Stable source column id shown at column `col` (identity unless columns were inserted or
    /// deleted; `Col::MAX`, an always-blank id, outside the table). Edits and
    /// [`DemoModel::edit_at_source`] / [`DemoModel::restore_at_source`] use these ids.
    pub fn source_col(&self, col: Col) -> Col {
        self.col_layout
            .read()
            .get(col as u64)
            .map_or(NO_COL, |id| Col::try_from(id).unwrap_or(NO_COL))
    }

    /// Unedited synthetic value at a source row/column id, identical to
    /// `MemTable::synthetic(rows, cols)` for the original cells (inserted ones are blank).
    pub fn synthetic_value(&self, src_row: u64, col: Col) -> Value {
        if src_row >= self.rows || col >= self.cols {
            return Value::Empty;
        }
        match (src_row + col as u64) % 11 {
            0 => Value::Empty,
            _ if col % 4 == 3 => Value::Text(format!("row {src_row} col {col}").into()),
            _ => Value::Number((src_row * self.cols as u64 + col as u64) as f64 / 4.0),
        }
    }

    fn synthetic_blank(&self, src_row: u64, col: Col) -> bool {
        src_row >= self.rows || col >= self.cols || (src_row + col as u64) % 11 == 0
    }

    /// Current value at a SOURCE row and SOURCE column id (edits applied).
    pub fn value_at_source(&self, src_row: u64, col: Col) -> Value {
        if let Some(e) = self.edits.read().get(&(src_row, col)) {
            return e.value.clone();
        }
        self.synthetic_value(src_row, col)
    }

    /// Current value at a VIEW row and column position.
    pub fn value(&self, view_row: u64, col: Col) -> Value {
        let s = self.snap();
        self.value_at_source(s.row(view_row), s.col(col))
    }

    /// Edit text (what the in-cell editor starts with) at a SOURCE row and SOURCE column id.
    pub fn edit_text_at_source(&self, src_row: u64, col: Col) -> String {
        let mut s = String::new();
        self.edit_text_into(src_row, col, &mut s);
        s
    }

    fn edit_text_into(&self, src_row: u64, col: Col, out: &mut String) {
        if let Some(e) = self.edits.read().get(&(src_row, col)) {
            out.push_str(&e.text);
            return;
        }
        edit_display(&self.synthetic_value(src_row, col), out);
    }

    /// Writes typed text at a VIEW row (empty text makes the cell blank) and bumps the epoch.
    /// Returns the previously displayed edit text. A position outside the table is ignored
    /// (nothing stored, epoch unchanged).
    pub fn set(&self, view_row: u64, col: Col, text: &str) -> String {
        let old = self.edit_text(view_row, col);
        let (src, col) = (self.source_row(view_row), self.source_col(col));
        if src == NO_ROW || col == NO_COL {
            return old;
        }
        self.edits.write().insert(
            (src, col),
            Edit {
                text: text.to_string(),
                value: parse_input(text),
            },
        );
        self.bump();
        old
    }

    /// The overlay entry at a SOURCE row and SOURCE column id: `Some(text)` if the cell was edited, `None` if it
    /// still shows the synthetic value. Pair with [`DemoModel::restore_at_source`] for undo.
    pub fn edit_at_source(&self, src_row: u64, col: Col) -> Option<String> {
        self.edits
            .read()
            .get(&(src_row, col))
            .map(|e| e.text.clone())
    }

    /// Sets (`Some(text)`) or removes (`None`) the overlay entry at a SOURCE row and SOURCE
    /// column id and bumps the epoch. The out-of-table sentinels (`u64::MAX` / `Col::MAX`,
    /// what [`DemoModel::source_row`] / [`DemoModel::source_col`] return past the end) are
    /// ignored.
    pub fn restore_at_source(&self, src_row: u64, col: Col, edit: Option<&str>) {
        if src_row == NO_ROW || col == NO_COL {
            return;
        }
        {
            let mut edits = self.edits.write();
            match edit {
                Some(text) => {
                    edits.insert(
                        (src_row, col),
                        Edit {
                            text: text.to_string(),
                            value: parse_input(text),
                        },
                    );
                }
                None => {
                    edits.remove(&(src_row, col));
                }
            }
        }
        self.bump();
    }

    /// Writes the current view (edits applied, displayed text) as CSV with RFC 4180 quoting and
    /// `\r\n` line ends, header first. Checks `ctl` for cancellation every 4096 rows.
    pub fn write_csv(&self, w: &mut dyn std::io::Write, ctl: &JobCtl) -> vg_core::Result<()> {
        let shape = self.shape();
        ctl.set_total(shape.rows);
        let mut line = String::new();
        let push = |line: &mut String, field: &str| {
            if field.contains([',', '"', '\n', '\r']) {
                line.push('"');
                line.push_str(&field.replace('"', "\"\""));
                line.push('"');
            } else {
                line.push_str(field);
            }
        };
        for c in 0..shape.cols {
            if c > 0 {
                line.push(',');
            }
            push(&mut line, &self.col_header(c));
        }
        line.push_str("\r\n");
        w.write_all(line.as_bytes())?;
        let mut win = CellWindow::default();
        let mut r = 0;
        while r < shape.rows {
            ctl.check()?;
            let end = (r + 4096).min(shape.rows);
            self.fetch(r..end, 0..shape.cols, &mut win);
            line.clear();
            for row in r..end {
                for c in 0..shape.cols {
                    if c > 0 {
                        line.push(',');
                    }
                    if let Some((t, _)) = win.get(row, c) {
                        push(&mut line, t);
                    }
                }
                line.push_str("\r\n");
            }
            w.write_all(line.as_bytes())?;
            ctl.add(end - r);
            r = end;
        }
        Ok(())
    }

    /// Number of edited cells (including edits in deleted rows/columns, kept for undo).
    pub fn edit_count(&self) -> usize {
        self.edits.read().len()
    }

    /// Bumps the epoch without changing data (for tests of cache invalidation).
    pub fn touch(&self) {
        self.bump();
    }

    /// Number of rows in the current view (after filter).
    fn view_rows(&self) -> u64 {
        if let Some(v) = &*self.view.read() {
            return v.len() as u64;
        }
        self.row_layout.read().len
    }

    /// Inserts `count` blank rows before position `at` (`at` may equal the row count to
    /// append). Refused while a sort/filter view is active. Bumps the epoch.
    pub fn insert_rows(&self, at: u64, count: u64) -> vg_core::Result<()> {
        let view = self.view.read();
        if view.is_some() {
            return Err(view_active_error());
        }
        let mut lay = self.row_layout.write();
        if at > lay.len {
            return Err(CoreError::Unsupported(format!(
                "row {} is outside the table",
                at.saturating_add(1)
            )));
        }
        if count == 0 {
            return Ok(());
        }
        if lay.len.checked_add(count).is_none_or(|n| n > DEMO_MAX_ROWS) {
            return Err(CoreError::Unsupported(format!(
                "the demo holds at most {DEMO_MAX_ROWS} rows"
            )));
        }
        let id = self.next_row_id.load(AtomicOrdering::Acquire);
        let Some(next) = id.checked_add(count).filter(|&n| n < NO_ROW) else {
            return Err(CoreError::Unsupported("too many rows inserted".into()));
        };
        self.next_row_id.store(next, AtomicOrdering::Release);
        let mut l = (**lay).clone();
        l.insert(at, id, count);
        *lay = Arc::new(l);
        drop(lay);
        drop(view);
        self.bump();
        Ok(())
    }

    /// Deletes `count` rows from position `at` (clamped to the rows that exist). Edits in the
    /// deleted rows stay in the overlay so restoring the layout brings them back. Refused while
    /// a sort/filter view is active. Bumps the epoch.
    pub fn delete_rows(&self, at: u64, count: u64) -> vg_core::Result<()> {
        let view = self.view.read();
        if view.is_some() {
            return Err(view_active_error());
        }
        let mut lay = self.row_layout.write();
        if count == 0 {
            return Ok(());
        }
        if at >= lay.len {
            return Err(CoreError::Unsupported(format!(
                "row {} is outside the table",
                at.saturating_add(1)
            )));
        }
        let count = count.min(lay.len - at);
        let mut l = (**lay).clone();
        l.delete(at, count);
        *lay = Arc::new(l);
        drop(lay);
        drop(view);
        self.bump();
        Ok(())
    }

    /// Inserts `count` blank columns before position `at` (`at` may equal the column count).
    /// Allowed while a sort/filter view is active (views only reorder rows). Bumps the epoch.
    pub fn insert_cols(&self, at: Col, count: Col) -> vg_core::Result<()> {
        let mut lay = self.col_layout.write();
        if at as u64 > lay.len {
            return Err(CoreError::Unsupported(format!(
                "column {} is outside the table",
                at as u64 + 1
            )));
        }
        if count == 0 {
            return Ok(());
        }
        if lay.len + count as u64 > DEMO_MAX_COLS.max(self.cols as u64) {
            return Err(CoreError::Unsupported(format!(
                "the demo holds at most {DEMO_MAX_COLS} columns"
            )));
        }
        let id = self.next_col_id.load(AtomicOrdering::Acquire);
        let next = id + count as u64;
        if next >= NO_COL as u64 {
            return Err(CoreError::Unsupported("too many columns inserted".into()));
        }
        self.next_col_id.store(next, AtomicOrdering::Release);
        let mut l = (**lay).clone();
        l.insert(at as u64, id, count as u64);
        *lay = Arc::new(l);
        drop(lay);
        self.bump();
        Ok(())
    }

    /// Deletes `count` columns from position `at` (clamped to the columns that exist). Edits in
    /// deleted columns stay in the overlay for undo. Bumps the epoch.
    pub fn delete_cols(&self, at: Col, count: Col) -> vg_core::Result<()> {
        let mut lay = self.col_layout.write();
        if count == 0 {
            return Ok(());
        }
        if at as u64 >= lay.len {
            return Err(CoreError::Unsupported(format!(
                "column {} is outside the table",
                at as u64 + 1
            )));
        }
        let count = (count as u64).min(lay.len - at as u64);
        let mut l = (**lay).clone();
        l.delete(at as u64, count);
        *lay = Arc::new(l);
        drop(lay);
        self.bump();
        Ok(())
    }

    /// The row layout as `(first source row id, count)` runs in position order (before
    /// sort/filter). With [`DemoModel::col_runs`] and [`DemoModel::set_runs`] this snapshots
    /// and restores inserts/deletes for undo; its size is O(structural edits).
    pub fn row_runs(&self) -> Vec<(u64, u64)> {
        self.row_layout.read().runs()
    }

    /// The column layout as `(first source column id, count)` runs in position order.
    pub fn col_runs(&self) -> Vec<(u64, u64)> {
        self.col_layout.read().runs()
    }

    /// Restores layouts taken with [`DemoModel::row_runs`] / [`DemoModel::col_runs`] and bumps
    /// the epoch. When the row layout changes, an active sort/filter view is removed (it was
    /// computed over the old rows). Returns whether the row layout changed.
    pub fn set_runs(&self, rows: &[(u64, u64)], cols: &[(u64, u64)]) -> bool {
        let rows = Layout::from_runs(rows);
        let cols = Layout::from_runs(cols);
        let mut view = self.view.write();
        let mut rl = self.row_layout.write();
        let rows_changed = **rl != rows;
        if rows_changed {
            *view = None;
            *rl = Arc::new(rows);
        }
        let mut cl = self.col_layout.write();
        if **cl != cols {
            *cl = Arc::new(cols);
        }
        drop((cl, rl, view));
        self.bump();
        rows_changed
    }

    /// Replaces `q`'s matches in `text` with `with` (Excel Replace on a cell's edit text):
    /// `whole_cell` replaces the whole text when it equals the needle; otherwise every
    /// non-overlapping occurrence, matched case-insensitively (Unicode lowercase) unless
    /// `case_sensitive`. `None` when nothing matches or the needle is empty.
    pub fn replace_text(text: &str, q: &SearchQuery, with: &str) -> Option<String> {
        if q.needle.is_empty() {
            return None;
        }
        if q.whole_cell {
            let eq = if q.case_sensitive {
                text == q.needle
            } else {
                text.chars()
                    .flat_map(char::to_lowercase)
                    .eq(q.needle.chars().flat_map(char::to_lowercase))
            };
            return eq.then(|| with.to_string());
        }
        if q.case_sensitive {
            return text
                .contains(q.needle.as_str())
                .then(|| text.replace(q.needle.as_str(), with));
        }
        let needle: Vec<char> = q.needle.chars().flat_map(char::to_lowercase).collect();
        let mut out = String::new();
        let (mut i, mut last, mut found) = (0usize, 0usize, false);
        while i < text.len() {
            if let Some(len) = ci_prefix_len(&text[i..], &needle) {
                out.push_str(&text[last..i]);
                out.push_str(with);
                i += len;
                last = i;
                found = true;
            } else {
                i += text[i..].chars().next().map_or(1, char::len_utf8);
            }
        }
        found.then(|| {
            out.push_str(&text[last..]);
            out
        })
    }

    /// Computes a replace-all over the current view (edit text, see
    /// [`DemoModel::replace_text`]; `q.col` limits it to one column position) without changing
    /// anything: `(source row id, source column id, edit text before, text after)` per matching
    /// cell, in view order. Fails when more than `limit` cells match. Checks `ctl`.
    pub fn replace_scan(
        &self,
        q: &SearchQuery,
        with: &str,
        limit: usize,
        ctl: &JobCtl,
    ) -> vg_core::Result<Vec<(u64, Col, String, String)>> {
        let s = self.snap();
        let n = s.rows_len();
        ctl.set_total(n);
        let cols: Vec<Col> = match q.col {
            Some(c) if c < s.cols_len() => vec![s.col(c)],
            Some(_) => Vec::new(),
            None => (0..s.cols_len()).map(|c| s.col(c)).collect(),
        };
        let mut out = Vec::new();
        let mut buf = String::new();
        if q.needle.is_empty() {
            return Ok(out);
        }
        for v in 0..n {
            if v % 16_384 == 0 {
                ctl.check()?;
                ctl.add(16_384.min(n - v));
            }
            let src = s.row(v);
            for &c in &cols {
                buf.clear();
                self.edit_text_into(src, c, &mut buf);
                if let Some(after) = Self::replace_text(&buf, q, with) {
                    if out.len() >= limit {
                        return Err(CoreError::Unsupported(format!(
                            "more than {limit} cells match; the demo replaces at most {limit} \
                             cells at once"
                        )));
                    }
                    out.push((src, c, buf.clone(), after));
                }
            }
        }
        Ok(out)
    }

    /// Removes sort and filter.
    pub fn clear_view(&self) {
        *self.view.write() = None;
        self.bump();
    }

    /// Whether a sort or filter is active.
    pub fn has_view(&self) -> bool {
        self.view.read().is_some()
    }

    fn check_query_size(&self) -> vg_core::Result<u64> {
        // Sorting/filtering reads the row layout; inserts/deletes are refused while a view is
        // active, so the view's source ids always belong to the current layout.
        let n = self.view_rows();
        if n > DEMO_QUERY_MAX_ROWS {
            return Err(CoreError::Unsupported(format!(
                "the demo model sorts and filters at most {DEMO_QUERY_MAX_ROWS} rows"
            )));
        }
        Ok(n)
    }

    /// Stable multi-key sort of the current view (Excel ordering, blanks last in both
    /// directions). Checks `ctl` for cancellation.
    ///
    /// The result is published only if the rows did not change while sorting (a concurrent
    /// [`DemoModel::delete_rows`], [`DemoModel::set_runs`], sort or filter); otherwise this
    /// returns an error and leaves the view as it is.
    pub fn sort(&self, keys: &[SortKey], ctl: &JobCtl) -> vg_core::Result<()> {
        let s = self.snap();
        self.check_query_size()?;
        let n = s.rows_len();
        ctl.set_total(n);
        let key_cols: Vec<Col> = keys.iter().map(|k| s.col(k.col)).collect();
        let mut rows: Vec<(u64, Vec<Value>)> = Vec::with_capacity(n as usize);
        for v in 0..n {
            if v % 65_536 == 0 {
                ctl.check()?;
                ctl.add(65_536.min(n - v));
            }
            let src = s.row(v);
            let vals = keys
                .iter()
                .zip(&key_cols)
                .map(|(k, &c)| sort_value(self.value_at_source(src, c), k.kind))
                .collect();
            rows.push((src, vals));
        }
        ctl.check()?;
        rows.sort_by(|(_, a), (_, b)| {
            for (i, k) in keys.iter().enumerate() {
                let (x, y) = (&a[i], &b[i]);
                let blank = (matches!(x, Value::Empty), matches!(y, Value::Empty));
                let o = match blank {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    _ if k.descending => cmp_values(y, x),
                    _ => cmp_values(x, y),
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        });
        self.publish_view(&s, rows.into_iter().map(|(s, _)| s).collect(), ctl)
    }

    /// Installs `view` (computed from snapshot `s`) if the row layout and view are still the
    /// ones `s` saw, so a view never holds ids of rows deleted meanwhile; bumps the epoch.
    ///
    /// `ctl` is checked under the view lock: a job cancelled before a concurrent
    /// [`DemoModel::clear_view`] (or a newer sort) took that lock can never install its view
    /// afterwards.
    fn publish_view(&self, s: &Snap, view: Vec<u64>, ctl: &JobCtl) -> vg_core::Result<()> {
        let mut cur = self.view.write();
        ctl.check()?;
        let layout = self.row_layout.read();
        let same_view = match (&*cur, &s.view) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if !same_view || !Arc::ptr_eq(&layout, &s.rows) {
            return Err(CoreError::Unsupported(
                "the rows changed while sorting or filtering; run it again".into(),
            ));
        }
        drop(layout);
        *cur = Some(Arc::new(view));
        drop(cur);
        self.bump();
        Ok(())
    }

    fn prepare(&self, p: &Pred, n: u64, ctl: &JobCtl) -> vg_core::Result<Prepared> {
        Ok(match p {
            Pred::TopN {
                col,
                n: top,
                largest,
            } => {
                let mut nums = Vec::new();
                for v in 0..n {
                    if v % 65_536 == 0 {
                        ctl.check()?;
                    }
                    if let Value::Number(x) = self.value(v, *col) {
                        nums.push(x);
                    }
                }
                nums.sort_by(|a, b| {
                    if *largest {
                        b.total_cmp(a)
                    } else {
                        a.total_cmp(b)
                    }
                });
                let threshold = match (*top as usize).checked_sub(1).and_then(|i| nums.get(i)) {
                    Some(t) => *t,
                    None if *top == 0 => {
                        if *largest {
                            f64::INFINITY
                        } else {
                            f64::NEG_INFINITY
                        }
                    }
                    None => {
                        if *largest {
                            f64::NEG_INFINITY
                        } else {
                            f64::INFINITY
                        }
                    }
                };
                Prepared::TopN {
                    col: *col,
                    threshold,
                    largest: *largest,
                }
            }
            Pred::And(v) => Prepared::And(
                v.iter()
                    .map(|p| self.prepare(p, n, ctl))
                    .collect::<vg_core::Result<_>>()?,
            ),
            Pred::Or(v) => Prepared::Or(
                v.iter()
                    .map(|p| self.prepare(p, n, ctl))
                    .collect::<vg_core::Result<_>>()?,
            ),
            Pred::Not(p) => Prepared::Not(Box::new(self.prepare(p, n, ctl)?)),
            other => Prepared::Leaf(other.clone()),
        })
    }

    fn eval(&self, s: &Snap, p: &Prepared, src: u64, buf: &mut String) -> bool {
        match p {
            Prepared::And(v) => v.iter().all(|p| self.eval(s, p, src, buf)),
            Prepared::Or(v) => v.iter().any(|p| self.eval(s, p, src, buf)),
            Prepared::Not(p) => !self.eval(s, p, src, buf),
            Prepared::TopN {
                col,
                threshold,
                largest,
            } => match self.value_at_source(src, s.col(*col)) {
                Value::Number(x) if *largest => x >= *threshold,
                Value::Number(x) => x <= *threshold,
                _ => false,
            },
            Prepared::Leaf(pred) => self.eval_leaf(s, pred, src, buf),
        }
    }

    fn eval_leaf(&self, s: &Snap, p: &Pred, src: u64, buf: &mut String) -> bool {
        let text_of = |col: Col, buf: &mut String| {
            buf.clear();
            display(&self.value_at_source(src, s.col(col)), buf);
        };
        match p {
            Pred::Cmp(col, op, rhs) => {
                let lhs = self.value_at_source(src, s.col(*col));
                let same_type = type_rank(&lhs) == type_rank(rhs);
                let o = cmp_values(&lhs, rhs);
                match op {
                    CmpOp::Eq => same_type && o == Ordering::Equal,
                    CmpOp::Ne => !(same_type && o == Ordering::Equal),
                    CmpOp::Lt => same_type && o == Ordering::Less,
                    CmpOp::Le => same_type && o != Ordering::Greater,
                    CmpOp::Gt => same_type && o == Ordering::Greater,
                    CmpOp::Ge => same_type && o != Ordering::Less,
                }
            }
            Pred::Contains {
                col,
                needle,
                case_sensitive,
            } => {
                text_of(*col, buf);
                if *case_sensitive {
                    buf.contains(needle.as_str())
                } else {
                    buf.to_lowercase().contains(&needle.to_lowercase())
                }
            }
            Pred::StartsWith(col, s) => {
                text_of(*col, buf);
                buf.to_lowercase().starts_with(&s.to_lowercase())
            }
            Pred::Wildcard(col, pat) => {
                text_of(*col, buf);
                wildcard_match(pat, buf)
            }
            Pred::Blank(col, blank) => {
                matches!(self.value_at_source(src, s.col(*col)), Value::Empty) == *blank
            }
            Pred::InList(col, list) => {
                text_of(*col, buf);
                list.iter().any(|s| s.eq_ignore_ascii_case(buf))
            }
            Pred::TopN { .. } | Pred::And(_) | Pred::Or(_) | Pred::Not(_) => false,
        }
    }

    /// Filters the current view (filter-then-filter narrows further). Like
    /// [`DemoModel::sort`], the result is dropped with an error if the rows changed meanwhile.
    pub fn filter(&self, pred: &Pred, ctl: &JobCtl) -> vg_core::Result<()> {
        let s = self.snap();
        self.check_query_size()?;
        let n = s.rows_len();
        ctl.set_total(n);
        let prepared = self.prepare(pred, n, ctl)?;
        let mut keep = Vec::new();
        let mut buf = String::new();
        for v in 0..n {
            if v % 65_536 == 0 {
                ctl.check()?;
                ctl.add(65_536.min(n - v));
            }
            let src = s.row(v);
            if self.eval(&s, &prepared, src, &mut buf) {
                keep.push(src);
            }
        }
        self.publish_view(&s, keep, ctl)
    }

    /// Finds cells whose displayed text matches `q`, in view order, at most `limit` hits.
    pub fn search(
        &self,
        q: &SearchQuery,
        limit: usize,
        ctl: &JobCtl,
    ) -> vg_core::Result<Vec<CellRef>> {
        let s = self.snap();
        let n = s.rows_len();
        ctl.set_total(n);
        let needle = if q.case_sensitive {
            q.needle.clone()
        } else {
            q.needle.to_lowercase()
        };
        let cols = match q.col {
            Some(c) => c..c.saturating_add(1).min(s.cols_len()),
            None => 0..s.cols_len(),
        };
        let mut hits = Vec::new();
        let mut buf = String::new();
        if needle.is_empty() {
            return Ok(hits);
        }
        for v in 0..n {
            if v % 16_384 == 0 {
                ctl.check()?;
                ctl.add(16_384.min(n - v));
            }
            let src = s.row(v);
            for c in cols.clone() {
                buf.clear();
                display(&self.value_at_source(src, s.col(c)), &mut buf);
                if !q.case_sensitive {
                    buf.make_ascii_lowercase();
                    if !buf.is_ascii() {
                        buf = buf.to_lowercase();
                    }
                }
                let hit = if q.whole_cell {
                    buf == needle
                } else {
                    buf.contains(needle.as_str())
                };
                if hit {
                    hits.push(CellRef { row: v, col: c });
                    if hits.len() >= limit {
                        return Ok(hits);
                    }
                }
            }
        }
        Ok(hits)
    }

    /// One-pass column statistics over the view (sampled above 2M rows, then `partial`).
    pub fn column_stats(&self, col: Col, ctl: &JobCtl) -> vg_core::Result<ColumnStats> {
        let n = self.view_rows();
        let step = n.div_ceil(DEMO_STATS_SAMPLE).max(1);
        ctl.set_total(n);
        let mut st = ColumnStats {
            partial: step > 1,
            distinct_exact: true,
            min_len: u32::MAX,
            ..ColumnStats::default()
        };
        let mut nums: Vec<f64> = Vec::new();
        let mut counts: HashMap<String, u64> = HashMap::new();
        let (mut mean, mut m2) = (0.0f64, 0.0f64);
        let mut min_text: Option<Arc<str>> = None;
        let mut max_text: Option<Arc<str>> = None;
        let mut buf = String::new();
        let mut v = 0;
        while v < n {
            if (v / step) % 65_536 == 0 {
                ctl.check()?;
            }
            ctl.add(step.min(n - v));
            let val = self.value(v, col);
            st.count += 1;
            buf.clear();
            display(&val, &mut buf);
            match &val {
                Value::Empty => st.blanks += 1,
                Value::Number(x) => {
                    st.numeric += 1;
                    st.sum += x;
                    let d = x - mean;
                    mean += d / st.numeric as f64;
                    m2 += d * (x - mean);
                    nums.push(*x);
                }
                Value::Text(t) => {
                    st.text += 1;
                    if min_text.as_ref().is_none_or(|m| cmp_ci(t, m).is_lt()) {
                        min_text = Some(t.clone());
                    }
                    if max_text.as_ref().is_none_or(|m| cmp_ci(t, m).is_gt()) {
                        max_text = Some(t.clone());
                    }
                }
                Value::Bool(_) => st.bools += 1,
                Value::Error(_) | Value::Array(_) => st.errors += 1,
            }
            if !matches!(val, Value::Empty) {
                let len = buf.chars().count() as u32;
                st.min_len = st.min_len.min(len);
                st.max_len = st.max_len.max(len);
                if let Some(c) = counts.get_mut(buf.as_str()) {
                    *c += 1;
                } else {
                    counts.insert(buf.clone(), 1);
                }
            }
            v += step;
        }
        if st.min_len == u32::MAX {
            st.min_len = 0;
        }
        st.distinct = counts.len() as u64;
        st.distinct_exact = step == 1;
        let mut top: Vec<(String, u64)> = counts.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(10);
        st.top = top;
        st.inferred = match (st.numeric, st.text, st.bools) {
            (0, 0, 0) => ColType::Empty,
            (_, 0, 0) => ColType::Number,
            (0, _, 0) => ColType::Text,
            (0, 0, _) => ColType::Bool,
            _ => ColType::Mixed,
        };
        if !nums.is_empty() {
            nums.sort_by(f64::total_cmp);
            let q = |p: f64| nums[((nums.len() - 1) as f64 * p).round() as usize];
            let (lo, hi) = (nums[0], nums[nums.len() - 1]);
            st.min = Some(Value::Number(lo));
            st.max = Some(Value::Number(hi));
            st.mean = Some(mean);
            st.stddev = (st.numeric > 1).then(|| (m2 / (st.numeric - 1) as f64).sqrt());
            st.quantiles = Some([lo, q(0.25), q(0.5), q(0.75), hi]);
            let width = (hi - lo) / 20.0;
            st.hist = (0..20)
                .map(|i| HistBin {
                    lo: lo + width * i as f64,
                    hi: if i == 19 {
                        hi
                    } else {
                        lo + width * (i + 1) as f64
                    },
                    count: 0,
                })
                .collect();
            for x in &nums {
                let i = if width > 0.0 {
                    (((x - lo) / width) as usize).min(19)
                } else {
                    0
                };
                st.hist[i].count += 1;
            }
        } else {
            st.min = min_text.map(Value::Text);
            st.max = max_text.map(Value::Text);
        }
        Ok(st)
    }

    /// Excel-style status bar summary of `range` (sampled above 4M cells, then `approximate`).
    pub fn range_summary(&self, range: CellRange, ctl: &JobCtl) -> vg_core::Result<RangeSummary> {
        let shape = self.shape();
        let mut s = RangeSummary::default();
        if shape.rows == 0 || shape.cols == 0 || range.r0 >= shape.rows || range.c0 >= shape.cols {
            return Ok(s);
        }
        let r1 = range.r1.min(shape.rows - 1);
        let c1 = range.c1.min(shape.cols - 1);
        let cols = (c1 - range.c0 + 1) as u64;
        let rows = r1 - range.r0 + 1;
        let cells = rows.saturating_mul(cols);
        let step = cells.div_ceil(DEMO_SUMMARY_MAX_CELLS).max(1);
        s.approximate = step > 1;
        ctl.set_total(rows);
        let mut r = range.r0;
        while r <= r1 {
            if (r - range.r0) / step % 16_384 == 0 {
                ctl.check()?;
            }
            ctl.add(step.min(r1 - r + 1));
            for c in range.c0..=c1 {
                match self.value(r, c) {
                    Value::Empty => {}
                    Value::Number(x) => {
                        s.count += 1;
                        s.numeric += 1;
                        s.sum += x;
                        s.min = Some(s.min.map_or(x, |m| m.min(x)));
                        s.max = Some(s.max.map_or(x, |m| m.max(x)));
                    }
                    _ => s.count += 1,
                }
            }
            r = match r.checked_add(step) {
                Some(n) => n,
                None => break,
            };
        }
        Ok(s)
    }

    /// Excel Ctrl+Arrow semantics: from a filled cell followed by a filled cell, go to the last
    /// filled cell of the run; otherwise go to the next filled cell; if none, the table edge.
    /// Scans at most 1M cells, then jumps to the edge.
    pub fn data_edge(&self, from: Cursor, key: NavKey) -> Cursor {
        self.edge_scan(from, key, None, EDGE_SCAN_LIMIT)
            .unwrap_or(from)
    }

    /// [`DemoModel::data_edge`] for a background thread (`vg_grid::EdgeFn`): checks `cancel`
    /// every 64K cells (returning `None` once it fired), releases the edit lock between those
    /// chunks so edits never wait on a long scan, and scans up to 100M cells before jumping to
    /// the edge. Equal to `data_edge` whenever that one finds its target within its 1M cells.
    pub fn data_edge_cancellable(
        &self,
        from: Cursor,
        key: NavKey,
        cancel: &Cancel,
    ) -> Option<Cursor> {
        self.edge_scan(from, key, Some(cancel), EDGE_SCAN_LIMIT_BG)
    }

    fn edge_scan(
        &self,
        from: Cursor,
        key: NavKey,
        cancel: Option<&Cancel>,
        limit: u64,
    ) -> Option<Cursor> {
        let s = self.snap();
        let shape = Shape {
            rows: s.rows_len(),
            cols: s.cols_len(),
            rows_exact: true,
        };
        if shape.rows == 0 || shape.cols == 0 {
            return Some(from);
        }
        let (dr, dc): (i64, i64) = match key {
            NavKey::CtrlUp => (-1, 0),
            NavKey::CtrlDown => (1, 0),
            NavKey::CtrlLeft => (0, -1),
            NavKey::CtrlRight => (0, 1),
            _ => return Some(from),
        };
        let step = |c: Cursor| -> Option<Cursor> {
            let r = c.row as i64 + dr;
            let col = c.col as i64 + dc;
            (r >= 0 && (r as u64) < shape.rows && col >= 0 && (col as u64) < shape.cols as u64)
                .then(|| Cursor::new(r as u64, col as Col))
        };
        let edge = Cursor::new(
            match dr {
                -1 => 0,
                1 => shape.rows - 1,
                _ => from.row,
            },
            match dc {
                -1 => 0,
                1 => shape.cols - 1,
                _ => from.col,
            },
        );
        let Some(next) = step(from) else {
            return Some(from);
        };
        // One lock acquisition per chunk and no value clones: a 1M-cell scan stays within a few
        // milliseconds.
        let mut edits = self.edits.read();
        let filled = |edits: &HashMap<(u64, Col), Edit>, c: Cursor| {
            let (src, col) = (s.row(c.row), s.col(c.col));
            match edits.get(&(src, col)) {
                Some(e) => !matches!(e.value, Value::Empty),
                None => !self.synthetic_blank(src, col),
            }
        };
        let mut cur = next;
        let mut scanned = 0u64;
        let run = filled(&edits, from) && filled(&edits, next);
        loop {
            if scanned > 0 && scanned % EDGE_CHUNK == 0 {
                RwLockReadGuard::unlocked(&mut edits, || ());
                if cancel.is_some_and(Cancel::is_cancelled) {
                    return None;
                }
            }
            if run {
                let Some(n) = step(cur) else {
                    return Some(cur);
                };
                scanned += 1;
                if !filled(&edits, n) {
                    return Some(cur);
                }
                if scanned > limit {
                    return Some(edge);
                }
                cur = n;
            } else {
                if filled(&edits, cur) {
                    return Some(cur);
                }
                scanned += 1;
                match step(cur) {
                    Some(n) if scanned <= limit => cur = n,
                    _ => return Some(edge),
                }
            }
        }
    }

    /// Display text and flags of an unedited cell, written into `out` without allocating.
    fn synthetic_display(&self, src_row: u64, col: Col, out: &mut String) -> CellFlags {
        if self.synthetic_blank(src_row, col) {
            return CellFlags::default();
        }
        if col % 4 == 3 {
            let _ = write!(out, "row {src_row} col {col}");
            CellFlags::default()
        } else {
            format_number((src_row * self.cols as u64 + col as u64) as f64 / 4.0, out);
            CellFlags::NUMBER
        }
    }
}

/// Byte length of the prefix of `hay` that equals `needle` (already lowercased) under Unicode
/// lowercasing, if any (the match must end on a character boundary of `hay`).
fn ci_prefix_len(hay: &str, needle: &[char]) -> Option<usize> {
    let mut k = 0;
    for (off, ch) in hay.char_indices() {
        for lc in ch.to_lowercase() {
            if needle.get(k) != Some(&lc) {
                return None;
            }
            k += 1;
        }
        if k == needle.len() {
            return Some(off + ch.len_utf8());
        }
    }
    None
}

fn view_active_error() -> CoreError {
    CoreError::Unsupported(
        "rows cannot be inserted or deleted while the table is sorted or filtered; clear the \
         sort/filter first"
            .into(),
    )
}

fn sort_value(v: Value, kind: SortKind) -> Value {
    match (kind, &v) {
        (SortKind::Number | SortKind::Date, Value::Text(t)) => match t.trim().parse::<f64>() {
            Ok(n) => Value::Number(n),
            Err(_) => v,
        },
        (SortKind::Text, Value::Number(n)) => {
            let mut s = String::new();
            format_number(*n, &mut s);
            Value::Text(s.into())
        }
        _ => v,
    }
}

impl GridModel for DemoModel {
    fn shape(&self) -> Shape {
        Shape {
            rows: self.view_rows(),
            cols: Col::try_from(self.col_layout.read().len).unwrap_or(NO_COL),
            rows_exact: true,
        }
    }

    /// `ColN` for original columns (N = original position + 1, so headers move with their
    /// columns); inserted columns have an empty header.
    fn col_header(&self, col: Col) -> String {
        let id = self.source_col(col);
        if id < self.cols {
            format!("Col{}", id as u64 + 1)
        } else {
            String::new()
        }
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(AtomicOrdering::Acquire)
    }

    fn fetch(&self, rows: Range<u64>, cols: Range<Col>, out: &mut CellWindow) {
        let s = self.snap();
        let n = s.rows_len();
        let rows = rows.start.min(n)..rows.end.min(n);
        out.rows = rows.clone();
        out.cols = cols.clone();
        out.clear();
        let edits = self.edits.read();
        let mut buf = String::new();
        let mut row_ids = s.rows.iter_from(rows.start);
        let ncols = cols.end.saturating_sub(cols.start) as usize;
        for r in rows {
            let src = match &s.view {
                Some(v) => v.get(r as usize).copied().unwrap_or(NO_ROW),
                None => row_ids.next().unwrap_or(NO_ROW),
            };
            let col_ids = s
                .cols
                .iter_from(cols.start as u64)
                .map(|id| Col::try_from(id).unwrap_or(NO_COL))
                .chain(std::iter::repeat(NO_COL))
                .take(ncols);
            for c in col_ids {
                buf.clear();
                let edit = if src == NO_ROW || c == NO_COL {
                    None
                } else {
                    edits.get(&(src, c))
                };
                let (flags, edited) = match edit {
                    Some(e) => (display(&e.value, &mut buf), true),
                    None => (self.synthetic_display(src, c, &mut buf), false),
                };
                let mut flags = flags;
                if edited {
                    flags.insert(CellFlags::EDITED);
                }
                out.push(&buf, flags);
                if flags.contains(CellFlags::NUMBER) && buf.starts_with('-') {
                    if let Some(last) = out.cells.last_mut() {
                        last.color = Some([0xC0, 0x1C, 0x28]);
                    }
                }
            }
        }
    }

    fn edit_text(&self, row: u64, col: Col) -> String {
        let s = self.snap();
        self.edit_text_at_source(s.row(row), s.col(col))
    }

    fn col_width_chars(&self, col: Col) -> f32 {
        let id = self.source_col(col);
        if id < self.cols && id % 4 == 3 {
            18.0
        } else {
            12.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vg_core::{MemTable, Raw, TableSource};

    fn ctl() -> JobCtl {
        JobCtl::new(0)
    }

    fn fmt(n: f64) -> String {
        let mut s = String::new();
        format_number(n, &mut s);
        s
    }

    #[test]
    fn general_format_matches_excel() {
        for (n, want) in [
            (0.0, "0"),
            (42.0, "42"),
            (-3.5, "-3.5"),
            (300000000.25, "300000000.3"),
            (99999999999.0, "99999999999"),
            (123456789012.0, "1.23457E+11"),
            (1e12, "1E+12"),
            (-1e15, "-1E+15"),
            (1e-10, "1E-10"),
            (0.1234567891234, "0.123456789"),
            (1.0 / 3.0, "0.333333333"),
            (0.0001234, "0.0001234"),
            (0.000012345678, "1.23457E-05"),
            (2.5e-7, "0.00000025"), // unverified against Excel (may show 2.5E-07)
            (1e100, "1E+100"),
            (99_999_999_999.5, "1E+11"),
            (-99_999_999_999.5, "-1E+11"),
            (1_234_565_000_000.0, "1.23457E+12"),
            (9_999_995_000_000.0, "1E+13"),
            (-0.000012345678, "-1.23457E-05"),
            // unverified against Excel: whether the sign counts against the 11 characters.
            (-0.1234567891234, "-0.123456789"),
        ] {
            assert_eq!(fmt(n), want, "{n}");
        }
    }

    #[test]
    fn edit_text_round_trips_full_precision() {
        let m = DemoModel::new(100_000_000, 30);
        let row = 40_000_000;
        let shown = m.edit_text(row, 1);
        assert_eq!(parse_input(&shown), m.value(row, 1), "{shown}");
        assert_eq!(shown, "300000000.25");
    }

    #[test]
    fn matches_memtable_synthetic() {
        let (rows, cols) = (40u64, 9u32);
        let mt = MemTable::synthetic(rows, cols);
        let dm = DemoModel::new(rows, cols);
        mt.read(0..rows, 0..cols, &mut |r, cells: &[Raw<'_>]| {
            for (c, raw) in cells.iter().enumerate() {
                assert_eq!(raw.to_value(), dm.synthetic_value(r, c as Col), "{r},{c}");
            }
        })
        .unwrap();
        assert_eq!(dm.col_header(0), mt.header(0));
    }

    #[test]
    fn fetch_flags_and_edits() {
        let m = DemoModel::new(100, 8);
        assert_eq!(m.shape().rows, 100);
        let e0 = m.epoch();
        assert_eq!(m.set(1, 0, "-2.5"), "2");
        m.set(2, 0, "#N/A");
        m.set(3, 0, "TRUE");
        m.set(4, 0, "=SUM(A1:A3)");
        assert!(m.epoch() > e0);
        let mut w = CellWindow::new(0..5, 0..4);
        m.fetch(0..5, 0..4, &mut w);
        let (t, c) = w.get(1, 0).unwrap();
        assert_eq!(t, "-2.5");
        assert!(c.flags.contains(CellFlags::NUMBER) && c.flags.contains(CellFlags::EDITED));
        assert!(c.color.is_some());
        assert!(w.get(2, 0).unwrap().1.flags.contains(CellFlags::ERROR));
        assert!(w.get(3, 0).unwrap().1.flags.contains(CellFlags::CENTER));
        assert_eq!(w.get(4, 0).unwrap().0, "=SUM(A1:A3)");
        assert_eq!(w.get(1, 3).unwrap().0, "row 1 col 3");
        assert_eq!(w.get(0, 0).unwrap().0, "");
        assert_eq!(m.edit_text(1, 0), "-2.5");
        assert_eq!(m.edit_text(1, 1), "2.25");
        assert_eq!(m.edit_count(), 4);
        // Rows past the end are clamped.
        let mut w = CellWindow::default();
        m.fetch(98..200, 0..2, &mut w);
        assert_eq!(w.rows, 98..100);
        assert_eq!(w.cells.len(), 4);
    }

    #[test]
    fn edits_outside_the_table_are_ignored() {
        let m = DemoModel::new(10, 3);
        let e0 = m.epoch();
        m.set(2, 7, "ghost");
        m.set(50, 1, "ghost");
        m.restore_at_source(NO_ROW, 0, Some("ghost"));
        m.restore_at_source(1, NO_COL, Some("ghost"));
        assert_eq!(m.edit_count(), 0);
        assert_eq!(m.epoch(), e0);
        let mut w = CellWindow::default();
        m.fetch(0..10, 0..9, &mut w);
        for r in 0..10 {
            for c in 0..9 {
                let (t, cell) = w.get(r, c).unwrap();
                assert_ne!(t, "ghost", "{r},{c}");
                assert!(!cell.flags.contains(CellFlags::EDITED));
            }
        }
        // In-table edits still work.
        m.set(2, 2, "real");
        assert_eq!(m.edit_count(), 1);
    }

    #[test]
    fn number_formatting() {
        let f = |n: f64| {
            let mut s = String::new();
            format_number(n, &mut s);
            s
        };
        assert_eq!(f(0.0), "0");
        assert_eq!(f(3.0), "3");
        assert_eq!(f(12.25), "12.25");
        assert_eq!(f(-0.1), "-0.1");
        assert_eq!(f(1.0 / 3.0), "0.333333333");
        assert_eq!(f(749_999_999.75), "749999999.8");
        assert_eq!(f(1e12), "1E+12");
        assert_eq!(parse_input(" 1e3 "), Value::Number(1000.0));
        assert_eq!(parse_input(""), Value::Empty);
        assert_eq!(parse_input("false"), Value::Bool(false));
        assert_eq!(parse_input("abc"), Value::Text("abc".into()));
    }

    #[test]
    fn sort_filter_clear() {
        let m = DemoModel::new(30, 4);
        let key = SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Auto,
        };
        m.sort(&[key], &ctl()).unwrap();
        assert!(m.has_view());
        // Largest number first, blanks (rows 0, 11, 22) last.
        assert_eq!(m.value(0, 0), Value::Number(29.0 * 4.0 / 4.0));
        assert_eq!(m.value(29, 0), Value::Empty);
        m.filter(&Pred::Blank(0, false), &ctl()).unwrap();
        assert_eq!(m.shape().rows, 27);
        m.filter(&Pred::Cmp(0, CmpOp::Ge, Value::Number(20.0)), &ctl())
            .unwrap();
        assert_eq!(m.shape().rows, 9);
        // Edits follow the source row through the view.
        let src = m.source_row(0);
        m.set(0, 1, "edited");
        m.clear_view();
        assert_eq!(m.value(src, 1), Value::Text("edited".into()));
        assert_eq!(m.shape().rows, 30);
        let big = DemoModel::new(DEMO_QUERY_MAX_ROWS + 1, 1);
        assert!(big.sort(&[key], &ctl()).is_err());
    }

    #[test]
    fn stale_sort_or_filter_is_not_published() {
        let m = DemoModel::new(30, 4);
        // A job snapshots the rows, then rows are deleted before it publishes.
        let s = m.snap();
        m.delete_rows(0, 10).unwrap();
        let ids: Vec<u64> = (0..30).collect();
        assert!(m.publish_view(&s, ids.clone(), &ctl()).is_err());
        assert!(!m.has_view());
        // Same for a layout restore (undo) and for a view replaced meanwhile.
        let s = m.snap();
        assert!(m.set_runs(&[(0, 30)], &[(0, 4)]));
        assert!(m.publish_view(&s, ids.clone(), &ctl()).is_err());
        let s = m.snap();
        m.filter(&Pred::Blank(0, false), &ctl()).unwrap();
        assert!(m.publish_view(&s, ids.clone(), &ctl()).is_err());
        assert_eq!(m.shape().rows, 27);
        // An unchanged snapshot publishes.
        let s = m.snap();
        let e = m.epoch();
        let cancelled = ctl();
        cancelled.cancel();
        assert!(m.publish_view(&s, vec![5, 6], &cancelled).is_err());
        assert_eq!(
            m.shape().rows,
            27,
            "a cancelled job never installs its view"
        );
        m.publish_view(&s, vec![5, 6], &ctl()).unwrap();
        assert_eq!(m.shape().rows, 2);
        assert!(m.epoch() > e);
    }

    #[test]
    fn search_last_column_does_not_overflow() {
        let m = DemoModel::new(5, 4);
        let q = SearchQuery {
            needle: "row".into(),
            case_sensitive: false,
            whole_cell: false,
            col: Some(Col::MAX),
        };
        assert_eq!(m.search(&q, 10, &ctl()).unwrap(), vec![]);
        let q = SearchQuery { col: Some(3), ..q };
        assert!(!m.search(&q, 10, &ctl()).unwrap().is_empty());
    }

    #[test]
    fn predicates() {
        let m = DemoModel::new(50, 4);
        let count = |p: Pred| {
            m.clear_view();
            m.filter(&p, &ctl()).unwrap();
            m.shape().rows
        };
        assert_eq!(count(Pred::Wildcard(3, "row 1? col 3".into())), 9);
        assert_eq!(count(Pred::StartsWith(3, "ROW 4".into())), 10);
        assert_eq!(
            count(Pred::Contains {
                col: 3,
                needle: "Col".into(),
                case_sensitive: true
            }),
            0
        );
        assert_eq!(count(Pred::InList(0, vec!["1".into(), "2".into()])), 2);
        assert_eq!(
            count(Pred::TopN {
                col: 0,
                n: 3,
                largest: true
            }),
            3
        );
        assert_eq!(count(Pred::Not(Box::new(Pred::Blank(0, true)))), 50 - 5);
        assert_eq!(
            count(Pred::Or(vec![
                Pred::Cmp(0, CmpOp::Lt, Value::Number(2.0)),
                Pred::Cmp(0, CmpOp::Eq, Value::Number(12.0)),
            ])),
            2
        );
        assert_eq!(
            count(Pred::And(vec![
                Pred::Cmp(0, CmpOp::Gt, Value::Number(1.0)),
                Pred::Cmp(0, CmpOp::Le, Value::Number(3.0)),
                Pred::Cmp(0, CmpOp::Ne, Value::Number(2.0)),
            ])),
            1
        );
        assert!(wildcard_match("a~*b", "A*B"));
        assert!(!wildcard_match("a~*b", "axb"));
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("a*c*e", "abcde"));
    }

    #[test]
    fn search_stats_summary() {
        let m = DemoModel::new(1000, 8);
        let q = SearchQuery {
            needle: "ROW 12 COL".into(),
            case_sensitive: false,
            whole_cell: false,
            col: None,
        };
        let hits = m.search(&q, 100, &ctl()).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0], CellRef { row: 12, col: 3 });
        assert_eq!(m.search(&q, 1, &ctl()).unwrap().len(), 1);
        let whole = SearchQuery {
            needle: "row 5 col 3".into(),
            whole_cell: true,
            ..q.clone()
        };
        assert_eq!(m.search(&whole, 100, &ctl()).unwrap().len(), 1);

        let st = m.column_stats(0, &ctl()).unwrap();
        assert_eq!(st.count, 1000);
        assert_eq!(st.blanks, 91);
        assert_eq!(st.numeric, 909);
        assert_eq!(st.inferred, ColType::Number);
        assert_eq!(st.hist.iter().map(|b| b.count).sum::<u64>(), 909);
        assert!(!st.partial && st.distinct_exact);
        assert_eq!(st.min, Some(Value::Number(2.0)));
        let txt = m.column_stats(3, &ctl()).unwrap();
        assert_eq!(txt.inferred, ColType::Text);
        assert!(txt.quantiles.is_none() && txt.min.is_some());

        let r = CellRange {
            r0: 0,
            c0: 0,
            r1: 9,
            c1: 3,
        };
        let s = m.range_summary(r, &ctl()).unwrap();
        assert_eq!(s.count, 40 - 3);
        assert!(s.numeric > 0 && s.min.is_some() && !s.approximate);
        let cancelled = JobCtl::new(0);
        cancelled.cancel();
        assert!(m.column_stats(0, &cancelled).is_err());
    }

    #[test]
    fn source_edits_and_csv() {
        let m = DemoModel::new(3, 4);
        assert_eq!(m.edit_at_source(1, 1), None);
        m.restore_at_source(1, 1, Some("a,\"b\""));
        assert_eq!(m.edit_at_source(1, 1).as_deref(), Some("a,\"b\""));
        let mut out = Vec::new();
        m.write_csv(&mut out, &ctl()).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert_eq!(lines[0], "Col1,Col2,Col3,Col4");
        assert_eq!(lines[2], "1,\"a,\"\"b\"\"\",1.5,row 1 col 3");
        assert_eq!(lines.len(), 5);
        m.restore_at_source(1, 1, None);
        assert_eq!(m.edit_at_source(1, 1), None);
        assert_eq!(m.value(1, 1), Value::Number(1.25));
        let cancelled = JobCtl::new(0);
        cancelled.cancel();
        assert!(m.write_csv(&mut Vec::new(), &cancelled).is_err());
    }

    #[test]
    fn edges() {
        let m = DemoModel::new(100, 4);
        // Column 0 is blank at rows 0, 11, 22, ...
        assert_eq!(
            m.data_edge(Cursor::new(1, 0), NavKey::CtrlDown),
            Cursor::new(10, 0)
        );
        assert_eq!(
            m.data_edge(Cursor::new(10, 0), NavKey::CtrlDown),
            Cursor::new(12, 0)
        );
        assert_eq!(
            m.data_edge(Cursor::new(0, 0), NavKey::CtrlDown),
            Cursor::new(1, 0)
        );
        assert_eq!(
            m.data_edge(Cursor::new(99, 0), NavKey::CtrlDown),
            Cursor::new(99, 0)
        );
        assert_eq!(
            m.data_edge(Cursor::new(5, 0), NavKey::CtrlUp),
            Cursor::new(1, 0)
        );
        assert_eq!(
            m.data_edge(Cursor::new(1, 1), NavKey::CtrlRight),
            Cursor::new(1, 3)
        );
        assert_eq!(
            m.data_edge(Cursor::new(1, 3), NavKey::CtrlLeft),
            Cursor::new(1, 0)
        );
        assert_eq!(
            m.data_edge(Cursor::new(1, 3), NavKey::Home),
            Cursor::new(1, 3)
        );
    }

    fn texts(m: &DemoModel, rows: Range<u64>, cols: Range<Col>) -> Vec<String> {
        let mut w = CellWindow::default();
        m.fetch(rows, cols, &mut w);
        w.cells
            .iter()
            .enumerate()
            .map(|(i, _)| {
                let ncols = (w.cols.end - w.cols.start) as u64;
                let (r, c) = (
                    w.rows.start + i as u64 / ncols,
                    w.cols.start + (i as u64 % ncols) as Col,
                );
                w.get(r, c).map(|(t, _)| t.to_string()).unwrap_or_default()
            })
            .collect()
    }

    #[test]
    fn layout_runs() {
        let mut l = Layout::identity(10);
        l.insert(3, 100, 2);
        assert_eq!(l.runs(), vec![(0, 3), (100, 2), (3, 7)]);
        assert_eq!(l.len, 12);
        assert_eq!(l.get(4), Some(101));
        assert_eq!(l.get(5), Some(3));
        assert_eq!(l.get(12), None);
        assert_eq!(
            l.iter_from(2).take(4).collect::<Vec<_>>(),
            vec![2, 100, 101, 3]
        );
        l.delete(2, 4);
        assert_eq!(l.runs(), vec![(0, 2), (4, 6)]);
        l.delete(0, 8);
        assert_eq!(l.len, 0);
        assert!(l.iter_from(0).next().is_none());
        // Deleting and re-inserting the same ids merges back into one run.
        let mut l = Layout::identity(10);
        l.delete(4, 2);
        l.insert(4, 4, 2);
        assert_eq!(l, Layout::identity(10));
    }

    #[test]
    fn insert_delete_rows() {
        let m = DemoModel::new(20, 4);
        m.set(5, 1, "five");
        let e0 = m.epoch();
        let before = (m.row_runs(), m.col_runs());
        // Insert at 0: everything moves down by two; the edit follows its row.
        m.insert_rows(0, 2).unwrap();
        assert!(m.epoch() > e0);
        assert_eq!(m.shape().rows, 22);
        assert_eq!(m.value(0, 1), Value::Empty);
        assert_eq!(m.value(1, 3), Value::Empty);
        assert_eq!(m.value(3, 1), Value::Number(1.25));
        assert_eq!(m.edit_text(7, 1), "five");
        // Fetch across the inserted blanks and the original rows.
        assert_eq!(
            texts(&m, 1..4, 2..4),
            vec!["", "", "0.5", "row 0 col 3", "1.5", "row 1 col 3"]
        );
        // Inserted rows are editable and keep their edits.
        m.set(1, 0, "new");
        assert_eq!(m.value(1, 0), Value::Text("new".into()));
        // Append at the end.
        m.insert_rows(22, 3).unwrap();
        assert_eq!(m.shape().rows, 25);
        assert_eq!(m.value(24, 0), Value::Empty);
        assert!(m.insert_rows(26, 1).is_err());
        // Delete more rows than remain: clamped.
        m.delete_rows(20, 100).unwrap();
        assert_eq!(m.shape().rows, 20);
        assert_eq!(m.value(19, 1), Value::Number(17.0 * 4.0 / 4.0 + 0.25));
        assert!(m.delete_rows(20, 1).is_err());
        // Delete the edited row, then restore the layout: the edit comes back.
        m.delete_rows(7, 1).unwrap();
        assert_eq!(m.edit_text(7, 1), "6.25");
        assert!(m.set_runs(&before.0, &before.1));
        assert_eq!(m.shape().rows, 20);
        assert_eq!(m.edit_text(5, 1), "five");
        // Delete everything.
        m.delete_rows(0, 20).unwrap();
        assert_eq!(m.shape().rows, 0);
        assert_eq!(texts(&m, 0..5, 0..2), Vec::<String>::new());
        m.insert_rows(0, 1).unwrap();
        assert_eq!(m.shape().rows, 1);
        assert_eq!(m.value(0, 0), Value::Empty);
    }

    #[test]
    fn insert_delete_cols() {
        let m = DemoModel::new(10, 4);
        m.set(1, 2, "x");
        m.insert_cols(0, 1).unwrap();
        assert_eq!(m.shape().cols, 5);
        assert_eq!(m.col_header(0), "");
        assert_eq!(m.col_header(1), "Col1");
        assert_eq!(m.col_header(4), "Col4");
        assert_eq!(m.col_width_chars(4), 18.0);
        assert_eq!(m.value(1, 0), Value::Empty);
        assert_eq!(m.value(1, 1), Value::Number(1.0));
        assert_eq!(m.edit_text(1, 3), "x");
        assert_eq!(
            texts(&m, 1..2, 0..6),
            vec!["", "1", "1.25", "x", "row 1 col 3", ""]
        );
        m.insert_cols(5, 2).unwrap();
        assert_eq!(m.shape().cols, 7);
        assert!(m.insert_cols(8, 1).is_err());
        m.delete_cols(1, 2).unwrap();
        assert_eq!(m.col_header(1), "Col3");
        assert_eq!(m.edit_text(1, 1), "x");
        m.delete_cols(3, 50).unwrap();
        assert_eq!(m.shape().cols, 3);
        assert!(m.delete_cols(3, 1).is_err());
        // Columns may change under an active view; rows may not.
        m.filter(&Pred::Blank(1, false), &ctl()).unwrap();
        m.insert_cols(0, 1).unwrap();
        assert!(m.has_view());
        assert!(m.insert_rows(0, 1).is_err());
        assert!(m.delete_rows(0, 1).is_err());
        // Restoring a different row layout drops the view.
        let cols = m.col_runs();
        assert!(!m.set_runs(&m.row_runs(), &cols));
        assert!(m.has_view());
        assert!(m.set_runs(&[(0, 5)], &cols));
        assert!(!m.has_view());
        assert_eq!(m.shape().rows, 5);
    }

    #[test]
    fn sort_and_search_after_structural_edits() {
        let m = DemoModel::new(12, 4);
        m.insert_rows(0, 1).unwrap();
        m.insert_cols(0, 1).unwrap();
        m.set(0, 1, "1000");
        let key = SortKey {
            col: 1,
            descending: true,
            kind: SortKind::Auto,
        };
        m.sort(&[key], &ctl()).unwrap();
        assert_eq!(m.value(0, 1), Value::Number(1000.0));
        m.clear_view();
        let q = SearchQuery {
            needle: "row 2 col 3".into(),
            case_sensitive: false,
            whole_cell: true,
            col: None,
        };
        assert_eq!(
            m.search(&q, 10, &ctl()).unwrap(),
            vec![CellRef { row: 3, col: 4 }]
        );
    }

    #[test]
    fn replace_text_rules() {
        let q = |needle: &str, case_sensitive: bool, whole_cell: bool| SearchQuery {
            needle: needle.into(),
            case_sensitive,
            whole_cell,
            col: None,
        };
        let r = DemoModel::replace_text;
        assert_eq!(
            r("Abc abc", &q("ABC", false, false), "x").as_deref(),
            Some("x x")
        );
        assert_eq!(
            r("Abc abc", &q("abc", true, false), "x").as_deref(),
            Some("Abc x")
        );
        assert_eq!(r("Abc", &q("ABC", true, false), "x"), None);
        assert_eq!(r("abc", &q("ab", false, true), "x"), None);
        assert_eq!(r("ABC", &q("abc", false, true), "x").as_deref(), Some("x"));
        assert_eq!(r("abc", &q("", false, false), "x"), None);
        assert_eq!(r("aaa", &q("aa", false, false), "b").as_deref(), Some("ba"));
        assert_eq!(
            r("ÄÖ-äö", &q("äö", false, false), "x").as_deref(),
            Some("x-x")
        );
        // A match may not end inside a character's lowercase expansion.
        assert_eq!(r("\u{130}x", &q("i", false, false), "y"), None);
    }

    #[test]
    fn replace_scan_limits_and_columns() {
        let m = DemoModel::new(30, 4);
        let q = SearchQuery {
            needle: "COL 3".into(),
            case_sensitive: false,
            whole_cell: false,
            col: Some(3),
        };
        let found = m.replace_scan(&q, "c3", 100, &ctl()).unwrap();
        assert_eq!(found.len(), 30 - 2);
        assert_eq!(found[0], (0, 3, "row 0 col 3".into(), "row 0 c3".into()));
        assert!(m.replace_scan(&q, "c3", 5, &ctl()).is_err());
        let none = SearchQuery {
            col: Some(0),
            ..q.clone()
        };
        assert!(m.replace_scan(&none, "c3", 100, &ctl()).unwrap().is_empty());
        let cancelled = JobCtl::new(0);
        cancelled.cancel();
        assert!(m.replace_scan(&q, "x", 100, &cancelled).is_err());
    }

    #[test]
    fn cancellable_edge_matches_data_edge() {
        let m = DemoModel::new(200, 5);
        m.insert_rows(40, 30).unwrap();
        m.insert_cols(2, 2).unwrap();
        let c = Cancel::new();
        for row in [0, 1, 10, 39, 40, 55, 70, 150, 229] {
            for col in 0..7 {
                for key in [
                    NavKey::CtrlUp,
                    NavKey::CtrlDown,
                    NavKey::CtrlLeft,
                    NavKey::CtrlRight,
                    NavKey::Home,
                ] {
                    let from = Cursor::new(row, col);
                    assert_eq!(
                        m.data_edge_cancellable(from, key, &c),
                        Some(m.data_edge(from, key)),
                        "{row},{col},{key:?}"
                    );
                }
            }
        }
        // Inserted blank rows are skipped like blank cells.
        assert_eq!(
            m.data_edge(Cursor::new(39, 0), NavKey::CtrlDown),
            Cursor::new(70, 0)
        );
        // A long scan stops once cancelled.
        let big = DemoModel::new(10, 1);
        big.insert_rows(5, 1_000_000).unwrap();
        c.cancel();
        assert_eq!(
            big.data_edge_cancellable(Cursor::new(5, 0), NavKey::CtrlDown, &c),
            None
        );
        assert_eq!(
            big.data_edge(Cursor::new(5, 0), NavKey::CtrlDown),
            Cursor::new(1_000_005, 0)
        );
    }
}
