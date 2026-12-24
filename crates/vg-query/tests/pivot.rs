//! Pivot aggregation against a naive reference (proptest) and over a large generated source
//! (streaming, constant memory per row).
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::time::Instant;
use vg_core::{
    Cancel, CellRange, CoreError, JobCtl, PivotAgg, PivotFilter, PivotRows, PivotSpec, PivotValue,
    Raw, Result, Value,
};
use vg_query::compute_pivot;

/// A source made up on the fly: row `r` (1-based data rows) has region `r % regions`, year
/// `2000 + r % 7` and amount `r % 100`. Holds no cell data.
struct Gen {
    rows: u64,
    regions: u64,
}

const REGIONS: [&str; 6] = ["North", "south", "East", "west", "Centre", "Islands"];

impl PivotRows for Gen {
    fn read_rows(
        &self,
        _sheet: &str,
        range: CellRange,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &[Raw<'_>]),
    ) -> Result<()> {
        let mut cells: Vec<Raw<'_>> = Vec::with_capacity(3);
        for r in range.r0..=range.r1.min(self.rows) {
            if r % 65_536 == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            cells.clear();
            if r == 0 {
                cells.extend([
                    Raw::Text("Region".into()),
                    Raw::Text("Year".into()),
                    Raw::Text("Amount".into()),
                ]);
            } else {
                cells.extend([
                    Raw::Text(REGIONS[(r % self.regions) as usize].into()),
                    Raw::Number((2000 + r % 7) as f64),
                    Raw::Number((r % 100) as f64),
                ]);
            }
            f(r, &cells[range.c0 as usize..=range.c1 as usize]);
        }
        Ok(())
    }
}

/// Streams a few million rows; the output is checked against closed-form totals.
#[test]
fn large_source_streams() {
    let rows = 3_000_000u64;
    let g = Gen { rows, regions: 6 };
    let spec = PivotSpec {
        rows: vec![0],
        cols: vec![1],
        values: vec![PivotValue {
            field: 2,
            agg: PivotAgg::Sum,
        }],
        filters: vec![],
    };
    let ctl = JobCtl::default();
    let t = Instant::now();
    let o = compute_pivot(
        &g,
        "gen",
        CellRange {
            r0: 0,
            c0: 0,
            r1: rows,
            c1: 2,
        },
        &spec,
        &ctl,
    )
    .unwrap();
    let took = t.elapsed();
    assert_eq!(o.layout.records, rows);
    assert_eq!(ctl.progress().done, rows);
    // 6 regions x 7 years, header rows 2, grand total row.
    assert_eq!(o.layout.row_tuples.len(), 6);
    assert_eq!(o.layout.col_tuples.len(), 7);
    assert_eq!(o.cells.len(), 2 + 6 + 1);
    let want: f64 = (1..=rows).map(|r| (r % 100) as f64).sum();
    assert_eq!(o.cells.last().unwrap()[8], Value::Number(want));
    // Generous: a debug build of this test reads well over a million rows a second.
    assert!(took.as_secs() < 60, "{took:?}");
    eprintln!("{rows} rows in {took:?}");
}

#[test]
fn cancel_mid_way() {
    let g = Gen {
        rows: 50_000_000,
        regions: 6,
    };
    let ctl = JobCtl::default();
    let c2 = ctl.clone();
    let h = std::thread::spawn(move || {
        compute_pivot(
            &g,
            "gen",
            CellRange {
                r0: 0,
                c0: 0,
                r1: 50_000_000,
                c1: 2,
            },
            &PivotSpec {
                rows: vec![0],
                ..Default::default()
            },
            &c2,
        )
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    ctl.cancel();
    assert!(matches!(h.join().unwrap(), Err(CoreError::Cancelled)));
}

/// Rows in memory (row 0: headings).
struct Mem(Vec<Vec<Value>>);

impl PivotRows for Mem {
    fn read_rows(
        &self,
        _sheet: &str,
        range: CellRange,
        _cancel: &Cancel,
        f: &mut dyn FnMut(u64, &[Raw<'_>]),
    ) -> Result<()> {
        for r in range.r0..=range.r1.min(self.0.len() as u64 - 1) {
            let cells: Vec<Raw<'_>> = (range.c0..=range.c1)
                .map(|c| Raw::from(&self.0[r as usize][c as usize]))
                .collect();
            f(r, &cells);
        }
        Ok(())
    }
}

fn key(v: &Value) -> String {
    match v {
        Value::Text(t) => format!("t{}", t.to_lowercase()),
        Value::Number(x) => format!("n{x}"),
        Value::Empty => "e".into(),
        v => format!("{v:?}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    /// Each row line's sum and count, and the grand total, match a naive computation.
    #[test]
    fn matches_naive(data in prop::collection::vec(
        (0u8..4, prop::option::of(0i32..50), any::<bool>(), 0u8..3), 0..60)
    ) {
        let names = ["a", "B", "b", "c"];
        let mut rows = vec![vec![
            Value::Text("k".into()), Value::Text("v".into()), Value::Text("f".into()),
        ]];
        for (k, v, txt, f) in &data {
            rows.push(vec![
                Value::Text(names[*k as usize].into()),
                match (v, txt) {
                    (None, _) => Value::Empty,
                    (Some(_), true) => Value::Text("x".into()),
                    (Some(x), false) => Value::Number(f64::from(*x)),
                },
                Value::Number(f64::from(*f)),
            ]);
        }
        let m = Mem(rows.clone());
        let spec = PivotSpec {
            rows: vec![0],
            cols: vec![],
            values: vec![
                PivotValue { field: 1, agg: PivotAgg::Sum },
                PivotValue { field: 1, agg: PivotAgg::Count },
            ],
            filters: vec![PivotFilter { field: 2, hidden: vec!["2".into()] }],
        };
        let range = CellRange { r0: 0, c0: 0, r1: rows.len() as u64 - 1, c1: 2 };
        let o = compute_pivot(&m, "s", range, &spec, &JobCtl::default()).unwrap();
        let mut want: BTreeMap<String, (f64, f64)> = BTreeMap::new();
        for r in &rows[1..] {
            if r[2] == Value::Number(2.0) {
                continue;
            }
            let e = want.entry(key(&r[0])).or_default();
            if let Value::Number(x) = r[1] { e.0 += x; }
            if r[1] != Value::Empty { e.1 += 1.0; }
        }
        let body = &o.cells[o.page_rows as usize + 1..];
        prop_assert_eq!(body.len(), want.len() + 1);
        for line in &body[..want.len()] {
            let w = want[&key(&line[0])];
            let cnt = if w.1 == 0.0 { Value::Empty } else { Value::Number(w.1) };
            let sum = if w.1 == 0.0 { Value::Empty } else { Value::Number(w.0) };
            prop_assert_eq!(&line[1], &sum);
            prop_assert_eq!(&line[2], &cnt);
        }
        let total: f64 = want.values().map(|w| w.1).sum();
        let grand = &body[want.len()];
        prop_assert_eq!(&grand[2], &if total == 0.0 { Value::Empty } else { Value::Number(total) });
    }
}
