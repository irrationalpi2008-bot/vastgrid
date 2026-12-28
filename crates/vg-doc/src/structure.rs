//! Inserting and deleting rows and columns, with Excel's formula-reference updates.
//!
//! # Model
//!
//! Nothing is copied or moved in the source. A structural edit changes the LOGICAL coordinates
//! of the sheet: the overlay gains (or updates) an [`AxisMap`] per axis that maps logical
//! rows/columns to source rows/columns (inserted ones map to nothing and read blank), and every
//! piece of state keyed by logical coordinates is re-keyed: overlay cells, per-cell and
//! whole-column number formats, appended rows and formula blocks. See `overlay.rs` for how reads
//! translate through the maps (segment by segment; identity maps cost nothing). Column maps are
//! open-ended (an identity tail past the last edit) so columns a CSV source only discovers
//! later, in longer records, stay visible and are saved.
//!
//! Formulas follow Excel ([`crate::refs::adjust_formula`]): references at or after an insert
//! move, ranges that straddle it grow, references into deleted rows/columns become `#REF!` and
//! ranges that lose part of their extent shrink. This applies to every formula on the edited
//! sheet and to every formula elsewhere that mentions the edited sheet's name (a cheap textual
//! filter decides which ones are parsed at all):
//! - overlay formulas (typed, pasted or filled) are rewritten in place;
//! - formula blocks (virtual calculated columns) are moved, split around inserted rows (an
//!   inserted row is blank, as in Excel, where a fill-down produces ordinary cells) and cut on
//!   delete. A block stays one relative template only if the adjusted formulas of its cells are
//!   still one template; a part where they are not is materialised into overlay formulas (up to
//!   [`MAX_CELL_OP`] cells, otherwise the edit is refused);
//! - formulas stored in the source (XLSX) are found by a background scan started when the file
//!   is opened (see [`FormulaScan`]), which also registers them with the formula engine
//!   (`crate::source`); every one whose text changes becomes an overlay formula
//!   with the rewritten text, keeping its cached value until the engine recalculates it.
//!   Unchanged source formulas keep reading through the maps, so a later save writes correct
//!   formulas, and are re-registered in their new coordinates with the result they had
//!   (`crate::undo::resync`);
//! - workbook defined names are rewritten too;
//! - Excel tables on the edited sheet move with their cells ([`adjust_tables`]): an insert
//!   inside a table's body grows it (columns inserted inside get blank `ColumnN` columns), a
//!   delete shrinks it and drops its deleted columns, and a delete covering a whole table
//!   removes it. Structured references name tables and columns, not cells: only references to
//!   a deleted column change, to `#REF!` as in Excel. The table remembers the deleted names
//!   (`vg_core::ListObject::removed_columns`), so no formula is parsed for it: the engine
//!   evaluates them to `#REF!`, and the formula bar and saving show them as `#REF!`
//!   (`crate::shared::TableText`). References to a table deleted whole are left as they are
//!   and evaluate to `#REF!`. The engine gets the new tables and recalculates the formulas
//!   whose references resolve differently. Typing over a table's header cell renames the
//!   column the same way, keeping the old name as an alias (`Document::header_followup`) While an earlier or
//!   deleted name is held this way (until the file is saved and reopened, which rewrites the
//!   text), a header edit giving another column that name gets a number instead (`Qty2`,
//!   shown in the cell), so references written with it never silently change meaning.
//!   A table's filter and sort settings follow their columns (`vg_core::ListFilter`); those of
//!   a deleted column are dropped and listed by `Document::dropped_on_save`.
//!   Typing next to a table grows it (see `crate::autoexpand`).
//!   Everything that shows or hands out formula text (formula bar, find/replace in
//!   formulas, copy) and saving read it with the current names; edits inside the session
//!   (fill, moves) may keep the earlier names, which still resolve.
//!
//! A formula that cannot be parsed and is affected (on the edited sheet, or mentioning it)
//! makes the edit fail with a message naming the cell, rather than being left silently wrong.
//!
//! The formula engine is then re-synchronised (the edited sheet is cleared and registered again
//! in the new coordinates; on other sheets only the rewritten cells are re-set) and a
//! recalculation is kicked.
//!
//! # Undo
//!
//! Each edit is one undo step: [`Command::Structure`] holds a [`SheetDelta`] per touched sheet,
//! i.e. the axis edit, the axis maps before/after (a few segments), the cells and formats the
//! edit deleted, the formula cells it rewrote or created (old and new), and the sheet's formula
//! blocks before/after. That is enough to invert the edit exactly and its size is proportional
//! to what the edit changed, never to the overlay or the source.
//!
//! # Limitations (refused with `DocError::Unsupported`)
//! - Not while the sheet is sorted or filtered (clear the view first): deleting the visible
//!   rows of a filtered view, as Excel does, is out of scope. Undoing/redoing a structural edit
//!   clears the edited sheet's sort/filter (its rows and column indices no longer apply).
//! - Row edits wait until the file has finished loading; so does any edit in a workbook whose
//!   sources may store formulas (XLSX) until their formulas have been scanned. The scan runs in
//!   the background from the first `Document::poll` after opening; an edit that needs it waits
//!   up to [`SCAN_WAIT`] and otherwise asks to try again. Each sheet must have at most
//!   [`MAX_FORMULA_SCAN`] cells (every sheet is needed: any of them may refer to the edited
//!   one).
//! - Not while a save is running.
//! - Inserts that would push non-empty cells past the last row the formula engine addresses
//!   ([`vg_formula::MAX_ROW`]) or past column XFD (number formats pushed past it are dropped).
//! - Inserted rows and columns are blank and unformatted (Excel copies the formatting of the
//!   row above / column to the left; not done here). Whole-column number formats move with
//!   their columns.
//! - Deleting a table's header or totals row, or all its data rows, without the rest of it.
//! - Running or finished-but-undelivered searches, statistics and find/replace jobs are
//!   cancelled (their results would be in the old coordinates).
use crate::backend::SourceKind;
use crate::overlay::{AxisMap, CellEdit, Key, LogicalTable, Overlay, StyleLayer};
use crate::refs::{adjust_formula, adjust_name_formula, RefCtx, RefEdit};
use crate::shared::{Block, DocShared, Sheet};
use crate::source::{Skipped, SrcFormula};
use crate::undo::{resync, Command};
use crate::{poisoned, DocError, Document, JobResult, Kind, Work, MAX_CELL_OP};
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellRange, CellRef, Col, DefinedName, ListObject, Row, SheetId, TableSource, Value,
};
use vg_formula::{Axis, ColumnEdit, Expr, ParseCtx, RefKind};

/// Largest source (rows x columns of one sheet) scanned for stored formulas; sources that may
/// store formulas and are larger refuse structural edits.
pub const MAX_FORMULA_SCAN: u64 = 32_000_000;

/// How long a structural edit waits for a background formula scan that is still running.
pub const SCAN_WAIT: Duration = Duration::from_millis(300);

const MAX_ROW: u64 = vg_formula::MAX_ROW;
const MAX_COL: u64 = vg_formula::MAX_COL;

/// Jobs whose results are in document coordinates (cancelled by a structural edit).
pub(crate) const COORD_JOBS: [Kind; 5] = [
    Kind::Search,
    Kind::Stats,
    Kind::Summary,
    Kind::Find,
    Kind::Replace,
];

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
        let names: Vec<String> = self.shared.names.read().map_err(|_| poisoned())?.clone();
        let sheets = self.shared.sheet_list();
        let mut snaps: Vec<(Arc<LogicalTable>, Vec<Block>)> = Vec::with_capacity(sheets.len());
        for s in &sheets {
            let st = s.state.read().map_err(|_| poisoned())?;
            snaps.push((st.data.clone(), st.blocks.clone()));
        }
        let (edata, eblocks) = snaps
            .get(sheet.0 as usize)
            .ok_or_else(|| DocError::Unsupported(format!("no sheet {}", sheet.0)))?;
        crate::arrays::guard_structural(edata, self.array_scan(), ax)?;
        if ax.rows && !edata.src.info().done {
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
        let tables = {
            let mut new = adjust_tables(&self.tables, sheet, ax)?;
            // Calculated-column and totals formulas hold cell references too.
            let mut moved = new.clone().unwrap_or_else(|| self.tables.clone());
            adjust_table_refs(&mut moved, &self.tables, &names, sheet, &edit);
            if new.is_some() || moved != self.tables {
                new = Some(moved);
            }
            new.map(|new| (self.tables.clone(), new))
        };
        let src_formulas = self.source_formulas(&sheets, &snaps, false)?;
        let mut budget = MAX_CELL_OP;
        let mut deltas = Vec::new();
        let range_names = self.shared.range_names();
        for ((s, (data, blocks)), srcf) in sheets.iter().zip(&snaps).zip(&src_formulas) {
            let job = SheetJob {
                id: s.id,
                target: sheet,
                data,
                blocks,
                src_formulas: srcf,
                edit: &edit,
                ax,
                sheet_op: false,
                names: &names,
                range_names: &range_names,
            };
            if let Some(d) = job.run(&mut budget)? {
                deltas.push(d);
            }
        }
        let defined =
            rewrite_names(&self.names, &names, sheet, &edit).map(|new| (self.names.clone(), new));
        let sheet_name = names.get(sheet.0 as usize).cloned().unwrap_or_default();
        let charts = self
            .charts
            .after_edit(sheet, &sheet_name, ax)
            .map(|after| (self.charts.clone(), after));
        let head = self.header_rows_of_sheet(sheet);
        let pivots = self
            .pivots
            .after_edit(sheet, &sheet_name, ax, head)
            .map(|after| (self.pivots.clone(), after));
        let cmd = Command::Structure(Arc::new(StructureChange {
            sheets: deltas,
            names: defined,
            tables,
            charts,
            pivots,
        }));
        let before = self.tables.clone();
        self.apply(&cmd, true);
        self.after_apply(&cmd, true);
        let mut cmds = vec![cmd];
        if ax.rows && ax.insert {
            cmds.extend(self.fill_inserted_table_rows(sheet, &before, ax.at, ax.n));
        }
        let cmd = if cmds.len() == 1 {
            cmds.remove(0)
        } else {
            Command::Group(cmds)
        };
        self.record(cmd);
        Ok(())
    }

    /// The formulas rewritten for an edit of sheet `target` itself; `edit_for` says what the edit
    /// is for the formulas of a sheet.
    pub(crate) fn sheet_op_deltas<'e>(
        &self,
        target: SheetId,
        names: &[String],
        edit_for: impl Fn(SheetId) -> &'e RefEdit,
    ) -> Result<Vec<SheetDelta>, DocError> {
        let sheets = self.shared.sheet_list();
        let mut snaps: Vec<(Arc<LogicalTable>, Vec<Block>)> = Vec::with_capacity(sheets.len());
        for s in &sheets {
            let st = s.state.read().map_err(|_| poisoned())?;
            snaps.push((st.data.clone(), st.blocks.clone()));
        }
        let src_formulas = self.source_formulas(&sheets, &snaps, true)?;
        let mut budget = MAX_CELL_OP;
        let mut deltas = Vec::new();
        let range_names = self.shared.range_names();
        for ((s, (data, blocks)), srcf) in sheets.iter().zip(&snaps).zip(&src_formulas) {
            let job = SheetJob {
                id: s.id,
                target,
                data,
                blocks,
                src_formulas: srcf,
                edit: edit_for(s.id),
                ax: AxisEdit {
                    rows: true,
                    insert: true,
                    at: 0,
                    n: 0,
                },
                sheet_op: true,
                names,
                range_names: &range_names,
            };
            deltas.extend(job.run(&mut budget)?);
        }
        Ok(deltas)
    }

    /// The cells and formula blocks for a copy of sheet `sheet`, its formulas rewritten for
    /// `edit` (a `RefEdit::CopySheet`). It shares the source, and the edits too unless some
    /// formula had to be rewritten.
    pub(crate) fn copied_cells(
        &self,
        sheet: &Arc<Sheet>,
        names: &[String],
        edit: &RefEdit,
    ) -> Result<(Arc<LogicalTable>, Vec<Block>), DocError> {
        let (data, blocks) = {
            let st = sheet.state.read().map_err(|_| poisoned())?;
            (st.data.clone(), st.blocks.clone())
        };
        let snap = [(data, blocks)];
        let srcf = self.source_formulas(std::slice::from_ref(sheet), &snap, true)?;
        let [(data, blocks)] = snap;
        let delta = SheetJob {
            id: sheet.id,
            target: sheet.id,
            data: &data,
            blocks: &blocks,
            src_formulas: srcf.first().map_or(&[], |c| c.as_slice()),
            edit,
            ax: AxisEdit {
                rows: true,
                insert: true,
                at: 0,
                n: 0,
            },
            sheet_op: true,
            names,
            range_names: &self.shared.range_names(),
        }
        .run(&mut MAX_CELL_OP.clone())?;
        let Some(d) = delta else {
            return Ok((data, blocks));
        };
        let mut o = (*data.overlay).clone();
        apply_delta(&mut o, &d, true);
        let data = LogicalTable::new(data.src.clone(), Arc::new(o), data.append_base);
        Ok((Arc::new(data), d.blocks.1))
    }

    /// Follows an edit of table header cells (`cmd`, just applied): when the header row of a
    /// table now names its columns differently (see `vg_core::ListObject::header_names`),
    /// the columns are renamed, as Excel does. A typed name another column has gets a number
    /// (`Price2`), as does a name another column has or had in this session (even one it
    /// gives up in the same edit), and an emptied header cell names its column `ColumnN`;
    /// the cell then shows that name. A formula typed into a header cell is replaced by its
    /// result as static text, as in Excel (an empty result by the formula's text). Only
    /// changes of what a cell holds count, not of its format. Returns the applied change (recorded with `cmd` as one undo step), None
    /// when no column name changes.
    ///
    /// Only the tables change: a renamed column keeps its old names as aliases, so formulas
    /// written with them still mean it (the engine resolves them; nothing is recalculated)
    /// and they are rewritten when shown or saved (`shared::TableText`). This costs nothing
    /// per formula and needs no formula scan.
    pub(crate) fn header_followup(&mut self, cmd: &Command) -> Option<Command> {
        if self.tables.is_empty() {
            return None;
        }
        let mut touched: Vec<(SheetId, CellRange)> = Vec::new();
        touched_ranges(cmd, &mut touched);
        let mut new_tables = self.tables.clone();
        let mut changed = false;
        // Header cells to show their column's name: (sheet, cell, name).
        let mut shown: Vec<(SheetId, Key, String)> = Vec::new();
        for t in new_tables.iter_mut().filter(|t| t.header_rows > 0) {
            let header = CellRange {
                r1: t.range.r0,
                ..t.range
            };
            let hits: Vec<CellRange> = touched
                .iter()
                .filter(|(s, _)| *s == t.sheet)
                .filter_map(|(_, r)| {
                    let x = CellRange {
                        r0: r.r0.max(header.r0),
                        c0: r.c0.max(header.c0),
                        r1: r.r1.min(header.r1),
                        c1: r.c1.min(header.c1),
                    };
                    (x.r0 <= x.r1 && x.c0 <= x.c1).then_some(x)
                })
                .collect();
            if hits.is_empty() {
                continue;
            }
            let Some(sh) = self.shared.sheet(t.sheet) else {
                continue;
            };
            let data = sh.data();
            let n = t.columns.len() as Col;
            let cell = |i: Col| CellRef {
                row: t.range.r0,
                col: t.range.c0 + i,
            };
            let edited: Vec<bool> = (0..n)
                .map(|i| hits.iter().any(|r| r.contains(cell(i))))
                .collect();
            // A formula typed into a header cell becomes its result as static text, as in
            // Excel (evaluated once, here); an empty result keeps the formula's text.
            let typed_formula = |i: Col| {
                let at = cell(i);
                data.edit(at.row, at.col)
                    .filter(|e| e.formula && edited[i as usize])
                    .map(|e| e.input[1..].to_string())
            };
            let mut formulas = vec![false; n as usize];
            let texts: Vec<Option<String>> = (0..n)
                .map(|i| {
                    let at = cell(i);
                    let value = match typed_formula(i) {
                        Some(f) => {
                            formulas[i as usize] = true;
                            let v = match self.shared.calc.lock() {
                                Ok(mut calc) => {
                                    let p = self.shared.provider();
                                    calc.f.ensure(&p, t.sheet, at)
                                }
                                Err(_) => Value::Empty,
                            };
                            match v {
                                Value::Empty => Value::Text(f.as_str().into()),
                                Value::Text(s) if s.is_empty() => Value::Text(f.as_str().into()),
                                Value::Error(e) => Value::Text(e.as_str().into()),
                                v => v,
                            }
                        }
                        None => data.value(at.row, at.col),
                    };
                    match value {
                        Value::Text(s) if !s.is_empty() => Some(s.to_string()),
                        Value::Number(x) => Some(vg_core::header_number_text(x)),
                        Value::Bool(b) => Some((if b { "TRUE" } else { "FALSE" }).to_string()),
                        _ => None,
                    }
                })
                .collect();
            let names = t.header_names(&texts, &edited);
            for (i, (c, name)) in t.columns.iter_mut().zip(names).enumerate() {
                if edited[i] && (formulas[i] || texts[i].as_deref() != Some(name.as_str())) {
                    let at = cell(i as Col);
                    shown.push((t.sheet, (at.row, at.col), name.clone()));
                }
                if c.name != name {
                    let old = std::mem::replace(&mut c.name, name);
                    if !c.aliases.iter().any(|a| a.eq_ignore_ascii_case(&old)) {
                        c.aliases.push(old);
                    }
                    changed = true;
                }
            }
            // A name a column has now means that column only.
            let current: FxHashSet<String> =
                t.columns.iter().map(|c| c.name.to_uppercase()).collect();
            for c in &mut t.columns {
                c.aliases.retain(|a| !current.contains(&a.to_uppercase()));
            }
            t.removed_columns
                .retain(|r| !current.contains(&r.to_uppercase()));
        }
        if !changed && shown.is_empty() {
            return None;
        }
        let mut cmds = Vec::new();
        for sheet in shown
            .iter()
            .map(|x| x.0)
            .collect::<std::collections::BTreeSet<_>>()
        {
            let data = self.shared.sheet(sheet)?.data();
            let changes = shown
                .iter()
                .filter(|x| x.0 == sheet)
                .map(|(_, k, name)| {
                    let plain = matches!(
                        self.shared.backend.parse_entry(name, self.shared.date_system()),
                        vg_numfmt::Entry::Text(ref t) if t == name
                    );
                    let fmt = data.overlay.fmt.get(k).cloned();
                    crate::undo::Change {
                        key: *k,
                        old: data.edit(k.0, k.1).cloned(),
                        new: Some(CellEdit {
                            input: if plain {
                                name.as_str().into()
                            } else {
                                format!("'{name}").into()
                            },
                            value: Value::Text(name.as_str().into()),
                            formula: false,
                            array: None,
                        }),
                        old_fmt: fmt.clone(),
                        new_fmt: fmt,
                    }
                })
                .collect();
            cmds.push(Command::Cells {
                sheet,
                changes,
                appended: (data.overlay.appended, data.overlay.appended),
            });
        }
        if changed {
            cmds.push(Command::Structure(Arc::new(StructureChange {
                sheets: Vec::new(),
                names: None,
                tables: Some((self.tables.clone(), new_tables)),
                charts: None,
                pivots: None,
            })));
        }
        let change = Command::Group(cmds);
        self.apply(&change, true);
        self.after_apply(&change, true);
        Some(change)
    }

    /// Document-level follow-up of applying `cmd` (do, undo or redo): structural edits swap the
    /// defined names and the Excel tables, cancel jobs whose results are in the old coordinates
    /// (running or finished but not yet delivered) and clear the sort/filter of the edited
    /// sheet.
    pub(crate) fn after_apply(&mut self, cmd: &Command, forward: bool) {
        match cmd {
            Command::Group(v) => {
                for c in v {
                    self.after_apply(c, forward);
                }
            }
            Command::Charts(ch) => {
                self.chart_edits += 1;
                let set = if forward { &ch.1 } else { &ch.0 };
                self.set_charts(set);
            }
            Command::Pivots(ch) => {
                let set = if forward { &ch.1 } else { &ch.0 };
                self.set_pivots(set);
            }
            Command::Sheets(ch) => self.after_sheets(ch, forward),
            Command::Structure(ch) => {
                if let Some((before, after)) = &ch.names {
                    let names = if forward { after } else { before };
                    // Formulas using names are recalculated against the moved definitions
                    // (nothing to do when the edit left every definition as it was).
                    if *names != self.names {
                        self.names = names.clone();
                        self.shared.set_range_names(&self.names);
                        if let Ok(mut calc) = self.shared.calc.lock() {
                            calc.f.set_names(&self.names);
                        }
                        self.recalc.kick();
                    }
                }
                if let Some((before, after)) = &ch.charts {
                    self.set_charts(if forward { after } else { before });
                }
                if let Some((before, after)) = &ch.pivots {
                    self.set_pivots(if forward { after } else { before });
                }
                if let Some((before, after)) = &ch.tables {
                    // The engine already has them (`apply_change`).
                    self.tables = if forward { after } else { before }.clone();
                    self.tables_changed();
                    self.recalc.kick();
                }
                // Only moved cells make results in document coordinates stale (renaming a
                // table column moves nothing).
                if ch.sheets.iter().all(|d| d.shift.is_none()) {
                    return;
                }
                for k in COORD_JOBS {
                    self.supersede(k);
                }
                for j in &mut self.jobs {
                    if COORD_JOBS.contains(&j.kind) {
                        j.work = Work::Ready(JobResult::Cancelled);
                    }
                }
                for d in ch.sheets.iter().filter(|d| d.shift.is_some()) {
                    let has_view = self
                        .views
                        .get(d.sheet.0 as usize)
                        .is_some_and(|v| !v.is_empty())
                        || self.jobs.iter().any(|j| j.kind == Kind::View(d.sheet));
                    if has_view {
                        self.clear_view(d.sheet);
                    }
                }
            }
            _ => {}
        }
    }

    /// Starts the background formula scan of every sheet whose source may store formulas and
    /// has none yet (cheap when there is nothing to do; called from `poll`).
    pub(crate) fn start_formula_scans(&self) {
        if matches!(self.kind, SourceKind::Csv { .. }) {
            return;
        }
        for sh in self.shared.sheet_list() {
            let src = sh.data().src.clone();
            let info = src.info();
            if !info.done {
                continue;
            }
            let Ok(mut state) = sh.src_formulas.lock() else {
                continue;
            };
            if state.as_ref().is_some_and(|s| same_src(s.src(), &src)) {
                continue;
            }
            let cells = info.rows.saturating_mul(info.cols as u64);
            let done = Arc::new(AtomicU64::new(0));
            *state = Some(FormulaScan::Running {
                src: Arc::downgrade(&src),
                done: done.clone(),
                total: cells,
            });
            let weak = Arc::downgrade(&sh);
            let epoch = self.shared.calc_epoch.load(Ordering::Acquire);
            let spawned = std::thread::Builder::new()
                .name("vg-formula-scan".into())
                .spawn(move || scan_thread(weak, src, done, cells, epoch));
            if spawned.is_err() {
                *state = None;
            }
        }
    }

    /// True once the formulas stored in the workbook's sources (XLSX) are known and registered
    /// with the formula engine, so editing a cell recalculates the stored formulas that depend
    /// on it (until then every formula shows its cached value; edits made meanwhile are
    /// applied to them when registration completes). Always true for CSV and new documents.
    /// Registration starts from [`Document::poll`] once a sheet has finished loading.
    pub fn source_formulas_ready(&self) -> bool {
        if matches!(self.kind, SourceKind::Csv { .. } | SourceKind::New) {
            return true;
        }
        self.shared.sheet_list().iter().all(|sh| {
            let src = sh.data().src.clone();
            if !src.info().done {
                return false;
            }
            sh.src_formulas.lock().is_ok_and(|st| {
                matches!(
                    st.as_ref(),
                    Some(FormulaScan::Done { src: w, .. } | FormulaScan::TooLarge { src: w, .. })
                        if same_src(w, &src)
                )
            })
        })
    }

    /// Formulas stored in the workbook that this version cannot calculate (undefined or
    /// circular names, unknown tables, functions it does not implement, external
    /// references): they keep showing the values saved in the file and are not recalculated
    /// when their inputs change. One message per sheet and reason, e.g. "Sheet1: 3 formulas
    /// use unsupported functions ...". Known once [`Document::source_formulas_ready`] (empty
    /// before).
    pub fn formulas_not_recalculated(&self) -> Vec<String> {
        let mut out = Vec::new();
        for sh in self.shared.live_sheets() {
            let i = sh.id.0 as usize;
            let src = sh.data().src.clone();
            let Ok(st) = sh.src_formulas.lock() else {
                continue;
            };
            let skipped = match st.as_ref() {
                Some(
                    FormulaScan::Done {
                        src: w, skipped, ..
                    }
                    | FormulaScan::TooLarge {
                        src: w, skipped, ..
                    },
                ) if same_src(w, &src) => skipped,
                _ => continue,
            };
            let name = self.meta.get(i).map_or("", |m| m.name.as_str());
            for &(why, n) in skipped.counts() {
                let what = if n == 1 {
                    "formula uses"
                } else {
                    "formulas use"
                };
                out.push(format!(
                    "{name}: {n} {what} {} and keep{} the value saved in the file (not \
                     recalculated)",
                    why.describe(),
                    if n == 1 { "s" } else { "" }
                ));
            }
        }
        out
    }

    /// Source cells holding formulas (SOURCE coordinates) of every sheet, from the background
    /// scans (waiting up to [`SCAN_WAIT`] for running ones). `sheet_op`: for an edit of sheets,
    /// which moves no cell and so does with the formulas of a sheet of any size.
    fn source_formulas(
        &self,
        sheets: &[Arc<Sheet>],
        snaps: &[(Arc<LogicalTable>, Vec<Block>)],
        sheet_op: bool,
    ) -> Result<Vec<SourceCells>, DocError> {
        let what = if sheet_op {
            "sheets can be renamed, moved, duplicated or deleted"
        } else {
            "rows and columns can be inserted or deleted"
        };
        if matches!(self.kind, SourceKind::Csv { .. }) {
            return Ok(vec![Arc::default(); sheets.len()]);
        }
        let deadline = Instant::now() + SCAN_WAIT;
        loop {
            self.start_formula_scans();
            let mut out = Vec::with_capacity(sheets.len());
            for (sh, (data, _)) in sheets.iter().zip(snaps) {
                let src = &data.src;
                if !src.info().done {
                    return Err(DocError::Unsupported(format!(
                        "{what} once the workbook has finished loading"
                    )));
                }
                let state = sh.src_formulas.lock().map_err(|_| poisoned())?;
                match state.as_ref() {
                    Some(FormulaScan::Done { src: w, cells, .. }) if same_src(w, src) => {
                        out.push(cells.clone())
                    }
                    Some(FormulaScan::TooLarge {
                        src: w,
                        registered: Some(cells),
                        ..
                    }) if sheet_op && same_src(w, src) => out.push(cells.clone()),
                    Some(FormulaScan::TooLarge { src: w, cells, .. }) if same_src(w, src) => {
                        return Err(DocError::Unsupported(format!(
                            "a sheet of this workbook has {cells} cells; {what} in workbooks whose sheets have up to \
                             {MAX_FORMULA_SCAN} cells (save as CSV to lift the limit)"
                        )));
                    }
                    _ => break,
                }
            }
            if out.len() == sheets.len() {
                return Ok(out);
            }
            if Instant::now() >= deadline {
                return Err(DocError::Unsupported(
                    "still analysing the formulas in this workbook; try again in a moment".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

// ------------------------------------------------------------------ source formula scan

/// Source cells (SOURCE coordinates) that store a formula.
pub type SourceCells = Arc<Vec<(Row, Col)>>;

/// State of the background scan of one sheet's source for stored formulas. Every state names
/// the source it is about by a weak pointer, so it never keeps a released (unmapped) file
/// alive and a replaced source is scanned again.
#[derive(Clone)]
pub enum FormulaScan {
    Running {
        src: Weak<dyn TableSource>,
        /// Cells probed so far (progress).
        done: Arc<AtomicU64>,
        total: u64,
    },
    /// Source cells (SOURCE coordinates) that store a formula.
    Done {
        src: Weak<dyn TableSource>,
        cells: SourceCells,
        /// Formulas left unregistered (the engine cannot calculate them).
        skipped: Skipped,
    },
    /// More than [`MAX_FORMULA_SCAN`] cells: not scanned for structural edits. The formulas
    /// were still registered with the engine when the source could enumerate them cheaply
    /// (`registered`, SOURCE coordinates).
    TooLarge {
        src: Weak<dyn TableSource>,
        cells: u64,
        registered: Option<SourceCells>,
        /// Formulas left unregistered (the engine cannot calculate them).
        skipped: Skipped,
    },
}

impl FormulaScan {
    fn src(&self) -> &Weak<dyn TableSource> {
        match self {
            FormulaScan::Running { src, .. }
            | FormulaScan::Done { src, .. }
            | FormulaScan::TooLarge { src, .. } => src,
        }
    }

    /// Fraction of the scan done (1.0 when finished).
    pub fn progress(&self) -> f32 {
        match self {
            FormulaScan::Running { done, total, .. } => {
                (done.load(Ordering::Relaxed) as f32 / (*total).max(1) as f32).min(1.0)
            }
            _ => 1.0,
        }
    }
}

fn same_src(w: &Weak<dyn TableSource>, src: &Arc<dyn TableSource>) -> bool {
    std::ptr::addr_eq(w.as_ptr(), Arc::as_ptr(src))
}

/// Body of the scan thread: stops as soon as the sheet no longer shows `src` (closed, saved
/// over, released before a replace). Once the formulas are known they are registered with
/// the formula engine (`crate::source::register`) before the scan reports `Done`, so a
/// structural edit (which waits for `Done`) always finds them registered.
/// Scans (and registers with the engine of epoch `epoch`, see `DocShared::calc_epoch`) the
/// formulas of `src`.
fn scan_thread(
    sheet: Weak<Sheet>,
    src: Arc<dyn TableSource>,
    done: Arc<AtomicU64>,
    cells: u64,
    epoch: u64,
) {
    let alive = || {
        sheet
            .upgrade()
            .is_some_and(|s| std::ptr::addr_eq(Arc::as_ptr(&s.data().src), Arc::as_ptr(&src)))
    };
    let too_large = cells > MAX_FORMULA_SCAN;
    let found = scan_source_formulas(&*src, &alive, &done, too_large);
    let Some(sh) = sheet.upgrade() else { return };
    let (registered, skipped) = match (&found, sh.doc.upgrade()) {
        (Some(list), Some(doc)) => crate::source::register(&doc, &sh, &src, list, epoch),
        _ => (false, Skipped::default()),
    };
    let Ok(mut state) = sh.src_formulas.lock() else {
        return;
    };
    let ours =
        matches!(state.as_ref(), Some(FormulaScan::Running { src: w, .. }) if same_src(w, &src));
    if !ours {
        return;
    }
    let positions =
        found.map(|list| Arc::new(list.iter().map(|f| (f.row, f.col)).collect::<Vec<_>>()));
    *state = match (too_large, positions) {
        (true, p) => Some(FormulaScan::TooLarge {
            src: Arc::downgrade(&src),
            cells,
            registered: p.filter(|_| registered),
            skipped,
        }),
        (false, Some(cells)) => Some(FormulaScan::Done {
            src: Arc::downgrade(&src),
            cells,
            skipped,
        }),
        (false, None) => None,
    };
}

/// Formulas stored in the source (SOURCE coordinates, row-major), or None when `alive`
/// turned false (or, for a source larger than [`MAX_FORMULA_SCAN`] cells, when it cannot
/// enumerate them cheaply).
///
/// Asks the source to enumerate its formulas (O(formulas)); a source that cannot
/// (`for_each_formula` returns None) or fails is probed cell by cell instead.
fn scan_source_formulas(
    src: &dyn TableSource,
    alive: &dyn Fn() -> bool,
    done: &AtomicU64,
    too_large: bool,
) -> Option<Vec<SrcFormula>> {
    if !alive() {
        return None;
    }
    let cancel = Cancel::new();
    let mut out = Vec::new();
    let mut gone = false;
    let r = src.for_each_formula(&cancel, &mut |row, col, text| {
        out.push(SrcFormula {
            row,
            col,
            text: text.into(),
        });
        if out.len() % 1024 == 0 && !alive() {
            gone = true;
            cancel.cancel();
        }
    });
    match r {
        Some(Ok(())) if !gone => Some(out),
        Some(_) if gone || !alive() => None,
        _ if too_large => None,
        // Cannot enumerate (or failed): probe.
        _ => probe_source_formulas(src, alive, done),
    }
}

/// Formulas stored in the source (SOURCE coordinates), or None when `alive` turned false.
///
/// Probes every cell, O(rows x cols): the fallback for sources without `for_each_formula`.
fn probe_source_formulas(
    src: &dyn TableSource,
    alive: &dyn Fn() -> bool,
    done: &AtomicU64,
) -> Option<Vec<SrcFormula>> {
    let info = src.info();
    let mut out = Vec::new();
    for r in 0..info.rows {
        if r % 1024 == 0 {
            if !alive() {
                return None;
            }
            done.store(r * info.cols as u64, Ordering::Relaxed);
        }
        for c in 0..info.cols {
            if let Some(text) = src.formula(r, c) {
                out.push(SrcFormula {
                    row: r,
                    col: c,
                    text: text.into(),
                });
            }
        }
    }
    Some(out)
}

/// True when formula text might refer to sheet `name` (`name!`, `'name'!`, or as the last
/// sheet of a 3D prefix: `First:name!`, `'First:name'!`; ignoring case). A cheap filter: a
/// false positive only costs a parse.
fn mentions_sheet(text: &str, name: &str) -> bool {
    if !text.contains('!') {
        return false;
    }
    let t = text.to_lowercase();
    let n = name.to_lowercase();
    let q = n.replace('\'', "''");
    t.contains(&format!("{n}!")) || t.contains(&format!("{q}'!"))
}

/// True when `name` might be the first sheet of a 3D prefix in formula text (`name:Last!`,
/// `'name:Last'!`), as [`mentions_sheet`].
fn starts_span(text: &str, name: &str) -> bool {
    if !text.contains('!') || !text.contains(':') {
        return false;
    }
    let t = text.to_lowercase();
    let n = name.to_lowercase();
    t.contains(&format!("{n}:")) || t.contains(&format!("{}:", n.replace('\'', "''")))
}

// ------------------------------------------------------------------ the edit and its delta

/// A row or column edit along one axis.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AxisEdit {
    pub rows: bool,
    pub insert: bool,
    pub at: u64,
    pub n: u64,
}

impl AxisEdit {
    /// The cells whose contents move (or go): every row (column) from the edit on.
    fn band(self) -> CellRange {
        if self.rows {
            CellRange {
                r0: self.at.min(vg_formula::MAX_ROW),
                c0: 0,
                r1: vg_formula::MAX_ROW,
                c1: vg_formula::MAX_COL as Col,
            }
        } else {
            CellRange {
                r0: 0,
                c0: self.at.min(vg_formula::MAX_COL) as Col,
                r1: vg_formula::MAX_ROW,
                c1: vg_formula::MAX_COL as Col,
            }
        }
    }

    fn of(e: &RefEdit) -> Option<AxisEdit> {
        let (rows, insert, at, n) = match *e {
            RefEdit::InsertRows { at, n } => (true, true, at, n),
            RefEdit::DeleteRows { at, n } => (true, false, at, n),
            RefEdit::InsertCols { at, n } => (false, true, at as u64, n as u64),
            RefEdit::DeleteCols { at, n } => (false, false, at as u64, n as u64),
            _ => return None,
        };
        Some(AxisEdit {
            rows,
            insert,
            at,
            n,
        })
    }

    /// The edit that undoes this one's re-keying.
    fn inverse(self) -> AxisEdit {
        AxisEdit {
            insert: !self.insert,
            ..self
        }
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

    /// New index of `i` along the edited axis (None = deleted, or pushed off the sheet).
    fn index(&self, i: u64) -> Option<u64> {
        let j = if i < self.at {
            i
        } else if self.insert {
            i.checked_add(self.n)?
        } else if i - self.at < self.n {
            return None;
        } else {
            i - self.n
        };
        (j <= self.max()).then_some(j)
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

/// What a structural edit did to one sheet, enough to apply it again or invert it exactly.
#[derive(Clone, Debug, PartialEq)]
pub struct SheetDelta {
    pub sheet: SheetId,
    /// The axis edit when this is the edited sheet (re-keys everything); None for sheets whose
    /// formulas were only rewritten.
    pub shift: Option<AxisEdit>,
    /// (before, after).
    pub rows_map: (Option<Arc<AxisMap>>, Option<Arc<AxisMap>>),
    pub cols_map: (Option<Arc<AxisMap>>, Option<Arc<AxisMap>>),
    /// `Overlay::file_rows` (before, after).
    pub file_rows: (Option<Arc<AxisMap>>, Option<Arc<AxisMap>>),
    pub appended: (u64, u64),
    pub append_base: (Option<Row>, Option<Row>),
    /// Entries the re-keying dropped (deleted, or pushed off the sheet), at their OLD keys.
    pub removed_cells: Vec<(Key, CellEdit)>,
    pub removed_fmt: Vec<(Key, Arc<str>)>,
    pub removed_col_fmt: Vec<(Col, Arc<str>)>,
    /// The style layer (cell/row/column formats, merged ranges) before and after, for the
    /// edited sheet (shared, so this costs no copy when the layer is empty).
    pub style: Option<(Arc<StyleLayer>, Arc<StyleLayer>)>,
    /// Formula cells rewritten or created, at their NEW keys: (key, before, after).
    pub cells: Vec<(Key, Option<CellEdit>, CellEdit)>,
    /// Formula blocks (before, after).
    pub blocks: (Vec<Block>, Vec<Block>),
}

/// A structural edit: one delta per sheet it touched, plus the defined names it rewrote.
#[derive(Debug)]
pub struct StructureChange {
    pub sheets: Vec<SheetDelta>,
    /// Workbook defined names (before, after) when any of them was rewritten.
    pub names: Option<(Vec<DefinedName>, Vec<DefinedName>)>,
    /// Excel tables (before, after) when the edit moved, resized or removed any of them.
    pub tables: Option<(Vec<ListObject>, Vec<ListObject>)>,
    /// Charts (before, after) when the edit moved, resized or removed any of them.
    pub(crate) charts: Option<(crate::charts::ChartSet, crate::charts::ChartSet)>,
    /// Pivot tables (before, after) when the edit moved or removed any of them.
    pub(crate) pivots: Option<(crate::pivots::PivotSet, crate::pivots::PivotSet)>,
}

impl PartialEq for StructureChange {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

/// The style layer after edit `ax`: formats follow their rows and columns (those of deleted
/// ones go), merged ranges grow, shrink, move or vanish with the rows and columns they cover.
fn shift_style(l: &StyleLayer, data: &LogicalTable, ax: AxisEdit) -> StyleLayer {
    let mut n = l.clone();
    // Merges still read from the source (its coordinates are the logical ones until now).
    let merges = match &l.merges {
        Some(m) => m.clone(),
        None => data.merges(),
    };
    rekey(&mut n.cells, ax);
    if ax.rows {
        n.rows = std::mem::take(&mut n.rows)
            .into_iter()
            .filter_map(|(r, v)| ax.index(r).map(|r| (r, v)))
            .collect();
    } else {
        rekey_cols(&mut n.cols, ax);
    }
    // No merges before and none after: the layer keeps reading the (empty) source's.
    if l.merges.is_some() || !merges.is_empty() {
        let moved: Vec<CellRange> = merges
            .as_slice()
            .iter()
            .filter_map(|m| shift_range(*m, ax))
            .collect();
        n.merges = Some(Arc::new(crate::overlay::MergeSet::new(moved)));
    }
    n
}

/// A merged range after edit `ax`; None when it no longer spans two cells.
fn shift_range(m: CellRange, ax: AxisEdit) -> Option<CellRange> {
    let (lo, hi) = if ax.rows {
        (m.r0, m.r1)
    } else {
        (m.c0 as u64, m.c1 as u64)
    };
    let (nlo, nhi) = if ax.insert {
        if lo >= ax.at {
            (lo + ax.n, hi + ax.n)
        } else if hi >= ax.at {
            // Rows inserted inside the range extend it.
            (lo, hi + ax.n)
        } else {
            (lo, hi)
        }
    } else {
        let end = ax.at + ax.n; // first index after the deleted block
        let map = |i: u64, is_hi: bool| -> Option<u64> {
            if i < ax.at {
                Some(i)
            } else if i >= end {
                Some(i - ax.n)
            } else if is_hi {
                ax.at.checked_sub(1)
            } else {
                Some(ax.at)
            }
        };
        let a = map(lo, false)?;
        let b = map(hi, true)?;
        if a > b || (lo >= ax.at && hi < end) {
            return None;
        }
        (a, b)
    };
    if nhi > ax.max() {
        return None;
    }
    let mut out = m;
    if ax.rows {
        out.r0 = nlo;
        out.r1 = nhi;
    } else {
        out.c0 = nlo as Col;
        out.c1 = nhi as Col;
    }
    let single = out.r0 == out.r1 && out.c0 == out.c1;
    (!single).then_some(out)
}

fn rekey<V>(m: &mut FxHashMap<Key, V>, ax: AxisEdit) {
    *m = std::mem::take(m)
        .into_iter()
        .filter_map(|(k, v)| ax.key(k).map(|k| (k, v)))
        .collect();
}

fn rekey_cols<V>(m: &mut FxHashMap<Col, V>, ax: AxisEdit) {
    *m = std::mem::take(m)
        .into_iter()
        .filter_map(|(c, v)| ax.index(c as u64).map(|c| (c as Col, v)))
        .collect();
}

/// Applies (or inverts) a delta to a sheet's overlay.
fn apply_delta(o: &mut Overlay, d: &SheetDelta, forward: bool) {
    if forward {
        if let Some(ax) = d.shift {
            rekey(&mut o.cells, ax);
            rekey(&mut o.fmt, ax);
            if !ax.rows {
                rekey_cols(&mut o.col_fmt, ax);
            }
        }
        if let Some((_, after)) = &d.style {
            o.style = after.clone();
        }
        for (k, _, new) in &d.cells {
            o.cells.insert(*k, new.clone());
        }
    } else {
        for (k, old, _) in &d.cells {
            match old {
                Some(e) => o.cells.insert(*k, e.clone()),
                None => o.cells.remove(k),
            };
        }
        // Their content changed: no value computed for what they held may show (keys and
        // the calculated values are both still in the edited coordinates here).
        o.forget_calc(d.cells.iter().map(|c| c.0));
        if let Some(ax) = d.shift {
            let inv = ax.inverse();
            rekey(&mut o.cells, inv);
            rekey(&mut o.fmt, inv);
            if !ax.rows {
                rekey_cols(&mut o.col_fmt, inv);
            }
            o.cells.extend(d.removed_cells.iter().cloned());
            o.fmt.extend(d.removed_fmt.iter().cloned());
            o.col_fmt.extend(d.removed_col_fmt.iter().cloned());
        }
        if let Some((before, _)) = &d.style {
            o.style = before.clone();
        }
    }
    let pick = |p: &(Option<Arc<AxisMap>>, Option<Arc<AxisMap>>)| {
        if forward {
            p.1.clone()
        } else {
            p.0.clone()
        }
    };
    o.rows_map = pick(&d.rows_map);
    o.cols_map = pick(&d.cols_map);
    o.file_rows = pick(&d.file_rows);
    if d.shift.is_some() {
        o.structural = if forward {
            o.structural.saturating_add(1)
        } else {
            o.structural.saturating_sub(1)
        };
    }
    o.appended = if forward { d.appended.1 } else { d.appended.0 };
    // Spill cells are derived and keyed by the old coordinates: drop them; the recalculation
    // that follows rebuilds them. Recalculated source values move with their cells, and the
    // cells of source arrays stay masked (in their new coordinates) so no array is ever
    // blocked by its own cached cells in between.
    if d.shift.is_some() || d.rows_map.0 != d.rows_map.1 || d.cols_map.0 != d.cols_map.1 {
        let mut calc = o.spill.calc.clone();
        if let Some(ax) = d.shift {
            rekey(
                Arc::make_mut(&mut calc),
                if forward { ax } else { ax.inverse() },
            );
        }
        let masked = Arc::new(o.masked_keys());
        o.spill = Arc::new(crate::overlay::SpillCells::stale().with_source(
            FxHashSet::default(),
            calc,
            masked,
        ));
    }
    if forward {
        // The rewritten cells (keys in the new coordinates, like the values now).
        o.forget_calc(d.cells.iter().map(|c| c.0));
    }
}

fn single(k: Key) -> CellRange {
    CellRange {
        r0: k.0,
        c0: k.1,
        r1: k.0,
        c1: k.1,
    }
}

/// Applies a structural edit forwards (do/redo) or backwards (undo) and re-syncs the engine.
pub(crate) fn apply_change(doc: &DocShared, ch: &StructureChange, forward: bool) {
    {
        // Lock order: calc before sheet state.
        let Ok(mut calc) = doc.calc.lock() else {
            return;
        };
        if let Some((before, after)) = &ch.tables {
            // Before re-registering the moved formulas: structured references resolve against
            // the new table ranges (the document's copy is swapped in `Document::after_apply`).
            calc.f.set_tables(if forward { after } else { before });
        }
        for d in &ch.sheets {
            let Some(sh) = doc.sheet(d.sheet) else {
                continue;
            };
            let Ok(mut st) = sh.state.write() else {
                continue;
            };
            let old_data = st.data.clone();
            let mut o = (*st.data.overlay).clone();
            apply_delta(&mut o, d, forward);
            let base = if forward {
                d.append_base.1
            } else {
                d.append_base.0
            };
            st.data = Arc::new(LogicalTable::new(st.data.src.clone(), Arc::new(o), base));
            st.blocks = if forward { &d.blocks.1 } else { &d.blocks.0 }.clone();
            if d.shift.is_some() {
                // A view over the other coordinates is meaningless (the document clears the
                // sheet's sort/filter in `Document::after_apply`).
                st.view = None;
            }
            if d.shift.is_some() || d.blocks.0 != d.blocks.1 {
                let data = st.data.clone();
                let blocks = st.blocks.clone();
                drop(st);
                let src_cells = crate::source::scanned(&sh);
                resync(
                    &mut calc,
                    doc,
                    d.sheet,
                    Some(&old_data),
                    &data,
                    &blocks,
                    src_cells.as_deref().map(|v| v.as_slice()),
                );
                if let Some(ax) = d.shift {
                    // Formulas whose text did not change but that read a range whose contents
                    // moved (a whole column or row, a range ending past the edit), here or on
                    // another sheet, were registered with their old results: recalculate them.
                    calc.f.mark_range_readers_changed(d.sheet, ax.band());
                }
                continue;
            }
            for (k, old, new) in &d.cells {
                let at = CellRef { row: k.0, col: k.1 };
                match if forward { Some(new) } else { old.as_ref() } {
                    Some(e) if e.formula => {
                        if crate::undo::register_edit(&mut calc, d.sheet, at, e) {
                            calc.any = true;
                        }
                    }
                    target => {
                        calc.f.clear(d.sheet, single(*k));
                        calc.f.mark_changed(d.sheet, at);
                        if target.is_none() {
                            // A rewritten source formula is undone: the source's shows again.
                            crate::source::restore(
                                doc, &mut calc, d.sheet, &st.data, &st.blocks, *k,
                            );
                        }
                    }
                }
            }
        }
    }
    for d in &ch.sheets {
        doc.invalidate(d.sheet);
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
        array: None,
    }
}

fn a1(k: Key) -> String {
    format!("{}{}", vg_core::col_name(k.1), k.0 + 1)
}

/// The delta of one sheet for a structural edit (on it or on a sheet it may refer to), or for
/// an edit of the target sheet itself (rename, move, delete).
struct SheetJob<'a> {
    id: SheetId,
    /// The edited sheet.
    target: SheetId,
    data: &'a LogicalTable,
    blocks: &'a [Block],
    src_formulas: &'a [(Row, Col)],
    edit: &'a RefEdit,
    ax: AxisEdit,
    /// The edit is one of sheets, not of rows or columns: no cell moves (`ax` means nothing).
    sheet_op: bool,
    names: &'a [String],
    /// Which defined names stand for ranges (`@` of a rewritten legacy formula).
    range_names: &'a crate::source::RangeNames,
}

impl SheetJob<'_> {
    fn ctx(&self) -> RefCtx<'_> {
        RefCtx {
            formula_sheet: self.id,
            target_sheet: self.target,
            sheet_names: self.names,
        }
    }

    fn edited(&self) -> bool {
        self.id == self.target && !self.sheet_op
    }

    /// Whether a formula of this sheet can be affected (textual filter).
    fn relevant(&self, text: &str) -> bool {
        if self.sheet_op {
            let own = self.names.get(self.target.0 as usize);
            return own.is_some_and(|n| mentions_sheet(text, n) || starts_span(text, n))
                || matches!(self.edit, RefEdit::DeleteSheet { tables, .. }
                if !tables.is_empty() && {
                    let t = text.to_lowercase();
                    tables.iter().any(|n| t.contains(&n.to_lowercase()))
                })
                || matches!(self.edit, RefEdit::CopySheet { tables, .. }
                if !tables.is_empty() && {
                    let t = text.to_lowercase();
                    tables.iter().any(|(n, _)| t.contains(&n.to_lowercase()))
                });
        }
        self.edited()
            || self
                .names
                .get(self.target.0 as usize)
                .is_some_and(|n| mentions_sheet(text, n))
    }

    fn unreadable(&self, at: &str, msg: &str) -> DocError {
        let sheet = self
            .names
            .get(self.id.0 as usize)
            .map_or("?", String::as_str);
        let what = match (self.sheet_op, self.edit) {
            (false, _) => format!("inserting or deleting {}", self.ax.what()),
            (true, RefEdit::RenameSheet { .. }) => "renaming the sheet it names".into(),
            (true, RefEdit::DeleteSheet { .. }) => "deleting the sheet it names".into(),
            (true, _) => "moving the sheet it names".into(),
        };
        DocError::Unsupported(format!(
            "the formula in {sheet}!{at} cannot be read ({msg}); fix or clear it before {what}"
        ))
    }

    /// Rewrites `text` (without '='): None when no reference changes; an error when an
    /// affected formula cannot be parsed.
    fn adjust_strict(&self, text: &str, at: Key) -> Result<Option<String>, DocError> {
        if !self.relevant(text) {
            return Ok(None);
        }
        let own = self.names.get(self.id.0 as usize);
        adjust_formula(text, &self.ctx(), self.edit).or_else(|e| {
            match rename_in_text(text, self.names, self.target, self.edit) {
                Some(t) => Ok(Some(t)),
                // Only the ends of spans of sheets depend on the order; the copy of a formula
                // nobody can read reads the same.
                None if matches!(
                    self.edit,
                    RefEdit::MoveSheet { .. } | RefEdit::CopySheet { .. }
                ) =>
                {
                    Ok(None)
                }
                // On a deleted sheet (no other name has a `*`): nobody could fix it.
                None if own.is_some_and(|n| n.starts_with('*')) => Ok(None),
                None => Err(self.unreadable(&a1(at), &e)),
            }
        })
    }

    /// Rewrites block template text that is known to parse.
    fn adjust_lenient(&self, text: &str) -> Option<String> {
        adjust_formula(text, &self.ctx(), self.edit).ok().flatten()
    }

    /// New key of a cell of this sheet.
    fn new_key(&self, k: Key) -> Option<Key> {
        if self.edited() {
            self.ax.key(k)
        } else {
            Some(k)
        }
    }

    /// Old key of a cell after the edit (None for cells in inserted rows/columns).
    fn old_key(&self, k: Key) -> Option<Key> {
        if self.edited() {
            self.ax
                .inverse()
                .key(k)
                .filter(|&o| self.ax.key(o) == Some(k))
        } else {
            Some(k)
        }
    }

    /// The sheet's delta, or None when the edit does not change it.
    fn run(&self, budget: &mut u64) -> Result<Option<SheetDelta>, DocError> {
        let data = self.data;
        let ov = &data.overlay;
        let ax = self.ax;
        let mut d = SheetDelta {
            sheet: self.id,
            shift: self.edited().then_some(ax),
            rows_map: (ov.rows_map.clone(), ov.rows_map.clone()),
            cols_map: (ov.cols_map.clone(), ov.cols_map.clone()),
            file_rows: (ov.file_rows.clone(), ov.file_rows.clone()),
            appended: (ov.appended, ov.appended),
            append_base: (data.append_base, data.append_base),
            removed_cells: Vec::new(),
            removed_fmt: Vec::new(),
            removed_col_fmt: Vec::new(),
            style: None,
            cells: Vec::new(),
            blocks: (self.blocks.to_vec(), Vec::new()),
        };
        if self.edited() {
            self.shift(&mut d);
        }
        // Overlay formulas.
        for (k, e) in &ov.cells {
            if !e.formula {
                continue;
            }
            let Some(nk) = self.new_key(*k) else { continue };
            if let Some(t) = self.adjust_strict(&e.input[1..], *k)? {
                let mut new = e.clone();
                new.input = format!("={t}").into();
                d.cells.push((nk, Some(e.clone()), new));
            }
        }
        // Formulas stored in the source, as long as nothing hides them.
        if !self.src_formulas.is_empty() {
            let rinv = ov.rows_map.as_ref().map(|m| m.inverse());
            let cinv = ov.cols_map.as_ref().map(|m| m.inverse());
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
                if ov.cells.contains_key(&(lr, lc))
                    || self.blocks.iter().any(|b| b.range.contains(at))
                {
                    continue;
                }
                let Some(nk) = self.new_key((lr, lc)) else {
                    continue;
                };
                let Some(text) = data.src.formula(sr, sc) else {
                    continue;
                };
                if let Some(t) = self.adjust_strict(&text, (lr, lc))? {
                    take_budget(budget, 1)?;
                    let array = data.src.array_formula(sr, sc);
                    // An ordinary formula keeps its legacy semantics as an edit (evaluated
                    // like a typed one) with its implicit intersection made explicit; the
                    // save writes it without the `@` again (`vg_formula::legacy_form`).
                    let t = match array {
                        None => {
                            crate::source::legacy_shown(&t, self.id, self.range_names).unwrap_or(t)
                        }
                        Some(_) => t,
                    };
                    let mut edit = formula_edit(t, data.src_value(lr, lc));
                    // The rewritten formula keeps its array kind (legacy / dynamic).
                    edit.array = array.map(|a| crate::overlay::EditArray {
                        rows: a.last_row.saturating_sub(a.first_row) as u32,
                        cols: a.last_col.saturating_sub(a.first_col),
                        dynamic: a.dynamic,
                    });
                    d.cells.push((nk, None, edit));
                }
            }
        }
        // Formula blocks.
        let mut created: FxHashSet<Key> = d.cells.iter().map(|c| c.0).collect();
        for b in self.blocks {
            if !self.edited() && !self.relevant(&b.anchor) {
                d.blocks.1.push(b.clone());
                continue;
            }
            for p in self.block_parts(b, budget)? {
                match p {
                    Part::Block(x) => d.blocks.1.push(x),
                    Part::Cells(cells) => {
                        for (k, t) in cells {
                            let vacant = self.old_key(k).is_none_or(|o| !ov.cells.contains_key(&o));
                            if vacant && created.insert(k) {
                                d.cells.push((k, None, formula_edit(t, Value::Empty)));
                            }
                        }
                    }
                }
            }
        }
        let changed = self.edited() || !d.cells.is_empty() || d.blocks.0 != d.blocks.1;
        Ok(changed.then_some(d))
    }

    /// Fills in what re-keying the edited sheet drops, and its maps/appended rows after.
    fn shift(&self, d: &mut SheetDelta) {
        let ax = self.ax;
        let data = self.data;
        let ov = &data.overlay;
        d.removed_cells = ov
            .cells
            .iter()
            .filter(|(k, _)| ax.key(**k).is_none())
            .map(|(k, e)| (*k, e.clone()))
            .collect();
        d.removed_fmt = ov
            .fmt
            .iter()
            .filter(|(k, _)| ax.key(**k).is_none())
            .map(|(k, f)| (*k, f.clone()))
            .collect();
        d.style = Some((ov.style.clone(), Arc::new(shift_style(&ov.style, data, ax))));
        let mut appended = ov.appended;
        if ax.rows {
            let mut fm = ov
                .file_rows
                .as_deref()
                .cloned()
                .unwrap_or_else(AxisMap::open_identity);
            ax.apply_map(&mut fm);
            d.file_rows.1 = (!fm.is_identity(0)).then(|| Arc::new(fm));
            let backed = data.src_rows();
            let rows = data.rows();
            if ax.at < backed {
                let mut m = ov
                    .rows_map
                    .as_deref()
                    .cloned()
                    .unwrap_or_else(|| AxisMap::identity(backed));
                ax.apply_map(&mut m);
                d.rows_map.1 = (!m.is_identity(data.src.info().rows)).then(|| Arc::new(m));
            }
            if ax.insert {
                if ax.at >= backed && ax.at < rows {
                    appended += ax.n;
                }
            } else {
                let lo = ax.at.max(backed);
                let hi = ax.at.saturating_add(ax.n).min(rows);
                if hi > lo {
                    appended -= hi - lo;
                }
            }
        } else {
            d.removed_col_fmt = ov
                .col_fmt
                .iter()
                .filter(|(c, _)| ax.index(**c as u64).is_none())
                .map(|(c, f)| (*c, f.clone()))
                .collect();
            // Open-ended: columns the source only reveals later move with the edit too.
            let mut m = ov
                .cols_map
                .as_deref()
                .cloned()
                .unwrap_or_else(AxisMap::open_identity);
            ax.apply_map(&mut m);
            d.cols_map.1 = (!m.is_identity(0)).then(|| Arc::new(m));
        }
        d.appended.1 = appended;
        d.append_base.1 =
            (appended > 0).then(|| data.append_base.unwrap_or_else(|| data.src.info().rows));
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
        if !self.edited() {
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
            Err(e) => {
                let at = vg_core::col_name(r.c0) + &(r.r0 + 1).to_string();
                return Err(self.unreadable(&at, &e.to_string()));
            }
        };
        // Template text of the block cell at position `p` along the axis (cross offset 0).
        let at_pos = |p: u64| -> String {
            let d = p as i64 - lo as i64;
            let (dr, dc) = if ax.rows { (d, 0) } else { (0, d) };
            vg_formula::shift_formula(&b.anchor, dr, dc).unwrap_or_else(|_| b.anchor.clone())
        };
        let adjusted = |t: String| self.adjust_lenient(&t).unwrap_or(t);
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
                    let next =
                        vg_formula::shift_formula(&first, dr, dc).unwrap_or_else(|_| first.clone());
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
        if self.sheet_op {
            return Vec::new();
        }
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
            let is_target = |n: &str| target_name.is_some_and(|t| t.eq_ignore_ascii_case(n));
            // As `vg_formula::adjust_refs`: a 3D reference follows an edit only when it spans
            // the edited sheet alone.
            let targets = match (&r.sheet, &r.sheet_end) {
                (None, _) => self.id == self.target,
                (Some(n), None) => is_target(n),
                (Some(a), Some(b)) => is_target(a) && is_target(b),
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

pub(crate) fn collect_refs<'e>(e: &'e Expr, out: &mut Vec<&'e vg_formula::RefExpr>) {
    match e {
        Expr::Ref(r) => out.push(r),
        Expr::Unary(_, x) | Expr::Percent(x) => collect_refs(x, out),
        Expr::Binary(_, a, b) => {
            collect_refs(a, out);
            collect_refs(b, out);
        }
        Expr::Call { args, .. } => args.iter().for_each(|a| collect_refs(a, out)),
        Expr::Array(rows) => rows.iter().flatten().for_each(|a| collect_refs(a, out)),
        Expr::Invoke(f, args) => {
            collect_refs(f, out);
            args.iter().for_each(|a| collect_refs(a, out));
        }
        _ => {}
    }
}

/// A formula that cannot be parsed, after the rename (or copy) `edit` of sheet `target`.
fn rename_in_text(
    text: &str,
    sheet_names: &[String],
    target: SheetId,
    edit: &RefEdit,
) -> Option<String> {
    let own = sheet_names.get(target.0 as usize)?;
    match edit {
        RefEdit::RenameSheet { to } => vg_formula::rename_sheet_text(text, own, to),
        // Not when it may be the end of a span of sheets, which stays.
        RefEdit::CopySheet { to, .. }
            if !text
                .to_lowercase()
                .contains(&format!(":{}!", own.to_lowercase())) =>
        {
            vg_formula::rename_sheet_text(text, own, to)
        }
        _ => None,
    }
}

/// A definition that cannot be parsed, after the deletion `edit` of sheet `target` if it names
/// that sheet: it must not find a later sheet of the same name.
fn deleted_in_text(
    text: &str,
    sheet_names: &[String],
    target: SheetId,
    edit: &RefEdit,
) -> Option<String> {
    let own = sheet_names.get(target.0 as usize)?;
    let named = matches!(edit, RefEdit::DeleteSheet { .. })
        && vg_formula::rename_sheet_text(text, own, own).is_some();
    named.then(|| "#REF!".into())
}

/// Defined names after the edit, or None when none of them changes.
pub(crate) fn rewrite_names(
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
            match adjust_name_formula(body, &ctx, edit) {
                Ok(Some(t)) => {
                    changed = true;
                    DefinedName {
                        refers_to: format!("{eq}{t}"),
                        ..d.clone()
                    }
                }
                // Not a formula this version reads (a union of areas, `Sheet1!Name`).
                Err(_) => match rename_in_text(body, sheet_names, target, edit)
                    .or_else(|| deleted_in_text(body, sheet_names, target, edit))
                {
                    Some(t) => {
                        changed = true;
                        DefinedName {
                            refers_to: format!("{eq}{t}"),
                            ..d.clone()
                        }
                    }
                    None => d.clone(),
                },
                Ok(None) => d.clone(),
            }
        })
        .collect();
    changed.then_some(out)
}

/// Excel tables after the edit on sheet `target`, or None when none of them changes. A table
/// below/right of an insert moves; one whose body an insert falls inside (after its first row
/// or column) grows, gaining blank columns named `ColumnN` for an insert of columns. A delete
/// shrinks the tables it cuts (dropping their deleted columns) and removes the ones it covers
/// whole. Refused when it would delete a table's header or totals row, or all its data rows
/// (Excel refuses those too).
pub(crate) fn adjust_tables(
    tables: &[ListObject],
    target: SheetId,
    ax: AxisEdit,
) -> Result<Option<Vec<ListObject>>, DocError> {
    let mut changed = false;
    let mut out = Vec::with_capacity(tables.len());
    for t in tables {
        if t.sheet != target {
            out.push(t.clone());
            continue;
        }
        let (lo, hi) = if ax.rows {
            (t.range.r0, t.range.r1)
        } else {
            (t.range.c0 as u64, t.range.c1 as u64)
        };
        let end = ax.at.saturating_add(ax.n - 1);
        let mut nt = t.clone();
        let (nlo, nhi) = if ax.insert {
            if ax.at > hi {
                out.push(nt);
                continue;
            }
            let nlo = if ax.at <= lo { lo + ax.n } else { lo };
            let nhi = hi + ax.n;
            if nhi > ax.max() {
                return Err(DocError::Unsupported(format!(
                    "inserting {} {} would push table '{}' off the end of the sheet",
                    ax.n,
                    ax.what(),
                    t.name
                )));
            }
            if !ax.rows && ax.at > lo {
                let pos = (ax.at - lo) as usize;
                nt.filter.insert_columns(pos as u32, ax.n as u32);
                for i in 0..ax.n as usize {
                    let name = fresh_column_name(&nt);
                    let col = vg_core::ListColumn {
                        name,
                        ..Default::default()
                    };
                    nt.columns.insert((pos + i).min(nt.columns.len()), col);
                }
            }
            (nlo, nhi)
        } else {
            if ax.at > hi {
                out.push(nt);
                continue;
            }
            if ax.at <= lo && end >= hi {
                // The whole table goes.
                changed = true;
                continue;
            }
            let gone = |i: u64| i >= ax.at && i <= end;
            if ax.rows {
                let header = t.header_rows > 0 && gone(t.range.r0);
                let totals = t.totals_rows > 0 && gone(t.range.r1);
                if header || totals {
                    return Err(DocError::Unsupported(format!(
                        "deleting these rows would delete the {} row of table '{}'; delete the \
                         whole table or other rows",
                        if header { "header" } else { "totals" },
                        t.name
                    )));
                }
                if let Some((d0, d1)) = t.data_rows() {
                    if ax.at <= d0 && end >= d1 {
                        return Err(DocError::Unsupported(format!(
                            "deleting these rows would delete every data row of table '{}'",
                            t.name
                        )));
                    }
                }
            } else if end >= lo {
                // The delete reaches into the table (one entirely left of it only moves it).
                let first = (ax.at.max(lo) - lo) as usize;
                let last = (end.min(hi) - lo) as usize;
                if first <= last && last < nt.columns.len() {
                    // References to a deleted column (by any of its names) are #REF! now.
                    let gone: Vec<vg_core::ListColumn> = nt.columns.drain(first..=last).collect();
                    // Filter and sort settings of those columns go with them (reported on
                    // save); the later ones follow their columns.
                    let names: Vec<String> = gone.iter().map(|c| c.name.clone()).collect();
                    nt.filter.delete_columns(first as u32, last as u32, &names);
                    for c in gone {
                        nt.removed_columns.push(c.name);
                        nt.removed_columns.extend(c.aliases);
                    }
                }
            }
            // Each bound moves up by the deleted indices before it (the first) or up to it (the
            // last; `ax.at <= hi` here). A deleted first row/column leaves the next one first.
            let below_lo = if lo <= ax.at {
                0
            } else {
                end.min(lo - 1) - ax.at + 1
            };
            (lo - below_lo, hi - (end.min(hi) - ax.at + 1))
        };
        if ax.rows {
            nt.range.r0 = nlo;
            nt.range.r1 = nhi;
        } else {
            nt.range.c0 = nlo as Col;
            nt.range.c1 = nhi as Col;
        }
        changed |= nt != *t;
        out.push(nt);
    }
    Ok(changed.then_some(out))
}

/// The cell ranges an edit command writes, per sheet (structural edits excluded).
fn touched_ranges(cmd: &Command, out: &mut Vec<(SheetId, CellRange)>) {
    match cmd {
        Command::Cells { sheet, changes, .. } => {
            // Only what a cell holds names a column (not its number format).
            out.extend(
                changes
                    .iter()
                    .filter(|c| c.old != c.new)
                    .map(|c| (*sheet, single(c.key))),
            );
        }
        Command::Block { sheet, block, .. } => out.push((*sheet, block.range)),
        Command::Group(v) => v.iter().for_each(|c| touched_ranges(c, out)),
        Command::ColFmt { .. }
        | Command::Style { .. }
        | Command::Structure(_)
        | Command::Charts(_)
        | Command::Pivots(_)
        | Command::Sheets(_) => {}
    }
}

/// Rewrites the structured references of defined names for `cols` (in place; a definition
/// that cannot be parsed keeps its text).
pub(crate) fn rewrite_name_columns(
    defined: &mut [DefinedName],
    sheet_names: &[String],
    cols: &[ColumnEdit],
) {
    if cols.is_empty() {
        return;
    }
    for d in defined {
        let (eq, body) = match d.refers_to.strip_prefix('=') {
            Some(b) => ("=", b),
            None => ("", d.refers_to.as_str()),
        };
        let pctx = ParseCtx {
            sheet: d.scope.unwrap_or(SheetId(u32::MAX)),
            sheet_names: sheet_names.to_vec(),
        };
        if let Ok(Some(t)) = vg_formula::adjust_table_columns(body, &pctx, None, cols) {
            d.refers_to = format!("{eq}{t}");
        }
    }
}

/// Rewrites the cell references of the calculated-column and totals-row formulas of `tables`
/// for the row/column edit `edit` of `target`, as for the formula of a cell on their sheet.
/// (A formula that cannot be parsed keeps its text.)
pub(crate) fn adjust_table_refs(
    tables: &mut [ListObject],
    before: &[ListObject],
    sheet_names: &[String],
    target: SheetId,
    edit: &RefEdit,
) {
    for t in tables.iter_mut() {
        let ctx = RefCtx {
            formula_sheet: t.sheet,
            target_sheet: target,
            sheet_names,
        };
        let old = before
            .iter()
            .find(|o| o.sheet == t.sheet && o.name.eq_ignore_ascii_case(&t.name));
        // A calculated column's text is written for the table's first data row. That row may
        // be the one an edit deletes or inserts at, so the text is moved to a row that
        // survives, adjusted there as a cell's formula would be, and moved back to the new
        // first data row.
        let anchor = old
            .filter(|o| o.sheet == target)
            .and_then(|o| first_row_anchor(o, t, edit));
        for c in &mut t.columns {
            if let Some(f) = c.formula.as_mut() {
                let body = f.strip_prefix('=').unwrap_or(f).to_string();
                match anchor {
                    Some((from, surviving, after, new_first)) => {
                        let moved =
                            vg_formula::shift_formula(&body, surviving as i64 - from as i64, 0)
                                .ok()
                                .and_then(|x| match adjust_formula(&x, &ctx, edit) {
                                    Ok(Some(adj)) => Some(adj),
                                    Ok(None) => Some(x),
                                    Err(_) => None,
                                })
                                .and_then(|x| {
                                    vg_formula::shift_formula(
                                        &x,
                                        new_first as i64 - after as i64,
                                        0,
                                    )
                                    .ok()
                                });
                        if let Some(new) = moved {
                            *f = new;
                        }
                    }
                    None => {
                        if let Ok(Some(new)) = adjust_formula(&body, &ctx, edit) {
                            *f = new;
                        }
                    }
                }
            }
            if let Some(f) = c.totals_formula.as_mut() {
                let body = f.strip_prefix('=').unwrap_or(f).to_string();
                if let Ok(Some(new)) = adjust_formula(&body, &ctx, edit) {
                    *f = new;
                }
            }
        }
    }
}

/// For a row edit of `old`'s sheet: (old first data row, the first old data row that
/// survives, that row after the edit, the table's new first data row). None for other edits,
/// or when no data row survives.
fn first_row_anchor(
    old: &ListObject,
    new: &ListObject,
    edit: &RefEdit,
) -> Option<(Row, Row, Row, Row)> {
    let (first, last) = old.data_rows()?;
    let (surviving, after) = match *edit {
        RefEdit::InsertRows { at, n } => (first, if first >= at { first + n } else { first }),
        RefEdit::DeleteRows { at, n } => {
            let s = if first >= at && first < at + n {
                at + n
            } else {
                first
            };
            if s > last {
                return None;
            }
            (s, if s >= at + n { s - n } else { s })
        }
        _ => return None,
    };
    let (new_first, _) = new.data_rows()?;
    Some((first, surviving, after, new_first))
}

/// Rewrites the calculated-column and totals-row formulas of `tables` for `cols`.
pub(crate) fn rewrite_table_formulas(
    tables: &mut [ListObject],
    sheet_names: &[String],
    cols: &[ColumnEdit],
) {
    if cols.is_empty() {
        return;
    }
    for t in tables.iter_mut() {
        let pctx = ParseCtx {
            sheet: t.sheet,
            sheet_names: sheet_names.to_vec(),
        };
        let name = t.name.clone();
        for c in &mut t.columns {
            for f in [&mut c.formula, &mut c.totals_formula]
                .into_iter()
                .flatten()
            {
                let body = f.strip_prefix('=').unwrap_or(f);
                if let Ok(Some(new)) =
                    vg_formula::adjust_table_columns(body, &pctx, Some(&name), cols)
                {
                    *f = new;
                }
            }
        }
    }
}

/// `ColumnN` with the smallest N not naming a column of `t` yet, nor having named one
/// (ignoring case): references written with an earlier name keep meaning what they did.
fn fresh_column_name(t: &ListObject) -> String {
    let taken = |n: &str| {
        t.columns
            .iter()
            .flat_map(|c| std::iter::once(&c.name).chain(&c.aliases))
            .chain(&t.removed_columns)
            .any(|x| x.eq_ignore_ascii_case(n))
    };
    (1..)
        .map(|k| format!("Column{k}"))
        .find(|n| !taken(n))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
