//! Excel tables (ListObjects) and structured references to them: `Sales[Amount]`,
//! `Sales[[#Headers],[Amount]]`, `Sales[[#Data],[Q1]:[Q4]]`, `Sales[#All]`, `Sales[#Totals]`,
//! `Sales[]` / `Sales` (the data body), `Sales[@Amount]` / `[@Amount]` /
//! `Sales[[#This Row],[Amount]]` (the cell of the formula's row).
//!
//! Semantics (as in Excel):
//! - Table and column names are case-insensitive. Column names in brackets escape `[`, `]`,
//!   `#` and `'` with a `'` (`Sales[Price '[USD']]`).
//! - A reference resolves at evaluation time against the engine's table registry
//!   ([`crate::Engine::set_tables`]) to a plain range; the engine never changes the
//!   formula's text (it prints exactly as written).
//! - `[Col]` / `[@Col]` without a table name refer to the table that contains the formula's
//!   cell (a calculated column); outside every table they are `#REF!`.
//! - An unknown table or column, `[#Headers]` of a table without a header row, `[#Totals]` of
//!   one without a totals row and `[#Data]` of a table without data rows are `#REF!`.
//! - "This row" (`@`) is the cell of the table's column on the formula's row (whatever sheet
//!   the formula is on); a formula on a row outside the table's data rows gets `#VALUE!`
//!   (Excel's implicit intersection).
//! - Specifiers combine as Excel allows: `[#Headers],[#Data]`, `[#Data],[#Totals]`, any one
//!   of them alone, `#All`, `#This Row`; at most one column or column range.
//!
//! Dependency tracking needs nothing special: the range a reference resolves to is recorded by
//! the evaluation like any other reference. Formulas registered with a cached value take the
//! ranges their references resolve to (directly or through defined names) as static
//! precedents, and replacing the tables dirties the formulas that read what changed (a table
//! that appeared, went away or moved; a column name that now means another column or none):
//! through a structured reference, a bare table name, or a defined name whose definition
//! does.
//!
//! - A renamed column keeps its earlier names as aliases ([`vg_core::ListColumn::aliases`]):
//!   references written with them still mean it. References to a deleted column
//!   ([`vg_core::ListObject::removed_columns`]) are `#REF!`. Replacing the tables
//!   recalculates only formulas whose references now resolve differently, so renaming a
//!   column recalculates nothing. Editors rewrite the text when they show or save it
//!   ([`crate::column_edits`], [`crate::adjust_table_columns`]), as Excel does.
//! - A stored formula (registered with its cached value) naming a column its table does not
//!   have, and never had while editing, is not something Excel would have saved: the engine
//!   refuses it ([`crate::Unsupported::Table`]) and it keeps its cached value.
use crate::eval::{Ev, R};
use rustc_hash::FxHashMap;
use vg_core::{CellRange, CellRef, Col, ErrorKind, ListObject, Row, SheetId, SheetRange, Value};

/// Which rows of a table a structured reference selects.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum TableArea {
    /// `#Data` (the default): the rows between the header and totals rows.
    Data,
    /// `#All`: every row, header and totals included.
    All,
    /// `#Headers`: the header row.
    Headers,
    /// `#Totals`: the totals row.
    Totals,
    /// `[#Headers],[#Data]`.
    HeadersData,
    /// `[#Data],[#Totals]`.
    DataTotals,
    /// `#This Row` / `@`: the data row of the formula's cell.
    ThisRow,
}

/// A structured reference (`Sales[Amount]`, `[@Amount]`, ...), see the module docs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRef {
    /// The table name as written; None for an unqualified `[...]` (the table holding the
    /// formula's cell).
    pub table: Option<String>,
    pub area: TableArea,
    /// First and last column (unescaped names) of the selected columns; None = all columns.
    pub cols: Option<(String, String)>,
    /// The reference exactly as written (printed back unchanged).
    pub text: String,
}

impl TableRef {
    /// The reference in Excel's formula syntax (what `text` holds for a parsed one):
    /// `T[Col]`, `T[[#Headers],[A]:[B]]`, `[@Col]`, `T[@[Unit Price]]`, `T[#All]`, `T[]`.
    pub fn render(&self) -> String {
        let mut out = self.table.clone().unwrap_or_default();
        let simple = |n: &str| {
            !n.is_empty()
                && !n.starts_with(' ')
                && !n.ends_with(' ')
                && n.chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == ' ')
        };
        let cols = self.cols.as_ref().map(|(a, b)| {
            if a == b {
                format!("[{}]", escape(a))
            } else {
                format!("[{}]:[{}]", escape(a), escape(b))
            }
        });
        let area = match self.area {
            TableArea::Data => None,
            TableArea::All => Some("[#All]"),
            TableArea::Headers => Some("[#Headers]"),
            TableArea::Totals => Some("[#Totals]"),
            TableArea::HeadersData => Some("[#Headers],[#Data]"),
            TableArea::DataTotals => Some("[#Data],[#Totals]"),
            TableArea::ThisRow => {
                out.push_str("[@");
                match (&self.cols, &cols) {
                    (Some((a, b)), _) if a == b && simple(a) && !a.contains(' ') => out.push_str(a),
                    (_, Some(c)) => out.push_str(c),
                    _ => {}
                }
                out.push(']');
                return out;
            }
        };
        match (area, cols) {
            (None, None) => out.push_str("[]"),
            (None, Some(c)) => match &self.cols {
                Some((a, b)) if a == b && simple(a) => {
                    out.push('[');
                    out.push_str(a);
                    out.push(']');
                }
                _ => {
                    out.push('[');
                    out.push_str(&c);
                    out.push(']');
                }
            },
            // `T[#All]`: one specifier needs no inner brackets.
            (Some(a), None) if !a.contains(',') => out.push_str(a),
            (Some(a), c) => {
                out.push('[');
                out.push_str(a);
                if let Some(c) = c {
                    out.push(',');
                    out.push_str(&c);
                }
                out.push(']');
            }
        }
        out
    }

    /// A bare table name used as a reference: its data body (`Sales` = `Sales[]`).
    pub(crate) fn bare(name: &str) -> TableRef {
        TableRef {
            table: Some(name.to_string()),
            area: TableArea::Data,
            cols: None,
            text: name.to_string(),
        }
    }
}

fn bad<T>(msg: &str) -> Result<T, String> {
    Err(msg.to_string())
}

/// Removes the `'` escapes of a column name.
/// Escapes a column name for brackets (`[`, `]`, `#` and `'` take a `'`).
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '[' | ']' | '#' | '\'') {
            out.push('\'');
        }
        out.push(c);
    }
    out
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\'' {
            if let Some(n) = it.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Splits `s` at the top-level (outside brackets, escapes honoured) occurrences of `sep`.
fn split_top(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut last = 0;
    let mut it = s.char_indices();
    while let Some((k, c)) = it.next() {
        match c {
            '\'' => {
                it.next();
            }
            '[' => depth += 1,
            ']' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push(&s[last..k]);
                last = k + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&s[last..]);
    out
}

/// The text inside one `[...]` item (trimmed of surrounding spaces).
fn bracketed(item: &str) -> Result<&str, String> {
    let t = item.trim();
    match t.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        Some(inner) if crate::lexer::bracket_end(t, 0) == Some(t.len()) => Ok(inner),
        _ => bad("expected '[...]' in a structured reference"),
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Special {
    All,
    Data,
    Headers,
    Totals,
    ThisRow,
}

fn special(s: &str) -> Option<Special> {
    let s = s.strip_prefix('#')?;
    let norm: String = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    Some(match norm.as_str() {
        "all" => Special::All,
        "data" => Special::Data,
        "headers" => Special::Headers,
        "totals" => Special::Totals,
        "this row" => Special::ThisRow,
        _ => return None,
    })
}

fn area_of(sp: &[Special]) -> Result<TableArea, String> {
    let has = |x: Special| sp.contains(&x);
    let n = sp.len();
    Ok(match n {
        0 => TableArea::Data,
        1 => match sp[0] {
            Special::All => TableArea::All,
            Special::Data => TableArea::Data,
            Special::Headers => TableArea::Headers,
            Special::Totals => TableArea::Totals,
            Special::ThisRow => TableArea::ThisRow,
        },
        2 if has(Special::Headers) && has(Special::Data) => TableArea::HeadersData,
        2 if has(Special::Data) && has(Special::Totals) => TableArea::DataTotals,
        _ => return bad("this combination of table specifiers is not allowed"),
    })
}

/// A column name or `[A]:[B]` column range item.
fn column_item(item: &str) -> Result<(String, String), String> {
    let parts = split_top(item.trim(), ':');
    match parts.as_slice() {
        [one] => {
            let n = unescape(bracketed(one)?);
            Ok((n.clone(), n))
        }
        [a, b] => Ok((unescape(bracketed(a)?), unescape(bracketed(b)?))),
        _ => bad("invalid column range in a structured reference"),
    }
}

/// Parses the text between the outer brackets of a structured reference.
pub(crate) fn parse_table_ref(
    table: Option<&str>,
    body: &str,
    text: &str,
) -> Result<TableRef, String> {
    let mk = |area, cols| TableRef {
        table: table.map(str::to_string),
        area,
        cols,
        text: text.to_string(),
    };
    let lead = body.trim_start();
    if body.is_empty() {
        if table.is_none() {
            return bad("empty structured reference");
        }
        return Ok(mk(TableArea::Data, None));
    }
    if let Some(rest) = body.strip_prefix('@') {
        // `[@]`, `[@Col]`, `[@[Col]]`, `[@[A]:[B]]`.
        if rest.trim().is_empty() {
            return Ok(mk(TableArea::ThisRow, None));
        }
        let cols = if rest.trim_start().starts_with('[') {
            column_item(rest)?
        } else {
            let n = unescape(rest);
            (n.clone(), n)
        };
        return Ok(mk(TableArea::ThisRow, Some(cols)));
    }
    if lead.starts_with('[') {
        let mut specials = Vec::new();
        let mut cols = None;
        for item in split_top(body, ',') {
            let t = item.trim();
            if t.is_empty() {
                return bad("empty item in a structured reference");
            }
            let first = bracketed(split_top(t, ':')[0]).unwrap_or("");
            if first.starts_with('#') {
                let sp = special(bracketed(t)?).ok_or("unknown table specifier")?;
                if specials.contains(&sp) {
                    return bad("repeated table specifier");
                }
                specials.push(sp);
            } else {
                if cols.is_some() {
                    return bad("more than one column item in a structured reference");
                }
                cols = Some(column_item(t)?);
            }
        }
        return Ok(mk(area_of(&specials)?, cols));
    }
    if body.starts_with('#') {
        let sp = special(body).ok_or("unknown table specifier")?;
        return Ok(mk(area_of(&[sp])?, None));
    }
    let n = unescape(body);
    Ok(mk(TableArea::Data, Some((n.clone(), n))))
}

/// One table of the registry.
pub(crate) struct TableDef {
    pub sheet: SheetId,
    pub range: CellRange,
    pub header: bool,
    pub totals: bool,
    /// Upper-case column name -> offset from `range.c0` (first wins; current names before
    /// earlier names, see [`vg_core::ListColumn::aliases`]).
    cols: FxHashMap<String, u32>,
    /// Upper-case names of deleted columns (references to them are `#REF!`).
    removed: rustc_hash::FxHashSet<String>,
}

impl TableDef {
    fn col(&self, name: &str) -> Option<Col> {
        let off = *self.cols.get(&crate::names::name_key(name))?;
        self.range.c0.checked_add(off)
    }

    /// Whether `name` is (or was, before it was deleted) a column of the table.
    fn knows(&self, name: &str) -> bool {
        let k = crate::names::name_key(name);
        self.cols.contains_key(&k) || self.removed.contains(&k)
    }

    /// What every reference to the table resolves against, columns aside.
    fn geometry(&self) -> (SheetId, CellRange, bool, bool) {
        (self.sheet, self.range, self.header, self.totals)
    }

    /// Data rows (between header and totals), None when there are none.
    fn data(&self) -> Option<(Row, Row)> {
        let r0 = self.range.r0 + self.header as u64;
        let r1 = self.range.r1.checked_sub(self.totals as u64)?;
        (r0 <= r1).then_some((r0, r1))
    }
}

/// What [`TableReg::changes`] found.
#[derive(Default, Debug)]
pub(crate) struct TableChanges {
    pub tables: Vec<String>,
    pub cols: Vec<(String, String)>,
}

/// The tables formulas can refer to, by (upper-case) name and by sheet.
#[derive(Default)]
pub(crate) struct TableReg {
    defs: Vec<TableDef>,
    by_name: FxHashMap<String, u32>,
    by_sheet: FxHashMap<SheetId, Vec<u32>>,
    /// The tables the registry was built from (to detect a change).
    src: Vec<ListObject>,
}

impl TableReg {
    /// Builds the registry. Of tables with the same name (case-insensitively) the first wins;
    /// tables without a name or columns, or whose columns do not fit their range, are left out.
    pub(crate) fn new(tables: &[ListObject]) -> TableReg {
        let mut t = TableReg {
            src: tables.to_vec(),
            ..TableReg::default()
        };
        for lo in tables {
            let key = crate::names::name_key(&lo.name);
            let r = lo.range;
            if lo.name.is_empty()
                || t.by_name.contains_key(&key)
                || r.r0 > r.r1
                || r.c0 > r.c1
                || lo.columns.len() as u64 != r.cols() as u64
            {
                continue;
            }
            let mut cols = FxHashMap::default();
            for (i, c) in lo.columns.iter().enumerate() {
                cols.entry(crate::names::name_key(&c.name))
                    .or_insert(i as u32);
            }
            for (i, c) in lo.columns.iter().enumerate() {
                for a in &c.aliases {
                    cols.entry(crate::names::name_key(a)).or_insert(i as u32);
                }
            }
            let removed = lo
                .removed_columns
                .iter()
                .map(|n| crate::names::name_key(n))
                .collect();
            let id = t.defs.len() as u32;
            t.defs.push(TableDef {
                sheet: lo.sheet,
                range: r,
                header: lo.header_rows > 0,
                totals: lo.totals_rows > 0,
                cols,
                removed,
            });
            t.by_name.insert(key, id);
            t.by_sheet.entry(lo.sheet).or_default().push(id);
        }
        t
    }

    pub(crate) fn same_source(&self, tables: &[ListObject]) -> bool {
        self.src == tables
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    /// The table named `name` (case-insensitive).
    pub(crate) fn lookup(&self, name: &str) -> Option<&TableDef> {
        if self.defs.is_empty() {
            return None;
        }
        let id = *self.by_name.get(&crate::names::name_key(name))?;
        self.defs.get(id as usize)
    }

    /// Whether `t` names a table or column that is not there and never was while editing (a
    /// deleted column is `#REF!` and fine): not something Excel would have saved, so a
    /// stored formula with it keeps its cached value. An unqualified reference is checked
    /// against the table containing `at`, and is unknown without `at` or outside every table.
    pub(crate) fn unknown(&self, t: &TableRef, sheet: SheetId, at: Option<CellRef>) -> bool {
        let d = match (&t.table, at) {
            (Some(n), _) => self.lookup(n),
            (None, Some(at)) => self.containing(sheet, at),
            (None, None) => None,
        };
        let Some(d) = d else {
            return true;
        };
        t.cols
            .as_ref()
            .is_some_and(|(a, b)| !d.knows(a) || !d.knows(b))
    }

    /// How the references resolve differently in `new` than in `self`: the (upper-case)
    /// tables that appeared, went away or moved (every reference to them changes), and the
    /// (table, column) names that now mean another column or none (or one where there was
    /// none). A column renamed with its old name kept as an alias changes only its new name.
    pub(crate) fn changes(&self, new: &TableReg) -> TableChanges {
        let mut out = TableChanges::default();
        let names: rustc_hash::FxHashSet<&String> =
            self.by_name.keys().chain(new.by_name.keys()).collect();
        for key in names {
            let def = |r: &TableReg| {
                r.by_name
                    .get(key)
                    .and_then(|&i| r.defs.get(i as usize))
                    .map(|d| (d.geometry(), d.cols.clone()))
            };
            match (def(self), def(new)) {
                (Some((g0, c0)), Some((g1, c1))) if g0 == g1 => {
                    let (c0, c1) = (&c0, &c1);
                    for c in c0.keys().chain(c1.keys()) {
                        if c0.get(c) != c1.get(c) {
                            out.cols.push((key.clone(), c.clone()));
                        }
                    }
                }
                _ => out.tables.push(key.clone()),
            }
        }
        out.cols.sort_unstable();
        out.cols.dedup();
        out
    }

    /// The table containing cell `at` of `sheet` (tables of one sheet do not overlap; this
    /// looks at the tables of that sheet only).
    fn containing(&self, sheet: SheetId, at: CellRef) -> Option<&TableDef> {
        self.by_sheet
            .get(&sheet)?
            .iter()
            .filter_map(|&i| self.defs.get(i as usize))
            .find(|d| d.range.contains(at))
    }

    /// The tables of `sheet` intersecting `range`.
    fn intersecting(&self, sheet: SheetId, range: CellRange) -> impl Iterator<Item = &TableDef> {
        self.by_sheet
            .get(&sheet)
            .into_iter()
            .flatten()
            .filter_map(|&i| self.defs.get(i as usize))
            .filter(move |d| crate::util_intersect(d.range, range).is_some())
    }

    /// The range `t` refers to for a formula at (`sheet`, `at`). With `whole_column` "this
    /// row" stands for every data row (the precedents of a formula block, whose rows vary).
    pub(crate) fn resolve(
        &self,
        t: &TableRef,
        sheet: SheetId,
        at: CellRef,
        whole_column: bool,
    ) -> Result<SheetRange, ErrorKind> {
        let d = match &t.table {
            Some(n) => self.lookup(n),
            None => self.containing(sheet, at),
        }
        .ok_or(ErrorKind::Ref)?;
        let (c0, c1) = match &t.cols {
            None => (d.range.c0, d.range.c1),
            Some((a, b)) => {
                let (a, b) = (
                    d.col(a).ok_or(ErrorKind::Ref)?,
                    d.col(b).ok_or(ErrorKind::Ref)?,
                );
                (a.min(b), a.max(b))
            }
        };
        let r = d.range;
        let (r0, r1) = match t.area {
            TableArea::All => (r.r0, r.r1),
            TableArea::Data => d.data().ok_or(ErrorKind::Ref)?,
            TableArea::Headers if d.header => (r.r0, r.r0),
            TableArea::Totals if d.totals => (r.r1, r.r1),
            TableArea::Headers | TableArea::Totals => return Err(ErrorKind::Ref),
            TableArea::HeadersData => (r.r0, r.r1 - d.totals as u64),
            TableArea::DataTotals => (r.r0 + d.header as u64, r.r1),
            TableArea::ThisRow => {
                let (a, b) = d.data().ok_or(ErrorKind::Ref)?;
                if whole_column {
                    (a, b)
                } else if (a..=b).contains(&at.row) {
                    (at.row, at.row)
                } else {
                    return Err(ErrorKind::Value);
                }
            }
        };
        if r0 > r1 {
            return Err(ErrorKind::Ref);
        }
        Ok(SheetRange {
            sheet: d.sheet,
            range: CellRange { r0, c0, r1, c1 },
        })
    }

    /// The data body of the table `name` (a bare table name used as a reference).
    pub(crate) fn data_of(&self, name: &str) -> Option<Result<SheetRange, ErrorKind>> {
        let d = self.lookup(name)?;
        Some(match d.data() {
            Some((r0, r1)) => Ok(SheetRange {
                sheet: d.sheet,
                range: CellRange {
                    r0,
                    c0: d.range.c0,
                    r1,
                    c1: d.range.c1,
                },
            }),
            None => Err(ErrorKind::Ref),
        })
    }

    /// Every cell a formula block on `sheet` over `block` may read through `t` (a superset:
    /// "this row" covers the whole column, an unqualified reference every table the block
    /// overlaps).
    pub(crate) fn footprint(
        &self,
        t: &TableRef,
        sheet: SheetId,
        block: CellRange,
    ) -> Vec<SheetRange> {
        if t.table.is_some() {
            let at = CellRef {
                row: block.r0,
                col: block.c0,
            };
            return self.resolve(t, sheet, at, true).into_iter().collect();
        }
        self.intersecting(sheet, block)
            .filter_map(|d| {
                let at = CellRef {
                    row: d.range.r0,
                    col: d.range.c0,
                };
                self.resolve(t, sheet, at, true).ok()
            })
            .collect()
    }
}

/// Structured references of `e` (LAMBDA bodies included).
pub(crate) fn table_refs(e: &crate::Expr) -> Vec<&TableRef> {
    use crate::Expr;
    let mut out = Vec::new();
    let mut st = vec![e];
    while let Some(e) = st.pop() {
        match e {
            Expr::Table(t) => out.push(&**t),
            Expr::Unary(_, x) | Expr::Percent(x) => st.push(x),
            Expr::Binary(_, a, b) => {
                st.push(a);
                st.push(b);
            }
            Expr::Call { args, .. } => st.extend(args.iter()),
            Expr::Invoke(f, args) => {
                st.push(f);
                st.extend(args.iter());
            }
            Expr::Array(rows) => st.extend(rows.iter().flatten()),
            _ => {}
        }
    }
    out
}

impl Ev<'_> {
    /// The range a structured reference refers to for this formula (recorded as a dependency).
    pub(crate) fn table_ref(&self, t: &TableRef) -> R {
        let Some(reg) = self.tables else {
            return R::V(Value::Error(ErrorKind::Ref));
        };
        match reg.resolve(t, self.sheet, self.at, false) {
            Ok(sr) => {
                self.dep(sr);
                R::Ref(sr)
            }
            Err(k) => R::V(Value::Error(k)),
        }
    }

    /// A bare table name used as a reference (`SUM(Sales)`): its data body. None when no
    /// table has that name.
    pub(crate) fn table_name(&self, name: &str) -> Option<R> {
        let reg = self.tables?;
        Some(match reg.data_of(name)? {
            Ok(sr) => {
                self.dep(sr);
                R::Ref(sr)
            }
            Err(k) => R::V(Value::Error(k)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(table: Option<&str>, body: &str) -> Result<TableRef, String> {
        parse_table_ref(table, body, "")
    }

    fn cols(a: &str, b: &str) -> Option<(String, String)> {
        Some((a.into(), b.into()))
    }

    #[test]
    fn specifiers_parse() {
        let t = p(Some("T"), "Col").unwrap();
        assert_eq!((t.area, t.cols), (TableArea::Data, cols("Col", "Col")));
        let t = p(Some("T"), "").unwrap();
        assert_eq!((t.area, t.cols), (TableArea::Data, None));
        let t = p(Some("T"), "#All").unwrap();
        assert_eq!((t.area, t.cols), (TableArea::All, None));
        let t = p(Some("T"), "#totals").unwrap();
        assert_eq!(t.area, TableArea::Totals);
        let t = p(Some("T"), "[#Headers],[Col]").unwrap();
        assert_eq!((t.area, t.cols), (TableArea::Headers, cols("Col", "Col")));
        let t = p(Some("T"), "[#Data], [A]:[C]").unwrap();
        assert_eq!((t.area, t.cols), (TableArea::Data, cols("A", "C")));
        let t = p(Some("T"), "[#Headers],[#Data],[A]").unwrap();
        assert_eq!(t.area, TableArea::HeadersData);
        let t = p(Some("T"), "[#Data],[#Totals]").unwrap();
        assert_eq!(t.area, TableArea::DataTotals);
        let t = p(Some("T"), "[#This Row],[Unit Price]").unwrap();
        assert_eq!(
            (t.area, t.cols),
            (TableArea::ThisRow, cols("Unit Price", "Unit Price"))
        );
        let t = p(None, "@Qty").unwrap();
        assert_eq!(
            (t.area, t.cols, t.table),
            (TableArea::ThisRow, cols("Qty", "Qty"), None)
        );
        let t = p(None, "@[Unit Price]").unwrap();
        assert_eq!(t.cols, cols("Unit Price", "Unit Price"));
        let t = p(Some("T"), "@[A]:[B]").unwrap();
        assert_eq!((t.area, t.cols), (TableArea::ThisRow, cols("A", "B")));
        let t = p(Some("T"), "@").unwrap();
        assert_eq!((t.area, t.cols), (TableArea::ThisRow, None));
        // Escapes.
        let t = p(Some("T"), "[Price '[USD']]").unwrap();
        assert_eq!(t.cols, cols("Price [USD]", "Price [USD]"));
        let t = p(Some("T"), "[It''s '#1]").unwrap();
        assert_eq!(t.cols, cols("It's #1", "It's #1"));
    }

    #[test]
    fn bad_specifiers_are_rejected() {
        for (table, body) in [
            (Some("T"), "[#Headers],[#Totals]"),
            (Some("T"), "[#All],[#Data]"),
            (Some("T"), "[#Data],[#Data]"),
            (Some("T"), "[#Bogus]"),
            (Some("T"), "#Bogus"),
            (Some("T"), "[A],[B]"),
            (Some("T"), "[A]:[B]:[C]"),
            (Some("T"), "[A],"),
            (Some("T"), "[#This Row],[#Data]"),
            (None, ""),
        ] {
            assert!(p(table, body).is_err(), "{table:?}[{body}]");
        }
    }
}
