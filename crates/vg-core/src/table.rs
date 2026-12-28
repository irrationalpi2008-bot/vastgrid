//! The seam between file formats and everything else.
use crate::addr::{CellRange, Col, Row, SheetId};
use crate::error::Result;
use crate::job::{Cancel, Progress};
use crate::query::SearchQuery;
use crate::styles::{StyleId, StyleSheet};
use crate::value::{Raw, Value};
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
    /// Notes about data this source changed while reading it (for instance text cut to a
    /// cell's 32,767 characters). May grow as more of the file is read; empty for most
    /// sources.
    fn read_notes(&self) -> Vec<String> {
        Vec::new()
    }
    /// Whether any cell of this source holds rich text (formatted runs) that
    /// [`TableSource::rich_text`] can return. Lets a writer skip the per-cell lookups.
    fn has_rich_text(&self) -> bool {
        false
    }
    /// The formatted runs of the text cell at (`row`, `col`) as the inner XML of a shared
    /// string item (`<r><rPr>…</rPr><t>…</t></r>…`), when the file stored it as rich text.
    fn rich_text(&self, _row: Row, _col: Col) -> Option<Arc<str>> {
        None
    }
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
    /// Every array formula of the source, in no particular order. While the source is still
    /// loading, those of the cells it already shows. Cheap: called for every edit. XLSX only.
    fn array_formulas(&self) -> Vec<ArrayFormula> {
        Vec::new()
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
    /// Merged ranges of the sheet (each at least two cells, non-overlapping), in this source's
    /// coordinates. Only complete once the source finished loading (XLSX stores them after the
    /// cell data); empty for sources without merged cells.
    fn merges(&self) -> Vec<CellRange> {
        Vec::new()
    }
    /// Default styles of whole columns, as `(first, last, style)` runs (XLSX `<cols>`): the
    /// style of the cells of that column that have none of their own. Empty when none.
    fn col_styles(&self) -> Vec<(Col, Col, StyleId)> {
        Vec::new()
    }
    /// Default styles of whole rows (XLSX `<row s= customFormat=1>`), ascending by row.
    fn row_styles(&self) -> Vec<(Row, StyleId)> {
        Vec::new()
    }
    /// Widths the file sets for columns, as `(first, last, width in characters)` runs (XLSX
    /// `<col width customWidth>`); complete once the source finished loading.
    fn col_widths(&self) -> Vec<(Col, Col, f32)> {
        Vec::new()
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SheetMeta {
    pub name: String,
    /// Not shown in the tab strip (`state="hidden"` or `"veryHidden"`). Excel lists these
    /// in its Unhide dialog unless `very_hidden` is also set.
    pub hidden: bool,
    /// `state="veryHidden"`: only reachable by code, never offered for unhiding. Implies
    /// `hidden`; kept apart so a save writes the state back exactly.
    pub very_hidden: bool,
}

impl SheetMeta {
    /// A visible sheet called `name`.
    pub fn visible(name: impl Into<String>) -> SheetMeta {
        SheetMeta {
            name: name.into(),
            hidden: false,
            very_hidden: false,
        }
    }

    /// The sheet's visibility state.
    pub fn state(&self) -> SheetState {
        match (self.hidden, self.very_hidden) {
            (_, true) => SheetState::VeryHidden,
            (true, false) => SheetState::Hidden,
            (false, false) => SheetState::Visible,
        }
    }
}

/// A sheet's `state` attribute in `workbook.xml`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum SheetState {
    #[default]
    Visible,
    /// Hidden, but listed by Excel's Unhide command.
    Hidden,
    /// Hidden and never listed by Unhide.
    VeryHidden,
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

/// One sheet of an [`ExternalBook`]: the cells of the referenced workbook as cached in the
/// file (`<sheetData>` of an `externalLink` part).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExternalSheet {
    pub name: String,
    /// Cached cells, 0-based (row, col, value); no particular order.
    pub cells: Vec<(Row, Col, Value)>,
}

/// A defined name of an [`ExternalBook`] (`<definedName>` of an `externalLink` part).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalName {
    pub name: String,
    /// Index into [`ExternalBook::sheets`] for a sheet-scoped name (`sheetId`).
    pub sheet: Option<usize>,
    /// `refersTo`, as stored (`Sheet1!$A$1`), without a leading '='.
    pub refers_to: String,
}

/// A workbook that formulas of this one refer to (`[1]Sheet1!A1`): where it lives and the
/// copy of the cells the file cached. Formulas calculate from this cache; the target is
/// never opened implicitly. The 1-based position in `WorkbookSource::external_books` is the
/// `n` of `[n]` in stored formulas.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExternalBook {
    /// The target as stored in the link's relationship (`file:///C:\\data\\Book2.xlsx`, a
    /// relative path, a URL). Untrusted text: only ever displayed, never opened by itself.
    pub target: String,
    pub sheets: Vec<ExternalSheet>,
    pub names: Vec<ExternalName>,
}

impl ExternalBook {
    /// The target without a `file:///` prefix.
    fn path(&self) -> &str {
        let t = self.target.as_str();
        // `file:///C:\x\B.xlsx` (Windows) and `file:///home/x/B.xlsx` (the URI path keeps its
        // leading '/').
        let t = match t.strip_prefix("file://") {
            Some(r) => match r.strip_prefix('/') {
                Some(d) if d.as_bytes().get(1) == Some(&b':') => d,
                _ => r,
            },
            None => t,
        };
        t.trim_end_matches(['/', '\\'])
    }

    /// The file name of the target (`Book2.xlsx`).
    pub fn file_name(&self) -> &str {
        let t = self.path();
        t.rsplit(['/', '\\']).next().unwrap_or(t)
    }

    /// The directory part of the target including the trailing separator (`C:\data\`), as
    /// shown by Excel in `'C:\data\[Book2.xlsx]Sheet1'!A1`; empty for a relative target.
    pub fn dir(&self) -> &str {
        let t = self.path();
        &t[..t.len() - self.file_name().len()]
    }
}

/// One column of an Excel table ([`ListObject`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListColumn {
    /// Column name: the text of its header cell, what structured references use (`Tbl[Name]`).
    pub name: String,
    /// `calculatedColumnFormula`: the formula Excel fills new rows of a calculated column
    /// with (file dialect, without '='). The cells themselves store their own formulas.
    pub formula: Option<String>,
    /// `totalsRowFunction` as in the file (`sum`, `average`, `count`, `custom`, ...).
    pub totals_function: Option<String>,
    /// `totalsRowLabel`.
    pub totals_label: Option<String>,
    /// `totalsRowFormula` (with `totals_function == "custom"`), without '='.
    pub totals_formula: Option<String>,
    /// Earlier names of the column (renamed while editing): references written with them
    /// still mean this column, and are rewritten to `name` when saved. Never read from or
    /// written to a file.
    pub aliases: Vec<String>,
    /// `headerRowDxfId`: index into the workbook's `<dxfs>` of the format of the column's
    /// header cell (column formatting, as opposed to the table style). Kept as the file has it.
    pub header_dxf: Option<u32>,
    /// `dataDxfId`: the `<dxfs>` index of the format of the column's data cells.
    pub data_dxf: Option<u32>,
    /// `totalsRowDxfId`: the `<dxfs>` index of the format of the column's totals cell.
    pub totals_dxf: Option<u32>,
}

/// The table-level `<dxfs>` indices of an Excel table: formats Excel applies to a whole
/// part of the table (the header row, the data area, the totals row and their borders). Kept
/// as the file has them; the writer drops an index its workbook has no `<dxf>` for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListDxfs {
    /// `headerRowDxfId`.
    pub header_row: Option<u32>,
    /// `dataDxfId`.
    pub data: Option<u32>,
    /// `totalsRowDxfId`.
    pub totals_row: Option<u32>,
    /// `headerRowBorderDxfId`.
    pub header_row_border: Option<u32>,
    /// `tableBorderDxfId`.
    pub table_border: Option<u32>,
    /// `totalsRowBorderDxfId`.
    pub totals_row_border: Option<u32>,
}

impl ListDxfs {
    /// No part of the table has a differential format.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Table style of an Excel table (`<tableStyleInfo>`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListStyle {
    pub name: Option<String>,
    pub first_column: bool,
    pub last_column: bool,
    pub row_stripes: bool,
    pub column_stripes: bool,
}

/// A column's filter of a table AutoFilter (`<filterColumn>`), kept as the file has it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterColumn {
    /// Index of the column within the table (the file's `colId`), 0-based.
    pub col: u32,
    /// The element's other attributes (`hiddenButton`, `showButton`), in file order.
    pub attrs: Vec<(String, String)>,
    /// The element's children (`<filters>`, `<customFilters>`, ...) as XML text.
    pub xml: String,
}

/// One sort key of a table's [`SortState`] (`<sortCondition>`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SortCondition {
    /// Index of the sorted column within the table, 0-based.
    pub col: u32,
    /// The element's attributes except `ref` (`descending`, `sortBy`, ...), in file order.
    pub attrs: Vec<(String, String)>,
}

/// A table AutoFilter's sort settings (`<sortState>`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SortState {
    /// The element's attributes except `ref` (`columnSort`, `caseSensitive`, ...).
    pub attrs: Vec<(String, String)>,
    pub conditions: Vec<SortCondition>,
}

/// Filter and sort settings of a table's AutoFilter. They follow the columns they belong to
/// through edits; settings of a deleted column are dropped and listed in `lost`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListFilter {
    pub columns: Vec<FilterColumn>,
    pub sort: Option<SortState>,
    /// What an edit dropped (e.g. "filter on deleted column 'Qty'"); shown by
    /// `dropped_on_save`. Never read from or written to a file.
    pub lost: Vec<String>,
}

impl ListFilter {
    /// Whether there is nothing to save.
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty() && self.sort.is_none()
    }

    /// Whether a setting names one of the workbook's differential formats (a filter or sort by
    /// colour).
    pub fn uses_dxfs(&self) -> bool {
        let sorts = self.sort.iter().flat_map(|s| &s.conditions);
        self.columns.iter().any(|c| c.xml.contains("dxfId="))
            || sorts.flat_map(|c| &c.attrs).any(|(k, _)| k == "dxfId")
    }

    /// Follows the deletion of the table columns `first..=last` (`names` are their names,
    /// for the report): settings of those columns are dropped, later columns shift left.
    pub fn delete_columns(&mut self, first: u32, last: u32, names: &[String]) {
        let name = |c: u32| {
            names
                .get(c.wrapping_sub(first) as usize)
                .cloned()
                .unwrap_or_default()
        };
        let n = last - first + 1;
        let mut lost = Vec::new();
        self.columns.retain_mut(|f| {
            if f.col >= first && f.col <= last {
                lost.push(format!("filter on deleted column '{}'", name(f.col)));
                return false;
            }
            if f.col > last {
                f.col -= n;
            }
            true
        });
        if let Some(s) = &mut self.sort {
            let hit: Vec<u32> = s
                .conditions
                .iter()
                .map(|c| c.col)
                .filter(|c| *c >= first && *c <= last)
                .collect();
            if !hit.is_empty() {
                // A sort by a column that is gone is not the same sort any more.
                lost.push(format!("sort by deleted column '{}'", name(hit[0])));
                self.sort = None;
            } else {
                for c in &mut s.conditions {
                    if c.col > last {
                        c.col -= n;
                    }
                }
            }
        }
        self.lost.extend(lost);
    }

    /// Follows `n` columns inserted before table column `at`.
    pub fn insert_columns(&mut self, at: u32, n: u32) {
        for f in &mut self.columns {
            if f.col >= at {
                f.col += n;
            }
        }
        if let Some(s) = &mut self.sort {
            for c in &mut s.conditions {
                if c.col >= at {
                    c.col += n;
                }
            }
        }
    }
}

/// An Excel table (a ListObject, `xl/tables/tableN.xml`): a named range of a sheet with an
/// optional header row and totals row whose columns have names. Formulas refer to its parts
/// with structured references (`Sales[Amount]`, `Sales[@Amount]`, `Sales[#Totals]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListObject {
    /// The name formulas use (`displayName` in the file).
    pub name: String,
    /// Sheet (index into `WorkbookSource::sheets`).
    pub sheet: SheetId,
    /// The whole table, header and totals rows included, in sheet coordinates (row 0 is the
    /// sheet's first row, as in formulas).
    pub range: CellRange,
    /// Header rows at the top of `range` (0 or 1).
    pub header_rows: u32,
    /// Totals rows at the bottom of `range` (0 or 1).
    pub totals_rows: u32,
    /// One entry per column of `range`, left to right.
    pub columns: Vec<ListColumn>,
    /// The table has an AutoFilter (filter buttons in its header row).
    pub auto_filter: bool,
    /// The AutoFilter's filter and sort settings (empty when it has none).
    pub filter: ListFilter,
    pub style: Option<ListStyle>,
    /// Table-level differential formats (`headerRowDxfId` and the like); see [`ListDxfs`].
    pub dxfs: ListDxfs,
    /// Names of columns deleted while editing: references to them are `#REF!` (and are
    /// saved as `#REF!`). Never read from or written to a file.
    pub removed_columns: Vec<String>,
}

impl ListObject {
    /// Whether the table or one of its columns refers to a `<dxf>` format.
    pub fn uses_dxfs(&self) -> bool {
        !self.dxfs.is_empty()
            || self.filter.uses_dxfs()
            || self
                .columns
                .iter()
                .any(|c| c.header_dxf.or(c.data_dxf).or(c.totals_dxf).is_some())
    }

    /// The data rows (between the header and totals rows), None when there are none.
    pub fn data_rows(&self) -> Option<(Row, Row)> {
        let r0 = self.range.r0.checked_add(self.header_rows as u64)?;
        let r1 = self.range.r1.checked_sub(self.totals_rows as u64)?;
        (r0 <= r1).then_some((r0, r1))
    }

    /// The column names the header row's cells give the table, as Excel names them.
    /// `cells[i]` is the text of column `i`'s header cell (None: empty); `edited[i]` says the
    /// cell was just typed over. Columns not edited keep their cell's text (an empty one
    /// its current name) and claim their names first; an edited column takes its text, or
    /// `ColumnN` when emptied, and yields to the others: a duplicate gets a numeric suffix
    /// (`Price2`), ignoring case, and so does a name another column has before this edit
    /// (even one it gives up in the same edit), had before it was renamed
    /// ([`ListColumn::aliases`]), or a deleted column had ([`ListObject::removed_columns`]):
    /// formulas written with it keep meaning what they did. A name moves to another column
    /// only once the file is saved (and reopened without aliases). Writers and editors use the
    /// same rule, so a saved table matches the document's.
    pub fn header_names(&self, cells: &[Option<String>], edited: &[bool]) -> Vec<String> {
        let n = self.columns.len();
        let mut seen = std::collections::HashSet::new();
        let mut out = vec![String::new(); n];
        let is_edited = |i: usize| edited.get(i).copied().unwrap_or(false);
        let text = |i: usize| {
            cells
                .get(i)
                .and_then(|c| c.as_ref())
                .filter(|t| !t.is_empty())
        };
        for pass in [false, true] {
            for (i, col) in self.columns.iter().enumerate() {
                if is_edited(i) != pass {
                    continue;
                }
                let base = match (text(i), pass) {
                    (Some(t), _) => t.clone(),
                    (None, false) if !col.name.is_empty() => col.name.clone(),
                    (None, _) => format!("Column{}", i + 1),
                };
                // An edited column does not take a name that still means another column (its
                // name before this edit, even one it gives up now, or an earlier one) or a
                // deleted one: references written with it would silently change meaning.
                let held = |n: &str| {
                    pass && (self
                        .removed_columns
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(n))
                        || self.columns.iter().enumerate().any(|(j, c)| {
                            j != i
                                && std::iter::once(&c.name)
                                    .chain(&c.aliases)
                                    .any(|a| a.eq_ignore_ascii_case(n))
                        }))
                };
                let mut name = base.clone();
                let mut k = 2;
                while held(&name) || !seen.insert(name.to_uppercase()) {
                    name = format!("{base}{k}");
                    k += 1;
                }
                out[i] = name;
            }
        }
        out
    }
}

/// The text a header cell holding a number gives its table column (shortest round-trip
/// decimal, as [`ListObject::header_names`] expects).
pub fn header_number_text(x: f64) -> String {
    format!("{x}")
}

/// A multi-sheet source (XLSX). CSV/TSV are a one-sheet workbook created by vg-doc.
pub trait WorkbookSource: Send + Sync {
    fn sheets(&self) -> Vec<SheetMeta>;
    fn sheet(&self, index: usize) -> Arc<dyn TableSource>;
    fn styles(&self) -> Arc<StyleSheet>;
    fn props(&self) -> WorkbookProps;
    fn defined_names(&self) -> Vec<DefinedName>;
    /// The workbook's Excel tables (none for sources without them).
    fn tables(&self) -> Vec<ListObject> {
        Vec::new()
    }
    /// Workbooks the formulas refer to (`[1]Sheet1!A1`), in file order. Empty for sources
    /// without external links.
    fn external_books(&self) -> Vec<ExternalBook> {
        Vec::new()
    }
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
    /// Visibility written to the workbook (`state` attribute); XLSX only.
    fn state(&self) -> SheetState {
        SheetState::Visible
    }
    /// Whether [`SheetFeed::rich_text`] may return something.
    fn has_rich_text(&self) -> bool {
        false
    }
    /// The rich-text runs (see [`TableSource::rich_text`]) of the cell the feed gave as output
    /// row `row` (the number passed to `for_each_row`'s callback), column `col`; None for a
    /// cell the user edited or that never held rich text.
    fn rich_text(&self, _row: Row, _col: Col) -> Option<Arc<str>> {
        None
    }
    fn cols(&self) -> Col;
    fn rows(&self) -> u64;
    fn header(&self) -> Option<Vec<String>> {
        None
    }
    fn col_width(&self, _col: Col) -> Option<f32> {
        None
    }
    /// Widths to write as `(first, last, width)` runs: tells the writer how far to look for
    /// `col_width` (columns past the data can have widths too). Empty = only the data columns.
    fn col_widths(&self) -> Vec<(Col, Col, f32)> {
        Vec::new()
    }
    /// Merged ranges to write (output coordinates).
    fn merges(&self) -> Vec<CellRange> {
        Vec::new()
    }
    /// Whole-column default styles to write, as `(first, last, style)` runs.
    fn col_styles(&self) -> Vec<(Col, Col, StyleId)> {
        Vec::new()
    }
    /// Whole-row default styles to write, ascending by output row.
    fn row_styles(&self) -> Vec<(Row, StyleId)> {
        Vec::new()
    }
    /// Streams all rows in output order. Must check `cancel` regularly.
    fn for_each_row(&self, cancel: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memtable::MemTable;

    #[test]
    fn a_filter_or_sort_by_colour_uses_dxfs() {
        let mut f = ListFilter::default();
        assert!(!f.uses_dxfs());
        f.sort = Some(SortState {
            attrs: vec![],
            conditions: vec![SortCondition {
                col: 0,
                attrs: vec![("dxfId".into(), "0".into())],
            }],
        });
        assert!(f.uses_dxfs());
        f.sort = None;
        f.columns.push(FilterColumn {
            xml: "<colorFilter dxfId=\"0\"/>".into(),
            ..FilterColumn::default()
        });
        assert!(f.uses_dxfs());
    }

    #[test]
    fn defaults_report_no_arrays_and_no_formula_enumeration() {
        let t = MemTable::from_rows(None, vec![vec![crate::Value::Empty]]);
        assert_eq!(t.array_formula(0, 0), None);
        assert!(t.array_formulas().is_empty());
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
