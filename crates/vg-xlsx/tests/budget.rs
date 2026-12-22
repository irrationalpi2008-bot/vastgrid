//! Workbook-wide memory budget (`ReadOptions::memory_budget`): truncation at row boundaries,
//! honest `info()`, warnings / `dropped_on_save`, lazy sheets after exhaustion, concurrency and
//! accounting consistency.
mod common;
use common::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, CoreError, NoopNotifier, TableSource, Value, WorkbookSource};
use vg_xlsx::{open_workbook_bytes, BudgetStop, ReadOptions, XlsxBook};

/// Slack the budget may be exceeded by (documented on `ReadOptions::memory_budget`).
const SLACK: usize = 1 << 20;
const COLS: u32 = 4;

/// `rows` rows of `COLS` numbers (row r, col c holds r * 10 + c) and, with `strings`, an inline
/// string per row and a formula every 10th row. `dimension` adds a `<dimension>` element.
fn sheet(rows: u32, strings: bool, dimension: bool) -> String {
    let mut d = String::with_capacity(rows as usize * 120);
    for r in 1..=rows {
        d.push_str(&format!(r#"<row r="{r}">"#));
        for c in 0..COLS {
            let col = (b'A' + c as u8) as char;
            d.push_str(&format!(r#"<c r="{col}{r}"><v>{}</v></c>"#, r * 10 + c));
        }
        if strings {
            d.push_str(&format!(
                r#"<c r="E{r}" t="inlineStr"><is><t>text {r}</t></is></c>"#
            ));
            if r % 10 == 0 {
                d.push_str(&format!(
                    r#"<c r="F{r}"><f>A{r}*2</f><v>{}</v></c>"#,
                    r * 20
                ));
            }
        }
        d.push_str("</row>");
    }
    let dim = if dimension {
        format!(r#"<dimension ref="A1:D{rows}"/>"#)
    } else {
        String::new()
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="{NS}" xmlns:r="{NS_R}">{dim}<sheetData>{d}</sheetData></worksheet>"#
    )
}

fn open_with(bytes: Vec<u8>, budget: Option<usize>) -> XlsxBook {
    open_workbook_bytes(
        bytes,
        &ReadOptions {
            memory_budget: budget,
            ..Default::default()
        },
        &Cancel::new(),
        Arc::new(NoopNotifier),
    )
    .expect("open")
}

/// Bytes each sheet needs (and the pool), measured with no budget.
fn measure(bytes: &[u8]) -> (usize, Vec<usize>) {
    let b = open_with(bytes.to_vec(), None);
    b.wait_all().unwrap();
    let sheets: Vec<usize> = (0..b.sheets().len())
        .map(|i| b.sheet_table(i).memory_bytes())
        .collect();
    let pool = b.memory_bytes() - sheets.iter().sum::<usize>();
    assert_eq!(b.budget_used(), b.memory_bytes(), "unlimited accounting");
    (pool, sheets)
}

/// Every loaded row holds exactly the expected numbers (rows are never half-loaded).
fn assert_rows_intact(t: &dyn TableSource) {
    let rows = t.info().rows;
    t.read(0..rows, 0..COLS, &mut |r, cells| {
        for (c, v) in cells.iter().enumerate() {
            assert_eq!(
                v.to_value(),
                Value::Number((r * 10 + 10 + c as u64) as f64),
                "row {r} col {c}"
            );
        }
    })
    .unwrap();
}

fn assert_consistent(b: &XlsxBook) {
    assert_eq!(
        b.budget_used(),
        b.memory_bytes(),
        "charged bytes == pool + stores once loads finished"
    );
    if let Some(limit) = b.memory_budget() {
        assert!(
            b.budget_used() <= limit + SLACK,
            "used {} > budget {limit} + slack",
            b.budget_used()
        );
    }
}

#[test]
fn budget_defaults_to_the_recommended_value() {
    assert_eq!(
        ReadOptions::default().memory_budget,
        Some(vg_xlsx::DEFAULT_MEMORY_BUDGET)
    );
    assert_eq!(vg_xlsx::DEFAULT_MEMORY_BUDGET, 2 << 30);
    // Explicitly without a budget nothing is ever truncated, but bytes are still tracked.
    let b = open_with(
        Book::new().sheet("S", sheet(3000, true, false)).build(),
        None,
    );
    b.wait_all().unwrap();
    assert!(b.budget_exceeded().is_none());
    assert!(b.sheet_table(0).info().rows_exact);
    assert_consistent(&b);
}

#[test]
fn budget_not_hit_behaves_like_no_budget() {
    let bytes = Book::new()
        .sheet("A", sheet(5000, true, false))
        .sheet("B", sheet(300, true, true))
        .build();
    let free = open_with(bytes.clone(), None);
    free.wait_all().unwrap();
    let total = free.memory_bytes();
    for budget in [
        Some(total + 4 * SLACK),
        Some(vg_xlsx::DEFAULT_MEMORY_BUDGET),
    ] {
        let b = open_with(bytes.clone(), budget);
        b.wait_all().unwrap();
        assert!(b.warnings().is_empty(), "{:?}", b.warnings());
        assert!(b.budget_exceeded().is_none());
        assert_eq!(b.dropped_on_save(), free.dropped_on_save());
        for i in 0..2 {
            let (t, f) = (b.sheet_table(i), free.sheet_table(i));
            assert!(t.truncated().is_none());
            let info = t.info();
            assert!(info.rows_exact);
            assert!(info.progress.fraction() >= 1.0);
            assert_eq!(grid(&*t), grid(&*f));
            assert_eq!(t.formula(9, 5).as_deref(), Some("A10*2"));
        }
        assert_eq!(b.memory_bytes(), total);
        assert_consistent(&b);
    }
}

#[test]
fn budget_hit_mid_sheet_truncates_at_a_row_boundary() {
    let bytes = Book::new()
        .sheet("Data", sheet(20_000, false, true))
        .build();
    let (pool, sizes) = measure(&bytes);
    let budget = pool + sizes[0] / 2;
    let b = open_with(bytes, Some(budget));
    let t = b.sheet_table(0);
    t.wait_loaded().expect("a budget stop is not an error");
    assert!(t.is_loaded());
    assert!(t.load_error().is_none());
    let stop = t.truncated().expect("truncated");
    let info = t.info();
    assert!(info.rows > 0 && info.rows < 20_000, "{info:?}");
    assert_eq!(stop.rows_loaded, info.rows);
    assert_eq!(stop.rows_estimate, Some(20_000), "from <dimension>");
    assert_eq!(stop.budget, budget);
    assert_eq!(stop.sheet, "Data");
    assert!(!info.rows_exact, "the file has more rows than the table");
    assert!(info.done, "a budget stop ends the load");
    assert!(info.progress.fraction() < 1.0, "{:?}", info.progress);
    // Batches are 256 rows first, then 2,048: the stop is on a batch (hence row) boundary.
    assert_eq!((info.rows - 256) % 2048, 0, "{}", info.rows);
    assert_rows_intact(&*t);
    // Nothing past the last loaded row.
    assert_eq!(cell(&*t, info.rows, 0), Value::Empty);
    // The row count is final.
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(t.info().rows, info.rows);

    assert_eq!(b.budget_exceeded(), Some(stop.clone()));
    let msg = stop.message();
    assert!(
        msg.starts_with(&format!(
            "Data: stopped loading after row {} of ~20,000 because the workbook memory budget (",
            fmt(info.rows)
        )),
        "{msg}"
    );
    assert!(msg.ends_with("the rest of the sheet is not shown and will be lost on save"));
    assert_eq!(b.warnings(), vec![msg]);
    let dropped = b.dropped_on_save();
    assert!(
        dropped.iter().any(|d| d.starts_with(&format!(
            "rows after row {} on Data (not loaded: the workbook memory budget of",
            fmt(info.rows)
        ))),
        "{dropped:?}"
    );
    assert_consistent(&b);
}

fn fmt(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[test]
fn estimate_without_dimension_is_extrapolated() {
    let bytes = Book::new().sheet("S", sheet(20_000, false, false)).build();
    let (pool, sizes) = measure(&bytes);
    let b = open_with(bytes, Some(pool + sizes[0] / 3));
    let t = b.sheet_table(0);
    t.wait_loaded().unwrap();
    let stop = t.truncated().unwrap();
    let est = stop.rows_estimate.expect("extrapolated from bytes read");
    assert!(est >= stop.rows_loaded && est <= 1_048_576, "{stop:?}");
}

#[test]
fn later_sheets_are_stopped_or_not_loaded() {
    let bytes = Book::new()
        .sheet("S1", sheet(100, true, false))
        .sheet("S2", sheet(20_000, true, true))
        .sheet("S3", sheet(100, true, false))
        .build();
    let (pool, sizes) = measure(&bytes);
    let budget = pool + sizes[0] + sizes[1] / 2;
    let b = open_with(bytes, Some(budget));
    let s1 = b.sheet_table(0);
    s1.wait_loaded().unwrap();
    assert!(s1.truncated().is_none());
    assert!(s1.info().rows_exact);
    assert_eq!(s1.info().rows, 100);
    assert!(b.budget_exceeded().is_none());

    // The second sheet loads lazily and runs into the budget.
    let s2 = b.sheet_table(1);
    s2.wait_loaded().unwrap();
    let stop2 = s2.truncated().expect("S2 truncated");
    assert!(stop2.rows_loaded > 0 && stop2.rows_loaded < 20_000);
    assert_rows_intact(&*s2);
    assert_eq!(b.budget_exceeded(), Some(stop2.clone()));

    // The budget is exhausted: the third sheet loads nothing, even though it is small.
    let s3 = b.sheet_table(2);
    s3.wait_loaded().unwrap();
    let stop3 = s3.truncated().expect("S3 refused");
    assert_eq!(
        stop3,
        BudgetStop {
            sheet: "S3".into(),
            rows_loaded: 0,
            rows_estimate: None,
            budget,
        }
    );
    let i3 = s3.info();
    assert_eq!((i3.rows, i3.rows_exact), (0, false));
    assert_eq!(i3.progress.fraction(), 0.0);
    assert!(s3.load_error().is_none());
    // The book still reports the first stop.
    assert_eq!(b.budget_exceeded(), Some(stop2.clone()));

    let w = b.warnings();
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(w[0].starts_with("S2: stopped loading after row "));
    assert!(w[1].starts_with("S3: not loaded because the workbook memory budget ("));
    assert!(w[1].ends_with("the sheet is shown empty and its contents will be lost on save"));
    let dropped = b.dropped_on_save();
    assert!(
        dropped
            .iter()
            .any(|d| d.starts_with("rows after row ") && d.contains(" on S2 (")),
        "{dropped:?}"
    );
    assert!(
        dropped
            .iter()
            .any(|d| d.starts_with("all rows of S3 (not loaded: the workbook memory budget")),
        "{dropped:?}"
    );
    // wait_all succeeds: truncation is not a load error.
    b.wait_all().unwrap();
    assert_consistent(&b);
}

#[test]
fn budget_hit_during_the_first_rows_of_open() {
    let bytes = Book::new()
        .sheet("S", sheet(20_000, false, true))
        .sheet("T", sheet(10, false, false))
        .build();
    // Not even the first 256-row batch fits: open succeeds with an empty, truncated sheet 0.
    for budget in [0, 1000] {
        let b = open_with(bytes.clone(), Some(budget));
        let t = b.sheet_table(0);
        assert!(t.is_loaded(), "open returned once the sheet was stopped");
        let stop = t.truncated().expect("truncated");
        assert_eq!(stop.rows_loaded, 0);
        assert_eq!(t.info().rows, 0);
        assert!(!t.info().rows_exact);
        assert!(stop.message().starts_with("S: not loaded because"));
        let t1 = b.sheet_table(1);
        t1.wait_loaded().unwrap();
        assert_eq!(t1.info().rows, 0);
        assert!(t1.truncated().is_some());
        assert_consistent(&b);
    }
    // Exactly the first batch fits (256 rows x 4 cells, admitted at 32 bytes per cell).
    let b = open_with(bytes.clone(), Some(256 * COLS as usize * 32 + 100));
    let t = b.sheet_table(0);
    // open returned with the first batch readable; the second batch is then refused.
    assert!(t.info().rows >= 256);
    t.wait_loaded().unwrap();
    assert_eq!(t.info().rows, 256);
    assert_eq!(t.truncated().unwrap().rows_loaded, 256);
    assert_rows_intact(&*t);
    assert_consistent(&b);
}

#[test]
fn shared_strings_alone_can_exhaust_the_budget() {
    let big = "x".repeat(30_000);
    let bytes = Book::new()
        .sst(&[format!("<si><t>{big}</t></si>").as_str()])
        .sheet(
            "S",
            sheet_xml(r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#, ""),
        )
        .build();
    let b = open_with(bytes.clone(), Some(10_000));
    let t = b.sheet_table(0);
    assert!(t.is_loaded());
    assert_eq!(t.info().rows, 0);
    assert_eq!(t.truncated().map(|s| s.rows_loaded), Some(0));
    assert!(b.budget_used() > 10_000, "the pool is charged at open");
    assert_eq!(b.budget_used(), b.memory_bytes());
    // With room for the strings the sheet loads.
    let b = open_with(bytes, Some(200_000));
    b.wait_all().unwrap();
    assert_eq!(cell(&*b.sheet(0), 0, 0), text(&big));
    assert!(b.warnings().is_empty());
}

#[test]
fn concurrent_loaders_share_one_cap() {
    let bytes = Book::new()
        .sheet("A", sheet(30_000, true, true))
        .sheet("B", sheet(30_000, true, true))
        .build();
    let (pool, sizes) = measure(&bytes);
    for frac in [3, 4, 6] {
        let budget = pool + (sizes[0] + sizes[1]) * 2 / frac;
        let b = open_with(bytes.clone(), Some(budget));
        // Both sheets load in parallel threads.
        let (ta, tb) = (b.sheet_table(0), b.sheet_table(1));
        let mut peak = 0;
        let t0 = Instant::now();
        while !(ta.is_loaded() && tb.is_loaded()) {
            peak = peak.max(b.budget_used());
            assert!(t0.elapsed() < Duration::from_secs(60), "loads hang");
            std::thread::yield_now();
        }
        peak = peak.max(b.budget_used());
        assert!(
            peak <= budget + SLACK,
            "peak {peak} exceeds budget {budget} + slack"
        );
        let stopped = [&ta, &tb]
            .iter()
            .filter(|t| t.truncated().is_some())
            .count();
        assert!(stopped >= 1, "budget {budget}: someone must have stopped");
        for t in [&ta, &tb] {
            assert_rows_intact(&**t);
            assert_eq!(t.info().rows_exact, t.truncated().is_none());
        }
        assert!(b.budget_exceeded().is_some());
        assert_consistent(&b);
    }
}

#[test]
fn cancel_still_wins_over_the_budget() {
    let bytes = Book::new()
        .sheet("small", sheet(10, false, false))
        .sheet("big", sheet(20_000, false, false))
        .build();
    let c = Cancel::new();
    let b = open_workbook_bytes(
        bytes,
        &ReadOptions {
            memory_budget: Some(1 << 20),
            ..Default::default()
        },
        &c,
        Arc::new(NoopNotifier),
    )
    .unwrap();
    c.cancel();
    let t = b.sheet_table(1);
    assert!(matches!(t.wait_loaded(), Err(CoreError::Cancelled)));
    assert!(t.truncated().is_none(), "a cancel is not a budget stop");
    assert!(!t.info().rows_exact);
}

#[test]
fn max_cells_still_errors_and_is_independent() {
    let bytes = Book::new().sheet("S", sheet(3000, false, false)).build();
    // Generous budget, small max_cells: Unsupported as before.
    let r = open_workbook_bytes(
        bytes.clone(),
        &ReadOptions {
            max_cells: Some(100),
            memory_budget: Some(1 << 30),
            ..Default::default()
        },
        &Cancel::new(),
        Arc::new(NoopNotifier),
    );
    assert!(matches!(r, Err(CoreError::Unsupported(_))));
    // Small budget, generous max_cells: a truncation, not an error.
    let b = open_workbook_bytes(
        bytes,
        &ReadOptions {
            max_cells: Some(1 << 30),
            memory_budget: Some(100_000),
            ..Default::default()
        },
        &Cancel::new(),
        Arc::new(NoopNotifier),
    )
    .unwrap();
    let t = b.sheet_table(0);
    t.wait_loaded().unwrap();
    assert!(t.truncated().is_some());
    assert!(t.info().rows < 3000);
}

#[test]
fn tiny_sheets_after_exhaustion_are_parsed() {
    // After A exhausted the budget, the tiny empty sheet C is still read (it loses nothing and
    // is complete); the tiny sheet D has cells, which the budget refuses.
    let bytes = Book::new()
        .sheet("A", sheet(20_000, false, false))
        .sheet("C", sheet_xml("", ""))
        .sheet("D", sheet(3, false, false))
        .build();
    let b = open_with(bytes, Some(200_000));
    b.wait_all().unwrap();
    assert!(b.sheet_table(0).truncated().is_some());
    let c = b.sheet_table(1);
    assert!(c.truncated().is_none(), "{:?}", c.truncated());
    assert!(c.info().rows_exact);
    let d = b.sheet_table(2);
    assert_eq!(d.truncated().map(|s| s.rows_loaded), Some(0));
    assert_eq!(d.info().rows, 0);
    assert!(!b.dropped_on_save().iter().any(|x| x.contains(" C ")));
    assert_consistent(&b);
}

#[test]
fn large_unique_inline_strings_respect_the_cap() {
    // 4 KB unique strings: the pool is charged as it grows, not only per batch.
    let mut d = String::new();
    for r in 1..=4000u32 {
        let t = format!("{r:06}{}", "s".repeat(4090));
        d.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>{t}</t></is></c></row>"#
        ));
    }
    let bytes = Book::new().sheet("S", sheet_xml(&d, "")).build();
    for budget in [100_000, 1 << 20, 4 << 20] {
        let b = open_with(bytes.clone(), Some(budget));
        let t = b.sheet_table(0);
        let mut peak = b.budget_used().max(b.memory_bytes());
        let t0 = Instant::now();
        while !t.is_loaded() {
            peak = peak.max(b.budget_used());
            assert!(t0.elapsed() < Duration::from_secs(60));
            std::thread::yield_now();
        }
        peak = peak.max(b.budget_used()).max(b.memory_bytes());
        assert!(peak <= budget + SLACK, "peak {peak} > {budget} + slack");
        let stop = t.truncated().expect("truncated");
        assert_eq!(stop.rows_loaded, t.info().rows);
        assert!(t.info().rows < 4000);
        // Loaded rows are complete.
        let rows = t.info().rows;
        if rows > 0 {
            let v = cell(&*t, rows - 1, 0);
            assert!(
                matches!(&v, Value::Text(x) if x.starts_with(&format!("{rows:06}"))),
                "{v:?}"
            );
        }
        assert_consistent(&b);
    }
}

#[test]
fn big_shared_strings_part_respects_the_cap() {
    let items: Vec<String> = (0..4000)
        .map(|i| format!("<si><t>{i:06}{}</t></si>", "q".repeat(4090)))
        .collect();
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let mut d = String::new();
    for r in 1..=4000u32 {
        d.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}" t="s"><v>{}</v></c></row>"#,
            r - 1
        ));
    }
    let bytes = Book::new().sst(&refs).sheet("S", sheet_xml(&d, "")).build();
    let budget = 2 << 20;
    let b = open_with(bytes.clone(), Some(budget));
    assert!(b.memory_bytes() <= budget + SLACK, "{}", b.memory_bytes());
    let t = b.sheet_table(0);
    t.wait_loaded().unwrap();
    assert_eq!(t.info().rows, 0);
    assert!(t.truncated().is_some());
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
    assert_consistent(&b);
    // A budget that fits loads everything.
    let b = open_with(bytes, Some(64 << 20));
    b.wait_all().unwrap();
    assert!(b.warnings().is_empty(), "{:?}", b.warnings());
    assert_eq!(b.sheet_table(0).info().rows, 4000);
    assert_consistent(&b);
}

#[test]
fn refused_rows_before_a_parse_error_are_reported() {
    // 200 rows (within the first batch), then broken XML; the budget refuses the staged rows.
    let mut d = String::new();
    for r in 1..=200u32 {
        d.push_str(&format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#));
    }
    d.push_str("<!-- unterminated");
    let bytes = Book::new().sheet("S", sheet_xml(&d, "")).build();
    let b = open_with(bytes, Some(100));
    let t = b.sheet_table(0);
    assert!(matches!(t.wait_loaded(), Err(CoreError::Parse(_))));
    let stop = t.truncated().expect("the refusal is not silent");
    assert_eq!(stop.rows_loaded, 0);
    assert!(b.warnings().iter().any(|w| w == &stop.message()));
    let dropped = b.dropped_on_save();
    assert!(
        dropped.iter().any(|x| x.starts_with("all rows of S (")),
        "{dropped:?}"
    );
    assert_consistent(&b);
}

#[test]
fn trailing_rows_without_cells_do_not_trigger_a_stop() {
    // A sheet whose last batch holds only empty rows is complete even if the budget is full.
    let mut d = String::new();
    for r in 1..=10 {
        d.push_str(&format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#));
    }
    for r in 11..=600 {
        d.push_str(&format!(r#"<row r="{r}"/>"#));
    }
    let bytes = Book::new().sheet("S", sheet_xml(&d, "")).build();
    let (pool, sizes) = measure(&bytes);
    let b = open_with(bytes, Some(pool + sizes[0].max(10 * 32) + 64));
    b.wait_all().unwrap();
    let t = b.sheet_table(0);
    assert!(t.truncated().is_none(), "{:?}", t.truncated());
    assert!(t.info().rows_exact);
    assert_eq!(t.info().rows, 10);
}
