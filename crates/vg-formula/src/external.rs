//! External workbook references (`[1]Sheet1!A1`): evaluation from the cache the file holds
//! for the other workbook, and the two spellings of the book: `[1]` in files, the file name
//! (`[Book2.xlsx]Sheet1!A1`, `'C:\dir\[Book2.xlsx]Sheet1'!A1`) on screen.
//!
//! Nothing here opens the other workbook; the cache is whatever the file stored
//! ([`vg_core::ExternalBook`]). Cells the cache does not hold read as empty, an unknown book,
//! sheet or name as `#REF!`.
use crate::lexer::{has_spoofing_chars, lex, Tok};
use crate::parse::ext_prefix_text;
use crate::{Expr, ExtBook, ExtRef, ExtTarget, ParseCtx, RefKind};
use rustc_hash::FxHashMap;
use std::sync::{Arc, Mutex};
use vg_core::{ArrayVal, Col, ErrorKind, ExternalBook, Row, SheetId, Value};

/// Largest number of cells an external range materialises as an array: the work of reading a
/// range of an untrusted file stays bounded (and, memoised, is done once per range).
const MAX_RANGE_CELLS: u64 = 1 << 20;
/// Cells of memoised arrays kept per sheet.
const MAX_MEMO_CELLS: u64 = 1 << 23;

/// A link table as the formula functions of this module take it.
pub type ExternalLinks = [ExternalBook];

struct SheetCache {
    /// Lower-case name.
    name: String,
    cells: FxHashMap<(Row, Col), Value>,
    /// Arrays already built for a range (formulas read the same range again and again);
    /// dropped with the cache. Bounded by [`MAX_MEMO_CELLS`].
    memo: Mutex<(FxHashMap<RefKind, Value>, u64)>,
    /// Last cached row of each column, last cached column of each row (whole-axis reads).
    col_last: FxHashMap<u32, Row>,
    row_last: FxHashMap<Row, u32>,
}

struct BookCache {
    sheets: Vec<SheetCache>,
    /// (lower-case name, sheet scope, refers_to).
    names: Vec<(String, Option<usize>, String)>,
}

/// The cached cells of the linked workbooks, indexed for evaluation.
#[derive(Default)]
pub(crate) struct ExternalReg {
    books: Vec<BookCache>,
}

impl ExternalReg {
    pub(crate) fn new(books: &[ExternalBook]) -> ExternalReg {
        let books = books
            .iter()
            .map(|b| BookCache {
                sheets: b
                    .sheets
                    .iter()
                    .map(|s| {
                        let mut c = SheetCache {
                            name: s.name.to_lowercase(),
                            cells: FxHashMap::default(),
                            memo: Mutex::default(),
                            col_last: FxHashMap::default(),
                            row_last: FxHashMap::default(),
                        };
                        for (r, col, v) in &s.cells {
                            c.cells.insert((*r, *col), v.clone());
                            let cl = c.col_last.entry(*col).or_insert(*r);
                            *cl = (*cl).max(*r);
                            let rl = c.row_last.entry(*r).or_insert(*col);
                            *rl = (*rl).max(*col);
                        }
                        c
                    })
                    .collect(),
                names: b
                    .names
                    .iter()
                    .map(|n| (n.name.to_lowercase(), n.sheet, n.refers_to.clone()))
                    .collect(),
            })
            .collect();
        ExternalReg { books }
    }

    /// Whether book `n` (1-based) exists.
    pub(crate) fn has_book(&self, n: u32) -> bool {
        (n as usize)
            .checked_sub(1)
            .is_some_and(|i| i < self.books.len())
    }

    /// The rows and columns the reference spans in the other workbook (what ROWS and COLUMNS
    /// report), None when its book or sheet is not in the cache or it names a defined name.
    pub(crate) fn dims(&self, x: &ExtRef) -> Option<(u64, u64)> {
        let ExtTarget::Ref(kind) = &x.target else {
            return None;
        };
        let ExtBook::Index(n) = &x.book else {
            return None;
        };
        let book = (*n as usize)
            .checked_sub(1)
            .and_then(|i| self.books.get(i))?;
        book.sheet(x.sheet.as_deref()?)?;
        if x.sheet_end.is_some() {
            // A 3D reference is only read by the functions that take one, never by ROWS,
            // COLUMNS or ISREF.
            return None;
        }
        Some(match kind {
            RefKind::Cell { .. } => (1, 1),
            RefKind::Range { r0, c0, r1, c1 } => {
                (r0.idx.abs_diff(r1.idx) + 1, c0.idx.abs_diff(c1.idx) + 1)
            }
            RefKind::Cols { c0, c1 } => (1 << 20, c0.idx.abs_diff(c1.idx) + 1),
            RefKind::Rows { r0, r1 } => (r0.idx.abs_diff(r1.idx) + 1, 1 << 14),
        })
    }

    /// The values of a 3D external reference, one per sheet of the span in the other
    /// workbook's tab order, each as an array (so a text cell counts like it does in a range).
    /// `#REF!` when the book or one of the two sheets is not in the cache.
    pub(crate) fn resolve_3d(&self, x: &ExtRef) -> Result<Vec<Value>, ErrorKind> {
        let (ExtBook::Index(n), ExtTarget::Ref(kind), Some(a), Some(b)) = (
            &x.book,
            &x.target,
            x.sheet.as_deref(),
            x.sheet_end.as_deref(),
        ) else {
            return Err(ErrorKind::Ref);
        };
        let book = (*n as usize)
            .checked_sub(1)
            .and_then(|i| self.books.get(i))
            .ok_or(ErrorKind::Ref)?;
        let (lo, hi) = book.span(a, b).ok_or(ErrorKind::Ref)?;
        Ok(book.sheets[lo..=hi]
            .iter()
            .map(|s| match s.read(kind) {
                Value::Array(a) => Value::Array(a),
                v => Value::Array(Arc::new(ArrayVal {
                    rows: 1,
                    cols: 1,
                    data: vec![v],
                })),
            })
            .collect())
    }

    /// The value of an external reference.
    pub(crate) fn resolve(&self, x: &ExtRef) -> Value {
        let err = |k| Value::Error(k);
        let ExtBook::Index(n) = &x.book else {
            return err(ErrorKind::Ref);
        };
        let Some(book) = (*n as usize).checked_sub(1).and_then(|i| self.books.get(i)) else {
            return err(ErrorKind::Ref);
        };
        match &x.target {
            // Outside the functions that take 3D references it is `#VALUE!`, as an internal
            // one is.
            ExtTarget::Ref(_) if x.sheet_end.is_some() => err(ErrorKind::Value),
            ExtTarget::Ref(kind) => match x.sheet.as_deref() {
                Some(sh) => book.read(sh, kind),
                None => err(ErrorKind::Ref),
            },
            ExtTarget::Name(name) => book.name_value(x.sheet.as_deref(), name),
        }
    }
}

impl SheetCache {
    /// The cells of `kind`: a single cell as a value, anything larger as an array. Whole
    /// columns and rows reach as far as the cached cells in them do.
    fn read(&self, kind: &RefKind) -> Value {
        if let RefKind::Cell { row, col } = kind {
            return u32::try_from(col.idx)
                .ok()
                .and_then(|c| self.cells.get(&(row.idx, c)))
                .cloned()
                .unwrap_or(Value::Empty);
        }
        // Arrays already built are reused: the memo comes before any work.
        if let Some(v) = self.memo.lock().ok().and_then(|m| m.0.get(kind).cloned()) {
            return v;
        }
        let (r0, c0, r1, c1) = match kind {
            RefKind::Cell { .. } => return Value::Empty,
            RefKind::Range { r0, c0, r1, c1 } => (
                r0.idx.min(r1.idx),
                c0.idx.min(c1.idx),
                r0.idx.max(r1.idx),
                c0.idx.max(c1.idx),
            ),
            RefKind::Cols { c0, c1 } => {
                let (c0, c1) = (c0.idx.min(c1.idx), c0.idx.max(c1.idx));
                let in_range = |c: &u32| (c0..=c1).contains(&u64::from(*c));
                let last = if c1 - c0 < self.col_last.len() as u64 {
                    (c0..=c1)
                        .filter_map(|c| u32::try_from(c).ok().and_then(|c| self.col_last.get(&c)))
                        .max()
                        .copied()
                } else {
                    self.col_last
                        .iter()
                        .filter(|(c, _)| in_range(c))
                        .map(|(_, r)| *r)
                        .max()
                };
                (0, c0, last.unwrap_or(0), c1)
            }
            RefKind::Rows { r0, r1 } => {
                let (r0, r1) = (r0.idx.min(r1.idx), r0.idx.max(r1.idx));
                let last = if r1 - r0 < self.row_last.len() as u64 {
                    (r0..=r1)
                        .filter_map(|r| self.row_last.get(&r))
                        .max()
                        .copied()
                } else {
                    self.row_last
                        .iter()
                        .filter(|(r, _)| (r0..=r1).contains(r))
                        .map(|(_, c)| *c)
                        .max()
                };
                (r0, 0, r1, u64::from(last.unwrap_or(0)))
            }
        };
        let (rows, cols) = (r1 - r0 + 1, c1 - c0 + 1);
        let area = rows.saturating_mul(cols);
        if area > MAX_RANGE_CELLS {
            return Value::Error(ErrorKind::Ref);
        }
        let mut data = vec![Value::Empty; area as usize];
        if area <= self.cells.len() as u64 {
            for r in r0..=r1 {
                for c in c0..=c1 {
                    if let Some(v) = u32::try_from(c).ok().and_then(|c| self.cells.get(&(r, c))) {
                        data[((r - r0) * cols + (c - c0)) as usize] = v.clone();
                    }
                }
            }
        } else {
            // Few cached cells in a big range: visit the cells, not the range.
            for ((r, c), v) in &self.cells {
                let c = u64::from(*c);
                if (r0..=r1).contains(r) && (c0..=c1).contains(&c) {
                    data[((r - r0) * cols + (c - c0)) as usize] = v.clone();
                }
            }
        }
        let v = Value::Array(Arc::new(ArrayVal {
            rows: rows as u32,
            cols: cols as u32,
            data,
        }));
        if let Ok(mut m) = self.memo.lock() {
            if m.1 + area > MAX_MEMO_CELLS {
                m.0.clear();
                m.1 = 0;
            }
            m.1 += area;
            m.0.insert(kind.clone(), v.clone());
        }
        v
    }
}

impl BookCache {
    fn sheet(&self, name: &str) -> Option<&SheetCache> {
        let l = name.to_lowercase();
        self.sheets.iter().find(|s| s.name == l)
    }

    /// Positions of the sheets `a` and `b` in tab order, first to last.
    fn span(&self, a: &str, b: &str) -> Option<(usize, usize)> {
        let pos = |n: &str| {
            let l = n.to_lowercase();
            self.sheets.iter().position(|s| s.name == l)
        };
        let (x, y) = (pos(a)?, pos(b)?);
        Some((x.min(y), x.max(y)))
    }

    fn read(&self, sheet: &str, kind: &RefKind) -> Value {
        match self.sheet(sheet) {
            Some(sh) => sh.read(kind),
            None => Value::Error(ErrorKind::Ref),
        }
    }

    fn name_value(&self, sheet: Option<&str>, name: &str) -> Value {
        let l = name.to_lowercase();
        let scope = match sheet {
            Some(s) => {
                let sl = s.to_lowercase();
                match self.sheets.iter().position(|x| x.name == sl) {
                    Some(i) => Some(i),
                    None => return Value::Error(ErrorKind::Ref),
                }
            }
            None => None,
        };
        let def = self
            .names
            .iter()
            .find(|(n, sc, _)| *n == l && scope.is_some() && *sc == scope)
            .or_else(|| self.names.iter().find(|(n, sc, _)| *n == l && sc.is_none()));
        let Some((_, _, refers)) = def else {
            return Value::Error(ErrorKind::Ref);
        };
        let ctx = ParseCtx {
            sheet: SheetId(0),
            sheet_names: Vec::new(),
        };
        match crate::parse::parse(refers.trim_start_matches('='), &ctx) {
            Ok(Expr::Ref(r)) => match r.sheet {
                Some(sh) => self.read(&sh, &r.kind),
                None => Value::Error(ErrorKind::Ref),
            },
            Ok(Expr::Num(n)) => Value::Number(n),
            Ok(Expr::Str(s)) => Value::Text(s),
            Ok(Expr::Bool(b)) => Value::Bool(b),
            _ => Value::Error(ErrorKind::Ref),
        }
    }
}

/// Every external reference of `e`.
pub fn external_refs(e: &Expr) -> Vec<&ExtRef> {
    let mut out = Vec::new();
    let mut st = vec![e];
    while let Some(e) = st.pop() {
        match e {
            Expr::External(x) => out.push(&**x),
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

/// Rewrites the book of every external prefix of `src` with `f`, leaving the rest of the text
/// (spacing, case, strings) alone. None when the text does not tokenize or `f` gives up.
fn rewrite_prefixes(
    src: &str,
    f: &mut dyn FnMut(&ExtBook) -> Option<ExtBook>,
) -> Result<Option<String>, String> {
    let toks = lex(src).map_err(|e| e.msg)?;
    let mut out = String::with_capacity(src.len() + 16);
    let mut last = 0usize;
    for t in &toks {
        if let Tok::ExtSheet {
            book,
            sheet,
            sheet_end,
        } = &t.t
        {
            let Some(nb) = f(book) else {
                return Ok(None);
            };
            out.push_str(&src[last..t.start]);
            out.push_str(&ext_prefix_text(
                &nb,
                sheet.as_deref(),
                sheet_end.as_deref(),
            ));
            last = t.end;
        }
    }
    out.push_str(&src[last..]);
    Ok(Some(out))
}

/// The formula as the user sees it: `[1]Sheet1!A1` becomes `[Book2.xlsx]Sheet1!A1` (with the
/// folder, quoted, when the link has one: `'C:\data\[Book2.xlsx]Sheet1'!A1`). Links the
/// workbook does not have keep their `[n]`; text that does not tokenize is returned as is.
pub fn display_external(src: &str, books: &ExternalLinks) -> String {
    if !src.contains('[') {
        return src.to_string();
    }
    let shown = rewrite_prefixes(src, &mut |b| {
        Some(match b {
            ExtBook::Index(n) => match (*n as usize).checked_sub(1).and_then(|i| books.get(i)) {
                // A path with control or direction-changing characters is not shown.
                Some(bk)
                    if !bk.file_name().is_empty()
                        && !has_spoofing_chars(bk.dir())
                        && !has_spoofing_chars(bk.file_name()) =>
                {
                    ExtBook::File {
                        dir: bk.dir().to_string(),
                        name: bk.file_name().to_string(),
                    }
                }
                _ => b.clone(),
            },
            other => other.clone(),
        })
    });
    match shown {
        Ok(Some(s)) => s,
        _ => src.to_string(),
    }
}

/// Renumbers the `[n]` of every external prefix of `src` (a formula as files store it) with
/// `f`, which gives the new number of link `n`; used when links are dropped and the rest move
/// up. A prefix `f` has no number for, or text that does not tokenize, is left as it is.
pub fn renumber_external_links(src: &str, f: &dyn Fn(u32) -> Option<u32>) -> String {
    if !src.contains('[') {
        return src.to_string();
    }
    let out = rewrite_prefixes(src, &mut |b| match b {
        ExtBook::Index(n) => f(*n).map(ExtBook::Index),
        other => Some(other.clone()),
    });
    match out {
        Ok(Some(s)) => s,
        _ => src.to_string(),
    }
}

/// The inverse of [`display_external`], for text the user typed: every book given by file
/// name becomes the `[n]` of the existing link to that file (a folder, when typed, must match
/// the link's). `Err` names the first file the workbook has no link to: typing a formula
/// never creates a link.
pub fn resolve_external_books(src: &str, books: &ExternalLinks) -> Result<String, String> {
    if !src.contains('[') && !src.contains('!') {
        return Ok(src.to_string());
    }
    let mut missing: Option<String> = None;
    let out = rewrite_prefixes(src, &mut |b| match b {
        ExtBook::Index(_) => Some(b.clone()),
        ExtBook::File { dir, name } => {
            let norm = |s: &str| s.replace('/', "\\").to_lowercase();
            let hit = books.iter().position(|bk| {
                bk.file_name().eq_ignore_ascii_case(name)
                    && (dir.is_empty()
                        || norm(bk.dir()).trim_end_matches('\\')
                            == norm(dir).trim_end_matches('\\'))
            });
            match hit {
                Some(i) => Some(ExtBook::Index(i as u32 + 1)),
                None => {
                    missing = Some(name.clone());
                    None
                }
            }
        }
    })?;
    match (out, missing) {
        (Some(s), _) => Ok(s),
        (None, Some(m)) => Err(format!("this workbook has no link to '{m}'")),
        (None, None) => Ok(src.to_string()),
    }
}
