//! End-to-end tests over the real backends (vg-csv, vg-xlsx, vg-numfmt, vg-formula, vg-fn).
//! Ignored until those work packages merge; un-ignore each as its dependency lands.
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    CellRange, CellWindow, CmpOp, Col, GridModel, NoopNotifier, Notifier, Pred, SearchQuery,
    SheetId, SortKey, SortKind, Value,
};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn write_csv(path: &Path, rows: u64) {
    let mut s = String::from("id,name,amount\n");
    for i in 0..rows {
        s.push_str(&format!("{i},name {},{}\n", i % 97, (i * 7919) % 1000));
    }
    std::fs::write(path, s).unwrap();
}

fn wait_job(doc: &mut Document, id: JobId) -> JobResult {
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    return result;
                }
            }
        }
        assert!(start.elapsed() < Duration::from_secs(120), "job timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_indexed(g: &Arc<dyn GridModel>) {
    let start = Instant::now();
    while !g.shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn text(g: &Arc<dyn GridModel>, row: u64, col: Col) -> String {
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
}

#[test]
fn csv_open_query_edit_save_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.csv");
    write_csv(&path, 10_000);
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);
    assert_eq!(g.shape().rows, 10_000);
    assert_eq!(g.col_header(2), "amount");

    let id = doc.filter(S0, Pred::Cmp(2, CmpOp::Lt, Value::Number(100.0)));
    assert!(matches!(wait_job(&mut doc, id), JobResult::ViewChanged));
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 2,
            descending: true,
            kind: SortKind::Auto,
        }],
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::ViewChanged));
    let rows = g.shape().rows;
    assert!(rows > 0 && rows < 10_000);
    let first: f64 = text(&g, 0, 2).parse().unwrap();
    let last: f64 = text(&g, rows - 1, 2).parse().unwrap();
    assert!(first >= last && first < 100.0);

    let id = doc.column_stats(S0, 2);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Stats(s) if s.numeric == rows));
    let id = doc.search(
        S0,
        SearchQuery {
            needle: "name 5".into(),
            case_sensitive: false,
            whole_cell: false,
            col: Some(1),
        },
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::ViewChanged));
    doc.clear_view(S0);

    doc.set_cell(S0, 0, 1, "edited").unwrap();
    doc.set_cell(S0, 0, 3, "7").unwrap();
    let out = dir.path().join("out.csv");
    let id = doc.save(
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let saved = std::fs::read_to_string(&out).unwrap();
    let line1 = saved.lines().nth(1).unwrap();
    assert!(line1.starts_with("0,edited,0,7"), "{line1}");
    assert!(!doc.is_dirty());

    // Overwrite the open file in place.
    doc.set_cell(S0, 1, 1, "again").unwrap();
    let id = doc.save(
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let g = doc.grid(S0);
    wait_indexed(&g);
    assert_eq!(text(&g, 1, 1), "again");
}

#[test]
#[ignore = "needs wp1 (vg-csv), wp2 (vg-xlsx), wp3 (vg-numfmt) and wp4 (vg-formula/vg-fn)"]
fn xlsx_save_and_reopen_keeps_formulas() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    doc.set_cell(S0, 0, 0, "2").unwrap();
    doc.set_cell(S0, 1, 0, "3").unwrap();
    doc.set_cell(S0, 2, 0, "=SUM(A1:A2)").unwrap();
    doc.set_cell(S0, 3, 0, "50%").unwrap();
    let out = dir.path().join("book.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let doc2 = Document::open(&out, noop()).unwrap();
    let g = doc2.grid(S0);
    wait_indexed(&g);
    assert_eq!(text(&g, 2, 0), "5");
    assert_eq!(g.edit_text(2, 0), "=SUM(A1:A2)");
    assert_eq!(text(&g, 3, 0), "50%");
}

#[test]
#[ignore = "needs wp3 (vg-numfmt) and wp4 (vg-formula/vg-fn)"]
fn fill_down_formula_block_over_a_million_rows() {
    let mut doc = Document::new_empty(noop());
    let n = 1_000_000u64;
    doc.set_cell(S0, 0, 0, "1").unwrap();
    doc.fill_down(
        S0,
        CellRange {
            r0: 0,
            c0: 0,
            r1: n - 1,
            c1: 0,
        },
    )
    .unwrap();
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.fill_down(
        S0,
        CellRange {
            r0: 0,
            c0: 1,
            r1: n - 1,
            c1: 1,
        },
    )
    .unwrap();
    let g = doc.grid(S0);
    assert_eq!(g.edit_text(n - 1, 1), format!("=A{n}*2"));
    let start = Instant::now();
    loop {
        if text(&g, n - 1, 1) == "2" {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn undo_stress_5000_edits_real_backend() {
    let mut doc = Document::new_empty(noop());
    for i in 0..5000u64 {
        doc.set_cell(S0, i % 200, (i % 20) as Col, &format!("{i}"))
            .unwrap();
    }
    let mut n = 0;
    while doc.undo() {
        n += 1;
    }
    assert_eq!(n, 5000);
    assert!(!doc.is_dirty());
    let g = doc.grid(S0);
    assert_eq!(text(&g, 0, 0), "");
}

#[test]
fn unsupported_extension_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("x.pdf");
    std::fs::write(&p, "%PDF").unwrap();
    assert!(matches!(
        Document::open(&p, noop()),
        Err(vg_doc::DocError::Unsupported(_))
    ));
}

/// Review #2 against the real CSV engine: saving over a file that is still indexing writes
/// every row (the save waits for the index) and the edit is in the result.
#[test]
fn save_over_a_csv_that_is_still_indexing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.csv");
    let rows = 1_500_000u64;
    write_csv(&path, rows);
    let mut doc = Document::open(&path, noop()).unwrap();
    doc.set_cell(S0, 0, 1, "edited").unwrap();
    let id = doc.save(
        &path,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count() as u64, rows + 1);
    assert!(text.lines().nth(1).unwrap().starts_with("0,edited,"));
    assert!(text
        .lines()
        .last()
        .unwrap()
        .starts_with(&format!("{},", rows - 1)));
    let g = doc.grid(S0);
    wait_indexed(&g);
    assert_eq!(g.shape().rows, rows);
    assert!(!doc.is_dirty());
}
