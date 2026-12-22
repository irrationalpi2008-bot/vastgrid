//! Clipboard TSV (Excel quoting rules) and column auto-fit.
use crate::selection::Selection;
use crate::viewport::{MAX_COL_W, MIN_COL_W};
use vg_core::{CellWindow, Col, GridModel};

/// Rows fetched per `GridModel::fetch` call while building clipboard text.
const TSV_CHUNK_ROWS: u64 = 4096;
/// Padding added to auto-fit widths (cell insets on both sides).
const AUTOFIT_PAD: f32 = 16.0;

/// Appends `field` to `out`, quoted Excel-style if it contains a tab, line break or quote.
pub fn push_tsv_field(out: &mut String, field: &str) {
    if field.contains(['\t', '\n', '\r', '"']) {
        out.push('"');
        for ch in field.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(field);
    }
}

/// Clipboard payload for the selected range (TSV with Excel quoting rules).
///
/// Uses the displayed (formatted) text like Excel, copies the primary range only, separates
/// rows with `\r\n` and ends with a trailing `\r\n`. Fetches in chunks, so it may block on IO:
/// call it from a background thread for big ranges.
pub fn selection_to_tsv(model: &dyn GridModel, sel: &Selection) -> String {
    let shape = model.shape();
    if shape.rows == 0 || shape.cols == 0 {
        return String::new();
    }
    let (a, b) = sel.bounds();
    let r1 = b.row.min(shape.rows - 1);
    let c1 = b.col.min(shape.cols - 1);
    if a.row > r1 || a.col > c1 {
        return String::new();
    }
    let cols = a.col..c1 + 1;
    let mut out = String::new();
    let mut win = CellWindow::default();
    let mut r = a.row;
    while r <= r1 {
        let end = r.saturating_add(TSV_CHUNK_ROWS).min(r1 + 1);
        win.rows = r..end;
        win.cols = cols.clone();
        win.clear();
        model.fetch(r..end, cols.clone(), &mut win);
        for row in r..end {
            for col in cols.clone() {
                if col > cols.start {
                    out.push('\t');
                }
                if let Some((text, _)) = win.get(row, col) {
                    push_tsv_field(&mut out, text);
                }
            }
            out.push_str("\r\n");
        }
        r = end;
    }
    out
}

/// Parses clipboard TSV (Excel quoting rules, `\n` or `\r\n` line ends, one trailing line end
/// ignored) into rows of fields.
pub fn parse_tsv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut at_field_start = true;
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if at_field_start => {
                in_quotes = true;
                at_field_start = false;
            }
            '\t' => {
                row.push(std::mem::take(&mut field));
                at_field_start = true;
            }
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                at_field_start = true;
            }
            _ => {
                field.push(ch);
                at_field_start = false;
            }
        }
    }
    if !field.is_empty() || !row.is_empty() || !at_field_start {
        row.push(field);
        rows.push(row);
    }
    rows
}

/// Width in px that fits `chars` characters plus cell padding, clamped to the allowed range.
pub fn width_for_chars(chars: usize, char_px: f32) -> f32 {
    (chars as f32 * char_px + AUTOFIT_PAD).clamp(MIN_COL_W.max(24.0), MAX_COL_W)
}

/// Grows column widths from sampled cell text (auto-fit); also user resize.
///
/// Samples the header and the first `sample_rows` rows. Calls `GridModel::fetch`, so the UI
/// uses [`autofit_from_window`] on its cached window instead.
pub fn autofit_width(model: &dyn GridModel, col: Col, sample_rows: u64, char_px: f32) -> f32 {
    let shape = model.shape();
    let mut widest = model.col_header(col).chars().count();
    if col < shape.cols && shape.rows > 0 {
        let rows = 0..sample_rows.min(shape.rows);
        let mut win = CellWindow::new(rows.clone(), col..col + 1);
        model.fetch(rows.clone(), col..col + 1, &mut win);
        for r in rows {
            if let Some((t, _)) = win.get(r, col) {
                widest = widest.max(t.chars().count());
            }
        }
    }
    width_for_chars(widest, char_px)
}

/// Auto-fit from an already fetched window (no model access): the widest of `header` and the
/// cells of `col` present in `win`.
pub fn autofit_from_window(win: &CellWindow, col: Col, header: &str, char_px: f32) -> f32 {
    let mut widest = header.chars().count();
    if win.cols.contains(&col) {
        for r in win.rows.clone() {
            if let Some((t, _)) = win.get(r, col) {
                widest = widest.max(t.chars().count());
            }
        }
    }
    width_for_chars(widest, char_px)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::DemoModel;
    use crate::selection::{Cursor, Selection};
    use proptest::prelude::*;

    #[test]
    fn quoting_rules() {
        let mut s = String::new();
        push_tsv_field(&mut s, "plain");
        assert_eq!(s, "plain");
        for (input, want) in [
            ("a\tb", "\"a\tb\""),
            ("line\nbreak", "\"line\nbreak\""),
            ("cr\rx", "\"cr\rx\""),
            ("say \"hi\"", "\"say \"\"hi\"\"\""),
            ("", ""),
        ] {
            let mut s = String::new();
            push_tsv_field(&mut s, input);
            assert_eq!(s, want);
        }
    }

    #[test]
    fn copy_from_model() {
        let m = DemoModel::new(10, 5);
        m.set(1, 1, "a\"b");
        m.set(2, 2, "x\ty");
        let sel = Selection {
            anchor: Cursor::new(1, 1),
            active: Cursor::new(2, 3),
            extra: Vec::new(),
            cursor: None,
        };
        let tsv = selection_to_tsv(&m, &sel);
        let rows = parse_tsv(&tsv);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], "a\"b");
        assert_eq!(rows[1][1], "x\ty");
        assert_eq!(rows[0][2], "row 1 col 3");
        assert!(tsv.ends_with("\r\n"));
        // Out-of-table selection is clamped.
        let sel = Selection::cell(50, 50);
        assert_eq!(selection_to_tsv(&m, &sel), "");
    }

    #[test]
    fn parse_edge_cases() {
        assert_eq!(parse_tsv(""), Vec::<Vec<String>>::new());
        assert_eq!(parse_tsv("a\tb\n"), vec![vec!["a", "b"]]);
        assert_eq!(parse_tsv("a\r\nb"), vec![vec!["a"], vec!["b"]]);
        assert_eq!(parse_tsv("\t\n"), vec![vec!["", ""]]);
        assert_eq!(parse_tsv("\"\""), vec![vec![""]]);
        assert_eq!(parse_tsv("a\"b"), vec![vec!["a\"b"]]);
    }

    #[test]
    fn autofit() {
        let m = DemoModel::new(100, 8);
        let w = autofit_width(&m, 3, 50, 7.0);
        // "row 49 col 3" is 12 chars.
        assert_eq!(w, 12.0 * 7.0 + AUTOFIT_PAD);
        let mut win = CellWindow::new(0..50, 0..8);
        m.fetch(0..50, 0..8, &mut win);
        assert_eq!(autofit_from_window(&win, 3, "Col4", 7.0), w);
        assert_eq!(
            autofit_from_window(&win, 20, "Col21", 7.0),
            width_for_chars(5, 7.0)
        );
        assert_eq!(width_for_chars(0, 7.0), 24.0);
        assert_eq!(width_for_chars(100_000, 7.0), MAX_COL_W);
    }

    proptest! {
        #[test]
        fn tsv_round_trip(cells in prop::collection::vec(
            prop::collection::vec("[a-c\t\n\r\" ]{0,6}", 1..4), 1..5)) {
            let ncols = cells.iter().map(Vec::len).max().unwrap_or(1);
            let mut out = String::new();
            for row in &cells {
                for c in 0..ncols {
                    if c > 0 { out.push('\t'); }
                    push_tsv_field(&mut out, row.get(c).map_or("", String::as_str));
                }
                out.push_str("\r\n");
            }
            let parsed = parse_tsv(&out);
            prop_assert_eq!(parsed.len(), cells.len());
            for (row, got) in cells.iter().zip(&parsed) {
                for (c, field) in got.iter().enumerate().take(ncols) {
                    prop_assert_eq!(row.get(c).map_or("", String::as_str), field.as_str());
                }
            }
        }
    }
}
