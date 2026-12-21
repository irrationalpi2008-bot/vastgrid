//! `DemoModel`: a `GridModel` test double for UI development, tests and benches.
//!
//! Cell values follow `vg_core::MemTable::synthetic` exactly (numbers in most columns, text in
//! every 4th, sparse blanks) but are computed on demand, so `DemoModel::new(100_000_000, 30)`
//! costs no memory. Edits live in a sparse overlay keyed by source row; sort and filter install a
//! row permutation (capped at [`DEMO_QUERY_MAX_ROWS`] rows, since a demo should not allocate
//! gigabytes). The query helpers here are deliberately simple stand-ins for vg-query.
use parking_lot::RwLock;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use vg_core::{
    CellFlags, CellRange, CellRef, CellWindow, CmpOp, Col, ColType, ColumnStats, CoreError,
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
    edits: RwLock<HashMap<(u64, Col), Edit>>,
    view: RwLock<Option<Arc<Vec<u64>>>>,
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
            epoch: AtomicU64::new(0),
        }
    }

    fn bump(&self) {
        self.epoch.fetch_add(1, AtomicOrdering::Release);
    }

    /// Source row shown at view row `view_row` (identity unless sorted or filtered).
    pub fn source_row(&self, view_row: u64) -> u64 {
        match &*self.view.read() {
            Some(v) => v.get(view_row as usize).copied().unwrap_or(view_row),
            None => view_row,
        }
    }

    /// Unedited synthetic value, identical to `MemTable::synthetic(rows, cols)`.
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

    /// Current value at a SOURCE row (edits applied).
    pub fn value_at_source(&self, src_row: u64, col: Col) -> Value {
        if let Some(e) = self.edits.read().get(&(src_row, col)) {
            return e.value.clone();
        }
        self.synthetic_value(src_row, col)
    }

    /// Current value at a VIEW row.
    pub fn value(&self, view_row: u64, col: Col) -> Value {
        self.value_at_source(self.source_row(view_row), col)
    }

    /// Writes typed text at a VIEW row (empty text makes the cell blank) and bumps the epoch.
    /// Returns the previously displayed edit text.
    pub fn set(&self, view_row: u64, col: Col, text: &str) -> String {
        let src = self.source_row(view_row);
        let old = self.edit_text(view_row, col);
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

    /// The overlay entry at a SOURCE row: `Some(text)` if the cell was edited, `None` if it
    /// still shows the synthetic value. Pair with [`DemoModel::restore_at_source`] for undo.
    pub fn edit_at_source(&self, src_row: u64, col: Col) -> Option<String> {
        self.edits
            .read()
            .get(&(src_row, col))
            .map(|e| e.text.clone())
    }

    /// Sets (`Some(text)`) or removes (`None`) the overlay entry at a SOURCE row and bumps the
    /// epoch.
    pub fn restore_at_source(&self, src_row: u64, col: Col, edit: Option<&str>) {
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

    /// Number of edited cells.
    pub fn edit_count(&self) -> usize {
        self.edits.read().len()
    }

    /// Bumps the epoch without changing data (for tests of cache invalidation).
    pub fn touch(&self) {
        self.bump();
    }

    /// Number of rows in the current view (after filter).
    fn view_rows(&self) -> u64 {
        match &*self.view.read() {
            Some(v) => v.len() as u64,
            None => self.rows,
        }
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
    pub fn sort(&self, keys: &[SortKey], ctl: &JobCtl) -> vg_core::Result<()> {
        let n = self.check_query_size()?;
        ctl.set_total(n);
        let mut rows: Vec<(u64, Vec<Value>)> = Vec::with_capacity(n as usize);
        for v in 0..n {
            if v % 65_536 == 0 {
                ctl.check()?;
                ctl.add(65_536.min(n - v));
            }
            let src = self.source_row(v);
            let vals = keys
                .iter()
                .map(|k| sort_value(self.value_at_source(src, k.col), k.kind))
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
        *self.view.write() = Some(Arc::new(rows.into_iter().map(|(s, _)| s).collect()));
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

    fn eval(&self, p: &Prepared, src: u64, buf: &mut String) -> bool {
        match p {
            Prepared::And(v) => v.iter().all(|p| self.eval(p, src, buf)),
            Prepared::Or(v) => v.iter().any(|p| self.eval(p, src, buf)),
            Prepared::Not(p) => !self.eval(p, src, buf),
            Prepared::TopN {
                col,
                threshold,
                largest,
            } => match self.value_at_source(src, *col) {
                Value::Number(x) if *largest => x >= *threshold,
                Value::Number(x) => x <= *threshold,
                _ => false,
            },
            Prepared::Leaf(pred) => self.eval_leaf(pred, src, buf),
        }
    }

    fn eval_leaf(&self, p: &Pred, src: u64, buf: &mut String) -> bool {
        let text_of = |col: Col, buf: &mut String| {
            buf.clear();
            display(&self.value_at_source(src, col), buf);
        };
        match p {
            Pred::Cmp(col, op, rhs) => {
                let lhs = self.value_at_source(src, *col);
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
                matches!(self.value_at_source(src, *col), Value::Empty) == *blank
            }
            Pred::InList(col, list) => {
                text_of(*col, buf);
                list.iter().any(|s| s.eq_ignore_ascii_case(buf))
            }
            Pred::TopN { .. } | Pred::And(_) | Pred::Or(_) | Pred::Not(_) => false,
        }
    }

    /// Filters the current view (filter-then-filter narrows further).
    pub fn filter(&self, pred: &Pred, ctl: &JobCtl) -> vg_core::Result<()> {
        let n = self.check_query_size()?;
        ctl.set_total(n);
        let prepared = self.prepare(pred, n, ctl)?;
        let mut keep = Vec::new();
        let mut buf = String::new();
        for v in 0..n {
            if v % 65_536 == 0 {
                ctl.check()?;
                ctl.add(65_536.min(n - v));
            }
            let src = self.source_row(v);
            if self.eval(&prepared, src, &mut buf) {
                keep.push(src);
            }
        }
        *self.view.write() = Some(Arc::new(keep));
        self.bump();
        Ok(())
    }

    /// Finds cells whose displayed text matches `q`, in view order, at most `limit` hits.
    pub fn search(
        &self,
        q: &SearchQuery,
        limit: usize,
        ctl: &JobCtl,
    ) -> vg_core::Result<Vec<CellRef>> {
        let n = self.view_rows();
        ctl.set_total(n);
        let needle = if q.case_sensitive {
            q.needle.clone()
        } else {
            q.needle.to_lowercase()
        };
        let cols = match q.col {
            Some(c) => c..(c + 1).min(self.cols),
            None => 0..self.cols,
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
            let src = self.source_row(v);
            for c in cols.clone() {
                buf.clear();
                display(&self.value_at_source(src, c), &mut buf);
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
        let shape = self.shape();
        if shape.rows == 0 || shape.cols == 0 {
            return from;
        }
        let (dr, dc): (i64, i64) = match key {
            NavKey::CtrlUp => (-1, 0),
            NavKey::CtrlDown => (1, 0),
            NavKey::CtrlLeft => (0, -1),
            NavKey::CtrlRight => (0, 1),
            _ => return from,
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
            return from;
        };
        // One lock acquisition for the whole scan and no value clones: a 1M-cell scan stays
        // within a few milliseconds.
        let view = self.view.read();
        let edits = self.edits.read();
        let filled = |c: Cursor| {
            let src = match &*view {
                Some(v) => v.get(c.row as usize).copied().unwrap_or(c.row),
                None => c.row,
            };
            match edits.get(&(src, c.col)) {
                Some(e) => !matches!(e.value, Value::Empty),
                None => !self.synthetic_blank(src, c.col),
            }
        };
        let mut cur = next;
        let mut scanned = 0u64;
        if filled(from) && filled(next) {
            while let Some(n) = step(cur) {
                scanned += 1;
                if !filled(n) {
                    return cur;
                }
                if scanned > EDGE_SCAN_LIMIT {
                    return edge;
                }
                cur = n;
            }
            cur
        } else {
            loop {
                if filled(cur) {
                    return cur;
                }
                scanned += 1;
                match step(cur) {
                    Some(n) if scanned <= EDGE_SCAN_LIMIT => cur = n,
                    _ => return edge,
                }
            }
        }
    }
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
            cols: self.cols,
            rows_exact: true,
        }
    }

    fn col_header(&self, col: Col) -> String {
        format!("Col{}", col as u64 + 1)
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(AtomicOrdering::Acquire)
    }

    fn fetch(&self, rows: Range<u64>, cols: Range<Col>, out: &mut CellWindow) {
        let shape = self.shape();
        let rows = rows.start.min(shape.rows)..rows.end.min(shape.rows);
        out.rows = rows.clone();
        out.cols = cols.clone();
        out.clear();
        let view = self.view.read().clone();
        let edits = self.edits.read();
        let mut buf = String::new();
        for r in rows {
            let src = match &view {
                Some(v) => v.get(r as usize).copied().unwrap_or(r),
                None => r,
            };
            for c in cols.clone() {
                buf.clear();
                let (flags, edited) = match edits.get(&(src, c)) {
                    Some(e) => (display(&e.value, &mut buf), true),
                    None => (display(&self.synthetic_value(src, c), &mut buf), false),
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
        let src = self.source_row(row);
        if let Some(e) = self.edits.read().get(&(src, col)) {
            return e.text.clone();
        }
        let mut s = String::new();
        edit_display(&self.synthetic_value(src, col), &mut s);
        s
    }

    fn col_width_chars(&self, col: Col) -> f32 {
        if col % 4 == 3 {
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
}
