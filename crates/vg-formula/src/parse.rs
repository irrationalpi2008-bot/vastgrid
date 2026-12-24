//! Pratt parser and canonical printer.
use crate::lexer::{lex, Tok, Token};
use crate::{Axis, BinOp, Expr, ParseCtx, ParseError, RefExpr, RefKind, UnOp};
use std::sync::Arc;
use vg_core::{col_name, ErrorKind};

/// Maximum formula length in characters (Excel limit).
pub const MAX_FORMULA_LEN: usize = 8192;
/// Maximum number of function arguments.
pub const MAX_ARGS: usize = 255;
/// Maximum nesting of function calls / parentheses.
pub const MAX_NESTING: usize = 64;
/// Maximum depth of the syntax tree (guards recursive evaluation against stack overflow).
pub const MAX_TREE_DEPTH: usize = 1024;
/// Largest 0-based column index (XFD).
pub const MAX_COL: u64 = 16_383;
/// Largest 0-based row index accepted in references (vastgrid supports sheets far beyond
/// Excel's 1,048,576 rows).
pub const MAX_ROW: u64 = u32::MAX as u64 - 1;

fn perr<T>(msg: &str, pos: usize) -> Result<T, ParseError> {
    Err(ParseError {
        msg: msg.to_string(),
        pos,
    })
}

/// Parsed pieces of a word that may be a reference.
pub(crate) fn parse_col_axis(w: &str) -> Option<Axis> {
    let (abs, rest) = match w.strip_prefix('$') {
        Some(r) => (true, r),
        None => (false, w),
    };
    if rest.is_empty() || rest.len() > 3 || !rest.bytes().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut acc: u64 = 0;
    for ch in rest.bytes() {
        acc = acc * 26 + (ch.to_ascii_uppercase() - b'A' + 1) as u64;
    }
    let idx = acc - 1;
    (idx <= MAX_COL).then_some(Axis { idx, abs })
}

pub(crate) fn parse_row_axis(w: &str) -> Option<Axis> {
    let (abs, rest) = match w.strip_prefix('$') {
        Some(r) => (true, r),
        None => (false, w),
    };
    if rest.is_empty() || rest.len() > 10 || !rest.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n: u64 = rest.parse().ok()?;
    (n >= 1 && n - 1 <= MAX_ROW).then(|| Axis { idx: n - 1, abs })
}

/// "$A$1" -> (row, col).
pub(crate) fn parse_cell_word(w: &str) -> Option<(Axis, Axis)> {
    let b = w.as_bytes();
    let mut i = 0;
    if b.first() == Some(&b'$') {
        i = 1;
    }
    while i < b.len() && b[i].is_ascii_alphabetic() {
        i += 1;
    }
    let col = parse_col_axis(&w[..i])?;
    let row = parse_row_axis(&w[i..])?;
    Some((row, col))
}

fn num_token_row(t: &Tok, src: &str, tok: &Token) -> Option<Axis> {
    match t {
        Tok::Num(_) => parse_row_axis(&src[tok.start..tok.end]),
        Tok::Word(w) => parse_row_axis(w),
        _ => None,
    }
}

struct P<'a> {
    src: &'a str,
    toks: Vec<Token>,
    i: usize,
    nest: usize,
}

const BP_UNARY_OPERAND: u8 = 13;

fn infix_bp(t: &Tok, allow_union: bool) -> Option<(u8, u8, BinOp)> {
    let op = match t {
        Tok::Op(c) => *c,
        _ => return None,
    };
    Some(match op {
        '=' => (1, 2, BinOp::Eq),
        'N' => (1, 2, BinOp::Ne),
        '<' => (1, 2, BinOp::Lt),
        'L' => (1, 2, BinOp::Le),
        '>' => (1, 2, BinOp::Gt),
        'G' => (1, 2, BinOp::Ge),
        '&' => (3, 4, BinOp::Concat),
        '+' => (5, 6, BinOp::Add),
        '-' => (5, 6, BinOp::Sub),
        '*' => (7, 8, BinOp::Mul),
        '/' => (7, 8, BinOp::Div),
        '^' => (9, 10, BinOp::Pow),
        ',' if allow_union => (13, 14, BinOp::Union),
        ':' => (17, 18, BinOp::Range),
        _ => return None,
    })
}

const BP_PERCENT: u8 = 11;
const BP_INTERSECT: (u8, u8) = (15, 16);

impl P<'_> {
    fn peek(&self) -> &Tok {
        &self.toks[self.i].t
    }
    fn tok(&self) -> &Token {
        &self.toks[self.i]
    }
    fn tok_at(&self, k: usize) -> &Tok {
        &self.toks[(self.i + k).min(self.toks.len() - 1)].t
    }
    fn bump(&mut self) -> Token {
        let t = self.toks[self.i].clone();
        if self.i + 1 < self.toks.len() {
            self.i += 1;
        }
        t
    }
    fn pos(&self) -> usize {
        self.toks[self.i].start
    }
    fn expect_op(&mut self, c: char) -> Result<(), ParseError> {
        if self.peek() == &Tok::Op(c) {
            self.bump();
            Ok(())
        } else {
            perr(&format!("expected '{c}'"), self.pos())
        }
    }
    fn enter(&mut self) -> Result<(), ParseError> {
        self.nest += 1;
        if self.nest > MAX_NESTING {
            return perr("too many nesting levels", self.pos());
        }
        Ok(())
    }

    fn expr(&mut self, min_bp: u8, allow_union: bool) -> Result<Expr, ParseError> {
        // Prefix operators (iterative so long chains cannot overflow the stack).
        let mut prefix = Vec::new();
        loop {
            match self.peek() {
                Tok::Op('-') => {
                    self.bump();
                    prefix.push(UnOp::Neg);
                }
                Tok::Op('+') => {
                    self.bump();
                    prefix.push(UnOp::Plus);
                }
                _ => break,
            }
        }
        // A call or a parenthesised expression may be invoked: `LAMBDA(x,x+1)(5)`.
        let paren = self.peek() == &Tok::Op('(');
        let mut callable = prefix.is_empty();
        let mut lhs = if prefix.is_empty() {
            self.primary()?
        } else {
            let mut e = self.expr(BP_UNARY_OPERAND, allow_union)?;
            for op in prefix.into_iter().rev() {
                e = Expr::Unary(op, Box::new(e));
            }
            e
        };
        callable = callable && (paren || matches!(lhs, Expr::Call { .. }));
        loop {
            let t = self.peek().clone();
            // `A1#`: the spill range of the dynamic-array formula at A1, stored in files as
            // `_xlfn.ANCHORARRAY(A1)`. Binds tighter than every other operator.
            if t == Tok::Op('#') && !self.tok().ws {
                if !matches!(&lhs, Expr::Ref(r) if matches!(r.kind, crate::RefKind::Cell { .. })) {
                    return perr("'#' must follow a cell reference", self.pos());
                }
                self.bump();
                lhs = Expr::Call {
                    name: "ANCHORARRAY".into(),
                    args: vec![lhs],
                };
                callable = false;
                continue;
            }
            if callable && t == Tok::Op('(') && !self.tok().ws {
                let args = self.arg_list()?;
                lhs = Expr::Invoke(Box::new(lhs), args);
                continue;
            }
            callable = false;
            if t == Tok::Op('%') {
                if BP_PERCENT < min_bp {
                    break;
                }
                self.bump();
                lhs = Expr::Percent(Box::new(lhs));
                continue;
            }
            if let Some((l, r, op)) = infix_bp(&t, allow_union) {
                if l < min_bp {
                    break;
                }
                self.bump();
                let rhs = self.expr(r, allow_union)?;
                lhs = match (op, lhs, rhs) {
                    (BinOp::Range, Expr::Ref(a), Expr::Ref(b)) => join_cells(a, b),
                    (_, lhs, rhs) => Expr::Binary(op, Box::new(lhs), Box::new(rhs)),
                };
                continue;
            }
            // Intersection: whitespace followed by something that starts a reference operand.
            let starts_operand = matches!(
                t,
                Tok::Word(_)
                    | Tok::Sheet(_)
                    | Tok::Sheets(..)
                    | Tok::ExtSheet { .. }
                    | Tok::Struct { .. }
                    | Tok::Op('(')
            ) || (matches!(t, Tok::Num(_)) && self.tok_at(1) == &Tok::Op(':'));
            if self.tok().ws && starts_operand && is_refish(&lhs) {
                if BP_INTERSECT.0 < min_bp {
                    break;
                }
                let rhs = self.expr(BP_INTERSECT.1, allow_union)?;
                lhs = Expr::Binary(BinOp::Intersect, Box::new(lhs), Box::new(rhs));
                continue;
            }
            break;
        }
        Ok(lhs)
    }

    fn primary(&mut self) -> Result<Expr, ParseError> {
        let tok = self.tok().clone();
        match &tok.t {
            Tok::Num(n) => {
                // Row range "1:3".
                if self.tok_at(1) == &Tok::Op(':') {
                    if let (Some(r0), Some(r1)) =
                        (num_token_row(&tok.t, self.src, &tok), self.row_tok_at(2))
                    {
                        self.bump();
                        self.bump();
                        self.bump();
                        return Ok(Expr::Ref(RefExpr::new(None, RefKind::Rows { r0, r1 })));
                    }
                }
                self.bump();
                Ok(Expr::Num(*n))
            }
            Tok::Str(s) => {
                self.bump();
                Ok(Expr::Str(Arc::from(s.as_str())))
            }
            Tok::Err(k) => {
                self.bump();
                Ok(Expr::Err(*k))
            }
            Tok::Sheet(name) => {
                self.bump();
                let name = name.clone();
                if let Tok::Err(ErrorKind::Ref) = self.peek() {
                    self.bump();
                    return Ok(Expr::Err(ErrorKind::Ref));
                }
                match self.ref_atom(Some(name), None)? {
                    Some(e) => Ok(e),
                    None => perr("expected a reference after sheet name", self.pos()),
                }
            }
            Tok::ExtSheet {
                book,
                sheet,
                sheet_end,
            } => {
                self.bump();
                self.external(book.clone(), sheet.clone(), sheet_end.clone(), tok.start)
            }
            Tok::Sheets(first, last) => {
                self.bump();
                let (first, last) = (first.clone(), last.clone());
                if let Tok::Err(ErrorKind::Ref) = self.peek() {
                    self.bump();
                    return Ok(Expr::Err(ErrorKind::Ref));
                }
                match self.ref_atom(Some(first), Some(last))? {
                    Some(e) => Ok(e),
                    None => perr("expected a reference after sheet range", self.pos()),
                }
            }
            Tok::Struct { table, body } => {
                let text = &self.src[tok.start..tok.end];
                let t = crate::tables::parse_table_ref(table.as_deref(), body, text).map_err(
                    |msg| ParseError {
                        msg,
                        pos: tok.start,
                    },
                )?;
                self.bump();
                Ok(Expr::Table(Box::new(t)))
            }
            Tok::Word(w) => {
                let w = w.clone();
                if self.call_at(0) {
                    return self.call(&w);
                }
                if let Some(e) = self.ref_atom(None, None)? {
                    return Ok(e);
                }
                self.bump();
                if w.eq_ignore_ascii_case("TRUE") {
                    Ok(Expr::Bool(true))
                } else if w.eq_ignore_ascii_case("FALSE") {
                    Ok(Expr::Bool(false))
                } else if w.contains('$') {
                    perr("invalid reference", tok.start)
                } else {
                    Ok(Expr::Name(w))
                }
            }
            Tok::Op('(') => {
                self.bump();
                self.enter()?;
                let e = self.expr(0, true)?;
                self.expect_op(')')?;
                self.nest -= 1;
                Ok(e)
            }
            Tok::Op('{') => self.array(),
            Tok::Op('@') => {
                self.bump();
                // `@x` is the call `SINGLE(x)`, and counts as one level like it.
                self.enter()?;
                let e = self.expr(BP_UNARY_OPERAND, false)?;
                self.nest -= 1;
                Ok(Expr::Call {
                    name: "SINGLE".into(),
                    args: vec![e],
                })
            }
            Tok::Eof => perr("unexpected end of formula", tok.start),
            _ => perr("unexpected token", tok.start),
        }
    }

    /// True when the word at cursor+k starts a function call: it is followed by '('. A word
    /// that reads as a cell reference must be followed by '(' immediately; with whitespace in
    /// between (`A1 (B1)`) the space is the intersection operator.
    fn call_at(&self, k: usize) -> bool {
        let j = self.i + k + 1;
        if j >= self.toks.len() || self.toks[j].t != Tok::Op('(') {
            return false;
        }
        if !self.toks[j].ws {
            return true;
        }
        match self.tok_at(k) {
            Tok::Word(w) => parse_cell_word(w).is_none(),
            _ => true,
        }
    }

    fn row_tok_at(&self, k: usize) -> Option<Axis> {
        let idx = (self.i + k).min(self.toks.len() - 1);
        let t = &self.toks[idx];
        num_token_row(&t.t, self.src, t)
    }

    /// The reference after an external prefix: a cell, range, whole rows/columns or (with
    /// `[1]!` or a sheet) a defined name of the other workbook.
    fn external(
        &mut self,
        book: crate::ExtBook,
        sheet: Option<String>,
        sheet_end: Option<String>,
        start: usize,
    ) -> Result<Expr, ParseError> {
        if let Tok::Err(ErrorKind::Ref) = self.peek() {
            self.bump();
            return Ok(Expr::Err(ErrorKind::Ref));
        }
        let target = match self.ref_atom(sheet.clone(), sheet_end.clone())? {
            Some(Expr::Ref(r)) if sheet.is_some() => crate::ExtTarget::Ref(r.kind),
            Some(_) => return perr("expected a name after an external workbook", start),
            None => match self.tok().t.clone() {
                Tok::Word(w) if !self.call_at(0) && !w.contains('$') => {
                    self.bump();
                    crate::ExtTarget::Name(w)
                }
                _ => {
                    return perr(
                        "expected a reference after an external workbook",
                        self.pos(),
                    )
                }
            },
        };
        Ok(Expr::External(Box::new(crate::ExtRef {
            book,
            sheet,
            sheet_end,
            target,
        })))
    }

    /// Tries to read a reference atom at the cursor (cell, cell:cell, col:col, row:row), on
    /// `sheet` (to `sheet_end` for a 3D reference). Spaces around the `:` mean nothing: Excel
    /// reads `A : B` as the columns `A:B`.
    fn ref_atom(
        &mut self,
        sheet: Option<String>,
        sheet_end: Option<String>,
    ) -> Result<Option<Expr>, ParseError> {
        let t0 = self.tok().clone();
        let colon_next = self.tok_at(1) == &Tok::Op(':');
        let mk = |kind| {
            Some(Expr::Ref(RefExpr {
                sheet,
                sheet_end,
                kind,
            }))
        };
        let w = match &t0.t {
            Tok::Word(w) => w.clone(),
            Tok::Num(_) => {
                if colon_next {
                    if let (Some(r0), Some(r1)) =
                        (num_token_row(&t0.t, self.src, &t0), self.row_tok_at(2))
                    {
                        self.i += 3;
                        return Ok(mk(RefKind::Rows { r0, r1 }));
                    }
                }
                return Ok(None);
            }
            _ => return Ok(None),
        };
        if self.call_at(0) {
            return Ok(None);
        }
        if let Some((row, col)) = parse_cell_word(&w) {
            if colon_next {
                if let Tok::Word(w2) = self.tok_at(2) {
                    if !self.call_at(2) {
                        if let Some((r1, c1)) = parse_cell_word(w2) {
                            self.i += 3;
                            return Ok(mk(RefKind::Range {
                                r0: row,
                                c0: col,
                                r1,
                                c1,
                            }));
                        }
                    }
                }
            }
            self.i += 1;
            return Ok(mk(RefKind::Cell { row, col }));
        }
        if colon_next {
            if let (Some(c0), Tok::Word(w2)) = (parse_col_axis(&w), self.tok_at(2)) {
                if let Some(c1) = parse_col_axis(w2) {
                    // `z:IF(` ends with a call.
                    let next = &self.toks[(self.i + 3).min(self.toks.len() - 1)];
                    if next.t != Tok::Op('(') || next.ws {
                        self.i += 3;
                        return Ok(mk(RefKind::Cols { c0, c1 }));
                    }
                }
            }
            if let (Some(r0), Some(r1)) = (parse_row_axis(&w), self.row_tok_at(2)) {
                self.i += 3;
                return Ok(mk(RefKind::Rows { r0, r1 }));
            }
        }
        Ok(None)
    }

    fn call(&mut self, w: &str) -> Result<Expr, ParseError> {
        let start = self.pos();
        self.bump(); // name
        let name = canonical_fn_name(w);
        let bare = name
            .trim_start_matches("_xlfn.")
            .trim_start_matches("_xlws.")
            .trim_start_matches("_xlpm.");
        if bare.is_empty() {
            return perr("empty function name", start);
        }
        let mut args = self.arg_list()?;
        if name == "LAMBDA" {
            // `[name]` among the parameters is an optional parameter, not a structured
            // reference.
            let params = args.len().saturating_sub(1);
            for a in &mut args[..params] {
                if let Some(n) = optional_param(a) {
                    *a = Expr::Name(n);
                }
            }
        }
        Ok(Expr::Call { name, args })
    }

    /// Parenthesised argument list at the cursor (which is on the '(').
    fn arg_list(&mut self) -> Result<Vec<Expr>, ParseError> {
        self.bump(); // '('
        self.enter()?;
        let mut args = Vec::new();
        if self.peek() == &Tok::Op(')') {
            self.bump();
        } else {
            loop {
                let a = match self.peek() {
                    Tok::Op(',') | Tok::Op(')') => Expr::Missing,
                    _ => self.expr(0, false)?,
                };
                args.push(a);
                if args.len() > MAX_ARGS {
                    return perr("too many arguments", self.pos());
                }
                match self.peek() {
                    Tok::Op(',') => {
                        self.bump();
                    }
                    Tok::Op(')') => {
                        self.bump();
                        break;
                    }
                    _ => return perr("expected ',' or ')'", self.pos()),
                }
            }
        }
        self.nest -= 1;
        Ok(args)
    }

    fn array(&mut self) -> Result<Expr, ParseError> {
        let start = self.pos();
        self.bump();
        let mut rows: Vec<Vec<Expr>> = vec![Vec::new()];
        loop {
            let neg = match self.peek() {
                Tok::Op('-') => {
                    self.bump();
                    Some(true)
                }
                Tok::Op('+') => {
                    self.bump();
                    Some(false)
                }
                _ => None,
            };
            let t = self.bump();
            let e = match (&t.t, neg) {
                (Tok::Num(n), Some(true)) => Expr::Num(-*n),
                (Tok::Num(n), _) => Expr::Num(*n),
                (Tok::Str(s), None) => Expr::Str(Arc::from(s.as_str())),
                (Tok::Err(k), None) => Expr::Err(*k),
                (Tok::Word(w), None) if w.eq_ignore_ascii_case("TRUE") => Expr::Bool(true),
                (Tok::Word(w), None) if w.eq_ignore_ascii_case("FALSE") => Expr::Bool(false),
                _ => return perr("invalid array constant element", t.start),
            };
            if let Some(last) = rows.last_mut() {
                last.push(e);
            }
            match self.bump().t {
                Tok::Op(',') => {}
                Tok::Op(';') => rows.push(Vec::new()),
                Tok::Op('}') => break,
                _ => return perr("expected ',' ';' or '}' in array constant", self.pos()),
            }
        }
        let w = rows[0].len();
        if rows.iter().any(|r| r.len() != w) {
            return perr("array constant rows differ in length", start);
        }
        Ok(Expr::Array(rows))
    }
}

/// Functions stored in files with an `_xlfn.` / `_xlws.` prefix that vastgrid implements
/// (vg-fn registry entries with a prefixed `file_name`, plus the evaluator's special forms).
/// Only these lose the prefix when parsed; any other prefixed name (IMAGE, PY, ...) keeps it
/// so the formula prints back unchanged.
const KNOWN_PREFIXED: [&str; 158] = [
    "ACOT",
    "ACOTH",
    "AGGREGATE",
    "ANCHORARRAY",
    "ARABIC",
    "ARRAYTOTEXT",
    "BASE",
    "BETA.DIST",
    "BETA.INV",
    "BINOM.DIST",
    "BINOM.DIST.RANGE",
    "BINOM.INV",
    "BITAND",
    "BITLSHIFT",
    "BITOR",
    "BITRSHIFT",
    "BITXOR",
    "BYCOL",
    "BYROW",
    "CEILING.MATH",
    "CEILING.PRECISE",
    "CHISQ.DIST",
    "CHISQ.DIST.RT",
    "CHISQ.INV",
    "CHISQ.INV.RT",
    "CHISQ.TEST",
    "CHOOSECOLS",
    "CHOOSEROWS",
    "COMBINA",
    "CONCAT",
    "CONFIDENCE.NORM",
    "CONFIDENCE.T",
    "COT",
    "COTH",
    "COVARIANCE.P",
    "COVARIANCE.S",
    "CSC",
    "CSCH",
    "DAYS",
    "DECIMAL",
    "DROP",
    "ENCODEURL",
    "ERF.PRECISE",
    "ERFC.PRECISE",
    "EXPAND",
    "EXPON.DIST",
    "F.DIST",
    "F.DIST.RT",
    "F.INV",
    "F.INV.RT",
    "F.TEST",
    "FILTER",
    "FLOOR.MATH",
    "FLOOR.PRECISE",
    "FORECAST.LINEAR",
    "FORMULATEXT",
    "GAMMA",
    "GAMMA.DIST",
    "GAMMA.INV",
    "GAMMALN.PRECISE",
    "GAUSS",
    "GROUPBY",
    "HSTACK",
    "HYPGEOM.DIST",
    "IFNA",
    "IFS",
    "IMCOSH",
    "IMCOT",
    "IMCSC",
    "IMCSCH",
    "IMSEC",
    "IMSECH",
    "IMSINH",
    "IMTAN",
    "ISFORMULA",
    "ISO.CEILING",
    "ISOMITTED",
    "ISOWEEKNUM",
    "LAMBDA",
    "LET",
    "LOGNORM.DIST",
    "LOGNORM.INV",
    "MAKEARRAY",
    "MAP",
    "MAXIFS",
    "MINIFS",
    "MODE.MULT",
    "MODE.SNGL",
    "MUNIT",
    "NEGBINOM.DIST",
    "NETWORKDAYS.INTL",
    "NORM.DIST",
    "NORM.INV",
    "NORM.S.DIST",
    "NORM.S.INV",
    "NUMBERVALUE",
    "PDURATION",
    "PERCENTILE.EXC",
    "PERCENTILE.INC",
    "PERCENTOF",
    "PERCENTRANK.EXC",
    "PERCENTRANK.INC",
    "PERMUTATIONA",
    "PHI",
    "PIVOTBY",
    "POISSON.DIST",
    "QUARTILE.EXC",
    "QUARTILE.INC",
    "RANDARRAY",
    "RANK.AVG",
    "RANK.EQ",
    "REDUCE",
    "REGEXEXTRACT",
    "REGEXREPLACE",
    "REGEXTEST",
    "RRI",
    "SCAN",
    "SEC",
    "SECH",
    "SEQUENCE",
    "SHEET",
    "SHEETS",
    "SINGLE",
    "SKEW.P",
    "SORT",
    "SORTBY",
    "STDEV.P",
    "STDEV.S",
    "SWITCH",
    "T.DIST",
    "T.DIST.2T",
    "T.DIST.RT",
    "T.INV",
    "T.INV.2T",
    "T.TEST",
    "TAKE",
    "TEXTAFTER",
    "TEXTBEFORE",
    "TEXTJOIN",
    "TEXTSPLIT",
    "TOCOL",
    "TOROW",
    "TRIMRANGE",
    "UNICHAR",
    "UNICODE",
    "UNIQUE",
    "VALUETOTEXT",
    "VAR.P",
    "VAR.S",
    "VSTACK",
    "WEIBULL.DIST",
    "WORKDAY.INTL",
    "WRAPCOLS",
    "WRAPROWS",
    "XLOOKUP",
    "XMATCH",
    "XOR",
    "Z.TEST",
];

/// Canonical function name: upper-case; a `_xlfn.` / `_xlws.` prefix is dropped for known
/// functions and otherwise kept in lower case (`_xlfn._xlws.FILTER`). The `_xlpm.` prefix of a
/// call of a LET/LAMBDA-bound name (`_xlpm.f(2)`) is always kept, in lower case.
pub(crate) fn canonical_fn_name(w: &str) -> String {
    let mut rest = w;
    let mut prefix = String::new();
    let mut param = false;
    loop {
        let lower = rest.get(..6).map(str::to_ascii_lowercase);
        match lower.as_deref() {
            Some(p @ ("_xlfn." | "_xlws." | "_xlpm.")) => {
                param |= p == "_xlpm.";
                prefix.push_str(p);
                rest = &rest[6..];
            }
            _ => break,
        }
    }
    let upper = rest.to_ascii_uppercase();
    if prefix.is_empty() || (!param && KNOWN_PREFIXED.contains(&upper.as_str())) {
        upper
    } else {
        prefix + &upper
    }
}

/// `a:b` of two references: `(A1):B2` is the same range as `A1:B2` (which `ref_atom` reads), so
/// that both print and re-parse alike.
fn join_cells(a: RefExpr, b: RefExpr) -> Expr {
    match (&a.kind, &b.kind, &b.sheet) {
        (&RefKind::Cell { row: r0, col: c0 }, &RefKind::Cell { row: r1, col: c1 }, None) => {
            Expr::Ref(RefExpr {
                kind: RefKind::Range { r0, c0, r1, c1 },
                ..a
            })
        }
        _ => Expr::Binary(BinOp::Range, Box::new(Expr::Ref(a)), Box::new(Expr::Ref(b))),
    }
}

/// `[name]` (an unqualified one-column structured reference whose column is a plain word)
/// read as an optional LAMBDA parameter, brackets included.
fn optional_param(e: &Expr) -> Option<String> {
    let Expr::Table(t) = e else { return None };
    let inner = t.text.strip_prefix('[')?.strip_suffix(']')?;
    let word = !inner.is_empty()
        && inner
            .chars()
            .all(|c| crate::lexer::is_word_char(c) && c != '$' && c != '?');
    (t.table.is_none() && word).then(|| t.text.clone())
}

fn is_refish(e: &Expr) -> bool {
    match e {
        Expr::Ref(_) | Expr::External(_) | Expr::Name(_) | Expr::Table(_) => true,
        Expr::Binary(BinOp::Range | BinOp::Intersect | BinOp::Union, _, _) => true,
        Expr::Call { name, .. } => matches!(
            name.as_str(),
            "OFFSET" | "INDIRECT" | "INDEX" | "IF" | "CHOOSE" | "IFS" | "SWITCH" | "SINGLE"
        ),
        _ => false,
    }
}

/// Depth of the tree, computed with an explicit stack.
pub(crate) fn tree_depth(e: &Expr) -> usize {
    let mut max = 0;
    let mut st: Vec<(&Expr, usize)> = vec![(e, 1)];
    while let Some((e, d)) = st.pop() {
        max = max.max(d);
        match e {
            Expr::Unary(_, x) | Expr::Percent(x) => st.push((x, d + 1)),
            Expr::Binary(_, a, b) => {
                st.push((a, d + 1));
                st.push((b, d + 1));
            }
            Expr::Call { args, .. } => st.extend(args.iter().map(|a| (a, d + 1))),
            Expr::Invoke(f, args) => {
                st.push((f, d + 1));
                st.extend(args.iter().map(|a| (a, d + 1)));
            }
            Expr::Array(rows) => st.extend(rows.iter().flatten().map(|a| (a, d + 1))),
            _ => {}
        }
    }
    max
}

pub(crate) fn parse(src: &str, _ctx: &ParseCtx) -> Result<Expr, ParseError> {
    if src.chars().count() > MAX_FORMULA_LEN {
        return perr("formula longer than 8192 characters", MAX_FORMULA_LEN);
    }
    let toks = lex(src)?;
    let mut p = P {
        src,
        toks,
        i: 0,
        nest: 0,
    };
    let e = p.expr(0, false)?;
    if p.peek() != &Tok::Eof {
        return perr("unexpected token after end of expression", p.pos());
    }
    if tree_depth(&e) > MAX_TREE_DEPTH {
        return perr("formula too deeply nested", 0);
    }
    Ok(e)
}

// ---------------------------------------------------------------- printing

fn prec(e: &Expr) -> u8 {
    match e {
        Expr::Binary(op, _, _) => match op {
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => 1,
            BinOp::Concat => 2,
            BinOp::Add | BinOp::Sub => 3,
            BinOp::Mul | BinOp::Div => 4,
            BinOp::Pow => 5,
            // Union is always printed inside its own parentheses.
            BinOp::Union => 11,
            BinOp::Intersect => 9,
            BinOp::Range => 10,
        },
        Expr::Percent(_) => 6,
        Expr::Unary(..) => 7,
        Expr::Num(n) if *n < 0.0 || (*n == 0.0 && n.is_sign_negative()) => 7,
        _ => 11,
    }
}

/// Canonical number text: shortest round-trip digits, scientific outside 1E-9..1E21.
pub(crate) fn fmt_num(n: f64) -> String {
    if n == 0.0 {
        return "0".into();
    }
    let s = format!("{:e}", n);
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if (-9..21).contains(&exp) {
        let neg = mant.starts_with('-');
        let digits: String = mant.chars().filter(|c| c.is_ascii_digit()).collect();
        let sign = if neg { "-" } else { "" };
        if exp >= 0 {
            let int_len = exp as usize + 1;
            if digits.len() <= int_len {
                format!("{sign}{digits}{}", "0".repeat(int_len - digits.len()))
            } else {
                format!("{sign}{}.{}", &digits[..int_len], &digits[int_len..])
            }
        } else {
            format!("{sign}0.{}{digits}", "0".repeat((-exp - 1) as usize))
        }
    } else {
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{}E{esign}{}", mant.to_ascii_uppercase(), exp.abs())
    }
}

pub(crate) fn needs_quote(name: &str) -> bool {
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '\\');
    if !first_ok
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
    {
        return true;
    }
    // Names that would read back as something else.
    parse_cell_word(name).is_some()
        || name.eq_ignore_ascii_case("TRUE")
        || name.eq_ignore_ascii_case("FALSE")
        || looks_r1c1(name)
}

/// True for names Excel reads as R1C1-style references (`R`, `C`, `R1C2`, `rc`).
pub(crate) fn looks_r1c1(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    let b = u.as_bytes();
    if b.first() != Some(&b'R') && b.first() != Some(&b'C') {
        return false;
    }
    u.bytes()
        .all(|c| c == b'R' || c == b'C' || c.is_ascii_digit())
}

/// Prints a sheet prefix including the '!'.
pub(crate) fn sheet_prefix(name: &str) -> String {
    if needs_quote(name) {
        format!("'{}'!", name.replace('\'', "''"))
    } else {
        format!("{name}!")
    }
}

/// The prefix of an external reference including the '!': `[1]Sheet1!`, `'[1]My Sheet'!`,
/// `[1]!`, `[Book2.xlsx]Sheet1!`, `'C:\dir\[Book2.xlsx]Sheet1'!`.
pub(crate) fn ext_prefix_text(
    book: &crate::ExtBook,
    sheet: Option<&str>,
    sheet_end: Option<&str>,
) -> String {
    let (dir, inner, plain) = match book {
        crate::ExtBook::Index(n) => ("", n.to_string(), true),
        crate::ExtBook::File { dir, name } => (dir.as_str(), name.clone(), !needs_quote(name)),
    };
    let joined = match (sheet, sheet_end) {
        (Some(a), Some(b)) => format!("{a}:{b}"),
        (a, _) => a.unwrap_or("").to_string(),
    };
    let sh = joined.as_str();
    // A name in a workbook given by file with a folder: `'C:\dir\Book2.xlsx'!Rate` (the
    // separator keeps it from reading as a sheet of this workbook).
    if sheet.is_none() && !dir.is_empty() {
        return format!("'{}'!", format!("{dir}{inner}").replace('\'', "''"));
    }
    let quote = !dir.is_empty()
        || !plain
        || sheet.is_some_and(needs_quote)
        || sheet_end.is_some_and(needs_quote);
    if sheet.is_none() && dir.is_empty() {
        return format!("[{inner}]!");
    }
    if quote {
        format!("'{}'!", format!("{dir}[{inner}]{sh}").replace('\'', "''"))
    } else {
        format!("[{inner}]{sh}!")
    }
}

pub(crate) fn print_external(x: &crate::ExtRef) -> String {
    let mut s = ext_prefix_text(&x.book, x.sheet.as_deref(), x.sheet_end.as_deref());
    match &x.target {
        crate::ExtTarget::Name(n) => s += n,
        crate::ExtTarget::Ref(kind) => s += &print_ref(&RefExpr::new(None, kind.clone())),
    }
    s
}

pub(crate) fn col_text(a: Axis) -> String {
    format!("{}{}", if a.abs { "$" } else { "" }, col_name(a.idx as u32))
}
pub(crate) fn row_text(a: Axis) -> String {
    format!("{}{}", if a.abs { "$" } else { "" }, a.idx + 1)
}

/// Prints a 3D sheet prefix including the '!': `Sheet1:Sheet3!`, or quoted as a whole
/// (`'Jan 2024:Mar 2024'!`) when either name needs quotes.
pub(crate) fn sheets_prefix(first: &str, last: &str) -> String {
    if needs_quote(first) || needs_quote(last) {
        format!(
            "'{}:{}'!",
            first.replace('\'', "''"),
            last.replace('\'', "''")
        )
    } else {
        format!("{first}:{last}!")
    }
}

pub(crate) fn print_ref(r: &RefExpr) -> String {
    let mut s = match (&r.sheet, &r.sheet_end) {
        (Some(a), Some(b)) => sheets_prefix(a, b),
        (sheet, _) => sheet.as_deref().map(sheet_prefix).unwrap_or_default(),
    };
    match &r.kind {
        RefKind::Cell { row, col } => {
            s += &col_text(*col);
            s += &row_text(*row);
        }
        RefKind::Range { r0, c0, r1, c1 } => {
            s += &col_text(*c0);
            s += &row_text(*r0);
            s.push(':');
            s += &col_text(*c1);
            s += &row_text(*r1);
        }
        RefKind::Cols { c0, c1 } => {
            s += &col_text(*c0);
            s.push(':');
            s += &col_text(*c1);
        }
        RefKind::Rows { r0, r1 } => {
            s += &row_text(*r0);
            s.push(':');
            s += &row_text(*r1);
        }
    }
    s
}

fn op_text(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Pow => "^",
        BinOp::Concat => "&",
        BinOp::Eq => "=",
        BinOp::Ne => "<>",
        BinOp::Lt => "<",
        BinOp::Le => "<=",
        BinOp::Gt => ">",
        BinOp::Ge => ">=",
        BinOp::Range => ":",
        BinOp::Intersect => " ",
        BinOp::Union => ",",
    }
}

/// Whether `e` prints as `@x`, which binds like a sign: `(@A1):B2` is not `@A1:B2`.
fn prints_as_at(e: &Expr, d: Style) -> bool {
    d != Style::File
        && matches!(e, Expr::Call { name, args } if name == "SINGLE" && args.len() == 1)
}

fn print_child(out: &mut String, e: &Expr, min: u8, d: Style) {
    let prec = if prints_as_at(e, d) { 7 } else { prec(e) };
    if prec < min {
        out.push('(');
        print_into(out, e, d);
        out.push(')');
    } else {
        print_into(out, e, d);
    }
}

fn print_union_inner(out: &mut String, e: &Expr, d: Style) {
    if let Expr::Binary(BinOp::Union, a, b) = e {
        print_union_inner(out, a, d);
        out.push(',');
        // A union on the right needs its own parentheses (left-associative).
        if matches!(**b, Expr::Binary(BinOp::Union, _, _)) {
            print_into(out, b, d);
        } else {
            print_child(out, b, 11, d);
        }
    } else {
        print_child(out, e, 11, d);
    }
}

/// The operand that a chain of range and intersection operators starts with, and the operator
/// after it.
fn first_atom(mut e: &Expr) -> (&Expr, Option<BinOp>) {
    let mut first_op = None;
    while let Expr::Binary(op @ (BinOp::Range | BinOp::Intersect), a, _) = e {
        first_op = Some(*op);
        e = a;
    }
    (e, first_op)
}

/// The operand that a chain of range and intersection operators ends with.
fn last_atom(mut e: &Expr) -> &Expr {
    while let Expr::Binary(BinOp::Range | BinOp::Intersect, _, b) = e {
        e = b;
    }
    e
}

/// Whether `left:right` would read back as something other than a range between the two operands:
/// a name that spells a column next to a column (`z:D` is the columns Z to D), a number next to a
/// row, or any two words before a `!` (`Foo:Bar!A1` is a 3D reference). `a` is the expression
/// that `left` ends with.
fn range_operands_fuse(a: &Expr, left: &str, right: &str) -> bool {
    let word = |c: char| crate::lexer::is_word_char(c);
    let tail = &left[left.trim_end_matches(word).len()..];
    let rest = right.trim_start_matches(word);
    let head = &right[..right.len() - rest.len()];
    if tail.is_empty() || head.is_empty() {
        return false;
    }
    if rest.starts_with('!') && !needs_quote(tail) && !needs_quote(head) {
        return true;
    }
    // The end of `A:B` is taken already; only a lone word can start a new reference.
    !matches!(last_atom(a), Expr::Ref(_))
        && ((parse_col_axis(tail).is_some()
            && parse_col_axis(head).is_some()
            && !rest.starts_with('('))
            || (parse_row_axis(tail).is_some() && parse_row_axis(head).is_some()))
}

fn print_args(out: &mut String, args: &[Expr], d: Style) {
    out.push('(');
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        print_into(out, a, d);
    }
    out.push(')');
}

/// How [`print_into`] writes a formula.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Style {
    /// The file dialect: `SINGLE(x)`, `ANCHORARRAY(A1)`, numbers round-tripping exactly.
    File,
    /// The file dialect with the `@` operator for `SINGLE(x)`.
    At,
    /// For the user: `@x`, `A1#`, numbers as Excel's General format writes them.
    Display,
}

pub(crate) fn print_into(out: &mut String, e: &Expr, d: Style) {
    match e {
        Expr::Num(n) if d == Style::Display => {
            out.push_str(&vg_numfmt::number_to_text(*n, vg_core::Locale::en_us()))
        }
        Expr::Num(n) => out.push_str(&fmt_num(*n)),
        Expr::Str(s) => {
            out.push('"');
            out.push_str(&s.replace('"', "\"\""));
            out.push('"');
        }
        Expr::Bool(b) => out.push_str(if *b { "TRUE" } else { "FALSE" }),
        Expr::Err(k) => out.push_str(k.as_str()),
        Expr::Ref(r) => out.push_str(&print_ref(r)),
        Expr::External(x) => out.push_str(&print_external(x)),
        Expr::Table(t) => out.push_str(&t.text),
        Expr::Name(n) => out.push_str(n),
        Expr::Missing => {}
        Expr::Unary(op, x) => {
            out.push(if *op == UnOp::Neg { '-' } else { '+' });
            print_child(out, x, 7, d);
        }
        Expr::Percent(x) => {
            print_child(out, x, 6, d);
            out.push('%');
        }
        Expr::Binary(BinOp::Union, _, _) => {
            out.push('(');
            print_union_inner(out, e, d);
            out.push(')');
        }
        Expr::Binary(BinOp::Range, a, b) => {
            let p = prec(e);
            print_child(out, a, p, d);
            let mut right = String::new();
            print_child(&mut right, b, p + 1, d);
            if range_operands_fuse(a, out, &right) {
                right = format!("({right})");
            }
            out.push(':');
            out.push_str(&right);
        }
        Expr::Binary(BinOp::Intersect, a, b) => {
            let p = prec(e);
            let mut right = String::new();
            print_child(&mut right, b, p + 1, d);
            // After a space only the start of a reference continues the formula.
            let starts_operand = match first_atom(b) {
                // `1:B`: a number only counts before a ':'.
                (Expr::Num(_), first_op) => first_op == Some(BinOp::Range),
                (Expr::Str(_) | Expr::Err(_) | Expr::Array(_), _) => false,
                _ => true,
            };
            if !starts_operand {
                right = format!("({right})");
            }
            // A word before `(` is a call.
            let word = match last_atom(a) {
                Expr::Name(_) | Expr::Bool(_) => true,
                Expr::External(x) => matches!(x.target, crate::ExtTarget::Name(_)),
                _ => false,
            };
            if right.starts_with('(') && word {
                out.push('(');
                print_into(out, a, d);
                out.push(')');
            } else {
                print_child(out, a, p, d);
            }
            out.push(' ');
            out.push_str(&right);
        }
        Expr::Binary(op, a, b) => {
            let p = prec(e);
            print_child(out, a, p, d);
            out.push_str(op_text(*op));
            print_child(out, b, p + 1, d);
        }
        // Display form (FORMULATEXT): `A1#` and `@x` instead of the file-level calls.
        Expr::Call { name, args }
            if d == Style::Display
                && name == "ANCHORARRAY"
                && matches!(args[..], [Expr::Ref(_)]) =>
        {
            print_into(out, &args[0], d);
            out.push('#');
        }
        Expr::Call { name, args } if d != Style::File && name == "SINGLE" && args.len() == 1 => {
            out.push('@');
            print_child(out, &args[0], 7, d);
        }
        Expr::Call { name, args } => {
            out.push_str(name);
            print_args(out, args, d);
        }
        Expr::Invoke(f, args) => {
            if matches!(**f, Expr::Call { .. } | Expr::Invoke(..)) && !prints_as_at(f, d) {
                print_into(out, f, d);
            } else {
                out.push('(');
                print_into(out, f, d);
                out.push(')');
            }
            print_args(out, args, d);
        }
        Expr::Array(rows) => {
            out.push('{');
            for (i, r) in rows.iter().enumerate() {
                if i > 0 {
                    out.push(';');
                }
                for (j, x) in r.iter().enumerate() {
                    if j > 0 {
                        out.push(',');
                    }
                    print_into(out, x, d);
                }
            }
            out.push('}');
        }
    }
}
