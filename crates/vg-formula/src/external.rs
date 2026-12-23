//! External workbook references (`[1]Sheet1!A1`): evaluation from the cache the file holds
//! for the other workbook, and the two spellings of the book: `[1]` in files, the file name
//! (`[Book2.xlsx]Sheet1!A1`, `'C:\dir\[Book2.xlsx]Sheet1'!A1`) on screen.
//!
//! Nothing here opens the other workbook; the cache is whatever the file stored
//! ([`vg_core::ExternalBook`]). Cells the cache does not hold read as empty, an unknown book,
//! sheet or name as `#REF!`.
use crate::lexer::{lex, Tok};
use crate::parse::ext_prefix_text;
use crate::{Expr, ExtBook, ExtRef, ExtTarget, ParseCtx, RefKind};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::{ArrayVal, Col, ErrorKind, ExternalBook, Row, SheetId, Value};

/// Largest number of cells an external range materialises.
const MAX_RANGE_CELLS: u64 = 1 << 22;

/// A link table as the formula functions of this module take it.
pub type ExternalLinks = [ExternalBook];

struct SheetCache {
    /// Lower-case name.
    name: String,
    cells: FxHashMap<(Row, Col), Value>,
    max_row: Row,
    max_col: Col,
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
                            max_row: 0,
                            max_col: 0,
                        };
                        for (r, col, v) in &s.cells {
                            c.max_row = c.max_row.max(*r);
                            c.max_col = c.max_col.max(*col);
                            c.cells.insert((*r, *col), v.clone());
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
            ExtTarget::Ref(kind) => match x.sheet.as_deref() {
                Some(sh) => book.read(sh, kind),
                None => err(ErrorKind::Ref),
            },
            ExtTarget::Name(name) => book.name_value(x.sheet.as_deref(), name),
        }
    }
}

impl BookCache {
    fn sheet(&self, name: &str) -> Option<&SheetCache> {
        let l = name.to_lowercase();
        self.sheets.iter().find(|s| s.name == l)
    }

    fn read(&self, sheet: &str, kind: &RefKind) -> Value {
        let Some(sh) = self.sheet(sheet) else {
            return Value::Error(ErrorKind::Ref);
        };
        let (r0, c0, r1, c1, single) = match kind {
            RefKind::Cell { row, col } => (row.idx, col.idx, row.idx, col.idx, true),
            RefKind::Range { r0, c0, r1, c1 } => (
                r0.idx.min(r1.idx),
                c0.idx.min(c1.idx),
                r0.idx.max(r1.idx),
                c0.idx.max(c1.idx),
                false,
            ),
            // Whole columns / rows: only what the cache holds can matter.
            RefKind::Cols { c0, c1 } => {
                (0, c0.idx.min(c1.idx), sh.max_row, c0.idx.max(c1.idx), false)
            }
            RefKind::Rows { r0, r1 } => (
                r0.idx.min(r1.idx),
                0,
                r0.idx.max(r1.idx),
                u64::from(sh.max_col),
                false,
            ),
        };
        let get = |r: u64, c: u64| match u32::try_from(c) {
            Ok(c) => sh.cells.get(&(r, c)).cloned().unwrap_or(Value::Empty),
            Err(_) => Value::Empty,
        };
        if single {
            return get(r0, c0);
        }
        let (rows, cols) = (r1 - r0 + 1, c1 - c0 + 1);
        if rows.saturating_mul(cols) > MAX_RANGE_CELLS {
            return Value::Error(ErrorKind::Ref);
        }
        let mut data = Vec::with_capacity((rows * cols) as usize);
        for r in r0..=r1 {
            for c in c0..=c1 {
                data.push(get(r, c));
            }
        }
        Value::Array(Arc::new(ArrayVal {
            rows: rows as u32,
            cols: cols as u32,
            data,
        }))
    }

    fn name_value(&self, sheet: Option<&str>, name: &str) -> Value {
        let l = name.to_lowercase();
        let scope = sheet.and_then(|s| {
            let sl = s.to_lowercase();
            self.sheets.iter().position(|x| x.name == sl)
        });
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
pub(crate) fn external_refs(e: &Expr) -> Vec<&ExtRef> {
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
fn rewrite_prefixes(src: &str, f: &mut dyn FnMut(&ExtBook) -> Option<ExtBook>) -> Option<String> {
    let toks = lex(src).ok()?;
    let mut out = String::with_capacity(src.len() + 16);
    let mut last = 0usize;
    for t in &toks {
        if let Tok::ExtSheet { book, sheet } = &t.t {
            let nb = f(book)?;
            out.push_str(&src[last..t.start]);
            out.push_str(&ext_prefix_text(&nb, sheet.as_deref()));
            last = t.end;
        }
    }
    out.push_str(&src[last..]);
    Some(out)
}

fn is_dir_char(c: char) -> bool {
    c == '/' || c == '\\'
}

/// The formula as the user sees it: `[1]Sheet1!A1` becomes `[Book2.xlsx]Sheet1!A1` (with the
/// folder, quoted, when the link has one: `'C:\data\[Book2.xlsx]Sheet1'!A1`). Links the
/// workbook does not have keep their `[n]`; text that does not tokenize is returned as is.
pub fn display_external(src: &str, books: &ExternalLinks) -> String {
    if !src.contains('[') {
        return src.to_string();
    }
    rewrite_prefixes(src, &mut |b| {
        Some(match b {
            ExtBook::Index(n) => match (*n as usize).checked_sub(1).and_then(|i| books.get(i)) {
                Some(bk) if !bk.file_name().is_empty() => ExtBook::File {
                    dir: bk.dir().to_string(),
                    name: bk.file_name().to_string(),
                },
                _ => b.clone(),
            },
            other => other.clone(),
        })
    })
    .unwrap_or_else(|| src.to_string())
}

/// The inverse of [`display_external`], for text the user typed: every book given by file
/// name becomes the `[n]` of the existing link to that file (a folder, when typed, must match
/// the link's). `Err` names the first file the workbook has no link to: typing a formula
/// never creates a link.
pub fn resolve_external_books(src: &str, books: &ExternalLinks) -> Result<String, String> {
    if !src.contains('[') {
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
                            == norm(dir).trim_end_matches(is_dir_char))
            });
            match hit {
                Some(i) => Some(ExtBook::Index(i as u32 + 1)),
                None => {
                    missing = Some(name.clone());
                    None
                }
            }
        }
    });
    match (out, missing) {
        (Some(s), _) => Ok(s),
        (None, Some(m)) => Err(format!("this workbook has no link to '{m}'")),
        (None, None) => Ok(src.to_string()),
    }
}
