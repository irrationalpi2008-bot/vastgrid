//! Charts of the document: those of the opened XLSX and those inserted since, in document
//! coordinates.
//!
//! The document owns the chart list ([`ChartSet`]); every change is one undo step. A chart
//! inserted from a selection is a [`Command::Charts`]; row and column edits move the charts
//! with their cells (`crate::structure`, through [`ChartSet::after_edit`]): a chart on the edited
//! sheet moves and resizes with the cells under it, and every chart's references into the
//! edited sheet grow, shrink and move like formula references. A chart whose cells, or whose
//! data, were all deleted is removed; one of the opened file is then listed by
//! `Document::dropped_on_save`, with the reason.
//!
//! Saving as XLSX hands the current list to the writer (`vg_xlsx::SheetChart`): charts of the
//! file keep their parts and are rewritten only where they moved.
//!
//! Values are read live from the sheets by a [`ChartReader`] on a background thread
//! (`vg_grid::chart::load_chart` folds long series).
//!
//! # Sorted and filtered sheets
//!
//! A sort or filter is a view of the sheet; formulas, and charts, go on referring to the same
//! cells. A chart plots them in the order the view shows them and leaves out the rows a filter
//! hides (unless its `plotVisOnly` is 0), which is what Excel shows once it has moved the rows.
//! Every sheet a chart reads counts with its own view.
use crate::calc::Provider;
use crate::overlay::LogicalTable;
use crate::shared::DocShared;
use crate::structure::AxisEdit;
use crate::undo::Command;
use crate::{DocError, Document};
use std::sync::Arc;
use vg_core::{
    Cancel, CellRange, CellRef, Chart, ChartAnchor, ChartKind, ChartLoss, ChartMove, ChartRef,
    ChartValues, Col, CoreError, Raw, RowMap, SheetId, ShownRows, SpanMap, TableSource, Value,
};

/// One chart of the document.
#[derive(Clone, Debug)]
pub struct DocChart {
    /// Names the chart for as long as the document is open: it keeps it when charts before it
    /// are deleted, and gets it back when its deletion is undone.
    pub id: usize,
    pub sheet: SheetId,
    /// Where it is now and what it reads (document coordinates).
    pub chart: Chart,
    /// The chart's parts in the opened file, carried over on save.
    pub(crate) file: Option<Arc<vg_xlsx::FileChart>>,
}

impl DocChart {
    /// Whether it came from the opened file (rather than being inserted).
    pub fn from_file(&self) -> bool {
        self.file.is_some()
    }
}

impl PartialEq for DocChart {
    fn eq(&self, o: &Self) -> bool {
        self.id == o.id
            && self.sheet == o.sheet
            && self.chart == o.chart
            && match (&self.file, &o.file) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

/// The document's charts, and the charts of the opened file that edits removed.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ChartSet {
    pub list: Vec<DocChart>,
    /// File charts removed by row or column edits: (sheet, why).
    pub lost: Vec<(SheetId, ChartLoss)>,
}

impl ChartSet {
    /// The charts of the opened workbook.
    pub fn of_book(book: Option<&vg_xlsx::XlsxBook>, sheets: usize) -> ChartSet {
        let mut list = Vec::new();
        if let Some(b) = book {
            for i in 0..sheets {
                for c in b.sheet_charts(i) {
                    list.push(DocChart {
                        id: list.len(),
                        sheet: SheetId(i as u32),
                        chart: c.model,
                        file: c.file,
                    });
                }
            }
        }
        ChartSet {
            list,
            lost: Vec::new(),
        }
    }

    /// The set after `ax` on sheet `sheet` (named `name`); `None` when no chart changed.
    pub fn after_edit(&self, sheet: SheetId, name: &str, ax: AxisEdit) -> Option<ChartSet> {
        let m = EditSpans(ax);
        let mut out = self.clone();
        let mut changed = false;
        out.list.clear();
        for c in &self.list {
            match c.chart.moved(c.sheet == sheet, name, &m) {
                ChartMove::Same => out.list.push(c.clone()),
                ChartMove::Moved(chart) => {
                    changed = true;
                    out.list.push(DocChart {
                        chart: *chart,
                        ..c.clone()
                    });
                }
                ChartMove::Gone(why) => {
                    changed = true;
                    if c.file.is_some() {
                        out.lost.push((c.sheet, why));
                    }
                }
            }
        }
        changed.then_some(out)
    }

    /// What the writer gets for sheet `i`.
    pub fn sheet_charts(&self, i: usize) -> Vec<vg_xlsx::SheetChart> {
        self.list
            .iter()
            .filter(|c| c.sheet.0 as usize == i)
            .map(|c| vg_xlsx::SheetChart {
                model: c.chart.clone(),
                file: c.file.clone(),
            })
            .collect()
    }
}

/// Where rows and columns went after an insert or delete (open-ended: every index exists).
pub(crate) struct EditSpans(pub AxisEdit);

impl EditSpans {
    fn span(&self, lo: u64, hi: u64) -> Option<(u64, u64)> {
        let AxisEdit { at, n, insert, .. } = self.0;
        if insert {
            let f = |x: u64| if x >= at { x.saturating_add(n) } else { x };
            return Some((f(lo), f(hi)));
        }
        let end = at.saturating_add(n);
        let f = |x: u64| if x >= end { x - n } else { x };
        let lo = if (at..end).contains(&lo) { end } else { lo };
        let hi = if (at..end).contains(&hi) {
            at.checked_sub(1)?
        } else {
            hi
        };
        (lo <= hi).then(|| (f(lo), f(hi)))
    }
}

impl SpanMap for EditSpans {
    fn rows(&self, lo: u64, hi: u64) -> Option<(u64, u64)> {
        if self.0.rows {
            self.span(lo, hi)
        } else {
            Some((lo, hi))
        }
    }

    fn cols(&self, lo: Col, hi: Col) -> Option<(Col, Col)> {
        if self.0.rows {
            return Some((lo, hi));
        }
        let (a, b) = self.span(u64::from(lo), u64::from(hi))?;
        Some((Col::try_from(a).ok()?, Col::try_from(b).unwrap_or(Col::MAX)))
    }
}

/// Rows a range reads at most when a sheet's values are fetched in one go.
const CHUNK: u64 = 65_536;

/// One sheet of a [`ChartReader`]: lower-case name, data, formula blocks.
pub(crate) type ReaderSheet = (String, Arc<LogicalTable>, Vec<crate::shared::Block>);

/// The sort and filter of one sheet of a [`ChartReader`].
struct ReaderView {
    /// The rows in the order shown; `None` when they are not sorted.
    sorted: Option<RowMap>,
    shown: ShownRows,
}

/// Rows read in one pass over a sorted or filtered sheet.
const VIEW_ROWS: usize = 1 << 21;
/// Rows not asked for that are read through rather than starting another read.
const GAP: u64 = 64;

/// Reads chart values from a snapshot of the document's sheets (see [`ChartValues`]).
pub struct ChartReader {
    shared: Arc<DocShared>,
    /// Per sheet: lower-case name, data, formula blocks (virtual calculated cells).
    sheets: Vec<ReaderSheet>,
    /// Per sheet, its sort or filter when it has one.
    views: Vec<Option<ReaderView>>,
    provider: Option<Provider>,
    /// The sheets are a CSV's: their text cells that read as numbers are numbers to charts and
    /// pivots (see `crate::numbers`).
    pub(crate) coerce_text: bool,
}

impl ChartReader {
    /// The value of a calculated (formula block) cell.
    pub(crate) fn calculated(&self, id: SheetId, at: CellRef) -> Value {
        match &self.provider {
            Some(p) => self
                .shared
                .calc
                .lock()
                .map(|mut c| c.f.ensure(p, id, at))
                .unwrap_or(Value::Empty),
            None => Value::Empty,
        }
    }

    pub(crate) fn sheet(&self, name: &str) -> Option<(SheetId, &ReaderSheet)> {
        let low = name.to_lowercase();
        self.sheets
            .iter()
            .enumerate()
            .find(|(_, s)| s.0 == low)
            .map(|(i, s)| (SheetId(i as u32), s))
    }

    /// The part of `r` within its sheet's data (rows and columns past it are blank).
    fn clip(&self, r: &ChartRef) -> Option<(SheetId, CellRange)> {
        let (id, (_, data, blocks)) = self.sheet(&r.sheet)?;
        let rows = blocks
            .iter()
            .map(|b| b.range.r1 + 1)
            .fold(data.rows(), u64::max);
        let cols = blocks
            .iter()
            .map(|b| b.range.c1 + 1)
            .fold(data.cols(), Col::max);
        if rows == 0 || cols == 0 || r.range.r0 >= rows || r.range.c0 >= cols {
            return Some((
                id,
                CellRange {
                    r0: 1,
                    c0: 1,
                    r1: 0,
                    c1: 0,
                },
            ));
        }
        Some((
            id,
            CellRange {
                r0: r.range.r0,
                c0: r.range.c0,
                r1: r.range.r1.min(rows - 1),
                c1: r.range.c1.min(cols - 1),
            },
        ))
    }

    /// Visits the cells of `rows` (each with its place among the plotted rows, sorted by row)
    /// and columns `g.c0..=g.c1`.
    fn read_rows(
        &self,
        id: SheetId,
        g: &CellRange,
        rows: &[(u64, u64)],
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &Raw<'_>),
    ) -> vg_core::Result<()> {
        let (name, _, _) = &self.sheets[id.0 as usize];
        let width = u64::from(g.cols());
        let mut i = 0;
        while i < rows.len() {
            let mut j = i + 1;
            while j < rows.len()
                && rows[j].0 - rows[j - 1].0 <= GAP
                && rows[j].0 - rows[i].0 < CHUNK
            {
                j += 1;
            }
            let run = &rows[i..j];
            let from = run[0].0;
            let r = ChartRef {
                sheet: name.clone(),
                range: CellRange {
                    r0: from,
                    r1: run[run.len() - 1].0,
                    ..*g
                },
            };
            let mut at = 0;
            self.read(&r, cancel, &mut |k, v| {
                let row = from + k / width;
                while run.get(at).is_some_and(|x| x.0 < row) {
                    at += 1;
                }
                if let Some(x) = run.get(at).filter(|x| x.0 == row) {
                    f(x.1 * width + k % width, v);
                }
            })?;
            i = j;
        }
        Ok(())
    }
}

impl ChartValues for ChartReader {
    fn len(&self, r: &ChartRef) -> Option<u64> {
        let (_, g) = self.clip(r)?;
        if g.r1 < g.r0 || g.c1 < g.c0 {
            return Some(0);
        }
        Some(g.rows() * u64::from(g.cols()))
    }

    fn read(
        &self,
        r: &ChartRef,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &Raw<'_>),
    ) -> vg_core::Result<()> {
        let Some((id, g)) = self.clip(r) else {
            return Ok(());
        };
        if g.r1 < g.r0 || g.c1 < g.c0 {
            return Ok(());
        }
        let (_, data, blocks) = &self.sheets[id.0 as usize];
        let one_row = g.rows() == 1;
        let width = u64::from(g.cols());
        let index = |row: u64, col: Col| -> u64 {
            if one_row {
                u64::from(col - g.c0)
            } else {
                (row - g.r0) * width + u64::from(col - g.c0)
            }
        };
        let mut start = g.r0;
        while start <= g.r1 {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let end = (start + CHUNK - 1).min(g.r1);
            data.read(start..end + 1, g.c0..g.c1 + 1, &mut |row, cells| {
                for (k, raw) in cells.iter().enumerate() {
                    let col = g.c0 + k as Col;
                    let at = CellRef { row, col };
                    let block = (!blocks.is_empty() && data.edit(row, col).is_none())
                        .then(|| blocks.iter().rev().find(|b| b.range.contains(at)))
                        .flatten();
                    match (block, &self.provider) {
                        (Some(_), Some(p)) => {
                            let v = self
                                .shared
                                .calc
                                .lock()
                                .map(|mut c| c.f.ensure(p, id, at))
                                .unwrap_or(Value::Empty);
                            f(index(row, col), &Raw::from(&v));
                        }
                        _ => {
                            // As in the XLSX the CSV is saved as.
                            let number = match raw {
                                Raw::Text(t) if self.coerce_text => {
                                    crate::numbers::cell_number(data, row, col, t)
                                }
                                _ => None,
                            };
                            match number {
                                Some((n, _)) => f(index(row, col), &Raw::Number(n)),
                                None => f(index(row, col), raw),
                            }
                        }
                    }
                }
            })?;
            // Rows the source does not have (blank) are simply not visited.
            start = end + 1;
        }
        Ok(())
    }

    fn plotted_len(&self, r: &ChartRef, hidden: bool) -> Option<u64> {
        let (id, g) = self.clip(r)?;
        match &self.views[id.0 as usize] {
            Some(v) if !hidden && g.r0 <= g.r1 && g.c0 <= g.c1 => {
                let rows = v.shown.above(g.r1 + 1) - v.shown.above(g.r0);
                Some(rows * u64::from(g.cols()))
            }
            _ => self.len(r),
        }
    }

    fn read_plotted(
        &self,
        r: &ChartRef,
        hidden: bool,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &Raw<'_>),
    ) -> vg_core::Result<()> {
        let Some((id, g)) = self.clip(r) else {
            return Ok(());
        };
        let v = match &self.views[id.0 as usize] {
            Some(v) if g.r0 <= g.r1 && g.c0 <= g.c1 => v,
            _ => return self.read(r, cancel, f),
        };
        if v.sorted.is_none() && (hidden || v.shown.all()) {
            return self.read(r, cancel, f);
        }
        let (k0, k1) = (v.shown.above(g.r0), v.shown.above(g.r1 + 1));
        let mut rows: Vec<(u64, u64)> = Vec::new();
        let mut flush = |rows: &mut Vec<(u64, u64)>| {
            rows.sort_unstable();
            let done = self.read_rows(id, &g, rows, cancel, f);
            rows.clear();
            done
        };
        // The place of the `n`th row shown: among all rows when the hidden ones are plotted
        // too (they stay where they are while the sort moves the others), else its number.
        let place = |n: u64| {
            if hidden {
                v.shown.nth(k0 + n) - g.r0
            } else {
                n
            }
        };
        let stop = |i: u64| i % (1 << 16) == 0 && cancel.is_cancelled();
        let mut n = 0;
        match &v.sorted {
            None => {
                for k in k0..k1 {
                    if stop(k) {
                        return Err(CoreError::Cancelled);
                    }
                    rows.push((v.shown.nth(k), place(n)));
                    n += 1;
                    if rows.len() == VIEW_ROWS {
                        flush(&mut rows)?;
                    }
                }
            }
            Some(m) => {
                for k in 0..m.len() {
                    if stop(k) {
                        return Err(CoreError::Cancelled);
                    }
                    let row = m.get(k);
                    if (g.r0..=g.r1).contains(&row) {
                        rows.push((row, place(n)));
                        n += 1;
                        if rows.len() == VIEW_ROWS {
                            flush(&mut rows)?;
                        }
                    }
                }
                // Rows below the ones sorted.
                while n < k1 - k0 {
                    let row = v.shown.nth(k0 + n);
                    rows.push((row, place(n)));
                    n += 1;
                    if rows.len() == VIEW_ROWS {
                        flush(&mut rows)?;
                    }
                }
            }
        }
        if hidden {
            for row in (g.r0..=g.r1).filter(|r| !v.shown.is_shown(*r)) {
                rows.push((row, row - g.r0));
                if rows.len() == VIEW_ROWS {
                    flush(&mut rows)?;
                }
            }
        }
        flush(&mut rows)
    }
}

fn is_number(v: &Raw<'_>) -> bool {
    matches!(v, Raw::Number(_))
}

fn is_text(v: &Raw<'_>) -> bool {
    matches!(v, Raw::Text(t) if !t.trim().is_empty())
}

impl Document {
    /// The document's charts, in drawing order (per sheet), in document coordinates.
    pub fn charts(&self) -> &[DocChart] {
        &self.charts.list
    }

    /// Position in [`Self::charts`] of the chart with this [`DocChart::id`].
    pub fn chart_index(&self, id: usize) -> Option<usize> {
        self.charts.list.iter().position(|c| c.id == id)
    }

    /// The charts of the file as it was just saved, under the ids they had: a save writes the
    /// charts of a sheet in order.
    pub(crate) fn rebase_charts(&mut self, mut set: ChartSet) {
        for i in 0..self.meta.len() {
            let sheet = SheetId(i as u32);
            let on = |l: &[DocChart]| l.iter().filter(|c| c.sheet == sheet).count();
            let same = on(&self.charts.list) == on(&set.list);
            let mut old = self.charts.list.iter().filter(|c| c.sheet == sheet);
            for c in set.list.iter_mut().filter(|c| c.sheet == sheet) {
                match old.next().filter(|_| same) {
                    Some(o) => c.id = o.id,
                    None => {
                        c.id = self.next_chart_id;
                        self.next_chart_id += 1;
                    }
                }
            }
        }
        self.charts = set;
        self.charts_gen += 1;
    }

    /// Changes whenever the chart list changes (insert, delete, a row or column edit that
    /// moved charts, undo, redo, a reopen).
    pub fn charts_generation(&self) -> u64 {
        self.charts_gen
    }

    /// Changes with every edit, undo and redo (with [`Self::recalc_generation`], tells when the
    /// values charts show may have changed).
    pub fn edit_generation(&self) -> u64 {
        self.edit_gen
    }

    /// Like [`Self::edit_generation`], but not changed by moving or editing charts: what
    /// charts plot is still the same.
    pub fn values_generation(&self) -> u64 {
        self.edit_gen.wrapping_sub(self.chart_edits)
    }

    /// A reader of the sheets' current values for loading chart data on a background thread
    /// (a snapshot: take a new one after edits or a recalculation).
    pub fn chart_reader(&self) -> ChartReader {
        let sheets: Vec<_> = self
            .shared
            .sheet_list()
            .iter()
            .zip(&self.meta)
            .map(|(s, m)| {
                let st = s.state.read().unwrap_or_else(|e| e.into_inner());
                (m.name.to_lowercase(), st.data.clone(), st.blocks.clone())
            })
            .collect();
        let views = self
            .shared
            .sheet_list()
            .iter()
            .zip(&self.views)
            .map(|(s, spec)| {
                let st = s.state.read().unwrap_or_else(|e| e.into_inner());
                let view = st.view.clone()?;
                Some(ReaderView {
                    sorted: (!spec.sort.is_empty()).then_some(view),
                    shown: st.shown_rows(),
                })
            })
            .collect();
        let any_blocks = sheets.iter().any(|s| !s.2.is_empty());
        ChartReader {
            shared: self.shared.clone(),
            provider: any_blocks.then(|| self.shared.provider()),
            coerce_text: matches!(self.kind, crate::SourceKind::Csv { .. }),
            sheets,
            views,
        }
    }

    /// Changes whenever a sort or filter of any sheet takes effect or is cleared: charts plot
    /// other rows then, and those on the sheet are drawn elsewhere.
    pub fn views_generation(&self) -> u64 {
        self.views_gen.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The rows of `sheet` its filter leaves on screen.
    pub fn shown_rows(&self, sheet: SheetId) -> ShownRows {
        match self.shared.sheet(sheet) {
            Some(s) => {
                let st = s.state.read().unwrap_or_else(|e| e.into_inner());
                st.shown_rows()
            }
            None => ShownRows::new(None, 0),
        }
    }

    /// The cells of `sheet` under the view range `range`, for a chart: those between its first
    /// and last row (with the hidden ones among them). `None` while the sheet is sorted, when
    /// cells next to each other on screen are not in the sheet.
    pub fn charted_range(&self, sheet: SheetId, range: CellRange) -> Option<CellRange> {
        let sorted = self
            .views
            .get(sheet.0 as usize)
            .is_some_and(|v| !v.sort.is_empty());
        let shown = self.shown_rows(sheet);
        (!sorted).then(|| CellRange {
            r0: shown.nth(range.r0),
            r1: shown.nth(range.r1),
            ..range
        })
    }

    /// Inserts a chart of `kind` over the cells `range` of `sheet`, laid out as Excel lays out
    /// a selection (see [`Chart::from_range`]): the first row holds series names when its
    /// cells are text and the row below has a number, the first column holds the categories
    /// when its cells are text (a scatter chart takes its X values from the first column).
    /// The chart is placed to the right of the range. One undo step; returns its index in
    /// [`Self::charts`].
    pub fn insert_chart(
        &mut self,
        sheet: SheetId,
        kind: ChartKind,
        range: CellRange,
    ) -> Result<usize, DocError> {
        if kind == ChartKind::Other {
            return Err(DocError::Unsupported("not a chart type".into()));
        }
        let name = self
            .meta
            .get(sheet.0 as usize)
            .map(|m| m.name.clone())
            .ok_or_else(|| DocError::Unsupported(format!("no sheet {}", sheet.0)))?;
        if range.c1 >= vg_core::MAX_COLS_XLSX {
            return Err(DocError::Unsupported(
                "a chart can only plot the first 16,384 columns".into(),
            ));
        }
        let data = self.sheet(sheet)?.data();
        // The first two rows and the first column (bounded) decide the layout.
        let probe_cols = range.c0..range.c1.min(range.c0 + 63) + 1;
        let mut first_row: Vec<Value> = Vec::new();
        let mut second_row: Vec<Value> = Vec::new();
        data.read(
            range.r0..(range.r0 + 2).min(range.r1 + 1),
            probe_cols.clone(),
            &mut |r, cells| {
                let v: Vec<Value> = cells.iter().map(Raw::to_value).collect();
                if r == range.r0 {
                    first_row = v;
                } else {
                    second_row = v;
                }
            },
        )
        .map_err(DocError::Core)?;
        let mut first_col: Vec<Value> = Vec::new();
        data.read(
            range.r0..range.r1.min(range.r0 + 63) + 1,
            range.c0..range.c0 + 1,
            &mut |_, cells| first_col.push(cells[0].to_value()),
        )
        .map_err(DocError::Core)?;
        let csv = matches!(self.kind, crate::SourceKind::Csv { .. });
        let raw = |v: &Value| -> Raw<'static> {
            match v {
                Value::Text(t) if csv && crate::numbers::number(t).is_some() => Raw::Number(0.0),
                Value::Number(x) => Raw::Number(*x),
                Value::Text(t) => Raw::Text(t.to_string().into()),
                _ => Raw::Empty,
            }
        };
        let corner_empty = first_row.first().is_none_or(|v| matches!(v, Value::Empty));
        let by_cols = range.rows() >= u64::from(range.cols());
        // Series names along the first row (columns as series) or down the first column.
        let (names, below) = if by_cols {
            (&first_row[..], &second_row[..])
        } else {
            (&first_col[..], &[][..])
        };
        let skip = usize::from(range.cols() > 1 && by_cols || range.rows() > 1 && !by_cols);
        let names_are_text = names.iter().skip(skip).any(|v| is_text(&raw(v)))
            && names.iter().skip(skip).all(|v| !is_number(&raw(v)));
        let header = if by_cols {
            range.rows() > 1
                && names_are_text
                && (below.iter().any(|v| is_number(&raw(v))) || corner_empty)
        } else {
            range.cols() > 1 && names_are_text
        };
        let cats = if by_cols {
            &first_col[..]
        } else {
            &first_row[..]
        };
        let cat_skip = usize::from(header);
        let labels = if kind == ChartKind::Scatter {
            if by_cols {
                range.cols() > 1
            } else {
                range.rows() > 1
            }
        } else {
            (corner_empty && header)
                || (cats.iter().skip(cat_skip).any(|v| is_text(&raw(v)))
                    && cats.iter().skip(cat_skip).all(|v| !is_number(&raw(v)))
                    && if by_cols {
                        range.cols() > 1
                    } else {
                        range.rows() > 1
                    })
        };
        let row = u32::try_from(range.r0).unwrap_or(0);
        let col = range.c1.saturating_add(2).min(vg_core::MAX_COLS_XLSX - 9);
        let chart = Chart::from_range(
            kind,
            &name,
            range,
            header,
            labels,
            ChartAnchor::cells(row.min(vg_core::MAX_ROWS_XLSX as u32 - 16), col, 15, 8),
        );
        let before = self.charts.clone();
        let mut after = before.clone();
        after.list.push(DocChart {
            id: self.next_chart_id,
            sheet,
            chart,
            file: None,
        });
        self.next_chart_id += 1;
        let idx = after.list.len() - 1;
        self.change_charts(before, after);
        Ok(idx)
    }

    /// Moves (and resizes) chart `index` of [`Self::charts`] to `anchor`. One undo step.
    pub fn set_chart_anchor(&mut self, index: usize, anchor: ChartAnchor) -> Result<(), DocError> {
        let Some(c) = self.charts.list.get(index) else {
            return Err(DocError::Unsupported(format!("no chart {index}")));
        };
        if c.chart.anchor == anchor {
            return Ok(());
        }
        let before = self.charts.clone();
        let mut after = before.clone();
        after.list[index].chart.anchor = anchor;
        self.change_charts(before, after);
        Ok(())
    }

    /// Replaces chart `index` of [`Self::charts`] with an edited copy of it: its type, series,
    /// titles or legend. One undo step (none when nothing changed). Refused when a range that
    /// changed names a sheet the workbook does not have, or when no series is left.
    ///
    /// Series of a chart from the file keep their [`vg_core::ChartSeries::file_id`] and their
    /// order: a save finds the parts of the file to rewrite by them.
    pub fn set_chart(&mut self, index: usize, mut chart: Chart) -> Result<(), DocError> {
        let refuse = |why: &str| Err(DocError::Unsupported(why.into()));
        let Some(c) = self.charts.list.get(index) else {
            return refuse(&format!("no chart {index}"));
        };
        let old = &c.chart;
        if *old == chart {
            return Ok(());
        }
        if chart.series.is_empty() {
            return refuse("a chart needs at least one series");
        }
        if chart.series.iter().any(|s| {
            s.val.is_none()
                && !old
                    .series
                    .iter()
                    .any(|o| o.file_id == s.file_id && o.val.is_none())
        }) {
            return refuse("every series needs a range of values");
        }
        if chart.kind == ChartKind::Other && *old != chart {
            let added = chart.series.iter().any(|s| s.file_id.is_none());
            if added || old.kind != ChartKind::Other {
                return refuse("this chart type cannot be edited that way");
            }
        }
        if chart.sources().any(|s| {
            s.range.as_ref().is_some_and(|r| {
                !self.meta.iter().any(|m| r.is_on(&m.name))
                    && !old.sources().any(|o| o.range.as_ref() == Some(r))
            })
        }) {
            return refuse("a range is on a sheet this workbook does not have");
        }
        let known = |c: &Chart| -> Vec<u32> { c.series.iter().filter_map(|s| s.file_id).collect() };
        let (was, now) = (known(old), known(&chart));
        if !now.windows(2).all(|w| w[0] < w[1]) || now.iter().any(|i| !was.contains(i)) {
            return refuse("the series of a file's chart cannot be reordered");
        }
        // Titles and names given as cells carry the text they have now into the file.
        let mut reader = None;
        for s in chart.texts_mut().filter(|s| s.cache.is_empty()) {
            let Some(r) = &s.range else { continue };
            let first = ChartRef {
                sheet: r.sheet.clone(),
                range: CellRange {
                    r1: r.range.r0,
                    c1: r.range.c0,
                    ..r.range
                },
            };
            let mut v = Value::Empty;
            let reader = reader.get_or_insert_with(|| self.chart_reader());
            reader
                .read(&first, &Cancel::new(), &mut |_, x| v = x.to_value())
                .map_err(DocError::Core)?;
            if matches!(v, Value::Text(_) | Value::Number(_)) {
                s.cache = Arc::from(vec![v]);
            }
        }
        let before = self.charts.clone();
        let mut after = before.clone();
        after.list[index].chart = chart;
        self.change_charts(before, after);
        Ok(())
    }

    /// Removes chart `index` of [`Self::charts`]. One undo step.
    pub fn delete_chart(&mut self, index: usize) -> Result<(), DocError> {
        if index >= self.charts.list.len() {
            return Err(DocError::Unsupported(format!("no chart {index}")));
        }
        let before = self.charts.clone();
        let mut after = before.clone();
        after.list.remove(index);
        self.change_charts(before, after);
        Ok(())
    }

    fn change_charts(&mut self, before: ChartSet, after: ChartSet) {
        let cmd = Command::Charts(Arc::new((before, after)));
        self.after_apply(&cmd, true);
        self.record(cmd);
    }

    /// Sets the chart list (an undo step was applied); bumps the generation when it changed.
    pub(crate) fn set_charts(&mut self, set: &ChartSet) {
        if *set != self.charts {
            self.charts = set.clone();
            self.charts_gen += 1;
        }
    }

    /// `dropped_on_save` lines for the file charts that edits removed.
    pub(crate) fn lost_charts(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen: Vec<(SheetId, ChartLoss, usize)> = Vec::new();
        for (s, why) in &self.charts.lost {
            match seen.iter_mut().find(|x| x.0 == *s && x.1 == *why) {
                Some(x) => x.2 += 1,
                None => seen.push((*s, *why, 1)),
            }
        }
        for (s, why, n) in seen {
            let name = self.meta.get(s.0 as usize).map_or("", |m| m.name.as_str());
            let what = if n == 1 {
                "1 chart".to_string()
            } else {
                format!("{n} charts")
            };
            let reason = match why {
                ChartLoss::Anchor => "the cells under it were deleted",
                ChartLoss::Data => "the cells it plots were deleted",
                ChartLoss::Formula => {
                    "it reads cells through a formula that cannot follow inserted or deleted \
                     rows or columns"
                }
            };
            out.push(format!("{what} on {name} ({reason})"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ax(rows: bool, insert: bool, at: u64, n: u64) -> EditSpans {
        EditSpans(AxisEdit {
            rows,
            insert,
            at,
            n,
        })
    }

    #[test]
    fn spans_follow_inserts_and_deletes() {
        let m = ax(true, true, 5, 2);
        assert_eq!(m.rows(0, 4), Some((0, 4)));
        assert_eq!(m.rows(3, 6), Some((3, 8)));
        assert_eq!(m.cols(3, 6), Some((3, 6)));
        let d = ax(true, false, 5, 2);
        assert_eq!(d.rows(5, 6), None);
        assert_eq!(d.rows(4, 9), Some((4, 7)));
        assert_eq!(d.rows(6, 9), Some((5, 7)));
        assert_eq!(d.rows(0, 5), Some((0, 4)));
        let d0 = ax(false, false, 0, 1);
        assert_eq!(d0.cols(0, 0), None);
        assert_eq!(d0.cols(0, 3), Some((0, 2)));
    }
}
