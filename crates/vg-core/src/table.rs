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
    pub cols: Col,
    pub has_header: bool,
    pub date_system: DateSystem,
    /// Background indexing/loading progress (bytes or rows; only the fraction is meaningful).
    pub progress: Progress,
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

#[derive(Clone, Debug)]
pub struct DefinedName {
    pub name: String,
    pub refers_to: String,
    pub scope: Option<SheetId>,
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
