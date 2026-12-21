//! The sparse edit overlay and `LogicalTable`: an immutable snapshot of (source + edits +
//! appended rows) that implements `TableSource`, so sort/filter/search/stats and the save feed
//! all see edited values. Edits are keyed by SOURCE row, so they survive sort and filter.
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use vg_core::{
    col_name, Cancel, Col, CoreError, Raw, Result, Row, RowAnchor, SearchQuery, StyleId, TableInfo,
    TableSource, Value,
};

/// One edited cell. `input` is what the user typed ("=SUM(A:A)" for formulas).
#[derive(Clone, Debug, PartialEq)]
pub struct CellEdit {
    pub input: Arc<str>,
    /// Typed value, or the last computed result of a formula.
    pub value: Value,
    pub formula: bool,
}

impl CellEdit {
    pub fn cleared() -> CellEdit {
        CellEdit {
            input: "".into(),
            value: Value::Empty,
            formula: false,
        }
    }
}

pub type Key = (Row, Col);

/// Edits and number-format overrides of one sheet.
#[derive(Clone, Default, Debug)]
pub struct Overlay {
    pub cells: FxHashMap<Key, CellEdit>,
    /// Per-cell number-format overrides (from set_numfmt or auto formats like "0%").
    pub fmt: FxHashMap<Key, Arc<str>>,
    /// Whole-column number formats.
    pub col_fmt: FxHashMap<Col, Arc<str>>,
    /// Rows appended below the source.
    pub appended: u64,
}

impl Overlay {
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty() && self.appended == 0
    }
    pub fn max_col(&self) -> Option<Col> {
        self.cells.keys().map(|k| k.1).max()
    }
}

/// Per-snapshot lookup structures for fast column scans.
#[derive(Default)]
struct EditIndex {
    /// Column -> rows with edits (ascending).
    by_col: FxHashMap<Col, Vec<Row>>,
    rows: FxHashSet<Row>,
}

/// Immutable (source + overlay) snapshot. Cheap to clone via Arc.
pub struct LogicalTable {
    pub src: Arc<dyn TableSource>,
    pub overlay: Arc<Overlay>,
    /// Source rows at the time appended rows were first created (None = no appended rows).
    pub append_base: Option<Row>,
    index: OnceLock<EditIndex>,
}

impl LogicalTable {
    pub fn new(src: Arc<dyn TableSource>, overlay: Arc<Overlay>, append_base: Option<Row>) -> Self {
        LogicalTable {
            src,
            overlay,
            append_base,
            index: OnceLock::new(),
        }
    }

    fn index(&self) -> &EditIndex {
        self.index.get_or_init(|| {
            let mut ix = EditIndex::default();
            for &(r, c) in self.overlay.cells.keys() {
                ix.by_col.entry(c).or_default().push(r);
                ix.rows.insert(r);
            }
            for v in ix.by_col.values_mut() {
                v.sort_unstable();
            }
            ix
        })
    }

    /// Rows of the underlying source (grows while a CSV indexes).
    pub fn src_rows(&self) -> u64 {
        self.append_base.unwrap_or_else(|| self.src.info().rows)
    }

    pub fn rows(&self) -> u64 {
        self.src_rows() + self.overlay.appended
    }

    pub fn cols(&self) -> Col {
        let src = self.src.info().cols;
        self.overlay.max_col().map_or(src, |m| src.max(m + 1))
    }

    pub fn edit(&self, r: Row, c: Col) -> Option<&CellEdit> {
        self.overlay.cells.get(&(r, c))
    }

    /// Value as seen by formulas and the feed (edits first, then the source).
    pub fn value(&self, r: Row, c: Col) -> Value {
        if let Some(e) = self.edit(r, c) {
            return e.value.clone();
        }
        self.src_value(r, c)
    }

    pub fn src_value(&self, r: Row, c: Col) -> Value {
        if r >= self.src_rows() {
            return Value::Empty;
        }
        let mut v = Value::Empty;
        let _ = self
            .src
            .read(r..r + 1, c..c + 1, &mut |_, cells| v = cells[0].to_value());
        v
    }

    /// Number-format code that applies to a cell, if any override exists.
    pub fn fmt_override(&self, r: Row, c: Col) -> Option<&Arc<str>> {
        self.overlay
            .fmt
            .get(&(r, c))
            .or_else(|| self.overlay.col_fmt.get(&c))
    }
}

fn edited<'a>(e: &'a CellEdit) -> Raw<'a> {
    Raw::from(&e.value)
}

impl TableSource for LogicalTable {
    fn info(&self) -> TableInfo {
        let mut i = self.src.info();
        i.rows = self.rows();
        i.cols = self.cols();
        i
    }
    fn header(&self, col: Col) -> Cow<'_, str> {
        if col < self.src.info().cols {
            self.src.header(col)
        } else {
            Cow::Owned(col_name(col))
        }
    }
    fn col_hint(&self, col: Col) -> vg_core::ColType {
        self.src.col_hint(col)
    }
    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        let src_rows = self.src_rows();
        let end = rows.end.min(self.rows());
        if rows.start < src_rows {
            let ix = (!self.overlay.cells.is_empty()).then(|| self.index());
            self.src.read(
                rows.start..end.min(src_rows),
                cols.clone(),
                &mut |r, cells| match ix {
                    Some(ix) if ix.rows.contains(&r) => {
                        let row: Vec<Raw<'_>> = cells
                            .iter()
                            .zip(cols.clone())
                            .map(|(raw, c)| match self.edit(r, c) {
                                Some(e) => edited(e),
                                None => raw.clone(),
                            })
                            .collect();
                        f(r, &row);
                    }
                    _ => f(r, cells),
                },
            )?;
        }
        let mut row: Vec<Raw<'_>> = Vec::with_capacity(cols.len());
        for r in rows.start.max(src_rows)..end {
            row.clear();
            row.extend(
                cols.clone()
                    .map(|c| self.edit(r, c).map_or(Raw::Empty, edited)),
            );
            f(r, &row);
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
        let src_rows = self.src_rows();
        let end = rows.end.min(self.rows());
        let edits: &[Row] = if self.overlay.cells.is_empty() {
            &[]
        } else {
            self.index().by_col.get(&col).map_or(&[], |v| v.as_slice())
        };
        if rows.start < src_rows {
            let mut i = edits.partition_point(|&r| r < rows.start);
            self.src
                .scan_col(col, rows.start..end.min(src_rows), cancel, &mut |r, raw| {
                    while i < edits.len() && edits[i] < r {
                        i += 1;
                    }
                    if i < edits.len() && edits[i] == r {
                        if let Some(e) = self.edit(r, col) {
                            return f(r, &edited(e));
                        }
                    }
                    f(r, raw)
                })?;
        }
        for r in rows.start.max(src_rows)..end {
            if (r - src_rows) % 4096 == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let raw = self.edit(r, col).map_or(Raw::Empty, edited);
            f(r, &raw);
        }
        Ok(())
    }
    fn partition(&self, n: usize) -> Vec<Range<Row>> {
        let mut p = self.src.partition(n);
        let rows = self.rows();
        match p.last_mut() {
            Some(last) => last.end = last.end.max(rows),
            None => p.push(0..rows),
        }
        p
    }
    fn anchor_to_row(&self, a: RowAnchor) -> Row {
        self.src.anchor_to_row(a)
    }
    fn row_to_anchor(&self, r: Row) -> RowAnchor {
        self.src.row_to_anchor(r)
    }
    fn formula(&self, row: Row, col: Col) -> Option<Cow<'_, str>> {
        match self.edit(row, col) {
            Some(e) if e.formula => {
                Some(Cow::Borrowed(e.input.strip_prefix('=').unwrap_or(&e.input)))
            }
            Some(_) => None,
            None if row < self.src_rows() => self.src.formula(row, col),
            None => None,
        }
    }
    fn style(&self, row: Row, col: Col) -> StyleId {
        if row < self.src_rows() {
            self.src.style(row, col)
        } else {
            0
        }
    }
    fn byte_search(
        &self,
        q: &SearchQuery,
        cancel: &Cancel,
        sink: &mut dyn FnMut(Row, Col),
    ) -> Option<Result<()>> {
        if self.overlay.is_empty() {
            self.src.byte_search(q, cancel, sink)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vg_core::MemTable;

    fn lt(overlay: Overlay) -> LogicalTable {
        let src: Arc<dyn TableSource> = Arc::new(MemTable::from_rows(
            None,
            (0..5)
                .map(|r| vec![Value::Number(r as f64), Value::Text(format!("t{r}").into())])
                .collect(),
        ));
        let base = (overlay.appended > 0).then_some(5);
        LogicalTable::new(src, Arc::new(overlay), base)
    }

    #[test]
    fn edits_and_appended_rows_are_visible_to_reads_and_scans() {
        let mut o = Overlay::default();
        o.cells.insert(
            (1, 0),
            CellEdit {
                input: "x".into(),
                value: Value::Text("x".into()),
                formula: false,
            },
        );
        o.cells.insert(
            (6, 3),
            CellEdit {
                input: "7".into(),
                value: Value::Number(7.0),
                formula: false,
            },
        );
        o.appended = 2;
        let t = lt(o);
        assert_eq!(t.rows(), 7);
        assert_eq!(t.cols(), 4);
        let mut col0 = vec![];
        t.scan_col(0, 0..10, &Cancel::new(), &mut |r, raw| {
            col0.push((r, raw.to_value()))
        })
        .unwrap();
        assert_eq!(col0.len(), 7);
        assert_eq!(col0[1].1, Value::Text("x".into()));
        assert_eq!(col0[2].1, Value::Number(2.0));
        assert_eq!(col0[6].1, Value::Empty);
        let mut rows = vec![];
        t.read(0..7, 0..4, &mut |r, cells| {
            rows.push((r, cells.iter().map(|c| c.to_value()).collect::<Vec<_>>()))
        })
        .unwrap();
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[1].1[0], Value::Text("x".into()));
        assert_eq!(rows[6].1[3], Value::Number(7.0));
        assert_eq!(t.value(6, 3), Value::Number(7.0));
        assert_eq!(t.value(3, 1), Value::Text("t3".into()));
        let p = t.partition(3);
        assert_eq!(p.last().unwrap().end, 7);
    }
}
