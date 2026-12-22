//! Find & Replace end to end over the real backends (vg-csv, vg-numfmt, vg-formula).
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    CellRange, CellRef, CellWindow, Col, GridModel, NoopNotifier, Notifier, SheetId, SortKey,
    SortKind,
};
use vg_doc::{DocEvent, Document, FindHit, FindQuery, FindScope, JobId, JobResult, LookIn};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn amount(i: u64) -> u64 {
    (i * 7919) % 1000
}

fn write_csv(path: &Path, rows: u64) {
    let mut s = String::from("id,name,amount\n");
    for i in 0..rows {
        s.push_str(&format!("{i},name {},{}\n", i % 97, amount(i)));
    }
    std::fs::write(path, s).unwrap();
}

fn run(doc: &mut Document, id: JobId) -> (JobResult, usize) {
    let start = Instant::now();
    let mut streamed = 0;
    loop {
        for e in doc.poll() {
            match e {
                DocEvent::SearchHits { id: i, hits } if i == id => streamed += hits.len(),
                DocEvent::JobDone { id: i, result } if i == id => return (result, streamed),
                _ => {}
            }
        }
        assert!(start.elapsed() < Duration::from_secs(120), "job timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn find(doc: &mut Document, q: FindQuery) -> Vec<FindHit> {
    let id = doc.find_all(q);
    let (r, streamed) = run(doc, id);
    assert!(matches!(r, JobResult::ViewChanged), "{r:?}");
    let hits = doc.find_hits(id, 0);
    assert_eq!(streamed, hits.len());
    hits
}

fn q(text: &str) -> FindQuery {
    FindQuery::new(text, FindScope::Sheet(S0))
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
fn find_and_replace_over_a_csv() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.csv");
    write_csv(&path, 2000);
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);

    let exact = |s: &str| FindQuery {
        entire_cell: true,
        ..q(s)
    };
    let hits = find(&mut doc, exact("NAME 5"));
    let want: Vec<u64> = (0..2000).filter(|i| i % 97 == 5).collect();
    assert_eq!(hits.iter().map(|h| h.row).collect::<Vec<_>>(), want);
    assert!(hits.iter().all(|h| h.col == 1 && h.sheet == S0));

    // A formula (text coerced by +): Values finds its result, Formulas its text.
    doc.set_cell(S0, 0, 3, "=C1+C2+C3").unwrap();
    let total = amount(0) + amount(1) + amount(2);
    let in_d = FindQuery {
        within: Some(CellRange::new(
            CellRef { row: 0, col: 3 },
            CellRef { row: 1999, col: 3 },
        )),
        ..exact(&total.to_string())
    };
    let hits = find(&mut doc, in_d);
    assert_eq!(
        hits.iter().map(|h| (h.row, h.col)).collect::<Vec<_>>(),
        [(0, 3)]
    );
    let f = FindQuery {
        look_in: LookIn::Formulas,
        ..q("c1+c2")
    };
    assert_eq!(find(&mut doc, f).len(), 1);

    // Number formats apply in Values mode only (CSV text cells keep their text, as in the
    // grid; the numeric formula result is formatted).
    let d1 = CellRange::new(CellRef { row: 0, col: 3 }, CellRef { row: 0, col: 3 });
    doc.set_numfmt(S0, d1, "0.00").unwrap();
    let shown = format!("{total}.00");
    assert_eq!(text(&g, 0, 3), shown);
    let hits = find(&mut doc, exact(&shown));
    assert_eq!(
        hits.iter().map(|h| (h.row, h.col)).collect::<Vec<_>>(),
        [(0, 3)]
    );
    let fq = FindQuery {
        look_in: LookIn::Formulas,
        ..exact(&shown)
    };
    assert!(find(&mut doc, fq).is_empty());

    // Sorted view: view rows, in view order; find_next walks them.
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Auto,
        }],
    );
    assert!(matches!(run(&mut doc, id).0, JobResult::ViewChanged));
    let hits = find(&mut doc, exact("name 5"));
    let mut view_rows: Vec<u64> = want.iter().map(|r| 1999 - r).collect();
    view_rows.sort_unstable();
    assert_eq!(hits.iter().map(|h| h.row).collect::<Vec<_>>(), view_rows);
    let id = doc.find_next(exact("name 5"), (S0, 0, 0), true);
    run(&mut doc, id);
    assert_eq!(doc.find_hits(id, 0)[0].row, view_rows[0]);
    doc.clear_view(S0);

    // Replace all is one undo step; formulas are re-entered as formulas.
    let id = doc.replace_all(q("name"), "item");
    assert!(matches!(run(&mut doc, id).0, JobResult::ViewChanged));
    assert_eq!(doc.find_status(id).unwrap().replaced, 2000);
    assert_eq!(text(&g, 3, 1), "item 3");
    assert!(doc.replace_one(&q("C3"), "C4", (S0, 0, 3)).unwrap());
    assert_eq!(g.edit_text(0, 3), "=C1+C2+C4");
    assert!(doc.undo());
    assert_eq!(g.edit_text(0, 3), "=C1+C2+C3");
    assert!(doc.undo());
    assert!(find(&mut doc, q("item")).is_empty());
    assert_eq!(text(&g, 3, 1), "name 3");
}

#[test]
fn search_started_while_indexing_sees_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.csv");
    let rows = 300_000;
    write_csv(&path, rows);
    let mut doc = Document::open(&path, noop()).unwrap();
    // Started immediately: the indexer is usually still running.
    let target = format!("{}", rows - 1);
    let hits = find(
        &mut doc,
        FindQuery {
            entire_cell: true,
            ..q(&target)
        },
    );
    assert_eq!(
        hits.iter().map(|h| (h.row, h.col)).collect::<Vec<_>>(),
        [(rows - 1, 0)]
    );
    let id = doc.find_next(q("name 96"), (S0, rows - 1, 0), false);
    run(&mut doc, id);
    let last96 = (0..rows).rev().find(|i| i % 97 == 96).unwrap();
    assert_eq!(doc.find_hits(id, 0)[0].row, last96);
}

/// Golden Replace cases: the replaced text is re-entered with Excel entry rules (the "=" trick
/// turns text into a live formula, numbers and percentages re-parse, invalid formulas are kept
/// out of the document).
#[test]
fn replace_reentry_golden_cases() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../testdata/query/find_replace.txt"
    );
    let cases = std::fs::read_to_string(path).expect("golden file");
    let unescape = |s: &str| {
        if s == "\\e" {
            String::new()
        } else {
            s.replace("\\s", " ")
        }
    };
    let dir = tempfile::tempdir().unwrap();
    let mut n = 0;
    for (ln, line) in cases.lines().enumerate() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        assert!(f.len() >= 7, "line {}: {line:?}", ln + 1);
        let (cell, pat, opts, with) = (unescape(f[0]), unescape(f[1]), f[2], unescape(f[3]));
        let (want_edit, want_shown) = (unescape(f[4]), unescape(f[5]));
        let csv = dir.path().join(format!("case{ln}.csv"));
        std::fs::write(&csv, format!("h\n{cell}\n")).unwrap();
        let mut doc = Document::open(&csv, noop()).unwrap();
        let g = doc.grid(S0);
        wait_indexed(&g);
        // The cell is the last row (a lone "h" line may or may not be taken as a header).
        let row = g.shape().rows - 1;
        let query = FindQuery {
            match_case: opts.contains('c'),
            entire_cell: opts.contains('e'),
            ..q(&pat)
        };
        let id = doc.replace_all(query, &with);
        assert!(matches!(run(&mut doc, id).0, JobResult::ViewChanged));
        assert_eq!(
            g.edit_text(row, 0),
            want_edit,
            "line {}: formula bar",
            ln + 1
        );
        let start = Instant::now();
        loop {
            let shown = text(&g, row, 0);
            if shown == want_shown {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "line {}: shows {shown:?}, want {want_shown:?}",
                ln + 1
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        n += 1;
    }
    assert!(n >= 9, "only {n} cases");
}
