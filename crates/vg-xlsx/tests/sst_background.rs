//! sharedStrings.xml parsed on a background thread (`ReadOptions::sst_inline_limit` = 0 forces
//! it for small parts): sheets wait for the strings they use, a corrupt part errors without
//! hanging, the memory budget behaves as for an inline parse.
mod common;
use common::*;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;
use vg_core::{Cancel, CoreError, NoopNotifier, Result, TableSource, Value, WorkbookSource};
use vg_xlsx::{open_workbook_bytes, ReadOptions, XlsxBook};

fn open_with(bytes: Vec<u8>, inline: u64, budget: Option<usize>) -> Result<XlsxBook> {
    open_workbook_bytes(
        bytes,
        &ReadOptions {
            memory_budget: budget,
            sst_inline_limit: inline,
            ..Default::default()
        },
        &Cancel::new(),
        Arc::new(NoopNotifier),
    )
}

/// Runs `f` on a thread and fails the test if it does not return within 20 s (a hang).
fn within_timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(20))
        .expect("timed out: the open or load hangs")
}

/// `n` shared strings (rich text and phonetic runs mixed in) and one row per `step`-th string.
fn workbook(n: usize, step: usize) -> Vec<u8> {
    let items: Vec<String> = (0..n)
        .map(|i| match i % 3 {
            0 => format!("<si><t>s{i}</t></si>"),
            1 => format!(
                "<si><r><t>r{i}</t></r><r><rPr><b/></rPr><t> b</t></r><rPh sb=\"0\" eb=\"1\"><t>ph</t></rPh></si>"
            ),
            _ => "<si/>".to_string(),
        })
        .collect();
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let mut d = String::new();
    for (row, i) in (0..n).step_by(step).enumerate() {
        d.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}" t="s"><v>{i}</v></c></row>"#,
            r = row + 1
        ));
    }
    Book::new().sst(&refs).sheet("S", sheet_xml(&d, "")).build()
}

#[test]
fn sheet_waits_for_strings_the_parser_has_not_reached() {
    // 50,000 strings (12 blocks), rows that use the very last ones too.
    let bytes = workbook(50_000, 7);
    let inline = within_timeout({
        let b = bytes.clone();
        move || {
            let book = open_with(b, u64::MAX, None).unwrap();
            book.wait_all().unwrap();
            grid(&*book.sheet(0))
        }
    });
    let background = within_timeout(move || {
        let book = open_with(bytes, 0, None).unwrap();
        book.wait_all().unwrap();
        assert!(book.warnings().is_empty(), "{:?}", book.warnings());
        let g = grid(&*book.sheet(0));
        assert!(
            book.dropped_on_save().is_empty(),
            "rich runs are kept, so nothing is reported: {:?}",
            book.dropped_on_save()
        );
        assert!(book.sheet(0).has_rich_text(), "the runs were kept");
        g
    });
    assert_eq!(inline.len(), 50_000 / 7 + 1);
    assert_eq!(inline[0][0], text("s0"));
    assert_eq!(inline[1][0], text("r7 b"));
    assert_eq!(inline, background, "same values either way");
    for (row, i) in (0..50_000).step_by(7).enumerate() {
        let want = match i % 3 {
            0 => format!("s{i}"),
            1 => format!("r{i} b"),
            _ => String::new(),
        };
        assert_eq!(background[row][0], text(&want), "row {row}");
    }
}

#[test]
fn corrupt_shared_strings_fail_the_open_without_hanging() {
    for inline in [u64::MAX, 0] {
        let mut items: Vec<String> = (0..10_000)
            .map(|i| format!("<si><t>s{i}</t></si>"))
            .collect();
        items.push("<si><t>cut</t></si>".to_string());
        items.push("<!-- broken".to_string());
        let refs: Vec<&str> = items.iter().map(String::as_str).collect();
        // The sheet uses the last good string and one past the corruption.
        let d = r#"<row r="1"><c r="A1" t="s"><v>9999</v></c></row><row r="2"><c r="A2" t="s"><v>10001</v></c></row>"#;
        let bytes = Book::new().sst(&refs).sheet("S", sheet_xml(d, "")).build();
        let err = within_timeout(move || open_with(bytes, inline, None).err());
        match err {
            Some(CoreError::Parse(m)) => assert!(m.starts_with("xml:"), "{m}"),
            other => panic!("inline_limit {inline}: expected a parse error, got {other:?}"),
        }
    }
}

#[test]
fn corrupt_shared_strings_found_after_the_first_rows_are_reported() {
    // 1000 rows use string 0 (the first rows are shown at once); the last row needs a string
    // past the corruption, which lies behind a million good ones.
    let mut items: Vec<String> = (0..1_000_000)
        .map(|i| format!("<si><t>s{i}</t></si>"))
        .collect();
    items.push("<!-- broken".to_string());
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let mut d = String::new();
    for r in 1..=1000u32 {
        d.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}" t="s"><v>0</v></c></row>"#
        ));
    }
    d.push_str(r#"<row r="1001"><c r="A1001" t="s"><v>1000005</v></c></row>"#);
    let bytes = Book::new().sst(&refs).sheet("S", sheet_xml(&d, "")).build();
    within_timeout(move || {
        let book = open_with(bytes, 0, None).expect("the corruption is far behind the first rows");
        let t = book.sheet_table(0);
        let r = t.wait_loaded();
        assert!(matches!(r, Err(CoreError::Parse(_))), "{r:?}");
        assert!(!t.info().rows_exact);
        assert_eq!(cell(&*t, 0, 0), text("s0"), "rows before the error stay");
        let w = book.warnings();
        assert!(
            w.iter()
                .any(|x| x.starts_with("shared strings could not be read")),
            "{w:?}"
        );
        let d = book.dropped_on_save();
        assert!(
            d.iter().any(|x| x.starts_with("shared strings (could not")),
            "{d:?}"
        );
    });
}

#[test]
fn a_loaded_workbook_answers_dropped_on_save_at_once() {
    // The sheet uses string 0 only; the part has a long unreferenced tail. The sheet is not
    // reported complete before the strings are, so a consumer that waits for `rows_exact`
    // (the app does, on its UI thread) never blocks in `dropped_on_save`.
    let items: Vec<String> = (0..1_500_000)
        .map(|i| format!("<si><t>shared string number {i}</t></si>"))
        .collect();
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let d = r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#;
    let bytes = Book::new().sst(&refs).sheet("S", sheet_xml(d, "")).build();
    let book = open_with(bytes, 0, None).unwrap();
    let t = book.sheet_table(0);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !t.info().rows_exact {
        assert!(
            std::time::Instant::now() < deadline,
            "sheet never completed"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let t0 = std::time::Instant::now();
    let _ = book.dropped_on_save();
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "{:?}",
        t0.elapsed()
    );
}

#[test]
fn budget_stop_matches_the_inline_parse() {
    let big = "x".repeat(30_000);
    let item = format!("<si><t>{big}</t></si>");
    let bytes = Book::new()
        .sst(&[item.as_str()])
        .sheet(
            "S",
            sheet_xml(r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#, ""),
        )
        .build();
    for inline in [u64::MAX, 0] {
        let b = open_with(bytes.clone(), inline, Some(10_000)).unwrap();
        let t = b.sheet_table(0);
        t.wait_loaded().unwrap();
        assert_eq!(t.info().rows, 0, "inline_limit {inline}");
        assert_eq!(t.truncated().map(|s| s.rows_loaded), Some(0));
        b.wait_all().unwrap();
        assert_eq!(b.budget_used(), b.memory_bytes());
    }
    // With room for the strings the sheet loads.
    let b = open_with(bytes, 0, Some(200_000)).unwrap();
    b.wait_all().unwrap();
    assert_eq!(cell(&*b.sheet_table(0), 0, 0), Value::Text(big.into()));
    assert_eq!(b.budget_used(), b.memory_bytes());
}

#[test]
fn budget_stopping_the_strings_warns_and_loads_no_rows_either_way() {
    let items: Vec<String> = (0..3000)
        .map(|i| format!("<si><t>{i:05}{}</t></si>", "q".repeat(1000)))
        .collect();
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let mut d = String::new();
    for r in 1..=3000u32 {
        d.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}" t="s"><v>{}</v></c></row>"#,
            r - 1
        ));
    }
    let bytes = Book::new().sst(&refs).sheet("S", sheet_xml(&d, "")).build();
    for inline in [u64::MAX, 0] {
        let b = open_with(bytes.clone(), inline, Some(1 << 20)).unwrap();
        let t = b.sheet_table(0);
        t.wait_loaded().unwrap();
        assert!(t.truncated().is_some(), "inline_limit {inline}");
        assert!(t.info().rows < 3000);
        let w = b.warnings();
        assert!(
            w.iter()
                .any(|x| x.starts_with("shared strings: stopped after ")),
            "{w:?}"
        );
        assert!(
            !w.iter().any(|x| x.contains("missing shared strings")),
            "{w:?}"
        );
        b.wait_all().unwrap();
        assert_eq!(b.budget_used(), b.memory_bytes());
        assert!(b.memory_bytes() <= (1 << 20) + (1 << 20));
    }
}
