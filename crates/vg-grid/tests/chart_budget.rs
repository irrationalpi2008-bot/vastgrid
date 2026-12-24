//! Charts over millions of points: loading streams and folds them (bounded memory), and laying
//! a loaded chart out, which the UI does whenever the chart's size or data changes, stays
//! within the 4 ms frame budget whatever the length of the data.
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellRange, Chart, ChartAnchor, ChartGrouping, ChartKind, ChartRef, ChartValues,
    CoreError, Raw,
};
use vg_grid::chart::{layout_chart, load_chart, Prim, BUCKETS};

/// `rows` rows: text labels in column A, a noisy wave in the other columns.
struct Wave {
    rows: u64,
}

impl ChartValues for Wave {
    fn len(&self, r: &ChartRef) -> Option<u64> {
        let end = r.range.r1.min(self.rows - 1);
        Some((end + 1).saturating_sub(r.range.r0) * u64::from(r.range.cols()))
    }
    fn read(
        &self,
        r: &ChartRef,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &Raw<'_>),
    ) -> vg_core::Result<()> {
        let end = r.range.r1.min(self.rows - 1);
        for (i, row) in (r.range.r0..=end).enumerate() {
            if i % 65_536 == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if r.range.c0 == 0 {
                f(i as u64, &Raw::Text("x".into()));
            } else {
                let x = row as f64 / 1000.0;
                let v = x.sin() * 100.0 + f64::from(r.range.c0) * 20.0 + (row % 7) as f64;
                f(i as u64, &Raw::Number(v));
            }
        }
        Ok(())
    }
}

fn chart(kind: ChartKind, rows: u64) -> Chart {
    Chart::from_range(
        kind,
        "S",
        CellRange {
            r0: 0,
            c0: 0,
            r1: rows - 1,
            c1: 2,
        },
        true,
        true,
        ChartAnchor::cells(0, 4, 20, 10),
    )
}

#[test]
fn millions_of_points_load_folded_and_lay_out_within_budget() {
    let rows = 4_000_000;
    let src = Wave { rows };
    let budget = if cfg!(debug_assertions) {
        Duration::from_millis(40)
    } else {
        Duration::from_millis(4)
    };
    for (kind, grouping) in [
        (ChartKind::Line, ChartGrouping::Standard),
        (ChartKind::Column, ChartGrouping::Standard),
        (ChartKind::Area, ChartGrouping::Stacked),
        (ChartKind::Bar, ChartGrouping::PercentStacked),
        (ChartKind::Scatter, ChartGrouping::Standard),
    ] {
        let mut c = chart(kind, rows);
        c.grouping = grouping;
        // The second series as a line on the secondary axis of the column chart.
        if kind == ChartKind::Column {
            c.more = vec![vg_core::ChartGroup {
                kind: ChartKind::Line,
                grouping: ChartGrouping::Standard,
                secondary: true,
            }];
            c.series[1].group = 1;
        }
        let t = Instant::now();
        let d = load_chart(&c, &src, &Cancel::new()).unwrap();
        let load = t.elapsed();
        assert!(
            load < Duration::from_secs(60),
            "{kind:?}: load took {load:?}"
        );
        assert_eq!(d.len, rows - 1);
        for s in &d.series {
            assert!(s.buckets.len() <= BUCKETS);
        }
        let mut times = Vec::with_capacity(100);
        let mut prims = 0;
        for i in 0..100 {
            // Resizing every time: no caching helps.
            let w = 900.0 + (i % 7) as f32;
            let t = Instant::now();
            let s = layout_chart(&c, &d, w, 450.0);
            times.push(t.elapsed());
            prims = s
                .prims
                .iter()
                .map(|p| match p {
                    Prim::Line { pts, .. } | Prim::Poly { pts, .. } => pts.len(),
                    _ => 1,
                })
                .sum::<usize>();
        }
        times.sort();
        let p99 = times[times.len() * 99 / 100];
        assert!(
            p99 < budget,
            "{kind:?}: layout p99 {p99:?} exceeds {budget:?}"
        );
        // Bounded by the pixels, not by the 4M points.
        assert!(prims < 60_000, "{kind:?}: {prims} points to paint");
    }
}
