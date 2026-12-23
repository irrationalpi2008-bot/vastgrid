//! Excel's "include new rows and columns in table" AutoCorrect behaviour for typed edits.
//!
//! What is done (`Document::set_cell` only: one typed cell, never paste, fill or clear):
//! - Typing into an empty cell directly below a table's last row, in one of the table's
//!   columns, adds a row to the table. Directly right of the last column, in the header row or
//!   a data row, adds a column: named after the typed text when typed in the header row,
//!   otherwise `ColumnN` (and the header cell then shows that name). Anything that is not a
//!   plain empty-to-value edit does not grow a table: clearing a cell, typing over a filled
//!   one, typing in a sorted or filtered view, or typing where the new row or column would not
//!   be otherwise empty or would run into another table or off the sheet.
//! - Columns with a calculated-column formula fill the new row with it (the formula text of
//!   `ListColumn::formula`, used as is: structured references are position independent; a
//!   formula with plain cell references is not shifted). The typed column keeps what was
//!   typed.
//! - With a totals row, the row below the table is under the totals row. The new row is
//!   inserted where the totals row is (as an ordinary row insert, so the rows below move
//!   down with it) and the typed value goes into it, the totals row moving down. If that insert
//!   is refused (file still loading, formula scan pending) the edit is made without growing.
//! - The growth and the edit are one undo step. The engine learns the new table range at once,
//!   so `T[Col]`, `T[#All]` and calculated columns recalculate.
use crate::overlay::CellEdit;
use crate::undo::{Change, Command};
use crate::{poisoned, DocError, Document};
use std::sync::Arc;
use vg_core::{CellRange, CellRef, Col, ListColumn, ListObject, Row, SheetId, Value};

/// How a table grows for a typed cell.
pub(crate) enum Growth {
    /// One data row below the table (the typed cell is in it, or below the totals row).
    Row { table: usize },
    /// One column right of the table.
    Col { table: usize },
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
            if r == tr.r1 + 1 && col >= tr.c0 && col <= tr.c1 && tr.r1 + 1 < vg_formula::MAX_ROW {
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
                    return Some(Growth::Col { table: i });
                }
            }
        }
        None
    }

    /// Prepares a row growth below a totals row: inserts the data row where the totals row is
    /// and returns the insert's undo entry (taken off the stack, to be grouped with the edit)
    /// with the row the typed value goes to. None when the table has no totals row (the typed
    /// row is the new one) or the insert is refused.
    pub(crate) fn insert_before_totals(
        &mut self,
        sheet: SheetId,
        g: &Growth,
    ) -> Option<(Command, Row)> {
        let Growth::Row { table } = g else {
            return None;
        };
        let t = self.tables.get(*table)?;
        if t.totals_rows == 0 {
            return None;
        }
        let at = t.range.r1;
        let depth = self.undo.len();
        self.insert_rows(sheet, at, 1).ok()?;
        if self.undo.len() != depth + 1 {
            return None;
        }
        Some((self.undo.pop()?, at))
    }

    /// Grows the table for the typed cell (`cmd`, already applied) and fills the new row's
    /// calculated columns; the commands are applied and returned for the undo step.
    /// `inserted` says the table already grew by the row insert of `insert_before_totals`.
    pub(crate) fn grow_table(
        &mut self,
        sheet: SheetId,
        g: &Growth,
        at: (Row, Col),
        inserted: bool,
    ) -> Result<Vec<Command>, DocError> {
        let mut out = Vec::new();
        let (table, is_row) = match g {
            Growth::Row { table } => (*table, true),
            Growth::Col { table } => (*table, false),
        };
        let Some(t) = self.tables.get(table).cloned() else {
            return Ok(out);
        };
        let mut nt = t.clone();
        let mut header_text: Option<(CellRef, String)> = None;
        if is_row {
            if !inserted {
                nt.range.r1 += 1;
            }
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
        if !inserted || !is_row {
            let cmd = Command::Structure(Arc::new(crate::structure::StructureChange {
                sheets: Vec::new(),
                names: None,
                tables: Some((
                    self.tables.clone(),
                    replace(&self.tables, table, nt.clone()),
                )),
            }));
            self.apply(&cmd, true);
            self.after_apply(&cmd, true);
            out.push(cmd);
        }
        // Cells: the calculated columns of a new row, the header name of a new column.
        let data = self.shared.sheet(sheet).ok_or_else(poisoned)?.data();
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
                put(
                    (at.0, col),
                    CellEdit {
                        input: format!("={f}").into(),
                        value: Value::Empty,
                        formula: true,
                    },
                );
            }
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
                },
            );
        }
        if !changes.is_empty() {
            let cmd = Command::Cells {
                sheet,
                changes,
                appended: (data.overlay.appended, data.overlay.appended),
            };
            self.apply(&cmd, true);
            out.push(cmd);
        }
        Ok(out)
    }
}

fn replace(tables: &[ListObject], at: usize, new: ListObject) -> Vec<ListObject> {
    let mut v = tables.to_vec();
    v[at] = new;
    v
}

impl Document {
    /// Whether the table a row growth is for has a totals row.
    pub(crate) fn row_growth_has_totals(&self, g: &Growth) -> bool {
        matches!(g, Growth::Row { table } if self.tables.get(*table).is_some_and(|t| t.totals_rows > 0))
    }
}
