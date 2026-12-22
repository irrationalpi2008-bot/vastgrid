//! Fill tests over the mock backend.
use super::*;
use crate::testkit::{mock_document, mock_from_table, shift};
use proptest::prelude::*;
use std::time::{Duration, Instant};
use vg_core::{CellWindow, CmpOp, MemTable, NoopNotifier, Notifier, Pred, TableSource};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn rng(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

fn text_at(doc: &Document, row: u64, col: Col) -> String {
    let g = doc.grid(S0);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
}

fn edit(doc: &Document, row: u64, col: Col) -> String {
    doc.grid(S0).edit_text(row, col)
}

fn col_edits(doc: &Document, col: Col, rows: std::ops::Range<u64>) -> Vec<String> {
    rows.map(|r| edit(doc, r, col)).collect()
}

type Snapshot = (
    Vec<((Row, Col), CellEdit)>,
    Vec<((Row, Col), Arc<str>)>,
    u64,
);

fn snapshot(doc: &Document) -> Snapshot {
    let sh = doc.shared.sheet(S0).unwrap();
    let st = sh.state.read().unwrap();
    let o = &st.data.overlay;
    // Cached results of formula cells are written back by the recalc worker at any time.
    let mut cells: Vec<_> = o
        .cells
        .iter()
        .map(|(k, v)| {
            let mut v = v.clone();
            if v.formula {
                v.value = Value::Empty;
            }
            (*k, v)
        })
        .collect();
    cells.sort_by_key(|x| x.0);
    let mut fmt: Vec<_> = o.fmt.iter().map(|(k, v)| (*k, v.clone())).collect();
    fmt.sort_by_key(|x| x.0);
    (cells, fmt, o.appended)
}

fn wait_job(doc: &mut Document, id: crate::JobId) {
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let crate::DocEvent::JobDone { id: i, .. } = e {
                if i == id {
                    return;
                }
            }
        }
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn fill_right_copies_first_column_with_shifted_formulas_as_one_step() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 0, 0, "7").unwrap();
    doc.set_cell(S0, 1, 0, "=A1*2").unwrap();
    doc.set_numfmt(S0, rng(0, 0, 0, 0), "0.00").unwrap();
    let before = snapshot(&doc);
    doc.fill_right(S0, rng(0, 0, 1, 2)).unwrap();
    assert_eq!(edit(&doc, 0, 2), "7");
    assert_eq!(text_at(&doc, 0, 2), "7.00");
    assert_eq!(edit(&doc, 1, 1), "=B1*2");
    assert_eq!(edit(&doc, 1, 2), "=C1*2");
    let after = snapshot(&doc);
    assert!(doc.undo());
    assert_eq!(snapshot(&doc), before);
    assert!(doc.redo());
    assert_eq!(snapshot(&doc), after);
    // A one-column range copies the column to its left (Ctrl+R on one column).
    doc.fill_right(S0, rng(0, 3, 0, 3)).unwrap();
    assert_eq!(edit(&doc, 0, 3), "7");
}

#[test]
fn fill_copy_up_left_and_single_row_down() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 5, 3, "=D7+1").unwrap();
    doc.fill_copy(S0, rng(3, 3, 5, 3), FillDir::Up).unwrap();
    assert_eq!(col_edits(&doc, 3, 3..6), ["=D5+1", "=D6+1", "=D7+1"]);
    doc.fill_copy(S0, rng(5, 1, 5, 3), FillDir::Left).unwrap();
    assert_eq!(edit(&doc, 5, 1), "=B7+1");
    // Ctrl+D on a single row copies from the row above.
    doc.set_cell(S0, 8, 0, "x").unwrap();
    doc.fill_copy(S0, rng(9, 0, 9, 0), FillDir::Down).unwrap();
    assert_eq!(edit(&doc, 9, 0), "x");
    // Nothing above row 0.
    doc.fill_copy(S0, rng(0, 0, 0, 0), FillDir::Down).unwrap();
    assert_eq!(edit(&doc, 0, 0), "");
}

#[test]
fn fill_series_numbers_text_and_lists() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 10, 0, "1").unwrap();
    doc.set_cell(S0, 11, 0, "3").unwrap();
    doc.set_cell(S0, 10, 1, "Item 1").unwrap();
    doc.set_cell(S0, 10, 2, "Mon").unwrap();
    doc.set_cell(S0, 10, 3, "4").unwrap();
    doc.fill_series(S0, rng(10, 0, 11, 3), rng(10, 0, 13, 3), FillMode::Auto)
        .unwrap();
    assert_eq!(col_edits(&doc, 0, 12..14), ["5", "7"]);
    assert_eq!(col_edits(&doc, 1, 11..14), ["", "Item 2", ""]);
    assert_eq!(col_edits(&doc, 2, 11..14), ["", "Tue", ""]);
    assert_eq!(col_edits(&doc, 3, 12..14), ["4", ""]);
    let undo_depth = doc.undo.len();
    doc.fill_series(S0, rng(10, 0, 11, 0), rng(7, 0, 11, 0), FillMode::Auto)
        .unwrap();
    assert_eq!(col_edits(&doc, 0, 7..10), ["-5", "-3", "-1"]);
    assert_eq!(doc.undo.len(), undo_depth + 1);
    // Series mode steps a single number; horizontal drags fill each row.
    doc.set_cell(S0, 20, 0, "5").unwrap();
    doc.fill_series(S0, rng(20, 0, 20, 0), rng(20, 0, 20, 3), FillMode::Series)
        .unwrap();
    assert_eq!(
        (0..4).map(|c| edit(&doc, 20, c)).collect::<Vec<_>>(),
        ["5", "6", "7", "8"]
    );
    doc.fill_series(S0, rng(20, 2, 20, 3), rng(20, 2, 20, 5), FillMode::Copy)
        .unwrap();
    assert_eq!(
        (4..6).map(|c| edit(&doc, 20, c)).collect::<Vec<_>>(),
        ["7", "8"]
    );
    // Text that would read as a number keeps its text type.
    doc.set_cell(S0, 30, 0, "'007").unwrap();
    doc.fill_series(S0, rng(30, 0, 30, 0), rng(30, 0, 31, 0), FillMode::Auto)
        .unwrap();
    assert_eq!(edit(&doc, 31, 0), "'008");
    assert_eq!(text_at(&doc, 31, 0), "008");
}

#[test]
fn fill_series_rejects_bad_targets() {
    let mut doc = mock_document(noop());
    let src = rng(2, 2, 3, 3);
    for t in [
        rng(2, 2, 5, 5),
        rng(0, 2, 5, 3),
        rng(3, 2, 5, 3),
        rng(2, 1, 3, 2),
    ] {
        assert!(
            doc.fill_series(S0, src, t, FillMode::Auto).is_err(),
            "{t:?}"
        );
    }
    assert!(doc.fill_series(S0, src, src, FillMode::Auto).is_ok());
    assert!(doc.undo.is_empty());
}

#[test]
fn number_formats_follow_the_seed() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 0, 0, "50%").unwrap();
    doc.set_cell(S0, 1, 0, "60%").unwrap();
    doc.set_cell(S0, 3, 0, "9").unwrap();
    doc.fill_series(S0, rng(0, 0, 1, 0), rng(0, 0, 3, 0), FillMode::Auto)
        .unwrap();
    assert_eq!(text_at(&doc, 2, 0), "70%");
    assert_eq!(text_at(&doc, 3, 0), "80%");
    // A General seed over a formatted column writes an explicit General override.
    doc.set_numfmt(S0, rng(0, 1, 99, 1), "0.00").unwrap();
    doc.set_cell(S0, 0, 2, "2").unwrap();
    doc.fill_copy(S0, rng(0, 1, 0, 2), FillDir::Left).unwrap();
    assert_eq!(text_at(&doc, 0, 1), "2");
}

#[test]
fn numeric_source_text_counts_as_numbers() {
    let src: Arc<dyn TableSource> = Arc::new(MemTable::from_rows(
        None,
        vec![
            vec![Value::Text("1".into())],
            vec![Value::Text("3".into())],
            vec![Value::Empty],
        ],
    ));
    let mut doc = mock_from_table(src, noop());
    doc.fill_series(S0, rng(0, 0, 1, 0), rng(0, 0, 3, 0), FillMode::Auto)
        .unwrap();
    assert_eq!(col_edits(&doc, 0, 2..4), ["5", "7"]);
    // Filling past the end appended a row; undo removes it.
    assert_eq!(doc.grid(S0).shape().rows, 4);
    doc.undo();
    assert_eq!(doc.grid(S0).shape().rows, 3);
}

#[test]
fn filtered_view_fills_visible_rows_only() {
    let src: Arc<dyn TableSource> = Arc::new(MemTable::from_rows(
        None,
        (1..=6).map(|i| vec![Value::Number(i as f64)]).collect(),
    ));
    let mut doc = mock_from_table(src, noop());
    let id = doc.filter(
        S0,
        Pred::Or(
            [1.0, 3.0, 5.0]
                .iter()
                .map(|&x| Pred::Cmp(0, CmpOp::Eq, Value::Number(x)))
                .collect(),
        ),
    );
    wait_job(&mut doc, id);
    doc.set_cell(S0, 0, 1, "10").unwrap();
    doc.set_cell(S0, 1, 1, "=A3*2").unwrap();
    doc.fill_series(S0, rng(0, 1, 0, 1), rng(0, 1, 2, 1), FillMode::Series)
        .unwrap();
    doc.set_cell(S0, 1, 2, "=A3*2").unwrap();
    doc.fill_copy(S0, rng(1, 2, 2, 2), FillDir::Down).unwrap();
    doc.clear_view(S0);
    // Source rows 0, 2 and 4 are the visible ones.
    assert_eq!(col_edits(&doc, 1, 0..6), ["10", "", "11", "", "12", ""]);
    // Formulas shift by the distance between source rows.
    assert_eq!(col_edits(&doc, 2, 0..6), ["", "", "=A3*2", "", "=A5*2", ""]);
}

#[test]
fn large_formula_fill_down_stays_virtual() {
    let n = 30_000u64;
    let src: Arc<dyn TableSource> = Arc::new(MemTable::synthetic(n, 2));
    let mut doc = mock_from_table(src, noop());
    doc.set_cell(S0, 0, 2, "=A1+1").unwrap();
    doc.fill_copy(S0, rng(0, 2, n - 1, 2), FillDir::Down)
        .unwrap();
    {
        let sh = doc.shared.sheet(S0).unwrap();
        let st = sh.state.read().unwrap();
        assert_eq!(st.data.overlay.cells.len(), 1);
        assert_eq!(st.blocks.len(), 1);
    }
    assert_eq!(edit(&doc, 20_000, 2), "=A20001+1");
    // Seeds inside the block are read as formulas.
    doc.fill_right(S0, rng(5, 2, 5, 3)).unwrap();
    assert_eq!(edit(&doc, 5, 3), "=B6+1");
    // Constants over that many cells are refused.
    doc.set_cell(S0, 0, 4, "1").unwrap();
    doc.set_cell(S0, 1, 4, "2").unwrap();
    let big = MAX_CELL_OP + 10;
    assert!(doc
        .fill_series(S0, rng(0, 4, 1, 4), rng(0, 4, big, 4), FillMode::Auto)
        .is_err());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn fill_then_undo_restores_exactly(
        seeds in prop::collection::vec(
            prop_oneof![
                (-50i32..50).prop_map(|x| x.to_string()),
                (0u32..20).prop_map(|x| format!("Item {x}")),
                Just("Mon".to_string()),
                Just(String::new()),
                Just("=A1+1".to_string()),
                Just("TRUE".to_string()),
            ],
            1..4,
        ),
        extra in 1u64..6,
        mode in prop_oneof![Just(FillMode::Auto), Just(FillMode::Copy), Just(FillMode::Series)],
        up in any::<bool>(),
        pre in prop::collection::vec((0u64..16, 0u32..3, -9i32..9), 0..6),
    ) {
        let mut doc = mock_document(noop());
        for (r, c, v) in pre {
            doc.set_cell(S0, r, c, &v.to_string()).unwrap();
        }
        let k = seeds.len() as u64;
        let top = 8u64;
        for (i, s) in seeds.iter().enumerate() {
            doc.set_cell(S0, top + i as u64, 1, s).unwrap();
        }
        let before = snapshot(&doc);
        let src = rng(top, 1, top + k - 1, 1);
        let tgt = if up {
            rng(top - extra, 1, top + k - 1, 1)
        } else {
            rng(top, 1, top + k - 1 + extra, 1)
        };
        doc.fill_series(S0, src, tgt, mode).unwrap();
        let after = snapshot(&doc);
        if after != before {
            prop_assert!(doc.undo());
            prop_assert_eq!(snapshot(&doc), before);
            prop_assert!(doc.redo());
            prop_assert_eq!(snapshot(&doc), after);
        }
    }

    #[test]
    fn copied_formulas_equal_shift_per_cell(
        f in prop_oneof![
            Just("A1+B2"), Just("$A1*2"), Just("A$1+C3"), Just("SUM(A1:B2)"), Just("$B$2+1")
        ],
        dir in prop_oneof![Just(FillDir::Down), Just(FillDir::Up), Just(FillDir::Right),
                           Just(FillDir::Left)],
        len in 1u64..6,
    ) {
        let mut doc = mock_document(noop());
        let (r, c) = (10u64, 5 as Col);
        doc.set_cell(S0, r, c, &format!("={f}")).unwrap();
        let (range, cells): (CellRange, Vec<(u64, Col)>) = match dir {
            FillDir::Down => (rng(r, c, r + len, c), (1..=len).map(|d| (r + d, c)).collect()),
            FillDir::Up => (rng(r - len, c, r, c), (1..=len).map(|d| (r - d, c)).collect()),
            FillDir::Right => (rng(r, c, r, c + len as Col),
                (1..=len).map(|d| (r, c + d as Col)).collect()),
            FillDir::Left => (rng(r, c - len as Col, r, c),
                (1..=len).map(|d| (r, c - d as Col)).collect()),
        };
        doc.fill_copy(S0, range, dir).unwrap();
        for (tr, tc) in cells {
            let want = shift(f, tr as i64 - r as i64, tc as i64 - c as i64).unwrap();
            prop_assert_eq!(edit(&doc, tr, tc), format!("={want}"));
        }
    }
}

#[test]
fn decimal_steps_continue_at_15_digits() {
    let seeds = [
        FillSeed::new(Value::Number(0.1), NumKind::Plain),
        FillSeed::new(Value::Number(0.2), NumKind::Plain),
    ];
    let out = series_preview(&seeds, 3, FillMode::Auto, false, DateSystem::default());
    assert_eq!(
        out,
        vec![Value::Number(0.3), Value::Number(0.4), Value::Number(0.5)]
    );
}

#[test]
fn large_fill_from_inside_a_formula_block_keeps_the_formula() {
    let n = BLOCK_MIN_ROWS + 50;
    let src: Arc<dyn TableSource> = Arc::new(MemTable::synthetic(2 * n + 10, 2));
    let mut doc = mock_from_table(src, noop());
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    // Becomes a virtual calculated column over rows 2..=n+1.
    doc.fill_down(S0, rng(0, 1, n, 1)).unwrap();
    assert!(!doc
        .shared
        .sheet(S0)
        .unwrap()
        .state
        .read()
        .unwrap()
        .blocks
        .is_empty());
    // Ctrl+D from a cell inside the block, over more than BLOCK_MIN_ROWS rows.
    let top = n / 2;
    doc.fill_down(S0, rng(top, 1, top + n, 1)).unwrap();
    assert_eq!(edit(&doc, top + n, 1), format!("=A{}*2", top + n + 1));
    // The fill-handle path delegates to the same code.
    doc.undo();
    doc.fill_series(
        S0,
        rng(top, 1, top, 1),
        rng(top, 1, top + n, 1),
        FillMode::Auto,
    )
    .unwrap();
    assert_eq!(edit(&doc, top + n, 1), format!("=A{}*2", top + n + 1));
}
