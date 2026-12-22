//! Excel-compatible clipboard text (CF_UNICODETEXT / text/plain).
//!
//! Excel writes the displayed text of each cell, separates fields with a tab, ends EVERY row
//! (including the last) with CRLF and quotes a field only when it contains a tab, a line break
//! or a double quote (quotes doubled inside).

/// Writes rows of fields as Excel clipboard text.
pub fn write<'a, R, F>(rows: R) -> String
where
    R: IntoIterator<Item = F>,
    F: IntoIterator<Item = &'a str>,
{
    let mut out = String::new();
    for row in rows {
        for (j, field) in row.into_iter().enumerate() {
            if j > 0 {
                out.push('\t');
            }
            if field.contains(['\t', '\n', '\r', '"']) {
                out.push('"');
                out.push_str(&field.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(field);
            }
        }
        out.push_str("\r\n");
    }
    out
}

/// Parses clipboard text into rows of fields (ragged rows are kept ragged).
///
/// A field that starts with `"` is quoted (`""` escapes a quote, line breaks may be embedded);
/// quotes elsewhere are literal. CRLF, LF and lone CR end a row; one trailing line break is
/// not an extra row, so `"a\r\n"` is one row and `"\r\n"` is one row with one empty field.
/// An empty string has no rows.
pub fn parse(s: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = s.chars().peekable();
    let mut at_start = true;
    let mut quoted = false;
    // Whether the current row has any content (so a trailing break adds no row).
    let mut open = false;
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if at_start => {
                quoted = true;
                at_start = false;
                open = true;
            }
            '\t' => {
                row.push(std::mem::take(&mut field));
                at_start = true;
                open = true;
            }
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                at_start = true;
                open = false;
            }
            c => {
                field.push(c);
                at_start = false;
                open = true;
            }
        }
    }
    if open {
        row.push(field);
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn excel_quoting_and_crlf() {
        let t = write([vec!["a", "b\tc"], vec!["say \"hi\"", "x\ny"]]);
        assert_eq!(t, "a\t\"b\tc\"\r\n\"say \"\"hi\"\"\"\t\"x\ny\"\r\n");
        assert_eq!(
            parse(&t),
            vec![vec!["a", "b\tc"], vec!["say \"hi\"", "x\ny"]]
        );
    }

    #[test]
    fn trailing_newline_and_empties() {
        assert_eq!(parse(""), Vec::<Vec<String>>::new());
        assert_eq!(parse("\r\n"), vec![vec![""]]);
        assert_eq!(parse("a"), vec![vec!["a"]]);
        assert_eq!(parse("a\r\n\r\n"), vec![vec!["a"], vec![""]]);
        assert_eq!(parse("a\t\r\n"), vec![vec!["a", ""]]);
        assert_eq!(parse("a\"b\tc"), vec![vec!["a\"b", "c"]]);
        // Unterminated quote: everything to the end is the field.
        assert_eq!(parse("\"ab\ncd"), vec![vec!["ab\ncd"]]);
    }

    proptest! {
        #[test]
        fn round_trip(grid in proptest::collection::vec(
            proptest::collection::vec("(\\PC|[\t\r\n\"\u{1F600}é ])*", 3), 1..5)
        ) {
            let text = write(grid.iter().map(|r| r.iter().map(String::as_str)));
            prop_assert_eq!(parse(&text), grid);
        }
    }
}
