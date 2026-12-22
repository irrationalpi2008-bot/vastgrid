//! GridModel::fetch of a 50x30 window over a 10M-row view (target < 200 us): identity,
//! filtered, and after row/column inserts and deletes (axis maps).
//! The source is generated procedurally (no memory for cell data) and formatting uses the mock
//! backend, so this measures the document layer itself. `cargo bench -p vg-doc`.
use criterion::{criterion_group, criterion_main, Criterion};
use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;
use vg_core::{
    Cancel, CellWindow, CmpOp, Col, CoreError, DateSystem, NoopNotifier, Notifier, Pred, Progress,
    Raw, Result, Row, SheetId, TableInfo, TableSource, Value,
};
use vg_doc::{DocEvent, Document, JobResult};

const ROWS: u64 = 10_000_000;
const COLS: Col = 30;

struct Gen;

fn cell(r: Row, c: Col) -> Raw<'static> {
    match c % 3 {
        0 => Raw::Number(((r * 31 + c as u64) % 100_000) as f64 / 4.0),
        1 => Raw::Text(Cow::Borrowed(
            ["alpha", "beta", "gamma", "delta"][(r % 4) as usize],
        )),
        _ => Raw::Text(Cow::Borrowed("12.5")),
    }
}

impl TableSource for Gen {
    fn info(&self) -> TableInfo {
        TableInfo {
            name: "gen".into(),
            rows: ROWS,
            rows_exact: true,
            cols: COLS,
            has_header: true,
            date_system: DateSystem::Y1900,
            progress: Progress { done: 1, total: 1 },
            done: true,
        }
    }
    fn header(&self, _col: Col) -> Cow<'_, str> {
        Cow::Borrowed("h")
    }
    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        let mut buf = Vec::with_capacity(cols.len());
        for r in rows.start..rows.end.min(ROWS) {
            buf.clear();
            buf.extend(cols.clone().map(|c| cell(r, c)));
            f(r, &buf);
        }
        Ok(())
    }
    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()> {
        for r in rows.start..rows.end.min(ROWS) {
            if r % 65536 == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            f(r, &cell(r, col));
        }
        Ok(())
    }
}

fn wait(doc: &mut Document) {
    loop {
        if doc.poll().iter().any(|e| {
            matches!(
                e,
                DocEvent::JobDone {
                    result: JobResult::ViewChanged,
                    ..
                }
            )
        }) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn benches(c: &mut Criterion) {
    let notify: Arc<dyn Notifier> = Arc::new(NoopNotifier);
    let mut doc = vg_doc::testkit::mock_from_table(Arc::new(Gen), notify);
    let s = SheetId(0);
    doc.set_cell(s, 5_000_010, 3, "edited").unwrap();
    let mut g = c.benchmark_group("fetch_50x30_10m");
    let grid = doc.grid(s);
    let mut w = CellWindow::new(0..50, 0..30);
    g.bench_function("identity", |b| {
        b.iter(|| {
            grid.fetch(5_000_000..5_000_050, 0..30, &mut w);
            w.cells.len()
        })
    });
    doc.filter(s, Pred::Cmp(0, CmpOp::Gt, Value::Number(100.0)));
    wait(&mut doc);
    g.bench_function("filtered", |b| {
        b.iter(|| {
            grid.fetch(4_000_000..4_000_050, 0..30, &mut w);
            w.cells.len()
        })
    });
    // After structural edits: rows inserted/deleted inside the window and columns inserted
    // and deleted across it, so reads go through both axis maps segment by segment.
    let notify: Arc<dyn Notifier> = Arc::new(NoopNotifier);
    let mut mapped = vg_doc::testkit::mock_from_formula_free(Arc::new(Gen), notify);
    mapped.insert_rows(s, 5_000_020, 3).unwrap();
    mapped.delete_rows(s, 5_000_030, 2).unwrap();
    mapped.insert_cols(s, 10, 2).unwrap();
    mapped.delete_cols(s, 20, 1).unwrap();
    mapped.set_cell(s, 5_000_010, 3, "edited").unwrap();
    let mgrid = mapped.grid(s);
    g.bench_function("mapped", |b| {
        b.iter(|| {
            mgrid.fetch(5_000_000..5_000_050, 0..30, &mut w);
            w.cells.len()
        })
    });
    g.finish();
}

criterion_group!(fetch, benches);
criterion_main!(fetch);
