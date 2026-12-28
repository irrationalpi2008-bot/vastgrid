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
use crate::overlay::{Key, LineKind, LineOp, LineStyle, LogicalTable, MergeSet, StyleLayer};
use crate::undo::{Change, Command};
use crate::{poisoned, DocError, Document, MAX_CELL_OP};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::{
    Border, BorderStyle, CellRange, CellXf, Col, HAlign, Row, SheetId, StyleId, Underline, VAlign,
};

/// Most cells a range format touches one by one (whole columns and rows never do).
pub const MAX_STYLE_CELLS: u64 = 1_000_000;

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
            o.edit_kept(|k| k.font_effects.accounting_underline = false);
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
            o.edit_kept(|k| k.font_color = None);
        }
        if let Some(v) = self.fill {
            o.fill = v;
            o.edit_kept(|k| k.fill = None);
        }
        if let Some(v) = self.halign {
            o.halign = v;
            o.edit_kept(|k| k.halign = None);
        }
        if let Some(v) = self.valign {
            o.valign = v;
            o.edit_kept(|k| k.valign = None);
        }
        if let Some(v) = self.wrap {
            o.wrap = v;
        }
        if let Some(v) = self.indent {
            o.indent = v;
        }
        if let Some(v) = self.left {
            o.borders.left = v;
            o.edit_kept(|k| k.edges[0] = None);
        }
        if let Some(v) = self.right {
            o.borders.right = v;
            o.edit_kept(|k| k.edges[1] = None);
        }
        if let Some(v) = self.top {
            o.borders.top = v;
            o.edit_kept(|k| k.edges[2] = None);
        }
        if let Some(v) = self.bottom {
            o.borders.bottom = v;
            o.edit_kept(|k| k.edges[3] = None);
        }
        let none = |b: &Option<Border>| b.is_some_and(|b| b.is_none());
        if [&self.left, &self.right, &self.top, &self.bottom]
            .into_iter()
            .all(none)
        {
            o.edit_kept(|k| k.diagonal = None);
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

type CellStyleChange = (Key, Option<StyleId>, Option<StyleId>);
type LineStyleChange<K> = (K, Option<LineStyle>, Option<LineStyle>);
type MergeChange = (Option<Arc<MergeSet>>, Option<Arc<MergeSet>>);

/// The last row and column of a sheet: a range reaching them is a whole column / whole row
/// (the app passes them for header selections and Select All; a selection that merely covers
/// all the data is a plain range).
pub const MAX_SHEET_ROW: u64 = 1_048_575;
pub const MAX_SHEET_COL: Col = 16_383;

/// One undoable change of the style layer: what each entry held before and after.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyleChange {
    pub cells: Vec<CellStyleChange>,
    pub cols: Vec<LineStyleChange<Col>>,
    pub rows: Vec<LineStyleChange<Row>>,
    /// The sheet-wide operations (before, after).
    pub all: Option<(Option<LineStyle>, Option<LineStyle>)>,
    pub merges: Option<MergeChange>,
}

impl StyleChange {
    pub(crate) fn is_empty(&self) -> bool {
        self.cells.is_empty()
            && self.cols.is_empty()
            && self.rows.is_empty()
            && self.all.is_none()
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
    let pick_e = |a: &Option<LineStyle>, b: &Option<LineStyle>| {
        if forward {
            b.clone()
        } else {
            a.clone()
        }
    };
    for (c, old, new) in &ch.cols {
        match pick_e(old, new) {
            Some(e) => l.cols.insert(*c, e),
            None => l.cols.remove(c),
        };
    }
    for (r, old, new) in &ch.rows {
        match pick_e(old, new) {
            Some(e) => l.rows.insert(*r, e),
            None => l.rows.remove(r),
        };
    }
    if let Some((old, new)) = &ch.all {
        l.all = if forward { new.clone() } else { old.clone() };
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
    /// The whole sheet (Select All): one entry.
    All,
    /// Cells, by logical row.
    Cells(Vec<Row>, Col, Col),
}

/// The sheet state a style operation reads.
struct Ctx {
    data: Arc<LogicalTable>,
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
            has_view: st.view.is_some(),
            src_defaults: crate::overlay::SrcDefaults::new(&*st.data.src),
            rows_of,
        })
    }

    fn target_of(&self, ctx: &Ctx, range: CellRange) -> Result<Target, DocError> {
        // Only a range that reaches the end of the sheet is a whole column / row; one that
        // just covers all the data (A1:C3 of a 3 x 3 sheet) is a plain range.
        if range.r0 == 0
            && range.r1 >= MAX_SHEET_ROW
            && range.c0 == 0
            && range.c1 >= MAX_SHEET_COL
            && !ctx.has_view
        {
            return Ok(Target::All);
        }
        if range.r0 == 0 && range.r1 >= MAX_SHEET_ROW {
            return Ok(Target::Cols(range.c0, range.c1));
        }
        if range.c0 == 0 && range.c1 >= MAX_SHEET_COL && !ctx.has_view {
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
        kind: &LineKind,
    ) -> Result<StyleChange, DocError> {
        let f = |xf: &CellXf| kind.apply(xf);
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
                let op = LineOp::new(kind.clone(), &self.shared);
                for c in c0..=c1 {
                    let old = layer.cols.get(&c).cloned();
                    let new = old.clone().unwrap_or_default().then(op.clone());
                    ch.cols.push((c, old, Some(new)));
                }
                // Cells the user formatted individually change too.
                for (&(r, c), &s) in &layer.cells {
                    if (c0..=c1).contains(&c) {
                        ch.cells.push(((r, c), Some(s), Some(op.resolve(s))));
                    }
                }
            }
            Target::All => {
                let op = LineOp::new(kind.clone(), &self.shared);
                let old = layer.all.clone();
                let new = old.clone().unwrap_or_default().then(op.clone());
                ch.all = Some((old, Some(new)));
                for (&k, &s) in &layer.cells {
                    ch.cells.push((k, Some(s), Some(op.resolve(s))));
                }
            }
            Target::Rows(r0, r1) => {
                let op = LineOp::new(kind.clone(), &self.shared);
                for r in r0..=r1 {
                    let old = layer.rows.get(&r).cloned();
                    let new = old.clone().unwrap_or_default().then(op.clone());
                    ch.rows.push((r, old, Some(new)));
                }
                for (&(r, c), &s) in &layer.cells {
                    if (r0..=r1).contains(&r) {
                        ch.cells.push(((r, c), Some(s), Some(op.resolve(s))));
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

    /// The change that gives each logical cell of `items` the format with style id `id`:
    /// entries are written only where the effective format would otherwise differ (or an
    /// entry exists to replace). Used by paste, cut and fill, which copy formats cell by cell.
    pub(crate) fn style_assign(
        &self,
        data: &LogicalTable,
        items: &FxHashMap<Key, StyleId>,
    ) -> StyleChange {
        let defaults = crate::overlay::SrcDefaults::new(&*data.src);
        let src_rows = data.src_rows();
        let layer = &data.overlay.style;
        let mut ch = StyleChange::default();
        // Past the source, with no row, column or sheet formats anywhere, a cell without an
        // entry has the default format: no need to look it up.
        let plain = layer.rows.is_empty()
            && layer.cols.is_empty()
            && layer.all.is_none()
            && defaults.is_empty()
            && data.overlay.rows_map.is_none();
        for (&(r, c), &new) in items {
            let old = layer.cells.get(&(r, c)).copied();
            let cur = if plain && old.is_none() && r >= src_rows {
                0
            } else {
                data.style_with(src_rows, r, c, Some(&defaults))
            };
            let changes = match old {
                Some(o) => o != new,
                None => cur != new,
            };
            if changes {
                ch.cells.push(((r, c), old, Some(new)));
            }
        }
        ch.cells.sort_by_key(|c| c.0);
        ch
    }

    /// Like [`Self::style_assign`] for formats given as values (`None` = the default format).
    pub(crate) fn style_assign_xf(
        &self,
        data: &LogicalTable,
        items: &FxHashMap<Key, Option<Arc<CellXf>>>,
    ) -> StyleChange {
        let mut ids: FxHashMap<Key, StyleId> = FxHashMap::default();
        let mut memo: FxHashMap<*const CellXf, StyleId> = FxHashMap::default();
        let default = self.shared.intern_xf(CellXf::default());
        for (k, xf) in items {
            let id = match xf {
                None => default,
                Some(x) => *memo
                    .entry(Arc::as_ptr(x))
                    .or_insert_with(|| self.shared.intern_xf((**x).clone())),
            };
            ids.insert(*k, id);
        }
        self.style_assign(data, &ids)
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
        self.map_ranges(sheet, ranges, &LineKind::Patch(patch.clone()))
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
        self.map_ranges(sheet, ranges, &LineKind::Replace(xf.clone()))
    }

    fn map_ranges(
        &mut self,
        sheet: SheetId,
        ranges: &[CellRange],
        kind: &LineKind,
    ) -> Result<(), DocError> {
        let mut changes: Vec<StyleChange> = Vec::new();
        for &range in ranges {
            let ch = self.style_change(sheet, range, &changes, kind)?;
            changes.push(ch);
        }
        self.commit_style(sheet, changes);
        Ok(())
    }

    /// Whether any sheet has formatting a CSV file cannot hold: formats or merges in use
    /// (not ones an undo took back), column number formats, or a source that came with formats.
    pub fn has_formatting(&self) -> bool {
        if self
            .shared
            .src_xfs
            .load(std::sync::atomic::Ordering::Relaxed)
            > 1
        {
            return true;
        }
        self.shared.live_sheets().iter().any(|s| {
            s.state.read().is_ok_and(|st| {
                let o = &st.data.overlay;
                let l = &o.style;
                !o.col_fmt.is_empty()
                    || l.cells.values().any(|&id| id != 0)
                    || !l.cols.is_empty()
                    || !l.rows.is_empty()
                    || l.all.is_some()
                    || !st.data.merges().is_empty()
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
        let (r0, c0, fr1, fc1) = (range.r0, range.c0, range.r1, range.c1);
        let (mut r1, mut c1) = (fr1, fc1);
        // The outline of a whole column / row: its far edge is the last used row / column
        // (not row 1,048,576).
        if (r1 >= MAX_SHEET_ROW || c1 >= MAX_SHEET_COL) && op == BorderOp::Outline {
            let sh = self.sheet(sheet)?;
            let st = sh.state.read().map_err(|_| poisoned())?;
            if r1 >= MAX_SHEET_ROW && matches!(op, BorderOp::Outline) {
                r1 = st.view_len().saturating_sub(1).max(r0);
            }
            if c1 >= MAX_SHEET_COL && matches!(op, BorderOp::Outline) {
                c1 = st.data.cols().saturating_sub(1).max(c0);
            }
        }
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
                    // (The far edge of a whole column / row is its last used row / column.)
                    pieces.push((sub(r0, fr1, c0, c0), line(Some(border), None, None, None)));
                    pieces.push((sub(r0, fr1, c1, c1), line(None, Some(border), None, None)));
                    pieces.push((sub(r0, r0, c0, fc1), line(None, None, Some(border), None)));
                    pieces.push((sub(r1, r1, c0, fc1), line(None, None, None, Some(border))));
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
            let ch = self.style_change(sheet, rg, &changes, &LineKind::Patch(p))?;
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
        st.data.merges().to_vec()
    }

    /// The merged ranges of a sheet as an indexed, shared set (cheap to call every frame);
    /// empty while a sort or filter is active.
    pub fn merge_set(&self, sheet: SheetId) -> Arc<MergeSet> {
        let Some(sh) = self.shared.sheet(sheet) else {
            return Arc::default();
        };
        let out = match sh.state.read() {
            Ok(st) if st.view.is_none() => st.data.merges(),
            _ => Arc::default(),
        };
        out
    }

    /// Whether `range` (view coordinates) touches a merged cell.
    pub fn is_merged(&self, sheet: SheetId, range: CellRange) -> bool {
        self.merge_set(sheet)
            .query(
                range.r0..range.r1.saturating_add(1),
                range.c0..range.c1.saturating_add(1),
            )
            .next()
            .is_some()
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
        // Excel refuses to merge cells of a table.
        if self
            .tables
            .iter()
            .any(|t| t.sheet == sheet && overlaps(t.range, range))
        {
            return Err(DocError::Unsupported(
                "cells inside or overlapping an Excel table cannot be merged".into(),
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
            .as_slice()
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
                let ch = self.style_change(sheet, one, &style_ch, &LineKind::Patch(patch))?;
                style_ch.push(ch);
            }
        }
        style_ch.push(StyleChange {
            merges: Some((
                data.overlay.style.merges.clone(),
                Some(Arc::new(MergeSet::new(new))),
            )),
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
            .as_slice()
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
                merges: Some((
                    data.overlay.style.merges.clone(),
                    Some(Arc::new(MergeSet::new(new))),
                )),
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
