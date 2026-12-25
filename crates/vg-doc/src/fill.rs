//! Fill down/up/right/left (Ctrl+D / Ctrl+R) and the fill-handle drag with Excel's series
//! detection ([`Document::fill_series`]). The detector itself is pure and lives in
//! [`series_preview`] so a UI can preview a drag.
//!
//! Rows are VIEW rows (as for `set_cell`): in a filtered or sorted view only the rows of the
//! view are filled, like Excel fills only visible rows. Formulas are shifted by the distance
//! between source rows (the cells they really reference), like `fill_down`.
use crate::grid::{plain_text, style_code};
use crate::overlay::{CellEdit, LogicalTable};
use crate::shared::Block;
use crate::undo::{Change, Command};
use crate::{poisoned, DocError, Document, BLOCK_MIN_ROWS, MAX_CELL_OP};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::TableSource as _;
use vg_core::{CellRange, CellRef, Col, DateSystem, Row, SheetId, StyleSheet, Value};
use vg_numfmt::Entry;

mod series;

pub use series::{num_kind_of_format, series_preview, FillMode, FillSeed, NumKind};
use series::{Gen, Plan};

/// Direction of a fill: the seed is the first row (Down), last row (Up), first column (Right)
/// or last column (Left) of the filled range.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum FillDir {
    /// Ctrl+D: copy the top row downwards.
    Down,
    /// Fill Up: copy the bottom row upwards.
    Up,
    /// Ctrl+R: copy the leftmost column to the right.
    Right,
    /// Fill Left: copy the rightmost column to the left.
    Left,
}

impl FillDir {
    fn vertical(self) -> bool {
        matches!(self, FillDir::Down | FillDir::Up)
    }
    fn backward(self) -> bool {
        matches!(self, FillDir::Up | FillDir::Left)
    }
}

/// Everything the fill needs to know about one seed cell.
struct SeedInfo {
    seed: FillSeed,
    /// Formula text without '='.
    formula: Option<String>,
    /// Edit to clone for a copy (non-formula edits only).
    edit: Option<CellEdit>,
    /// Number format for filled cells: the effective format of the seed (override, column
    /// or source style), else the auto format of a numeric source text.
    out_code: Option<Arc<str>>,
    /// The seed's format (copied to the filled cells).
    style: vg_core::StyleId,
}

/// The direction `target` extends `source` in, or None when they are equal.
fn direction(source: CellRange, target: CellRange) -> Result<Option<FillDir>, DocError> {
    let bad = || {
        DocError::Unsupported(
            "the fill target must contain the source and extend it in one direction".into(),
        )
    };
    if source.r0 > source.r1 || source.c0 > source.c1 {
        return Err(bad());
    }
    let same_cols = source.c0 == target.c0 && source.c1 == target.c1;
    let same_rows = source.r0 == target.r0 && source.r1 == target.r1;
    Ok(match (same_rows, same_cols) {
        (true, true) => None,
        (false, true) if target.r0 == source.r0 && target.r1 > source.r1 => Some(FillDir::Down),
        (false, true) if target.r1 == source.r1 && target.r0 < source.r0 => Some(FillDir::Up),
        (true, false) if target.c0 == source.c0 && target.c1 > source.c1 => Some(FillDir::Right),
        (true, false) if target.c1 == source.c1 && target.c0 < source.c0 => Some(FillDir::Left),
        _ => return Err(bad()),
    })
}

/// Typed-input text for a generated number (what the editor shows for the cell).
fn number_input(n: f64, kind: NumKind, doc: &Document, sys: DateSystem) -> Arc<str> {
    let whole_minutes = ((n * 1440.0) - (n * 1440.0).round()).abs() < 1e-6;
    let code = match kind {
        NumKind::Plain => None,
        NumKind::Date if n >= 1.0 => Some("m/d/yyyy"),
        NumKind::DateTime if n >= 1.0 && whole_minutes => Some("m/d/yyyy h:mm"),
        NumKind::DateTime if n >= 1.0 => Some("m/d/yyyy h:mm:ss"),
        NumKind::Time if (0.0..1.0).contains(&n) && whole_minutes => Some("h:mm"),
        NumKind::Time if (0.0..1.0).contains(&n) => Some("h:mm:ss"),
        _ => None,
    };
    if let Some(code) = code {
        let t = doc.shared.backend.format(&Value::Number(n), code, sys).text;
        if !t.is_empty() && !t.starts_with('#') {
            return t.into();
        }
    }
    plain_text(&Value::Number(n)).into()
}

impl Document {
    /// Ctrl+R: copies the leftmost column of `range` across it (formulas shifted, number
    /// formats copied), as one undo step. A one-column range copies the column to its left.
    pub fn fill_right(&mut self, sheet: SheetId, range: CellRange) -> Result<(), DocError> {
        self.fill_copy(sheet, range, FillDir::Right)
    }

    /// Fill Down/Up/Right/Left: copies the seed row/column of `range` (see [`FillDir`])
    /// over the rest of it with formulas shifted and number formats copied, as one undo step.
    /// A range one cell deep copies the neighbouring row/column into it (Ctrl+D on one row
    /// copies the row above). Downward formula fills of more than `BLOCK_MIN_ROWS` rows in an
    /// unsorted, unfiltered view become a virtual calculated column (see `fill_down`); other
    /// fills are limited to `MAX_CELL_OP` cells.
    pub fn fill_copy(
        &mut self,
        sheet: SheetId,
        range: CellRange,
        dir: FillDir,
    ) -> Result<(), DocError> {
        let mut seed = range;
        let mut target = range;
        match dir {
            FillDir::Down if range.r0 == range.r1 => {
                if range.r0 == 0 {
                    return Ok(());
                }
                seed.r0 -= 1;
                seed.r1 = seed.r0;
                target.r0 = seed.r0;
            }
            FillDir::Down => seed.r1 = seed.r0,
            FillDir::Up if range.r0 == range.r1 => {
                seed.r0 += 1;
                seed.r1 = seed.r0;
                target.r1 = seed.r1;
            }
            FillDir::Up => seed.r0 = seed.r1,
            FillDir::Right if range.c0 == range.c1 => {
                if range.c0 == 0 {
                    return Ok(());
                }
                seed.c0 -= 1;
                seed.c1 = seed.c0;
                target.c0 = seed.c0;
            }
            FillDir::Right => seed.c1 = seed.c0,
            FillDir::Left if range.c0 == range.c1 => {
                seed.c0 += 1;
                seed.c1 = seed.c0;
                target.c1 = seed.c1;
            }
            FillDir::Left => seed.c0 = seed.c1,
        }
        self.fill_lines(sheet, seed, target, dir, FillMode::Copy)
    }

    /// Fill-handle drag from `source` to `target` (which contains `source` and extends it
    /// down, up, right or left; anything else is rejected). Each column (vertical drag) or
    /// row (horizontal drag) is extended independently from its seed cells following Excel's
    /// AutoFill rules for `mode` (see [`series_preview`]); formulas are copied with shifted
    /// references, number formats are copied from the seed cells. One undo step; filling
    /// past the last row appends rows (refused while the file is still loading).
    pub fn fill_series(
        &mut self,
        sheet: SheetId,
        source: CellRange,
        target: CellRange,
        mode: FillMode,
    ) -> Result<(), DocError> {
        match direction(source, target)? {
            None => Ok(()),
            Some(dir) => self.fill_lines(sheet, source, target, dir, mode),
        }
    }

    fn read_seed(
        &self,
        sheet: SheetId,
        data: &LogicalTable,
        blocks: &[Block],
        (r, c): (Row, Col),
        styles: &StyleSheet,
        kinds: &mut FxHashMap<Arc<str>, NumKind>,
    ) -> Result<SeedInfo, DocError> {
        let backend = &*self.shared.backend;
        let sys = self.shared.date_system();
        let edit = data.edit(r, c);
        let mut formula = None;
        let mut value = data.value(r, c);
        let mut coerced_fmt: Option<Arc<str>> = None;
        match edit {
            Some(e) if e.formula => formula = Some(e.input[1..].to_string()),
            Some(_) => {}
            None => {
                let block = blocks
                    .iter()
                    .rev()
                    .find(|b| b.range.contains(CellRef { row: r, col: c }));
                if let Some(b) = block {
                    formula = Some(
                        backend
                            .shift_formula(
                                &b.anchor,
                                r as i64 - b.range.r0 as i64,
                                c as i64 - b.range.c0 as i64,
                            )
                            .map_err(DocError::Parse)?,
                    );
                    value = Value::Empty;
                } else if let Some(f) = data.formula_shown(r, c, sheet, &self.shared.range_names())
                {
                    formula = Some(f.into_owned());
                } else if let Value::Text(s) = &value {
                    // Untyped source text (CSV): numbers and dates count as what they look like.
                    let rule = self.shared.csv_rule();
                    match backend.parse_entry(s, sys) {
                        Entry::Number(n, auto)
                            if !rule.is_some_and(|rule| rule.keeps_text(data, r, c, s)) =>
                        {
                            value = Value::Number(n);
                            coerced_fmt = auto.map(Arc::from);
                        }
                        _ => {}
                    }
                }
            }
        }
        let code = data
            .fmt_override(r, c)
            .cloned()
            .or_else(|| style_code(styles, backend, data.style(r, c)));
        let out_code = code.or(coerced_fmt);
        let num = match &out_code {
            Some(code) => *kinds
                .entry(code.clone())
                .or_insert_with(|| num_kind_of_format(code)),
            None => NumKind::Plain,
        };
        Ok(SeedInfo {
            seed: FillSeed {
                value: if formula.is_some() {
                    edit.map_or(Value::Empty, |e| e.value.clone())
                } else {
                    value
                },
                num,
                formula: formula.is_some(),
            },
            formula,
            edit: edit.filter(|e| !e.formula).cloned(),
            out_code,
            style: data.style(r, c),
        })
    }

    /// Core of every fill: `seed` is the seed block, `target` the whole filled range.
    fn fill_lines(
        &mut self,
        sheet: SheetId,
        seed: CellRange,
        target: CellRange,
        dir: FillDir,
        mode: FillMode,
    ) -> Result<(), DocError> {
        let sh = self.sheet(sheet)?;
        let vertical = dir.vertical();
        let (k, n, lines) = if vertical {
            (
                seed.r1 - seed.r0 + 1,
                (target.r1 - target.r0) - (seed.r1 - seed.r0),
                u64::from(seed.cols()),
            )
        } else {
            (
                u64::from(seed.c1 - seed.c0 + 1),
                u64::from((target.c1 - target.c0) - (seed.c1 - seed.c0)),
                seed.r1 - seed.r0 + 1,
            )
        };
        if n == 0 {
            return Ok(());
        }
        if k.saturating_mul(lines) > MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "filling from more than {MAX_CELL_OP} seed cells"
            )));
        }
        // Seed rows (vertical) or line rows (horizontal), in logical coordinates.
        // The cells the fill writes: the target without the seed.
        let mut written = target;
        match dir {
            FillDir::Down => written.r0 = seed.r1 + 1,
            FillDir::Up => written.r1 = seed.r0.saturating_sub(1),
            FillDir::Right => written.c0 = seed.c1 + 1,
            FillDir::Left => written.c1 = seed.c0.saturating_sub(1),
        }
        let (data, blocks, identity, rows, wrows) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            let rows: Vec<Row> = (seed.r0..=seed.r1).map(|r| st.logical_row(r)).collect();
            let wrows: Vec<Row> = (written.r0..=written.r1)
                .map(|r| st.logical_row(r))
                .collect();
            (
                st.data.clone(),
                st.blocks.clone(),
                st.view.is_none(),
                rows,
                wrows,
            )
        };
        // Excel: "You can't change part of an array."
        crate::arrays::guard(&data, self.array_scan(), &wrows, written.c0..=written.c1)?;
        let styles = self.shared.style_sheet();
        let sys = self.shared.date_system();
        let mut kinds = FxHashMap::default();
        // seeds[line][position]
        let mut seeds: Vec<Vec<SeedInfo>> = Vec::with_capacity(lines as usize);
        if vertical {
            for c in seed.c0..=seed.c1 {
                let line = rows
                    .iter()
                    .map(|&r| self.read_seed(sheet, &data, &blocks, (r, c), &styles, &mut kinds))
                    .collect::<Result<Vec<_>, _>>()?;
                seeds.push(line);
            }
        } else {
            for &r in &rows {
                let line = (seed.c0..=seed.c1)
                    .map(|c| self.read_seed(sheet, &data, &blocks, (r, c), &styles, &mut kinds))
                    .collect::<Result<Vec<_>, _>>()?;
                seeds.push(line);
            }
        }
        let plans: Vec<Plan> = seeds
            .iter()
            .map(|line| {
                let s: Vec<FillSeed> = line.iter().map(|i| i.seed.clone()).collect();
                Plan::new(&s, mode, sys)
            })
            .collect();
        // Large downward formula copies keep the virtual calculated-column path.
        if dir == FillDir::Down
            && k == 1
            && identity
            && n > BLOCK_MIN_ROWS
            && plans.iter().all(Plan::all_copy)
            && seeds.iter().any(|l| l[0].formula.is_some())
        {
            return self.fill_down(
                sheet,
                CellRange {
                    r0: seed.r0,
                    c0: seed.c0,
                    r1: target.r1,
                    c1: seed.c1,
                },
            );
        }
        if n.saturating_mul(lines) > MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "filling more than {MAX_CELL_OP} cells"
            )));
        }
        // Target positions: (seed-relative position, view row or column), nearest first.
        let targets: Vec<(i64, u64)> = (0..n)
            .map(|t| {
                if dir.backward() {
                    let p = if vertical {
                        seed.r0
                    } else {
                        u64::from(seed.c0)
                    };
                    (-1 - t as i64, p - 1 - t)
                } else {
                    let p = if vertical {
                        seed.r1
                    } else {
                        u64::from(seed.c1)
                    };
                    (k as i64 + t as i64, p + 1 + t)
                }
            })
            .collect();
        let target_rows: Vec<Row> = if vertical {
            let st = sh.state.read().map_err(|_| poisoned())?;
            targets.iter().map(|&(_, v)| st.logical_row(v)).collect()
        } else {
            Vec::new()
        };
        let backend = self.shared.backend.clone();
        let in_block = |r: Row, c: Col| {
            blocks
                .iter()
                .any(|b| b.range.contains(CellRef { row: r, col: c }))
        };
        let mut changes = Vec::new();
        let mut style_items: FxHashMap<(Row, Col), vg_core::StyleId> = FxHashMap::default();
        let mut appended = data.overlay.appended;
        for (li, (line, plan)) in seeds.iter().zip(&plans).enumerate() {
            for (ti, &(pos, axis)) in targets.iter().enumerate() {
                let o = pos.rem_euclid(k as i64) as usize;
                let (r, c, seed_r, seed_c) = if vertical {
                    let c = seed.c0 + li as Col;
                    (target_rows[ti], c, rows[o], c)
                } else {
                    let r = rows[li];
                    (r, axis as Col, r, seed.c0 + o as Col)
                };
                let s = &line[o];
                style_items.insert((r, c), s.style);
                let (value_out, code) = match plan.at(pos) {
                    Gen::Copy(o) => {
                        let s = &line[o];
                        let new = match (&s.formula, &s.edit) {
                            (Some(f), _) => {
                                let shifted = backend
                                    .shift_formula(
                                        f,
                                        r as i64 - seed_r as i64,
                                        c as i64 - seed_c as i64,
                                    )
                                    .map_err(DocError::Parse)?;
                                Some(CellEdit {
                                    input: format!("={shifted}").into(),
                                    value: Value::Empty,
                                    formula: true,
                                    array: None,
                                })
                            }
                            (None, Some(e)) if !e.input.is_empty() => Some(e.clone()),
                            _ => match &s.seed.value {
                                Value::Empty => None,
                                Value::Number(x) => Some(CellEdit {
                                    input: number_input(*x, s.seed.num, self, sys),
                                    value: Value::Number(*x),
                                    formula: false,
                                    array: None,
                                }),
                                v => Some(CellEdit {
                                    input: plain_text(v).into(),
                                    value: v.clone(),
                                    formula: false,
                                    array: None,
                                }),
                            },
                        };
                        // A numeric source text copies as the number it shows, with its format.
                        (new, s.out_code.clone())
                    }
                    Gen::Value(v) => {
                        let new = match &v {
                            Value::Empty => None,
                            Value::Number(x) => Some(CellEdit {
                                input: number_input(*x, s.seed.num, self, sys),
                                value: v.clone(),
                                formula: false,
                                array: None,
                            }),
                            Value::Text(t) => {
                                let plain = matches!(backend.parse_entry(t, sys), Entry::Text(ref p) if p == &**t);
                                Some(CellEdit {
                                    input: if plain {
                                        t.clone()
                                    } else {
                                        format!("'{t}").into()
                                    },
                                    value: v.clone(),
                                    formula: false,
                                    array: None,
                                })
                            }
                            other => Some(CellEdit {
                                input: plain_text(other).into(),
                                value: other.clone(),
                                formula: false,
                                array: None,
                            }),
                        };
                        (new, s.out_code.clone())
                    }
                };
                let new = value_out.or_else(|| {
                    let under = r < data.src_rows() && data.src_value(r, c) != Value::Empty;
                    (under || in_block(r, c)).then(CellEdit::cleared)
                });
                let base = data
                    .overlay
                    .col_fmt
                    .get(&c)
                    .cloned()
                    .or_else(|| style_code(&styles, &*backend, s.style));
                let new_fmt = if code == base {
                    None
                } else {
                    Some(code.unwrap_or_else(|| "General".into()))
                };
                let old = data.edit(r, c).cloned();
                let old_fmt = data.overlay.fmt.get(&(r, c)).cloned();
                if old == new && old_fmt == new_fmt {
                    continue;
                }
                appended = appended.max(self.appended_for(&data, r)?);
                changes.push(Change {
                    key: (r, c),
                    old,
                    new,
                    old_fmt,
                    new_fmt,
                });
            }
        }
        let style_change = self.style_assign(&data, &style_items);
        if changes.is_empty() && appended == data.overlay.appended && style_change.cells.is_empty()
        {
            return Ok(());
        }
        {
            let mut calc = self.shared.calc.lock().map_err(|_| poisoned())?;
            for ch in &mut changes {
                let at = CellRef {
                    row: ch.key.0,
                    col: ch.key.1,
                };
                if let Some(e) = ch.new.as_mut().filter(|e| e.formula) {
                    if calc.f.set_formula(sheet, at, &e.input[1..]).is_err() {
                        // A shifted formula the engine refuses is kept as text (as paste does).
                        e.formula = false;
                        e.value = Value::Text(e.input.clone());
                    }
                }
            }
        }
        // Filling next to a table grows it (see the `autoexpand` module).
        let growth = self.bulk_growth(sheet, written);
        let mut cmds = vec![Command::Cells {
            sheet,
            changes,
            appended: (data.overlay.appended, appended),
        }];
        if !style_change.cells.is_empty() {
            cmds.push(Command::Style {
                sheet,
                change: style_change,
            });
        }
        let cmd = Command::Group(cmds);
        self.apply(&cmd, true);
        self.record_with_growth(sheet, growth, cmd)
    }
}

#[cfg(test)]
mod tests;
