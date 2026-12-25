//! Timing harness for opening a formula-heavy XLSX: open, load, background registration of
//! the stored formulas with the engine, UI-thread edit latency while it runs, and the first
//! recalculation after an edit. Run manually in release mode:
//! `VG_PERF_ROWS=500000 cargo test --release -p vg-doc --test open_formulas_perf -- --ignored --nocapture`
//!
//! Two workloads: plain cell arithmetic, and range-heavy legacy formulas (implicit
//! intersection made explicit when they are registered, `vg_formula::implicit_intersection`).
use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellWindow, Col, DateSystem, NoopNotifier, OutCell, Raw, Row, SheetFeed, SheetId,
    StyleSheet,
};
use vg_doc::Document;

const S0: SheetId = SheetId(0);

/// Column A: numbers; B: `=A{n}*2`; C: `=B{n}+A{n}` (cached values included).
struct Feed {
    rows: u64,
    texts: Vec<(String, String)>,
}

impl SheetFeed for Feed {
    fn name(&self) -> &str {
        "S"
    }
    fn cols(&self) -> Col {
        3
    }
    fn rows(&self) -> u64 {
        self.rows
    }
    fn for_each_row(
        &self,
        _cancel: &Cancel,
        f: &mut dyn FnMut(Row, &[OutCell<'_>]),
    ) -> vg_core::Result<()> {
        for r in 0..self.rows {
            let a = (r % 1000) as f64;
            let (b, c) = &self.texts[r as usize];
            let cells = [
                OutCell::new(Raw::Number(a), None, 0),
                OutCell::new(Raw::Number(a * 2.0), Some(Cow::Borrowed(b)), 0),
                OutCell::new(Raw::Number(a * 3.0), Some(Cow::Borrowed(c)), 0),
            ];
            f(r, &cells);
        }
        Ok(())
    }
}

fn rss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<f64>().ok())
        .map_or(0.0, |pages| pages * 4096.0 / 1e6)
}

fn text(doc: &Document, row: u64, col: Col) -> String {
    let g = doc.grid(S0);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
}

#[test]
#[ignore = "timing harness; run manually in release mode"]
fn open_formula_heavy_xlsx_timing() {
    timing("cell arithmetic", &|n| format!("A{n}*2"), "21");
}

#[test]
#[ignore = "timing harness; run manually in release mode"]
fn open_range_formula_heavy_xlsx_timing() {
    // Legacy formulas over ranges: `@` is inserted for every one of them (H and G are empty,
    // so B is 0 and C1 = A1).
    timing(
        "range-heavy legacy",
        &|_| "SUM(H1:H3*2)+IF(H1>0,INDEX(G1:G3,MATCH(2,H1:H3,0)),0)".into(),
        "7",
    );
}

/// Opens a workbook of `VG_PERF_ROWS` rows (default 200,000) whose column B holds
/// `b(row)` and C `=B{n}+A{n}`; after the load, A1 is set to 7 and C1 must show `c1`.
fn timing(label: &str, b: &dyn Fn(u64) -> String, c1: &str) {
    let rows: u64 = std::env::var("VG_PERF_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("formulas.xlsx");
    let feed = Feed {
        rows,
        texts: (1..=rows).map(|n| (b(n), format!("B{n}+A{n}"))).collect(),
    };
    let t = Instant::now();
    vg_xlsx::write_workbook(
        &path,
        &vg_xlsx::WriteBook {
            sheets: &[&feed],
            styles: &StyleSheet::default(),
            names: &[],
            tables: &[],
            keep: None,
        },
        &vg_xlsx::WriteOptions {
            full_calc_on_load: false,
            date_system: DateSystem::Y1900,
            split_over_limit: false,
            max_rows: vg_core::MAX_ROWS_XLSX,
            active: None,
        },
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    drop(feed);
    eprintln!(
        "wrote {rows} rows ({} formulas) in {:.2}s",
        rows * 2,
        t.elapsed().as_secs_f64()
    );
    let rss0 = rss_mb();
    let t = Instant::now();
    let mut doc = Document::open(&path, Arc::new(NoopNotifier)).unwrap();
    let t_open = t.elapsed();
    let g = doc.grid(S0);
    while !g.shape().rows_exact {
        std::thread::sleep(Duration::from_millis(1));
    }
    let t_loaded = t.elapsed();
    let rss_loaded = rss_mb();
    // Registration runs in the background from the first poll; meanwhile the UI thread keeps
    // editing (an unrelated cell) and must not wait long for the engine.
    let mut worst_edit = Duration::ZERO;
    let mut edits = 0u32;
    let reg_start = Instant::now();
    while !doc.source_formulas_ready() {
        doc.poll();
        let e = Instant::now();
        doc.set_cell(S0, 0, 5, &edits.to_string()).unwrap();
        worst_edit = worst_edit.max(e.elapsed());
        edits += 1;
        std::thread::sleep(Duration::from_millis(5));
    }
    let t_registered = reg_start.elapsed();
    while doc.is_recalculating() {
        doc.poll();
        std::thread::sleep(Duration::from_millis(1));
    }
    let rss_registered = rss_mb();
    assert_eq!(text(&doc, 0, 2), "0");
    let t = Instant::now();
    doc.set_cell(S0, 0, 0, "7").unwrap();
    while doc.is_recalculating() || text(&doc, 0, 2) != c1 {
        doc.poll();
        std::thread::sleep(Duration::from_millis(1));
    }
    let t_edit = t.elapsed();
    // Save as CSV (brings every formula value up to date and writes them).
    let out = dir.path().join("out.csv");
    let t = Instant::now();
    let id = doc.save(
        &out,
        vg_doc::SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        vg_doc::SaveScope::WholeSheet,
    );
    let mut worst_poll = Duration::ZERO;
    'wait: loop {
        let e = Instant::now();
        let events = doc.poll();
        worst_poll = worst_poll.max(e.elapsed());
        for e in events {
            if let vg_doc::DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    assert!(matches!(result, vg_doc::JobResult::Saved(_)), "{result:?}");
                    break 'wait;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    eprintln!(
        "save as CSV: {:.1} ms (longest UI poll meanwhile {:.1} ms)",
        t.elapsed().as_secs_f64() * 1e3,
        worst_poll.as_secs_f64() * 1e3
    );
    eprintln!(
        "{label}, rows {rows}: open {:.1} ms, loaded {:.1} ms (RSS +{:.0} MB), registration of {} \
         formulas {:.2} s after load (RSS +{:.0} MB, {:.0} B/formula), worst UI edit during \
         registration {:.1} ms over {edits} edits, edit->dependent recalculated {:.1} ms",
        t_open.as_secs_f64() * 1e3,
        t_loaded.as_secs_f64() * 1e3,
        rss_loaded - rss0,
        rows * 2,
        t_registered.as_secs_f64(),
        rss_registered - rss_loaded,
        (rss_registered - rss_loaded) * 1e6 / (rows * 2) as f64,
        worst_edit.as_secs_f64() * 1e3,
        t_edit.as_secs_f64() * 1e3,
    );
}
