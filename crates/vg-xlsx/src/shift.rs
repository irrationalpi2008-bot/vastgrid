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

/// End of a (possibly nested) `[...]` group starting at `i`.
fn skip_bracket(b: &[u8], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < b.len() {
        match b[i] {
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
    let v = p.v + d;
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
                if matches!(b.get(j), Some(b'(') | Some(b'!')) {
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
            _ if (i == 0 || !is_ident_byte(b[i - 1]))
                && (starts_with_ci(&b[i..], b"_xlfn.") || starts_with_ci(&b[i..], b"_xlws.")) =>
            {
                i += 6;
                // `_xlfn._xlws.` is consumed by the next iteration.
                while starts_with_ci(&b[i..], b"_xlws.") {
                    i += 6;
                }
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

/// Functions that Excel stores with a future-function prefix (it shows `#NAME?` otherwise).
const XLFN: &[(&str, &str)] = &[
    ("AGGREGATE", "_xlfn."),
    ("ARRAYTOTEXT", "_xlfn."),
    ("BITAND", "_xlfn."),
    ("BITOR", "_xlfn."),
    ("BITXOR", "_xlfn."),
    ("CEILING.MATH", "_xlfn."),
    ("CHOOSECOLS", "_xlfn."),
    ("CHOOSEROWS", "_xlfn."),
    ("CONCAT", "_xlfn."),
    ("COVARIANCE.P", "_xlfn."),
    ("COVARIANCE.S", "_xlfn."),
    ("DAYS", "_xlfn."),
    ("DROP", "_xlfn."),
    ("EXPAND", "_xlfn."),
    ("FILTER", "_xlfn._xlws."),
    ("FLOOR.MATH", "_xlfn."),
    ("HSTACK", "_xlfn."),
    ("IFNA", "_xlfn."),
    ("IFS", "_xlfn."),
    ("ISOWEEKNUM", "_xlfn."),
    ("MAXIFS", "_xlfn."),
    ("MINIFS", "_xlfn."),
    ("MODE.MULT", "_xlfn."),
    ("MODE.SNGL", "_xlfn."),
    ("NETWORKDAYS.INTL", "_xlfn."),
    ("NORM.DIST", "_xlfn."),
    ("NORM.INV", "_xlfn."),
    ("NORM.S.DIST", "_xlfn."),
    ("NORM.S.INV", "_xlfn."),
    ("PERCENTILE.EXC", "_xlfn."),
    ("PERCENTILE.INC", "_xlfn."),
    ("QUARTILE.EXC", "_xlfn."),
    ("QUARTILE.INC", "_xlfn."),
    ("RANDARRAY", "_xlfn."),
    ("RANK.AVG", "_xlfn."),
    ("RANK.EQ", "_xlfn."),
    ("SEQUENCE", "_xlfn."),
    ("SORT", "_xlfn._xlws."),
    ("SORTBY", "_xlfn."),
    ("STDEV.P", "_xlfn."),
    ("STDEV.S", "_xlfn."),
    ("SWITCH", "_xlfn."),
    ("TAKE", "_xlfn."),
    ("TEXTAFTER", "_xlfn."),
    ("TEXTBEFORE", "_xlfn."),
    ("TEXTJOIN", "_xlfn."),
    ("TEXTSPLIT", "_xlfn."),
    ("TOCOL", "_xlfn."),
    ("TOROW", "_xlfn."),
    ("UNIQUE", "_xlfn."),
    ("VAR.P", "_xlfn."),
    ("VAR.S", "_xlfn."),
    ("VSTACK", "_xlfn."),
    ("WORKDAY.INTL", "_xlfn."),
    ("WRAPCOLS", "_xlfn."),
    ("WRAPROWS", "_xlfn."),
    ("XLOOKUP", "_xlfn."),
    ("XMATCH", "_xlfn."),
    ("XOR", "_xlfn."),
];

fn xlfn_prefix(name: &str) -> Option<&'static str> {
    let up = name.to_ascii_uppercase();
    XLFN.binary_search_by(|(n, _)| (*n).cmp(up.as_str()))
        .ok()
        .map(|i| XLFN[i].1)
}

/// Re-adds the `_xlfn.` (and `_xlws.`) prefixes Excel requires for functions newer than 2007.
pub(crate) fn restore_xlfn(formula: &str) -> String {
    let b = formula.as_bytes();
    let mut out = String::with_capacity(formula.len() + 8);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let j = match c {
            b'"' => skip_delimited(b, i, b'"'),
            b'\'' => skip_delimited(b, i, b'\''),
            b'[' => skip_bracket(b, i),
            _ if is_ident_byte(c) => {
                let j = ident_end(b, i);
                if b.get(j) == Some(&b'(') {
                    if let Some(p) = xlfn_prefix(&formula[i..j]) {
                        out.push_str(p);
                    }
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
}
