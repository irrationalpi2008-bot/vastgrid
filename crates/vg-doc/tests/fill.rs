//! Fill (copy and fill-handle series) over the real backends: Excel data entry, number
//! formats, the formula engine, undo/redo, and the golden series cases in
//! `testdata/query/fill_series.txt`.
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{CellRange, CellWindow, Col, NoopNotifier, Notifier, SheetId};
use vg_doc::{Document, FillDir, FillMode};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn rng(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

fn text(doc: &Document, row: u64, col: Col) -> String {
    let g = doc.grid(S0);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
}

/// Waits until a (formula) cell shows `want`.
fn wait_text(doc: &Document, row: u64, col: Col, want: &str) {
    let start = Instant::now();
    loop {
        let t = text(doc, row, col);
        if t == want {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "({row},{col}) = {t:?}, want {want:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn edit(doc: &Document, row: u64, col: Col) -> String {
    doc.grid(S0).edit_text(row, col)
}

#[test]
fn fill_down_and_right_of_formulas_and_dates() {
    let mut doc = Document::new_empty(noop());
    doc.set_cell(S0, 0, 0, "3").unwrap();
    doc.set_cell(S0, 1, 0, "4").unwrap();
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.set_cell(S0, 0, 2, "1/31/2024").unwrap();
    doc.fill_copy(S0, rng(0, 1, 1, 2), FillDir::Down).unwrap();
    assert_eq!(edit(&doc, 1, 1), "=A2*2");
    wait_text(&doc, 1, 1, "8");
    assert_eq!(text(&doc, 1, 2), "1/31/2024");
    doc.fill_right(S0, rng(0, 1, 1, 3)).unwrap();
    assert_eq!(edit(&doc, 1, 3), "=C2*2");
    assert!(doc.undo());
    assert_eq!(edit(&doc, 1, 3), "");
    assert!(doc.redo());
    assert_eq!(edit(&doc, 1, 3), "=C2*2");
}

#[test]
fn fill_series_dates_keep_their_format_and_undo_as_one_step() {
    let mut doc = Document::new_empty(noop());
    doc.set_cell(S0, 0, 0, "1/31/2024").unwrap();
    doc.set_cell(S0, 1, 0, "3/31/2024").unwrap();
    doc.set_cell(S0, 0, 1, "=A1+1").unwrap();
    doc.fill_series(S0, rng(0, 0, 1, 1), rng(0, 0, 4, 1), FillMode::Auto)
        .unwrap();
    let col: Vec<String> = (2..5).map(|r| text(&doc, r, 0)).collect();
    assert_eq!(col, ["5/31/2024", "7/31/2024", "9/30/2024"]);
    assert_eq!(edit(&doc, 4, 0), "9/30/2024");
    // Column B: formula, blank pattern repeated.
    assert_eq!(edit(&doc, 2, 1), "=A3+1");
    assert_eq!(edit(&doc, 3, 1), "");
    assert_eq!(edit(&doc, 4, 1), "=A5+1");
    assert!(doc.undo());
    assert_eq!(text(&doc, 2, 0), "");
    assert_eq!(edit(&doc, 2, 1), "");
    assert_eq!(text(&doc, 1, 0), "3/31/2024");
    assert!(doc.redo());
    assert_eq!(text(&doc, 3, 0), "7/31/2024");
}

#[test]
fn fill_past_the_end_appends_rows() {
    let mut doc = Document::new_empty(noop());
    doc.set_cell(S0, 0, 0, "Item 1").unwrap();
    doc.fill_series(S0, rng(0, 0, 0, 0), rng(0, 0, 150, 0), FillMode::Auto)
        .unwrap();
    assert_eq!(text(&doc, 150, 0), "Item 151");
    assert_eq!(doc.grid(S0).shape().rows, 151);
    doc.undo();
    assert_eq!(doc.grid(S0).shape().rows, 100);
}

struct Case {
    line: usize,
    status: String,
    dir: FillDir,
    mode: FillMode,
    seeds: Vec<String>,
    want: Vec<String>,
}

fn parse_golden(src: &str) -> Vec<Case> {
    let mut out = Vec::new();
    for (i, l) in src.lines().enumerate() {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = l.split('|').map(str::trim).collect();
        assert_eq!(f.len(), 5, "line {}: {l}", i + 1);
        let dir = match f[1] {
            "down" => FillDir::Down,
            "up" => FillDir::Up,
            "right" => FillDir::Right,
            "left" => FillDir::Left,
            d => panic!("line {}: bad dir {d}", i + 1),
        };
        let mode = match f[2] {
            "auto" => FillMode::Auto,
            "series" => FillMode::Series,
            "copy" => FillMode::Copy,
            m => panic!("line {}: bad mode {m}", i + 1),
        };
        assert!(
            matches!(f[0], "docs" | "unverified"),
            "line {}: bad status",
            i + 1
        );
        let split = |s: &str| s.split(';').map(|x| x.trim().to_string()).collect();
        out.push(Case {
            line: i + 1,
            status: f[0].into(),
            dir,
            mode,
            seeds: split(f[3]),
            want: split(f[4]),
        });
    }
    out
}

#[test]
fn golden_fill_series() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../testdata/query/fill_series.txt"
    );
    let src = std::fs::read_to_string(path).expect("golden file");
    let cases = parse_golden(&src);
    assert!(cases.len() >= 40);
    let mut failures = Vec::new();
    for c in &cases {
        let mut doc = Document::new_empty(noop());
        let k = c.seeds.len() as u64;
        let n = c.want.len() as u64;
        // Seeds start at row/col 20 so up/left fills have room.
        let base = 20u64;
        let vertical = matches!(c.dir, FillDir::Down | FillDir::Up);
        let at = |i: u64| -> (u64, Col) {
            if vertical {
                (base + i, 2)
            } else {
                (5, (base + i) as Col)
            }
        };
        for (i, s) in c.seeds.iter().enumerate() {
            let (r, col) = at(i as u64);
            doc.set_cell(S0, r, col, s).unwrap();
        }
        let (r0, c0) = at(0);
        let (r1, c1) = at(k - 1);
        let source = rng(r0, c0, r1, c1);
        let target = match c.dir {
            FillDir::Down => rng(r0, c0, r1 + n, c1),
            FillDir::Up => rng(r0 - n, c0, r1, c1),
            FillDir::Right => rng(r0, c0, r1, c1 + n as Col),
            FillDir::Left => rng(r0, c0 - n as Col, r1, c1),
        };
        doc.fill_series(S0, source, target, c.mode).unwrap();
        let first = match c.dir {
            FillDir::Down | FillDir::Right => k as i64,
            FillDir::Up | FillDir::Left => -(n as i64),
        };
        let got: Vec<String> = (0..n as i64)
            .map(|j| {
                let p = (base as i64 + first + j) as u64;
                if vertical {
                    text(&doc, p, 2)
                } else {
                    text(&doc, 5, p as Col)
                }
            })
            .collect();
        if got != c.want {
            failures.push(format!(
                "line {} ({}): seeds {:?} -> {:?}, want {:?}",
                c.line, c.status, c.seeds, got, c.want
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
