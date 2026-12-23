//! A1 <-> R1C1 formula conversion (Google Sheets puts relative R1C1 formulas such as
//! `=R[-1]C[0]*2` on the clipboard in `data-sheets-formula`).
//!
//! A1 -> R1C1 walks the public `vg_formula` syntax tree and prints references in R1C1 form
//! (relative parts as `R[d]` / `C[d]` with explicit `[0]`, as Google Sheets writes them;
//! absolute parts as `R5` / `C3`). R1C1 -> A1 rewrites reference tokens in the text (strings and
//! quoted sheet names are skipped) and validates the result with `vg_formula::parse`.
use vg_core::{col_name, CellRef, SheetId};
use vg_formula::{Axis, Expr, ParseCtx, RefExpr, RefKind, MAX_COL, MAX_ROW};

fn ctx() -> ParseCtx {
    ParseCtx {
        sheet: SheetId(0),
        sheet_names: Vec::new(),
    }
}

/// Quotes a sheet name for a reference prefix when it is not a plain identifier.
fn sheet_prefix(name: &str) -> String {
    if plain_sheet(name) {
        format!("{name}!")
    } else {
        format!("'{}'!", name.replace('\'', "''"))
    }
}

/// The prefix of a 3D reference: `Sheet1:Sheet3!`, quoted as a whole (`'Jan 2024:Mar'!`)
/// when either name needs quotes.
fn sheets_prefix(first: &str, last: &str) -> String {
    if plain_sheet(first) && plain_sheet(last) {
        format!("{first}:{last}!")
    } else {
        format!(
            "'{}:{}'!",
            first.replace('\'', "''"),
            last.replace('\'', "''")
        )
    }
}

/// Whether a sheet name can be written without quotes.
fn plain_sheet(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
        && !looks_like_ref(name)
}

/// Names that would read back as an A1 or R1C1 reference (or a boolean) must be quoted.
fn looks_like_ref(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    if u == "TRUE" || u == "FALSE" {
        return true;
    }
    let letters = u.bytes().take_while(|b| b.is_ascii_uppercase()).count();
    let a1 = letters > 0 && letters <= 3 && u.bytes().skip(letters).all(|b| b.is_ascii_digit());
    let r1c1 = u.starts_with(['R', 'C'])
        && u.bytes()
            .all(|b| b == b'R' || b == b'C' || b.is_ascii_digit());
    a1 || r1c1
}

fn axis_r1c1(tag: char, a: Axis, cur: u64) -> String {
    if a.abs {
        format!("{tag}{}", a.idx + 1)
    } else {
        format!("{tag}[{}]", a.idx as i128 - cur as i128)
    }
}

fn ref_r1c1(r: &RefExpr, at: CellRef) -> String {
    let mut s = match (&r.sheet, &r.sheet_end) {
        (Some(a), Some(b)) => sheets_prefix(a, b),
        (sheet, _) => sheet.as_deref().map(sheet_prefix).unwrap_or_default(),
    };
    let row = |a: Axis| axis_r1c1('R', a, at.row);
    let col = |a: Axis| axis_r1c1('C', a, at.col as u64);
    match &r.kind {
        RefKind::Cell { row: r0, col: c0 } => {
            s += &row(*r0);
            s += &col(*c0);
        }
        RefKind::Range { r0, c0, r1, c1 } => {
            s += &format!("{}{}:{}{}", row(*r0), col(*c0), row(*r1), col(*c1));
        }
        RefKind::Cols { c0, c1 } => s += &format!("{}:{}", col(*c0), col(*c1)),
        RefKind::Rows { r0, r1 } => s += &format!("{}:{}", row(*r0), row(*r1)),
    }
    s
}

fn walk(e: &Expr, at: CellRef) -> Expr {
    match e {
        // A name prints verbatim, with the same precedence as a reference.
        Expr::Ref(r) => Expr::Name(ref_r1c1(r, at)),
        Expr::Unary(op, x) => Expr::Unary(*op, Box::new(walk(x, at))),
        Expr::Percent(x) => Expr::Percent(Box::new(walk(x, at))),
        Expr::Binary(op, a, b) => Expr::Binary(*op, Box::new(walk(a, at)), Box::new(walk(b, at))),
        Expr::Call { name, args } => Expr::Call {
            name: name.clone(),
            args: args.iter().map(|a| walk(a, at)).collect(),
        },
        Expr::Array(rows) => Expr::Array(
            rows.iter()
                .map(|r| r.iter().map(|x| walk(x, at)).collect())
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Converts an A1 formula (without the leading '=') living at cell `at` to R1C1 notation.
pub fn a1_to_r1c1(src: &str, at: CellRef) -> Result<String, String> {
    let e = vg_formula::parse(src, &ctx()).map_err(|e| e.to_string())?;
    Ok(vg_formula::print(&walk(&e, at)))
}

/// One R1C1 coordinate: `Some((value, abs))`, value 0-based absolute; None when off the grid.
#[derive(Clone, Copy)]
enum Coord {
    /// The part was absent (`R` alone = current row).
    Rel(i64),
    Abs(u64),
}

/// Parses `[n]`, `n` or nothing after an `R`/`C` tag starting at `i`.
fn coord(b: &[u8], i: &mut usize) -> Option<Coord> {
    if b.get(*i) == Some(&b'[') {
        let mut j = *i + 1;
        let neg = b.get(j) == Some(&b'-');
        if neg || b.get(j) == Some(&b'+') {
            j += 1;
        }
        let d0 = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j == d0 || j - d0 > 12 || b.get(j) != Some(&b']') {
            return None;
        }
        let n: i64 = std::str::from_utf8(&b[d0..j]).ok()?.parse().ok()?;
        *i = j + 1;
        return Some(Coord::Rel(if neg { -n } else { n }));
    }
    let d0 = *i;
    let mut j = *i;
    while j < b.len() && b[j].is_ascii_digit() {
        j += 1;
    }
    if j == d0 {
        return Some(Coord::Rel(0));
    }
    if j - d0 > 12 {
        return None;
    }
    let n: u64 = std::str::from_utf8(&b[d0..j]).ok()?.parse().ok()?;
    *i = j;
    if n == 0 {
        return None;
    }
    Some(Coord::Abs(n - 1))
}

/// A parsed R1C1 reference part.
struct Part {
    row: Option<Coord>,
    col: Option<Coord>,
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b >= 0x80
}

/// Tries to read one R1C1 part (`R[1]C[2]`, `RC`, `R2C3`, `R[1]`, `C[-1]`) at `i`.
fn part(b: &[u8], i: usize) -> Option<(Part, usize)> {
    let mut j = i;
    let mut p = Part {
        row: None,
        col: None,
    };
    if matches!(b.get(j), Some(b'R' | b'r')) {
        j += 1;
        p.row = Some(coord(b, &mut j)?);
    }
    if matches!(b.get(j), Some(b'C' | b'c')) {
        j += 1;
        p.col = Some(coord(b, &mut j)?);
    }
    if p.row.is_none() && p.col.is_none() {
        return None;
    }
    // Must end at a word boundary and not be a function call.
    if j < b.len() && (is_word(b[j]) || b[j] == b'(' || b[j] == b'[' || b[j] == b'!') {
        return None;
    }
    Some((p, j))
}

fn resolve(c: Coord, cur: u64, max: u64) -> Option<(u64, bool)> {
    match c {
        Coord::Abs(n) => (n <= max).then_some((n, true)),
        Coord::Rel(d) => {
            let v = cur as i128 + d as i128;
            (v >= 0 && v <= max as i128).then_some((v as u64, false))
        }
    }
}

fn row_a1(c: Coord, at: CellRef) -> Option<String> {
    let (v, abs) = resolve(c, at.row, MAX_ROW)?;
    Some(format!("{}{}", if abs { "$" } else { "" }, v + 1))
}

fn col_a1(c: Coord, at: CellRef) -> Option<String> {
    let (v, abs) = resolve(c, at.col as u64, MAX_COL)?;
    Some(format!(
        "{}{}",
        if abs { "$" } else { "" },
        col_name(v as u32)
    ))
}

/// A1 text of a reference made of one or two parts; None when it leaves the grid or mixes
/// kinds (`R1C1:R2`).
fn parts_a1(a: &Part, b: Option<&Part>, at: CellRef) -> Option<String> {
    let one = |p: &Part| -> Option<(Option<String>, Option<String>)> {
        Some((
            match p.row {
                Some(c) => Some(row_a1(c, at)?),
                None => None,
            },
            match p.col {
                Some(c) => Some(col_a1(c, at)?),
                None => None,
            },
        ))
    };
    let (ra, ca) = one(a)?;
    match b {
        None => match (ra, ca) {
            (Some(r), Some(c)) => Some(format!("{c}{r}")),
            (Some(r), None) => Some(format!("{r}:{r}")),
            (None, Some(c)) => Some(format!("{c}:{c}")),
            (None, None) => None,
        },
        Some(b) => {
            let (rb, cb) = one(b)?;
            match (ra, ca, rb, cb) {
                (Some(r0), Some(c0), Some(r1), Some(c1)) => Some(format!("{c0}{r0}:{c1}{r1}")),
                (Some(r0), None, Some(r1), None) => Some(format!("{r0}:{r1}")),
                (None, Some(c0), None, Some(c1)) => Some(format!("{c0}:{c1}")),
                _ => None,
            }
        }
    }
}

/// Converts an R1C1 formula (with or without the leading '=') to A1 notation for the cell `at`.
/// References that leave the grid become `#REF!`. The result has no leading '='.
pub fn r1c1_to_a1(src: &str, at: CellRef) -> Result<String, String> {
    let src = src.strip_prefix('=').unwrap_or(src);
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < b.len() {
        let ch = b[i];
        match ch {
            b'[' => {
                // A structured reference's brackets (`Sales[@R]`, `[[#This Row],[C2]]`):
                // column names are copied verbatim (`'` escapes the next character). An
                // R1C1 coordinate's `[n]` never gets here: `part` consumes it with its tag.
                let start = i;
                let mut depth = 0usize;
                while i < b.len() {
                    match b[i] {
                        b'\'' => i += 1,
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                i += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                let i2 = i.min(b.len());
                out.push_str(&src[start..i2]);
                i = i2;
                continue;
            }
            b'"' | b'\'' => {
                // Copy a string literal or quoted sheet name verbatim (doubled quotes escape).
                let start = i;
                i += 1;
                loop {
                    match b.get(i) {
                        None => break,
                        Some(&q) if q == ch => {
                            if b.get(i + 1) == Some(&ch) {
                                i += 2;
                            } else {
                                i += 1;
                                break;
                            }
                        }
                        Some(_) => i += 1,
                    }
                }
                out.push_str(&src[start..i]);
                continue;
            }
            _ => {}
        }
        let boundary = i == 0 || !(is_word(b[i - 1]) || b[i - 1] == b'$');
        if boundary {
            if let Some((p, j)) = part(b, i) {
                let (second, end) = if b.get(j) == Some(&b':') {
                    match part(b, j + 1) {
                        Some((q, k)) => (Some(q), k),
                        None => (None, j),
                    }
                } else {
                    (None, j)
                };
                match parts_a1(&p, second.as_ref(), at) {
                    Some(t) => out.push_str(&t),
                    None => out.push_str("#REF!"),
                }
                i = end;
                continue;
            }
        }
        let c = src[i..].chars().next().unwrap_or(' ');
        out.push(c);
        i += c.len_utf8();
    }
    vg_formula::parse(&out, &ctx()).map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn at(row: u64, col: u32) -> CellRef {
        CellRef { row, col }
    }

    #[test]
    fn a1_to_r1c1_like_google_sheets() {
        assert_eq!(a1_to_r1c1("A1*2", at(1, 0)).unwrap(), "R[-1]C[0]*2");
        assert_eq!(a1_to_r1c1("$B$1+A2", at(1, 1)).unwrap(), "R1C2+R[0]C[-1]");
        assert_eq!(
            a1_to_r1c1("SUM(A1:A3)*$B$1", at(3, 0)).unwrap(),
            "SUM(R[-3]C[0]:R[-1]C[0])*R1C2"
        );
        assert_eq!(a1_to_r1c1("SUM(B:B)", at(0, 0)).unwrap(), "SUM(C[1]:C[1])");
        assert_eq!(a1_to_r1c1("SUM(2:3)", at(0, 0)).unwrap(), "SUM(R[1]:R[2])");
        assert_eq!(
            a1_to_r1c1("'My Sheet'!A1&\"R1C1\"", at(0, 0)).unwrap(),
            "'My Sheet'!R[0]C[0]&\"R1C1\""
        );
        // 3D references keep their sheet span.
        assert_eq!(
            a1_to_r1c1("SUM(January:March!B2)", at(0, 0)).unwrap(),
            "SUM(January:March!R[1]C[1])"
        );
        assert_eq!(
            a1_to_r1c1("SUM('Jan 1:Mar'!$A$1:B2)", at(1, 1)).unwrap(),
            "SUM('Jan 1:Mar'!R1C1:R[0]C[0])"
        );
    }

    #[test]
    fn r1c1_to_a1_handles_all_forms() {
        assert_eq!(r1c1_to_a1("=R[-1]C[0]*2", at(1, 0)).unwrap(), "A1*2");
        assert_eq!(r1c1_to_a1("=RC[-1]+R1C1", at(4, 2)).unwrap(), "B5+$A$1");
        assert_eq!(
            r1c1_to_a1("=SUM(R[-3]C:R[-1]C)", at(3, 0)).unwrap(),
            "SUM(A1:A3)"
        );
        assert_eq!(r1c1_to_a1("=SUM(C[1])", at(0, 0)).unwrap(), "SUM(B:B)");
        assert_eq!(r1c1_to_a1("=SUM(R[1]:R[2])", at(0, 0)).unwrap(), "SUM(2:3)");
        assert_eq!(r1c1_to_a1("=R2C3", at(0, 0)).unwrap(), "$C$2");
        assert_eq!(r1c1_to_a1("=R[0]C[0]", at(0, 0)).unwrap(), "A1");
        // Function names and strings are untouched.
        assert_eq!(
            r1c1_to_a1("=ROUND(R[0]C[1],2)&\"RC\"", at(0, 0)).unwrap(),
            "ROUND(B1,2)&\"RC\""
        );
        assert_eq!(
            r1c1_to_a1("=COUNT(C[1]:C[2])", at(0, 0)).unwrap(),
            "COUNT(B:C)"
        );
        assert_eq!(
            r1c1_to_a1("='R1C1 sheet'!R[0]C[0]", at(0, 0)).unwrap(),
            "'R1C1 sheet'!A1"
        );
        assert_eq!(
            r1c1_to_a1("=SUM(Jan:Mar!R[1]C[1])", at(0, 0)).unwrap(),
            "SUM(Jan:Mar!B2)"
        );
    }

    #[test]
    fn off_grid_is_ref_error() {
        assert_eq!(r1c1_to_a1("=R[-1]C[0]+1", at(0, 0)).unwrap(), "#REF!+1");
        assert_eq!(
            r1c1_to_a1("=SUM(R[-2]C:R[1]C)", at(0, 0)).unwrap(),
            "SUM(#REF!)"
        );
        assert!(r1c1_to_a1("=SUM(", at(0, 0)).is_err());
    }

    fn axis_text(abs: bool, s: String) -> String {
        if abs {
            format!("${s}")
        } else {
            s
        }
    }

    proptest! {
        /// A1 -> R1C1 -> A1 at the same cell gives back the canonical formula.
        #[test]
        fn round_trip(
            refs in proptest::collection::vec((0u64..2000, 0u32..200, any::<bool>(), any::<bool>()), 1..5),
            r in 0u64..3000,
            c in 0u32..300,
            ops in proptest::collection::vec(prop_oneof![Just("+"), Just("*"), Just("-"), Just("&")], 4),
        ) {
            let mut f = String::new();
            for (i, (rr, cc, ra, ca)) in refs.iter().enumerate() {
                if i > 0 {
                    f.push_str(ops[i - 1]);
                }
                f.push_str(&axis_text(*ca, col_name(*cc)));
                f.push_str(&axis_text(*ra, (rr + 1).to_string()));
            }
            f.push_str("+SUM(A1:C3)");
            let canonical = vg_formula::print(&vg_formula::parse(&f, &ctx()).unwrap());
            let r1 = a1_to_r1c1(&f, at(r, c)).unwrap();
            let back = r1c1_to_a1(&r1, at(r, c)).unwrap();
            prop_assert_eq!(back, canonical);
        }
    }
}

#[cfg(test)]
mod structured_ref_tests {
    use super::*;

    /// Structured references round-trip through the R1C1 clipboard form unchanged, even for
    /// columns named like R1C1 tags.
    #[test]
    fn structured_refs_survive_r1c1_round_trip() {
        let at = CellRef { row: 4, col: 2 };
        for f in [
            "SUM(Sales[Qty])",
            "Sales[@R]*2",
            "SUM(Sales[C])",
            "[@[R2]]+1",
        ] {
            let r = a1_to_r1c1(f, at).unwrap();
            assert_eq!(r1c1_to_a1(&r, at).unwrap(), f, "via {r}");
        }
    }
}
