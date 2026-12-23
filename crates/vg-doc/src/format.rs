//! Cell formatting: fonts, colours, borders, alignment and merged cells.
//!
//! Formats live in the overlay's [`StyleLayer`] (see `crate::overlay`): per-cell entries for
//! ranges, one entry per column or row for whole-column and whole-row operations (so
//! formatting a column of a million-row sheet is one entry, not a million), and the list of
//! merged ranges. Every operation is ONE undo step ([`Command::Style`], grouped with the cell
//! clears a merge needs). Formats are style ids of the document's shared style sheet, so the
//! grid and the XLSX writer read them like source formats.
//!
//! Number formats are separate (`Document::set_numfmt`, `Overlay::fmt`).
use crate::overlay::{Key, LogicalTable, StyleLayer};
use crate::undo::{Change, Command};
use crate::{poisoned, DocError, Document, MAX_CELL_OP};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::{
    Border, BorderStyle, CellRange, CellXf, Col, HAlign, Row, SheetId, StyleId, Underline, VAlign,
};

/// Most cells a range format touches one by one (whole columns and rows never do).
pub const MAX_STYLE_CELLS: u64 = 1_000_000;
/// A whole-column or whole-row format also formats the existing cells of a sheet this small,
/// cell by cell (so cells with a format of their own change with it, as in Excel).
const SMALL_SHEET_CELLS: u64 = 100_000;

/// A partial format: the attributes to change, `None` = leave as it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StylePatch {
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<Underline>,
    pub strike: Option<bool>,
    /// Half-points (22 = 11 pt); 0 = the default size.
    pub font_size: Option<u16>,
    /// `Some(None)` = back to the default font.
    pub font_name: Option<Option<Arc<str>>>,
    /// `Some(None)` = automatic colour.
    pub font_color: Option<Option<[u8; 3]>>,
    /// `Some(None)` = no fill.
    pub fill: Option<Option<[u8; 3]>>,
    pub halign: Option<HAlign>,
    pub valign: Option<VAlign>,
    pub wrap: Option<bool>,
    pub indent: Option<u8>,
    pub left: Option<Border>,
    pub right: Option<Border>,
    pub top: Option<Border>,
    pub bottom: Option<Border>,
}

impl StylePatch {
    /// `xf` with this patch applied.
    pub fn apply(&self, xf: &CellXf) -> CellXf {
        let mut o = xf.clone();
        if let Some(v) = self.bold {
            o.bold = v;
        }
        if let Some(v) = self.italic {
            o.italic = v;
        }
        if let Some(v) = self.underline {
            o.underline = v;
        }
        if let Some(v) = self.strike {
            o.strike = v;
        }
        if let Some(v) = self.font_size {
            o.font_size = v;
        }
        if let Some(v) = &self.font_name {
            o.font_name = v.clone();
        }
        if let Some(v) = self.font_color {
            o.font_color = v;
        }
        if let Some(v) = self.fill {
            o.fill = v;
        }
        if let Some(v) = self.halign {
            o.halign = v;
        }
        if let Some(v) = self.valign {
            o.valign = v;
        }
        if let Some(v) = self.wrap {
            o.wrap = v;
        }
        if let Some(v) = self.indent {
            o.indent = v;
        }
        if let Some(v) = self.left {
            o.borders.left = v;
        }
        if let Some(v) = self.right {
            o.borders.right = v;
        }
        if let Some(v) = self.top {
            o.borders.top = v;
        }
        if let Some(v) = self.bottom {
            o.borders.bottom = v;
        }
        o
    }

    /// The patch changes nothing.
    pub fn is_empty(&self) -> bool {
        *self == StylePatch::default()
    }
}

/// Which edges a border command draws.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BorderOp {
    /// Remove every border of the range's cells.
    None,
    /// The four sides of the range as a whole.
    Outline,
    /// Every edge of every cell (outline and inner lines).
    All,
    /// The lines between the range's cells only.
    Inner,
    Left,
    Right,
    Top,
    Bottom,
}

/// How [`Document::merge`] merges.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MergeKind {
    /// One merged cell over the whole range.
    Merge,
    /// One merged cell per row of the range.
    Across,
    /// Like `Merge`, with the text centred.
    MergeCenter,
}

type StyleEntry = (StyleId, u64);
type CellStyleChange = (Key, Option<StyleId>, Option<StyleId>);
type LineStyleChange<K> = (K, Option<StyleEntry>, Option<StyleEntry>);
type MergeChange = (Option<Arc<Vec<CellRange>>>, Option<Arc<Vec<CellRange>>>);

/// One undoable change of the style layer: what each entry held before and after.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyleChange {
    pub cells: Vec<CellStyleChange>,
    pub cols: Vec<LineStyleChange<Col>>,
    pub rows: Vec<LineStyleChange<Row>>,
    pub merges: Option<MergeChange>,
}

impl StyleChange {
    fn is_empty(&self) -> bool {
        self.cells.is_empty()
            && self.cols.is_empty()
            && self.rows.is_empty()
            && self.merges.is_none()
    }
}

/// Applies (or reverts) a style change to a layer.
pub fn apply_style_change(l: &mut StyleLayer, ch: &StyleChange, forward: bool) {
    let pick = |a: &Option<StyleId>, b: &Option<StyleId>| if forward { *b } else { *a };
    for (k, old, new) in &ch.cells {
        match pick(old, new) {
            Some(s) => l.cells.insert(*k, s),
            None => l.cells.remove(k),
        };
    }
    let pick_e = |a: &Option<StyleEntry>, b: &Option<StyleEntry>| if forward { *b } else { *a };
    for (c, old, new) in &ch.cols {
        match pick_e(old, new) {
            Some(e) => {
                l.seq = l.seq.max(e.1);
                l.cols.insert(*c, e)
            }
            None => l.cols.remove(c),
        };
    }
    for (r, old, new) in &ch.rows {
        match pick_e(old, new) {
            Some(e) => {
                l.seq = l.seq.max(e.1);
                l.rows.insert(*r, e)
            }
            None => l.rows.remove(r),
        };
    }
    if let Some((old, new)) = &ch.merges {
        l.merges = if forward { new.clone() } else { old.clone() };
    }
}

/// Whether two ranges share a cell.
fn overlaps(a: CellRange, b: CellRange) -> bool {
    a.r0 <= b.r1 && b.r0 <= a.r1 && a.c0 <= b.c1 && b.c0 <= a.c1
}

fn cells_of(r: CellRange) -> u64 {
    (r.r1 - r.r0 + 1).saturating_mul(r.c1 as u64 - r.c0 as u64 + 1)
}

/// The merged range of `merges` that contains the cell, if any.
pub fn merge_containing(merges: &[CellRange], row: Row, col: Col) -> Option<CellRange> {
    merges
        .iter()
        .find(|m| m.r0 <= row && row <= m.r1 && m.c0 <= col && col <= m.c1)
        .copied()
}

/// How a range maps onto the sheet for a style operation.
enum Target {
    /// Whole columns `c0..=c1` (every row).
    Cols(Col, Col),
    /// Whole rows `r0..=r1` (every column), view-independent (no view active).
    Rows(Row, Row),
    /// Cells, by logical row.
    Cells(Vec<Row>, Col, Col),
}

/// The sheet state a style operation reads.
struct Ctx {
    data: Arc<LogicalTable>,
    /// Number of view rows.
    len: u64,
    /// Columns of the sheet.
    cols: Col,
    has_view: bool,
    src_defaults: crate::overlay::SrcDefaults,
    /// Logical rows of the requested view rows (empty when too many to list).
    rows_of: Vec<Row>,
}

impl Document {
    fn style_ctx(&mut self, sheet: SheetId, range: CellRange) -> Result<Ctx, DocError> {
        let sh = self.sheet(sheet)?;
        let st = sh.state.read().map_err(|_| poisoned())?;
        let n = range.r1.saturating_sub(range.r0).saturating_add(1);
        // Rows past the data continue after the last logical row (`logical_row`).
        let rows_of = if n <= MAX_STYLE_CELLS {
            (range.r0..=range.r1).map(|r| st.logical_row(r)).collect()
        } else {
            Vec::new()
        };
        Ok(Ctx {
            data: st.data.clone(),
            len: st.view_len(),
            cols: st.data.cols(),
            has_view: st.view.is_some(),
            src_defaults: crate::overlay::SrcDefaults::new(&*st.data.src),
            rows_of,
        })
    }

    fn target_of(&self, ctx: &Ctx, range: CellRange) -> Result<Target, DocError> {
        let whole_cols = range.r0 == 0 && range.r1.saturating_add(1) >= ctx.len && !ctx.has_view;
        if whole_cols {
            return Ok(Target::Cols(range.c0, range.c1));
        }
        let whole_rows = range.c0 == 0 && range.c1.saturating_add(1) >= ctx.cols && !ctx.has_view;
        if whole_rows && ctx.cols > 0 {
            return Ok(Target::Rows(range.r0, range.r1));
        }
        if cells_of(range) > MAX_STYLE_CELLS || ctx.rows_of.is_empty() {
            return Err(DocError::Unsupported(format!(
                "formatting more than {MAX_STYLE_CELLS} cells of a partial range (select whole columns instead)"
            )));
        }
        Ok(Target::Cells(ctx.rows_of.clone(), range.c0, range.c1))
    }

    /// The effective format of logical cell (`r`, `c`).
    fn eff_style(ctx: &Ctx, r: Row, c: Col) -> StyleId {
        ctx.data
            .style_with(ctx.data.src_rows(), r, c, Some(&ctx.src_defaults))
    }

    /// Computes the change of applying `f` (format -> format) to `range`, as if the changes
    /// `earlier` (pieces of the same command) had been applied already.
    fn style_change(
        &mut self,
        sheet: SheetId,
        range: CellRange,
        earlier: &[StyleChange],
        f: &dyn Fn(&CellXf) -> CellXf,
    ) -> Result<StyleChange, DocError> {
        let mut ctx = self.style_ctx(sheet, range)?;
        let target = self.target_of(&ctx, range)?;
        if !earlier.is_empty() {
            let mut o = (*ctx.data.overlay).clone();
            let l = Arc::make_mut(&mut o.style);
            for c in earlier {
                apply_style_change(l, c, true);
            }
            ctx.data = Arc::new(LogicalTable::new(
                ctx.data.src.clone(),
                Arc::new(o),
                ctx.data.append_base,
            ));
        }
        let shared = &self.shared;
        let mut memo: FxHashMap<StyleId, StyleId> = FxHashMap::default();
        let mut apply = |base: StyleId| -> StyleId {
            *memo
                .entry(base)
                .or_insert_with(|| shared.intern_xf(f(&shared.xf(base))))
        };
        let layer = ctx.data.overlay.style.clone();
        let mut ch = StyleChange::default();
        let mut seq = layer.seq;
        match target {
            Target::Cells(rows, c0, c1) => {
                for &r in &rows {
                    for c in c0..=c1 {
                        let cur = Self::eff_style(&ctx, r, c);
                        let new = apply(cur);
                        let old = layer.cells.get(&(r, c)).copied();
                        if old.is_some() || new != cur {
                            ch.cells.push(((r, c), old, Some(new)));
                        }
                    }
                }
            }
            Target::Cols(c0, c1) => {
                let small = ctx.len.saturating_mul((c1 - c0) as u64 + 1) <= SMALL_SHEET_CELLS
                    && !ctx.has_view;
                for c in c0..=c1 {
                    seq += 1;
                    let base = layer.cols.get(&c).map_or(0, |e| e.0);
                    let new = apply(base);
                    ch.cols
                        .push((c, layer.cols.get(&c).copied(), Some((new, seq))));
                }
                if small {
                    for r in 0..ctx.len {
                        for c in c0..=c1 {
                            let cur = Self::eff_style(&ctx, r, c);
                            let new = apply(cur);
                            let old = layer.cells.get(&(r, c)).copied();
                            if old.is_some() || new != cur {
                                ch.cells.push(((r, c), old, Some(new)));
                            }
                        }
                    }
                } else {
                    for (&(r, c), &s) in &layer.cells {
                        if (c0..=c1).contains(&c) {
                            ch.cells.push(((r, c), Some(s), Some(apply(s))));
                        }
                    }
                }
            }
            Target::Rows(r0, r1) => {
                let small = (r1 - r0 + 1).saturating_mul(ctx.cols as u64) <= SMALL_SHEET_CELLS;
                for r in r0..=r1 {
                    seq += 1;
                    let base = layer.rows.get(&r).map_or(0, |e| e.0);
                    let new = apply(base);
                    ch.rows
                        .push((r, layer.rows.get(&r).copied(), Some((new, seq))));
                }
                if small {
                    for r in r0..=r1 {
                        for c in 0..ctx.cols {
                            let cur = Self::eff_style(&ctx, r, c);
                            let new = apply(cur);
                            let old = layer.cells.get(&(r, c)).copied();
                            if old.is_some() || new != cur {
                                ch.cells.push(((r, c), old, Some(new)));
                            }
                        }
                    }
                } else {
                    for (&(r, c), &s) in &layer.cells {
                        if (r0..=r1).contains(&r) {
                            ch.cells.push(((r, c), Some(s), Some(apply(s))));
                        }
                    }
                }
            }
        }
        ch.cells.retain(|(_, o, n)| o != n);
        ch.cols.retain(|(_, o, n)| o != n);
        ch.rows.retain(|(_, o, n)| o != n);
        Ok(ch)
    }

    fn commit_style(&mut self, sheet: SheetId, changes: Vec<StyleChange>) {
        let cmds: Vec<Command> = changes
            .into_iter()
            .filter(|c| !c.is_empty())
            .map(|change| Command::Style { sheet, change })
            .collect();
        if cmds.is_empty() {
            return;
        }
        let cmd = if cmds.len() == 1 {
            cmds.into_iter()
                .next()
                .unwrap_or(Command::Group(Vec::new()))
        } else {
            Command::Group(cmds)
        };
        self.apply(&cmd, true);
        self.record(cmd);
    }

    /// Applies `patch` to every cell of `range` (view coordinates). One undo step. A range
    /// covering every row is applied to whole columns; one covering every column, to whole
    /// rows: those cost one entry per column or row however large the sheet is.
    pub fn set_style(
        &mut self,
        sheet: SheetId,
        range: CellRange,
        patch: &StylePatch,
    ) -> Result<(), DocError> {
        self.set_style_ranges(sheet, &[range], patch)
    }

    /// [`Self::set_style`] for several ranges (a multi-range selection): one undo step.
    pub fn set_style_ranges(
        &mut self,
        sheet: SheetId,
        ranges: &[CellRange],
        patch: &StylePatch,
    ) -> Result<(), DocError> {
        let p = patch.clone();
        self.map_ranges(sheet, ranges, &move |xf| p.apply(xf))
    }

    /// Gives every cell of `range` the format `xf` as a whole (format painter, clear formats).
    /// One undo step.
    pub fn set_xf(
        &mut self,
        sheet: SheetId,
        range: CellRange,
        xf: &CellXf,
    ) -> Result<(), DocError> {
        self.set_xf_ranges(sheet, &[range], xf)
    }

    /// [`Self::set_xf`] for several ranges: one undo step.
    pub fn set_xf_ranges(
        &mut self,
        sheet: SheetId,
        ranges: &[CellRange],
        xf: &CellXf,
    ) -> Result<(), DocError> {
        let xf = xf.clone();
        self.map_ranges(sheet, ranges, &move |_| xf.clone())
    }

    fn map_ranges(
        &mut self,
        sheet: SheetId,
        ranges: &[CellRange],
        f: &dyn Fn(&CellXf) -> CellXf,
    ) -> Result<(), DocError> {
        let mut changes: Vec<StyleChange> = Vec::new();
        for &range in ranges {
            let ch = self.style_change(sheet, range, &changes, f)?;
            changes.push(ch);
        }
        self.commit_style(sheet, changes);
        Ok(())
    }

    /// Whether any sheet has formatting a CSV file cannot hold: formats or merges the user
    /// applied, a source that came with formats, column number formats.
    pub fn has_formatting(&self) -> bool {
        let styled = self.shared.style_sheet().xfs.len() > 1;
        styled
            || self.shared.sheet_list().iter().any(|s| {
                s.state.read().is_ok_and(|st| {
                    let o = &st.data.overlay;
                    !o.style.is_empty() || !o.col_fmt.is_empty() || !st.data.src.merges().is_empty()
                })
            })
    }

    /// Whether `code` is a valid number-format code (the Custom box of the format dialog).
    pub fn check_numfmt(&self, code: &str) -> Result<(), String> {
        self.shared.backend.check_format(code)
    }

    /// The number-format code in effect at a view cell (the user's, else the file's), if not
    /// General.
    pub fn cell_numfmt(&self, sheet: SheetId, view_row: u64, col: Col) -> Option<Arc<str>> {
        let sh = self.shared.sheet(sheet)?;
        let st = sh.state.read().ok()?;
        let r = st.logical_row(view_row);
        if let Some(c) = st.data.fmt_override(r, col) {
            return Some(c.clone());
        }
        let d = crate::overlay::SrcDefaults::new(&*st.data.src);
        let id = st.data.style_with(st.data.src_rows(), r, col, Some(&d));
        crate::grid::style_code(&self.shared.style_sheet(), &*self.shared.backend, id)
    }

    /// Draws or removes borders. `border` is the line to draw (ignored by `BorderOp::None`).
    /// One undo step.
    pub fn set_borders(
        &mut self,
        sheet: SheetId,
        range: CellRange,
        op: BorderOp,
        border: Border,
    ) -> Result<(), DocError> {
        let none = Border::default();
        let line = |l, r, t, b| StylePatch {
            left: l,
            right: r,
            top: t,
            bottom: b,
            ..StylePatch::default()
        };
        let (r0, r1, c0, c1) = (range.r0, range.r1, range.c0, range.c1);
        let sub = |a: Row, b: Row, c: Col, d: Col| CellRange {
            r0: a,
            r1: b,
            c0: c,
            c1: d,
        };
        // (sub-range, patch) pieces, applied in order as one step.
        let mut pieces: Vec<(CellRange, StylePatch)> = Vec::new();
        match op {
            BorderOp::None => {
                pieces.push((range, line(Some(none), Some(none), Some(none), Some(none))))
            }
            BorderOp::All => pieces.push((
                range,
                line(Some(border), Some(border), Some(border), Some(border)),
            )),
            BorderOp::Outline | BorderOp::Inner => {
                let outline = op == BorderOp::Outline;
                if outline {
                    pieces.push((sub(r0, r1, c0, c0), line(Some(border), None, None, None)));
                    pieces.push((sub(r0, r1, c1, c1), line(None, Some(border), None, None)));
                    pieces.push((sub(r0, r0, c0, c1), line(None, None, Some(border), None)));
                    pieces.push((sub(r1, r1, c0, c1), line(None, None, None, Some(border))));
                } else {
                    // Lines between cells: the right edge of every column but the last, the
                    // bottom edge of every row but the last.
                    if c1 > c0 {
                        pieces.push((
                            sub(r0, r1, c0, c1 - 1),
                            line(None, Some(border), None, None),
                        ));
                    }
                    if r1 > r0 {
                        pieces.push((
                            sub(r0, r1 - 1, c0, c1),
                            line(None, None, None, Some(border)),
                        ));
                    }
                }
            }
            BorderOp::Left => {
                pieces.push((sub(r0, r1, c0, c1), line(Some(border), None, None, None)))
            }
            BorderOp::Right => {
                pieces.push((sub(r0, r1, c0, c1), line(None, Some(border), None, None)))
            }
            BorderOp::Top => {
                pieces.push((sub(r0, r1, c0, c1), line(None, None, Some(border), None)))
            }
            BorderOp::Bottom => {
                pieces.push((sub(r0, r1, c0, c1), line(None, None, None, Some(border))))
            }
        }
        let mut changes: Vec<StyleChange> = Vec::new();
        for (rg, p) in pieces {
            let ch = self.style_change(sheet, rg, &changes, &move |xf| p.apply(xf))?;
            changes.push(ch);
        }
        self.commit_style(sheet, changes);
        Ok(())
    }

    /// The effective format of a view cell (what the user formatted, else the file's).
    pub fn cell_xf(&self, sheet: SheetId, view_row: u64, col: Col) -> CellXf {
        let Some(sh) = self.shared.sheet(sheet) else {
            return CellXf::default();
        };
        let Ok(st) = sh.state.read() else {
            return CellXf::default();
        };
        let r = st.logical_row(view_row);
        let d = crate::overlay::SrcDefaults::new(&*st.data.src);
        let id = st.data.style_with(st.data.src_rows(), r, col, Some(&d));
        self.shared.xf(id)
    }

    /// The merged ranges of a sheet, in view coordinates; none while a sort or filter is
    /// active (the rows no longer sit where they were merged).
    pub fn merges(&self, sheet: SheetId) -> Vec<CellRange> {
        let Some(sh) = self.shared.sheet(sheet) else {
            return Vec::new();
        };
        let Ok(st) = sh.state.read() else {
            return Vec::new();
        };
        if st.view.is_some() {
            return Vec::new();
        }
        (*st.data.merges()).clone()
    }

    /// Merges the cells of `range` (view coordinates): only the top-left value is kept (the
    /// others are cleared, in the same undo step). Merges the range already touches are
    /// replaced. A single cell or a sorted/filtered view is refused.
    pub fn merge(
        &mut self,
        sheet: SheetId,
        range: CellRange,
        kind: MergeKind,
    ) -> Result<(), DocError> {
        let sh = self.sheet(sheet)?;
        let (data, has_view, len) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            (st.data.clone(), st.view.is_some(), st.view_len())
        };
        if has_view {
            return Err(DocError::Unsupported(
                "merging cells is not available in a sorted or filtered view".into(),
            ));
        }
        let range = CellRange {
            r1: range.r1.min(len.saturating_sub(1).max(range.r0)),
            ..range
        };
        if cells_of(range) < 2 {
            return Err(DocError::Unsupported(
                "select at least two cells to merge".into(),
            ));
        }
        if cells_of(range) > MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "merging more than {MAX_CELL_OP} cells"
            )));
        }
        if data.overlay.style.merges.is_none() && !data.src.info().done {
            return Err(DocError::Unsupported(
                "cells can be merged once the file has finished loading".into(),
            ));
        }
        let pieces: Vec<CellRange> = match kind {
            MergeKind::Merge | MergeKind::MergeCenter => vec![range],
            MergeKind::Across => {
                if range.c0 == range.c1 {
                    return Err(DocError::Unsupported(
                        "select at least two columns to merge across".into(),
                    ));
                }
                (range.r0..=range.r1)
                    .map(|r| CellRange {
                        r0: r,
                        r1: r,
                        ..range
                    })
                    .collect()
            }
        };
        let old = data.merges();
        let mut new: Vec<CellRange> = old
            .iter()
            .filter(|m| !overlaps(**m, range))
            .copied()
            .collect();
        new.extend(pieces.iter().copied());
        new.sort_by_key(|m| (m.r0, m.c0));
        // Clear every cell of a merged range but its top-left one.
        let mut changes = Vec::new();
        for p in &pieces {
            for r in p.r0..=p.r1 {
                for c in p.c0..=p.c1 {
                    if (r, c) == (p.r0, p.c0) {
                        continue;
                    }
                    let src_nonempty =
                        r < data.src_rows() && data.src_value(r, c) != vg_core::Value::Empty;
                    let old_e = data.edit(r, c).cloned();
                    if old_e.is_none() && !src_nonempty {
                        continue;
                    }
                    let new_e = src_nonempty.then(crate::overlay::CellEdit::cleared);
                    if old_e == new_e {
                        continue;
                    }
                    changes.push(Change {
                        key: (r, c),
                        old: old_e,
                        new: new_e,
                        old_fmt: data.overlay.fmt.get(&(r, c)).cloned(),
                        new_fmt: data.overlay.fmt.get(&(r, c)).cloned(),
                    });
                }
            }
        }
        // The merged cell takes the outer borders of the corner cells it covers, and the
        // text alignment of a "merge and center".
        let mut cmds = Vec::new();
        if !changes.is_empty() {
            cmds.push(Command::Cells {
                sheet,
                changes,
                appended: (data.overlay.appended, data.overlay.appended),
            });
        }
        let mut style_ch = Vec::new();
        for p in &pieces {
            let corner = |r: Row, c: Col| {
                self.shared.xf(data.style_with(
                    data.src_rows(),
                    r,
                    c,
                    Some(&crate::overlay::SrcDefaults::new(&*data.src)),
                ))
            };
            let (tr, bl) = (corner(p.r0, p.c1), corner(p.r1, p.c0));
            let br = corner(p.r1, p.c1);
            let patch = StylePatch {
                right: Some(tr.borders.right).filter(|b| !b.is_none()),
                bottom: Some(bl.borders.bottom)
                    .filter(|b| !b.is_none())
                    .or(Some(br.borders.bottom).filter(|b| !b.is_none())),
                halign: (kind == MergeKind::MergeCenter).then_some(HAlign::Center),
                ..StylePatch::default()
            };
            if !patch.is_empty() {
                let one = CellRange {
                    r0: p.r0,
                    r1: p.r0,
                    c0: p.c0,
                    c1: p.c0,
                };
                let ch = self.style_change(sheet, one, &style_ch, &move |xf| patch.apply(xf))?;
                style_ch.push(ch);
            }
        }
        style_ch.push(StyleChange {
            merges: Some((data.overlay.style.merges.clone(), Some(Arc::new(new)))),
            ..StyleChange::default()
        });
        for ch in style_ch {
            cmds.push(Command::Style { sheet, change: ch });
        }
        let cmd = Command::Group(cmds);
        self.apply(&cmd, true);
        self.record(cmd);
        Ok(())
    }

    /// Unmerges every merged range `range` touches. One undo step; nothing happens (and
    /// nothing is recorded) when it touches none.
    pub fn unmerge(&mut self, sheet: SheetId, range: CellRange) -> Result<(), DocError> {
        let sh = self.sheet(sheet)?;
        let (data, has_view) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            (st.data.clone(), st.view.is_some())
        };
        if has_view {
            return Ok(());
        }
        let old = data.merges();
        let new: Vec<CellRange> = old
            .iter()
            .filter(|m| !overlaps(**m, range))
            .copied()
            .collect();
        if new.len() == old.len() {
            return Ok(());
        }
        let cmd = Command::Style {
            sheet,
            change: StyleChange {
                merges: Some((data.overlay.style.merges.clone(), Some(Arc::new(new)))),
                ..StyleChange::default()
            },
        };
        self.apply(&cmd, true);
        self.record(cmd);
        Ok(())
    }
}

/// Plain-English description of a border style (for tooltips and the dialog).
pub fn border_style_name(s: BorderStyle) -> &'static str {
    match s {
        BorderStyle::None => "None",
        BorderStyle::Thin => "Thin",
        BorderStyle::Medium => "Medium",
        BorderStyle::Thick => "Thick",
        BorderStyle::Dashed => "Dashed",
        BorderStyle::Dotted => "Dotted",
        BorderStyle::Double => "Double",
        BorderStyle::Hair => "Hair",
    }
}

#[cfg(test)]
mod tests;
