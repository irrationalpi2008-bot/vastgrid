//! Formula text helpers that do not need a full parser: the shared-formula reference shifter and
//! the `_xlfn.` prefix stripper/restorer.
//!
//! Phase 2 replaces `shared_formula_shift` with `vg_formula::shift_formula` (vg-xlsx must not
//! depend on vg-formula in v1).
use vg_core::{MAX_COLS_XLSX, MAX_ROWS_XLSX};

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'$' | b'\\') || c >= 0x80
}

/// End of a `"..."` literal starting at `i` (`""` is an escaped quote).
fn skip_delimited(b: &[u8], mut i: usize, q: u8) -> usize {
    i += 1;
    while i < b.len() {
        if b[i] == q {
            if b.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    b.len()
}

/// End of a (possibly nested) `[...]` group starting at `i`; inside it `'` escapes the next
/// character (structured references: `Tbl[Price '[USD']]`).
pub(crate) fn skip_bracket(b: &[u8], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < b.len() {
        match b[i] {
            b'\'' => i += 1,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

fn ident_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && is_ident_byte(b[i]) {
        i += 1;
    }
    i
}

/// Error literal (`#REF!`, `#N/A`, `#DIV/0!`) end.
fn error_end(b: &[u8], mut i: usize) -> usize {
    i += 1;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'/' | b'_')) {
        i += 1;
    }
    if i < b.len() && matches!(b[i], b'!' | b'?') {
        i += 1;
    }
    i
}

#[derive(Copy, Clone, Debug, PartialEq)]
struct Part {
    abs: bool,
    v: i64,
}

/// `$?COL$?ROW` -> (col, row), both 0-based.
fn parse_cell(t: &[u8]) -> Option<(Part, Part)> {
    let mut i = 0;
    let cabs = t.first() == Some(&b'$');
    if cabs {
        i += 1;
    }
    let c0 = i;
    let mut col: i64 = 0;
    while i < t.len() && t[i].is_ascii_alphabetic() {
        // Column names have at most three letters; stop before the accumulator can overflow.
        if i - c0 >= 3 {
            return None;
        }
        col = col * 26 + (t[i].to_ascii_uppercase() - b'A' + 1) as i64;
        i += 1;
    }
    if i == c0 || i - c0 > 3 || col > MAX_COLS_XLSX as i64 {
        return None;
    }
    let rabs = t.get(i) == Some(&b'$');
    if rabs {
        i += 1;
    }
    let r0 = i;
    let mut row: i64 = 0;
    while i < t.len() && t[i].is_ascii_digit() {
        row = row * 10 + (t[i] - b'0') as i64;
        i += 1;
        if i - r0 > 7 {
            return None;
        }
    }
    if i == r0 || i != t.len() || row == 0 || row > MAX_ROWS_XLSX as i64 {
        return None;
    }
    Some((
        Part {
            abs: cabs,
            v: col - 1,
        },
        Part {
            abs: rabs,
            v: row - 1,
        },
    ))
}

/// `$?LETTERS` (whole-column reference half).
fn parse_col_only(t: &[u8]) -> Option<Part> {
    let abs = t.first() == Some(&b'$');
    let s = if abs { &t[1..] } else { t };
    if s.is_empty() || s.len() > 3 || !s.iter().all(u8::is_ascii_alphabetic) {
        return None;
    }
    let v = s.iter().fold(0i64, |a, c| {
        a * 26 + (c.to_ascii_uppercase() - b'A' + 1) as i64
    });
    (v <= MAX_COLS_XLSX as i64).then_some(Part { abs, v: v - 1 })
}

/// `$?DIGITS` (whole-row reference half).
fn parse_row_only(t: &[u8]) -> Option<Part> {
    let abs = t.first() == Some(&b'$');
    let s = if abs { &t[1..] } else { t };
    if s.is_empty() || s.len() > 7 || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let v: i64 = std::str::from_utf8(s).ok()?.parse().ok()?;
    (1..=MAX_ROWS_XLSX as i64)
        .contains(&v)
        .then_some(Part { abs, v: v - 1 })
}

fn shift_part(p: Part, d: i64, max: i64) -> Option<Part> {
    if p.abs {
        return Some(p);
    }
    // `d` comes from untrusted shared-formula positions: overflow means out of the grid.
    let v = p.v.checked_add(d)?;
    (0..max).contains(&v).then_some(Part { abs: p.abs, v })
}

fn push_col(out: &mut String, p: Part) {
    if p.abs {
        out.push('$');
    }
    let mut buf = Vec::new();
    crate::util::push_col_name(&mut buf, p.v as u32);
    out.push_str(std::str::from_utf8(&buf).unwrap_or("A"));
}

fn push_row(out: &mut String, p: Part) {
    if p.abs {
        out.push('$');
    }
    out.push_str(&(p.v + 1).to_string());
}

const MAXR: i64 = MAX_ROWS_XLSX as i64;
const MAXC: i64 = MAX_COLS_XLSX as i64;

fn shift_cell(c: (Part, Part), dr: i64, dc: i64) -> Option<(Part, Part)> {
    Some((shift_part(c.0, dc, MAXC)?, shift_part(c.1, dr, MAXR)?))
}

fn push_cell(out: &mut String, c: (Part, Part)) {
    push_col(out, c.0);
    push_row(out, c.1);
}

/// Shifts every relative A1 reference in `formula` by (`drow`, `dcol`), as Excel does when it
/// expands a shared formula from its master cell to a dependent. `$` parts stay fixed; a reference
/// moved outside the grid becomes `#REF!` (a range with one bad end becomes `#REF!` as a whole).
/// String literals, sheet names (`Sheet1!`, `'My sheet'!`), structured references `[...]`,
/// error literals and function names (`LOG10(`) are left untouched.
pub(crate) fn shared_formula_shift(formula: &str, drow: i64, dcol: i64) -> String {
    let b = formula.as_bytes();
    let mut out = String::with_capacity(formula.len() + 8);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let j = match c {
            b'"' => skip_delimited(b, i, b'"'),
            b'\'' => skip_delimited(b, i, b'\''),
            b'[' => skip_bracket(b, i),
            b'#' => error_end(b, i),
            _ if is_ident_byte(c) => {
                let j = ident_end(b, i);
                // A function, a sheet prefix or a table name (`T1[Col]`).
                if matches!(b.get(j), Some(b'(') | Some(b'!') | Some(b'[')) {
                    j
                } else if let Some(n) = shift_ref_at(b, i, j, drow, dcol, &mut out) {
                    i = n;
                    continue;
                } else {
                    j
                }
            }
            _ => {
                // Copy one UTF-8 character.
                let len = formula[i..].chars().next().map_or(1, char::len_utf8);
                i + len
            }
        };
        out.push_str(&formula[i..j]);
        i = j;
    }
    out
}

/// Tries to shift a reference (cell, cell range, column range or row range) whose first token is
/// `b[i..j]`. On success appends the shifted text and returns the end index.
fn shift_ref_at(b: &[u8], i: usize, j: usize, dr: i64, dc: i64, out: &mut String) -> Option<usize> {
    let tok = &b[i..j];
    let second = if b.get(j) == Some(&b':') {
        let k = ident_end(b, j + 1);
        (k > j + 1 && b.get(k) != Some(&b'(') && b.get(k) != Some(&b'!')).then_some((j + 1, k))
    } else {
        None
    };
    if let Some(a) = parse_cell(tok) {
        if let Some((s, e)) = second {
            if let Some(bc) = parse_cell(&b[s..e]) {
                match (shift_cell(a, dr, dc), shift_cell(bc, dr, dc)) {
                    (Some(x), Some(y)) => {
                        push_cell(out, x);
                        out.push(':');
                        push_cell(out, y);
                    }
                    _ => out.push_str("#REF!"),
                }
                return Some(e);
            }
        }
        match shift_cell(a, dr, dc) {
            Some(x) => push_cell(out, x),
            None => out.push_str("#REF!"),
        }
        return Some(j);
    }
    let (s, e) = second?;
    if let (Some(x), Some(y)) = (parse_col_only(tok), parse_col_only(&b[s..e])) {
        match (shift_part(x, dc, MAXC), shift_part(y, dc, MAXC)) {
            (Some(x), Some(y)) => {
                push_col(out, x);
                out.push(':');
                push_col(out, y);
            }
            _ => out.push_str("#REF!"),
        }
        return Some(e);
    }
    if let (Some(x), Some(y)) = (parse_row_only(tok), parse_row_only(&b[s..e])) {
        match (shift_part(x, dr, MAXR), shift_part(y, dr, MAXR)) {
            (Some(x), Some(y)) => {
                push_row(out, x);
                out.push(':');
                push_row(out, y);
            }
            _ => out.push_str("#REF!"),
        }
        return Some(e);
    }
    None
}

fn starts_with_ci(b: &[u8], p: &[u8]) -> bool {
    b.len() >= p.len() && b[..p.len()].eq_ignore_ascii_case(p)
}

/// Removes the `_xlfn.`, `_xlfn._xlws.` and `_xlws.` future-function prefixes outside string
/// literals and quoted sheet names, so names like `XLOOKUP` are stored canonically.
pub(crate) fn strip_xlfn(formula: &str) -> String {
    if !formula.contains("_xl") && !formula.contains("_XL") {
        return formula.to_string();
    }
    // LET/LAMBDA parameters are stored as the user types them (`x`, not `_xlpm.x`).
    let formula = &*crate::xlpm::strip_params(formula);
    let b = formula.as_bytes();
    let mut out = String::with_capacity(formula.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let j = skip_delimited(b, i, b[i]);
                out.push_str(&formula[i..j]);
                i = j;
            }
            b'[' => {
                let j = skip_bracket(b, i);
                out.push_str(&formula[i..j]);
                i = j;
            }
            _ if (i == 0 || !is_ident_byte(b[i - 1]))
                && (starts_with_ci(&b[i..], b"_xlfn.") || starts_with_ci(&b[i..], b"_xlws.")) =>
            {
                i += 6;
                // `_xlfn._xlws.` is consumed by the next iteration.
                while starts_with_ci(&b[i..], b"_xlws.") {
                    i += 6;
                }
            }
            // A worksheet function passed by name as a lambda (`_xleta.SUM`).
            _ if (i == 0 || !is_ident_byte(b[i - 1])) && starts_with_ci(&b[i..], ETA) => {
                i += ETA.len();
            }
            _ => {
                let len = formula[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&formula[i..i + len]);
                i += len;
            }
        }
    }
    out
}

/// Every function Excel stores with a future-function prefix (it shows `#NAME?` for the bare
/// name): the Excel 2010+ functions from the [MS-XLSX] 2.2.2 future-function list, the 365
/// dynamic-array/LAMBDA functions, and the internal `SINGLE` (the `@` operator) and
/// `ANCHORARRAY` (spill reference `A1#`). `FILTER`, `SORT` and `PY` carry the double
/// `_xlfn._xlws.` prefix. Sorted by byte order for `binary_search`; see the `xlfn_table_*` tests.
///
/// LAMBDA/LET parameter names lose their `_xlpm.` prefix in `strip_xlfn` and get it back,
/// scope by scope, in `restore_xlfn` (see `crate::xlpm`), so
/// `_xlfn.LET(_xlpm.x,2,_xlpm.x*3)` round-trips byte for byte.
///
/// Not verified against Excel: `PY` (assumed `_xlfn._xlws.`), `COPILOT`, `DETECTLANGUAGE`,
/// `TRANSLATE`. `ISO.CEILING` is left out (also unverified; common writers do not prefix it).
const XLFN: &[(&str, &str)] = &[
    ("ACOT", "_xlfn."),
    ("ACOTH", "_xlfn."),
    ("AGGREGATE", "_xlfn."),
    ("ANCHORARRAY", "_xlfn."),
    ("ARABIC", "_xlfn."),
    ("ARRAYTOTEXT", "_xlfn."),
    ("BASE", "_xlfn."),
    ("BETA.DIST", "_xlfn."),
    ("BETA.INV", "_xlfn."),
    ("BINOM.DIST", "_xlfn."),
    ("BINOM.DIST.RANGE", "_xlfn."),
    ("BINOM.INV", "_xlfn."),
    ("BITAND", "_xlfn."),
    ("BITLSHIFT", "_xlfn."),
    ("BITOR", "_xlfn."),
    ("BITRSHIFT", "_xlfn."),
    ("BITXOR", "_xlfn."),
    ("BYCOL", "_xlfn."),
    ("BYROW", "_xlfn."),
    ("CEILING.MATH", "_xlfn."),
    ("CEILING.PRECISE", "_xlfn."),
    ("CHISQ.DIST", "_xlfn."),
    ("CHISQ.DIST.RT", "_xlfn."),
    ("CHISQ.INV", "_xlfn."),
    ("CHISQ.INV.RT", "_xlfn."),
    ("CHISQ.TEST", "_xlfn."),
    ("CHOOSECOLS", "_xlfn."),
    ("CHOOSEROWS", "_xlfn."),
    ("COMBINA", "_xlfn."),
    ("CONCAT", "_xlfn."),
    ("CONFIDENCE.NORM", "_xlfn."),
    ("CONFIDENCE.T", "_xlfn."),
    ("COPILOT", "_xlfn."),
    ("COT", "_xlfn."),
    ("COTH", "_xlfn."),
    ("COVARIANCE.P", "_xlfn."),
    ("COVARIANCE.S", "_xlfn."),
    ("CSC", "_xlfn."),
    ("CSCH", "_xlfn."),
    ("DAYS", "_xlfn."),
    ("DECIMAL", "_xlfn."),
    ("DETECTLANGUAGE", "_xlfn."),
    ("DROP", "_xlfn."),
    ("ECMA.CEILING", "_xlfn."),
    ("ENCODEURL", "_xlfn."),
    ("ERF.PRECISE", "_xlfn."),
    ("ERFC.PRECISE", "_xlfn."),
    ("EXPAND", "_xlfn."),
    ("EXPON.DIST", "_xlfn."),
    ("F.DIST", "_xlfn."),
    ("F.DIST.RT", "_xlfn."),
    ("F.INV", "_xlfn."),
    ("F.INV.RT", "_xlfn."),
    ("F.TEST", "_xlfn."),
    ("FIELDVALUE", "_xlfn."),
    ("FILTER", "_xlfn._xlws."),
    ("FILTERXML", "_xlfn."),
    ("FLOOR.MATH", "_xlfn."),
    ("FLOOR.PRECISE", "_xlfn."),
    ("FORECAST.ETS", "_xlfn."),
    ("FORECAST.ETS.CONFINT", "_xlfn."),
    ("FORECAST.ETS.SEASONALITY", "_xlfn."),
    ("FORECAST.ETS.STAT", "_xlfn."),
    ("FORECAST.LINEAR", "_xlfn."),
    ("FORMULATEXT", "_xlfn."),
    ("GAMMA", "_xlfn."),
    ("GAMMA.DIST", "_xlfn."),
    ("GAMMA.INV", "_xlfn."),
    ("GAMMALN.PRECISE", "_xlfn."),
    ("GAUSS", "_xlfn."),
    ("GROUPBY", "_xlfn."),
    ("HSTACK", "_xlfn."),
    ("HYPGEOM.DIST", "_xlfn."),
    ("IFNA", "_xlfn."),
    ("IFS", "_xlfn."),
    ("IMAGE", "_xlfn."),
    ("IMCOSH", "_xlfn."),
    ("IMCOT", "_xlfn."),
    ("IMCSC", "_xlfn."),
    ("IMCSCH", "_xlfn."),
    ("IMSEC", "_xlfn."),
    ("IMSECH", "_xlfn."),
    ("IMSINH", "_xlfn."),
    ("IMTAN", "_xlfn."),
    ("ISFORMULA", "_xlfn."),
    ("ISOMITTED", "_xlfn."),
    ("ISOWEEKNUM", "_xlfn."),
    ("LAMBDA", "_xlfn."),
    ("LET", "_xlfn."),
    ("LOGNORM.DIST", "_xlfn."),
    ("LOGNORM.INV", "_xlfn."),
    ("MAKEARRAY", "_xlfn."),
    ("MAP", "_xlfn."),
    ("MAXIFS", "_xlfn."),
    ("MINIFS", "_xlfn."),
    ("MODE.MULT", "_xlfn."),
    ("MODE.SNGL", "_xlfn."),
    ("MUNIT", "_xlfn."),
    ("NEGBINOM.DIST", "_xlfn."),
    ("NETWORKDAYS.INTL", "_xlfn."),
    ("NORM.DIST", "_xlfn."),
    ("NORM.INV", "_xlfn."),
    ("NORM.S.DIST", "_xlfn."),
    ("NORM.S.INV", "_xlfn."),
    ("NUMBERVALUE", "_xlfn."),
    ("PDURATION", "_xlfn."),
    ("PERCENTILE.EXC", "_xlfn."),
    ("PERCENTILE.INC", "_xlfn."),
    ("PERCENTOF", "_xlfn."),
    ("PERCENTRANK.EXC", "_xlfn."),
    ("PERCENTRANK.INC", "_xlfn."),
    ("PERMUTATIONA", "_xlfn."),
    ("PHI", "_xlfn."),
    ("PIVOTBY", "_xlfn."),
    ("POISSON.DIST", "_xlfn."),
    ("PY", "_xlfn._xlws."),
    ("QUARTILE.EXC", "_xlfn."),
    ("QUARTILE.INC", "_xlfn."),
    ("QUERYSTRING", "_xlfn."),
    ("RANDARRAY", "_xlfn."),
    ("RANK.AVG", "_xlfn."),
    ("RANK.EQ", "_xlfn."),
    ("REDUCE", "_xlfn."),
    ("REGEXEXTRACT", "_xlfn."),
    ("REGEXREPLACE", "_xlfn."),
    ("REGEXTEST", "_xlfn."),
    ("RRI", "_xlfn."),
    ("SCAN", "_xlfn."),
    ("SEC", "_xlfn."),
    ("SECH", "_xlfn."),
    ("SEQUENCE", "_xlfn."),
    ("SHEET", "_xlfn."),
    ("SHEETS", "_xlfn."),
    ("SINGLE", "_xlfn."),
    ("SKEW.P", "_xlfn."),
    ("SORT", "_xlfn._xlws."),
    ("SORTBY", "_xlfn."),
    ("STDEV.P", "_xlfn."),
    ("STDEV.S", "_xlfn."),
    ("STOCKHISTORY", "_xlfn."),
    ("SWITCH", "_xlfn."),
    ("T.DIST", "_xlfn."),
    ("T.DIST.2T", "_xlfn."),
    ("T.DIST.RT", "_xlfn."),
    ("T.INV", "_xlfn."),
    ("T.INV.2T", "_xlfn."),
    ("T.TEST", "_xlfn."),
    ("TAKE", "_xlfn."),
    ("TEXTAFTER", "_xlfn."),
    ("TEXTBEFORE", "_xlfn."),
    ("TEXTJOIN", "_xlfn."),
    ("TEXTSPLIT", "_xlfn."),
    ("TOCOL", "_xlfn."),
    ("TOROW", "_xlfn."),
    ("TRANSLATE", "_xlfn."),
    ("TRIMRANGE", "_xlfn."),
    ("UNICHAR", "_xlfn."),
    ("UNICODE", "_xlfn."),
    ("UNIQUE", "_xlfn."),
    ("VALUETOTEXT", "_xlfn."),
    ("VAR.P", "_xlfn."),
    ("VAR.S", "_xlfn."),
    ("VSTACK", "_xlfn."),
    ("WEBSERVICE", "_xlfn."),
    ("WEIBULL.DIST", "_xlfn."),
    ("WORKDAY.INTL", "_xlfn."),
    ("WRAPCOLS", "_xlfn."),
    ("WRAPROWS", "_xlfn."),
    ("XLOOKUP", "_xlfn."),
    ("XMATCH", "_xlfn."),
    ("XOR", "_xlfn."),
    ("Z.TEST", "_xlfn."),
];

pub(crate) fn xlfn_prefix(name: &str) -> Option<&'static str> {
    let up = name.to_ascii_uppercase();
    XLFN.binary_search_by(|(n, _)| (*n).cmp(up.as_str()))
        .ok()
        .map(|i| XLFN[i].1)
}

/// Prefix Excel writes on a worksheet function passed by name as a lambda
/// (`_xlfn.GROUPBY(A2:A9,B2:B9,_xleta.SUM)`).
const ETA: &[u8] = b"_xleta.";

/// Last non-blank byte of `b[..i]`.
fn prev_sig(b: &[u8], i: usize) -> Option<u8> {
    b[..i]
        .iter()
        .rev()
        .find(|c| !c.is_ascii_whitespace())
        .copied()
}

/// First non-blank byte of `b[j..]`.
fn next_sig(b: &[u8], j: usize) -> Option<u8> {
    b[j..].iter().find(|c| !c.is_ascii_whitespace()).copied()
}

/// Functions whose arguments may be lambdas, so a bare worksheet function name there is one
/// passed by name (HSTACK/VSTACK only as a function argument of GROUPBY or PIVOTBY).
const TAKES_LAMBDA: &[&str] = &[
    "BYCOL",
    "BYROW",
    "GROUPBY",
    "MAKEARRAY",
    "MAP",
    "PIVOTBY",
    "REDUCE",
    "SCAN",
];

/// Upper-case name of a call without its future-function prefixes.
fn call_name(word: &str) -> String {
    let mut w = word.as_bytes();
    while starts_with_ci(w, b"_xlfn.") || starts_with_ci(w, b"_xlws.") {
        w = &w[6..];
    }
    String::from_utf8_lossy(w).to_ascii_uppercase()
}

/// Re-adds the `_xlfn.` (and `_xlws.`) prefixes Excel requires for functions newer than 2007,
/// and `_xleta.` on a worksheet function passed by name as a whole argument of a function
/// that takes lambdas (`BYROW(A1:B2,SUM)`, `GROUPBY(A2:A9,B2:B9,HSTACK(SUM,AVERAGE))`).
pub(crate) fn restore_xlfn(formula: &str) -> String {
    // LET names and LAMBDA parameters (and their uses) get Excel's `_xlpm.` prefix first.
    let formula = &*crate::xlpm::prefix_params(formula);
    let b = formula.as_bytes();
    let mut out = String::with_capacity(formula.len() + 8);
    // For each open parenthesis: may a bare function name inside be a lambda?
    let mut lambda_args: Vec<bool> = Vec::new();
    // The call name just read (its `(` comes next).
    let mut callee: Option<String> = None;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let j = match c {
            b'"' => skip_delimited(b, i, b'"'),
            b'\'' => skip_delimited(b, i, b'\''),
            b'[' => skip_bracket(b, i),
            b'(' => {
                let name = if i > 0 && is_ident_byte(b[i - 1]) {
                    callee.take()
                } else {
                    None
                };
                let outer = lambda_args.last() == Some(&true);
                lambda_args.push(match name.as_deref() {
                    Some(n) if TAKES_LAMBDA.contains(&n) => true,
                    Some("HSTACK" | "VSTACK") => outer,
                    _ => false,
                });
                i + 1
            }
            b')' => {
                lambda_args.pop();
                i + 1
            }
            _ if is_ident_byte(c) => {
                let j = ident_end(b, i);
                let word = &formula[i..j];
                if b.get(j) == Some(&b'(') {
                    if let Some(p) = xlfn_prefix(word) {
                        out.push_str(p);
                    }
                    callee = Some(call_name(word));
                } else if lambda_args.last() == Some(&true)
                    && matches!(prev_sig(b, i), Some(b'(' | b','))
                    && matches!(next_sig(b, j), Some(b')' | b','))
                    && !word.starts_with(|c: char| c == '_' || c.is_ascii_digit())
                    && parse_cell(word.as_bytes()).is_none()
                    && crate::xlpm::is_worksheet_fn(&word.to_ascii_uppercase())
                {
                    out.push_str("_xleta.");
                }
                j
            }
            _ => i + formula[i..].chars().next().map_or(1, char::len_utf8),
        };
        out.push_str(&formula[i..j]);
        i = j;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sh(f: &str, dr: i64, dc: i64) -> String {
        shared_formula_shift(f, dr, dc)
    }

    #[test]
    fn shifts_relative_refs() {
        assert_eq!(sh("A1*2", 1, 0), "A2*2");
        assert_eq!(sh("A1+B1", 2, 1), "B3+C3");
        assert_eq!(sh("$A1+A$1+$A$1", 3, 3), "$A4+D$1+$A$1");
        assert_eq!(sh("SUM(A1:B2)", 1, 1), "SUM(B2:C3)");
        assert_eq!(sh("SUM(A:A)", 0, 2), "SUM(C:C)");
        assert_eq!(sh("SUM($A:B)", 0, 1), "SUM($A:C)");
        assert_eq!(sh("SUM(1:3)", 2, 0), "SUM(3:5)");
        assert_eq!(sh("a1+b2", 1, 0), "A2+B3");
    }

    #[test]
    fn skips_non_refs() {
        assert_eq!(sh("\"A1\"&A1", 1, 0), "\"A1\"&A2");
        assert_eq!(sh("\"say \"\"A1\"\"\"&A1", 1, 0), "\"say \"\"A1\"\"\"&A2");
        assert_eq!(sh("Sheet1!A1", 1, 0), "Sheet1!A2");
        assert_eq!(sh("'My A1 sheet'!B2", 1, 0), "'My A1 sheet'!B3");
        assert_eq!(sh("'it''s'!B2", 1, 0), "'it''s'!B3");
        assert_eq!(sh("LOG10(A1)", 1, 0), "LOG10(A2)");
        assert_eq!(sh("ATAN2(A1,1)", 1, 0), "ATAN2(A2,1)");
        assert_eq!(sh("Table1[Col A1]+A1", 1, 0), "Table1[Col A1]+A2");
        assert_eq!(sh("1.5E+10+A1", 1, 0), "1.5E+10+A2");
        assert_eq!(sh("TRUE+#REF!+A1", 1, 0), "TRUE+#REF!+A2");
        assert_eq!(
            sh("_xlfn.XLOOKUP(A1,B:B,C:C)", 1, 0),
            "_xlfn.XLOOKUP(A2,B:B,C:C)"
        );
        assert_eq!(sh("\u{e9}t\u{e9}+A1", 1, 0), "\u{e9}t\u{e9}+A2");
        assert_eq!(sh("[1]Sheet1!A1", 1, 0), "[1]Sheet1!A2");
        // A table named like a cell, and escaped brackets and quotes in column names.
        assert_eq!(sh("T1[Col]+A1", 1, 0), "T1[Col]+A2");
        assert_eq!(sh("T[A ']B1]+B1", 1, 0), "T[A ']B1]+B2");
        assert_eq!(sh("T[It''s B1]+B1", 1, 0), "T[It''s B1]+B2");
        assert_eq!(
            sh("T[[#This Row],[x '#1]]*A1", 2, 0),
            "T[[#This Row],[x '#1]]*A3"
        );
        assert_eq!(strip_xlfn("T[a '#1]+_xlfn.XOR(1)"), "T[a '#1]+XOR(1)");
        assert_eq!(strip_xlfn("T[it''s _xlfn.x]"), "T[it''s _xlfn.x]");
    }

    #[test]
    fn eta_reduced_functions() {
        let pairs = [
            (
                "GROUPBY(A2:A9,B2:B9,SUM)",
                "_xlfn.GROUPBY(A2:A9,B2:B9,_xleta.SUM)",
            ),
            (
                "PIVOTBY(A2:A9,B2:B9,C2:C9,PERCENTOF,0)",
                "_xlfn.PIVOTBY(A2:A9,B2:B9,C2:C9,_xleta.PERCENTOF,0)",
            ),
            (
                "GROUPBY(A2:A9,B2:B9,HSTACK(SUM, AVERAGE))",
                "_xlfn.GROUPBY(A2:A9,B2:B9,_xlfn.HSTACK(_xleta.SUM, _xleta.AVERAGE))",
            ),
            ("BYROW(A1:B2,MAX)", "_xlfn.BYROW(A1:B2,_xleta.MAX)"),
        ];
        for (typed, file) in pairs {
            assert_eq!(restore_xlfn(typed), file, "{typed}");
            assert_eq!(strip_xlfn(file), typed, "{file}");
        }
        // Not a lambda argument: cell references named like functions, defined names, text,
        // calls, parenthesised names, expressions, sheet names, and names outside functions
        // that take lambdas.
        for f in [
            "MAP(LOG10,A1)",
            "TEXTJOIN(\",\",TRUE,A1:A2)",
            "SUM(SUM)",
            "VSTACK(SUM,MAX)",
            "MAP(A1:A2,LAMBDA(x,SUM(x,MAX)))",
            "SUM(Sales,2)",
            "SUM(\"SUM\")",
            "SUM(SUM(1),2)",
            "(SUM)",
            "SUM(SUM+1)",
            "Sheet1!A1",
        ] {
            assert!(!restore_xlfn(f).contains("_xleta"), "{f}");
        }
        // A LET name spelled like a function is a parameter, not a lambda.
        assert_eq!(
            restore_xlfn("LET(sum,1,SUM(sum,2))"),
            "_xlfn.LET(_xlpm.sum,1,SUM(_xlpm.sum,2))"
        );
        // Prefixes may be upper case.
        assert_eq!(
            strip_xlfn("_xlfn.BYROW(A1:B2,_XLETA.SUM)"),
            "BYROW(A1:B2,SUM)"
        );
    }

    #[test]
    fn out_of_grid_is_ref_error() {
        assert_eq!(sh("A1", -1, 0), "#REF!");
        assert_eq!(sh("A1048576+1", 1, 0), "#REF!+1");
        assert_eq!(sh("XFD1", 0, 1), "#REF!");
        assert_eq!(sh("SUM(A1:A1048576)", 1, 0), "SUM(#REF!)");
        assert_eq!(sh("$A$1048576", 5, 5), "$A$1048576");
        assert_eq!(sh("Sheet2!A1", -1, 0), "Sheet2!#REF!");
    }

    #[test]
    fn xlfn_prefixes() {
        assert_eq!(
            strip_xlfn("_xlfn.XLOOKUP(A1,B:B,C:C)"),
            "XLOOKUP(A1,B:B,C:C)"
        );
        assert_eq!(strip_xlfn("_xlfn._xlws.SORT(A1:A3)"), "SORT(A1:A3)");
        assert_eq!(
            strip_xlfn("\"_xlfn.x\"&_xlfn.CONCAT(A1)"),
            "\"_xlfn.x\"&CONCAT(A1)"
        );
        assert_eq!(strip_xlfn("SUM(A1)"), "SUM(A1)");
        assert_eq!(
            restore_xlfn("XLOOKUP(A1,B:B,C:C)"),
            "_xlfn.XLOOKUP(A1,B:B,C:C)"
        );
        assert_eq!(
            restore_xlfn("sort(A1:A3)+SUM(1)"),
            "_xlfn._xlws.sort(A1:A3)+SUM(1)"
        );
        assert_eq!(
            restore_xlfn("STDEV.S(A:A)&\"IFS(\""),
            "_xlfn.STDEV.S(A:A)&\"IFS(\""
        );
        assert_eq!(restore_xlfn("_xlfn.IFS(A1,1)"), "_xlfn.IFS(A1,1)");
        assert_eq!(
            restore_xlfn("NETWORKDAYS.INTL(A1,B1)"),
            "_xlfn.NETWORKDAYS.INTL(A1,B1)"
        );
        for f in ["IFS(A1>1,1)", "SUM(A1)", "TEXTJOIN(\",\",TRUE,A1:A3)"] {
            assert_eq!(strip_xlfn(&restore_xlfn(f)), f);
        }
        let mut sorted = XLFN.to_vec();
        sorted.sort();
        assert_eq!(sorted, XLFN, "XLFN table must stay sorted");
    }
    #[test]
    fn xlfn_table_sorted_unique() {
        for w in XLFN.windows(2) {
            assert!(w[0].0 < w[1].0, "XLFN not strictly sorted at {:?}", w);
        }
        for (n, p) in XLFN {
            assert_eq!(*n, n.to_ascii_uppercase(), "{n} must be upper case");
            assert!(
                matches!(*p, "_xlfn." | "_xlfn._xlws."),
                "{n}: bad prefix {p}"
            );
        }
        assert!(XLFN.len() >= 170, "table shrank to {}", XLFN.len());
    }

    #[test]
    fn xlfn_table_round_trips_every_entry() {
        for (n, p) in XLFN {
            let stored = format!("{p}{n}(1)");
            let bare = strip_xlfn(&stored);
            assert_eq!(bare, format!("{n}(1)"));
            assert_eq!(restore_xlfn(&bare), stored);
            assert_eq!(restore_xlfn(&stored), stored, "{n}: must not double-prefix");
            let lower = n.to_ascii_lowercase();
            assert_eq!(
                restore_xlfn(&format!("{lower}(1)")),
                format!("{p}{lower}(1)")
            );
        }
    }

    #[test]
    fn xlfn_exact_round_trips() {
        for f in [
            "_xlfn.LET(_xlpm.x,2,_xlpm.x*3)",
            "_xlfn.LAMBDA(_xlpm.a,_xlpm.b,_xlpm.a+_xlpm.b)(1,2)",
            "_xlfn.MAP(A1:A3,_xlfn.LAMBDA(_xlpm.v,_xlpm.v*2))",
            "_xlfn.SINGLE(C1:C3)",
            "_xlfn.ANCHORARRAY(A1)",
            "SUM(_xlfn.ANCHORARRAY(Sheet1!A1))",
            "_xlfn.FORECAST.LINEAR(1,A1:A3,B1:B3)",
            "_xlfn._xlws.SORT(A1:A3)",
            "_xlfn._xlws.FILTER(A1:A3,B1:B3>0)",
            "_xlfn.T.TEST(A1:A3,B1:B3,2,1)",
            "_xlfn.F.DIST.RT(1,2,3)",
            "_xlfn.CHISQ.INV.RT(0.5,2)",
            "_xlfn.LAMBDA(_xlpm.x,IF(_xlfn.ISOMITTED(_xlpm.x),0,1))",
        ] {
            let bare = strip_xlfn(f);
            assert!(
                !bare.contains("_xlfn.") && !bare.contains("_xlws."),
                "{bare}"
            );
            assert_eq!(restore_xlfn(&bare), f);
        }
        // The canonical (stripped) text carries the names as typed.
        assert_eq!(strip_xlfn("_xlfn.LET(_xlpm.x,2,_xlpm.x*3)"), "LET(x,2,x*3)");
    }

    #[test]
    fn xlfn_leaves_non_functions_alone() {
        for f in [
            "LETTERS+1",
            "LET+1",
            "'LET'!A1",
            "'SORT('!A1+LET!B2",
            "\"LET(1)\"&\"SINGLE(\"",
            "MyLET(1)",
            "Table1[LET(]",
            "SUM(LETTERS)",
            "SHEETNAME(1)",
            "_xlpm.SORT(1)",
            "FILTERS(A1)",
        ] {
            assert_eq!(restore_xlfn(f), f);
        }
        assert_eq!(
            restore_xlfn("LET(_xlpm.x,\"MAP(\",'SCAN'!A1&_xlpm.x)"),
            "_xlfn.LET(_xlpm.x,\"MAP(\",'SCAN'!A1&_xlpm.x)"
        );
    }

    #[test]
    fn overlong_column_names_do_not_overflow() {
        // 20+ letters used to overflow the i64 accumulator in `parse_cell`.
        let long = "A".repeat(40);
        let f = format!("{long}1+ZZZZZZZZZZZZZZZZZZZZZZZZZZ9");
        assert_eq!(sh(&f, 1, 1), f);
    }

    #[test]
    fn extreme_offsets_become_ref_error() {
        for (dr, dc) in [
            (i64::MAX, 0),
            (i64::MIN, 0),
            (0, i64::MAX),
            (0, i64::MIN),
            (i64::MAX, i64::MIN),
        ] {
            assert_eq!(sh("A1", dr, dc), "#REF!", "A1 {dr} {dc}");
            assert_eq!(sh("SUM(A1:B2)", dr, dc), "SUM(#REF!)");
            assert_eq!(sh("A:B", dr, dc), if dc == 0 { "A:B" } else { "#REF!" });
            assert_eq!(sh("1:2", dr, dc), if dr == 0 { "1:2" } else { "#REF!" });
        }
        // Absolute parts never move, whatever the offset.
        assert_eq!(sh("$A$1", i64::MAX, i64::MAX), "$A$1");
    }

    #[test]
    fn out_of_grid_shift_is_ref_error() {
        assert_eq!(sh("A1", -1, 0), "#REF!");
        assert_eq!(sh("A1", 0, -1), "#REF!");
        assert_eq!(sh("XFD1048576", 1, 0), "#REF!");
        assert_eq!(sh("XFD1", 0, 1), "#REF!");
    }

    proptest! {
        #[test]
        fn shift_never_panics(
            f in prop_oneof![
                any::<String>(),
                "[A-Za-z0-9$:!'\"\\[\\]#(),+*/ ._-]{0,60}",
                "(\\$?[A-Z]{0,30}\\$?[0-9]{0,12}(:\\$?[A-Z]{0,30}\\$?[0-9]{0,12})?[,+ ]?){0,6}",
            ],
            dr in prop_oneof![any::<i64>(), -3_000_000i64..3_000_000],
            dc in prop_oneof![any::<i64>(), -20_000i64..20_000],
        ) {
            let _ = shared_formula_shift(&f, dr, dc);
        }
    }
}
