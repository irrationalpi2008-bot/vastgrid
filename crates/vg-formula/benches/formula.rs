//! Criterion benches (not run by `cargo test`): parse+eval throughput, SUM over 10M rows via
//! `CellProvider::scan`, recalc of a 1M-cell dependency chain.
//! Budgets (ARCHITECTURE.md): parse >= 1M formulas/s, SUM of 10M cells < 100 ms with a
//! parallel provider.
use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use std::sync::Arc;
use std::time::Duration;
use vg_core::{Cancel, CellProvider, CellRange, CellRef, DateSystem, SheetId, Value};
use vg_formula::{eval_with, parse, CalcOptions, Engine, EvalEnv, ParseCtx};

/// Column A holds 0..rows as numbers (columnar, like a typed CSV column scan).
struct Col {
    vals: Vec<f64>,
}

impl CellProvider for Col {
    fn value(&self, _s: SheetId, at: CellRef) -> Value {
        match (at.col, self.vals.get(at.row as usize)) {
            (0, Some(v)) => Value::Number(*v),
            _ => Value::Empty,
        }
    }
    fn scan(
        &self,
        _s: SheetId,
        r: CellRange,
        _c: &Cancel,
        f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> vg_core::Result<()> {
        if r.c0 > 0 {
            return Ok(());
        }
        let end = (r.r1 as usize + 1).min(self.vals.len());
        for (i, v) in self.vals[r.r0 as usize..end].iter().enumerate() {
            if !f(
                CellRef {
                    row: r.r0 + i as u64,
                    col: 0,
                },
                &Value::Number(*v),
            ) {
                break;
            }
        }
        Ok(())
    }
    fn used_range(&self, _s: SheetId) -> CellRange {
        CellRange {
            r0: 0,
            c0: 0,
            r1: self.vals.len().saturating_sub(1) as u64,
            c1: 0,
        }
    }
    fn sheet_id(&self, _n: &str) -> Option<SheetId> {
        Some(SheetId(0))
    }
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }
}

fn env() -> EvalEnv {
    EvalEnv {
        sheet: SheetId(0),
        at: CellRef { row: 0, col: 5 },
        now: Some(45000.0),
        rand: Some(0.5),
    }
}

fn benches(c: &mut Criterion) {
    let reg = vg_fn::default_registry();
    let ctx = ParseCtx {
        sheet: SheetId(0),
        sheet_names: Vec::new(),
    };
    let srcs: Vec<String> = (0..100_000)
        .map(|i| format!("A{}*2+B{}-ROUND(C{}/3,2)", i + 1, i + 1, i + 1))
        .collect();
    let mut g = c.benchmark_group("parse");
    g.throughput(Throughput::Elements(srcs.len() as u64));
    g.bench_function("parse_100k", |b| {
        b.iter(|| {
            for s in &srcs {
                std::hint::black_box(parse(s, &ctx).ok());
            }
        })
    });
    let small = Col {
        vals: (0..1000).map(|x| x as f64).collect(),
    };
    g.bench_function("parse_eval_100k", |b| {
        b.iter(|| {
            for s in &srcs {
                std::hint::black_box(eval_with(s, &small, &reg, &env()));
            }
        })
    });
    g.finish();

    let big = Col {
        vals: (0..10_000_000).map(|x| (x % 1000) as f64).collect(),
    };
    let mut g = c.benchmark_group("sum");
    g.sample_size(10);
    g.throughput(Throughput::Elements(10_000_000));
    g.bench_function("sum_10m_scan", |b| {
        b.iter(|| std::hint::black_box(eval_with("SUM(A:A)", &big, &reg, &env())))
    });
    g.finish();

    let mut g = c.benchmark_group("recalc");
    g.sample_size(10);
    g.measurement_time(Duration::from_secs(20));
    let reg = Arc::new(reg);
    g.bench_function("chain_1m", |b| {
        b.iter(|| {
            let mut e = Engine::new(reg.clone(), CalcOptions::default());
            for r in 1..1_000_000u64 {
                let _ = e.set_formula(SheetId(0), CellRef { row: r, col: 1 }, &format!("B{r}+1"));
            }
            let _ = e.set_formula(SheetId(0), CellRef { row: 0, col: 1 }, "1");
            std::hint::black_box(e.recalc(&small, Duration::from_secs(600), &Cancel::new()))
        })
    });
    g.finish();
}

criterion_group!(formula, benches);
criterion_main!(formula);
