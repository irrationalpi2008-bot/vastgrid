//! Criterion benches over a procedurally generated 10M-row source (no memory for cell data).
//! Run with `cargo bench -p vg-query`; not part of `cargo test`.
use criterion::{criterion_group, criterion_main, Criterion};
use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;
use vg_core::{
    Cancel, CmpOp, Col, CoreError, DateSystem, NoopNotifier, Notifier, Pred, Progress, Raw, Result,
    Row, RowMap, SortKey, SortKind, TableInfo, TableSource, Value,
};

const ROWS: u64 = 10_000_000;

/// Column 0: pseudo-random numbers; column 1: pseudo-random short text; column 2: URLs that
/// share a 25-byte prefix (worst case for prefix-encoded text keys).
struct Gen;

fn num(r: Row) -> f64 {
    (r.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as f64 / 7.0
}

const WORDS: [&str; 8] = [
    "alpha", "Bravo", "charlie", "delta", "Echo", "foxtrot", "golf", "hotel",
];

impl TableSource for Gen {
    fn info(&self) -> TableInfo {
        TableInfo {
            name: "gen".into(),
            rows: ROWS,
            rows_exact: true,
            cols: 3,
            has_header: false,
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
        let mut buf = Vec::new();
        for r in rows.start..rows.end.min(ROWS) {
            buf.clear();
            for c in cols.clone() {
                buf.push(cell(r, c));
            }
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

fn cell(r: Row, c: Col) -> Raw<'static> {
    match c {
        0 => Raw::Number(num(r)),
        2 => Raw::Text(Cow::Owned(format!(
            "https://example.com/item/{}",
            r.wrapping_mul(0x9E37_79B9_7F4A_7C15) % ROWS
        ))),
        _ => Raw::Text(Cow::Borrowed(WORDS[(num(r) as usize) % WORDS.len()])),
    }
}

fn benches(c: &mut Criterion) {
    let src: Arc<dyn TableSource> = Arc::new(Gen);
    let notify: Arc<dyn Notifier> = Arc::new(NoopNotifier);
    let mut g = c.benchmark_group("query_10m");
    g.sample_size(10);
    for (name, col) in [
        ("sort_numeric", 0),
        ("sort_text", 1),
        ("sort_text_long_prefix", 2),
    ] {
        g.bench_function(name, |b| {
            b.iter(|| {
                let keys = vec![SortKey {
                    col,
                    descending: false,
                    kind: SortKind::Auto,
                }];
                vg_query::sort(src.clone(), RowMap::Identity(ROWS), keys, notify.clone())
                    .wait()
                    .map(|m| m.len())
            })
        });
    }
    g.bench_function("filter_numeric", |b| {
        b.iter(|| {
            let p = Pred::Cmp(0, CmpOp::Gt, Value::Number(1e6));
            vg_query::filter(src.clone(), RowMap::Identity(ROWS), p, notify.clone())
                .wait()
                .map(|m| m.len())
        })
    });
    g.bench_function("stats_numeric", |b| {
        b.iter(|| {
            vg_query::column_stats(src.clone(), RowMap::Identity(ROWS), 0, notify.clone())
                .wait()
                .map(|s| s.count)
        })
    });
    g.finish();
}

criterion_group!(query, benches);
criterion_main!(query);
