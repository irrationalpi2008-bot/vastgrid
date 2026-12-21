//! Criterion benches (not run by `cargo test`): index throughput on a generated file
//! (`VG_BENCH_MB`, default 256 MB) for the quote-free and quoted paths, random 50 x 30 window
//! reads and a sequential single-column scan. Budgets from the brief are checked loosely and
//! reported on stderr instead of failing, because runner hardware varies.
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, NoopNotifier, TableSource};
use vg_csv::{CsvOptions, CsvTable};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Writes about `mb` megabytes of 12-column CSV; `quoted` adds quoted fields with embedded
/// delimiters, doubled quotes and newlines.
fn generate(path: &Path, mb: usize, quoted: bool) {
    let f = std::fs::File::create(path).unwrap();
    let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut written = 0usize;
    let mut line = Vec::with_capacity(512);
    line.extend_from_slice(b"a,b,c,d,e,f,g,h,i,j,k,l\n");
    let mut row = 0u64;
    while written < mb << 20 {
        for c in 0..12u64 {
            if c > 0 {
                line.push(b',');
            }
            let v = rng.next();
            match (quoted, c % 4) {
                (true, 3) => {
                    line.extend_from_slice(b"\"x, \"\"y\"\"");
                    if v % 8 == 0 {
                        line.push(b'\n');
                    }
                    line.extend_from_slice(format!("{}\"", v % 1000).as_bytes());
                }
                (_, 0) => line.extend_from_slice(row.to_string().as_bytes()),
                (_, 1) => line.extend_from_slice(format!("{}.{}", v % 100_000, v % 100).as_bytes()),
                (_, 2) => line.extend_from_slice(format!("w{}", v % 7919).as_bytes()),
                _ => line.extend_from_slice((v % 1_000_000).to_string().as_bytes()),
            }
        }
        line.push(b'\n');
        w.write_all(&line).unwrap();
        written += line.len();
        line.clear();
        row += 1;
    }
    w.flush().unwrap();
}

fn open(path: &Path) -> Arc<CsvTable> {
    let t = CsvTable::open(path, CsvOptions::default(), Arc::new(NoopNotifier)).unwrap();
    t.wait_indexed();
    t
}

fn files() -> (tempfile::TempDir, usize, PathBuf, PathBuf) {
    let mb: usize = std::env::var("VG_BENCH_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256);
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.csv");
    let quoted = dir.path().join("quoted.csv");
    generate(&plain, mb, false);
    generate(&quoted, mb, true);
    (dir, mb, plain, quoted)
}

fn soft_budget(what: &str, ok: bool, detail: String) {
    if !ok {
        eprintln!("warning: {what} below budget: {detail}");
    }
}

fn benches(c: &mut Criterion) {
    let (_dir, _mb, plain, quoted) = files();
    let mut g = c.benchmark_group("index");
    g.sample_size(10).measurement_time(Duration::from_secs(10));
    for (name, path, budget_gbs) in [("plain", &plain, 1.0), ("quoted", &quoted, 0.5)] {
        let len = std::fs::metadata(path).unwrap().len();
        g.throughput(Throughput::Bytes(len));
        g.bench_with_input(BenchmarkId::new("open_wait", name), path, |b, p| {
            b.iter(|| open(p))
        });
        // Loose budget (the brief's 2 GB/s / 1 GB/s targets assume 8 cores).
        let s = Instant::now();
        drop(open(path));
        let gbs = len as f64 / 1e9 / s.elapsed().as_secs_f64();
        soft_budget(name, gbs >= budget_gbs, format!("{gbs:.2} GB/s"));
    }
    g.finish();

    let t = open(&plain);
    let rows = t.info().rows;
    let mut g = c.benchmark_group("read");
    let mut rng = Rng(42);
    g.bench_function("random_window_50x30", |b| {
        b.iter(|| {
            let start = rng.next() % (rows - 50);
            let mut n = 0;
            t.read(start..start + 50, 0..30, &mut |_, cells| n += cells.len())
                .unwrap();
            n
        })
    });
    let s = Instant::now();
    for _ in 0..1000 {
        let start = rng.next() % (rows - 50);
        t.read(start..start + 50, 0..30, &mut |_, _| {}).unwrap();
    }
    let us = s.elapsed().as_secs_f64() * 1e3;
    soft_budget("random window", us < 200.0, format!("{us:.1} us mean"));
    let len = std::fs::metadata(&plain).unwrap().len();
    g.throughput(Throughput::Bytes(len));
    g.sample_size(10);
    g.bench_function("scan_col", |b| {
        b.iter(|| {
            let mut n = 0u64;
            t.scan_col(5, 0..rows, &Cancel::new(), &mut |_, _| n += 1)
                .unwrap();
            n
        })
    });
    g.finish();
}

criterion_group!(csv, benches);
criterion_main!(csv);
