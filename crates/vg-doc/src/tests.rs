//! Document-layer tests over the mock backend and MemTable sources.
use super::*;
use crate::testkit::{mock_document, mock_from_table, mock_open};
use proptest::prelude::*;
use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::time::Instant;
use vg_core::{Cancel, CellFlags, CellWindow, CmpOp, NoopNotifier, Raw, SortKind, TableInfo};

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

const S0: SheetId = SheetId(0);

fn table(rows: Vec<Vec<Value>>) -> Arc<dyn TableSource> {
    Arc::new(MemTable::from_rows(
        Some(
            (0..rows.first().map_or(0, Vec::len))
                .map(|c| format!("H{c}"))
                .collect(),
        ),
        rows,
    ))
}

fn nums(col: &[f64]) -> Arc<dyn TableSource> {
    table(col.iter().map(|&x| vec![Value::Number(x)]).collect())
}

fn text_at(doc: &Document, row: u64, col: Col) -> (String, CellFlags) {
    let g = doc.grid(S0);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    let (t, c) = w.get(row, col).expect("cell fetched");
    (t.to_string(), c.flags)
}

fn column(doc: &Document, col: Col) -> Vec<String> {
    let g = doc.grid(S0);
    let rows = g.shape().rows;
    let mut w = CellWindow::new(0..rows, col..col + 1);
    g.fetch(0..rows, col..col + 1, &mut w);
    (0..rows)
        .map(|r| w.get(r, col).unwrap().0.to_string())
        .collect()
}

/// Polls until `done` sees an event it accepts; returns every event seen.
fn pump(doc: &mut Document, mut done: impl FnMut(&DocEvent) -> bool) -> Vec<DocEvent> {
    let start = Instant::now();
    let mut all = Vec::new();
    loop {
        let evs = doc.poll();
        let hit = evs.iter().any(&mut done);
        all.extend(evs);
        if hit {
            return all;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timed out; events: {all:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn wait_job(doc: &mut Document, id: JobId) -> JobResult {
    let evs = pump(
        doc,
        |e| matches!(e, DocEvent::JobDone { id: i, .. } if *i == id),
    );
    evs.into_iter()
        .find_map(|e| match e {
            DocEvent::JobDone { id: i, result } if i == id => Some(result),
            _ => None,
        })
        .unwrap()
}

fn wait_text(doc: &Document, row: u64, col: Col, want: &str) {
    let start = Instant::now();
    loop {
        let (t, f) = text_at(doc, row, col);
        if t == want && !f.contains(CellFlags::PENDING) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "cell ({row},{col}) = {t:?}, want {want:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn set_cell_undo_redo_and_dirty() {
    let mut doc = mock_from_table(nums(&[1.0, 2.0, 3.0]), noop());
    assert!(!doc.is_dirty());
    let e0 = doc.grid(S0).epoch();
    doc.set_cell(S0, 1, 0, "hello").unwrap();
    assert!(doc.grid(S0).epoch() > e0);
    let (t, f) = text_at(&doc, 1, 0);
    assert_eq!(t, "hello");
    assert!(f.contains(CellFlags::EDITED));
    assert!(doc.is_dirty());
    assert_eq!(doc.grid(S0).edit_text(1, 0), "hello");
    assert_eq!(doc.grid(S0).edit_text(2, 0), "3");
    assert!(doc.undo());
    assert_eq!(text_at(&doc, 1, 0).0, "2");
    assert!(!text_at(&doc, 1, 0).1.contains(CellFlags::EDITED));
    assert!(!doc.is_dirty());
    assert!(!doc.undo());
    assert!(doc.redo());
    assert_eq!(text_at(&doc, 1, 0).0, "hello");
    assert!(!doc.redo());
    // A new edit after undo drops the redo history.
    doc.undo();
    doc.set_cell(S0, 0, 0, "x").unwrap();
    assert!(!doc.redo());
    // Clearing a source cell hides it; clearing an empty cell is a no-op edit.
    doc.set_cell(S0, 2, 0, "").unwrap();
    assert_eq!(text_at(&doc, 2, 0).0, "");
    doc.undo();
    assert_eq!(text_at(&doc, 2, 0).0, "3");
}

#[test]
fn typed_entries_and_number_formats() {
    let mut doc = mock_document(noop());
    assert_eq!(doc.grid(S0).shape().cols, 26);
    doc.set_cell(S0, 0, 0, "50%").unwrap();
    let (t, f) = text_at(&doc, 0, 0);
    assert_eq!(t, "50%");
    assert!(f.contains(CellFlags::NUMBER));
    doc.set_cell(S0, 1, 0, "2.5").unwrap();
    doc.set_cell(S0, 2, 0, "TRUE").unwrap();
    doc.set_cell(S0, 3, 0, "#N/A").unwrap();
    assert_eq!(text_at(&doc, 2, 0).0, "TRUE");
    assert!(text_at(&doc, 3, 0).1.contains(CellFlags::ERROR));
    let r = CellRange {
        r0: 1,
        c0: 0,
        r1: 1,
        c1: 0,
    };
    doc.set_numfmt(S0, r, "0.00").unwrap();
    assert_eq!(text_at(&doc, 1, 0).0, "2.50");
    assert!(matches!(
        doc.set_numfmt(S0, r, "[Red"),
        Err(DocError::Parse(_))
    ));
    doc.undo();
    assert_eq!(text_at(&doc, 1, 0).0, "2.5");
    // Appended rows exist after typing below the data.
    assert_eq!(doc.grid(S0).shape().rows, 100);
    doc.set_cell(S0, 150, 2, "far").unwrap();
    assert_eq!(doc.grid(S0).shape().rows, 151);
    doc.undo();
    assert_eq!(doc.grid(S0).shape().rows, 100);
}

#[test]
fn whole_column_format_and_undo() {
    let mut doc = mock_from_table(nums(&[1.0, 2.0]), noop());
    doc.set_numfmt(
        S0,
        CellRange {
            r0: 0,
            c0: 0,
            r1: 1,
            c1: 0,
        },
        "0.00",
    )
    .unwrap();
    assert_eq!(column(&doc, 0), vec!["1.00", "2.00"]);
    doc.undo();
    assert_eq!(column(&doc, 0), vec!["1", "2"]);
}

#[test]
fn formulas_recalculate_after_edits() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 0, 0, "2").unwrap();
    doc.set_cell(S0, 0, 1, "=A1*3").unwrap();
    wait_text(&doc, 0, 1, "6");
    assert!(text_at(&doc, 0, 1).1.contains(CellFlags::FORMULA));
    assert_eq!(doc.grid(S0).edit_text(0, 1), "=A1*3");
    doc.set_cell(S0, 0, 0, "5").unwrap();
    wait_text(&doc, 0, 1, "15");
    doc.set_cell(S0, 0, 2, "=SUM(A1:B1)+1").unwrap();
    wait_text(&doc, 0, 2, "21");
    assert!(matches!(
        doc.set_cell(S0, 0, 3, "=A1+("),
        Err(DocError::Parse(_))
    ));
    doc.undo();
    wait_text(&doc, 0, 2, "");
    doc.undo();
    wait_text(&doc, 0, 1, "6");
}

#[test]
fn fill_down_small_materialises_shifted_formulas() {
    let mut doc = mock_from_table(nums(&[1.0, 2.0, 3.0, 4.0]), noop());
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.fill_down(
        S0,
        CellRange {
            r0: 0,
            c0: 1,
            r1: 3,
            c1: 1,
        },
    )
    .unwrap();
    assert_eq!(doc.grid(S0).edit_text(3, 1), "=A4*2");
    wait_text(&doc, 3, 1, "8");
    doc.undo();
    assert_eq!(text_at(&doc, 3, 1).0, "");
    // Constant fill.
    doc.fill_down(
        S0,
        CellRange {
            r0: 0,
            c0: 0,
            r1: 2,
            c1: 0,
        },
    )
    .unwrap();
    assert_eq!(column(&doc, 0), vec!["1", "1", "1", "4"]);
}

#[test]
fn fill_down_large_uses_formula_block() {
    let n = 30_000u64;
    let src: Arc<dyn TableSource> = Arc::new(MemTable::synthetic(n, 2));
    let mut doc = mock_from_table(src.clone(), noop());
    doc.set_cell(S0, 0, 2, "=A1+1").unwrap();
    doc.fill_down(
        S0,
        CellRange {
            r0: 0,
            c0: 2,
            r1: n - 1,
            c1: 2,
        },
    )
    .unwrap();
    // Not materialised: one formula edit plus one block.
    {
        let sh = doc.shared.sheet(S0).unwrap();
        let st = sh.state.read().unwrap();
        assert_eq!(st.data.overlay.cells.len(), 1);
        assert_eq!(st.blocks.len(), 1);
    }
    let a = MemTable::synthetic(n, 2);
    let mut v = Value::Empty;
    a.read(20_000..20_001, 0..1, &mut |_, c| v = c[0].to_value())
        .unwrap();
    let want = match v {
        Value::Number(x) => grid::plain_text(&Value::Number(x + 1.0)),
        _ => "1".into(),
    };
    wait_text(&doc, 20_000, 2, &want);
    assert_eq!(doc.grid(S0).edit_text(20_000, 2), "=A20001+1");
    // Clearing part of the block is refused; clearing all of it works and undoes.
    assert!(doc
        .clear_range(
            S0,
            CellRange {
                r0: 5,
                c0: 2,
                r1: 6,
                c1: 2
            }
        )
        .is_err());
    doc.clear_range(
        S0,
        CellRange {
            r0: 0,
            c0: 2,
            r1: n - 1,
            c1: 2,
        },
    )
    .unwrap();
    assert_eq!(text_at(&doc, 20_000, 2).0, "");
    doc.undo();
    wait_text(&doc, 20_000, 2, &want);
    doc.undo();
    assert_eq!(text_at(&doc, 20_000, 2).0, "");
}

#[test]
fn paste_tsv_with_quotes_appends_rows() {
    let mut doc = mock_from_table(nums(&[1.0]), noop());
    doc.paste_tsv(S0, (0, 0), "a\tb\r\n\"multi\nline\"\t\"q\"\"x\"\n3\t\n")
        .unwrap();
    assert_eq!(doc.grid(S0).shape().rows, 3);
    assert_eq!(text_at(&doc, 1, 0).0, "multi\nline");
    assert_eq!(text_at(&doc, 1, 1).0, "q\"x");
    assert_eq!(text_at(&doc, 2, 0).0, "3");
    assert!(text_at(&doc, 2, 0).1.contains(CellFlags::NUMBER));
    doc.undo();
    assert_eq!(doc.grid(S0).shape().rows, 1);
    assert_eq!(text_at(&doc, 0, 0).0, "1");
}

#[test]
fn parse_tsv_shapes() {
    assert_eq!(parse_tsv("a\tb"), vec![vec!["a", "b"]]);
    assert_eq!(parse_tsv("a\n\nb\n"), vec![vec!["a"], vec![""], vec!["b"]]);
    assert_eq!(parse_tsv("\"x\ty\"\tz"), vec![vec!["x\ty", "z"]]);
    assert!(parse_tsv("").is_empty());
}

#[test]
fn clear_range_and_undo() {
    let mut doc = mock_from_table(nums(&[1.0, 2.0, 3.0]), noop());
    doc.set_cell(S0, 0, 1, "x").unwrap();
    doc.clear_range(
        S0,
        CellRange {
            r0: 0,
            c0: 0,
            r1: 1,
            c1: 1,
        },
    )
    .unwrap();
    assert_eq!(column(&doc, 0), vec!["", "", "3"]);
    assert_eq!(text_at(&doc, 0, 1).0, "");
    doc.undo();
    assert_eq!(column(&doc, 0), vec!["1", "2", "3"]);
    assert_eq!(text_at(&doc, 0, 1).0, "x");
}

#[test]
fn edits_survive_sort_and_filter() {
    let mut doc = mock_from_table(nums(&[5.0, 1.0, 4.0, 2.0, 3.0]), noop());
    doc.set_cell(S0, 1, 0, "10").unwrap(); // source row 1: 1 -> 10
    let e0 = doc.grid(S0).epoch();
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Auto,
        }],
    );
    let evs = pump(&mut doc, |e| matches!(e, DocEvent::JobDone { .. }));
    assert!(evs.iter().any(
        |e| matches!(e, DocEvent::JobDone { id: i, result: JobResult::ViewChanged } if *i == id)
    ));
    assert!(evs.iter().any(|e| matches!(e, DocEvent::Invalidated(S0))));
    assert!(doc.grid(S0).epoch() > e0);
    assert_eq!(column(&doc, 0), vec!["10", "5", "4", "3", "2"]);
    // Editing in the sorted view writes to the right source row and does not re-sort.
    doc.set_cell(S0, 4, 0, "0").unwrap(); // view row 4 = source row 3 (value 2)
    assert_eq!(column(&doc, 0), vec!["10", "5", "4", "3", "0"]);
    // Filter then sort chain.
    let id = doc.filter(S0, Pred::Cmp(0, CmpOp::Ge, Value::Number(4.0)));
    assert!(matches!(wait_job(&mut doc, id), JobResult::ViewChanged));
    assert_eq!(column(&doc, 0), vec!["10", "5", "4"]);
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: false,
            kind: SortKind::Auto,
        }],
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::ViewChanged));
    assert_eq!(column(&doc, 0), vec!["4", "5", "10"]);
    // Stats and selection summary follow the view.
    let id = doc.column_stats(S0, 0);
    match wait_job(&mut doc, id) {
        JobResult::Stats(s) => {
            assert_eq!(s.count, 3);
            assert_eq!(s.sum, 19.0);
        }
        r => panic!("{r:?}"),
    }
    let id = doc.selection_summary(
        S0,
        CellRange {
            r0: 0,
            c0: 0,
            r1: 1,
            c1: 0,
        },
    );
    match wait_job(&mut doc, id) {
        JobResult::Summary(s) => assert_eq!(s.sum, 9.0),
        r => panic!("{r:?}"),
    }
    // Search hits arrive in view coordinates.
    let id = doc.search(
        S0,
        SearchQuery {
            needle: "10".into(),
            case_sensitive: false,
            whole_cell: true,
            col: None,
        },
    );
    let evs = pump(
        &mut doc,
        |e| matches!(e, DocEvent::JobDone { id: i, .. } if *i == id),
    );
    let hits: Vec<CellRef> = evs
        .iter()
        .flat_map(|e| match e {
            DocEvent::SearchHits { id: i, hits } if *i == id => hits.clone(),
            _ => vec![],
        })
        .collect();
    assert_eq!(hits, vec![CellRef { row: 2, col: 0 }]);
    doc.clear_view(S0);
    assert_eq!(column(&doc, 0), vec!["5", "10", "4", "0", "3"]);
}

/// Source whose scans are slow, so jobs are still running when superseded.
struct Slow(MemTable);
impl TableSource for Slow {
    fn info(&self) -> TableInfo {
        self.0.info()
    }
    fn header(&self, col: Col) -> Cow<'_, str> {
        self.0.header(col)
    }
    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> vg_core::Result<()> {
        self.0.read(rows, cols, f)
    }
    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> vg_core::Result<()> {
        std::thread::sleep(Duration::from_millis(20));
        self.0.scan_col(col, rows, cancel, f)
    }
}

#[test]
fn newer_jobs_supersede_older_ones() {
    let src: Arc<dyn TableSource> = Arc::new(Slow(MemTable::synthetic(600_000, 2)));
    let mut doc = mock_from_table(src, noop());
    let key = |d| {
        vec![SortKey {
            col: 0,
            descending: d,
            kind: SortKind::Number,
        }]
    };
    let a = doc.sort(S0, key(false));
    let b = doc.sort(S0, key(true));
    let s1 = doc.column_stats(S0, 0);
    let s2 = doc.column_stats(S0, 1);
    doc.cancel(s2);
    let mut results: HashMap<JobId, JobResult> = HashMap::new();
    let mut progress = false;
    pump(&mut doc, |e| {
        match e {
            DocEvent::JobDone { id, result } => {
                results.insert(*id, result.clone());
            }
            DocEvent::JobProgress { .. } => progress = true,
            _ => {}
        }
        results.len() == 4
    });
    assert!(matches!(results[&a], JobResult::Cancelled));
    assert!(matches!(results[&b], JobResult::ViewChanged));
    assert!(matches!(results[&s1], JobResult::Cancelled));
    assert!(matches!(results[&s2], JobResult::Cancelled));
    assert!(progress, "expected progress events from the long sort");
    let g = doc.grid(S0);
    let mut w = CellWindow::new(0..2, 0..1);
    g.fetch(0..2, 0..1, &mut w);
    let first: f64 = w.get(0, 0).unwrap().0.parse().unwrap();
    let second: f64 = w.get(1, 0).unwrap().0.parse().unwrap();
    assert!(first >= second);
}

#[test]
fn save_csv_streams_edits_formulas_and_view_order() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in.csv");
    std::fs::write(&src, "a,b\n3,x\n1,y\n2,z\n").unwrap();
    let mut doc = mock_open(&src, noop()).unwrap();
    assert_eq!(doc.path(), Some(src.as_path()));
    assert_eq!(doc.sheets()[0].name, "in");
    doc.set_cell(S0, 1, 1, "edited").unwrap();
    doc.set_cell(S0, 0, 2, "=A1*10").unwrap();
    // Whole sheet, source order, computed formula values.
    let out = dir.path().join("whole.csv");
    let id = doc.save(
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(p) if p == out));
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "a,b,C\n3,x,30\n1,edited,\n2,z,\n"
    );
    // The document now points at the saved file and is clean.
    assert!(!doc.is_dirty());
    assert_eq!(doc.path(), Some(out.as_path()));
    assert_eq!(text_at(&doc, 0, 2).0, "30");
    assert!(!text_at(&doc, 0, 2).1.contains(CellFlags::EDITED));
    // Current view: filtered + sorted order only.
    let id = doc.filter(S0, Pred::Cmp(0, CmpOp::Le, Value::Number(2.0)));
    wait_job(&mut doc, id);
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Auto,
        }],
    );
    wait_job(&mut doc, id);
    let view = dir.path().join("view.tsv");
    let id = doc.save(
        &view,
        SaveFormat::Csv {
            delimiter: b'\t',
            bom: true,
        },
        SaveScope::CurrentView,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(
        std::fs::read_to_string(&view).unwrap(),
        "\u{feff}a\tb\tC\n2\tz\t\n1\tedited\t\n"
    );
}

#[test]
fn save_over_open_file_and_fast_copy() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("data.csv");
    std::fs::write(&src, "h\n1\n2\n").unwrap();
    let mut doc = mock_open(&src, noop()).unwrap();
    // Unchanged + same format: copy fast path, then no-op save to the same path.
    let copy = dir.path().join("copy.csv");
    let id = doc.save(
        &copy,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&src).unwrap());
    let id = doc.save(
        &copy,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    // Edit and overwrite the open file (staged, source dropped, renamed, re-opened).
    doc.set_cell(S0, 0, 0, "9").unwrap();
    let id = doc.save(
        &copy,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "h\n9\n2\n");
    assert!(!copy.with_extension("csv.vgsave").exists());
    assert_eq!(column(&doc, 0), vec!["9", "2"]);
    assert!(!doc.is_dirty());
    assert!(!doc.undo());
}

#[test]
fn save_xlsx_roundtrip_and_row_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 0, 0, "4").unwrap();
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.set_cell(S0, 1, 0, "25%").unwrap();
    let out = dir.path().join("book.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(text.contains("f:A1*2|n:8"), "{text}");
    assert_eq!(doc.dropped_on_save(), vec!["charts".to_string()]);
    assert_eq!(text_at(&doc, 0, 1).0, "8");

    struct Huge;
    impl TableSource for Huge {
        fn info(&self) -> TableInfo {
            let mut i = MemTable::from_rows(None, vec![]).info();
            i.rows = vg_core::MAX_ROWS_XLSX + 1;
            i.cols = 1;
            i
        }
        fn header(&self, _: Col) -> Cow<'_, str> {
            "h".into()
        }
        fn read(
            &self,
            _: Range<Row>,
            _: Range<Col>,
            _: &mut dyn FnMut(Row, &[Raw<'_>]),
        ) -> vg_core::Result<()> {
            Ok(())
        }
        fn scan_col(
            &self,
            _: Col,
            _: Range<Row>,
            _: &Cancel,
            _: &mut dyn FnMut(Row, &Raw<'_>),
        ) -> vg_core::Result<()> {
            Ok(())
        }
    }
    let mut big = mock_from_table(Arc::new(Huge), noop());
    big.set_cell(S0, 0, 0, "x").unwrap();
    // With splitting off the save fails, as it did before splitting existed.
    big.set_xlsx_split(false);
    let id = big.save(
        &dir.path().join("big.xlsx"),
        SaveFormat::Xlsx,
        SaveScope::WholeSheet,
    );
    match wait_job(&mut big, id) {
        JobResult::Failed(msg) => assert!(msg.contains("1048576"), "{msg}"),
        r => panic!("{r:?}"),
    }
    // Splitting is the default: the same save is accepted.
    big.set_xlsx_split(true);
    let id = big.save(
        &dir.path().join("big.xlsx"),
        SaveFormat::Xlsx,
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut big, id), JobResult::Saved(_)));
}

#[test]
fn open_errors() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("x.pdf");
    std::fs::write(&p, "nope").unwrap();
    assert!(matches!(
        mock_open(&p, noop()),
        Err(DocError::Unsupported(_))
    ));
    assert!(mock_open(&dir.path().join("missing.csv"), noop()).is_err());
}

#[test]
fn undo_stress_5000_edits() {
    let mut doc = mock_from_table(Arc::new(MemTable::synthetic(100, 10)), noop());
    let before = column(&doc, 3);
    for i in 0..5000u64 {
        doc.set_cell(S0, i % 100, (i % 10) as Col, &format!("v{i}"))
            .unwrap();
    }
    assert_eq!(text_at(&doc, 99, 9).0, "v4999");
    let mut n = 0;
    while doc.undo() {
        n += 1;
    }
    assert_eq!(n, 5000);
    assert!(!doc.is_dirty());
    assert_eq!(column(&doc, 3), before);
    for _ in 0..5000 {
        assert!(doc.redo());
    }
    assert_eq!(text_at(&doc, 99, 9).0, "v4999");
}

#[test]
fn grid_model_shape_headers_and_widths() {
    let doc = mock_from_table(
        table(vec![vec![
            Value::Text("a fairly long value".into()),
            Value::Bool(true),
        ]]),
        noop(),
    );
    let g = doc.grid(S0);
    assert_eq!(g.shape().rows, 1);
    assert_eq!(g.shape().cols, 2);
    assert!(g.shape().rows_exact);
    assert_eq!(g.col_header(0), "H0");
    assert_eq!(g.col_header(5), "F");
    assert!(g.col_width_chars(0) >= 19.0);
    assert_eq!(g.row_at_fraction(0.99), 0);
    assert!(text_at(&doc, 0, 1).1.contains(CellFlags::CENTER));
    // Rows past the data render blank.
    let mut w = CellWindow::new(0..3, 0..2);
    g.fetch(0..3, 0..2, &mut w);
    assert_eq!(w.cells.len(), 6);
    assert_eq!(w.get(2, 1).unwrap().0, "");
    // Unknown sheets give an empty grid.
    assert_eq!(doc.grid(SheetId(7)).shape().rows, 0);
}

#[derive(Clone, Debug)]
enum Op {
    Set(u64, Col, String),
    Clear(u64, Col),
    Undo,
    Redo,
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0u64..6, 0u32..3, "[a-c1-3]{1,2}").prop_map(|(r, c, s)| Op::Set(r, c, s)),
        1 => (0u64..6, 0u32..3).prop_map(|(r, c)| Op::Clear(r, c)),
        2 => Just(Op::Undo),
        1 => Just(Op::Redo),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Overlay + undo/redo against a model that snapshots the whole grid per step.
    #[test]
    fn undo_redo_matches_model(ops in prop::collection::vec(op_strategy(), 1..40)) {
        let base: Vec<Vec<Value>> = (0..4).map(|r| (0..3).map(|c| Value::Text(format!("s{r}{c}").into())).collect()).collect();
        let mut doc = mock_from_table(table(base.clone()), noop());
        let snapshot = |doc: &Document| -> Vec<String> {
            let g = doc.grid(S0);
            let mut w = CellWindow::new(0..6, 0..3);
            g.fetch(0..6, 0..3, &mut w);
            (0..6).flat_map(|r| (0..3).map(move |c| (r, c))).map(|(r, c)| w.get(r, c).unwrap().0.to_string()).collect()
        };
        let mut history = vec![snapshot(&doc)];
        let mut pos = 0usize;
        for op in ops {
            match op {
                Op::Set(r, c, s) => {
                    doc.set_cell(S0, r, c, &s).unwrap();
                    history.truncate(pos + 1);
                    history.push(snapshot(&doc));
                    pos += 1;
                }
                Op::Clear(r, c) => {
                    let before = snapshot(&doc);
                    let undo_len = doc.undo.len();
                    doc.clear_range(S0, CellRange { r0: r, c0: c, r1: r, c1: c }).unwrap();
                    if doc.undo.len() > undo_len {
                        history.truncate(pos + 1);
                        history.push(snapshot(&doc));
                        pos += 1;
                    } else {
                        prop_assert_eq!(snapshot(&doc), before);
                    }
                }
                Op::Undo => {
                    let did = doc.undo();
                    prop_assert_eq!(did, pos > 0);
                    if did { pos -= 1; }
                }
                Op::Redo => {
                    let did = doc.redo();
                    prop_assert_eq!(did, pos + 1 < history.len());
                    if did { pos += 1; }
                }
            }
            prop_assert_eq!(snapshot(&doc), history[pos].clone());
            prop_assert_eq!(doc.is_dirty(), pos != 0);
        }
    }
}

// ---------------------------------------------------------------- review regressions

/// A source still being indexed: only `visible` rows are known until `finish()`.
struct Loading {
    inner: MemTable,
    visible: std::sync::atomic::AtomicU64,
    exact: std::sync::atomic::AtomicBool,
    /// Stopped short of the file (budget): `done` without `rows_exact`.
    stopped: std::sync::atomic::AtomicBool,
    scan_delay: Duration,
}

impl Loading {
    fn new(rows: Vec<Vec<Value>>, visible: u64, scan_delay: Duration) -> Arc<Loading> {
        Arc::new(Loading {
            inner: MemTable::from_rows(None, rows),
            visible: visible.into(),
            exact: false.into(),
            stopped: false.into(),
            scan_delay,
        })
    }
    fn finish(&self) {
        self.visible
            .store(self.inner.info().rows, std::sync::atomic::Ordering::SeqCst);
        self.exact.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Stops loading with only the visible rows (the file has more).
    fn stop(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn rows(&self) -> u64 {
        self.visible.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl TableSource for Loading {
    fn info(&self) -> TableInfo {
        let mut i = self.inner.info();
        i.rows = self.rows();
        i.rows_exact = self.exact.load(std::sync::atomic::Ordering::SeqCst);
        i.done = i.rows_exact || self.stopped.load(std::sync::atomic::Ordering::SeqCst);
        i
    }
    fn header(&self, col: Col) -> Cow<'_, str> {
        self.inner.header(col)
    }
    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> vg_core::Result<()> {
        let n = self.rows();
        self.inner.read(rows.start.min(n)..rows.end.min(n), cols, f)
    }
    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> vg_core::Result<()> {
        std::thread::sleep(self.scan_delay);
        let n = self.rows();
        self.inner
            .scan_col(col, rows.start.min(n)..rows.end.min(n), cancel, f)
    }
}

fn csv() -> SaveFormat {
    SaveFormat::Csv {
        delimiter: b',',
        bom: false,
    }
}

fn num_rows(n: u64) -> Vec<Vec<Value>> {
    (0..n).map(|i| vec![Value::Number(i as f64)]).collect()
}

/// `IndexProgress` reaches 1.0 only once the sheet is done. A source can report all of its
/// bytes read (progress 1.0) before it finishes (vg-csv publishes the byte count before it
/// sets its done flag); hosts take 1.0 to mean loaded, so reporting it early made the app look
/// idle while edits that need the whole file (merging) were still refused, and the real end
/// of loading was never reported because the fraction did not change.
#[test]
fn index_progress_is_one_only_when_done() {
    let fractions = |evs: Vec<DocEvent>| -> Vec<f32> {
        evs.into_iter()
            .filter_map(|e| match e {
                DocEvent::IndexProgress { fraction, .. } => Some(fraction),
                _ => None,
            })
            .collect()
    };
    // `Loading` takes its progress from a MemTable (always 1/1) but is not done yet.
    let src = Loading::new(num_rows(100), 10, Duration::ZERO);
    assert_eq!(src.info().progress.fraction(), 1.0);
    assert!(!src.info().done);
    let mut doc = mock_from_table(src.clone(), noop());
    let before = fractions(doc.poll());
    assert!(
        !before.is_empty() && before.iter().all(|&f| f < 1.0),
        "{before:?}"
    );
    assert!(fractions(doc.poll()).is_empty());
    src.finish();
    assert_eq!(fractions(doc.poll()), vec![1.0]);
    assert!(fractions(doc.poll()).is_empty());
}

/// Review #2: a whole-sheet save of a file that is still indexing waits for all its rows
/// instead of writing only the rows indexed so far.
#[test]
fn save_waits_for_indexing_to_finish() {
    let dir = tempfile::tempdir().unwrap();
    let src = Loading::new(num_rows(1000), 10, Duration::ZERO);
    let mut doc = mock_from_table(src.clone(), noop());
    doc.set_cell(S0, 0, 0, "edited").unwrap();
    let out = dir.path().join("out.csv");
    let id = doc.save(&out, csv(), SaveScope::WholeSheet);
    std::thread::sleep(Duration::from_millis(100));
    assert!(doc
        .poll()
        .iter()
        .all(|e| !matches!(e, DocEvent::JobDone { .. })));
    src.finish();
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let text = std::fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    // Header row, then every row.
    assert_eq!(lines.len(), 1001);
    assert_eq!(lines[1], "edited");
    assert_eq!(lines[1000], "999");
    // A current-view export while loading is refused rather than truncated.
    let src = Loading::new(num_rows(100), 10, Duration::ZERO);
    let mut doc = mock_from_table(src, noop());
    let id = doc.save(&dir.path().join("v.csv"), csv(), SaveScope::CurrentView);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Failed(m) if m.contains("loading")));
}

/// Review #1: edits made while a save runs are kept (and the document stays dirty) instead
/// of being dropped when the saved file is re-opened.
#[test]
fn edits_during_a_save_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let src = Loading::new(num_rows(3), 3, Duration::ZERO);
    let mut doc = mock_from_table(src.clone(), noop());
    doc.set_cell(S0, 0, 0, "100").unwrap();
    let out = dir.path().join("out.csv");
    let id = doc.save(&out, csv(), SaveScope::WholeSheet);
    // The save waits for indexing, so this edit lands after its snapshot is taken... or
    // before; either way it must survive.
    doc.set_cell(S0, 1, 0, "200").unwrap();
    src.finish();
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(column(&doc, 0), vec!["100", "200", "2"]);
    assert!(doc.is_dirty());
    assert!(doc.undo());
    assert_eq!(column(&doc, 0), vec!["100", "1", "2"]);
    // Saving again with no concurrent edits re-targets the document and cleans it.
    assert!(doc.redo());
    let id = doc.save(&out, csv(), SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "A\n100\n200\n2\n");
    assert!(!doc.is_dirty());
    assert_eq!(doc.path(), Some(out.as_path()));
}

/// Review #3: exporting the current view does not replace the document with the subset.
#[test]
fn view_export_keeps_the_whole_document() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in.csv");
    std::fs::write(&src, "a\n1\n2\n3\n4\n5\n").unwrap();
    let mut doc = mock_open(&src, noop()).unwrap();
    doc.set_cell(S0, 4, 0, "50").unwrap();
    let id = doc.filter(S0, Pred::Cmp(0, CmpOp::Le, Value::Number(2.0)));
    wait_job(&mut doc, id);
    let view = dir.path().join("view.csv");
    let id = doc.save(&view, csv(), SaveScope::CurrentView);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(std::fs::read_to_string(&view).unwrap(), "a\n1\n2\n");
    assert_eq!(doc.path(), Some(src.as_path()));
    assert!(doc.is_dirty());
    doc.clear_view(S0);
    assert_eq!(column(&doc, 0), vec!["1", "2", "3", "4", "50"]);
    // Exporting a view over the open file itself is refused.
    let id = doc.filter(S0, Pred::Cmp(0, CmpOp::Le, Value::Number(2.0)));
    wait_job(&mut doc, id);
    let id = doc.save(&src, csv(), SaveScope::CurrentView);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Failed(_)));
    assert_eq!(std::fs::read_to_string(&src).unwrap(), "a\n1\n2\n3\n4\n5\n");
}

/// Review #4: when the open file cannot be replaced, the document keeps its data and edits.
/// A save over the open file that fails keeps the sheets added and deleted since, too.
#[test]
fn failed_replace_keeps_added_and_deleted_sheets() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("data.csv");
    std::fs::write(&src, "h\n1\n2\n").unwrap();
    let backend = Arc::new(crate::testkit::MockBackend::default());
    let set =
        |b: &std::sync::atomic::AtomicBool, v| b.store(v, std::sync::atomic::Ordering::Relaxed);
    let mut doc = crate::testkit::mock_open_with(backend.clone(), &src, noop()).unwrap();
    // The open file is a workbook from here on: a CSV is not saved over with other sheets.
    let src = dir.path().join("data.xlsx");
    let id = doc.save(&src, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let data = column(&doc, 0);
    set(&backend.release_first, true);
    set(&backend.replace_fails, true);
    let a = doc.add_sheet(None).unwrap();
    doc.set_cell(a, 0, 0, "7").unwrap();
    let b = doc.add_sheet(None).unwrap();
    doc.set_cell(b, 0, 0, "8").unwrap();
    doc.delete_sheet(a).unwrap();
    doc.set_active_sheet(S0);
    let id = doc.save(&src, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Failed(_)));
    assert_eq!(doc.tab_order(), [S0, b]);
    assert_eq!(doc.grid(b).edit_text(0, 0), "8");
    assert_eq!(column(&doc, 0), data);
    assert!(doc.undo());
    assert_eq!(doc.grid(a).edit_text(0, 0), "7");
    assert!(doc.redo());
    // A save that goes through leaves the deleted sheet out, and so does the document then.
    set(&backend.replace_fails, false);
    doc.set_active_sheet(S0);
    let id = doc.save(&src, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(doc.tab_order(), [S0, a]);
    assert_eq!(doc.sheets().len(), 2);
    assert_eq!(doc.take_sheet_map(), Some(vec![S0, b]));
}

/// The document goes back to the file it was opened from, which has no sheet for a duplicate.
#[test]
fn failed_replace_keeps_a_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("data.csv");
    std::fs::write(&csv, "h\n1\n2\n").unwrap();
    let backend = Arc::new(crate::testkit::MockBackend::default());
    let set =
        |b: &std::sync::atomic::AtomicBool, v| b.store(v, std::sync::atomic::Ordering::Relaxed);
    let mut doc = crate::testkit::mock_open_with(backend.clone(), &csv, noop()).unwrap();
    let src = dir.path().join("data.xlsx");
    let id = doc.save(&src, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    set(&backend.release_first, true);
    set(&backend.replace_fails, true);
    let blank = doc.add_sheet(None).unwrap();
    let a = doc.duplicate_sheet(S0).unwrap();
    doc.set_cell(a, 0, 0, "7").unwrap();
    let b = doc.duplicate_sheet(a).unwrap();
    let (was, copy) = (column(&doc, 0), doc.grid(b).edit_text(1, 0));
    assert!(!copy.is_empty());
    let id = doc.save(&src, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Failed(_)));
    assert_eq!(doc.tab_order(), [S0, a, b, blank]);
    assert_eq!(column(&doc, 0), was);
    for s in [a, b] {
        assert_eq!(doc.grid(s).edit_text(0, 0), "7");
        assert_eq!(doc.grid(s).edit_text(1, 0), copy);
    }
}

#[test]
fn failed_replace_keeps_the_document() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("data.csv");
    std::fs::write(&src, "h\n1\n2\n").unwrap();
    let backend = Arc::new(crate::testkit::MockBackend::default());
    backend
        .release_first
        .store(true, std::sync::atomic::Ordering::Relaxed);
    backend
        .replace_fails
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let mut doc = crate::testkit::mock_open_with(backend.clone(), &src, noop()).unwrap();
    doc.set_cell(S0, 0, 0, "9").unwrap();
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Number,
        }],
    );
    wait_job(&mut doc, id);
    let id = doc.save(&src, csv(), SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Failed(_)));
    assert_eq!(std::fs::read_to_string(&src).unwrap(), "h\n1\n2\n");
    assert!(!src.with_extension("csv.vgsave").exists());
    assert_eq!(column(&doc, 0), vec!["9", "2"]);
    assert!(doc.is_dirty());
    doc.clear_view(S0);
    assert_eq!(column(&doc, 0), vec!["9", "2"]);
    assert!(doc.undo());
    assert_eq!(column(&doc, 0), vec!["1", "2"]);
    // Once the file is free again the save goes through.
    assert!(doc.redo());
    backend
        .replace_fails
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let id = doc.save(&src, csv(), SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(std::fs::read_to_string(&src).unwrap(), "h\n9\n2\n");
    assert!(!doc.is_dirty());
}

/// Review #6: filling constants down is limited like every other per-cell operation.
#[test]
fn fill_down_of_constants_is_capped() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 0, 0, "5").unwrap();
    let r = doc.fill_down(
        S0,
        CellRange {
            r0: 0,
            c0: 0,
            r1: MAX_CELL_OP + 1,
            c1: 0,
        },
    );
    assert!(matches!(r, Err(DocError::Unsupported(_))));
    assert_eq!(text_at(&doc, 1, 0).0, "");
    // A formula column of the same size is a calculated block, not per-cell edits.
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    let r = doc.fill_down(
        S0,
        CellRange {
            r0: 0,
            c0: 1,
            r1: MAX_CELL_OP + 1,
            c1: 1,
        },
    );
    assert!(r.is_ok());
}

/// Review #7: jobs interrupted by a save that re-opens the file still report JobDone, and
/// a view job carries on over the new source under its id.
#[test]
fn jobs_interrupted_by_a_save_report_done() {
    let dir = tempfile::tempdir().unwrap();
    let src = Loading::new(num_rows(200_000), 200_000, Duration::from_millis(30));
    src.finish();
    let mut doc = mock_from_table(src, noop());
    doc.set_cell(S0, 0, 0, "-1").unwrap();
    let out = dir.path().join("out.csv");
    let save = doc.save(&out, csv(), SaveScope::WholeSheet);
    let stats = doc.column_stats(S0, 0);
    let view = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Number,
        }],
    );
    let mut results: HashMap<JobId, JobResult> = HashMap::new();
    pump(&mut doc, |e| {
        if let DocEvent::JobDone { id, result } = e {
            results.insert(*id, result.clone());
        }
        results.len() == 3
    });
    assert!(matches!(results[&save], JobResult::Saved(_)));
    assert!(matches!(
        results[&stats],
        JobResult::Stats(_) | JobResult::Cancelled
    ));
    assert!(matches!(results[&view], JobResult::ViewChanged));
    let top: f64 = text_at(&doc, 0, 0).0.parse().unwrap();
    assert_eq!(top, 199_999.0);
}

/// Review #9: a sort started while the file is loading is redone once all rows are known.
#[test]
fn views_started_while_loading_are_redone() {
    let src = Loading::new(num_rows(5000), 100, Duration::ZERO);
    let mut doc = mock_from_table(src.clone(), noop());
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Number,
        }],
    );
    wait_job(&mut doc, id);
    assert_eq!(text_at(&doc, 0, 0).0, "99");
    src.finish();
    pump(&mut doc, |e| matches!(e, DocEvent::JobDone { .. }));
    assert_eq!(doc.grid(S0).shape().rows, 5000);
    assert_eq!(text_at(&doc, 0, 0).0, "4999");
    assert_eq!(text_at(&doc, 4999, 0).0, "0");
}

/// Review #10: search hits on a sorted view arrive in view coordinates (the view's inverse
/// is built on a worker, not in poll()).
#[test]
fn search_hits_on_a_sorted_view() {
    let rows: Vec<Vec<Value>> = (0..50_000u64)
        .map(|i| vec![Value::Text(format!("v{}", i % 1000).into())])
        .collect();
    let mut doc = mock_from_table(table(rows), noop());
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: false,
            kind: SortKind::Text,
        }],
    );
    wait_job(&mut doc, id);
    let id = doc.search(
        S0,
        SearchQuery {
            needle: "v999".into(),
            case_sensitive: true,
            whole_cell: true,
            col: None,
        },
    );
    let mut hits = Vec::new();
    let evs = pump(
        &mut doc,
        |e| matches!(e, DocEvent::JobDone { id: i, .. } if *i == id),
    );
    for e in evs {
        if let DocEvent::SearchHits { hits: h, .. } = e {
            hits.extend(h);
        }
    }
    assert_eq!(hits.len(), 50);
    for h in hits {
        assert_eq!(text_at(&doc, h.row, 0).0, "v999");
    }
}

/// Where the source must be released before its file is replaced (Windows), a save over the
/// open file keeps the sorted view and reports JobDone for a view job it interrupted.
#[test]
fn released_save_keeps_views_and_reports_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("data.csv");
    let mut text = String::from("h\n");
    for i in 0..100_000 {
        text.push_str(&format!("{}\n", (i * 7919) % 100_000));
    }
    std::fs::write(&src, text).unwrap();
    let backend = Arc::new(crate::testkit::MockBackend::default());
    backend
        .release_first
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let mut doc = crate::testkit::mock_open_with(backend, &src, noop()).unwrap();
    let desc = vec![SortKey {
        col: 0,
        descending: true,
        kind: SortKind::Number,
    }];
    let id = doc.sort(S0, desc.clone());
    wait_job(&mut doc, id);
    doc.set_cell(S0, 0, 0, "1000000").unwrap();
    let save = doc.save(&src, csv(), SaveScope::WholeSheet);
    let view = doc.sort(S0, desc);
    let mut results: HashMap<JobId, JobResult> = HashMap::new();
    pump(&mut doc, |e| {
        if let DocEvent::JobDone { id, result } = e {
            results.insert(*id, result.clone());
        }
        results.contains_key(&save) && results.contains_key(&view)
    });
    assert!(matches!(results[&save], JobResult::Saved(_)));
    assert!(matches!(results[&view], JobResult::ViewChanged));
    assert!(!doc.is_dirty());
    assert_eq!(text_at(&doc, 0, 0).0, "1000000");
    // The edit replaced the former top value 99999.
    assert_eq!(text_at(&doc, 1, 0).0, "99998");
}

/// The whole-file copy fast path of a view export does not re-target the document either.
#[test]
fn view_export_fast_path_keeps_the_document() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in.csv");
    std::fs::write(&src, "a\n1\n2\n").unwrap();
    let mut doc = mock_open(&src, noop()).unwrap();
    let out = dir.path().join("copy.csv");
    let id = doc.save(&out, csv(), SaveScope::CurrentView);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(&src).unwrap());
    assert_eq!(doc.path(), Some(src.as_path()));
}

/// A spill computed while the source is still loading must not hide rows that arrive later:
/// it is clipped to the loaded rows, and once loading ends the blocking is re-checked.
#[test]
fn spill_over_a_loading_source_is_clipped_then_blocked_by_late_rows() {
    // Column B has data from row 13 on (the later rows).
    let rows: Vec<Vec<Value>> = (0..20)
        .map(|r| {
            vec![
                Value::Number(r as f64),
                if r >= 12 {
                    Value::Text("late".into())
                } else {
                    Value::Empty
                },
            ]
        })
        .collect();
    let src = Loading::new(rows, 10, Duration::ZERO);
    let (backend, notify) = (Arc::new(crate::backend::RealBackend::default()), noop());
    let opened = Opened {
        sheets: vec![(
            SheetMeta {
                name: "s".into(),
                hidden: false,
                very_hidden: false,
            },
            src.clone() as Arc<dyn TableSource>,
        )],
        styles: Arc::default(),
        props: Default::default(),
        names: Vec::new(),
        tables: Vec::new(),
        dropped: Vec::new(),
        kind: SourceKind::New,
        keep: None,
        xlsx: None,
    };
    let mut doc = Document::build(backend, notify, opened, (10, 2));
    doc.set_cell(S0, 0, 1, "=SEQUENCE(15)").unwrap();
    let wait = |doc: &Document| {
        let t = Instant::now();
        while doc.is_recalculating() {
            assert!(t.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    wait(&doc);
    let g = doc.grid(S0);
    let col = |n: u64| -> Vec<String> {
        let mut w = CellWindow::new(0..n, 1..2);
        g.fetch(0..n, 1..2, &mut w);
        (0..n)
            .map(|r| w.get(r, 1).map(|c| c.0.to_string()).unwrap_or_default())
            .collect()
    };
    // Only the loaded rows show a spill.
    assert_eq!(g.shape().rows, 10);
    assert_eq!(col(10)[9], "10");
    src.finish();
    let t = Instant::now();
    // Once loaded, the late data blocks the spill.
    loop {
        doc.poll();
        wait(&doc);
        if col(2)[0] == "#SPILL!" {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "{:?}", col(2));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(col(20)[1], "");
    assert_eq!(col(20)[12], "late");
    assert_eq!(g.shape().rows, 20);
}

/// A source that stopped loading short of its file (`done`, not `rows_exact`): waiting ends,
/// but a save refuses instead of dropping the missing rows.
#[test]
fn stopped_short_source_ends_loading_but_refuses_to_save() {
    let dir = tempfile::tempdir().unwrap();
    let src = Loading::new(num_rows(10), 5, Duration::ZERO);
    let mut doc = mock_from_table(src.clone(), noop());
    // A sort started while loading is redone once the source stops (finished_loading).
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Number,
        }],
    );
    wait_job(&mut doc, id);
    assert_eq!(text_at(&doc, 0, 0).0, "4");
    // Whole-sheet save started while loading waits for `done`, then refuses.
    let out = dir.path().join("out.csv");
    let save = doc.save(&out, csv(), SaveScope::WholeSheet);
    std::thread::sleep(Duration::from_millis(60));
    src.stop();
    let evs = pump(
        &mut doc,
        |e| matches!(e, DocEvent::JobDone { id, .. } if *id == save),
    );
    assert!(evs.iter().any(|e| matches!(e, DocEvent::RowsGrown(_))));
    let msg = evs
        .into_iter()
        .find_map(|e| match e {
            DocEvent::JobDone {
                id,
                result: JobResult::Failed(m),
            } if id == save => Some(m),
            _ => None,
        })
        .expect("the save fails");
    assert!(
        msg.contains("5 rows loaded; the file has more; saving will lose rows"),
        "{msg}"
    );
    assert!(!out.exists());
    // The view relaunches at the stop (finished_loading) and covers the 5 rows.
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Number,
        }],
    );
    wait_job(&mut doc, id);
    assert_eq!(doc.grid(S0).shape().rows, 5);
    // Direct refusals, nothing written either.
    for (name, scope) in [
        ("w.csv", SaveScope::WholeSheet),
        ("v.csv", SaveScope::CurrentView),
    ] {
        let p = dir.path().join(name);
        let id = doc.save(&p, csv(), scope);
        assert!(matches!(
            wait_job(&mut doc, id),
            JobResult::Failed(m) if m.contains("saving will lose rows")
        ));
        assert!(!p.exists());
    }
    // The truncation is listed for the user before saving.
    assert!(doc
        .dropped_on_save()
        .iter()
        .any(|m| m.contains("5 rows loaded; the file has more")));
    // After the user confirms, "save anyway" to another file writes the rows that loaded.
    let p = dir.path().join("anyway.csv");
    let id = doc.save_allowing_row_loss(&p, csv(), SaveScope::WholeSheet);
    assert!(
        matches!(wait_job(&mut doc, id), JobResult::Saved(_)),
        "save anyway"
    );
    let text = std::fs::read_to_string(&p).unwrap();
    let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        lines,
        ["A", "0", "1", "2", "3", "4"],
        "header + the 5 loaded rows"
    );
}

/// A dynamic-array anchor is written as an array formula over its spill extent; the other
/// spill cells carry values only.
/// The header cells of a table on a CSV stay the text they are; its other numbers are numbers.
#[test]
fn a_table_on_a_csv_keeps_its_header_text() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("t.csv");
    std::fs::write(&csv, "1,\"2,020\"\n2,\"3,000\"\n3,7\n").unwrap();
    let notify: Arc<dyn Notifier> = Arc::new(vg_core::NoopNotifier);
    let mut doc = Document::open(&csv, notify).unwrap();
    let col = |s: &str| vg_core::ListColumn {
        name: s.into(),
        ..Default::default()
    };
    doc.tables.push(vg_core::ListObject {
        name: "T".into(),
        sheet: S0,
        range: CellRange {
            r0: 0,
            c0: 0,
            r1: 2,
            c1: 1,
        },
        header_rows: 1,
        totals_rows: 0,
        columns: vec![col("1"), col("2,020")],
        auto_filter: true,
        filter: Default::default(),
        style: None,
        removed_columns: Vec::new(),
        dxfs: Default::default(),
    });
    let out = dir.path().join("t.xlsx");
    doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    // Saved, and showing the saved file.
    let t = Instant::now();
    while doc.kind != SourceKind::Xlsx || !doc.grid(S0).shape().rows_exact {
        assert!(t.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(2));
        doc.poll();
    }
    let names: Vec<&str> = doc.tables[0].columns.iter().map(|c| &*c.name).collect();
    assert_eq!(names, ["1", "2,020"]);
    let data = doc.shared.sheet(S0).unwrap().data();
    assert_eq!(data.value(0, 1), Value::Text("2,020".into()));
    assert_eq!(data.value(1, 1), Value::Number(3000.0));
    assert_eq!(data.value(2, 0), Value::Number(3.0));
}

#[test]
fn save_feed_marks_spill_anchors_as_dynamic_arrays() {
    use vg_core::{OutCell, SheetFeed};
    let rows: Vec<Vec<Value>> = (0..6).map(|r| vec![Value::Number(r as f64)]).collect();
    let src = MemTable::from_rows(None, rows);
    let (backend, notify) = (Arc::new(crate::backend::RealBackend::default()), noop());
    let opened = Opened {
        sheets: vec![(
            SheetMeta {
                name: "s".into(),
                hidden: false,
                very_hidden: false,
            },
            Arc::new(src) as Arc<dyn TableSource>,
        )],
        styles: Arc::default(),
        props: Default::default(),
        names: Vec::new(),
        tables: Vec::new(),
        dropped: Vec::new(),
        kind: SourceKind::New,
        keep: None,
        xlsx: None,
    };
    let mut doc = Document::build(backend.clone(), notify, opened, (10, 3));
    // B2 (row 1, col 1) = SEQUENCE(3): spills B2:B4; the source column A is untouched.
    doc.set_cell(S0, 1, 1, "=SEQUENCE(3)").unwrap();
    let t = Instant::now();
    while doc.is_recalculating() {
        assert!(t.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(2));
    }
    doc.poll();
    let sh = doc.shared.sheet(S0).unwrap();
    let data = sh.data();
    let feed = crate::feed::SaveFeed {
        name: "s".into(),
        state: Default::default(),
        sheet: S0,
        data,
        order: crate::feed::Order::All,
        blocks: Vec::new(),
        calc: None,
        provider: None,
        styles: None,
        backend: &*backend,
        with_header: false,
        values_for_tables: None,
        table_text: Default::default(),
        range_names: Default::default(),
        link_prune: None,
        ctx: vg_formula::ParseCtx {
            sheet: S0,
            sheet_names: vec!["s".into()],
        },
        numbers: None,
        file_refs: None,
    };
    let mut seen: Vec<(u64, u32, bool, Option<vg_core::ArrayFormula>)> = Vec::new();
    feed.for_each_row(&Cancel::new(), &mut |r, cells: &[OutCell<'_>]| {
        for (c, cell) in cells.iter().enumerate() {
            seen.push((r, c as u32, cell.formula.is_some(), cell.array));
        }
    })
    .unwrap();
    let arrays: Vec<_> = seen.iter().filter(|s| s.3.is_some()).collect();
    assert_eq!(arrays.len(), 1, "{seen:?}");
    assert_eq!(
        (arrays[0].0, arrays[0].1, arrays[0].2),
        (1, 1, true),
        "anchor B2 carries the formula"
    );
    assert_eq!(
        arrays[0].3,
        Some(vg_core::ArrayFormula {
            first_row: 1,
            first_col: 1,
            last_row: 3,
            last_col: 1,
            dynamic: true,
        })
    );
    // The rest of the spill: cached values, no formula, no array.
    for r in [2u64, 3] {
        let c = seen.iter().find(|s| (s.0, s.1) == (r, 1)).unwrap();
        assert!(!c.2 && c.3.is_none(), "{c:?}");
    }
}
