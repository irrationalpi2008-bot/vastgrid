//! Save pipeline input: a `SheetFeed` over (source + overlay + view + computed formula values).
use crate::backend::Backend;
use crate::calc::{Calc, Provider};
use crate::overlay::LogicalTable;
use crate::shared::Block;
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use vg_core::{
    ArrayFormula, Cancel, CellRef, CellXf, Col, CoreError, OutCell, Raw, Result, Row, RowMap,
    SheetFeed, SheetId, StyleId, StyleSheet, Value,
};

/// Output order of a feed.
#[derive(Clone)]
pub enum Order {
    /// All logical rows in source order.
    All,
    /// The rows of a view (filter/sort), in view order.
    View(RowMap),
}

/// Number-format overrides mapped to output styles (appended to a copy of the source styles).
pub struct OutStyles {
    pub styles: StyleSheet,
    by_code: FxHashMap<Arc<str>, StyleId>,
}

impl OutStyles {
    pub fn new(base: &StyleSheet) -> OutStyles {
        let mut styles = base.clone();
        if styles.xfs.is_empty() {
            styles.xfs.push(CellXf::default());
        }
        OutStyles {
            styles,
            by_code: FxHashMap::default(),
        }
    }

    /// Registers a number-format code (built-in codes reuse their id).
    pub fn add(&mut self, code: &Arc<str>, backend: &dyn Backend) -> StyleId {
        if let Some(&s) = self.by_code.get(code) {
            return s;
        }
        let builtin = (0..164u32).find(|&id| backend.builtin_code(id) == Some(&**code));
        let numfmt_id = match builtin {
            Some(id) => id,
            None => match self.styles.custom_numfmts.iter().find(|(_, c)| c == code) {
                Some((id, _)) => *id,
                None => {
                    let id = self
                        .styles
                        .custom_numfmts
                        .iter()
                        .map(|(i, _)| *i + 1)
                        .max()
                        .unwrap_or(164)
                        .max(164);
                    self.styles.custom_numfmts.push((id, code.clone()));
                    id
                }
            },
        };
        let xf = CellXf {
            numfmt_id,
            ..CellXf::default()
        };
        let sid = match self.styles.xfs.iter().position(|x| *x == xf) {
            Some(i) => i as StyleId,
            None => {
                self.styles.xfs.push(xf);
                (self.styles.xfs.len() - 1) as StyleId
            }
        };
        self.by_code.insert(code.clone(), sid);
        sid
    }

    pub fn get(&self, code: &Arc<str>) -> Option<StyleId> {
        self.by_code.get(code).copied()
    }
}

pub struct SaveFeed<'a> {
    pub name: String,
    pub sheet: SheetId,
    pub data: Arc<LogicalTable>,
    pub order: Order,
    pub blocks: Vec<Block>,
    /// Only needed when `blocks` is non-empty (virtual cells are evaluated while streaming).
    pub calc: Option<&'a Mutex<Calc>>,
    pub provider: Option<Provider>,
    pub styles: Option<&'a OutStyles>,
    pub backend: &'a dyn Backend,
    pub with_header: bool,
    /// Write formulas with structured references as their values: the rows are written in
    /// another order (an exported view) and the workbook's tables are not.
    pub values_for_tables: bool,
}

/// Whether formula text has a structured reference.
fn structured(text: &str, sheet: SheetId) -> bool {
    text.contains('[')
        && vg_formula::parse(
            text,
            &vg_formula::ParseCtx {
                sheet,
                sheet_names: Vec::new(),
            },
        )
        .is_ok_and(|e| vg_formula::has_table_refs(&e))
}

impl SaveFeed<'_> {
    fn logical(&self, i: u64) -> Row {
        match &self.order {
            Order::All => i,
            Order::View(m) => m.get(i),
        }
    }

    /// Array range of an array formula anchored at logical (r, c): a dynamic array's current
    /// spill, or a legacy (Ctrl+Shift+Enter) array formula's fixed range. Only in source
    /// order, where output rows are logical rows: a view reorders rows, so a spill's extent
    /// no longer is a range of the output. The other cells of the range keep their cached
    /// values.
    fn spill_array(&self, r: Row, c: Col) -> Option<ArrayFormula> {
        if !matches!(self.order, Order::All) {
            return None;
        }
        let spill = &self.data.overlay.spill;
        let &(last_row, last_col) = spill.anchors.get(&(r, c))?;
        Some(ArrayFormula {
            first_row: r,
            first_col: c,
            last_row,
            last_col,
            dynamic: !spill.fixed.contains(&(r, c)),
        })
    }

    fn block_value(&self, at: CellRef) -> Value {
        match (self.calc, &self.provider) {
            (Some(calc), Some(p)) => calc
                .lock()
                .map(|mut c| c.f.ensure(p, self.sheet, at))
                .unwrap_or(Value::Error(vg_core::ErrorKind::Calc)),
            _ => Value::Empty,
        }
    }

    fn emit_row(
        &self,
        out_row: Row,
        r: Row,
        cells: &[Raw<'_>],
        f: &mut dyn FnMut(Row, &[OutCell<'_>]),
    ) {
        let mut row: Vec<OutCell<'_>> = Vec::with_capacity(cells.len());
        let mut owned: Vec<(usize, Value, String)> = Vec::new();
        let src_rows = self.data.src_rows();
        for (k, raw) in cells.iter().enumerate() {
            let c = k as Col;
            let style = match (self.styles, self.data.fmt_override(r, c)) {
                (Some(s), Some(code)) => s.get(code).unwrap_or(0),
                _ => self.data.style_in(src_rows, r, c),
            };
            let at = CellRef { row: r, col: c };
            let block = if !self.blocks.is_empty() && self.data.edit(r, c).is_none() {
                self.blocks.iter().rev().find(|b| b.range.contains(at))
            } else {
                None
            };
            if let Some(b) = block {
                let text = self
                    .backend
                    .shift_formula(
                        &b.anchor,
                        r as i64 - b.range.r0 as i64,
                        c as i64 - b.range.c0 as i64,
                    )
                    .unwrap_or_else(|_| b.anchor.clone());
                owned.push((k, self.block_value(at), text));
                row.push(OutCell {
                    value: Raw::Empty,
                    formula: None,
                    style,
                    array: None,
                });
                continue;
            }
            let formula = self
                .data
                .formula_in(src_rows, r, c)
                .filter(|f| !(self.values_for_tables && structured(f, self.sheet)));
            let array = if formula.is_some() {
                self.spill_array(r, c)
            } else {
                None
            };
            row.push(OutCell {
                value: raw.clone(),
                formula,
                style,
                array,
            });
        }
        for (k, v, text) in &owned {
            let keep = !(self.values_for_tables && structured(text, self.sheet));
            row[*k] = OutCell {
                value: Raw::from(v),
                formula: keep.then_some(Cow::Borrowed(text.as_str())),
                style: row[*k].style,
                array: None,
            };
        }
        f(out_row, &row);
    }
}

impl SheetFeed for SaveFeed<'_> {
    fn name(&self) -> &str {
        &self.name
    }
    fn cols(&self) -> Col {
        self.data.cols()
    }
    fn rows(&self) -> u64 {
        match &self.order {
            Order::All => self.data.rows(),
            Order::View(m) => m.len(),
        }
    }
    fn header(&self) -> Option<Vec<String>> {
        if !self.with_header {
            return None;
        }
        Some(
            (0..self.cols())
                .map(|c| vg_core::TableSource::header(&*self.data, c).into_owned())
                .collect(),
        )
    }
    fn for_each_row(&self, cancel: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()> {
        let n = self.rows();
        let cols = 0..self.cols();
        let mut i = 0u64;
        while i < n {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            // Group up to 4096 output rows into runs of consecutive logical rows.
            let end = (i + 4096).min(n);
            let mut k = i;
            while k < end {
                let start = self.logical(k);
                let mut len = 1;
                while k + len < end && self.logical(k + len) == start + len {
                    len += 1;
                }
                let base_out = k;
                vg_core::TableSource::read(
                    &*self.data,
                    start..start + len,
                    cols.clone(),
                    &mut |r, cells| {
                        self.emit_row(base_out + (r - start), r, cells, f);
                    },
                )?;
                k += len;
            }
            i = end;
        }
        Ok(())
    }
}
