//! Clipboard model: copy / cut / paste (incl. paste special) inside a workbook and the
//! interchange formats other spreadsheets put on the system clipboard (Excel-style TSV and
//! HTML readable by Excel, Google Sheets and LibreOffice).
//!
//! Semantics follow Excel:
//! - Copy snapshots the visible cells of a view range (a filtered view copies only visible
//!   rows): edit text, value, displayed text and number format of every cell. Formula-block
//!   cells (filled calculated columns) copy as their per-cell formulas.
//! - Paste adjusts the relative references of formulas by the offset between the source cell
//!   and the destination cell (`$` parts stay; off-grid becomes `#REF!`). Constants keep their
//!   exact value and type (text "001" or "=A1" stays text). A target that is an exact multiple
//!   of the clipboard size is tiled; otherwise the clipboard's own size is pasted at the
//!   target's top-left. Rows past the end are appended. One undo step per paste.
//! - Pasting over part of a formula block is refused (as `clear_range` does); a block that the
//!   paste covers completely is replaced.
//! - Cut changes nothing until the paste; the paste then moves the cells (formula text is not
//!   shifted), clears the uncovered source cells and retargets every formula edit in the
//!   workbook that pointed at the moved cells (references to overwritten cells become
//!   `#REF!`). Like Excel, a cut can be pasted only once, only with [`PasteMode::All`], only
//!   while nothing else was edited since the cut, and (in this version) only on the sheet it
//!   came from, without a sort/filter view, and not across formula blocks.
mod html;
mod r1c1;
mod tsv;

use crate::backend::SourceKind;
use crate::grid::{display, plain_text, style_code};
use crate::overlay::{CellEdit, Key, LogicalTable};
use crate::refs::{adjust_formula, RefCtx, RefEdit};
use crate::shared::Block;
use crate::{poisoned, Change, Command, DocError, Document, MAX_CELL_OP};
use rustc_hash::FxHashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use vg_core::TableSource as _;
use vg_core::{CellRange, CellRef, Col, Row, SheetId, Value};

/// Last column index a paste may reach (Excel's XFD).
const LAST_COL: u64 = vg_formula::MAX_COL;

/// What a paste writes.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum PasteMode {
    /// Everything: formulas (references adjusted), constants and formats (number formats,
    /// fonts, colours, borders, alignment; merged cells are not copied).
    #[default]
    All,
    /// Paste special "Values": computed values as constants; formats untouched.
    Values,
    /// Paste special "Formulas": formulas and constants; formats untouched.
    Formulas,
    /// Paste special "Formats": formats only (number formats, fonts, colours, borders,
    /// alignment); contents untouched.
    Formats,
}

/// One cell of a [`Clipboard`].
#[derive(Clone, Debug, PartialEq)]
pub struct ClipCell {
    input: Arc<str>,
    value: Value,
    display: String,
    numfmt: Option<Arc<str>>,
    /// The cell's format (fonts, colours, borders, alignment; without the number format, which
    /// is `numfmt`). `None` for cells that did not come from a document, and for the default
    /// format of one that did (see `src`).
    xf: Option<Arc<vg_core::CellXf>>,
    /// A1 formula (without '=') as written at `src`.
    formula: Option<String>,
    /// Relative R1C1 formula (with '=') from external data; preferred over `formula`.
    r1c1: Option<String>,
    /// Logical source cell (for relative-reference adjustment); None for external data.
    src: Option<CellRef>,
    /// `value` is exact; otherwise `input` goes through Excel's entry rules on paste.
    typed: bool,
    /// Whether the cell is a spilled (derived) value of a dynamic-array formula.
    spill: SpillPart,
    /// The cell holds a legacy array formula whose whole range was copied: it keeps its kind
    /// and extent when pasted or moved.
    array: Option<crate::overlay::EditArray>,
}

/// How a copied cell relates to a dynamic-array spill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpillPart {
    /// Not a spill cell.
    No,
    /// A spilled value whose anchor is inside the copied range: the pasted anchor re-spills
    /// by itself, so the cell pastes as "no change".
    WithAnchor,
    /// A spilled value whose anchor was not copied: pastes as a plain value (cut is refused).
    Loose,
}

impl ClipCell {
    /// Edit text of the cell: `=...` for formulas, otherwise what the formula bar shows.
    pub fn input(&self) -> &str {
        &self.input
    }
    /// Formula in A1 notation without the leading '=', as written at its source cell.
    pub fn formula(&self) -> Option<&str> {
        self.formula.as_deref()
    }
    /// Value (the computed result for formulas). For untyped external text this is the raw
    /// text, which is interpreted with Excel's entry rules when pasted.
    pub fn value(&self) -> &Value {
        &self.value
    }
    /// Text as displayed in the grid (number format applied).
    pub fn display(&self) -> &str {
        &self.display
    }
    /// Number-format code (None = General).
    pub fn numfmt(&self) -> Option<&str> {
        self.numfmt.as_deref()
    }
    /// True when `value` is an exact typed value (copied cells, `x:num`, `data-sheets-value`);
    /// false for plain text that is parsed like typed input when pasted.
    pub fn is_typed(&self) -> bool {
        self.typed
    }
    fn is_formula(&self) -> bool {
        self.formula.is_some() || self.r1c1.is_some()
    }
    /// Relative R1C1 formula (with '=') for interchange.
    fn r1c1(&self) -> Option<String> {
        if let Some(r) = &self.r1c1 {
            return Some(r.clone());
        }
        let (f, at) = (self.formula.as_ref()?, self.src?);
        r1c1::a1_to_r1c1(f, at).ok().map(|r| format!("={r}"))
    }
    /// Edit text for the cell's value pasted as a constant.
    fn const_input(&self) -> String {
        if self.is_formula() {
            value_input(&self.value)
        } else {
            self.input.to_string()
        }
    }
}

/// True for CSV text that vg-csv keeps as text even though it parses as a number: digit strings
/// with a leading zero (`007`, `-01.5`, identifiers such as ZIP codes) and numbers with more than
/// 15 significant digits (account numbers, which a double would silently round).
fn keep_as_text(t: &str) -> bool {
    let d = t.trim().trim_start_matches(['+', '-']).as_bytes();
    if d.len() > 1 && d[0] == b'0' && d[1].is_ascii_digit() {
        return true;
    }
    let mantissa = d
        .iter()
        .take_while(|b| !matches!(b, b'e' | b'E'))
        .filter(|b| b.is_ascii_digit());
    mantissa.skip_while(|b| **b == b'0').count() > 15
}

/// Edit text of a constant value (numbers in their shortest round-trip form; text that Excel's
/// entry rules would not read back as the same text gets a `'` prefix).
fn value_input(v: &Value) -> String {
    match v {
        Value::Number(n) => crate::clipboard::html::num_text(*n),
        Value::Text(t) => text_input(t, |s| {
            vg_numfmt::parse_entry(s, vg_core::Locale::en_us(), vg_core::DateSystem::default())
                == vg_numfmt::Entry::Text(s.to_string())
        }),
        other => plain_text(other),
    }
}

/// Entry text for a text constant: `t` itself when `reads_as_text(t)` (entry rules give back
/// the same text), else `'` + `t`, so that F2+Enter, fill and re-entry keep it text (numbers,
/// dates, booleans, errors, `=` formulas and a leading `'` all need the prefix).
fn text_input(t: &str, reads_as_text: impl Fn(&str) -> bool) -> String {
    if !t.starts_with('\'') && reads_as_text(t) {
        t.to_string()
    } else {
        format!("'{t}")
    }
}

#[derive(Clone, Debug)]
struct CutInfo {
    /// Identity of the document the cells were cut from.
    doc: usize,
    /// Its edit generation at the cut.
    gen: u64,
    /// Set once the cut was pasted (shared by clones).
    used: Arc<AtomicBool>,
}

/// A rectangular clipboard snapshot (row-major cells).
#[derive(Clone, Debug)]
pub struct Clipboard {
    rows: u64,
    cols: Col,
    cells: Vec<ClipCell>,
    /// Sheet and top-left VIEW cell the snapshot was taken from.
    origin: Option<(SheetId, CellRef)>,
    /// Logical source range (cut only; equals the view range since cut needs no view).
    src_range: Option<CellRange>,
    cut: Option<CutInfo>,
}

/// The legacy array anchored at logical (r, c) when all of it lies in the copied `rows` x
/// `range` columns. `arrays`: the sheet's multi-cell legacy arrays by anchor (see
/// `arrays::legacy_arrays`).
fn whole_array(
    data: &LogicalTable,
    arrays: &FxHashMap<Key, Key>,
    key: Key,
    rows: &[Row],
    range: CellRange,
) -> Option<crate::overlay::EditArray> {
    let a = match data.edit(key.0, key.1) {
        Some(e) => e.array.filter(|a| !a.dynamic)?,
        None => {
            let l = arrays.get(&key)?;
            crate::overlay::EditArray {
                rows: (l.0 - key.0) as u32,
                cols: l.1 - key.1,
                dynamic: false,
            }
        }
    };
    let inside = key.1 >= range.c0
        && key.1 + a.cols <= range.c1
        && (0..=u64::from(a.rows)).all(|i| rows.contains(&(key.0 + i)));
    inside.then_some(a)
}

fn norm(r: CellRange) -> CellRange {
    CellRange {
        r0: r.r0.min(r.r1),
        c0: r.c0.min(r.c1),
        r1: r.r0.max(r.r1),
        c1: r.c0.max(r.c1),
    }
}

impl Clipboard {
    /// Number of rows.
    pub fn rows(&self) -> u64 {
        self.rows
    }
    /// Number of columns.
    pub fn cols(&self) -> Col {
        self.cols
    }
    /// True when the clipboard holds no cells.
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }
    /// Cell at (row, col) relative to the top-left of the snapshot.
    pub fn cell(&self, row: u64, col: Col) -> Option<&ClipCell> {
        if row >= self.rows || col >= self.cols {
            return None;
        }
        self.cells
            .get((row * self.cols as u64 + col as u64) as usize)
    }
    /// Sheet and top-left view cell the snapshot was copied from (None for external data).
    pub fn origin(&self) -> Option<(SheetId, CellRef)> {
        self.origin
    }
    /// True when the snapshot came from [`Document::cut`].
    pub fn is_cut(&self) -> bool {
        self.cut.is_some()
    }
    /// True when this cut was already pasted (a cut pastes only once).
    pub fn cut_consumed(&self) -> bool {
        self.cut
            .as_ref()
            .is_some_and(|c| c.used.load(Ordering::Relaxed))
    }

    fn grid_rows(&self) -> impl Iterator<Item = &[ClipCell]> {
        self.cells.chunks(self.cols.max(1) as usize)
    }

    /// Excel clipboard text: displayed text, tab-separated, every row ends with CRLF, fields
    /// with a tab, line break or quote are quoted with `""` doubling.
    pub fn to_tsv(&self) -> String {
        tsv::write(
            self.grid_rows()
                .map(|r| r.iter().map(|c| c.display.as_str())),
        )
    }

    /// A complete HTML document with one table that Excel and Google Sheets import: Excel's
    /// `mso-number-format` styles and `x:num`/`x:str`/`x:bool`/`x:err` raw values, Google
    /// Sheets' `data-sheets-value`/`data-sheets-numberformat` JSON and relative R1C1
    /// `data-sheets-formula`.
    pub fn to_html(&self) -> String {
        let empty = Value::Empty;
        let rows: Vec<Vec<html::OutCell<'_>>> = self
            .grid_rows()
            .map(|r| {
                r.iter()
                    .map(|c| html::OutCell {
                        display: &c.display,
                        value: if c.typed { &c.value } else { &empty },
                        fmt: c.numfmt.as_deref(),
                        r1c1: c.r1c1(),
                    })
                    .collect()
            })
            .collect();
        html::write(&rows)
    }

    /// Clipboard from plain text (TSV as Excel writes it). Every field is untyped: it is
    /// interpreted with Excel's entry rules when pasted (`=` starts a formula, `50%` is a
    /// number). Ragged rows are padded with blanks; empty text gives an empty clipboard.
    ///
    /// Infallible: text wider than the last column (XFD) or with more than
    /// [`MAX_CELL_OP`] padded cells is truncated (extra columns, then extra rows dropped). Use
    /// [`Clipboard::try_from_tsv`] to get an error instead.
    pub fn from_tsv(text: &str) -> Clipboard {
        let grid = tsv::parse(text);
        let cols = grid
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .min(LAST_COL as usize + 1);
        let rows = (MAX_CELL_OP as usize)
            .checked_div(cols)
            .map_or(0, |max| grid.len().min(max));
        Self::tsv_cells(&grid[..rows], cols)
    }

    /// Like [`Clipboard::from_tsv`] but fails (instead of truncating) when the text is wider
    /// than the last column or holds more than [`MAX_CELL_OP`] cells once padded to a
    /// rectangle. Used by [`Document::paste_external`].
    pub fn try_from_tsv(text: &str) -> Result<Clipboard, DocError> {
        let grid = tsv::parse(text);
        let cols = grid.iter().map(Vec::len).max().unwrap_or(0);
        if cols as u64 > LAST_COL + 1 {
            return Err(DocError::Unsupported(format!(
                "pasted text has {cols} columns (limit {})",
                LAST_COL + 1
            )));
        }
        let n = (grid.len() as u64).saturating_mul(cols as u64);
        if n > MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "pasting {n} cells (limit {MAX_CELL_OP})"
            )));
        }
        Ok(Self::tsv_cells(&grid, cols))
    }

    /// Untyped cells of a parsed TSV grid padded/truncated to `cols` (caller bounds the size).
    fn tsv_cells(grid: &[Vec<String>], cols: usize) -> Clipboard {
        if cols == 0 {
            return Clipboard {
                rows: 0,
                cols: 0,
                cells: Vec::new(),
                origin: None,
                src_range: None,
                cut: None,
            };
        }
        let mut cells = Vec::with_capacity(grid.len() * cols);
        for row in grid {
            for j in 0..cols {
                let f = row.get(j).map_or("", String::as_str);
                cells.push(ClipCell {
                    input: f.into(),
                    value: if f.is_empty() {
                        Value::Empty
                    } else {
                        Value::Text(f.into())
                    },
                    display: f.to_string(),
                    numfmt: None,
                    xf: None,
                    formula: None,
                    r1c1: None,
                    src: None,
                    typed: false,
                    spill: SpillPart::No,
                    array: None,
                });
            }
        }
        Clipboard {
            rows: grid.len() as u64,
            cols: cols as Col,
            cells,
            origin: None,
            src_range: None,
            cut: None,
        }
    }

    /// Clipboard from HTML (Excel, Google Sheets, LibreOffice or any page with a table).
    /// Reads the first table; None when there is none. Typed raw values (`x:num`,
    /// `data-sheets-value`, `sdval`, ...) are kept exactly, other text is interpreted with
    /// Excel's entry rules when pasted; formats come from `mso-number-format`,
    /// `data-sheets-numberformat` or `sdnum`; Google Sheets formulas (R1C1) are converted at
    /// the destination cell.
    pub fn from_html(markup: &str) -> Option<Clipboard> {
        let table = html::parse_table(markup)?;
        let cols = table.first().map_or(0, Vec::len);
        let mut cells = Vec::with_capacity(table.len() * cols);
        for (i, row) in table.iter().enumerate() {
            for (j, c) in row.iter().enumerate() {
                let at = CellRef {
                    row: i as u64,
                    col: j as Col,
                };
                let a1 = c
                    .formula
                    .as_deref()
                    .and_then(|f| r1c1::r1c1_to_a1(f, at).ok());
                let typed = c.value.is_some();
                let value = c.value.clone().unwrap_or_else(|| {
                    if c.text.is_empty() {
                        Value::Empty
                    } else {
                        Value::Text(c.text.as_str().into())
                    }
                });
                let input: Arc<str> = match &a1 {
                    Some(f) => format!("={f}").into(),
                    None if typed => value_input(&value).into(),
                    None => c.text.as_str().into(),
                };
                cells.push(ClipCell {
                    input,
                    value,
                    display: c.text.clone(),
                    numfmt: c.fmt.as_deref().map(Arc::from),
                    xf: None,
                    src: a1.as_ref().map(|_| at),
                    formula: a1,
                    r1c1: c.formula.clone(),
                    typed,
                    spill: SpillPart::No,
                    array: None,
                });
            }
        }
        Some(Clipboard {
            rows: table.len() as u64,
            cols: cols as Col,
            cells,
            origin: None,
            src_range: None,
            cut: None,
        })
    }
}

/// What one clipboard cell becomes at a destination cell.
enum Content {
    Formula(String),
    Value(Value, String),
    Entry(String),
    Empty,
}

fn content(doc: &Document, cell: &ClipCell, dest: CellRef, mode: PasteMode) -> Content {
    let formula = if let Some(r) = &cell.r1c1 {
        r1c1::r1c1_to_a1(r, dest).ok()
    } else if let (Some(f), Some(src)) = (&cell.formula, cell.src) {
        doc.shared
            .backend
            .shift_formula(
                f,
                dest.row as i64 - src.row as i64,
                dest.col as i64 - src.col as i64,
            )
            .ok()
    } else {
        None
    };
    match formula {
        Some(f) if mode != PasteMode::Values => return Content::Formula(f),
        _ => {}
    }
    if cell.typed {
        return match &cell.value {
            Value::Empty => Content::Empty,
            Value::Array(_) => Content::Value(
                Value::Error(vg_core::ErrorKind::Value),
                "#VALUE!".to_string(),
            ),
            Value::Text(t) => Content::Value(cell.value.clone(), doc.entry_text(t)),
            v => Content::Value(v.clone(), cell.const_input()),
        };
    }
    let text = if cell.is_formula() {
        cell.display.as_str()
    } else {
        &*cell.input
    };
    if text.is_empty() {
        Content::Empty
    } else {
        Content::Entry(text.to_string())
    }
}

/// Excel's "you can't do that to a merged cell": a paste may cover merged cells whole, not part
/// of one.
fn refuse_partial_merge(data: &LogicalTable, dest: CellRange) -> Result<(), DocError> {
    let set = data.merges();
    let partial = set
        .query(dest.r0..dest.r1 + 1, dest.c0..dest.c1 + 1)
        .any(|m| !(dest.r0 <= m.r0 && m.r1 <= dest.r1 && dest.c0 <= m.c0 && m.c1 <= dest.c1));
    if partial {
        return Err(DocError::Unsupported(
            "that cannot be done to part of a merged cell (select the whole merged cell, or unmerge it)"
                .into(),
        ));
    }
    Ok(())
}

/// "General" when the destination would otherwise show a column or source-style format.
fn general_over(doc: &Document, data: &LogicalTable, r: Row, c: Col) -> Option<Arc<str>> {
    let styled = data.overlay.col_fmt.contains_key(&c)
        || style_code(
            &doc.shared.style_sheet(),
            &*doc.shared.backend,
            data.style(r, c),
        )
        .is_some();
    styled.then(|| Arc::from("General"))
}

impl Document {
    /// Entry text for a text constant under this document's entry rules (see `text_input`).
    fn entry_text(&self, t: &str) -> String {
        let sys = self.shared.date_system();
        text_input(t, |s| {
            self.shared.backend.parse_entry(s, sys) == vg_numfmt::Entry::Text(s.to_string())
        })
    }

    /// Copies the view range `range` of `sheet` (only the rows the view shows).
    pub fn copy(&mut self, sheet: SheetId, range: CellRange) -> Result<Clipboard, DocError> {
        self.snapshot(sheet, range, false)
    }

    /// Cuts the view range: nothing changes until the clipboard is pasted, which then moves
    /// the cells (see the module docs). Refused while the sheet is sorted or filtered and when
    /// the range touches a filled formula column.
    pub fn cut(&mut self, sheet: SheetId, range: CellRange) -> Result<Clipboard, DocError> {
        self.snapshot(sheet, range, true)
    }

    fn snapshot(
        &mut self,
        sheet: SheetId,
        range: CellRange,
        cut: bool,
    ) -> Result<Clipboard, DocError> {
        let range = norm(range);
        let n = range.rows().saturating_mul(range.cols() as u64);
        if n > MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "copying {n} cells (limit {MAX_CELL_OP})"
            )));
        }
        let sh = self.sheet(sheet)?;
        let (data, logical, blocks, has_view) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            let rows: Vec<Row> = (range.r0..=range.r1).map(|r| st.logical_row(r)).collect();
            (st.data.clone(), rows, st.blocks.clone(), st.view.is_some())
        };
        if cut {
            // Excel: "You can't change part of an array."
            crate::arrays::guard(&data, self.array_scan(), &logical, range.c0..=range.c1)?;
            if has_view {
                return Err(DocError::Unsupported(
                    "cut is not available while the sheet is sorted or filtered (copy instead, \
                     or clear the sort/filter)"
                        .into(),
                ));
            }
            if blocks.iter().any(|b| overlaps(&b.range, &range)) {
                return Err(DocError::Unsupported(
                    "cutting cells of a filled formula column is not supported (copy instead)"
                        .into(),
                ));
            }
        }
        let backend = self.shared.backend.clone();
        let styles = self.shared.style_sheet();
        let sys = self.shared.date_system();
        let mut cells = Vec::with_capacity(n as usize);
        let defaults = crate::overlay::SrcDefaults::new(&*data.src);
        let src_rows = data.src_rows();
        let mut xf_cache: FxHashMap<vg_core::StyleId, Option<Arc<vg_core::CellXf>>> =
            FxHashMap::default();
        {
            let tables = self.shared.table_text_of(sheet);
            let mut calc = self.shared.calc.lock().map_err(|_| poisoned())?;
            let p = self.shared.provider();
            let arrays: FxHashMap<Key, Key> =
                crate::arrays::legacy_arrays(&data, self.array_scan())
                    .into_iter()
                    .collect();
            let in_rows: Option<rustc_hash::FxHashSet<Row>> =
                (!data.overlay.spill.map.is_empty()).then(|| logical.iter().copied().collect());
            for &r in &logical {
                for c in range.c0..=range.c1 {
                    let at = CellRef { row: r, col: c };
                    let edit = data.edit(r, c);
                    let spill = match &in_rows {
                        Some(rows) if data.is_spilled(r, c) => {
                            let inside = calc.f.spill_anchor(sheet, at).is_some_and(|a| {
                                rows.contains(&a.row) && (range.c0..=range.c1).contains(&a.col)
                            });
                            if inside {
                                SpillPart::WithAnchor
                            } else {
                                SpillPart::Loose
                            }
                        }
                        _ => SpillPart::No,
                    };
                    if cut && spill == SpillPart::Loose {
                        return Err(DocError::Unsupported(
                            "you can't change part of a spilled array: cut the whole spill \
                             together with its formula cell"
                                .into(),
                        ));
                    }
                    let (formula, live) = match edit {
                        Some(e) if e.formula => (Some(e.input[1..].to_string()), true),
                        Some(_) => (None, false),
                        None => match blocks.iter().rev().find(|b| b.range.contains(at)) {
                            Some(b) => (
                                calc.f.formula_text(sheet, at).or_else(|| {
                                    backend
                                        .shift_formula(
                                            &b.anchor,
                                            r as i64 - b.range.r0 as i64,
                                            c as i64 - b.range.c0 as i64,
                                        )
                                        .ok()
                                }),
                                true,
                            ),
                            None => (
                                data.formula_shown(r, c, sheet, &self.shared.range_names())
                                    .map(|f| f.into_owned()),
                                false,
                            ),
                        },
                    };
                    // Copied as the formula bar shows it: renamed table columns by their
                    // current names (the old ones mean nothing outside this session).
                    let formula = match (formula, &tables) {
                        (Some(f), Some((tt, ctx))) => Some(tt.rewrite(&f, ctx, at).unwrap_or(f)),
                        (f, _) => f,
                    };
                    let mut value = if live {
                        calc.f.ensure(&p, sheet, at)
                    } else {
                        data.value(r, c)
                    };
                    // CSV stores no types: an untouched cell reads as what Excel's entry rules
                    // make of its text (`1` is a number, `TRUE` a boolean, a date a date).
                    let mut coerced_fmt: Option<Arc<str>> = None;
                    if edit.is_none()
                        && formula.is_none()
                        && matches!(self.kind, SourceKind::Csv { .. })
                    {
                        if let Value::Text(t) = &value {
                            match backend.parse_entry(t, sys) {
                                // Leading zeros (`001`) and >15-digit ids stay text, as vg-csv types them.
                                vg_numfmt::Entry::Number(n, auto) if !keep_as_text(t) => {
                                    value = Value::Number(n);
                                    coerced_fmt = auto.map(Arc::from);
                                }
                                vg_numfmt::Entry::Bool(b) => value = Value::Bool(b),
                                _ => {}
                            }
                        }
                    }
                    let code = data
                        .fmt_override(r, c)
                        .cloned()
                        .or_else(|| style_code(&styles, &*backend, data.style(r, c)))
                        .or(coerced_fmt);
                    let shown = display(&value, code.as_deref(), &*backend, sys).0;
                    let input: Arc<str> = match (&formula, edit) {
                        (Some(f), _) => format!("={f}").into(),
                        (None, Some(e)) => e.input.clone(),
                        (None, None) => match &value {
                            // Full precision: "General" caps at 11 characters and would drop digits.
                            Value::Number(n) => html::num_text(*n).into(),
                            Value::Text(t) => self.entry_text(t).into(),
                            v => plain_text(v).into(),
                        },
                    };
                    let sid = data.style_with(src_rows, r, c, Some(&defaults));
                    let xf = xf_cache
                        .entry(sid)
                        .or_insert_with(|| {
                            let mut x = styles.xf(sid);
                            x.numfmt_id = 0;
                            (x != vg_core::CellXf::default()).then(|| Arc::new(x))
                        })
                        .clone();
                    cells.push(ClipCell {
                        input,
                        value,
                        display: shown,
                        numfmt: code,
                        xf,
                        formula,
                        r1c1: None,
                        src: Some(at),
                        typed: true,
                        spill,
                        array: whole_array(&data, &arrays, (r, c), &logical, range),
                    });
                }
            }
        }
        Ok(Clipboard {
            rows: range.rows(),
            cols: range.cols(),
            cells,
            origin: Some((
                sheet,
                CellRef {
                    row: range.r0,
                    col: range.c0,
                },
            )),
            src_range: cut.then_some(range),
            cut: cut.then(|| CutInfo {
                doc: Arc::as_ptr(&self.shared) as usize,
                gen: self.edit_gen,
                used: Arc::new(AtomicBool::new(false)),
            }),
        })
    }

    /// Pastes external clipboard data: the HTML flavour when it holds a table, else the text
    /// flavour. Returns the pasted view range.
    pub fn paste_external(
        &mut self,
        sheet: SheetId,
        target: CellRange,
        tsv: Option<&str>,
        html: Option<&str>,
        mode: PasteMode,
    ) -> Result<CellRange, DocError> {
        let clip = match (html.and_then(Clipboard::from_html), tsv) {
            (Some(c), _) => c,
            (None, Some(t)) => Clipboard::try_from_tsv(t)?,
            (None, None) => {
                return Err(DocError::Unsupported(
                    "the clipboard holds no cell data".into(),
                ))
            }
        };
        self.paste(sheet, target, &clip, mode)
    }

    /// Pastes `clip` at `target` (view coordinates). The clipboard is tiled when `target` is
    /// an exact multiple of its size, otherwise pasted at its own size at the top-left of
    /// `target`. Returns the pasted view range. One undo step.
    pub fn paste(
        &mut self,
        sheet: SheetId,
        target: CellRange,
        clip: &Clipboard,
        mode: PasteMode,
    ) -> Result<CellRange, DocError> {
        if clip.is_empty() {
            return Err(DocError::Unsupported("the clipboard is empty".into()));
        }
        if let Some(cut) = &clip.cut {
            return self.paste_cut(sheet, target, clip, mode, cut);
        }
        let target = norm(target);
        let (tr, tc) = (target.rows(), target.cols() as u64);
        let (cr, cc) = (clip.rows, clip.cols as u64);
        let (pr, pc) = if tr % cr == 0 && tc % cc == 0 {
            (tr, tc)
        } else {
            (cr, cc)
        };
        let n = pr.saturating_mul(pc);
        if n > MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "pasting {n} cells (limit {MAX_CELL_OP})"
            )));
        }
        for cell in &clip.cells {
            crate::check_cell_text(&cell.input)?;
        }
        let dest = dest_range(target, pr, pc)?;
        // A paste next to a table grows it (not "Formats": nothing new is written).
        let growth = (mode != PasteMode::Formats)
            .then(|| self.bulk_growth(sheet, dest))
            .flatten();
        let sh = self.sheet(sheet)?;
        let (data, rows, blocks, has_view) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            let rows: Vec<Row> = (dest.r0..=dest.r1).map(|r| st.logical_row(r)).collect();
            (st.data.clone(), rows, st.blocks.clone(), st.view.is_some())
        };
        if !has_view {
            refuse_partial_merge(&data, dest)?;
        }
        if mode != PasteMode::Formats {
            crate::arrays::guard(&data, self.array_scan(), &rows, dest.c0..=dest.c1)?;
        }
        let mut appended = data.overlay.appended;
        for &r in &rows {
            appended = appended.max(self.appended_for(&data, r)?);
        }
        let mut cmds = Vec::new();
        if mode != PasteMode::Formats {
            for b in blocks_replaced(&blocks, &rows, dest)? {
                cmds.push(Command::Block {
                    sheet,
                    block: b,
                    removed: Vec::new(),
                    add: false,
                });
            }
        }
        let mut changes = Vec::with_capacity(n as usize);
        // Formats come with "All" and "Formats" (not with Values or Formulas), for cells that
        // were copied from a document.
        let mut xfs: FxHashMap<Key, Option<Arc<vg_core::CellXf>>> = FxHashMap::default();
        {
            let mut calc = self.shared.calc.lock().map_err(|_| poisoned())?;
            for (i, &r) in rows.iter().enumerate() {
                for j in 0..pc {
                    let cell = &clip.cells[((i as u64 % cr) * cc + j % cc) as usize];
                    let c = dest.c0 + j as Col;
                    let key = (r, c);
                    if matches!(mode, PasteMode::All | PasteMode::Formats) && cell.src.is_some() {
                        xfs.insert(key, cell.xf.clone());
                    }
                    let old = data.edit(r, c).cloned();
                    let old_fmt = data.overlay.fmt.get(&key).cloned();
                    let fmt_all = || {
                        cell.numfmt
                            .clone()
                            .or_else(|| general_over(self, &data, r, c))
                    };
                    if mode == PasteMode::Formats
                        || (cell.spill == SpillPart::WithAnchor && mode != PasteMode::Values)
                    {
                        // A spilled cell whose anchor was copied too: the pasted anchor
                        // re-spills, so only formats (if asked for) are applied. Paste Values
                        // pastes the anchor as a constant, so every cell keeps its value.
                        let formats = mode == PasteMode::Formats;
                        changes.push(Change {
                            key,
                            new: old.clone(),
                            old,
                            old_fmt: old_fmt.clone(),
                            new_fmt: if formats { fmt_all() } else { old_fmt },
                        });
                        continue;
                    }
                    let at = CellRef { row: r, col: c };
                    let (new, entry_fmt) = match content(self, cell, at, mode) {
                        Content::Formula(f) => {
                            let input: Arc<str> = format!("={f}").into();
                            let array = cell.array.filter(|_| cell.formula.is_some());
                            let ok = match array {
                                Some(a) => calc.f.set_formula_mode(sheet, at, &f, a.mode(at)),
                                None => calc.f.set_formula(sheet, at, &f),
                            }
                            .is_ok();
                            let e = if ok {
                                CellEdit {
                                    input,
                                    value: Value::Empty,
                                    formula: true,
                                    array,
                                }
                            } else {
                                // Unparseable here: kept as text, like paste_tsv.
                                CellEdit {
                                    value: Value::Text(input.clone()),
                                    input,
                                    formula: false,
                                    array: None,
                                }
                            };
                            (Some(e), None)
                        }
                        Content::Value(value, input) => (
                            Some(CellEdit {
                                input: input.into(),
                                value,
                                formula: false,
                                array: None,
                            }),
                            None,
                        ),
                        Content::Empty => (self.make_edit(&data, key, "", false).0, None),
                        Content::Entry(text) => {
                            let (mut e, f) = self.make_edit(&data, key, &text, false);
                            if let Some(ed) = e.as_mut().filter(|e| e.formula) {
                                let ok = mode != PasteMode::Values
                                    && calc.f.set_formula(sheet, at, &ed.input[1..]).is_ok();
                                if !ok {
                                    ed.formula = false;
                                    ed.value = Value::Text(ed.input.clone());
                                }
                            }
                            (e, Some(f))
                        }
                    };
                    let new_fmt = match mode {
                        PasteMode::All => match (&cell.numfmt, entry_fmt) {
                            (Some(f), _) => Some(f.clone()),
                            (None, Some(f)) => f,
                            (None, None) => fmt_all(),
                        },
                        _ => old_fmt.clone(),
                    };
                    changes.push(Change {
                        key,
                        old,
                        new,
                        old_fmt,
                        new_fmt,
                    });
                }
            }
        }
        cmds.push(Command::Cells {
            sheet,
            changes,
            appended: (data.overlay.appended, appended),
        });
        let change = self.style_assign_xf(&data, &xfs);
        if !change.cells.is_empty() {
            cmds.push(Command::Style { sheet, change });
        }
        let mut growth = growth;
        if let Some(g) = growth.as_mut() {
            // Formats the paste brings win over the table's.
            g.inherit = xfs.is_empty();
        }
        let cmd = Command::Group(cmds);
        self.apply(&cmd, true);
        self.record_with_growth(sheet, growth, cmd)?;
        Ok(dest)
    }

    fn paste_cut(
        &mut self,
        sheet: SheetId,
        target: CellRange,
        clip: &Clipboard,
        mode: PasteMode,
        cut: &CutInfo,
    ) -> Result<CellRange, DocError> {
        let refuse = |m: &str| Err(DocError::Unsupported(m.into()));
        if cut.used.load(Ordering::Relaxed) {
            return refuse("the cut cells were already pasted (cut them again)");
        }
        if cut.doc != Arc::as_ptr(&self.shared) as usize {
            return refuse("cut cells can only be pasted into the workbook they were cut from");
        }
        if mode != PasteMode::All {
            return refuse("paste special is not available for cut cells");
        }
        let (Some((src_sheet, _)), Some(from)) = (clip.origin, clip.src_range) else {
            return refuse("the clipboard has no source range");
        };
        if src_sheet != sheet {
            return refuse(
                "moving cut cells to another sheet is not supported (copy, paste, then clear \
                 the source)",
            );
        }
        if cut.gen != self.edit_gen {
            return refuse("the cut was cancelled by a later edit (cut the cells again)");
        }
        let target = norm(target);
        let dest = dest_range(target, clip.rows, clip.cols as u64)?;
        let sh = self.sheet(sheet)?;
        let (data, has_view) = {
            let st = sh.state.read().map_err(|_| poisoned())?;
            (st.data.clone(), st.view.is_some())
        };
        if has_view {
            return refuse("cut cells cannot be pasted while the sheet is sorted or filtered");
        }
        refuse_partial_merge(&data, dest)?;
        let dest_rows: Vec<Row> = (dest.r0..=dest.r1).collect();
        crate::arrays::guard_except(
            &data,
            self.array_scan(),
            &dest_rows,
            dest.c0..=dest.c1,
            Some(from),
        )?;
        let appended = self.appended_for(&data, dest.r1)?;
        let names: Vec<String> = self
            .shared
            .names
            .read()
            .map(|n| n.clone())
            .unwrap_or_default();
        self.check_blocks_for_move(sheet, &names, from, dest)?;
        if from == dest {
            cut.used.store(true, Ordering::Relaxed);
            return Ok(dest);
        }
        let edit = RefEdit::Move {
            from,
            to: CellRef {
                row: dest.r0,
                col: dest.c0,
            },
        };
        let adjust = |text: &str, fs: SheetId| -> Option<String> {
            let ctx = RefCtx {
                formula_sheet: fs,
                target_sheet: sheet,
                sheet_names: &names,
            };
            adjust_formula(text, &ctx, &edit).ok().flatten()
        };
        let src_nonempty =
            |r: Row, c: Col| r < data.src_rows() && data.src_value(r, c) != Value::Empty;
        let mut targets: FxHashMap<Key, (Option<CellEdit>, Option<Arc<str>>)> =
            FxHashMap::default();
        // Formats move with the cells: the source cells the destination does not cover lose
        // theirs.
        let mut xfs: FxHashMap<Key, Option<Arc<vg_core::CellXf>>> = FxHashMap::default();
        // Source cells the destination does not cover are cleared (formats too).
        for r in from.r0..=from.r1 {
            for c in from.c0..=from.c1 {
                if !dest.contains(CellRef { row: r, col: c }) {
                    targets.insert((r, c), (src_nonempty(r, c).then(CellEdit::cleared), None));
                    xfs.insert((r, c), None);
                }
            }
        }
        // Moved cells: formulas keep their text (only references into the moved range follow).
        for i in 0..clip.rows {
            for j in 0..clip.cols {
                let Some(cell) = clip.cell(i, j) else {
                    continue;
                };
                let (r, c) = (dest.r0 + i, dest.c0 + j);
                xfs.insert((r, c), cell.xf.clone());
                if cell.spill == SpillPart::WithAnchor {
                    // Re-created by the moved anchor's spill.
                    continue;
                }
                let new = if let Some(f) = &cell.formula {
                    let f = adjust(f, sheet).unwrap_or_else(|| f.clone());
                    Some(CellEdit {
                        input: format!("={f}").into(),
                        value: cell.value.clone(),
                        formula: true,
                        array: cell.array,
                    })
                } else if cell.value == Value::Empty {
                    src_nonempty(r, c).then(CellEdit::cleared)
                } else {
                    Some(CellEdit {
                        input: match &cell.value {
                            Value::Text(t) => self.entry_text(t).into(),
                            _ => cell.input.clone(),
                        },
                        value: cell.value.clone(),
                        formula: false,
                        array: None,
                    })
                };
                let fmt = cell
                    .numfmt
                    .clone()
                    .or_else(|| general_over(self, &data, r, c));
                targets.insert((r, c), (new, fmt));
            }
        }
        let mut cmds = Vec::new();
        let changes: Vec<Change> = targets
            .into_iter()
            .map(|(key, (new, new_fmt))| Change {
                key,
                old: data.edit(key.0, key.1).cloned(),
                new,
                old_fmt: data.overlay.fmt.get(&key).cloned(),
                new_fmt,
            })
            .collect();
        let mut own = changes;
        // Every other formula edit in the workbook that points at moved or overwritten cells.
        for other in self.shared.sheet_list() {
            let d = if other.id == sheet {
                data.clone()
            } else {
                other.data()
            };
            let mut more = Vec::new();
            for (&key, e) in d.overlay.cells.iter().filter(|(_, e)| e.formula) {
                let at = CellRef {
                    row: key.0,
                    col: key.1,
                };
                if other.id == sheet && (from.contains(at) || dest.contains(at)) {
                    continue;
                }
                if let Some(f) = adjust(&e.input[1..], other.id) {
                    let fmt = d.overlay.fmt.get(&key).cloned();
                    more.push(Change {
                        key,
                        old: Some(e.clone()),
                        new: Some(CellEdit {
                            input: format!("={f}").into(),
                            value: e.value.clone(),
                            formula: true,
                            array: e.array,
                        }),
                        old_fmt: fmt.clone(),
                        new_fmt: fmt,
                    });
                }
            }
            if other.id == sheet {
                own.extend(more);
            } else if !more.is_empty() {
                cmds.push(Command::Cells {
                    sheet: other.id,
                    changes: more,
                    appended: (d.overlay.appended, d.overlay.appended),
                });
            }
        }
        cmds.insert(
            0,
            Command::Cells {
                sheet,
                changes: own,
                appended: (data.overlay.appended, appended),
            },
        );
        let change = self.style_assign_xf(&data, &xfs);
        if !change.cells.is_empty() {
            cmds.push(Command::Style { sheet, change });
        }
        let cmd = Command::Group(cmds);
        self.apply(&cmd, true);
        self.record(cmd);
        cut.used.store(true, Ordering::Relaxed);
        Ok(dest)
    }

    /// Refuses a move that touches a formula block or that would change references made by
    /// one (block formulas are one pattern over many rows and cannot be retargeted per cell).
    fn check_blocks_for_move(
        &self,
        sheet: SheetId,
        names: &[String],
        from: CellRange,
        dest: CellRange,
    ) -> Result<(), DocError> {
        for other in self.shared.sheet_list() {
            let blocks = other.state.read().map_err(|_| poisoned())?.blocks.clone();
            for b in &blocks {
                if other.id == sheet && (overlaps(&b.range, &from) || overlaps(&b.range, &dest)) {
                    return Err(DocError::Unsupported(
                        "moving cells into or out of a filled formula column is not supported"
                            .into(),
                    ));
                }
                if block_reads(b, other.id, sheet, names, &[from, dest]) {
                    return Err(DocError::Unsupported(
                        "a filled formula column refers to the moved cells; moving them is not \
                         supported (copy and paste instead)"
                            .into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

fn overlaps(a: &CellRange, b: &CellRange) -> bool {
    a.r0 <= b.r1 && b.r0 <= a.r1 && a.c0 <= b.c1 && b.c0 <= a.c1
}

/// Destination range of `rows` x `cols` cells at the top-left of `target`.
fn dest_range(target: CellRange, rows: u64, cols: u64) -> Result<CellRange, DocError> {
    let c1 = target.c0 as u64 + cols - 1;
    if c1 > LAST_COL {
        return Err(DocError::Unsupported(
            "the paste would go past the last column".into(),
        ));
    }
    Ok(CellRange {
        r0: target.r0,
        c0: target.c0,
        r1: target.r0.saturating_add(rows - 1),
        c1: c1 as Col,
    })
}

/// Blocks a paste over (logical `rows`, `dest` columns) replaces completely; error when it
/// would cover only part of one (same rule as `clear_range`).
fn blocks_replaced(
    blocks: &[Block],
    rows: &[Row],
    dest: CellRange,
) -> Result<Vec<Block>, DocError> {
    let mut out = Vec::new();
    if rows.is_empty() {
        return Ok(out);
    }
    let contiguous = rows.windows(2).all(|w| w[1] == w[0] + 1);
    let (rmin, rmax) = (rows[0], rows[rows.len() - 1]);
    for b in blocks {
        let cols_overlap = b.range.c0 <= dest.c1 && dest.c0 <= b.range.c1;
        if !cols_overlap || !rows.iter().any(|&r| (b.range.r0..=b.range.r1).contains(&r)) {
            continue;
        }
        let covered = contiguous
            && dest.c0 <= b.range.c0
            && b.range.c1 <= dest.c1
            && rmin <= b.range.r0
            && b.range.r1 <= rmax;
        if !covered {
            return Err(DocError::Unsupported(
                "pasting over part of a filled formula column (undo the fill or paste over all \
                 of it)"
                    .into(),
            ));
        }
        out.push(b.clone());
    }
    Ok(out)
}

/// Whether any cell of block `b` (on `block_sheet`) reads a cell of `areas` on `target`.
fn block_reads(
    b: &Block,
    block_sheet: SheetId,
    target: SheetId,
    names: &[String],
    areas: &[CellRange],
) -> bool {
    let ctx = vg_formula::ParseCtx {
        sheet: block_sheet,
        sheet_names: names.to_vec(),
    };
    let Ok(e) = vg_formula::parse(&b.anchor, &ctx) else {
        return false;
    };
    let target_name = names.get(target.0 as usize);
    let (dr, dc) = (b.range.r1 - b.range.r0, (b.range.c1 - b.range.c0) as u64);
    for r in vg_formula::precedents(&e) {
        let on_target = match &r.sheet {
            None => block_sheet == target,
            Some(n) => target_name.is_some_and(|t| t.eq_ignore_ascii_case(n)),
        };
        if !on_target {
            continue;
        }
        let sweep = |a: vg_formula::Axis, d: u64| {
            (
                a.idx,
                if a.abs {
                    a.idx
                } else {
                    a.idx.saturating_add(d)
                },
            )
        };
        let (rows, cols) = match r.kind {
            vg_formula::RefKind::Cell { row, col } => (sweep(row, dr), sweep(col, dc)),
            vg_formula::RefKind::Range { r0, c0, r1, c1 } => {
                let (a, b2) = (sweep(r0, dr), sweep(r1, dr));
                let (x, y) = (sweep(c0, dc), sweep(c1, dc));
                ((a.0.min(b2.0), a.1.max(b2.1)), (x.0.min(y.0), x.1.max(y.1)))
            }
            // Whole rows/columns keep their address when cells move.
            _ => continue,
        };
        let rect = CellRange {
            r0: rows.0,
            r1: rows.1,
            c0: cols.0.min(u32::MAX as u64) as Col,
            c1: cols.1.min(u32::MAX as u64) as Col,
        };
        if areas.iter().any(|a| overlaps(a, &rect)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests;
