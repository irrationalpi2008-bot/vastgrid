//! Save pipeline input: a `SheetFeed` over (source + overlay + view + computed formula values).
use crate::backend::Backend;
use crate::calc::{Calc, Provider};
use crate::overlay::{LogicalTable, SrcDefaults};
use crate::shared::{Block, TableText};
use rustc_hash::{FxHashMap, FxHashSet};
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
    /// Number-format code applied over a cell's own format.
    by_style_code: FxHashMap<(StyleId, Arc<str>), StyleId>,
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
            by_style_code: FxHashMap::default(),
        }
    }

    /// Registers number-format `code` applied over the format `base` (a cell with its own
    /// format whose number format the user changed keeps the rest of `base`).
    pub fn add_over(&mut self, base: StyleId, code: &Arc<str>, backend: &dyn Backend) -> StyleId {
        if base == 0 {
            return self.add(code, backend);
        }
        if let Some(&s) = self.by_style_code.get(&(base, code.clone())) {
            return s;
        }
        let numfmt_id = {
            let plain = self.add(code, backend);
            self.styles.xf(plain).numfmt_id
        };
        let mut xf = self.styles.xf(base);
        xf.numfmt_id = numfmt_id;
        let sid = match self.styles.xfs.iter().position(|x| *x == xf) {
            Some(i) => i as StyleId,
            None => {
                self.styles.xfs.push(xf);
                (self.styles.xfs.len() - 1) as StyleId
            }
        };
        self.by_style_code.insert((base, code.clone()), sid);
        sid
    }

    /// The output format of number-format `code` over `base`, if registered.
    pub fn get_over(&self, base: StyleId, code: &Arc<str>) -> Option<StyleId> {
        if base == 0 {
            return self.get(code);
        }
        self.by_style_code
            .get(&(base, code.clone()))
            .copied()
            .or_else(|| self.get(code))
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
    /// The sheet's visibility, written back to XLSX as it was read.
    pub state: vg_core::SheetState,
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
    /// Write formulas reading a table as their values: the rows are written in another
    /// order (an exported view) and the workbook's tables are not.
    pub values_for_tables: Option<&'a TableReaders>,
    /// Rewrites formula text for renamed and deleted table columns.
    pub table_text: Arc<TableText>,
    /// Which defined names stand for ranges (how a legacy formula is written back).
    pub range_names: Arc<crate::source::RangeNames>,
    /// Links left out of the file: the formulas written renumber the others.
    pub link_prune: Option<Arc<crate::links::LinkPrune>>,
    /// This sheet and the workbook's sheet names (to parse formula text).
    pub ctx: vg_formula::ParseCtx,
    /// An XLSX save of a CSV writes the numbers of the CSV as numbers (see [`crate::numbers`]).
    pub numbers: Option<CsvNumbers>,
    /// How an XLSX save writes references (see [`FileRefs`]).
    pub file_refs: Option<Arc<FileRefs>>,
}

/// What a [`SaveFeed`] needs to write the numbers of a CSV's sheet.
pub struct CsvNumbers {
    pub rule: crate::numbers::CsvRule,
    pub styles: Arc<crate::numbers::NumberStyles>,
    /// Header cells of Excel tables: Excel requires them to be text.
    pub keep_text: Vec<vg_core::CellRange>,
}

impl CsvNumbers {
    /// The number and style that source text `s` of cell (`r`, `c`) with style `own` is
    /// written with, None when it is written as text.
    fn cell(
        &self,
        data: &LogicalTable,
        (r, c): (Row, Col),
        s: &str,
        own: StyleId,
    ) -> Option<(f64, StyleId)> {
        let (n, shape) = self.rule.cell(data, r, c, s)?;
        let at = CellRef { row: r, col: c };
        if self.keep_text.iter().any(|h| h.contains(at)) {
            return None;
        }
        // A format the user gave the cell wins.
        let style = match data.fmt_override(r, c) {
            Some(_) => own,
            None => self.styles.over(own, shape),
        };
        Some((n, style))
    }
}

/// The references of formulas and defined names in an XLSX. A sheet written with a header row
/// (a CSV opened with headers) has its cells one row lower in the file than in the document, and
/// so are the references to them. No reference may point past the last row of a worksheet: a
/// range ends there, and one that starts later is `#REF!`.
pub struct FileRefs {
    /// The sheets written with a header row.
    pub sheets: Vec<SheetId>,
    pub names: Vec<String>,
    /// The tab order: the sheets a span covers.
    pub order: Vec<SheetId>,
    /// Set when a formula was written as its value (see [`FileRefs::splits_span`]).
    pub values_written: std::sync::atomic::AtomicBool,
}

impl FileRefs {
    const EDIT: vg_formula::RefEdit = vg_formula::RefEdit::InsertRows { at: 0, n: 1 };

    /// Formula `text` of sheet `own` as the file needs it, None when it stays as it is.
    fn formula(&self, text: &str, own: SheetId) -> Option<String> {
        self.apply(text, own, |t, target| {
            let ctx = self.ctx(own, target);
            crate::refs::adjust_formula(t, &ctx, &Self::EDIT)
                .ok()
                .flatten()
        })
    }

    /// Whether formula `text` of sheet `own` reads a span of sheets of which only some are
    /// written with a header row. The span names the same cells on every sheet, but in the file
    /// they are a row lower on some: no reference says that, so the value is written.
    fn splits_span(&self, text: &str, own: SheetId) -> bool {
        if self.sheets.is_empty() || !text.contains(':') || !text.contains('!') {
            return false;
        }
        let ctx = vg_formula::ParseCtx {
            sheet: own,
            sheet_names: self.names.clone(),
        };
        let Ok(e) = vg_formula::parse(text, &ctx) else {
            return false;
        };
        let place = |name: &str| {
            self.order.iter().position(|s| {
                let n = self.names.get(s.0 as usize);
                n.is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
        };
        let mut refs = Vec::new();
        crate::structure::collect_refs(&e, &mut refs);
        refs.iter().any(|r| {
            let (Some(a), Some(b)) = (&r.sheet, &r.sheet_end) else {
                return false;
            };
            // Whole columns are the same cells with and without a header row.
            if matches!(r.kind, vg_formula::RefKind::Cols { .. }) {
                return false;
            }
            let (Some(a), Some(b)) = (place(a), place(b)) else {
                return false;
            };
            let span = &self.order[a.min(b)..=a.max(b)];
            let moved = span.iter().filter(|s| self.sheets.contains(s)).count();
            moved > 0 && moved < span.len()
        })
    }

    /// The defined names as the file needs them.
    pub fn defined_names(&self, names: &[vg_core::DefinedName]) -> Vec<vg_core::DefinedName> {
        let moved = |d: &vg_core::DefinedName| {
            let (eq, body) = match d.refers_to.strip_prefix('=') {
                Some(b) => ("=", b),
                None => ("", d.refers_to.as_str()),
            };
            // Unqualified references in a workbook-scoped name match no sheet.
            let own = d.scope.unwrap_or(SheetId(u32::MAX));
            let text = self.apply(body, own, |t, target| {
                let ctx = self.ctx(own, target);
                crate::refs::adjust_name_formula(t, &ctx, &Self::EDIT)
                    .ok()
                    .flatten()
            })?;
            Some(vg_core::DefinedName {
                refers_to: format!("{eq}{text}"),
                ..d.clone()
            })
        };
        names
            .iter()
            .map(|d| moved(d).unwrap_or_else(|| d.clone()))
            .collect()
    }

    fn ctx(&self, own: SheetId, target: SheetId) -> crate::refs::RefCtx<'_> {
        crate::refs::RefCtx {
            formula_sheet: own,
            target_sheet: target,
            sheet_names: &self.names,
        }
    }

    fn apply(
        &self,
        text: &str,
        own: SheetId,
        f: impl Fn(&str, SheetId) -> Option<String>,
    ) -> Option<String> {
        let mut out: Option<String> = None;
        for &s in &self.sheets {
            if let Some(t) = f(out.as_deref().unwrap_or(text), s) {
                out = Some(t);
            }
        }
        let cur = out.as_deref().unwrap_or(text);
        // Rows past the last one have seven digits or more.
        if cur
            .as_bytes()
            .windows(7)
            .any(|w| w.iter().all(u8::is_ascii_digit))
        {
            let ctx = vg_formula::ParseCtx {
                sheet: own,
                sheet_names: self.names.clone(),
            };
            let max = vg_core::MAX_ROWS_XLSX - 1;
            if let Ok(Some(t)) = vg_formula::clamp_rows(cur, &ctx, max) {
                out = Some(t);
            }
        }
        out
    }
}

/// The names whose use reads an Excel table: the tables', and those of the defined names
/// whose definitions read one (directly or through other names). Upper case.
#[derive(Default)]
pub struct TableReaders {
    names: FxHashSet<String>,
}

impl TableReaders {
    pub fn new(
        tables: &[vg_core::ListObject],
        defined: &[vg_core::DefinedName],
        sheet_names: &[String],
    ) -> TableReaders {
        let mut names: FxHashSet<String> = tables.iter().map(|t| t.name.to_uppercase()).collect();
        let parsed: Vec<(String, Option<vg_formula::Expr>)> = defined
            .iter()
            .map(|d| {
                let ctx = vg_formula::ParseCtx {
                    sheet: d.scope.unwrap_or(SheetId(0)),
                    sheet_names: sheet_names.to_vec(),
                };
                let src = d.refers_to.strip_prefix('=').unwrap_or(&d.refers_to);
                (d.name.to_uppercase(), vg_formula::parse(src, &ctx).ok())
            })
            .collect();
        // Until no more names join (each round adds one at least, or stops).
        loop {
            let more: Vec<String> = parsed
                .iter()
                .filter(|(n, e)| {
                    !names.contains(n)
                        && e.as_ref().is_some_and(|e| {
                            vg_formula::reads_tables(e, &|x| names.contains(&x.to_uppercase()))
                        })
                })
                .map(|(n, _)| n.clone())
                .collect();
            if more.is_empty() {
                break;
            }
            names.extend(more);
        }
        TableReaders { names }
    }

    /// Whether the defined name `name` reads a table.
    pub fn name_reads(&self, name: &str) -> bool {
        self.names.contains(&name.to_uppercase())
    }

    /// Whether formula `text` (without '=') reads a table. Text that cannot be parsed does
    /// when it has a `[`.
    fn reads(&self, text: &str, ctx: &vg_formula::ParseCtx) -> bool {
        match vg_formula::parse(text, ctx) {
            Ok(e) => vg_formula::reads_tables(&e, &|x| self.name_reads(x)),
            Err(_) => text.contains('['),
        }
    }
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

    /// Array info of a typed (or filled) formula that spills nothing: the document evaluates
    /// those with Excel 365 array semantics, so one that needs them (range arithmetic, ...)
    /// is saved as a single-cell dynamic array (`cm="1"`); written as a plain formula, other
    /// engines would apply implicit intersection and change its result.
    ///
    /// A formula whose `@` operators are exactly the implicit intersection of the same
    /// formula without them (`vg_formula::legacy_form`: a legacy formula of the file after a
    /// structural edit or fill, or one typed that way) is written as Excel writes it: that
    /// plain formula without the `@`, which readers evaluate with implicit intersection. The
    /// text to write instead comes first then.
    fn one_cell_array(&self, text: &str, r: Row, c: Col) -> (Option<String>, Option<ArrayFormula>) {
        let Ok(e) = vg_formula::parse(text, &self.ctx) else {
            return (None, None);
        };
        let range_name = |n: &str| self.range_names.is_range(self.sheet, n);
        if let Some(plain) = vg_formula::legacy_form(&e, &range_name) {
            return (Some(vg_formula::print(&plain)), None);
        }
        // Names of single cells or constants are single values (`Rate*2` stays plain).
        let array = needs_array_eval_names(&e, &range_name).then_some(ArrayFormula {
            first_row: r,
            first_col: c,
            last_row: r,
            last_col: c,
            dynamic: true,
        });
        // `@x` and `A1#` as typed are not file syntax: files store `SINGLE(x)` and
        // `ANCHORARRAY(A1)` (prefixed `_xlfn.` by the writer), so such a formula is written
        // in the canonical file form.
        let file = typed_operators(&e).then(|| vg_formula::print(&e));
        (file, array)
    }

    /// What to write for formula `text` (without '=') of logical cell `at`: None to write
    /// the value only, `Some(None)` the text as it is, `Some(Some(t))` the text `t`.
    fn formula_out(&self, text: &str, at: CellRef) -> Option<Option<String>> {
        if let Some(r) = self.values_for_tables {
            if r.reads(text, &self.ctx) {
                return None;
            }
        }
        if let Some(f) = &self.file_refs {
            if f.splits_span(text, self.sheet) {
                f.values_written
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return None;
            }
        }
        let out = self.table_text.rewrite(text, &self.ctx, at);
        Some(self.renumber_links(text, out))
    }

    /// `out` (the rewritten `text`, None for `text` itself) with the links renumbered.
    fn renumber_links(&self, text: &str, out: Option<String>) -> Option<String> {
        let Some(p) = &self.link_prune else {
            return out;
        };
        let cur = out.as_deref().unwrap_or(text);
        if !cur.contains('[') {
            return out;
        }
        let new = p.renumber(cur);
        (new != text).then_some(new)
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
        defaults: Option<&SrcDefaults>,
        infer: &dyn Fn(Col) -> StyleId,
        past_data: bool,
        f: &mut dyn FnMut(Row, &[OutCell<'_>]),
    ) {
        let mut row: Vec<OutCell<'_>> = Vec::with_capacity(cells.len());
        let mut owned: Vec<(usize, Value, String)> = Vec::new();
        let mut rewritten: Vec<(usize, String)> = Vec::new();
        let src_rows = self.data.src_rows();
        for (k, raw) in cells.iter().enumerate() {
            let c = k as Col;
            let own = self.data.style_with(src_rows, r, c, defaults);
            let mut style = match (self.styles, self.data.fmt_override(r, c)) {
                (Some(s), Some(code)) => s.get_over(own, code).unwrap_or(0),
                _ => own,
            };
            // Past the data an empty cell with the format a reader infers for it (its row's
            // `s`, else its column's) is not written; one without a format where a reader infers
            // one always is.
            if matches!(raw, Raw::Empty) && (past_data || style == 0) {
                let inferred = infer(c);
                if inferred == style {
                    style = 0;
                } else if style == 0 {
                    style = vg_core::OWN_DEFAULT;
                }
            }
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
                let text = self
                    .link_prune
                    .as_ref()
                    .map_or(text.clone(), |p| p.renumber(&text));
                owned.push((k, self.block_value(at), text));
                row.push(OutCell {
                    value: Raw::Empty,
                    formula: None,
                    style,
                    array: None,
                });
                continue;
            }
            let formula = match self.data.formula_in(src_rows, r, c) {
                Some(f) => match self.formula_out(&f, at) {
                    None => None,
                    Some(None) => Some(f),
                    Some(Some(t)) => {
                        rewritten.push((k, t));
                        Some(f)
                    }
                },
                None => None,
            };
            let array = match &formula {
                Some(f) => self.spill_array(r, c).or_else(|| {
                    // Typed formulas only: those stored in the source keep their own
                    // (legacy, implicit intersection) semantics.
                    match self.data.edit(r, c) {
                        Some(e) if e.formula => match e.array {
                            // A rewritten single-cell array of the file keeps its kind.
                            Some(a) if (a.rows, a.cols) == (0, 0) => Some(ArrayFormula {
                                first_row: r,
                                first_col: c,
                                last_row: r,
                                last_col: c,
                                dynamic: a.dynamic,
                            }),
                            _ => {
                                // The text as written (renamed table columns rewritten).
                                let text = rewritten
                                    .iter()
                                    .find(|(i, _)| *i == k)
                                    .map_or_else(|| f.to_string(), |(_, t)| t.clone());
                                let (plain, array) = self.one_cell_array(&text, r, c);
                                if let Some(t) = plain {
                                    rewritten.retain(|(i, _)| *i != k);
                                    rewritten.push((k, t));
                                }
                                array
                            }
                        },
                        _ => None,
                    }
                }),
                None => None,
            };
            let number = match (raw, &self.numbers) {
                (Raw::Text(s), Some(n)) => n.cell(&self.data, (r, c), s, style),
                _ => None,
            };
            let value = match number {
                Some((n, s)) => {
                    style = s;
                    Raw::Number(n)
                }
                None => raw.clone(),
            };
            row.push(OutCell {
                value,
                formula,
                style,
                array,
            });
        }
        for (k, t) in &rewritten {
            row[*k].formula = Some(Cow::Borrowed(t.as_str()));
        }
        for (k, v, text) in &owned {
            let at = CellRef {
                row: r,
                col: *k as Col,
            };
            let mut formula = match self.formula_out(text, at) {
                None => None,
                Some(None) => Some(Cow::Borrowed(text.as_str())),
                Some(Some(t)) => Some(Cow::Owned(t)),
            };
            let array = match &formula {
                Some(f) => {
                    let (plain, array) = self.one_cell_array(f, r, *k as Col);
                    if let Some(t) = plain {
                        formula = Some(Cow::Owned(t));
                    }
                    array
                }
                None => None,
            };
            row[*k] = OutCell {
                value: Raw::from(v),
                formula,
                style: row[*k].style,
                array,
            };
        }
        if let Some(shift) = &self.file_refs {
            for cell in &mut row {
                if let Some(t) = cell
                    .formula
                    .as_deref()
                    .and_then(|f| shift.formula(f, self.sheet))
                {
                    cell.formula = Some(Cow::Owned(t));
                }
            }
        }
        f(out_row, &row);
    }
}

impl SaveFeed<'_> {
    /// Maps a source column to its logical column (columns inserted or deleted since the file
    /// was read move it); None when it was deleted.
    fn logical_cols(&self) -> impl Fn(Col) -> Option<Col> {
        let inv = self.data.overlay.cols_map.as_ref().map(|m| m.inverse());
        move |sc| match &inv {
            None => Some(sc),
            Some(i) => i.get(sc as u64).map(|c| c as Col),
        }
    }

    /// Maps a source row to its logical row (None when deleted).
    fn logical_rows(&self) -> impl Fn(Row) -> Option<Row> {
        let inv = self.data.overlay.rows_map.as_ref().map(|m| m.inverse());
        move |sr| match &inv {
            None => Some(sr),
            Some(i) => i.get(sr),
        }
    }

    /// Rows and columns the user's cell formats and number formats reach (past the data they
    /// are written as empty cells; whole-column and whole-row formats are not cells). Like
    /// Excel's used range this is deliberate, and a CSV save writes the empty rows and columns
    /// up to it.
    fn styled_extent(&self) -> (u64, Col) {
        if !matches!(self.order, Order::All) {
            return (0, 0);
        }
        let o = &self.data.overlay;
        let keys = o.style.cells.keys().chain(o.fmt.keys());
        let (mut rows, mut cols) = (0u64, 0 as Col);
        for &(r, c) in keys {
            rows = rows.max(r + 1);
            cols = cols.max(c + 1);
        }
        // A row format and a column format meet in cells (past the data too) that carry both.
        if !o.style.cols.is_empty() {
            // Rows the file styled (and the user's) meet the user's columns in cells that carry
            // both formats.
            let mut line_rows = o.style.rows.keys().max().map_or(0, |r| r + 1);
            let to_logical = self.logical_rows();
            for (r, _) in self.data.src.row_styles() {
                if let Some(r) = to_logical(r) {
                    line_rows = line_rows.max(r + 1);
                }
            }
            if line_rows > 0 {
                rows = rows.max(line_rows);
                cols = cols.max(o.style.cols.keys().max().map_or(0, |c| c + 1));
            }
        }
        (
            rows.min(vg_formula::MAX_ROW + 1),
            cols.min(vg_formula::MAX_COL as Col + 1),
        )
    }
}

impl SheetFeed for SaveFeed<'_> {
    fn name(&self) -> &str {
        &self.name
    }
    fn state(&self) -> vg_core::SheetState {
        self.state
    }
    fn has_rich_text(&self) -> bool {
        self.data.src.has_rich_text()
    }
    fn rich_text(&self, row: Row, col: Col) -> Option<Arc<str>> {
        if row >= self.rows() {
            return None;
        }
        self.data.src_rich(self.logical(row), col)
    }
    fn cols(&self) -> Col {
        self.data.cols().max(self.styled_extent().1)
    }
    fn rows(&self) -> u64 {
        match &self.order {
            Order::All => self.data.rows().max(self.styled_extent().0),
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
    fn col_width(&self, col: Col) -> Option<f32> {
        if !matches!(self.order, Order::All) {
            return None;
        }
        // The width the file gave the column (it follows the column through inserts and
        // deletes).
        let sc = self.data.src_col(col)?;
        self.data
            .src
            .col_widths()
            .into_iter()
            .find(|&(a, b, _)| a <= sc && sc <= b)
            .map(|r| r.2)
    }
    fn col_widths(&self) -> Vec<(Col, Col, f32)> {
        if !matches!(self.order, Order::All) {
            return Vec::new();
        }
        let to_logical = self.logical_cols();
        let mut out: Vec<(Col, Col, f32)> = Vec::new();
        for (a, b, w) in self.data.src.col_widths() {
            for sc in a..=b.min(a.saturating_add(vg_formula::MAX_COL as Col)) {
                if let Some(c) = to_logical(sc) {
                    out.push((c, c, w));
                }
            }
        }
        out.sort_by_key(|r| r.0);
        out
    }
    fn merges(&self) -> Vec<vg_core::CellRange> {
        match self.order {
            Order::All => self.data.merges().to_vec(),
            // An exported view has its rows in another order: merges no longer apply.
            Order::View(_) => Vec::new(),
        }
    }
    fn col_styles(&self) -> Vec<(Col, Col, StyleId)> {
        if !matches!(self.order, Order::All) {
            return Vec::new();
        }
        let mut by_col: std::collections::BTreeMap<Col, StyleId> = Default::default();
        let to_logical = self.logical_cols();
        for (a, b, s) in self.data.src.col_styles() {
            for sc in a..=b.min(a.saturating_add(vg_formula::MAX_COL as Col)) {
                if let Some(c) = to_logical(sc) {
                    by_col.insert(c, s);
                }
            }
        }
        let layer = &self.data.overlay.style;
        if let Some(all) = &layer.all {
            // The whole sheet: a style on every column.
            for c in 0..=vg_formula::MAX_COL as Col {
                let base = by_col.get(&c).copied().unwrap_or(0);
                by_col.insert(
                    c,
                    crate::overlay::apply_lines(None, layer.cols.get(&c), Some(all), base),
                );
            }
        } else {
            for (&c, l) in &layer.cols {
                let base = by_col.get(&c).copied().unwrap_or(0);
                by_col.insert(c, l.apply(base));
            }
        }
        let mut runs: Vec<(Col, Col, StyleId)> = Vec::new();
        for (c, s) in by_col {
            match runs.last_mut() {
                Some(l) if l.1 + 1 == c && l.2 == s => l.1 = c,
                _ => runs.push((c, c, s)),
            }
        }
        // Style 0 (explicitly default) only matters over a non-default source style; keep it
        // simple: runs of 0 are dropped.
        runs.retain(|r| r.2 != 0);
        runs
    }
    fn row_styles(&self) -> Vec<(Row, StyleId)> {
        if !matches!(self.order, Order::All) {
            return Vec::new();
        }
        let mut by_row: std::collections::BTreeMap<Row, StyleId> = Default::default();
        let to_logical = self.logical_rows();
        for (r, s) in self.data.src.row_styles() {
            if let Some(r) = to_logical(r) {
                by_row.insert(r, s);
            }
        }
        // A row's `s` holds the sheet-wide operations and the row's own (a reader applies it to
        // every empty cell of the row), the source's rows too; not the columns', which are
        // written where they meet the row.
        let layer = &self.data.overlay.style;
        let all = layer.all.as_ref();
        let rows: Vec<Row> = by_row
            .keys()
            .chain(layer.rows.keys())
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        for r in rows {
            let base = by_row.get(&r).copied().unwrap_or(0);
            let id = crate::overlay::apply_lines(layer.rows.get(&r), None, all, base);
            by_row.insert(r, id);
        }
        by_row.into_iter().filter(|r| r.1 != 0).collect()
    }
    fn for_each_row(&self, cancel: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()> {
        let n = self.rows();
        let cols = 0..self.cols();
        let defaults = SrcDefaults::new(&*self.data.src);
        let defaults = (!defaults.is_empty()).then_some(defaults);
        // What a reader gives an empty cell that is not written.
        let col_s: rustc_hash::FxHashMap<Col, StyleId> = self
            .col_styles()
            .into_iter()
            .flat_map(|(a, b, s)| (a..=b).map(move |c| (c, s)))
            .collect();
        let row_s: rustc_hash::FxHashMap<Row, StyleId> = self.row_styles().into_iter().collect();
        let infer = |r: Row, c: Col| {
            row_s
                .get(&r)
                .or_else(|| col_s.get(&c))
                .copied()
                .unwrap_or(0)
        };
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
                        let infer = |c| infer(r, c);
                        self.emit_row(
                            base_out + (r - start),
                            r,
                            cells,
                            defaults.as_ref(),
                            &infer,
                            false,
                            f,
                        );
                    },
                )?;
                k += len;
            }
            i = end;
        }
        // Formatted cells below the data: empty cells that carry their formats.
        let data_rows = self.data.rows();
        if matches!(self.order, Order::All) && n > data_rows {
            let empty = vec![Raw::Empty; self.cols() as usize];
            for r in data_rows..n {
                if r % 4096 == 0 && cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                self.emit_row(r, r, &empty, defaults.as_ref(), &|c| infer(r, c), true, f);
            }
        }
        Ok(())
    }
}

/// Whether `e` uses the `@` or spill (`#`) operator, which the parser reads as `SINGLE` /
/// `ANCHORARRAY` calls.
fn typed_operators(e: &vg_formula::Expr) -> bool {
    use vg_formula::Expr;
    match e {
        Expr::Call { name, args } => {
            name == "SINGLE" || name == "ANCHORARRAY" || args.iter().any(typed_operators)
        }
        Expr::Binary(_, a, b) => typed_operators(a) || typed_operators(b),
        Expr::Unary(_, x) | Expr::Percent(x) => typed_operators(x),
        Expr::Array(rows) => rows.iter().flatten().any(typed_operators),
        Expr::Invoke(f, args) => typed_operators(f) || args.iter().any(typed_operators),
        _ => false,
    }
}

/// [`vg_formula::needs_array_eval`] with the names for which `range_name` is false (defined
/// names of single cells or constants) read as the single values they are.
fn needs_array_eval_names(e: &vg_formula::Expr, range_name: &dyn Fn(&str) -> bool) -> bool {
    fn scalar_names(
        e: &vg_formula::Expr,
        range_name: &dyn Fn(&str) -> bool,
    ) -> Option<vg_formula::Expr> {
        use vg_formula::Expr;
        let map = |xs: &[Expr]| -> Option<Vec<Expr>> {
            let mut out: Option<Vec<Expr>> = None;
            for (i, x) in xs.iter().enumerate() {
                if let Some(y) = scalar_names(x, range_name) {
                    out.get_or_insert_with(|| xs.to_vec())[i] = y;
                }
            }
            out
        };
        match e {
            Expr::Name(n) if !range_name(n) => Some(Expr::Num(0.0)),
            Expr::Call { name, args } => map(args).map(|args| Expr::Call {
                name: name.clone(),
                args,
            }),
            Expr::Binary(op, a, b) => {
                let (x, y) = (scalar_names(a, range_name), scalar_names(b, range_name));
                (x.is_some() || y.is_some()).then(|| {
                    Expr::Binary(
                        *op,
                        Box::new(x.unwrap_or_else(|| (**a).clone())),
                        Box::new(y.unwrap_or_else(|| (**b).clone())),
                    )
                })
            }
            Expr::Unary(op, x) => {
                scalar_names(x, range_name).map(|x| Expr::Unary(*op, Box::new(x)))
            }
            Expr::Percent(x) => scalar_names(x, range_name).map(|x| Expr::Percent(Box::new(x))),
            _ => None,
        }
    }
    match scalar_names(e, range_name) {
        Some(x) => vg_formula::needs_array_eval(&x),
        None => vg_formula::needs_array_eval(e),
    }
}
