//! Criterion bench of the pivot aggregation over a procedurally generated 10M-row source (no
//! memory for cell data). Run with `cargo bench -p vg-query --bench pivot`; not part of
//! `cargo test`.
use criterion::{criterion_group, criterion_main, Criterion};
use vg_core::{
    Cancel, CellRange, CoreError, JobCtl, PivotAgg, PivotRows, PivotSpec, PivotValue, Raw, Result,
};

const ROWS: u64 = 10_000_000;
const WORDS: [&str; 8] = [
    "alpha", "Bravo", "charlie", "delta", "Echo", "foxtrot", "golf", "hotel",
];

/// Column 0: one of 8 words, column 1: one of 12 numbers, column 2: an amount.
struct Gen;

impl PivotRows for Gen {
    fn read_rows(
        &self,
        _sheet: &str,
        range: CellRange,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &[Raw<'_>]),
    ) -> Result<()> {
        let mut cells: Vec<Raw<'_>> = Vec::with_capacity(3);
        for r in range.r0..=range.r1.min(ROWS) {
            if r % 65_536 == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            cells.clear();
            let h = r.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            cells.extend([
                Raw::Text(WORDS[(h >> 61) as usize].into()),
                Raw::Number(((h >> 40) % 12) as f64),
                Raw::Number((h >> 44) as f64 / 7.0),
            ]);
            f(r, &cells);
        }
        Ok(())
    }
}

fn bench(c: &mut Criterion) {
    let mut g = c.benchmark_group("pivot");
    g.sample_size(10);
    let spec = PivotSpec {
        rows: vec![0],
        cols: vec![1],
        values: vec![PivotValue {
            field: 2,
            agg: PivotAgg::Sum,
        }],
        filters: vec![],
    };
    g.bench_function("10M rows, 8x12 groups, sum", |b| {
        b.iter(|| {
            vg_query::compute_pivot(
                &Gen,
                "gen",
                CellRange {
                    r0: 0,
                    c0: 0,
                    r1: ROWS,
                    c1: 2,
                },
                &spec,
                &JobCtl::default(),
            )
            .map(|o| o.cells.len())
        })
    });
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
