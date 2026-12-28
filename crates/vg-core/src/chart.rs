//! Charts: the format-neutral model shared by the XLSX reader/writer (`vg-xlsx`), the document
//! (`vg-doc`, which keeps charts in place across row and column edits) and the renderer
//! (`vg-grid` computes the geometry, the app paints it).
//!
//! A chart is a floating object anchored to cells ([`ChartAnchor`]) whose series read their
//! data from cell ranges ([`ChartRef`]) of any sheet. Values are not stored in the model: the
//! ranges are evaluated live from the sheet. Each source also carries the values the file cached
//! for it ([`ChartSource::cache`]), which are shown when the reference cannot be evaluated (a
//! named range, several areas, another workbook).
use crate::addr::{CellRange, Col, MAX_COLS_XLSX, MAX_ROWS_XLSX};
use crate::error::Result;
use crate::job::Cancel;
use crate::rowmap::RowMap;
use crate::value::{Raw, Value};
use std::sync::Arc;

/// EMUs (English Metric Units, the unit of DrawingML) per pixel at 96 dpi.
pub const EMU_PER_PX: i64 = 9525;

/// What a chart draws. Variants of the file formats that are drawn the same way here (3-D
/// columns, doughnuts, bubbles ...) map to the nearest kind; the file keeps its own type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChartKind {
    /// Vertical bars.
    Column,
    /// Horizontal bars.
    Bar,
    Line,
    Pie,
    /// X/Y points; the series' categories are its X values.
    Scatter,
    Area,
    /// A type that is kept in the file but not drawn (radar, stock, surface ...): a placeholder
    /// box is shown instead.
    Other,
}

/// How the series of a bar, line or area chart are combined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChartGrouping {
    /// Side by side (bars: clustered) or overlapping (lines, areas).
    #[default]
    Standard,
    /// On top of each other.
    Stacked,
    /// On top of each other, scaled to 100% per category.
    PercentStacked,
}

/// A rectangle of cells on a named sheet, as a chart formula writes it (`Sheet1!$B$2:$B$9`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChartRef {
    pub sheet: String,
    pub range: CellRange,
}

impl ChartRef {
    /// Parses a single-area reference with a sheet name: `Sheet1!$A$1:$A$9`, `'My Sheet'!B2`,
    /// `Data!$C:$C`, `Data!$2:$2`. `None` for anything else (names, several areas, external
    /// workbooks, functions).
    pub fn parse(text: &str) -> Option<ChartRef> {
        let t = text.trim();
        let (sheet, rest) = if let Some(q) = t.strip_prefix('\'') {
            // Quoted name: '' is an escaped quote.
            let mut name = String::new();
            let mut it = q.char_indices().peekable();
            let mut end = None;
            while let Some((i, ch)) = it.next() {
                if ch == '\'' {
                    if it.peek().map(|x| x.1) == Some('\'') {
                        name.push('\'');
                        it.next();
                    } else {
                        end = Some(i + 1);
                        break;
                    }
                } else {
                    name.push(ch);
                }
            }
            let rest = q.get(end?..)?.strip_prefix('!')?;
            (name, rest)
        } else {
            let (s, r) = t.split_once('!')?;
            if s.is_empty() || s.contains(['[', ']', '(', ')', ',', ' ', '\'', '"']) {
                return None;
            }
            (s.to_string(), r)
        };
        if sheet.is_empty() || sheet.contains(['[', ']']) {
            return None;
        }
        let range = parse_area(rest)?;
        Some(ChartRef { sheet, range })
    }

    /// The reference as a chart formula: quoted sheet name when needed, absolute addresses.
    pub fn to_formula(&self) -> String {
        let mut s = quote_sheet(&self.sheet);
        s.push('!');
        let r = &self.range;
        let whole_cols = r.r0 == 0 && r.r1 + 1 >= MAX_ROWS_XLSX;
        let whole_rows = r.c0 == 0 && r.c1 + 1 >= MAX_COLS_XLSX;
        if whole_cols && !whole_rows {
            s.push_str(&format!(
                "${}:${}",
                crate::addr::col_name(r.c0),
                crate::addr::col_name(r.c1)
            ));
        } else if whole_rows && !whole_cols {
            s.push_str(&format!("${}:${}", r.r0 + 1, r.r1 + 1));
        } else {
            let cell = |row: u64, col: Col| format!("${}${}", crate::addr::col_name(col), row + 1);
            s.push_str(&cell(r.r0, r.c0));
            if (r.r0, r.c0) != (r.r1, r.c1) {
                s.push(':');
                s.push_str(&cell(r.r1, r.c1));
            }
        }
        s
    }

    /// Whether it is on sheet `name` (sheet names compare without regard to case, as in Excel).
    pub fn is_on(&self, name: &str) -> bool {
        self.sheet.to_lowercase() == name.to_lowercase()
    }
}

/// `name` as it is written before `!` in a formula: quoted (with `'` doubled) unless it is a
/// plain identifier that cannot be read as a cell address.
pub fn quote_sheet(name: &str) -> String {
    let plain = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
        && parse_cell(name).is_none()
        && !looks_r1c1(name);
    if plain {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', "''"))
    }
}

fn looks_r1c1(s: &str) -> bool {
    let u = s.to_ascii_uppercase();
    let b = u.as_bytes();
    if b.first() != Some(&b'R') {
        return false;
    }
    let mut i = 1;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == b.len() {
        return true;
    }
    if b[i] != b'C' {
        return false;
    }
    b[i + 1..].iter().all(u8::is_ascii_digit)
}

/// `$A$1` / `B7` -> (row, col), 0-based.
fn parse_cell(s: &str) -> Option<(u64, Col)> {
    let b = s.as_bytes();
    let mut i = usize::from(b.first() == Some(&b'$'));
    let mut col: u64 = 0;
    let start = i;
    while i < b.len() && b[i].is_ascii_alphabetic() {
        col = col * 26 + u64::from(b[i].to_ascii_uppercase() - b'A' + 1);
        i += 1;
        if i - start > 3 {
            return None;
        }
    }
    if i == start {
        return None;
    }
    if b.get(i) == Some(&b'$') {
        i += 1;
    }
    let digits = &s[i..];
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let row: u64 = digits.parse().ok()?;
    if row == 0 || row > MAX_ROWS_XLSX || col > u64::from(MAX_COLS_XLSX) {
        return None;
    }
    Some((row - 1, (col - 1) as Col))
}

fn parse_col(s: &str) -> Option<Col> {
    let s = s.strip_prefix('$').unwrap_or(s);
    if s.is_empty() || s.len() > 3 || !s.bytes().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut col: u64 = 0;
    for c in s.bytes() {
        col = col * 26 + u64::from(c.to_ascii_uppercase() - b'A' + 1);
    }
    (col <= u64::from(MAX_COLS_XLSX)).then(|| (col - 1) as Col)
}

fn parse_row(s: &str) -> Option<u64> {
    let s = s.strip_prefix('$').unwrap_or(s);
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let r: u64 = s.parse().ok()?;
    (1..=MAX_ROWS_XLSX).contains(&r).then(|| r - 1)
}

fn parse_area(s: &str) -> Option<CellRange> {
    match s.split_once(':') {
        None => {
            let (r, c) = parse_cell(s)?;
            Some(CellRange {
                r0: r,
                c0: c,
                r1: r,
                c1: c,
            })
        }
        Some((a, b)) => {
            if let (Some(a), Some(b)) = (parse_cell(a), parse_cell(b)) {
                return Some(CellRange::new(
                    crate::addr::CellRef { row: a.0, col: a.1 },
                    crate::addr::CellRef { row: b.0, col: b.1 },
                ));
            }
            if let (Some(a), Some(b)) = (parse_col(a), parse_col(b)) {
                return Some(CellRange {
                    r0: 0,
                    c0: a.min(b),
                    r1: MAX_ROWS_XLSX - 1,
                    c1: a.max(b),
                });
            }
            let (a, b) = (parse_row(a)?, parse_row(b)?);
            Some(CellRange {
                r0: a.min(b),
                c0: 0,
                r1: a.max(b),
                c1: MAX_COLS_XLSX - 1,
            })
        }
    }
}

/// Where a series (or a title) gets its values.
#[derive(Clone, Debug, Default)]
pub struct ChartSource {
    /// The formula as the file wrote it (without `=`), `None` for literal values.
    pub formula: Option<String>,
    /// The formula as a cell range, when it is one (evaluated live).
    pub range: Option<ChartRef>,
    /// The values the file cached (or the literal values), shown when `range` is `None`.
    pub cache: Arc<[Value]>,
    /// Given by the user rather than read from the file (row and column edits that move it do
    /// not count). Where it came from is not part of what it is: `==` ignores it.
    pub edited: bool,
}

impl PartialEq for ChartSource {
    fn eq(&self, o: &Self) -> bool {
        self.formula == o.formula && self.range == o.range && self.cache == o.cache
    }
}

impl ChartSource {
    /// A source that reads `r`.
    pub fn of(r: ChartRef) -> ChartSource {
        ChartSource {
            formula: Some(r.to_formula()),
            range: Some(r),
            cache: Arc::from(Vec::new()),
            edited: true,
        }
    }

    /// A literal text (a typed title or series name).
    pub fn text(s: &str) -> ChartSource {
        ChartSource {
            formula: None,
            range: None,
            cache: Arc::from(vec![Value::Text(Arc::from(s))]),
            edited: true,
        }
    }

    /// Whether the formula may read sheet `name` although it could not be parsed into a range
    /// (it is then not known how to follow a row or column edit of that sheet).
    fn opaque_mention(&self, name: &str) -> bool {
        match (&self.formula, &self.range) {
            (Some(f), None) => f.to_lowercase().contains(&name.to_lowercase()),
            _ => false,
        }
    }
}

/// The colour a series is drawn with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SeriesFill {
    /// Colour [`ChartSeries::color_no`] of the default palette.
    #[default]
    Auto,
    Rgb([u8; 3]),
    /// Not painted (the invisible base of a waterfall chart); it still takes part in stacking.
    None,
}

/// One data series: values, categories (X values for a scatter chart) and a name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChartSeries {
    /// The plot group it belongs to: 0 is the chart's own type, `n` is [`Chart::more`]`[n - 1]`.
    pub group: u16,
    /// Which series of the opened file's chart this is; `None` for one added since. Editing
    /// keeps it, so a save knows which part of the file to rewrite.
    pub file_id: Option<u32>,
    pub fill: SeriesFill,
    /// Its number in the palette: kept when a series before it is removed, so that it keeps
    /// its colour.
    pub color_no: u16,
    /// Colours of single points (pie slices, highlighted bars), by point index.
    pub point_fills: Vec<(u32, [u8; 3])>,
    pub name: Option<ChartSource>,
    /// Category labels, or X values of a scatter chart.
    pub cat: Option<ChartSource>,
    /// Values (Y values of a scatter chart).
    pub val: Option<ChartSource>,
}

/// A corner of an anchor: a cell and an offset into it, in EMUs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AnchorPoint {
    pub row: u32,
    pub col: Col,
    pub row_off: i64,
    pub col_off: i64,
}

/// How a chart follows the cells under it (`editAs` of a two-cell anchor).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AnchorMode {
    /// Moves and resizes with its cells.
    #[default]
    TwoCell,
    /// Moves with its top-left cell, keeps its size.
    OneCell,
    /// Stays where it is.
    Absolute,
}

/// Where a chart sits on its sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChartAnchor {
    pub from: AnchorPoint,
    /// Bottom-right corner; `None` for a one-cell anchor, sized by `ext`.
    pub to: Option<AnchorPoint>,
    /// Width and height in EMUs, used when `to` is `None`.
    pub ext: (i64, i64),
    pub mode: AnchorMode,
}

impl ChartAnchor {
    /// A two-cell anchor covering whole cells: `cols` columns and `rows` rows from (`row`,
    /// `col`).
    pub fn cells(row: u32, col: Col, rows: u32, cols: Col) -> ChartAnchor {
        ChartAnchor {
            from: AnchorPoint {
                row,
                col,
                ..AnchorPoint::default()
            },
            to: Some(AnchorPoint {
                row: row.saturating_add(rows.max(1)),
                col: col.saturating_add(cols.max(1)),
                ..AnchorPoint::default()
            }),
            ext: (0, 0),
            mode: AnchorMode::TwoCell,
        }
    }

    /// The anchor after its sheet's rows and columns moved by `m`; `None` when all of its cells
    /// were deleted.
    pub fn moved(&self, m: &dyn SpanMap) -> Option<ChartAnchor> {
        move_anchor(self, m)
    }

    /// First and last row the anchor covers (a corner at offset 0 of a row does not cover it).
    pub fn row_span(&self) -> (u32, u32) {
        span(self.from.row, self.to.map(|t| (t.row, t.row_off)))
    }

    /// First and last column the anchor covers.
    pub fn col_span(&self) -> (u32, u32) {
        span(self.from.col, self.to.map(|t| (t.col, t.col_off)))
    }
}

fn span(from: u32, to: Option<(u32, i64)>) -> (u32, u32) {
    match to {
        None => (from, from),
        Some((t, off)) if off <= 0 && t > from => (from, t - 1),
        Some((t, _)) => (from, t.max(from)),
    }
}

/// One chart type of a combination chart, with the axes its series are plotted on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChartGroup {
    pub kind: ChartKind,
    pub grouping: ChartGrouping,
    /// Plotted against the secondary value axis (on the right).
    pub secondary: bool,
}

/// Where the legend sits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LegendPos {
    #[default]
    Right,
    Left,
    Top,
    Bottom,
}

/// A chart on a sheet.
#[derive(Clone, Debug, PartialEq)]
pub struct Chart {
    /// Type of the first (often the only) plot group.
    pub kind: ChartKind,
    /// Grouping of the first plot group.
    pub grouping: ChartGrouping,
    /// The further plot groups of a combination chart (bars and a line, a secondary axis).
    pub more: Vec<ChartGroup>,
    /// The title (literal text in `cache`, or a cell reference); `None` when it has none.
    pub title: Option<ChartSource>,
    /// Title of the category axis (the X axis of a scatter chart).
    pub cat_title: Option<ChartSource>,
    /// Title of the value axis.
    pub val_title: Option<ChartSource>,
    /// Title of the secondary value axis.
    pub val2_title: Option<ChartSource>,
    pub series: Vec<ChartSeries>,
    pub anchor: ChartAnchor,
    pub legend: bool,
    pub legend_pos: LegendPos,
    /// Whether cells in hidden (filtered out) rows are plotted too (`plotVisOnly` is 0).
    pub plot_hidden: bool,
}

/// Where rows and columns went after an insert or delete, as spans: the rows `lo..=hi` are now
/// the returned span (`None` when all of them were deleted). Inserted rows inside the span grow
/// it, deleted ones shrink it.
pub trait SpanMap {
    fn rows(&self, lo: u64, hi: u64) -> Option<(u64, u64)>;
    fn cols(&self, lo: Col, hi: Col) -> Option<(Col, Col)>;
}

/// Read access to the cells charts plot, for a background thread (implemented by the
/// document over its sheets; may block on disk).
pub trait ChartValues: Send + Sync {
    /// Number of cells of `r` that hold data: the range cut to its sheet's used extent, row by
    /// row (a range of several columns counts every cell). `None` when the sheet does not exist.
    fn len(&self, r: &ChartRef) -> Option<u64>;
    /// Visits the cells of `r` (cut like [`ChartValues::len`]) in order: down the column for a
    /// one-column range, along the row for a one-row range, row by row otherwise, with their
    /// index in that order. Checks `cancel` regularly.
    fn read(&self, r: &ChartRef, cancel: &Cancel, f: &mut dyn FnMut(u64, &Raw<'_>)) -> Result<()>;

    /// The number the text `t` of a cell stands for. `None` where text is text (Excel plots it
    /// as zero); the cells of a CSV are all text, and those that read as numbers are numbers.
    fn text_number(&self, t: &str) -> Option<f64> {
        let _ = t;
        None
    }

    /// Number of cells of `r` a chart plots while its sheet is sorted or filtered: like
    /// [`ChartValues::len`], without the rows a filter hides unless `hidden`.
    fn plotted_len(&self, r: &ChartRef, hidden: bool) -> Option<u64> {
        let _ = hidden;
        self.len(r)
    }

    /// Visits the cells of `r` as a chart plots them: in the order the sheet shows their rows
    /// (a sort), without the rows a filter hides unless `hidden`. The index counts the plotted
    /// cells; they may come in any order.
    fn read_plotted(
        &self,
        r: &ChartRef,
        hidden: bool,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &Raw<'_>),
    ) -> Result<()> {
        let _ = hidden;
        self.read(r, cancel, f)
    }
}

/// Which rows of a sheet a filter leaves on screen. Charts sit on the sheet's own rows: a
/// hidden row has no height, and a sort moves the cells but not the charts.
#[derive(Clone, Debug)]
pub struct ShownRows {
    /// The rows shown, ascending; `None` when nothing is filtered.
    shown: Option<RowMap>,
    /// Rows of the sheet; those past them (blank ones below the data) are always shown.
    rows: u64,
}

impl ShownRows {
    /// `shown` must hold its rows in ascending order (the result of a filter).
    pub fn new(shown: Option<RowMap>, rows: u64) -> ShownRows {
        ShownRows { shown, rows }
    }

    /// Whether every row is shown.
    pub fn all(&self) -> bool {
        self.shown.is_none()
    }

    /// Number of rows shown above `row`: where it is on screen (the next one shown, when it
    /// is hidden itself).
    pub fn above(&self, row: u64) -> u64 {
        let Some(m) = &self.shown else { return row };
        if row >= self.rows {
            return m.len() + (row - self.rows);
        }
        let (mut lo, mut hi) = (0, m.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if m.get(mid) < row {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// The `k`th row shown.
    pub fn nth(&self, k: u64) -> u64 {
        match &self.shown {
            None => k,
            Some(m) if k < m.len() => m.get(k),
            Some(m) => self.rows + (k - m.len()),
        }
    }

    pub fn is_shown(&self, row: u64) -> bool {
        self.nth(self.above(row)) == row
    }
}

/// Why a chart cannot follow a row or column edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartLoss {
    /// Every cell under the chart was deleted.
    Anchor,
    /// A series or the title refers to cells that were all deleted.
    Data,
    /// A formula of the chart reads the edited sheet but is not a plain range.
    Formula,
}

/// What a row or column edit did to a chart.
#[derive(Clone, Debug, PartialEq)]
pub enum ChartMove {
    Same,
    Moved(Box<Chart>),
    Gone(ChartLoss),
}

impl Chart {
    /// Every source of the chart (its title and axis titles, then each series' name,
    /// categories and values).
    pub fn sources(&self) -> impl Iterator<Item = &ChartSource> {
        self.title
            .iter()
            .chain(&self.cat_title)
            .chain(&self.val_title)
            .chain(&self.val2_title)
            .chain(
                self.series
                    .iter()
                    .flat_map(|s| s.name.iter().chain(s.cat.iter()).chain(s.val.iter())),
            )
    }

    /// The sources that are one text: the titles and the names of the series.
    pub fn texts_mut(&mut self) -> impl Iterator<Item = &mut ChartSource> {
        self.title
            .iter_mut()
            .chain(&mut self.cat_title)
            .chain(&mut self.val_title)
            .chain(&mut self.val2_title)
            .chain(self.series.iter_mut().filter_map(|s| s.name.as_mut()))
    }

    /// [`Self::sources`], to change them.
    pub fn sources_mut(&mut self) -> impl Iterator<Item = &mut ChartSource> {
        self.title
            .iter_mut()
            .chain(&mut self.cat_title)
            .chain(&mut self.val_title)
            .chain(&mut self.val2_title)
            .chain(self.series.iter_mut().flat_map(|s| {
                s.name
                    .iter_mut()
                    .chain(s.cat.iter_mut())
                    .chain(s.val.iter_mut())
            }))
    }

    /// Plot group `i` (0 is the chart's own type). A series never names a group that does not
    /// exist; one that did would be read as the first.
    pub fn group(&self, i: u16) -> ChartGroup {
        let first = ChartGroup {
            kind: self.kind,
            grouping: self.grouping,
            secondary: false,
        };
        match usize::from(i).checked_sub(1) {
            Some(k) => self.more.get(k).copied().unwrap_or(first),
            None => first,
        }
    }

    /// Every plot group, the first one first.
    pub fn groups(&self) -> impl Iterator<Item = ChartGroup> + '_ {
        std::iter::once(self.group(0)).chain(self.more.iter().copied())
    }

    /// Whether any group is plotted against the secondary value axis.
    pub fn has_secondary(&self) -> bool {
        self.more.iter().any(|g| g.secondary)
    }

    /// Whether the chart plots X/Y points (all of its groups do).
    pub fn is_xy(&self) -> bool {
        self.groups().all(|g| g.kind == ChartKind::Scatter)
    }

    /// Makes the whole chart one of `kind` with `grouping`, as Excel's Change Chart Type does:
    /// the groups of a combination chart become one, on the primary axes. A pie chart has no
    /// axes, so their titles go.
    pub fn set_type(&mut self, kind: ChartKind, grouping: ChartGrouping) {
        self.kind = kind;
        self.grouping = match kind {
            ChartKind::Pie | ChartKind::Scatter => ChartGrouping::Standard,
            _ => grouping,
        };
        self.more.clear();
        self.val2_title = None;
        for s in &mut self.series {
            s.group = 0;
        }
        if kind == ChartKind::Pie {
            self.cat_title = None;
            self.val_title = None;
        }
    }

    /// Adds `s` to the first plot group, after the series it has. Returns its position.
    pub fn add_series(&mut self, s: ChartSeries) -> usize {
        let at = self
            .series
            .iter()
            .rposition(|x| x.group == 0)
            .map_or(0, |i| i + 1);
        let color_no = self.series.iter().map(|s| s.color_no + 1).max();
        self.series.insert(
            at,
            ChartSeries {
                color_no: color_no.unwrap_or(0),
                group: 0,
                file_id: None,
                ..s
            },
        );
        at
    }

    /// Removes series `i`. A plot group left without series goes with it; when the first one
    /// goes, the next takes its place (and its axes become the primary ones).
    pub fn remove_series(&mut self, i: usize) {
        if i >= self.series.len() {
            return;
        }
        self.series.remove(i);
        let used = |g: u16, s: &[ChartSeries]| s.iter().any(|x| x.group == g);
        for g in (0..=self.more.len() as u16).rev() {
            if self.more.is_empty() || used(g, &self.series) {
                continue;
            }
            if g == 0 {
                let next = self.more.remove(0);
                self.kind = next.kind;
                self.grouping = next.grouping;
                if next.secondary {
                    for m in &mut self.more {
                        m.secondary = !m.secondary;
                    }
                    std::mem::swap(&mut self.val_title, &mut self.val2_title);
                }
            } else {
                self.more.remove(usize::from(g) - 1);
            }
            for s in self.series.iter_mut().filter(|s| s.group > g) {
                s.group -= 1;
            }
        }
        if !self.has_secondary() {
            self.val2_title = None;
        }
    }

    /// Points the references to sheet `old` at sheet `new` instead.
    pub fn rename_sheet(&mut self, old: &str, new: &str) {
        for s in self.sources_mut() {
            if let Some(r) = s.range.as_mut().filter(|r| r.is_on(old)) {
                r.sheet = new.to_string();
                s.formula = Some(r.to_formula());
            }
        }
    }

    /// The chart after rows or columns of sheet `sheet` moved (`m`). `home` says whether the
    /// chart itself is on that sheet (then its anchor moves too); references into that sheet
    /// follow their cells wherever the chart is. Ranges grow and shrink like Excel's; a chart
    /// whose cells or whose data were all deleted is gone.
    pub fn moved(&self, home: bool, sheet: &str, m: &dyn SpanMap) -> ChartMove {
        let mut c = self.clone();
        if home {
            match move_anchor(&self.anchor, m) {
                Some(a) => c.anchor = a,
                None => return ChartMove::Gone(ChartLoss::Anchor),
            }
        }
        if self.sources().any(|s| s.opaque_mention(sheet)) {
            return ChartMove::Gone(ChartLoss::Formula);
        }
        for s in c.sources_mut() {
            let Some(r) = s.range.as_ref().filter(|r| r.is_on(sheet)) else {
                continue;
            };
            let g = r.range;
            let whole_cols = g.r0 == 0 && g.r1 + 1 >= MAX_ROWS_XLSX;
            let whole_rows = g.c0 == 0 && g.c1 + 1 >= MAX_COLS_XLSX;
            let rows = if whole_cols {
                Some((g.r0, g.r1))
            } else {
                m.rows(g.r0, g.r1)
                    .map(|(a, b)| (a, b.min(MAX_ROWS_XLSX - 1)))
            };
            let cols = if whole_rows {
                Some((g.c0, g.c1))
            } else {
                m.cols(g.c0, g.c1)
                    .map(|(a, b)| (a, b.min(MAX_COLS_XLSX - 1)))
            };
            let (Some((r0, r1)), Some((c0, c1))) = (rows, cols) else {
                return ChartMove::Gone(ChartLoss::Data);
            };
            if r0 > r1 || c0 > c1 || r0 >= MAX_ROWS_XLSX || c0 >= MAX_COLS_XLSX {
                return ChartMove::Gone(ChartLoss::Data);
            }
            let range = CellRange { r0, c0, r1, c1 };
            if range != g {
                let nr = ChartRef {
                    sheet: r.sheet.clone(),
                    range,
                };
                s.formula = Some(nr.to_formula());
                s.range = Some(nr);
            }
        }
        if c == *self {
            ChartMove::Same
        } else {
            ChartMove::Moved(Box::new(c))
        }
    }

    /// A chart of `kind` over the cells `range` of sheet `sheet`, laid out as Excel does for a
    /// selection: series run down the columns when the range has at least as many rows as
    /// columns, else along the rows. `header` says the first row (column) holds the series
    /// names, `labels` that the first column (row) holds the categories (the X values of a
    /// scatter chart). A pie chart shows its first series.
    pub fn from_range(
        kind: ChartKind,
        sheet: &str,
        range: CellRange,
        header: bool,
        labels: bool,
        anchor: ChartAnchor,
    ) -> Chart {
        let by_cols = range.rows() >= u64::from(range.cols());
        let at = |r0: u64, c0: Col, r1: u64, c1: Col| ChartRef {
            sheet: sheet.to_string(),
            range: CellRange { r0, c0, r1, c1 },
        };
        let mut series = Vec::new();
        if by_cols {
            let r0 = range.r0 + u64::from(header && range.rows() > 1);
            let c0 = range.c0 + Col::from(labels && range.cols() > 1);
            for c in c0..=range.c1 {
                series.push(ChartSeries {
                    name: (r0 > range.r0).then(|| ChartSource::of(at(range.r0, c, range.r0, c))),
                    cat: (c0 > range.c0)
                        .then(|| ChartSource::of(at(r0, range.c0, range.r1, range.c0))),
                    val: Some(ChartSource::of(at(r0, c, range.r1, c))),
                    ..ChartSeries::default()
                });
            }
        } else {
            let c0 = range.c0 + Col::from(header && range.cols() > 1);
            let r0 = range.r0 + u64::from(labels && range.rows() > 1);
            for r in r0..=range.r1 {
                series.push(ChartSeries {
                    name: (c0 > range.c0).then(|| ChartSource::of(at(r, range.c0, r, range.c0))),
                    cat: (r0 > range.r0)
                        .then(|| ChartSource::of(at(range.r0, c0, range.r0, range.c1))),
                    val: Some(ChartSource::of(at(r, c0, r, range.c1))),
                    ..ChartSeries::default()
                });
            }
        }
        if kind == ChartKind::Pie {
            series.truncate(1);
        }
        for (k, s) in series.iter_mut().enumerate() {
            s.color_no = k as u16;
        }
        Chart {
            kind,
            grouping: ChartGrouping::Standard,
            more: Vec::new(),
            title: None,
            cat_title: None,
            val_title: None,
            val2_title: None,
            legend: kind == ChartKind::Pie || series.len() > 1,
            legend_pos: LegendPos::Right,
            plot_hidden: false,
            series,
            anchor,
        }
    }
}

fn move_anchor(a: &ChartAnchor, m: &dyn SpanMap) -> Option<ChartAnchor> {
    if a.mode == AnchorMode::Absolute {
        return Some(*a);
    }
    let (r_lo, r_hi) = a.row_span();
    let (c_lo, c_hi) = a.col_span();
    let rows = m.rows(u64::from(r_lo), u64::from(r_hi))?;
    let cols = m.cols(c_lo, c_hi)?;
    let rows = (narrow(rows.0)?, narrow(rows.1)?);
    let mut out = *a;
    // The top-left corner: its cell where it went, or the first surviving one (offset 0).
    let from_row = match m.rows(u64::from(a.from.row), u64::from(a.from.row)) {
        Some((r, _)) => (narrow(r)?, a.from.row_off),
        None => (rows.0, 0),
    };
    let from_col = match m.cols(a.from.col, a.from.col) {
        Some((c, _)) => (c, a.from.col_off),
        None => (cols.0, 0),
    };
    out.from = AnchorPoint {
        row: from_row.0,
        row_off: from_row.1,
        col: from_col.0,
        col_off: from_col.1,
    };
    if let Some(to) = a.to {
        out.to = Some(match a.mode {
            AnchorMode::OneCell => AnchorPoint {
                row: out
                    .from
                    .row
                    .saturating_add(to.row.saturating_sub(a.from.row)),
                col: out
                    .from
                    .col
                    .saturating_add(to.col.saturating_sub(a.from.col)),
                ..to
            },
            _ => {
                let row = if to.row_off <= 0 && to.row > r_lo {
                    (rows.1.saturating_add(1), 0)
                } else {
                    match m.rows(u64::from(to.row), u64::from(to.row)) {
                        Some((r, _)) => (narrow(r)?, to.row_off),
                        None => (rows.1.saturating_add(1), 0),
                    }
                };
                let col = if to.col_off <= 0 && to.col > c_lo {
                    (cols.1.saturating_add(1), 0)
                } else {
                    match m.cols(to.col, to.col) {
                        Some((c, _)) => (c, to.col_off),
                        None => (cols.1.saturating_add(1), 0),
                    }
                };
                AnchorPoint {
                    row: row.0,
                    row_off: row.1,
                    col: col.0,
                    col_off: col.1,
                }
            }
        });
    }
    Some(out)
}

fn narrow(r: u64) -> Option<u32> {
    u32::try_from(r).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
        CellRange { r0, c0, r1, c1 }
    }

    #[test]
    fn parse_and_print_refs() {
        let x = ChartRef::parse("Sheet1!$B$2:$B$9").unwrap();
        assert_eq!(x.sheet, "Sheet1");
        assert_eq!(x.range, r(1, 1, 8, 1));
        assert_eq!(x.to_formula(), "Sheet1!$B$2:$B$9");
        let q = ChartRef::parse("'My ''Data'''!C3").unwrap();
        assert_eq!(q.sheet, "My 'Data'");
        assert_eq!(q.range, r(2, 2, 2, 2));
        assert_eq!(q.to_formula(), "'My ''Data'''!$C$3");
        let rev = ChartRef::parse("S!$B$9:$A$2").unwrap();
        assert_eq!(rev.range, r(1, 0, 8, 1));
        let col = ChartRef::parse("S!$C:$D").unwrap();
        assert_eq!(col.range, r(0, 2, MAX_ROWS_XLSX - 1, 3));
        assert_eq!(col.to_formula(), "S!$C:$D");
        let row = ChartRef::parse("S!$2:$3").unwrap();
        assert_eq!(row.to_formula(), "S!$2:$3");
        for bad in [
            "$A$1",
            "MyName",
            "(S!$A$1,S!$A$3)",
            "[1]S!$A$1",
            "S!",
            "S!A0",
            "S!XFE1",
            "'S!A1",
            "SUM(S!A1)",
        ] {
            assert!(ChartRef::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_sheet("Data"), "Data");
        assert_eq!(quote_sheet("Q1.2024"), "Q1.2024");
        for q in ["A1", "R1C1", "R2", "My Sheet", "1abc", "a-b", "it's"] {
            assert!(quote_sheet(q).starts_with('\''), "{q}");
        }
    }

    /// Inserts `n` rows/cols before `at` (rows when `rows`), or deletes when `n < 0`.
    struct Shift {
        rows: bool,
        at: u64,
        n: i64,
    }

    impl Shift {
        fn map(&self, lo: u64, hi: u64) -> Option<(u64, u64)> {
            if self.n >= 0 {
                let n = self.n as u64;
                let f = |x: u64| if x >= self.at { x + n } else { x };
                Some((f(lo), f(hi)))
            } else {
                let n = (-self.n) as u64;
                let end = self.at + n;
                let f = |x: u64| if x >= end { x - n } else { x };
                let keep_lo = if lo >= self.at && lo < end { end } else { lo };
                let keep_hi = if hi >= self.at && hi < end {
                    self.at.checked_sub(1)?
                } else {
                    hi
                };
                if keep_lo > keep_hi {
                    return None;
                }
                Some((f(keep_lo), f(keep_hi)))
            }
        }
    }

    impl SpanMap for Shift {
        fn rows(&self, lo: u64, hi: u64) -> Option<(u64, u64)> {
            if self.rows {
                self.map(lo, hi)
            } else {
                Some((lo, hi))
            }
        }
        fn cols(&self, lo: Col, hi: Col) -> Option<(Col, Col)> {
            if self.rows {
                Some((lo, hi))
            } else {
                self.map(u64::from(lo), u64::from(hi))
                    .map(|(a, b)| (a as Col, b as Col))
            }
        }
    }

    fn sample() -> Chart {
        Chart::from_range(
            ChartKind::Column,
            "Data",
            r(0, 0, 10, 2),
            true,
            true,
            ChartAnchor::cells(2, 5, 10, 6),
        )
    }

    /// Bars, and a line on the secondary axis.
    fn combo() -> Chart {
        let mut c = sample();
        c.more = vec![ChartGroup {
            kind: ChartKind::Line,
            grouping: ChartGrouping::Standard,
            secondary: true,
        }];
        c.series[1].group = 1;
        c.val_title = Some(ChartSource::text("left"));
        c.val2_title = Some(ChartSource::text("right"));
        c
    }

    #[test]
    fn removing_the_last_series_of_a_group_removes_the_group() {
        let mut c = combo();
        c.remove_series(1);
        assert_eq!((c.kind, c.more.len()), (ChartKind::Column, 0));
        assert_eq!(c.val_title, Some(ChartSource::text("left")));
        assert!(c.val2_title.is_none());
        // The first group goes: the line takes over, on what is now the primary axis.
        let mut c = combo();
        c.remove_series(0);
        assert_eq!((c.kind, c.more.len()), (ChartKind::Line, 0));
        assert_eq!(c.series[0].group, 0);
        assert_eq!(c.val_title, Some(ChartSource::text("right")));
        assert!(c.val2_title.is_none());
        c.remove_series(7);
        assert_eq!(c.series.len(), 1);
    }

    #[test]
    fn shown_rows_count_what_a_filter_left() {
        struct Rows(Vec<u64>);
        impl crate::RowIndex for Rows {
            fn len(&self) -> u64 {
                self.0.len() as u64
            }
            fn get(&self, k: u64) -> u64 {
                self.0[k as usize]
            }
            fn position(&self, r: u64) -> Option<u64> {
                self.0.iter().position(|x| *x == r).map(|p| p as u64)
            }
        }
        let m = RowMap::Mapped(std::sync::Arc::new(Rows(vec![0, 3, 4, 9])));
        let s = ShownRows::new(Some(m), 10);
        let above: Vec<u64> = (0..12).map(|r| s.above(r)).collect();
        assert_eq!(above, [0, 1, 1, 1, 2, 3, 3, 3, 3, 3, 4, 5]);
        assert_eq!((s.nth(1), s.nth(3), s.nth(4), s.nth(6)), (3, 9, 10, 12));
        assert!(s.is_shown(3) && !s.is_shown(5) && s.is_shown(11) && !s.all());
        let all = ShownRows::new(None, 10);
        assert!(all.all() && all.is_shown(5) && all.above(7) == 7 && all.nth(20) == 20);
    }

    #[test]
    fn a_type_change_joins_the_groups() {
        let mut c = combo();
        c.set_type(ChartKind::Area, ChartGrouping::Stacked);
        assert!(c.more.is_empty() && c.series.iter().all(|s| s.group == 0));
        assert_eq!(c.grouping, ChartGrouping::Stacked);
        assert!(c.val_title.is_some() && c.val2_title.is_none());
        c.set_type(ChartKind::Pie, ChartGrouping::Stacked);
        assert_eq!(c.grouping, ChartGrouping::Standard);
        assert!(c.val_title.is_none());
    }

    #[test]
    fn a_new_series_joins_the_first_group() {
        let mut c = combo();
        let at = c.add_series(ChartSeries {
            group: 1,
            file_id: Some(9),
            ..ChartSeries::default()
        });
        assert_eq!(at, 1);
        assert_eq!((c.series[1].group, c.series[1].file_id), (0, None));
        assert_eq!(c.series[2].group, 1);
    }

    #[test]
    fn axis_titles_follow_row_edits() {
        let mut c = combo();
        c.val2_title = Some(ChartSource::of(ChartRef {
            sheet: "Data".into(),
            range: r(5, 0, 5, 0),
        }));
        c.rename_sheet("Data", "New");
        let f = c.val2_title.and_then(|t| t.formula);
        assert_eq!(f.as_deref(), Some("New!$A$6"));
    }

    #[test]
    fn from_range_by_columns_and_rows() {
        let c = sample();
        assert_eq!(c.series.len(), 2);
        let s = &c.series[0];
        assert_eq!(
            s.name.as_ref().unwrap().formula.as_deref(),
            Some("Data!$B$1")
        );
        assert_eq!(
            s.cat.as_ref().unwrap().formula.as_deref(),
            Some("Data!$A$2:$A$11")
        );
        assert_eq!(
            s.val.as_ref().unwrap().formula.as_deref(),
            Some("Data!$B$2:$B$11")
        );
        // Wider than tall: series along the rows.
        let w = Chart::from_range(
            ChartKind::Line,
            "D",
            r(0, 0, 2, 5),
            true,
            true,
            ChartAnchor::cells(0, 0, 1, 1),
        );
        assert_eq!(w.series.len(), 2);
        assert_eq!(
            w.series[1].val.as_ref().unwrap().formula.as_deref(),
            Some("D!$B$3:$F$3")
        );
        assert_eq!(
            w.series[1].cat.as_ref().unwrap().formula.as_deref(),
            Some("D!$B$1:$F$1")
        );
        // No header, no labels: plain value series.
        let p = Chart::from_range(
            ChartKind::Pie,
            "D",
            r(0, 0, 4, 1),
            false,
            false,
            ChartAnchor::cells(0, 0, 1, 1),
        );
        assert_eq!(p.series.len(), 1);
        assert!(p.series[0].name.is_none() && p.series[0].cat.is_none());
        assert!(p.legend);
    }

    #[test]
    fn rows_inserted_above_move_anchor_and_data() {
        let c = sample();
        let m = Shift {
            rows: true,
            at: 0,
            n: 3,
        };
        let ChartMove::Moved(n) = c.moved(true, "data", &m) else {
            panic!()
        };
        assert_eq!(n.anchor.from.row, 5);
        assert_eq!(n.anchor.to.unwrap().row, 15);
        assert_eq!(
            n.series[0].val.as_ref().unwrap().formula.as_deref(),
            Some("Data!$B$5:$B$14")
        );
        // Another sheet edited: nothing moves.
        assert_eq!(c.moved(false, "Other", &m), ChartMove::Same);
        // The chart lives elsewhere: only the data follows.
        let ChartMove::Moved(n) = c.moved(false, "Data", &m) else {
            panic!()
        };
        assert_eq!(n.anchor, c.anchor);
    }

    #[test]
    fn inserts_inside_grow_and_deletes_shrink() {
        let c = sample();
        let ins = Shift {
            rows: true,
            at: 5,
            n: 2,
        };
        let ChartMove::Moved(n) = c.moved(true, "Data", &ins) else {
            panic!()
        };
        assert_eq!(
            n.series[0].val.as_ref().unwrap().formula.as_deref(),
            Some("Data!$B$2:$B$13")
        );
        assert_eq!(
            (n.anchor.from.row, n.anchor.to.unwrap().row),
            (2, 14),
            "the chart grows with rows inserted under it"
        );
        let del = Shift {
            rows: true,
            at: 3,
            n: -4,
        };
        let ChartMove::Moved(n) = c.moved(true, "Data", &del) else {
            panic!()
        };
        assert_eq!(
            n.series[0].val.as_ref().unwrap().formula.as_deref(),
            Some("Data!$B$2:$B$7")
        );
        assert_eq!((n.anchor.from.row, n.anchor.to.unwrap().row), (2, 8));
    }

    #[test]
    fn deleting_everything_under_or_read_by_the_chart() {
        let c = sample();
        let under = Shift {
            rows: false,
            at: 5,
            n: -6,
        };
        assert_eq!(
            c.moved(true, "Data", &under),
            ChartMove::Gone(ChartLoss::Anchor)
        );
        let data = Shift {
            rows: false,
            at: 1,
            n: -1,
        };
        assert_eq!(
            c.moved(false, "Data", &data),
            ChartMove::Gone(ChartLoss::Data)
        );
        // A formula that is not a plain range cannot follow an edit of the sheet it names.
        let mut opaque = sample();
        opaque.series[0].val = Some(ChartSource {
            formula: Some("Data!MyRange".into()),
            range: None,
            cache: Arc::from(vec![]),
            edited: false,
        });
        assert_eq!(
            opaque.moved(false, "Data", &data),
            ChartMove::Gone(ChartLoss::Formula)
        );
        assert_eq!(opaque.moved(false, "Else", &data), ChartMove::Same);
    }

    #[test]
    fn anchor_modes() {
        let mut c = sample();
        c.anchor.from.row_off = 1000;
        c.anchor.to = Some(AnchorPoint {
            row: 12,
            col: 11,
            row_off: 500,
            col_off: 0,
        });
        let del = Shift {
            rows: true,
            at: 2,
            n: -1,
        };
        let ChartMove::Moved(n) = c.moved(true, "Data", &del) else {
            panic!()
        };
        // Its top row deleted: it starts at the top of the next one.
        assert_eq!((n.anchor.from.row, n.anchor.from.row_off), (2, 0));
        assert_eq!(n.anchor.to.unwrap().row, 11);
        assert_eq!(n.anchor.to.unwrap().row_off, 500);
        c.anchor.mode = AnchorMode::OneCell;
        let ins = Shift {
            rows: true,
            at: 4,
            n: 5,
        };
        let ChartMove::Moved(n) = c.moved(true, "Data", &ins) else {
            panic!()
        };
        assert_eq!(
            n.anchor.to.unwrap().row,
            12,
            "one-cell anchors keep their size"
        );
        c.anchor.mode = AnchorMode::Absolute;
        let ChartMove::Moved(n) = c.moved(true, "Data", &ins) else {
            panic!()
        };
        assert_eq!(n.anchor, c.anchor);
    }
}
