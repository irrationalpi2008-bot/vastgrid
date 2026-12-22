//! Find & Replace tests over the mock backend.
use super::*;
use crate::testkit::{mock_from_table, mock_open};
use proptest::prelude::*;
use std::borrow::Cow;
use vg_core::{
    CellFlags, CellWindow, CmpOp, GridModel, MemTable, NoopNotifier, Notifier, Pred, SortKey,
    SortKind, TableInfo,
};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn table(rows: Vec<Vec<Value>>) -> Arc<dyn TableSource> {
    let w = rows.iter().map(Vec::len).max().unwrap_or(0);
    Arc::new(MemTable::from_rows(
        Some((0..w).map(|c| format!("H{c}")).collect()),
        rows,
    ))
}

fn t(s: &str) -> Value {
    if s.is_empty() {
        Value::Empty
    } else {
        Value::Text(s.into())
    }
}

fn texts(rows: &[&[&str]]) -> Arc<dyn TableSource> {
    table(
        rows.iter()
            .map(|r| r.iter().map(|s| t(s)).collect())
            .collect(),
    )
}

fn q(text: &str) -> FindQuery {
    FindQuery::new(text, FindScope::Sheet(S0))
}

/// Polls until job `id` is done; returns its result and the SearchHits it streamed.
fn run(doc: &mut Document, id: JobId) -> (JobResult, Vec<CellRef>) {
    let start = Instant::now();
    let mut hits = Vec::new();
    loop {
        for e in doc.poll() {
            match e {
                DocEvent::SearchHits { id: i, hits: h } if i == id => hits.extend(h),
                DocEvent::JobDone { id: i, result } if i == id => return (result, hits),
                _ => {}
            }
        }
        assert!(start.elapsed() < Duration::from_secs(60), "job timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// find_all; checks the events agree with find_hits and returns (view row, col) pairs.
fn find(doc: &mut Document, q: FindQuery) -> Vec<(u64, Col)> {
    let id = doc.find_all(q);
    let (r, streamed) = run(doc, id);
    assert!(matches!(r, JobResult::ViewChanged), "{r:?}");
    let hits = doc.find_hits(id, 0);
    let as_refs: Vec<CellRef> = hits
        .iter()
        .map(|h| CellRef {
            row: h.row,
            col: h.col,
        })
        .collect();
    assert_eq!(streamed, as_refs);
    let st = doc.find_status(id).expect("status");
    assert!(st.finished && st.hits == hits.len());
    hits.iter().map(|h| (h.row, h.col)).collect()
}

fn next(doc: &mut Document, q: FindQuery, from: (SheetId, u64, Col), fwd: bool) -> Option<FindHit> {
    let id = doc.find_next(q, from, fwd);
    let (r, streamed) = run(doc, id);
    assert!(matches!(r, JobResult::ViewChanged), "{r:?}");
    let hits = doc.find_hits(id, 0);
    assert!(hits.len() <= 1 && streamed.len() == hits.len());
    hits.first().copied()
}

fn at(row: u64, col: Col) -> Option<FindHit> {
    Some(FindHit {
        sheet: S0,
        row,
        col,
    })
}

fn wait_view(doc: &mut Document, id: JobId) {
    assert!(matches!(run(doc, id).0, JobResult::ViewChanged));
}

fn cell_text(g: &Arc<dyn GridModel>, row: u64, col: Col) -> (String, CellFlags) {
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col)
        .map(|(s, c)| (s.to_string(), c.flags))
        .unwrap_or_default()
}

/// Formula-bar text of every cell of the sheet.
fn snapshot(doc: &Document) -> Vec<Vec<String>> {
    let g = doc.grid(S0);
    let s = g.shape();
    (0..s.rows)
        .map(|r| (0..s.cols).map(|c| g.edit_text(r, c)).collect())
        .collect()
}

#[test]
fn values_and_formulas() {
    let src = table(vec![
        vec![Value::Number(1.0), t("apple")],
        vec![Value::Number(2.0), t("Banana")],
        vec![Value::Number(3.0), t("cherry pie")],
    ]);
    let mut doc = mock_from_table(src, noop());
    doc.set_numfmt(
        S0,
        CellRange::new(CellRef { row: 0, col: 0 }, CellRef { row: 2, col: 0 }),
        "0.00",
    )
    .unwrap();
    doc.set_cell(S0, 0, 2, "=A1+10").unwrap();
    // Values: formatted numbers and computed results.
    assert_eq!(find(&mut doc, q("1.00")), vec![(0, 0)]);
    assert_eq!(find(&mut doc, q("11")), vec![(0, 2)]);
    assert!(find(&mut doc, q("A1")).is_empty());
    // Formulas: input text.
    let fq = |s: &str| FindQuery {
        look_in: LookIn::Formulas,
        ..q(s)
    };
    assert!(find(&mut doc, fq("1.00")).is_empty());
    assert_eq!(find(&mut doc, fq("1")), vec![(0, 0), (0, 2)]);
    assert_eq!(find(&mut doc, fq("=a1+")), vec![(0, 2)]);
    // Case and entire cell.
    assert_eq!(find(&mut doc, q("banana")), vec![(1, 1)]);
    let case = FindQuery {
        match_case: true,
        ..q("banana")
    };
    assert!(find(&mut doc, case).is_empty());
    let whole = |s: &str| FindQuery {
        entire_cell: true,
        ..q(s)
    };
    assert!(find(&mut doc, whole("cherry")).is_empty());
    assert_eq!(find(&mut doc, whole("cherry*")), vec![(2, 1)]);
    assert_eq!(find(&mut doc, whole("?pple")), vec![(0, 1)]);
    // Empty pattern finds nothing.
    assert!(find(&mut doc, q("")).is_empty());
}

#[test]
fn sorted_and_filtered_views_report_view_rows() {
    let rows = (0..10)
        .map(|i| vec![Value::Number(i as f64), t(&format!("x{i}"))])
        .collect();
    let mut doc = mock_from_table(table(rows), noop());
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Auto,
        }],
    );
    wait_view(&mut doc, id);
    let all: Vec<(u64, Col)> = (0..10).map(|v| (v, 1)).collect();
    assert_eq!(find(&mut doc, q("x")), all);
    assert_eq!(find(&mut doc, q("x1")), vec![(8, 1)]);
    // Within a selection of the sorted view.
    let sel = FindQuery {
        within: Some(CellRange::new(
            CellRef { row: 2, col: 0 },
            CellRef { row: 4, col: 1 },
        )),
        ..q("x")
    };
    assert_eq!(find(&mut doc, sel), vec![(2, 1), (3, 1), (4, 1)]);
    assert_eq!(next(&mut doc, q("x1"), (S0, 0, 0), true), at(8, 1));
    // Filter (the sort stays): only rows in the view.
    doc.clear_view(S0);
    let id = doc.filter(S0, Pred::Cmp(0, CmpOp::Lt, Value::Number(5.0)));
    wait_view(&mut doc, id);
    assert!(find(&mut doc, q("x7")).is_empty());
    assert_eq!(find(&mut doc, q("x3")), vec![(3, 1)]);
    assert_eq!(find(&mut doc, q("x")).len(), 5);
}

#[test]
fn by_columns_and_within() {
    let mut doc = mock_from_table(
        texts(&[&["a", "a", "a"], &["a", "b", "a"], &["a", "a", "a"]]),
        noop(),
    );
    let rows = find(&mut doc, q("a"));
    assert_eq!(rows[..4], [(0, 0), (0, 1), (0, 2), (1, 0)]);
    let cols = find(
        &mut doc,
        FindQuery {
            by_columns: true,
            ..q("a")
        },
    );
    assert_eq!(cols[..4], [(0, 0), (1, 0), (2, 0), (0, 1)]);
    let sel = FindQuery {
        within: Some(CellRange::new(
            CellRef { row: 1, col: 1 },
            CellRef { row: 2, col: 2 },
        )),
        ..q("a")
    };
    assert_eq!(find(&mut doc, sel), vec![(1, 2), (2, 1), (2, 2)]);
}

#[test]
fn find_next_wraps_like_excel() {
    let mut doc = mock_from_table(texts(&[&["a"], &["b"], &["a"], &["c"], &["a"]]), noop());
    assert_eq!(next(&mut doc, q("a"), (S0, 0, 0), true), at(2, 0));
    assert_eq!(next(&mut doc, q("a"), (S0, 2, 0), true), at(4, 0));
    assert_eq!(next(&mut doc, q("a"), (S0, 4, 0), true), at(0, 0));
    assert_eq!(next(&mut doc, q("a"), (S0, 0, 0), false), at(4, 0));
    assert_eq!(next(&mut doc, q("a"), (S0, 3, 0), false), at(2, 0));
    // The only match is found again from itself.
    assert_eq!(next(&mut doc, q("c"), (S0, 3, 0), true), at(3, 0));
    assert_eq!(next(&mut doc, q("c"), (S0, 3, 0), false), at(3, 0));
    assert_eq!(next(&mut doc, q("zz"), (S0, 0, 0), true), None);
    // Starting from a cell to the right of a row continues with the next row.
    assert_eq!(next(&mut doc, q("a"), (S0, 2, 5), true), at(4, 0));

    let mut doc = mock_from_table(texts(&[&["a", "a"], &["b", "a"]]), noop());
    assert_eq!(next(&mut doc, q("a"), (S0, 1, 0), true), at(1, 1));
    let by_col = FindQuery {
        by_columns: true,
        ..q("a")
    };
    assert_eq!(next(&mut doc, by_col.clone(), (S0, 1, 0), true), at(0, 1));
    assert_eq!(next(&mut doc, by_col, (S0, 0, 1), false), at(0, 0));
}

fn workbook() -> (tempfile::TempDir, Document) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("book.xlsx");
    std::fs::write(
        &p,
        "VGMOCKXLSX\n#sheet A\nt:x\tt:y\n#sheet B\nt:y\n#sheet C\nn:5\tt:x\n",
    )
    .unwrap();
    let doc = mock_open(&p, noop()).unwrap();
    (dir, doc)
}

#[test]
fn workbook_scope() {
    let (_dir, mut doc) = workbook();
    let wq = |s: &str| FindQuery::new(s, FindScope::Workbook);
    let id = doc.find_all(wq("x"));
    let (_, streamed) = run(&mut doc, id);
    let hits = doc.find_hits(id, 0);
    let s = |i| SheetId(i);
    assert_eq!(
        hits,
        vec![
            FindHit {
                sheet: s(0),
                row: 0,
                col: 0
            },
            FindHit {
                sheet: s(2),
                row: 0,
                col: 1
            }
        ]
    );
    assert_eq!(streamed.len(), 2);
    assert_eq!(doc.find_hits(id, 1), hits[1..]);
    let y = |sheet, row, col| {
        Some(FindHit {
            sheet: s(sheet),
            row,
            col,
        })
    };
    // Forward from B wraps through C (no y) to A.
    assert_eq!(next(&mut doc, wq("y"), (s(1), 0, 0), true), y(0, 0, 1));
    assert_eq!(next(&mut doc, wq("y"), (s(0), 0, 1), true), y(1, 0, 0));
    // Backward from A wraps to the last sheet with a match.
    assert_eq!(next(&mut doc, wq("y"), (s(0), 0, 0), false), y(1, 0, 0));
    assert_eq!(next(&mut doc, wq("5"), (s(0), 0, 0), true), y(2, 0, 0));
    // Sheet scope stays on its sheet; `within` is ignored in Workbook scope.
    let sheet_c = FindQuery::new("x", FindScope::Sheet(s(2)));
    assert_eq!(next(&mut doc, sheet_c, (s(0), 0, 0), true), y(2, 0, 1));
    let wide = FindQuery {
        within: Some(CellRange::new(
            CellRef { row: 0, col: 1 },
            CellRef { row: 0, col: 1 },
        )),
        ..wq("x")
    };
    let id = doc.find_all(wide);
    run(&mut doc, id);
    assert_eq!(doc.find_hits(id, 0).len(), 2);
    // Unknown sheet: the job fails.
    let id = doc.find_all(FindQuery::new("x", FindScope::Sheet(s(9))));
    assert!(matches!(run(&mut doc, id).0, JobResult::Failed(_)));
    assert!(doc.find_hits(JobId(9999), 0).is_empty());
    assert!(doc.find_status(JobId(9999)).is_none());
}

/// A source still being indexed: only `visible` rows exist until `finish()`.
struct Growing {
    inner: MemTable,
    visible: AtomicU64,
    exact: AtomicBool,
}

impl Growing {
    fn new(rows: Vec<Vec<Value>>, visible: u64) -> Arc<Growing> {
        Arc::new(Growing {
            inner: MemTable::from_rows(None, rows),
            visible: visible.into(),
            exact: false.into(),
        })
    }
    fn grow(&self, n: u64) {
        self.visible.store(n, Ordering::SeqCst);
    }
    fn finish(&self) {
        self.grow(self.inner.info().rows);
        self.exact.store(true, Ordering::SeqCst);
    }
    fn rows(&self) -> u64 {
        self.visible.load(Ordering::SeqCst)
    }
}

impl TableSource for Growing {
    fn info(&self) -> TableInfo {
        let mut i = self.inner.info();
        i.rows = self.rows();
        i.rows_exact = self.exact.load(Ordering::SeqCst);
        i.done = i.rows_exact;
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
        let n = self.rows();
        self.inner
            .scan_col(col, rows.start.min(n)..rows.end.min(n), cancel, f)
    }
}

fn wait_hits(doc: &mut Document, id: JobId, n: usize) {
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                assert!(i != id, "job finished early: {result:?}");
            }
        }
        if doc.find_status(id).unwrap().hits >= n {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "hits never arrived"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn growing_source_is_searched_until_fully_indexed() {
    let rows: Vec<Vec<Value>> = (0..1000).map(|i| vec![t(&format!("r{i}"))]).collect();
    let want = |n: u64| -> Vec<FindHit> {
        (0..n)
            .filter(|i| format!("r{i}").contains('9'))
            .map(|i| FindHit {
                sheet: S0,
                row: i,
                col: 0,
            })
            .collect()
    };
    let src = Growing::new(rows, 100);
    let mut doc = mock_from_table(src.clone(), noop());
    let id = doc.find_all(q("9"));
    wait_hits(&mut doc, id, want(100).len());
    std::thread::sleep(Duration::from_millis(50));
    wait_hits(&mut doc, id, want(100).len());
    assert_eq!(doc.find_hits(id, 0), want(100));
    src.grow(600);
    wait_hits(&mut doc, id, want(600).len());
    // find_next for a row that does not exist yet waits for it.
    let nid = doc.find_next(q("r777"), (S0, 0, 0), true);
    std::thread::sleep(Duration::from_millis(50));
    assert!(doc.find_hits(nid, 0).is_empty());
    src.finish();
    let (r, _) = run(&mut doc, nid);
    assert!(matches!(r, JobResult::ViewChanged));
    assert_eq!(
        doc.find_hits(nid, 0),
        at(777, 0).into_iter().collect::<Vec<_>>()
    );
    // The superseded find_all was cancelled; a new one sees every row.
    assert!(matches!(
        doc.find_status(id).unwrap().result,
        Some(JobResult::Cancelled)
    ));
    let all = find(&mut doc, q("9"));
    assert_eq!(all.len(), want(1000).len());
}

#[test]
fn cancel_and_supersede() {
    let rows: Vec<Vec<Value>> = (0..100).map(|i| vec![t(&format!("r{i}"))]).collect();
    let src = Growing::new(rows, 50);
    let mut doc = mock_from_table(src.clone(), noop());
    // Never finishes on its own (the file never finishes loading).
    let id = doc.find_all(q("r"));
    wait_hits(&mut doc, id, 50);
    doc.cancel(id);
    assert!(matches!(run(&mut doc, id).0, JobResult::Cancelled));
    let st = doc.find_status(id).unwrap();
    assert!(st.finished && matches!(st.result, Some(JobResult::Cancelled)));
    let a = doc.find_all(q("r1"));
    let b = doc.find_all(q("r2"));
    assert!(matches!(run(&mut doc, a).0, JobResult::Cancelled));
    src.finish();
    assert!(matches!(run(&mut doc, b).0, JobResult::ViewChanged));
    // A replace-all scan can be cancelled too and changes nothing.
    let src = Growing::new((0..10).map(|i| vec![t(&format!("r{i}"))]).collect(), 5);
    let mut doc = mock_from_table(src.clone(), noop());
    let id = doc.replace_all(q("r"), "s");
    std::thread::sleep(Duration::from_millis(20));
    doc.cancel(id);
    assert!(matches!(run(&mut doc, id).0, JobResult::Cancelled));
    src.finish();
    assert!(!doc.is_dirty());
}

#[test]
fn replace_all_is_one_undo_step() {
    let src = table(vec![
        vec![t("banana"), Value::Number(10.0), t("x")],
        vec![t("Apple"), Value::Number(11.0), t("")],
        vec![t("cherry"), t("a1"), t("aaa")],
    ]);
    let mut doc = mock_from_table(src, noop());
    doc.set_cell(S0, 1, 2, "=B1+1").unwrap();
    let before = snapshot(&doc);
    let id = doc.replace_all(q("A"), "o");
    assert!(matches!(run(&mut doc, id).0, JobResult::ViewChanged));
    let st = doc.find_status(id).unwrap();
    assert_eq!((st.replaced, st.skipped), (4, 0));
    let after = snapshot(&doc);
    assert_eq!(after[0][0], "bonono");
    assert_eq!(after[1][0], "opple");
    assert_eq!(after[2][1], "o1");
    assert_eq!(after[2][2], "ooo");
    assert_eq!(after[1][2], "=B1+1");
    // Numbers re-parse; formulas stay formulas.
    let id = doc.replace_all(q("1"), "2");
    run(&mut doc, id);
    let g = doc.grid(S0);
    assert_eq!(g.edit_text(0, 1), "20");
    assert!(cell_text(&g, 0, 1).1.contains(CellFlags::NUMBER));
    assert_eq!(g.edit_text(1, 2), "=B2+2");
    assert_eq!(doc.find_status(id).unwrap().replaced, 4);
    // Undo twice restores exactly; redo replays.
    assert!(doc.undo());
    assert_eq!(snapshot(&doc), after);
    assert!(doc.undo());
    assert_eq!(snapshot(&doc), before);
    assert!(doc.undo());
    assert!(!doc.is_dirty());
    assert!(doc.redo() && doc.redo());
    assert_eq!(snapshot(&doc), after);
    // No match: nothing recorded.
    let id = doc.replace_all(q("zzz"), "y");
    run(&mut doc, id);
    assert_eq!(doc.find_status(id).unwrap().replaced, 0);
    assert!(doc.undo());
    assert_eq!(snapshot(&doc)[1][2], "=B1+1");
}

#[test]
fn replace_keeps_the_document_valid() {
    let src = table(vec![vec![Value::Number(1.0), t("x")]]);
    let mut doc = mock_from_table(src, noop());
    doc.set_cell(S0, 0, 1, "=A1+1").unwrap();
    // "=A1+" is not a formula: skipped, cell untouched.
    let id = doc.replace_all(q("+1"), "+");
    run(&mut doc, id);
    let st = doc.find_status(id).unwrap();
    assert_eq!((st.replaced, st.skipped), (0, 1));
    assert_eq!(doc.grid(S0).edit_text(0, 1), "=A1+1");
    assert!(matches!(
        doc.replace_one(&q("+1"), "+", (S0, 0, 1)),
        Err(DocError::Parse(_))
    ));
    assert_eq!(doc.grid(S0).edit_text(0, 1), "=A1+1");
    // replace_one: no match, then a match, one undo step each.
    assert!(!doc.replace_one(&q("zz"), "y", (S0, 0, 1)).unwrap());
    assert!(doc.replace_one(&q("a1"), "A1*3", (S0, 0, 1)).unwrap());
    assert_eq!(doc.grid(S0).edit_text(0, 1), "=A1*3+1");
    // Replacing the whole content with "" clears the cell.
    let whole = FindQuery {
        entire_cell: true,
        ..q("1")
    };
    assert!(doc.replace_one(&whole, "", (S0, 0, 0)).unwrap());
    assert_eq!(doc.grid(S0).edit_text(0, 0), "");
    assert!(doc.undo() && doc.undo());
    assert_eq!(doc.grid(S0).edit_text(0, 1), "=A1+1");
    assert_eq!(doc.grid(S0).edit_text(0, 0), "1");
    // Cells edited after the scan are re-checked: the user's edit wins.
    let id = doc.replace_all(q("A1"), "B1");
    doc.set_cell(S0, 0, 1, "kept").unwrap();
    run(&mut doc, id);
    assert_eq!(doc.grid(S0).edit_text(0, 1), "kept");
}

#[test]
fn formula_blocks() {
    let n = crate::BLOCK_MIN_ROWS + 5;
    let rows = (0..n).map(|i| vec![Value::Number(i as f64)]).collect();
    let mut doc = mock_from_table(table(rows), noop());
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.fill_down(
        S0,
        CellRange::new(CellRef { row: 0, col: 1 }, CellRef { row: n - 1, col: 1 }),
    )
    .unwrap();
    let fq = FindQuery {
        look_in: LookIn::Formulas,
        entire_cell: true,
        ..q("=a5001*2")
    };
    assert_eq!(find(&mut doc, fq), vec![(5000, 1)]);
    let vq = FindQuery {
        entire_cell: true,
        ..q("10000")
    };
    assert_eq!(find(&mut doc, vq), vec![(5000, 1), (10000, 0)]);
    // Replace: block cells are virtual and skipped; the real formula cell is replaced.
    let id = doc.replace_all(q("A"), "B");
    run(&mut doc, id);
    let st = doc.find_status(id).unwrap();
    assert_eq!((st.replaced, st.skipped), (1, n - 1));
    assert_eq!(doc.grid(S0).edit_text(0, 1), "=B1*2");
    assert!(matches!(
        doc.replace_one(&q("A"), "B", (S0, 5, 1)),
        Err(DocError::Unsupported(_))
    ));
}

// ---------------------------------------------------------------- proptest vs a naive scan

#[derive(Clone, Debug)]
enum ViewOp {
    None,
    Sort(bool),
    Filter,
}

fn cell_strategy() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Empty),
        Just(t("ab")),
        Just(t("Ba")),
        Just(t("a?b")),
        Just(Value::Number(1.0)),
        Just(Value::Number(10.0)),
        Just(Value::Number(2.5)),
        Just(Value::Bool(true)),
    ]
}

fn input_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        Just("bab".to_string()),
        Just("12".to_string()),
        Just("=A1+1".to_string()),
        Just("=1+B2".to_string()),
        Just("aB1".to_string()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn find_all_matches_a_naive_scan(
        rows in prop::collection::vec(prop::collection::vec(cell_strategy(), 3), 1..10),
        edits in prop::collection::vec((0u64..11, 0u32..4, input_strategy()), 0..6),
        view in prop_oneof![Just(ViewOp::None), any::<bool>().prop_map(ViewOp::Sort), Just(ViewOp::Filter)],
        pat in "[ab1~?*]{1,3}",
        formulas in any::<bool>(),
        case in any::<bool>(),
        entire in any::<bool>(),
        by_columns in any::<bool>(),
    ) {
        let mut doc = mock_from_table(table(rows), noop());
        for (r, c, input) in &edits {
            let _ = doc.set_cell(S0, *r, *c, input);
        }
        match view {
            ViewOp::None => {}
            ViewOp::Sort(desc) => {
                let id = doc.sort(S0, vec![SortKey { col: 0, descending: desc, kind: SortKind::Auto }]);
                wait_view(&mut doc, id);
            }
            ViewOp::Filter => {
                let id = doc.filter(S0, Pred::Cmp(1, CmpOp::Ne, Value::Empty));
                wait_view(&mut doc, id);
            }
        }
        let query = FindQuery {
            text: pat.clone(),
            match_case: case,
            entire_cell: entire,
            look_in: if formulas { LookIn::Formulas } else { LookIn::Values },
            scope: FindScope::Sheet(S0),
            within: None,
            by_columns,
        };
        let got = find(&mut doc, query.clone());
        // Naive: every cell of the view through the grid model.
        let p = query.pattern();
        let g = doc.grid(S0);
        let shape = g.shape();
        let mut want = Vec::new();
        for r in 0..shape.rows {
            for c in 0..shape.cols {
                let text = if formulas { g.edit_text(r, c) } else { cell_text(&g, r, c).0 };
                if p.is_match(&text) {
                    want.push((r, c));
                }
            }
        }
        if by_columns {
            want.sort_by_key(|&(r, c)| (c, r));
        }
        prop_assert_eq!(&got, &want);
        // find_next from the top agrees with the first hit (wrapping to it when needed).
        if let Some(&(r, c)) = want.first() {
            let from = if by_columns { (S0, shape.rows, shape.cols) } else { (S0, shape.rows, 0) };
            prop_assert_eq!(next(&mut doc, query, from, true), at(r, c));
        }
    }

    #[test]
    fn replace_all_then_undo_restores_exactly(
        rows in prop::collection::vec(prop::collection::vec(cell_strategy(), 3), 1..8),
        edits in prop::collection::vec((0u64..8, 0u32..3, input_strategy()), 0..5),
        pat in "[ab1?*]{1,2}",
        with in "[xb1=]{0,2}",
        entire in any::<bool>(),
    ) {
        let mut doc = mock_from_table(table(rows), noop());
        for (r, c, input) in &edits {
            let _ = doc.set_cell(S0, *r, *c, input);
        }
        let before = snapshot(&doc);
        let undo_depth = doc.undo.len();
        let q = FindQuery { entire_cell: entire, ..q(&pat) };
        let id = doc.replace_all(q, &with);
        run(&mut doc, id);
        let st = doc.find_status(id).unwrap();
        prop_assert!(doc.undo.len() <= undo_depth + 1);
        if st.replaced > 0 {
            prop_assert_eq!(doc.undo.len(), undo_depth + 1);
            prop_assert!(doc.undo());
        }
        prop_assert_eq!(snapshot(&doc), before);
    }
}

// ---------------------------------------------------------------- review fixes

/// Counts source reads made on one thread (the test's "UI" thread).
struct Counting {
    inner: MemTable,
    ui: std::thread::ThreadId,
    reads: AtomicU64,
}

impl Counting {
    fn note(&self) {
        if std::thread::current().id() == self.ui {
            self.reads.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl TableSource for Counting {
    fn info(&self) -> TableInfo {
        self.inner.info()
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
        self.note();
        self.inner.read(rows, cols, f)
    }
    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> vg_core::Result<()> {
        self.note();
        self.inner.scan_col(col, rows, cancel, f)
    }
}

#[test]
fn replace_all_apply_reads_no_source_cells_on_the_ui_thread() {
    let rows: Vec<Vec<Value>> = (0..200)
        .map(|i| vec![t(&format!("ab{i}")), t(&format!("x{i}"))])
        .collect();
    let src = Arc::new(Counting {
        inner: MemTable::from_rows(None, rows),
        ui: std::thread::current().id(),
        reads: AtomicU64::new(0),
    });
    let mut doc = mock_from_table(src.clone(), noop());
    for r in 0..20 {
        doc.set_cell(S0, r, 0, "abx").unwrap();
    }
    let before = snapshot(&doc);
    src.reads.store(0, Ordering::SeqCst);
    // Empty results need "is the source cell empty?" (a source read in make_edit); numbers
    // need entry parsing. Both must happen in the background scan.
    let id = doc.replace_all(
        FindQuery {
            entire_cell: true,
            ..q("ab*")
        },
        "",
    );
    assert!(matches!(run(&mut doc, id).0, JobResult::ViewChanged));
    assert_eq!(doc.find_status(id).unwrap().replaced, 200);
    let id2 = doc.replace_all(
        FindQuery {
            entire_cell: true,
            ..q("x5")
        },
        "50%",
    );
    run(&mut doc, id2);
    assert_eq!(
        src.reads.load(Ordering::SeqCst),
        0,
        "source read on the UI thread"
    );
    let g = doc.grid(S0);
    assert_eq!(g.edit_text(0, 0), "");
    assert_eq!(g.edit_text(150, 0), "");
    assert_eq!(cell_text(&g, 0, 0).0, "");
    assert_eq!(cell_text(&g, 5, 1).0, "50%");
    assert!(doc.undo() && doc.undo());
    assert_eq!(snapshot(&doc), before);
}

#[test]
fn old_and_superseded_jobs_free_their_hits() {
    let rows: Vec<Vec<Value>> = (0..100).map(|_| vec![t("a")]).collect();
    let mut doc = mock_from_table(table(rows), noop());
    let ids: Vec<JobId> = (0..3)
        .map(|_| {
            let id = doc.find_all(q("a"));
            run(&mut doc, id);
            id
        })
        .collect();
    // Only the newest two keep their lists; every job keeps its count.
    assert!(doc.find_hits(ids[0], 0).is_empty());
    assert_eq!(doc.find_hits(ids[1], 0).len(), 100);
    assert_eq!(doc.find_hits(ids[2], 0).len(), 100);
    for id in &ids {
        assert_eq!(doc.find_status(*id).unwrap().hits, 100);
    }
    // A superseded running job frees its list at once.
    let src = Growing::new((0..100).map(|i| vec![t(&format!("r{i}"))]).collect(), 60);
    let mut doc = mock_from_table(src.clone(), noop());
    let a = doc.find_all(q("r"));
    wait_hits(&mut doc, a, 60);
    let b = doc.find_all(q("r"));
    assert!(matches!(run(&mut doc, a).0, JobResult::Cancelled));
    assert!(doc.find_hits(a, 0).is_empty());
    assert_eq!(doc.find_status(a).unwrap().hits, 60);
    src.finish();
    assert!(matches!(run(&mut doc, b).0, JobResult::ViewChanged));
    assert_eq!(doc.find_hits(b, 0).len(), 100);
}

#[test]
fn block_evaluation_leaves_the_engine_lock_free_between_batches() {
    let n = 60_000u64;
    let rows = (0..n).map(|i| vec![Value::Number(i as f64)]).collect();
    let mut doc = mock_from_table(table(rows), noop());
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.fill_down(
        S0,
        CellRange::new(CellRef { row: 0, col: 1 }, CellRef { row: n - 1, col: 1 }),
    )
    .unwrap();
    // No match: every block cell gets evaluated.
    let id = doc.find_all(q("zzz"));
    let (mut tries, mut got) = (0u32, 0u32);
    let start = Instant::now();
    loop {
        let done = doc
            .poll()
            .iter()
            .any(|e| matches!(e, DocEvent::JobDone { id: i, .. } if *i == id));
        if done {
            break;
        }
        tries += 1;
        if doc.shared.calc.try_lock().is_ok() {
            got += 1;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "job timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(tries >= 10, "job too short to measure ({tries} tries)");
    // Measured: about 65% with the pause between batches, about 25% without it. The bound
    // leaves room for scheduler noise on shared CI runners.
    assert!(
        got * 20 >= tries * 7,
        "grid try_lock starved: {got} of {tries} attempts got the engine lock"
    );
}
