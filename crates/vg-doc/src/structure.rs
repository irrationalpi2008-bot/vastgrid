//! Inserting and deleting rows and columns, with Excel's formula-reference updates.
//!
//! # Model
//!
//! Nothing is copied or moved in the source. A structural edit changes the LOGICAL coordinates
//! of the sheet: the overlay gains (or updates) an [`AxisMap`] per axis that maps logical
//! rows/columns to source rows/columns (inserted ones map to nothing and read blank), and every
//! piece of state keyed by logical coordinates is re-keyed: overlay cells, per-cell and
//! whole-column number formats, appended rows and formula blocks. See `overlay.rs` for how reads
//! translate through the maps (segment by segment; identity maps cost nothing).
//!
//! Formulas follow Excel ([`crate::refs::adjust_formula`]): references at or after an insert
//! move, ranges that straddle it grow, references into deleted rows/columns become `#REF!` and
//! ranges that lose part of their extent shrink. This applies to every formula in every sheet
//! that refers to the edited sheet:
//! - overlay formulas (typed, pasted or filled) are rewritten in place;
//! - formula blocks (virtual calculated columns) are moved, split around inserted rows (an
//!   inserted row is blank, as in Excel, where a fill-down produces ordinary cells) and cut on
//!   delete. A block stays one relative template only if the adjusted formulas of its cells are
//!   still one template; a part where they are not is materialised into overlay formulas (up to
//!   [`MAX_CELL_OP`] cells, otherwise the edit is refused);
//! - formulas stored in the source (XLSX) are found by one scan of the source (cached per
//!   source, at most [`MAX_FORMULA_SCAN`] cells per sheet, refused beyond) and every one whose
//!   text changes becomes an overlay formula with the rewritten text, keeping its cached value
//!   until the engine recalculates it. Unchanged source formulas keep reading through the maps,
//!   so a later save writes correct formulas;
//! - workbook defined names are rewritten too.
//!
//! The formula engine is then re-synchronised for every touched sheet (all its formulas are
//! cleared and registered again in the new coordinates) and a recalculation is kicked.
//!
//! Each edit is one undo step ([`Command::Structure`]: before/after snapshots of the touched
//! sheets, sharing the overlays with the document).
//!
//! # Limitations (documented, refused with `DocError::Unsupported`)
//! - Not while the sheet is sorted or filtered (clear the view first): deleting the visible
//!   rows of a filtered view, as Excel does, is out of scope.
//! - Row edits wait until the file has finished loading; so do column edits on sources that
//!   may store formulas (XLSX), which must be scanned completely first.
//! - Not while a save is running.
//! - Inserts that would push non-empty cells past the last row the formula engine addresses
//!   ([`vg_formula::MAX_ROW`]) or past column XFD.
//! - Inserted rows and columns are blank and unformatted (Excel copies the formatting of the
//!   row above / column to the left; not done here). Whole-column number formats move with
//!   their columns.
//! - Running searches, statistics and find/replace jobs are cancelled (their results would be
//!   in the old coordinates).
use crate::backend::SourceKind;
use crate::overlay::{AxisMap, CellEdit, Key, LogicalTable, Overlay};
use crate::refs::{adjust_formula, RefCtx, RefEdit};
use crate::shared::{Block, Sheet};
use crate::undo::{Command, SheetSnap, StructureChange};
use crate::{poisoned, DocError, Document, Kind, Work, MAX_CELL_OP};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::{CellRange, CellRef, Col, DefinedName, Row, SheetId, TableSource, Value};
use vg_formula::{Axis, Expr, ParseCtx, RefKind};

/// Largest source (rows x columns of one sheet) scanned for stored formulas before its first
/// structural edit; sources that may store formulas and are larger refuse structural edits.
pub const MAX_FORMULA_SCAN: u64 = 32_000_000;

const MAX_ROW: u64 = vg_formula::MAX_ROW;
const MAX_COL: u64 = vg_formula::MAX_COL;

impl Document {
    /// Inserts `n` blank rows before row `at` (view coordinates, as `set_cell`; the sheet must
    /// not be sorted or filtered, so view rows are document rows). One undo step.
    pub fn insert_rows(&mut self, sheet: SheetId, at: u64, n: u64) -> Result<(), DocError> {
        self.structural(sheet, RefEdit::InsertRows { at, n })
    }

    /// Deletes rows `at..at + n` (view coordinates; see [`Document::insert_rows`]). References
    /// to deleted cells become `#REF!`. One undo step.
    pub fn delete_rows(&mut self, sheet: SheetId, at: u64, n: u64) -> Result<(), DocError> {
        self.structural(sheet, RefEdit::DeleteRows { at, n })
    }

    /// Inserts `n` blank columns before column `at`. One undo step.
    pub fn insert_cols(&mut self, sheet: SheetId, at: Col, n: Col) -> Result<(), DocError> {
        self.structural(sheet, RefEdit::InsertCols { at, n })
    }

    /// Deletes columns `at..at + n`. References to deleted cells become `#REF!`. One undo step.
    pub fn delete_cols(&mut self, sheet: SheetId, at: Col, n: Col) -> Result<(), DocError> {
        self.structural(sheet, RefEdit::DeleteCols { at, n })
    }

    fn structural(&mut self, sheet: SheetId, edit: RefEdit) -> Result<(), DocError> {
        let ax = AxisEdit::of(&edit)
            .ok_or_else(|| DocError::Unsupported("not a row or column edit".into()))?;
        ax.check()?;
        let sh = self.sheet(sheet)?;
        let view_busy = self
            .views
            .get(sheet.0 as usize)
            .is_some_and(|v| !v.is_empty())
            || self.jobs.iter().any(|j| j.kind == Kind::View(sheet))
            || sh.state.read().map_err(|_| poisoned())?.view.is_some();
        if view_busy {
            return Err(DocError::Unsupported(format!(
                "{} cannot be inserted or deleted while the sheet is sorted or filtered; \
                 clear the sort/filter first",
                ax.what()
            )));
        }
        if self
            .jobs
            .iter()
            .any(|j| j.kind == Kind::Save && !matches!(j.work, Work::Ready(_)))
        {
            return Err(DocError::Unsupported(format!(
                "{} cannot be inserted or deleted while the file is being saved",
                ax.what()
            )));
        }
        let names: Vec<String> = self
            .shared
            .names
            .read()
            .map_err(|_| poisoned())?
            .clone();
        let sheets = self.shared.sheet_list();
        let mut snaps: Vec<(Arc<LogicalTable>, Vec<Block>)> = Vec::with_capacity(sheets.len());
        for s in &sheets {
            let st = s.state.read().map_err(|_| poisoned())?;
            snaps.push((st.data.clone(), st.blocks.clone()));
        }
        let (edata, eblocks) = snaps
            .get(sheet.0 as usize)
            .ok_or_else(|| DocError::Unsupported(format!("no sheet {}", sheet.0)))?;
        if ax.rows && !edata.src.info().rows_exact {
            return Err(DocError::Unsupported(
                "rows can be inserted or deleted once the file has finished loading".into(),
            ));
        }
        if ax.insert {
            let (extent, max) = if ax.rows {
                let blocks = eblocks.iter().map(|b| b.range.r1 + 1).max().unwrap_or(0);
                (edata.rows().max(blocks), MAX_ROW)
            } else {
                let blocks = eblocks.iter().map(|b| b.range.c1 + 1).max().unwrap_or(0);
                (edata.cols().max(blocks) as u64, MAX_COL)
            };
            if ax.at < extent && extent - 1 + ax.n > max {
                return Err(DocError::Unsupported(format!(
                    "inserting {} {} would push non-empty cells off the end of the sheet",
                    ax.n,
                    ax.what()
                )));
            }
        }
        let mut src_formulas = Vec::with_capacity(sheets.len());
        for (s, (data, _)) in sheets.iter().zip(&snaps) {
            src_formulas.push(self.source_formulas(s, data)?);
        }
        let mut budget = MAX_CELL_OP;
        let mut before = Vec::new();
        let mut after = Vec::new();
        for ((s, (data, blocks)), srcf) in sheets.iter().zip(&snaps).zip(&src_formulas) {
            let job = SheetJob {
                id: s.id,
                target: sheet,
                data,
                blocks,
                src_formulas: srcf,
                edit: &edit,
                ax,
                names: &names,
            };
            if let Some((overlay, append_base, new_blocks)) = job.run(&mut budget)? {
                before.push(SheetSnap {
                    sheet: s.id,
                    overlay: data.overlay.clone(),
                    append_base: data.append_base,
                    blocks: blocks.clone(),
                });
                after.push(SheetSnap {
                    sheet: s.id,
                    overlay: Arc::new(overlay),
                    append_base,
                    blocks: new_blocks,
                });
            }
        }
        let defined = rewrite_names(&self.names, &names, sheet, &edit)
            .map(|new| (self.names.clone(), new));
        let cmd = Command::Structure(Arc::new(StructureChange {
            before,
            after,
            names: defined,
        }));
        self.apply(&cmd, true);
        self.after_apply(&cmd, true);
        self.record(cmd);
        Ok(())
    }

    /// Document-level follow-up of applying `cmd` (do, undo or redo): structural edits swap the
    /// defined names, cancel jobs whose results are in the old coordinates and re-run the views
    /// of the sheets they touched.
    pub(crate) fn after_apply(&mut self, cmd: &Command, forward: bool) {
        match cmd {
            Command::Group(v) => {
                for c in v {
                    self.after_apply(c, forward);
                }
            }
            Command::Structure(ch) => {
                if let Some((before, after)) = &ch.names {
                    self.names = if forward { after } else { before }.clone();
                }
                for k in [
                    Kind::Search,
                    Kind::Stats,
                    Kind::Summary,
                    Kind::Find,
                    Kind::Replace,
                ] {
                    self.supersede(k);
                }
                for snap in &ch.after {
                    let has_view = self
                        .views
                        .get(snap.sheet.0 as usize)
                        .is_some_and(|v| !v.is_empty());
                    if has_view {
                        self.relaunch_view(snap.sheet);
                    }
                }
            }
            _ => {}
        }
    }

    /// Source cells holding formulas (SOURCE coordinates), scanned once per source.
    fn source_formulas(
        &self,
        sh: &Sheet,
        data: &LogicalTable,
    ) -> Result<Arc<Vec<(Row, Col)>>, DocError> {
        if matches!(self.kind, SourceKind::Csv { .. }) {
            return Ok(Arc::default());
        }
        let src = &data.src;
        let mut cache = sh.src_formulas.lock().map_err(|_| poisoned())?;
        if let Some((w, list)) = cache.as_ref() {
            if std::sync::Weak::ptr_eq(w, &Arc::downgrade(src)) {
                return Ok(list.clone());
            }
        }
        let info = src.info();
        if !info.rows_exact {
            return Err(DocError::Unsupported(
                "rows and columns can be inserted or deleted once the file has finished loading"
                    .into(),
            ));
        }
        let cells = info.rows.saturating_mul(info.cols as u64);
        if cells > MAX_FORMULA_SCAN {
            return Err(DocError::Unsupported(format!(
                "this sheet has {cells} cells; rows and columns can be inserted or deleted in \
                 sheets of up to {MAX_FORMULA_SCAN} cells that may contain formulas (save as \
                 CSV to lift the limit)"
            )));
        }
        let mut list = Vec::new();
        for r in 0..info.rows {
            for c in 0..info.cols {
                if src.formula(r, c).is_some() {
                    list.push((r, c));
                }
            }
        }
        let list = Arc::new(list);
        *cache = Some((Arc::downgrade(src), list.clone()));
        Ok(list)
    }
}

/// A row or column edit along one axis.
#[derive(Copy, Clone, Debug)]
struct AxisEdit {
    rows: bool,
    insert: bool,
    at: u64,
    n: u64,
}

impl AxisEdit {
    fn of(e: &RefEdit) -> Option<AxisEdit> {
        let (rows, insert, at, n) = match *e {
            RefEdit::InsertRows { at, n } => (true, true, at, n),
            RefEdit::DeleteRows { at, n } => (true, false, at, n),
            RefEdit::InsertCols { at, n } => (false, true, at as u64, n as u64),
            RefEdit::DeleteCols { at, n } => (false, false, at as u64, n as u64),
            RefEdit::Move { .. } => return None,
        };
        Some(AxisEdit {
            rows,
            insert,
            at,
            n,
        })
    }

    fn what(&self) -> &'static str {
        if self.rows {
            "rows"
        } else {
            "columns"
        }
    }

    fn max(&self) -> u64 {
        if self.rows {
            MAX_ROW
        } else {
            MAX_COL
        }
    }

    fn check(&self) -> Result<(), DocError> {
        if self.n == 0 {
            return Err(DocError::Unsupported(format!(
                "nothing to insert or delete (0 {})",
                self.what()
            )));
        }
        let max = self.max();
        if self.at > max || self.n - 1 > max - self.at {
            return Err(DocError::Unsupported(format!(
                "{} {}..{} are outside the sheet",
                self.what(),
                self.at,
                self.at.saturating_add(self.n)
            )));
        }
        Ok(())
    }

    /// New index of `i` along the edited axis (None = deleted).
    fn index(&self, i: u64) -> Option<u64> {
        if i < self.at {
            Some(i)
        } else if self.insert {
            Some(i.saturating_add(self.n))
        } else if i - self.at < self.n {
            None
        } else {
            Some(i - self.n)
        }
    }

    /// New key of a cell (None = deleted).
    fn key(&self, k: Key) -> Option<Key> {
        if self.rows {
            Some((self.index(k.0)?, k.1))
        } else {
            Some((k.0, self.index(k.1 as u64)? as Col))
        }
    }

    fn apply_map(&self, m: &mut AxisMap) {
        if self.insert {
            m.insert(self.at, self.n);
        } else {
            m.delete(self.at, self.n);
        }
    }
}

fn rekey<V>(m: &mut FxHashMap<Key, V>, ax: AxisEdit) {
    *m = std::mem::take(m)
        .into_iter()
        .filter_map(|(k, v)| ax.key(k).map(|k| (k, v)))
        .collect();
}

/// Moves everything keyed by logical coordinates of the edited sheet and updates its maps.
fn shift_overlay(o: &mut Overlay, data: &LogicalTable, ax: AxisEdit) {
    rekey(&mut o.cells, ax);
    rekey(&mut o.fmt, ax);
    if ax.rows {
        let backed = data.src_rows();
        let rows = data.rows();
        if ax.at < backed {
            let mut m = o
                .rows_map
                .as_deref()
                .cloned()
                .unwrap_or_else(|| AxisMap::identity(backed));
            ax.apply_map(&mut m);
            o.rows_map = (!m.is_identity(data.src.info().rows)).then(|| Arc::new(m));
        }
        if ax.insert {
            if ax.at >= backed && ax.at < rows {
                o.appended += ax.n;
            }
        } else {
            let lo = ax.at.max(backed);
            let hi = ax.at.saturating_add(ax.n).min(rows);
            if hi > lo {
                o.appended -= hi - lo;
            }
        }
    } else {
        let backed = data.src_cols() as u64;
        if ax.at < backed {
            let mut m = o
                .cols_map
                .as_deref()
                .cloned()
                .unwrap_or_else(|| AxisMap::identity(backed));
            ax.apply_map(&mut m);
            o.cols_map = (!m.is_identity(data.src.info().cols as u64)).then(|| Arc::new(m));
        }
        o.col_fmt = std::mem::take(&mut o.col_fmt)
            .into_iter()
            .filter_map(|(c, v)| ax.index(c as u64).map(|c| (c as Col, v)))
            .collect();
    }
}

fn take_budget(budget: &mut u64, n: u64) -> Result<(), DocError> {
    if n > *budget {
        return Err(DocError::Unsupported(format!(
            "this edit would rewrite more than {MAX_CELL_OP} formula cells one by one"
        )));
    }
    *budget -= n;
    Ok(())
}

fn formula_edit(text: String, value: Value) -> CellEdit {
    CellEdit {
        input: format!("={text}").into(),
        value,
        formula: true,
    }
}

/// The new state of one sheet after a structural edit (on it or on a sheet it refers to).
struct SheetJob<'a> {
    id: SheetId,
    /// The edited sheet.
    target: SheetId,
    data: &'a LogicalTable,
    blocks: &'a [Block],
    src_formulas: &'a [(Row, Col)],
    edit: &'a RefEdit,
    ax: AxisEdit,
    names: &'a [String],
}

impl SheetJob<'_> {
    fn ctx(&self) -> RefCtx<'_> {
        RefCtx {
            formula_sheet: self.id,
            target_sheet: self.target,
            sheet_names: self.names,
        }
    }

    /// Rewrites `text` (without '='); None when no reference changes or it does not parse.
    fn adjust(&self, text: &str) -> Option<String> {
        adjust_formula(text, &self.ctx(), self.edit).ok().flatten()
    }

    /// New (overlay, append_base, blocks), or None when the sheet does not change.
    #[allow(clippy::type_complexity)]
    fn run(&self, budget: &mut u64) -> Result<Option<(Overlay, Option<Row>, Vec<Block>)>, DocError> {
        let edited = self.id == self.target;
        let data = self.data;
        let mut o = (*data.overlay).clone();
        let mut changed = edited;
        if edited {
            shift_overlay(&mut o, data, self.ax);
        }
        for e in o.cells.values_mut() {
            if !e.formula {
                continue;
            }
            if let Some(t) = self.adjust(&e.input[1..]) {
                e.input = format!("={t}").into();
                changed = true;
            }
        }
        // Formulas stored in the source, as long as nothing hides them.
        if !self.src_formulas.is_empty() {
            let rinv = data.overlay.rows_map.as_ref().map(|m| m.inverse());
            let cinv = data.overlay.cols_map.as_ref().map(|m| m.inverse());
            let backed = data.src_rows();
            for &(sr, sc) in self.src_formulas {
                let lr = match &rinv {
                    Some(inv) => inv.get(sr),
                    None => (sr < backed).then_some(sr),
                };
                let lc = match &cinv {
                    Some(inv) => inv.get(sc as u64).map(|c| c as Col),
                    None => Some(sc),
                };
                let (Some(lr), Some(lc)) = (lr, lc) else {
                    continue;
                };
                let at = CellRef { row: lr, col: lc };
                if data.overlay.cells.contains_key(&(lr, lc))
                    || self.blocks.iter().any(|b| b.range.contains(at))
                {
                    continue;
                }
                let new_key = if edited {
                    self.ax.key((lr, lc))
                } else {
                    Some((lr, lc))
                };
                let Some(new_key) = new_key else { continue };
                let Some(text) = data.src.formula(sr, sc) else {
                    continue;
                };
                if let Some(t) = self.adjust(&text) {
                    take_budget(budget, 1)?;
                    o.cells
                        .insert(new_key, formula_edit(t, data.src_value(lr, lc)));
                    changed = true;
                }
            }
        }
        let mut blocks = Vec::with_capacity(self.blocks.len());
        for b in self.blocks {
            let parts = self.block_parts(b, budget)?;
            if !matches!(parts.as_slice(), [Part::Block(x)] if x == b) {
                changed = true;
            }
            for p in parts {
                match p {
                    Part::Block(x) => blocks.push(x),
                    Part::Cells(cells) => {
                        for (k, t) in cells {
                            o.cells
                                .entry(k)
                                .or_insert_with(|| formula_edit(t, Value::Empty));
                        }
                    }
                }
            }
        }
        if !changed {
            return Ok(None);
        }
        let base = (o.appended > 0).then(|| {
            data.append_base
                .unwrap_or_else(|| data.src.info().rows)
        });
        Ok(Some((o, base, blocks)))
    }

    /// The block's cells after the edit: blocks that are still one template, and cells
    /// (new key, formula text) where they are not.
    fn block_parts(&self, b: &Block, budget: &mut u64) -> Result<Vec<Part>, DocError> {
        let ax = self.ax;
        let r = b.range;
        let (lo, hi) = if ax.rows {
            (r.r0, r.r1)
        } else {
            (r.c0 as u64, r.c1 as u64)
        };
        // Pieces of the block along the edited axis, with their displacement.
        let mut pieces: Vec<(u64, u64, i128)> = Vec::new();
        if self.id != self.target {
            pieces.push((lo, hi, 0));
        } else if ax.insert {
            if hi < ax.at {
                pieces.push((lo, hi, 0));
            } else if lo >= ax.at {
                pieces.push((lo, hi, ax.n as i128));
            } else {
                pieces.push((lo, ax.at - 1, 0));
                pieces.push((ax.at, hi, ax.n as i128));
            }
        } else {
            let end = ax.at + ax.n;
            if lo < ax.at {
                pieces.push((lo, hi.min(ax.at - 1), 0));
            }
            if hi >= end {
                pieces.push((lo.max(end), hi, -(ax.n as i128)));
            }
        }
        let pctx = ParseCtx {
            sheet: self.id,
            sheet_names: self.names.to_vec(),
        };
        let cuts = match vg_formula::parse(&b.anchor, &pctx) {
            Ok(e) => self.breakpoints(&e, lo),
            Err(_) => Vec::new(),
        };
        // Template text of the block cell at position `p` along the axis (cross offset 0).
        let at_pos = |p: u64| -> String {
            let d = p as i64 - lo as i64;
            let (dr, dc) = if ax.rows { (d, 0) } else { (0, d) };
            vg_formula::shift_formula(&b.anchor, dr, dc).unwrap_or_else(|_| b.anchor.clone())
        };
        let adjusted = |t: String| self.adjust(&t).unwrap_or(t);
        let canon = |t: &str| match vg_formula::parse(t, &pctx) {
            Ok(e) => vg_formula::print(&e),
            Err(_) => t.to_string(),
        };
        let mut out = Vec::new();
        for (p0, p1, d) in pieces {
            let mut starts: Vec<u64> = vec![p0];
            starts.extend(cuts.iter().copied().filter(|&c| c > p0 && c <= p1));
            starts.sort_unstable();
            starts.dedup();
            for (k, &s0) in starts.iter().enumerate() {
                let s1 = starts.get(k + 1).map_or(p1, |&x| x - 1);
                let first = adjusted(at_pos(s0));
                let uniform = s1 == s0 || {
                    let (dr, dc) = if ax.rows { (1, 0) } else { (0, 1) };
                    let next = vg_formula::shift_formula(&first, dr, dc)
                        .unwrap_or_else(|_| first.clone());
                    canon(&next) == canon(&adjusted(at_pos(s0 + 1)))
                };
                let n0 = (s0 as i128 + d) as u64;
                let n1 = (s1 as i128 + d) as u64;
                let range = if ax.rows {
                    CellRange {
                        r0: n0,
                        r1: n1,
                        ..r
                    }
                } else {
                    CellRange {
                        c0: n0 as Col,
                        c1: n1 as Col,
                        ..r
                    }
                };
                if uniform {
                    out.push(Part::Block(Block {
                        range,
                        anchor: first,
                    }));
                    continue;
                }
                take_budget(budget, range.rows().saturating_mul(range.cols() as u64))?;
                let mut cells = Vec::new();
                for row in range.r0..=range.r1 {
                    for col in range.c0..=range.c1 {
                        // Old position of this cell.
                        let (or, oc) = if ax.rows {
                            ((row as i128 - d) as u64, col)
                        } else {
                            (row, (col as i128 - d) as Col)
                        };
                        let text = vg_formula::shift_formula(
                            &b.anchor,
                            or as i64 - r.r0 as i64,
                            oc as i64 - r.c0 as i64,
                        )
                        .unwrap_or_else(|_| b.anchor.clone());
                        cells.push(((row, col), adjusted(text)));
                    }
                }
                out.push(Part::Cells(cells));
            }
        }
        Ok(out)
    }

    /// Positions along the edited axis (block cells, given the template `e` written at
    /// position `origin`) where some relative reference of the template crosses a boundary of
    /// the edit: within a run between two cuts every reference moves the same way.
    fn breakpoints(&self, e: &Expr, origin: u64) -> Vec<u64> {
        let ax = self.ax;
        let mut refs = Vec::new();
        collect_refs(e, &mut refs);
        let bounds: Vec<u64> = if ax.insert {
            vec![ax.at, (ax.max() + 1).saturating_sub(ax.n)]
        } else {
            vec![ax.at, ax.at + ax.n]
        };
        let target_name = self.names.get(self.target.0 as usize);
        let mut cuts = Vec::new();
        for r in refs {
            let targets = match &r.sheet {
                None => self.id == self.target,
                Some(n) => target_name.is_some_and(|t| t.eq_ignore_ascii_case(n)),
            };
            if !targets {
                continue;
            }
            let axes: Vec<Axis> = match (&r.kind, ax.rows) {
                (RefKind::Cell { row, .. }, true) => vec![*row],
                (RefKind::Cell { col, .. }, false) => vec![*col],
                (RefKind::Range { r0, r1, .. }, true) => vec![*r0, *r1],
                (RefKind::Range { c0, c1, .. }, false) => vec![*c0, *c1],
                (RefKind::Rows { r0, r1 }, true) => vec![*r0, *r1],
                (RefKind::Cols { c0, c1 }, false) => vec![*c0, *c1],
                _ => Vec::new(),
            };
            for a in axes.into_iter().filter(|a| !a.abs) {
                for &bnd in &bounds {
                    // First position p with a.idx + (p - origin) >= bnd.
                    let p = origin as i128 + bnd as i128 - a.idx as i128;
                    if p > 0 {
                        cuts.push(p as u64);
                    }
                }
            }
        }
        cuts
    }
}

enum Part {
    Block(Block),
    Cells(Vec<(Key, String)>),
}

fn collect_refs<'e>(e: &'e Expr, out: &mut Vec<&'e vg_formula::RefExpr>) {
    match e {
        Expr::Ref(r) => out.push(r),
        Expr::Unary(_, x) | Expr::Percent(x) => collect_refs(x, out),
        Expr::Binary(_, a, b) => {
            collect_refs(a, out);
            collect_refs(b, out);
        }
        Expr::Call { args, .. } => args.iter().for_each(|a| collect_refs(a, out)),
        Expr::Array(rows) => rows.iter().flatten().for_each(|a| collect_refs(a, out)),
        _ => {}
    }
}

/// Defined names after the edit, or None when none of them changes.
fn rewrite_names(
    defined: &[DefinedName],
    sheet_names: &[String],
    target: SheetId,
    edit: &RefEdit,
) -> Option<Vec<DefinedName>> {
    let mut changed = false;
    let out = defined
        .iter()
        .map(|d| {
            let (eq, body) = match d.refers_to.strip_prefix('=') {
                Some(b) => ("=", b),
                None => ("", d.refers_to.as_str()),
            };
            let ctx = RefCtx {
                // Unqualified references in a workbook-scoped name match no sheet.
                formula_sheet: d.scope.unwrap_or(SheetId(u32::MAX)),
                target_sheet: target,
                sheet_names,
            };
            match adjust_formula(body, &ctx, edit) {
                Ok(Some(t)) => {
                    changed = true;
                    DefinedName {
                        refers_to: format!("{eq}{t}"),
                        ..d.clone()
                    }
                }
                _ => d.clone(),
            }
        })
        .collect();
    changed.then_some(out)
}

#[cfg(test)]
mod tests;
