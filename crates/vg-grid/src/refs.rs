//! F4 while editing a formula: cycle the reference under the cursor through Excel's four
//! anchoring modes `A1 -> $A$1 -> A$1 -> $A1 -> A1` (ranges toggle both ends together).
//!
//! Recognised references, optionally behind a sheet prefix (`Sheet1!` or `'My sheet'!`, kept
//! untouched):
//!
//! - cells `A1` (columns `A..XFD`, any number of row digits since tables can exceed Excel's
//!   1,048,576 rows) and cell ranges `A1:B2`; both ends of a range get the mode that follows
//!   the first end's mode;
//! - whole columns `A:C` and whole rows `1:5`, which use a two-state cycle
//!   `A:C <-> $A:$C` and `1:5 <-> $1:$5`.
//!
//! Text inside `"..."` string literals is ignored, a name followed by `(` is a function call
//! (`LOG10(`), and references glued to a preceding letter, digit, `_` or `.` are not references.
//! Only text starting with `=` is a formula.

/// Largest column number (`XFD`).
const MAX_COL: u32 = 16_384;

/// Toggles the cell reference (or `A1:B2` range) that contains or ends right before the char
/// index `cursor` in `text`. Returns the new text and the new cursor char index (placed after
/// the toggled reference), or `None` when there is no reference there. Text inside string
/// literals is ignored.
pub fn toggle_reference(text: &str, cursor: usize) -> Option<(String, usize)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.first() != Some(&'=') {
        return None;
    }
    let r = find_refs(&chars)
        .into_iter()
        .find(|r| r.match_start <= cursor && cursor <= r.end)?;
    let replacement = r.toggled();
    let mut out: String = chars[..r.start].iter().collect();
    out.push_str(&replacement);
    let new_cursor = r.start + replacement.chars().count();
    out.extend(&chars[r.end..]);
    Some((out, new_cursor))
}

/// One end of a reference: a cell (`col` and `row`), a whole column or a whole row.
#[derive(Clone, Debug)]
struct Part {
    col: Option<String>,
    col_abs: bool,
    row: Option<String>,
    row_abs: bool,
}

impl Part {
    fn write(&self, col_abs: bool, row_abs: bool, out: &mut String) {
        if let Some(c) = &self.col {
            if col_abs {
                out.push('$');
            }
            out.push_str(c);
        }
        if let Some(r) = &self.row {
            if row_abs {
                out.push('$');
            }
            out.push_str(r);
        }
    }
}

/// A reference found in a formula. `start..end` is the char span rewritten by a toggle; the
/// sheet prefix (`match_start..start`) is kept but still counts as "under the cursor".
#[derive(Clone, Debug)]
struct Ref {
    match_start: usize,
    start: usize,
    end: usize,
    first: Part,
    second: Option<Part>,
}

impl Ref {
    fn toggled(&self) -> String {
        let f = &self.first;
        let (col_abs, row_abs) = match (&f.col, &f.row) {
            // Cell: A1 -> $A$1 -> A$1 -> $A1 -> A1.
            (Some(_), Some(_)) => match (f.col_abs, f.row_abs) {
                (false, false) => (true, true),
                (true, true) => (false, true),
                (false, true) => (true, false),
                (true, false) => (false, false),
            },
            // Whole columns / rows: two states.
            _ => (!f.col_abs, !f.row_abs),
        };
        let mut out = String::new();
        f.write(col_abs, row_abs, &mut out);
        if let Some(s) = &self.second {
            out.push(':');
            s.write(col_abs, row_abs, &mut out);
        }
        out
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.'
}

/// Every reference in a formula, left to right, skipping string literals.
fn find_refs(s: &[char]) -> Vec<Ref> {
    let mut refs = Vec::new();
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            '"' => i = skip_quoted(s, i, '"'),
            c => {
                let glued = i > 0 && is_ident(s[i - 1]);
                if !glued {
                    if let Some(r) = parse_ref(s, i) {
                        i = r.end;
                        refs.push(r);
                        continue;
                    }
                }
                if c == '\'' {
                    i = skip_quoted(s, i, '\'');
                } else if is_ident(c) {
                    while i < s.len() && is_ident(s[i]) {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
        }
    }
    refs
}

/// Index just past the quoted run opening at `i` (doubled quotes are escapes).
fn skip_quoted(s: &[char], i: usize, q: char) -> usize {
    let mut j = i + 1;
    while j < s.len() {
        if s[j] == q {
            if s.get(j + 1) == Some(&q) {
                j += 2;
                continue;
            }
            return j + 1;
        }
        j += 1;
    }
    s.len()
}

/// Parses `[sheet!]part[:part]` starting at `i`.
fn parse_ref(s: &[char], i: usize) -> Option<Ref> {
    let start = sheet_prefix_end(s, i).unwrap_or(i);
    let (first, mut end) = parse_part(s, start)?;
    let mut second = None;
    if s.get(end) == Some(&':') {
        if let Some((p, e)) = parse_part(s, end + 1) {
            let kinds_match =
                (first.col.is_some(), first.row.is_some()) == (p.col.is_some(), p.row.is_some());
            if kinds_match {
                second = Some(p);
                end = e;
            }
        }
    }
    // A bare column or row is not a reference (it would be a name or a number).
    let is_cell = first.col.is_some() && first.row.is_some();
    if !is_cell && second.is_none() {
        return None;
    }
    if let Some(&next) = s.get(end) {
        if is_ident(next) || matches!(next, '(' | '$' | '!' | '\'') {
            return None;
        }
    }
    Some(Ref {
        match_start: i,
        start,
        end,
        first,
        second,
    })
}

/// End of a sheet prefix (`Name!` or `'Quoted name'!`) at `i`, if there is one.
fn sheet_prefix_end(s: &[char], i: usize) -> Option<usize> {
    let j = if s.get(i) == Some(&'\'') {
        let j = skip_quoted(s, i, '\'');
        (j > i + 2 && s.get(j - 1) == Some(&'\'')).then_some(j)?
    } else {
        let mut j = i;
        while j < s.len() && is_ident(s[j]) {
            j += 1;
        }
        j
    };
    (j > i && s.get(j) == Some(&'!')).then_some(j + 1)
}

/// Parses `[$]COL[$]ROW`, `[$]COL` or `[$]ROW` at `i`.
fn parse_part(s: &[char], i: usize) -> Option<(Part, usize)> {
    let mut j = i;
    let mut part = Part {
        col: None,
        col_abs: false,
        row: None,
        row_abs: false,
    };
    let dollar = s.get(j) == Some(&'$');
    if dollar {
        j += 1;
    }
    let letters_start = j;
    while j < s.len() && s[j].is_ascii_alphabetic() && j - letters_start < 4 {
        j += 1;
    }
    if j > letters_start {
        let letters: String = s[letters_start..j].iter().collect();
        if letters.len() > 3 || col_number(&letters) > MAX_COL {
            return None;
        }
        part.col = Some(letters);
        part.col_abs = dollar;
        if s.get(j) == Some(&'$') {
            part.row_abs = true;
            j += 1;
        }
    } else if dollar {
        part.row_abs = true;
    }
    let digits_start = j;
    while j < s.len() && s[j].is_ascii_digit() {
        j += 1;
    }
    if j > digits_start {
        let digits: String = s[digits_start..j].iter().collect();
        let row = digits.parse::<u64>().ok()?;
        if row == 0 {
            return None;
        }
        part.row = Some(digits);
    } else if part.row_abs && part.col.is_some() {
        // `A$` without digits.
        return None;
    }
    if part.col.is_none() && part.row.is_none() {
        return None;
    }
    Some((part, j))
}

/// 1-based column number of `letters` (case-insensitive).
fn col_number(letters: &str) -> u32 {
    letters.chars().fold(0u32, |n, c| {
        n.saturating_mul(26)
            .saturating_add(c.to_ascii_uppercase() as u32 - 'A' as u32 + 1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str, cursor: usize) -> Option<(String, usize)> {
        toggle_reference(text, cursor)
    }

    fn s(text: &str, cursor: usize) -> Option<String> {
        t(text, cursor).map(|(s, _)| s)
    }

    #[test]
    fn cell_cycle() {
        let mut text = "=A1".to_string();
        let mut seen = Vec::new();
        for _ in 0..4 {
            let (n, c) = t(&text, text.chars().count()).expect("ref");
            assert_eq!(c, n.chars().count());
            seen.push(n.clone());
            text = n;
        }
        assert_eq!(seen, ["=$A$1", "=A$1", "=$A1", "=A1"]);
    }

    #[test]
    fn cursor_positions_and_neighbours() {
        assert_eq!(t("=A1+B2", 1), Some(("=$A$1+B2".into(), 5)));
        assert_eq!(t("=A1+B2", 3), Some(("=$A$1+B2".into(), 5)));
        assert_eq!(t("=A1+B2", 4), Some(("=A1+$B$2".into(), 8)));
        assert_eq!(t("=A1+B2", 6), Some(("=A1+$B$2".into(), 8)));
        assert_eq!(t("=SUM(A1, 3)", 9), None);
        assert_eq!(t("=1+2", 2), None);
        assert_eq!(t("A1", 2), None);
        assert_eq!(t("", 0), None);
        assert_eq!(t("=A1", 99), None);
    }

    #[test]
    fn ranges_follow_first_end() {
        assert_eq!(s("=SUM(A1:B2)", 7), Some("=SUM($A$1:$B$2)".into()));
        assert_eq!(s("=SUM($A$1:B2)", 7), Some("=SUM(A$1:B$2)".into()));
        assert_eq!(t("=SUM(a1:b20)", 11), Some(("=SUM($a$1:$b$20)".into(), 15)));
        assert_eq!(s("=SUM(A:C)", 6), Some("=SUM($A:$C)".into()));
        assert_eq!(s("=SUM($A:$C)", 6), Some("=SUM(A:C)".into()));
        assert_eq!(s("=SUM(1:5)", 6), Some("=SUM($1:$5)".into()));
        assert_eq!(s("=SUM($1:$5)", 6), Some("=SUM(1:5)".into()));
        // Mixed kinds do not form a range; the cell end alone toggles.
        assert_eq!(s("=A1:C", 2), Some("=$A$1:C".into()));
    }

    #[test]
    fn sheet_prefix_kept() {
        assert_eq!(t("=Sheet1!A1+1", 10), Some(("=Sheet1!$A$1+1".into(), 12)));
        assert_eq!(
            s("='My sheet'!B2:C3*2", 14),
            Some("='My sheet'!$B$2:$C$3*2".into())
        );
        assert_eq!(s("='It''s'!B2", 10), Some("='It''s'!$B$2".into()));
        // A cursor inside the sheet prefix still selects the reference.
        assert_eq!(s("=Sheet1!A1", 3), Some("=Sheet1!$A$1".into()));
    }

    #[test]
    fn strings_functions_and_identifiers_ignored() {
        assert_eq!(s("=\"A1\"&B1", 3), None);
        assert_eq!(s("=\"A1\"&B1", 8), Some("=\"A1\"&$B$1".into()));
        assert_eq!(s("=\"say \"\"A1\"\"\"&C3", 9), None);
        assert_eq!(s("=LOG10(100)", 6), None);
        assert_eq!(s("=LOG10(A2)", 9), Some("=LOG10($A$2)".into()));
        assert_eq!(s("=my_A1+1", 6), None);
        assert_eq!(s("=x.A1", 5), None);
        assert_eq!(s("=A1B", 3), None);
        assert_eq!(s("=XFD1", 5), Some("=$XFD$1".into()));
        assert_eq!(s("=XFE1", 5), None);
        assert_eq!(s("=ABCD1", 6), None);
        assert_eq!(s("=A0", 3), None);
        assert_eq!(s("=A100000000", 11), Some("=$A$100000000".into()));
        assert_eq!(s("=TRUE", 5), None);
    }

    #[test]
    fn unicode_char_indices() {
        // Cursor indices count chars, not bytes.
        assert_eq!(t("=\"äö\"&A1", 8), Some(("=\"äö\"&$A$1".into(), 10)));
    }
}
