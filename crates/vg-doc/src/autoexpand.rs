//! Excel's "include new rows and columns in table" AutoCorrect behaviour for typed edits.
//!
//! What is done for a typed cell (`Document::set_cell`; paste and fill are at the end of this
//! file, see `Document::bulk_growth`):
//! - Typing into an empty cell directly below a table's last row, in one of the table's
//!   columns, adds a row to the table. Directly right of the last column, in the header row or
//!   a data row, adds a column: named after the typed text when typed in the header row,
//!   otherwise `ColumnN` (and the header cell then shows that name). Anything that is not a
//!   plain empty-to-value edit does not grow a table: clearing a cell, typing over a filled
//!   one, typing in a sorted or filtered view, or typing where the new row or column would not
//!   be otherwise empty or would run into another table or off the sheet.
//! - Columns with a calculated-column formula fill the new row with it (the formula text of
//!   `ListColumn::formula`, written for the first data row: plain cell references are
//!   shifted to the new row, structured references are position independent). The typed column keeps what was
//!   typed.
//! - A formula typed in a data row of the column right of a table, when that column is empty
//!   throughout the table, makes the new column a calculated column: `ListColumn::formula` is
//!   set and the formula is filled down every data row (relative references shift per row, as
//!   Fill Down does; references stay A1). A constant just grows the table.
//! - A table with a totals row does not grow downwards: as in Excel, typing below the totals
//!   row is just a cell edit (columns still grow).
//! - The growth and the edit are one undo step. The engine learns the new table range at once,
//!   so `T[Col]`, `T[#All]` and calculated columns recalculate.
//! - A paste (`paste`, `paste_tsv`, `paste_external`; not Paste Formats) or fill (Fill Down,
//!   Right, Up, Left, fill-handle drags) that touches the row below a table (or the column right
//!   of it) and spans its full width (height) grows it over the written rows (columns), in the
//!   same undo step. Blank cells of a calculated column in the new rows take its formula; new
//!   columns are named after the written header cells. It does not grow a table with a totals
//!   row downwards, in a sorted or filtered view, into another table, or across a merged cell.
use crate::overlay::CellEdit;
use crate::undo::{Change, Command};
use crate::{poisoned, DocError, Document};
use std::sync::Arc;
use vg_core::{CellRange, CellRef, Col, GridModel, ListColumn, ListObject, Row, SheetId, Value};

/// How a table grows for a typed cell.
pub(crate) enum Growth {
    /// One data row below the table (the typed cell is in it, or below the totals row).
    Row { table: usize },
    /// One column right of the table. `calc`: a formula typed in a data row of an otherwise
    /// empty column, which becomes a calculated column.
    Col { table: usize, calc: bool },
}

fn overlaps(a: CellRange, b: CellRange) -> bool {
    a.r0 <= b.r1 && b.r0 <= a.r1 && a.c0 <= b.c1 && b.c0 <= a.c1
}

impl Document {
    /// The growth typing `input` at logical cell (`r`, `col`) of `sheet` causes, if any.
    pub(crate) fn table_growth(
        &self,
        sheet: SheetId,
        r: Row,
        col: Col,
        input: &str,
    ) -> Option<Growth> {
        if input.trim().is_empty() || self.tables.is_empty() {
            return None;
        }
        let sh = self.shared.sheet(sheet)?;
        let (data, viewed) = {
            let st = sh.state.read().ok()?;
            (st.data.clone(), st.view.is_some())
        };
        if viewed || data.value(r, col) != Value::Empty {
            return None;
        }
        let empty = |range: CellRange| {
            (range.r0..=range.r1).all(|row| {
                (range.c0..=range.c1)
                    .all(|c| (row, c) == (r, col) || data.value(row, c) == Value::Empty)
            })
        };
        for (i, t) in self
            .tables
            .iter()
            .enumerate()
            .filter(|(_, t)| t.sheet == sheet)
        {
            let tr = t.range;
            if tr.contains(CellRef { row: r, col }) {
                continue;
            }
            let free = |area: CellRange| {
                !self
                    .tables
                    .iter()
                    .enumerate()
                    .any(|(j, o)| j != i && o.sheet == sheet && overlaps(o.range, area))
            };
            if t.totals_rows == 0
                && r == tr.r1 + 1
                && col >= tr.c0
                && col <= tr.c1
                && tr.r1 + 1 < vg_formula::MAX_ROW
            {
                let area = CellRange { r0: r, r1: r, ..tr };
                if empty(area) && free(area) {
                    return Some(Growth::Row { table: i });
                }
            }
            if col == tr.c1 + 1
                && (col as u64) < vg_formula::MAX_COL
                && r >= tr.r0
                && r <= tr.r1 - t.totals_rows as u64
            {
                let area = CellRange {
                    c0: col,
                    c1: col,
                    ..tr
                };
                if empty(area) && free(area) {
                    let in_data = r >= tr.r0 + t.header_rows as u64;
                    // A formula as the entry rules see it (`+A3*B3` and `-A3` are formulas too).
                    let calc = in_data
                        && matches!(
                            self.shared
                                .backend
                                .parse_entry(input, self.shared.date_system()),
                            vg_numfmt::Entry::Formula(_)
                        );
                    return Some(Growth::Col { table: i, calc });
                }
            }
        }
        None
    }

    /// Grows the table for the typed cell (`cmd`, already applied) and fills the new row's
    /// calculated columns; the commands are applied and returned for the undo step.
    pub(crate) fn grow_table(
        &mut self,
        sheet: SheetId,
        g: &Growth,
        at: (Row, Col),
    ) -> Result<Vec<Command>, DocError> {
        let mut out = Vec::new();
        let (table, is_row) = match g {
            Growth::Row { table } => (*table, true),
            Growth::Col { table, .. } => (*table, false),
        };
        let calc_col = matches!(g, Growth::Col { calc: true, .. });
        let Some(t) = self.tables.get(table).cloned() else {
            return Ok(out);
        };
        let mut nt = t.clone();
        let mut header_text: Option<(CellRef, String)> = None;
        if is_row {
            nt.range.r1 += 1;
        } else {
            let data = self.shared.sheet(sheet).ok_or_else(poisoned)?.data();
            let typed_header = t.header_rows > 0 && at.0 == t.range.r0;
            let typed_name = typed_header
                .then(|| match data.value(at.0, at.1) {
                    Value::Text(s) if !s.is_empty() => Some(s.to_string()),
                    Value::Number(x) => Some(vg_core::header_number_text(x)),
                    _ => None,
                })
                .flatten();
            let taken = |n: &str| {
                nt.columns
                    .iter()
                    .flat_map(|c| std::iter::once(&c.name).chain(&c.aliases))
                    .chain(&nt.removed_columns)
                    .any(|x| x.eq_ignore_ascii_case(n))
            };
            let name = match typed_name {
                Some(n) if !taken(&n) => n,
                _ => (1..)
                    .map(|k| format!("Column{k}"))
                    .find(|n| !taken(n))
                    .unwrap_or_default(),
            };
            if t.header_rows > 0 && !typed_header {
                header_text = Some((
                    CellRef {
                        row: t.range.r0,
                        col: at.1,
                    },
                    name.clone(),
                ));
            }
            nt.range.c1 += 1;
            nt.columns.push(ListColumn {
                name,
                ..Default::default()
            });
        }
        // A formula typed right of the table makes the new column a calculated column: the
        // formula, shifted to every data row as Fill Down does (plain references stay
        // plain). Skipped as a whole when a row's shifted formula is not valid.
        // Long tables are filled as calculated blocks (two, around the typed cell) instead
        // of one edit per row.
        let mut calc_fill: Vec<(Row, String)> = Vec::new();
        let mut calc_blocks: Vec<crate::shared::Block> = Vec::new();
        let mut typed_canonical: Option<String> = None;
        if calc_col {
            let typed = self
                .shared
                .sheet(sheet)
                .ok_or_else(poisoned)?
                .data()
                .edit(at.0, at.1)
                .filter(|e| e.formula)
                .map(|e| e.input.to_string());
            if let (Some(typed), Some((first, last))) = (typed, nt.data_rows()) {
                let body = typed.trim_start().trim_start_matches('=').to_string();
                let shift = |row: Row| {
                    self.shared
                        .backend
                        .shift_formula(&body, row as i64 - at.0 as i64, 0)
                };
                if let (Ok(stored), Ok(canon)) = (shift(first), shift(at.0)) {
                    let bulk = last - first >= crate::BLOCK_MIN_ROWS;
                    let spans = [(first, at.0.saturating_sub(1)), (at.0 + 1, last)];
                    let mut ok = true;
                    for &(r0, r1) in spans.iter().filter(|(r0, r1)| r0 <= r1 && *r0 != at.0) {
                        if bulk {
                            match shift(r0) {
                                Ok(anchor) => calc_blocks.push(crate::shared::Block {
                                    range: CellRange {
                                        r0,
                                        c0: at.1,
                                        r1,
                                        c1: at.1,
                                    },
                                    anchor,
                                }),
                                Err(_) => ok = false,
                            }
                        } else {
                            for row in r0..=r1 {
                                match shift(row) {
                                    Ok(f) => calc_fill.push((row, f)),
                                    Err(_) => ok = false,
                                }
                            }
                        }
                    }
                    if ok {
                        if let Some(c) = nt.columns.last_mut() {
                            c.formula = Some(stored);
                        }
                        if canon != body {
                            typed_canonical = Some(canon);
                        }
                    } else {
                        calc_fill.clear();
                        calc_blocks.clear();
                    }
                }
            }
        }
        {
            let cmd = Command::Structure(Arc::new(crate::structure::StructureChange {
                sheets: Vec::new(),
                names: None,
                tables: Some((
                    self.tables.clone(),
                    replace(&self.tables, table, nt.clone()),
                )),
                charts: None,
                pivots: None,
            }));
            self.apply(&cmd, true);
            self.after_apply(&cmd, true);
            out.push(cmd);
        }
        for block in calc_blocks {
            let cmd = Command::Block {
                sheet,
                block,
                removed: Vec::new(),
                add: true,
            };
            self.apply(&cmd, true);
            out.push(cmd);
        }
        // Cells: the calculated columns of a new row, the header name of a new column.
        let sheet_grid = self.shared.sheet(sheet).ok_or_else(poisoned)?;
        let data = sheet_grid.data();
        let mut changes = Vec::new();
        let mut put = |key: (Row, Col), edit: CellEdit| {
            changes.push(Change {
                key,
                old: data.edit(key.0, key.1).cloned(),
                new: Some(edit),
                old_fmt: data.overlay.fmt.get(&key).cloned(),
                new_fmt: data.overlay.fmt.get(&key).cloned(),
            });
        };
        if is_row {
            for (i, c) in nt.columns.iter().enumerate() {
                let col = nt.range.c0 + i as Col;
                let Some(f) = c
                    .formula
                    .as_deref()
                    .map(str::trim)
                    .filter(|f| !f.is_empty())
                else {
                    continue;
                };
                if (at.0, col) == at {
                    continue;
                }
                let f = f.strip_prefix('=').unwrap_or(f);
                // As Excel extends a calculated column: from the formula of the last data
                // row's cell, moved down by the rows between. The stored text (written for the
                // first data row) is used only when that cell has no formula.
                let above = t
                    .data_rows()
                    .map(|(_, last)| last)
                    .filter(|last| *last < at.0)
                    .and_then(|last| {
                        let txt = GridModel::edit_text(&*sheet_grid, last, col);
                        txt.strip_prefix('=').map(|b| (b.to_string(), last))
                    });
                let (base, from) = match above {
                    Some((b, last)) => (b, last),
                    None => (f.to_string(), nt.range.r0 + nt.header_rows as u64),
                };
                let Ok(f) = self
                    .shared
                    .backend
                    .shift_formula(&base, at.0 as i64 - from as i64, 0)
                else {
                    continue;
                };
                put(
                    (at.0, col),
                    CellEdit {
                        input: format!("={f}").into(),
                        value: Value::Empty,
                        formula: true,
                        array: None,
                    },
                );
            }
        }
        for (row, f) in calc_fill {
            put(
                (row, at.1),
                CellEdit {
                    input: format!("={f}").into(),
                    value: Value::Empty,
                    formula: true,
                    array: None,
                },
            );
        }
        if let Some(f) = typed_canonical {
            put(
                at,
                CellEdit {
                    input: format!("={f}").into(),
                    value: Value::Empty,
                    formula: true,
                    array: None,
                },
            );
        }
        if let Some((cell, name)) = header_text {
            let plain = matches!(
                self.shared.backend.parse_entry(&name, self.shared.date_system()),
                vg_numfmt::Entry::Text(ref t) if t == &name
            );
            put(
                (cell.row, cell.col),
                CellEdit {
                    input: if plain {
                        name.as_str().into()
                    } else {
                        format!("'{name}").into()
                    },
                    value: Value::Text(name.as_str().into()),
                    formula: false,
                    array: None,
                },
            );
        }
        // New cells inherit the formats of the row above (new row) or the column to the left
        // (new column).
        let pairs: Vec<((Row, Col), (Row, Col))> = if is_row {
            let last = t.data_rows().map(|(_, last)| last);
            (nt.range.c0..=nt.range.c1)
                .filter_map(|col| last.map(|l| ((nt.range.r1, col), (l, col))))
                .collect()
        } else {
            (nt.range.r0..=nt.range.r1)
                .map(|row| ((row, nt.range.c1), (row, nt.range.c1 - 1)))
                .collect()
        };
        self.finish_growth(sheet, data, changes, pairs.into_iter(), &mut out);
        Ok(out)
    }
}

impl Document {
    /// The formats the new cells of a grown table inherit, as Excel copies a table's formats
    /// into new rows and columns: `pairs` are (new cell, cell it copies), logical coordinates,
    /// read from `data` (the document after the typed or pasted edit). Cells that already
    /// carry a format entry (typed number formats, formats a paste brought) keep it.
    /// Returns the per-cell number formats to merge into the cell changes, and the style
    /// (font, fill, ...) change.
    /// Adds the inherited number formats `fmts` to `changes` (new entries leave the cell's
    /// contents as they are).
    fn merge_fmts(
        data: &crate::overlay::LogicalTable,
        changes: &mut Vec<Change>,
        fmts: Vec<CellFmt>,
    ) {
        let at: rustc_hash::FxHashMap<(Row, Col), usize> = changes
            .iter()
            .enumerate()
            .map(|(i, c)| (c.key, i))
            .collect();
        for (key, f) in fmts {
            match at.get(&key) {
                Some(&i) => changes[i].new_fmt = Some(f),
                None => {
                    let old = data.edit(key.0, key.1).cloned();
                    changes.push(Change {
                        key,
                        new: old.clone(),
                        old,
                        old_fmt: data.overlay.fmt.get(&key).cloned(),
                        new_fmt: Some(f),
                    });
                }
            }
        }
    }

    /// Applies the inherited formats of `pairs` (see [`Self::inherited_formats`]) together
    /// with the cell `changes` of a growth; the applied commands are added to `out`.
    fn finish_growth(
        &mut self,
        sheet: SheetId,
        data: Arc<crate::overlay::LogicalTable>,
        mut changes: Vec<Change>,
        pairs: impl Iterator<Item = ((Row, Col), (Row, Col))>,
        out: &mut Vec<Command>,
    ) {
        let (fmts, style) = self.inherited_formats(&data, pairs);
        Self::merge_fmts(&data, &mut changes, fmts);
        let appended = data.overlay.appended;
        // Let go of the snapshot so that the edits below can be made in place.
        drop(data);
        if !changes.is_empty() {
            let cmd = Command::Cells {
                sheet,
                changes,
                appended: (appended, appended),
            };
            self.apply(&cmd, true);
            out.push(cmd);
        }
        if !style.cells.is_empty() {
            let cmd = Command::Style {
                sheet,
                change: style,
            };
            self.apply(&cmd, true);
            out.push(cmd);
        }
    }

    fn inherited_formats(
        &self,
        data: &crate::overlay::LogicalTable,
        pairs: impl Iterator<Item = ((Row, Col), (Row, Col))>,
    ) -> (Vec<CellFmt>, crate::format::StyleChange) {
        use crate::format::StyleChange;
        let defaults = crate::overlay::SrcDefaults::new(&*data.src);
        let src_rows = data.src_rows();
        let layer = &data.overlay.style;
        // Cells past the source with no row, column or sheet formats have the default format,
        // so the entry can be written without looking at what is there.
        let plain = layer.rows.is_empty()
            && layer.cols.is_empty()
            && layer.all.is_none()
            && defaults.is_empty();
        let mut fmts = Vec::new();
        let mut slow: rustc_hash::FxHashMap<(Row, Col), vg_core::StyleId> = Default::default();
        let mut fast = StyleChange::default();
        // A source cell serves a whole run of new cells: its format is read once.
        let mut seen: rustc_hash::FxHashMap<(Row, Col), SrcFormat> = Default::default();
        for (dst, src) in pairs {
            let (sid, sfmt) = seen.entry(src).or_insert_with(|| {
                (
                    data.style_with(src_rows, src.0, src.1, Some(&defaults)),
                    data.fmt_override(src.0, src.1).cloned(),
                )
            });
            if !layer.cells.contains_key(&dst) {
                if plain && dst.0 >= src_rows {
                    if *sid != 0 {
                        fast.cells.push((dst, None, Some(*sid)));
                    }
                } else {
                    slow.insert(dst, *sid);
                }
            }
            if let Some(f) = sfmt {
                if !data.overlay.fmt.contains_key(&dst)
                    && data.fmt_override(dst.0, dst.1) != Some(&*f)
                {
                    fmts.push((dst, f.clone()));
                }
            }
        }
        let mut style = self.style_assign(data, &slow);
        style.cells.extend(fast.cells);
        style.cells.sort_by_key(|c| c.0);
        (fmts, style)
    }
}

/// A number format given to a cell.
type CellFmt = ((Row, Col), Arc<str>);
/// The format of a source cell: style id and number format override.
type SrcFormat = (vg_core::StyleId, Option<Arc<str>>);
impl Document {
    /// After rows `at..at + n` were inserted (the structure change is applied): fills the
    /// calculated columns of every table that grew by them, as Excel does. The cells are
    /// written from the column's stored formula (for the table's first data row), shifted
    /// per row; tables over [`BLOCK_MIN_ROWS`] inserted rows get a calculated block instead.
    /// The applied commands are returned to be recorded with the structure change.
    pub(crate) fn fill_inserted_table_rows(
        &mut self,
        sheet: SheetId,
        before: &[ListObject],
        at: Row,
        n: u64,
    ) -> Vec<Command> {
        let mut out = Vec::new();
        let Some(grid) = self.shared.sheet(sheet) else {
            return out;
        };
        let last = at + n - 1;
        let tables = self.tables.clone();
        for (t, old) in tables
            .iter()
            .zip(before)
            .filter(|(t, o)| t.sheet == sheet && o.sheet == sheet)
        {
            // Grown by the insert, with every new row a data row.
            let Some((first, last_data)) = t.data_rows() else {
                continue;
            };
            if t.range.r1 != old.range.r1 + n || at < first || last > last_data {
                continue;
            }
            for (i, c) in t.columns.iter().enumerate() {
                let Some(f) = c
                    .formula
                    .as_deref()
                    .map(str::trim)
                    .map(|f| f.strip_prefix('=').unwrap_or(f))
                    .filter(|f| !f.is_empty())
                else {
                    continue;
                };
                let col = t.range.c0 + i as Col;
                let shift = |row: Row| {
                    self.shared
                        .backend
                        .shift_formula(f, row as i64 - first as i64, 0)
                };
                if n > crate::BLOCK_MIN_ROWS {
                    if let Ok(anchor) = shift(at) {
                        let cmd = Command::Block {
                            sheet,
                            block: crate::shared::Block {
                                range: CellRange {
                                    r0: at,
                                    c0: col,
                                    r1: last,
                                    c1: col,
                                },
                                anchor,
                            },
                            removed: Vec::new(),
                            add: true,
                        };
                        self.apply(&cmd, true);
                        out.push(cmd);
                    }
                    continue;
                }
                let data = grid.data();
                let rows: Result<Vec<Change>, String> = (at..=last)
                    .map(|row| {
                        shift(row).map(|f| Change {
                            key: (row, col),
                            old: data.edit(row, col).cloned(),
                            new: Some(CellEdit {
                                input: format!("={f}").into(),
                                value: Value::Empty,
                                formula: true,
                                array: None,
                            }),
                            old_fmt: data.overlay.fmt.get(&(row, col)).cloned(),
                            new_fmt: data.overlay.fmt.get(&(row, col)).cloned(),
                        })
                    })
                    .collect();
                if let Ok(changes) = rows {
                    let cmd = Command::Cells {
                        sheet,
                        changes,
                        appended: (data.overlay.appended, data.overlay.appended),
                    };
                    self.apply(&cmd, true);
                    out.push(cmd);
                }
            }
        }
        out
    }
}

fn replace(tables: &[ListObject], at: usize, new: ListObject) -> Vec<ListObject> {
    let mut v = tables.to_vec();
    v[at] = new;
    v
}

// ---------------------------------------------------------------------------------------------
// Paste and fill next to a table.

/// How a paste or fill grows a table (see [`Document::bulk_growth`]).
pub(crate) struct BulkGrowth {
    /// Index into `Document::tables`.
    table: usize,
    /// True: rows were added below the table; false: columns were added to its right.
    rows: bool,
    /// The cells the table gains (all new rows across its width, or all new columns down its
    /// height), in logical coordinates.
    area: CellRange,
    /// Whether the new cells inherit the table's formats; false when the paste brought formats
    /// of its own.
    pub(crate) inherit: bool,
}

impl Document {
    /// The growth a paste or fill that writes `written` (view coordinates) causes, if any:
    /// as in Excel, `written` must touch the row just below a table (or the column just right
    /// of it) and cover the table's full width (height), starting at the table's data rows
    /// (columns). Nothing grows for a table with a totals row (downwards), in a sorted or
    /// filtered view, off the sheet, when the added cells (or `written`) would run into
    /// another table, or when the added cells cross the edge of a merged cell.
    pub(crate) fn bulk_growth(&self, sheet: SheetId, written: CellRange) -> Option<BulkGrowth> {
        if self.tables.is_empty() {
            return None;
        }
        let sh = self.shared.sheet(sheet)?;
        let data = {
            let st = sh.state.read().ok()?;
            if st.view.is_some() {
                return None;
            }
            st.data.clone()
        };
        let merges = data.merges();
        let (max_row, max_col) = (vg_formula::MAX_ROW, vg_formula::MAX_COL);
        for (i, t) in self
            .tables
            .iter()
            .enumerate()
            .filter(|(_, t)| t.sheet == sheet)
        {
            let tr = t.range;
            let area = if t.totals_rows == 0
                && written.c0 <= tr.c0
                && written.c1 >= tr.c1
                && written.r1 > tr.r1
                && written.r0 <= tr.r1 + 1
                && written.r0 >= tr.r0 + t.header_rows as u64
                && tr.r1 + 1 < max_row
            {
                CellRange {
                    r0: tr.r1 + 1,
                    r1: written.r1.min(max_row - 1),
                    ..tr
                }
            } else if written.r0 <= tr.r0
                && written.r1 >= tr.r1
                && written.c1 > tr.c1
                && written.c0 <= tr.c1 + 1
                && written.c0 >= tr.c0
                && (tr.c1 as u64) + 1 < max_col
            {
                CellRange {
                    c0: tr.c1 + 1,
                    c1: written.c1.min((max_col - 1) as Col),
                    ..tr
                }
            } else {
                continue;
            };
            let rows = area.c0 == tr.c0 && area.c1 == tr.c1;
            let clear_of_tables = !self
                .tables
                .iter()
                .enumerate()
                .any(|(j, o)| j != i && o.sheet == sheet && overlaps(o.range, written));
            let crosses_merge = merges
                .query(area.r0..area.r1 + 1, area.c0..area.c1 + 1)
                .any(|m| {
                    !(area.r0 <= m.r0 && m.r1 <= area.r1 && area.c0 <= m.c0 && m.c1 <= area.c1)
                });
            if clear_of_tables && !crosses_merge {
                return Some(BulkGrowth {
                    table: i,
                    rows,
                    area,
                    inherit: true,
                });
            }
        }
        None
    }

    /// Records `cmd` (already applied) as one undo step together with the table growth `g`
    /// that follows it, if any.
    pub(crate) fn record_with_growth(
        &mut self,
        sheet: SheetId,
        g: Option<BulkGrowth>,
        cmd: Command,
    ) -> Result<(), DocError> {
        let Some(g) = g else {
            self.record(cmd);
            return Ok(());
        };
        match self.grow_table_bulk(sheet, &g) {
            Ok(more) if more.is_empty() => {
                self.record(cmd);
                Ok(())
            }
            Ok(mut more) => {
                more.insert(0, cmd);
                self.record(Command::Group(more));
                Ok(())
            }
            Err(e) => {
                // The edit itself stands (and can be undone) even though the table did not grow.
                self.record(cmd);
                Err(e)
            }
        }
    }

    /// Applies the growth `g` after the paste or fill that caused it: the table's range grows
    /// (new columns are named after the header cells that were written, else `ColumnN`, and the
    /// header cells then show the name), and the cells of the new rows that are still blank
    /// take the formula of their calculated column. Returns the applied commands.
    fn grow_table_bulk(
        &mut self,
        sheet: SheetId,
        g: &BulkGrowth,
    ) -> Result<Vec<Command>, DocError> {
        let mut out = Vec::new();
        let Some(t) = self.tables.get(g.table).cloned() else {
            return Ok(out);
        };
        let sheet_grid = self.shared.sheet(sheet).ok_or_else(poisoned)?;
        let (data, blocks) = {
            let st = sheet_grid.state.read().map_err(|_| poisoned())?;
            (st.data.clone(), st.blocks.clone())
        };
        let mut nt = t.clone();
        // Header cells whose text is not the column's name: (cell, name).
        let mut headers: Vec<((Row, Col), String)> = Vec::new();
        if g.rows {
            nt.range.r1 = g.area.r1;
        } else {
            nt.range.c1 = g.area.c1;
            for col in g.area.c0..=g.area.c1 {
                let typed = (t.header_rows > 0)
                    .then(|| match data.value(t.range.r0, col) {
                        Value::Text(s) if !s.is_empty() => Some(s.to_string()),
                        Value::Number(x) => Some(vg_core::header_number_text(x)),
                        _ => None,
                    })
                    .flatten();
                let taken = |n: &str| {
                    nt.columns
                        .iter()
                        .flat_map(|c| std::iter::once(&c.name).chain(&c.aliases))
                        .chain(&nt.removed_columns)
                        .any(|x| x.eq_ignore_ascii_case(n))
                };
                let name = match typed.clone() {
                    Some(n) if !taken(&n) => n,
                    _ => (1..)
                        .map(|k| format!("Column{k}"))
                        .find(|n| !taken(n))
                        .unwrap_or_default(),
                };
                if t.header_rows > 0 && typed.as_deref() != Some(name.as_str()) {
                    headers.push(((t.range.r0, col), name.clone()));
                }
                nt.columns.push(ListColumn {
                    name,
                    ..Default::default()
                });
            }
        }
        let cmd = Command::Structure(Arc::new(crate::structure::StructureChange {
            sheets: Vec::new(),
            names: None,
            tables: Some((
                self.tables.clone(),
                replace(&self.tables, g.table, nt.clone()),
            )),
            charts: None,
            pivots: None,
        }));
        self.apply(&cmd, true);
        self.after_apply(&cmd, true);
        out.push(cmd);

        let mut changes = Vec::new();
        let mut put = |key: (Row, Col), edit: CellEdit| {
            changes.push(Change {
                key,
                old: data.edit(key.0, key.1).cloned(),
                new: Some(edit),
                old_fmt: data.overlay.fmt.get(&key).cloned(),
                new_fmt: data.overlay.fmt.get(&key).cloned(),
            });
        };
        let blank = |r: Row, c: Col| {
            data.value(r, c) == Value::Empty
                && data.edit(r, c).is_none_or(|e| e.input.is_empty())
                && !blocks
                    .iter()
                    .any(|b| b.range.contains(CellRef { row: r, col: c }))
        };
        // Calculated columns fill the blank cells of the new rows. Skipped beyond the size
        // limit of one operation (the table still grows).
        let cells = g.area.rows().saturating_mul(g.area.cols() as u64);
        if g.rows && cells <= crate::MAX_CELL_OP {
            let last_old = t.data_rows().map(|(_, last)| last);
            for (i, c) in nt.columns.iter().enumerate() {
                let col = nt.range.c0 + i as Col;
                let Some(stored) = c
                    .formula
                    .as_deref()
                    .map(str::trim)
                    .filter(|f| !f.is_empty())
                else {
                    continue;
                };
                // As Excel extends a calculated column: from the formula of the last old data
                // row's cell. The stored text (written for the first data row) is used only
                // when that cell has no formula.
                let above = last_old.and_then(|last| {
                    GridModel::edit_text(&*sheet_grid, last, col)
                        .strip_prefix('=')
                        .map(|b| (b.to_string(), last))
                });
                let (base, from) = above.unwrap_or_else(|| {
                    (
                        stored.strip_prefix('=').unwrap_or(stored).to_string(),
                        nt.range.r0 + nt.header_rows as u64,
                    )
                });
                for row in g.area.r0..=g.area.r1 {
                    if !blank(row, col) {
                        continue;
                    }
                    let Ok(f) =
                        self.shared
                            .backend
                            .shift_formula(&base, row as i64 - from as i64, 0)
                    else {
                        break;
                    };
                    put(
                        (row, col),
                        CellEdit {
                            input: format!("={f}").into(),
                            value: Value::Empty,
                            formula: true,
                            array: None,
                        },
                    );
                }
            }
        }
        for ((row, col), name) in headers {
            let plain = matches!(
                self.shared.backend.parse_entry(&name, self.shared.date_system()),
                vg_numfmt::Entry::Text(ref t) if t == &name
            );
            put(
                (row, col),
                CellEdit {
                    input: if plain {
                        name.as_str().into()
                    } else {
                        format!("'{name}").into()
                    },
                    value: Value::Text(name.as_str().into()),
                    formula: false,
                    array: None,
                },
            );
        }
        let area = g.area;
        let last = t.data_rows().map(|(_, last)| last);
        let src_col = t.range.c1;
        let (rows, inherit) = (g.rows, g.inherit);
        let pairs = (area.r0..=area.r1)
            .filter(|_| inherit)
            .flat_map(move |row| {
                (area.c0..=area.c1).filter_map(move |col| {
                    let src = if rows { (last?, col) } else { (row, src_col) };
                    Some(((row, col), src))
                })
            });
        self.finish_growth(sheet, data, changes, pairs, &mut out);
        Ok(out)
    }
}
