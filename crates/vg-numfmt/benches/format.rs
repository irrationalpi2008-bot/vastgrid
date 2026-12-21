//! Throughput of the hot paths: the grid formats ~1,500 cells per frame, the target is
//! >= 5M cells/s for General and #,##0.00.
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use vg_core::{DateSystem, Locale};
use vg_numfmt::*;

fn values() -> Vec<f64> {
    // Deterministic mix of integers, decimals, small and large magnitudes, negatives.
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..10_000)
        .map(|i| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let r = (s >> 11) as f64 / (1u64 << 53) as f64;
            match i % 4 {
                0 => (r * 1e6).floor(),
                1 => r * 1000.0 - 500.0,
                2 => r * 1e-3,
                _ => r * 1e12,
            }
        })
        .collect()
}

fn bench_format(c: &mut Criterion) {
    let loc = Locale::en_us();
    let vals = values();
    let mut g = c.benchmark_group("format_number");
    g.throughput(Throughput::Elements(vals.len() as u64));
    for code in ["General", "#,##0.00", "0.00%", "m/d/yyyy h:mm"] {
        let f = Format::parse(code).unwrap();
        let mut out = Formatted::default();
        g.bench_function(code, |b| {
            b.iter(|| {
                for &x in &vals {
                    format_number_into(&f, black_box(x), DateSystem::Y1900, loc, None, &mut out);
                    black_box(&out.text);
                }
            })
        });
    }
    // General in a narrow column exercises the width-fitting path.
    let f = Format::parse("General").unwrap();
    let mut out = Formatted::default();
    g.bench_function("General width 8", |b| {
        b.iter(|| {
            for &x in &vals {
                format_number_into(&f, black_box(x), DateSystem::Y1900, loc, Some(8), &mut out);
                black_box(&out.text);
            }
        })
    });
    g.finish();
}

fn bench_entry(c: &mut Criterion) {
    let loc = Locale::en_us();
    let inputs = [
        "123", "1,234.5", "$5", "50%", "1/2/2020", "12:30", "hello", "1 1/2", "TRUE", "1E3",
    ];
    let mut g = c.benchmark_group("parse_entry");
    g.throughput(Throughput::Elements(inputs.len() as u64));
    g.bench_function("mixed", |b| {
        b.iter(|| {
            for s in inputs {
                black_box(parse_entry_at(black_box(s), loc, DateSystem::Y1900, 2026));
            }
        })
    });
    g.finish();
}

criterion_group!(benches, bench_format, bench_entry);
criterion_main!(benches);
