//! Criterion bench: one UI frame (scroll + request + latest + layout of a 50x30 window) over a
//! 100M-row DemoModel. Target < 4 ms p99 (the #[test] in tests/frame_budget.rs asserts it).
use criterion::{black_box, criterion_group, criterion_main, Criterion};
use std::sync::Arc;
use vg_core::NoopNotifier;
use vg_grid::{DemoModel, GridMetrics, Viewport, ViewportService};

fn frame_budget(c: &mut Criterion) {
    let svc = ViewportService::new(
        Arc::new(DemoModel::new(100_000_000, 30)),
        Arc::new(NoopNotifier),
    );
    let m = GridMetrics {
        row_h: 20.0,
        header_h: 20.0,
        gutter_w: 80.0,
        default_col_w: 40.0,
        ..GridMetrics::default()
    };
    let mut v = Viewport {
        first_row: 40_000_000,
        size_px: (80.0 + 30.0 * 40.0, 20.0 + 50.0 * 20.0),
        ..Viewport::default()
    };
    let mut i = 0u64;
    c.bench_function("frame_50x30_100M_rows", |b| {
        b.iter(|| {
            i += 1;
            let shape = svc.model().shape();
            let dy = if i % 200 < 150 { 13.5 } else { -9.25 };
            v.scroll_by(0.0, dy, &m, shape);
            let rows = v.visible_rows(&m, shape);
            let cols = v.visible_cols(&m, shape);
            svc.request(rows.clone(), cols.clone());
            let win = svc.latest();
            let mut acc = 0usize;
            for r in rows {
                let y = v.row_top(&m, r);
                for c in cols.clone() {
                    if let Some((t, _)) = win.get(r, c) {
                        acc += t.len() + (y + v.col_left(&m, c)) as usize % 2;
                    }
                }
            }
            black_box(acc)
        })
    });
}

/// Laying out a line chart of two 2M-point series (folded on load) in a 900 x 450 box.
fn chart_layout(c: &mut Criterion) {
    use vg_core::{Cancel, CellRange, Chart, ChartAnchor, ChartKind, ChartSource, Value};
    let n = 2_000_000usize;
    let vals: Arc<[Value]> = (0..n)
        .map(|i| Value::Number((i as f64 / 1000.0).sin()))
        .collect::<Vec<_>>()
        .into();
    let mut chart = Chart::from_range(
        ChartKind::Line,
        "S",
        CellRange {
            r0: 0,
            c0: 0,
            r1: 9,
            c1: 2,
        },
        false,
        false,
        ChartAnchor::cells(0, 0, 20, 10),
    );
    for s in &mut chart.series {
        s.val = Some(ChartSource {
            formula: None,
            range: None,
            cache: vals.clone(),
            edited: false,
        });
    }
    struct Nothing;
    impl vg_core::ChartValues for Nothing {
        fn len(&self, _: &vg_core::ChartRef) -> Option<u64> {
            None
        }
        fn read(
            &self,
            _: &vg_core::ChartRef,
            _: &Cancel,
            _: &mut dyn FnMut(u64, &vg_core::Raw<'_>),
        ) -> vg_core::Result<()> {
            Ok(())
        }
    }
    let data = vg_grid::chart::load_chart(&chart, &Nothing, &Cancel::new()).unwrap();
    c.bench_function("chart_layout_line_2x2M", |b| {
        b.iter(|| black_box(vg_grid::chart::layout_chart(&chart, &data, 900.0, 450.0)))
    });
}

criterion_group!(benches, frame_budget, chart_layout);
criterion_main!(benches);
