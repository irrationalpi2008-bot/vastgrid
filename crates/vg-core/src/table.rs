//! The seam between file formats and everything else.
use crate::addr::{Col, Row, SheetId};
use crate::error::Result;
use crate::job::{Cancel, Progress};
use crate::query::SearchQuery;
use crate::styles::{StyleId, StyleSheet};
use crate::value::Raw;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;
use vg_datetime::DateSystem;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum ColType {
    #[default]
    Empty,
    Text,
    Number,
    Date,
    Bool,
    Mixed,
}

#[derive(Clone, Debug)]
pub struct TableInfo {
    pub name: String,
    /// Data rows known so far (header excluded). Grows monotonically while `rows_exact == false`.
    pub rows: u64,
    pub rows_exact: bool,
    /// True once the source will not grow any more: loading finished, failed, or was stopped
    /// (for example by a memory budget). `rows_exact && !done` is impossible;
    /// `done && !rows_exact` means the table holds fewer rows than the file
    /// (see the source's warnings / `WorkbookSource::dropped_on_save`).
    pub done: bool,
    pub cols: Col,
    pub has_header: bool,
    pub date_system: DateSystem,
    /// Background indexing/loading progress (bytes or rows; only the fraction is meaningful).
    pub progress: Progress,
}

/// How a formula cell takes part in an array formula (XLSX `<f t="array">`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ArrayFormula {
    /// The anchored range `ref` (inclusive), anchor = top-left = the cell carrying the text.
    /// For a dynamic array this is the spill extent (anchor included).
    pub first_row: Row,
    pub first_col: Col,
    pub last_row: Row,
    pub last_col: Col,
    /// Dynamic-array (spilling) formula (`cm` pointing at the XLDAPR cell metadata) rather
    /// than a legacy Ctrl+Shift+Enter array.
    pub dynamic: bool,
}

/// Position in a table whose row count is still an estimate (CSV mid-index).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RowAnchor {
    Row(Row),
    Byte(u64),
}

/// One immutable, read-only sheet of data. Implemented by CsvTable, XlsxSheet and MemTable.
/// Row numbers are 0-based data rows (header excluded). All methods must be callable from any
/// thread; `read` and `scan_col` may block on disk IO and are never called from the UI thread.
pub trait TableSource: Send + Sync {
    fn info(&self) -> TableInfo;
    fn header(&self, col: Col) -> Cow<'_, str>;
    /// Cheap sampled column type guess (alignment / sort defaults).
    fn col_hint(&self, _col: Col) -> ColType {
        ColType::Mixed
    }
    /// Zero-copy window read: calls `f(row, cells)` once per row, `cells.len() == cols.len()`.
    /// Rows/cols beyond the table are clamped (rows) or yielded as Raw::Empty (cols).
    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()>;
    /// Sequential single-column scan for sort/filter/stats. Must check `cancel` regularly and
    /// return Err(CoreError::Cancelled) when cancelled.
    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()>;
    /// Split 0..rows into about `n` ranges aligned to cheap seek points, for rayon.
    fn partition(&self, n: usize) -> Vec<Range<Row>> {
        let rows = self.info().rows;
        let n = (n.max(1) as u64).min(rows.max(1));
        let step = rows.div_ceil(n).max(1);
        (0..n)
            .map(|i| (i * step).min(rows)..((i + 1) * step).min(rows))
            .collect()
    }
    fn anchor_to_row(&self, a: RowAnchor) -> Row {
        match a {
            RowAnchor::Row(r) => r,
            RowAnchor::Byte(_) => 0,
        }
    }
    fn row_to_anchor(&self, r: Row) -> RowAnchor {
        RowAnchor::Row(r)
    }
    /// Formula text without leading '=' (XLSX only).
    fn formula(&self, _row: Row, _col: Col) -> Option<Cow<'_, str>> {
        None
    }
    /// Array-formula range of the formula anchored at (row, col); None for ordinary formulas
    /// and for non-anchor cells of an array range. XLSX only.
    fn array_formula(&self, _row: Row, _col: Col) -> Option<ArrayFormula> {
        None
    }
    /// Visits every cell that stores a formula (row-major), with its formula text without
    /// the leading '='. Sources that cannot enumerate cheaply return `None` (callers then fall
    /// back to probing `formula`). Cancellable; returns `Some(Err(Cancelled))` when cancelled.
    fn for_each_formula(
        &self,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, Col, &str),
    ) -> Option<Result<()>> {
        let _ = (cancel, f);
        None
    }
    fn style(&self, _row: Row, _col: Col) -> StyleId {
        0
    }
    /// Raw-byte accelerated search (CSV memmem over the mmap). None = unsupported, caller scans.
    fn byte_search(
        &self,
        _q: &SearchQuery,
        _cancel: &Cancel,
        _sink: &mut dyn FnMut(Row, Col),
    ) -> Option<Result<()>> {
        None
    }
}

#[derive(Clone, Debug)]
pub struct SheetMeta {
    pub name: String,
    pub hidden: bool,
}

#[derive(Clone, Debug, Default)]
pub struct WorkbookProps {
    pub date_system: DateSystem,
    pub full_calc_on_load: bool,
    pub iterate: bool,
    pub manual_calc: bool,
}

/// A workbook defined name (`<definedName>`): `refers_to` is its formula without the leading
/// '=' in the file dialect (`Sheet1!$A$1:$A$9`, `0.07`, `Sheet1!$B$1*2`); `scope` is the sheet
/// a sheet-scoped name belongs to (index into `WorkbookSource::sheets`), None for a
/// workbook-scoped one. Built-in names keep their `_xlnm.` prefix (`_xlnm.Print_Area`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefinedName {
    pub name: String,
    pub refers_to: String,
    pub scope: Option<SheetId>,
    /// Hidden from the user interface (`hidden="1"`).
    pub hidden: bool,
}

/// A multi-sheet source (XLSX). CSV/TSV are a one-sheet workbook created by vg-doc.
pub trait WorkbookSource: Send + Sync {
    fn sheets(&self) -> Vec<SheetMeta>;
    fn sheet(&self, index: usize) -> Arc<dyn TableSource>;
    fn styles(&self) -> Arc<StyleSheet>;
    fn props(&self) -> WorkbookProps;
    fn defined_names(&self) -> Vec<DefinedName>;
    /// Human-readable list of features present in the file that v1 will drop on save
    /// (charts, pivots, images, conditional formats, macros ...). Empty = lossless.
    fn dropped_on_save(&self) -> Vec<String>;
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum Eol {
    #[default]
    Lf,
    CrLf,
}

/// One output cell for writers.
#[derive(Clone, Debug)]
pub struct OutCell<'a> {
    pub value: Raw<'a>,
    /// Formula text without '=' (cached result is `value`).
    pub formula: Option<Cow<'a, str>>,
    pub style: StyleId,
    /// Set on the anchor cell of an array formula; the writer emits
    /// `<f t="array" ref="…">` there and only cached values for the rest of the range.
    pub array: Option<ArrayFormula>,
}

impl<'a> OutCell<'a> {
    /// Ordinary (non-array) cell.
    pub fn new(value: Raw<'a>, formula: Option<Cow<'a, str>>, style: StyleId) -> Self {
        OutCell {
            value,
            formula,
            style,
            array: None,
        }
    }
}

/// What writers consume: vg-doc implements this over (source + edit overlay + view + formulas).
pub trait SheetFeed: Send + Sync {
    fn name(&self) -> &str;
    fn cols(&self) -> Col;
    fn rows(&self) -> u64;
    fn header(&self) -> Option<Vec<String>> {
        None
    }
    fn col_width(&self, _col: Col) -> Option<f32> {
        None
    }
    /// Streams all rows in output order. Must check `cancel` regularly.
    fn for_each_row(&self, cancel: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memtable::MemTable;

    #[test]
    fn defaults_report_no_arrays_and_no_formula_enumeration() {
        let t = MemTable::from_rows(None, vec![vec![crate::Value::Empty]]);
        assert_eq!(t.array_formula(0, 0), None);
        let mut called = false;
        let r = t.for_each_formula(&Cancel::new(), &mut |_, _, _| called = true);
        assert!(r.is_none());
        assert!(!called);
    }

    #[test]
    fn out_cell_new_is_not_an_array() {
        let c = OutCell::new(Raw::Number(1.0), Some(Cow::Borrowed("1+0")), 3);
        assert_eq!(c.array, None);
        assert_eq!(c.formula.as_deref(), Some("1+0"));
        assert_eq!(c.style, 3);
    }

    #[test]
    fn memtable_is_done() {
        let t = MemTable::from_rows(None, vec![vec![crate::Value::Empty]]);
        let i = t.info();
        assert!(i.rows_exact && i.done);
    }
}
