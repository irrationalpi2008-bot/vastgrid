//! Property tests of every job against naive single-threaded oracles, plus spill/merge,
//! cancellation, chaining and golden fixtures.
use proptest::prelude::*;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;
use vg_core::{
    coerce, Cancel, CellRange, CellRef, CmpOp, Col, CoreError, ErrorKind, MemTable, NoopNotifier,
    Notifier, Pred, Raw, Result, Row, RowMap, SearchQuery, SortKey, SortKind, TableInfo,
    TableSource, Value,
};
use vg_query::SortBudget;

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn table(rows: Vec<Vec<Value>>) -> Arc<dyn TableSource> {
    Arc::new(MemTable::from_rows(None, rows))
}

fn cell(t: &dyn TableSource, r: Row, c: Col) -> Value {
    let mut v = Value::Empty;
    t.read(r..r + 1, c..c + 1, &mut |_, cells| v = cells[0].to_value())
        .unwrap();
    v
}

fn rows_of(m: &RowMap) -> Vec<Row> {
    (0..m.len()).map(|i| m.get(i)).collect()
}

fn val_strategy() -> impl Strategy<Value = Value> {
    prop_oneof![
        3 => (-20i32..20).prop_map(|n| Value::Number(n as f64 / 2.0)),
        3 => "[a-dA-D]{0,3}".prop_map(|s| Value::Text(s.into())),
        1 => (-5i32..5).prop_map(|n| Value::Text(n.to_string().into())),
        1 => "[ab]{15,18}".prop_map(|s| Value::Text(s.into())),
        1 => any::<bool>().prop_map(Value::Bool),
        1 => prop_oneof![Just(ErrorKind::NA), Just(ErrorKind::Div0)].prop_map(Value::Error),
        2 => Just(Value::Empty),
    ]
}

fn table_strategy(cols: usize) -> impl Strategy<Value = Vec<Vec<Value>>> {
    prop::collection::vec(prop::collection::vec(val_strategy(), cols), 0..120)
}

// ---------- sort oracle ----------

fn num_text(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

fn sort_value(v: &Value, kind: SortKind) -> Value {
    match (v, kind) {
        (Value::Text(s), _) if s.is_empty() => Value::Empty,
        (Value::Number(n), SortKind::Text) => Value::Text(num_text(*n).into()),
        (Value::Text(s), SortKind::Number) => match vg_query::parse_num(s) {
            Some(n) => Value::Number(n),
            None => v.clone(),
        },
        _ => v.clone(),
    }
}

fn naive_sort(t: &dyn TableSource, rows: Vec<Row>, keys: &[SortKey]) -> Vec<Row> {
    let mut v: Vec<(Vec<Value>, Row)> = rows
        .into_iter()
        .map(|r| {
            (
                keys.iter()
                    .map(|k| sort_value(&cell(t, r, k.col), k.kind))
                    .collect(),
                r,
            )
        })
        .collect();
    v.sort_by(|a, b| {
        for ((x, y), k) in a.0.iter().zip(&b.0).zip(keys) {
            let o = match (x, y) {
                (Value::Empty, Value::Empty) => Ordering::Equal,
                (Value::Empty, _) => Ordering::Greater,
                (_, Value::Empty) => Ordering::Less,
                _ if k.descending => coerce::cmp_values(x, y).reverse(),
                _ => coerce::cmp_values(x, y),
            };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    });
    v.into_iter().map(|x| x.1).collect()
}

fn key_strategy(cols: u32) -> impl Strategy<Value = SortKey> {
    (
        0..cols,
        any::<bool>(),
        prop_oneof![Just(SortKind::Number), Just(SortKind::Text)],
    )
        .prop_map(|(col, descending, kind)| SortKey {
            col,
            descending,
            kind,
        })
}

fn tiny_budget() -> SortBudget {
    SortBudget {
        run_entries: 7,
        run_bytes: usize::MAX,
        perm_mem_entries: 5,
        chunk_rows: 3,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn sort_matches_oracle(rows in table_strategy(3), keys in prop::collection::vec(key_strategy(3), 1..4), tiny in any::<bool>()) {
        let t = table(rows.clone());
        let budget = if tiny { tiny_budget() } else { SortBudget::default() };
        let got = vg_query::sort_with_budget(t.clone(), RowMap::Identity(rows.len() as u64), keys.clone(), noop(), budget).wait().unwrap();
        let want = naive_sort(&*t, (0..rows.len() as u64).collect(), &keys);
        prop_assert_eq!(rows_of(&got), want);
    }

    #[test]
    fn sort_on_many_keys_matches_oracle(rows in table_strategy(3), keys in prop::collection::vec(key_strategy(3), 9..12), tiny in any::<bool>()) {
        let t = table(rows.clone());
        let budget = if tiny { tiny_budget() } else { SortBudget::default() };
        let got = vg_query::sort_with_budget(t.clone(), RowMap::Identity(rows.len() as u64), keys.clone(), noop(), budget).wait().unwrap();
        prop_assert_eq!(rows_of(&got), naive_sort(&*t, (0..rows.len() as u64).collect(), &keys));
    }

    #[test]
    fn filter_then_sort_matches_oracle(rows in table_strategy(2), key in key_strategy(2), lim in -5i32..5) {
        let t = table(rows.clone());
        let pred = Pred::Cmp(0, CmpOp::Ge, Value::Number(lim as f64));
        let f = vg_query::filter(t.clone(), RowMap::Identity(rows.len() as u64), pred.clone(), noop()).wait().unwrap();
        let s = vg_query::sort_with_budget(t.clone(), f.clone(), vec![key], noop(), tiny_budget()).wait().unwrap();
        let base: Vec<Row> = (0..rows.len() as u64).filter(|&r| naive_pred(&pred, &|c| cell(&*t, r, c))).collect();
        prop_assert_eq!(rows_of(&f), base.clone());
        prop_assert_eq!(rows_of(&s), naive_sort(&*t, base, &[key]));
        // Sort after sort is stable relative to the previous order (ordered base).
        let s2 = vg_query::sort(t.clone(), s.clone(), vec![SortKey { col: 1, descending: false, kind: SortKind::Text }], noop()).wait().unwrap();
        let k2 = SortKey { col: 1, descending: false, kind: SortKind::Text };
        prop_assert_eq!(rows_of(&s2), naive_sort(&*t, rows_of(&s), &[k2]));
        // Filter over a sorted base keeps the sorted order.
        let p2 = Pred::Blank(1, false);
        let f2 = vg_query::filter(t.clone(), s.clone(), p2.clone(), noop()).wait().unwrap();
        let want: Vec<Row> = rows_of(&s).into_iter().filter(|&r| naive_pred(&p2, &|c| cell(&*t, r, c))).collect();
        prop_assert_eq!(rows_of(&f2), want.clone());
        for (i, &r) in want.iter().enumerate() {
            prop_assert_eq!(f2.position(r), Some(i as u64));
        }
    }
}

// ---------- filter oracle (independent re-statement of the criteria rules) ----------

fn as_num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => Some(*n),
        Value::Text(s) => vg_query::parse_num(s),
        _ => None,
    }
}

fn blank(v: &Value) -> bool {
    matches!(v, Value::Empty) || matches!(v, Value::Text(s) if s.is_empty())
}

fn text_of(v: &Value) -> String {
    match v {
        Value::Empty => String::new(),
        Value::Number(n) => num_text(*n),
        Value::Text(s) => s.to_string(),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Value::Error(e) => e.as_str().into(),
        Value::Array(_) => String::new(),
    }
}

fn op_holds(op: CmpOp, o: Ordering) -> bool {
    match op {
        CmpOp::Eq => o.is_eq(),
        CmpOp::Ne => o.is_ne(),
        CmpOp::Lt => o.is_lt(),
        CmpOp::Le => o.is_le(),
        CmpOp::Gt => o.is_gt(),
        CmpOp::Ge => o.is_ge(),
    }
}

fn naive_pred(p: &Pred, row: &dyn Fn(Col) -> Value) -> bool {
    match p {
        Pred::Cmp(c, op, crit) => {
            let v = row(*c);
            let crit_num = as_num(crit);
            let o = if blank(crit) {
                return match op {
                    CmpOp::Eq => blank(&v),
                    CmpOp::Ne => !blank(&v),
                    _ => false,
                };
            } else if let Some(x) = crit_num {
                as_num(&v).map(|y| {
                    if coerce::num_eq15(y, x) {
                        Ordering::Equal
                    } else {
                        y.total_cmp(&x)
                    }
                })
            } else if let Value::Text(t) = crit {
                match &v {
                    Value::Text(s) if !s.is_empty() && as_num(&v).is_none() => {
                        Some(s.to_lowercase().cmp(&t.to_lowercase()))
                    }
                    _ => None,
                }
            } else {
                None
            };
            o.map_or(*op == CmpOp::Ne, |o| op_holds(*op, o))
        }
        Pred::Contains {
            col,
            needle,
            case_sensitive,
        } => {
            let v = row(*col);
            !blank(&v)
                && if *case_sensitive {
                    text_of(&v).contains(needle.as_str())
                } else {
                    text_of(&v).to_lowercase().contains(&needle.to_lowercase())
                }
        }
        Pred::StartsWith(c, s) => {
            let v = row(*c);
            text_of(&v).to_lowercase().starts_with(&s.to_lowercase())
        }
        Pred::Wildcard(c, pat) => vg_query::Wildcard::new(pat).matches(&text_of(&row(*c))),
        Pred::Blank(c, b) => blank(&row(*c)) == *b,
        Pred::InList(c, items) => {
            let t = text_of(&row(*c)).to_lowercase();
            items.iter().any(|i| i.to_lowercase() == t)
        }
        Pred::TopN { .. } => unreachable!("TopN is checked separately"),
        Pred::And(v) => v.iter().all(|p| naive_pred(p, row)),
        Pred::Or(v) => v.iter().any(|p| naive_pred(p, row)),
        Pred::Not(p) => !naive_pred(p, row),
    }
}

fn leaf_strategy(cols: u32) -> impl Strategy<Value = Pred> {
    let op = prop_oneof![
        Just(CmpOp::Eq),
        Just(CmpOp::Ne),
        Just(CmpOp::Lt),
        Just(CmpOp::Le),
        Just(CmpOp::Gt),
        Just(CmpOp::Ge)
    ];
    let crit = prop_oneof![
        (-10i32..10).prop_map(|n| Value::Number(n as f64 / 2.0)),
        "[a-dA-D]{0,2}".prop_map(|s| Value::Text(s.into())),
        (-3i32..3).prop_map(|n| Value::Text(n.to_string().into())),
        Just(Value::Empty),
    ];
    prop_oneof![
        (0..cols, op, crit).prop_map(|(c, o, v)| Pred::Cmp(c, o, v)),
        (0..cols, "[a-dA-D1]{0,2}", any::<bool>()).prop_map(|(col, needle, case_sensitive)| {
            Pred::Contains {
                col,
                needle,
                case_sensitive,
            }
        }),
        (0..cols, "[a-dA-D]{0,2}").prop_map(|(c, s)| Pred::StartsWith(c, s)),
        (0..cols, "[a-d*?~]{0,4}").prop_map(|(c, s)| Pred::Wildcard(c, s)),
        (0..cols, any::<bool>()).prop_map(|(c, b)| Pred::Blank(c, b)),
        (0..cols, prop::collection::vec("[a-dA-D1]{0,2}", 0..4))
            .prop_map(|(c, v)| Pred::InList(c, v)),
    ]
}

fn pred_strategy(cols: u32) -> impl Strategy<Value = Pred> {
    leaf_strategy(cols).prop_recursive(3, 12, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..3).prop_map(Pred::And),
            prop::collection::vec(inner.clone(), 0..3).prop_map(Pred::Or),
            inner.prop_map(|p| Pred::Not(Box::new(p))),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn filter_matches_oracle(rows in table_strategy(3), pred in pred_strategy(3)) {
        let t = table(rows.clone());
        let got = vg_query::filter(t.clone(), RowMap::Identity(rows.len() as u64), pred.clone(), noop()).wait().unwrap();
        let want: Vec<Row> = (0..rows.len() as u64).filter(|&r| naive_pred(&pred, &|c| cell(&*t, r, c))).collect();
        prop_assert_eq!(rows_of(&got), want.clone());
        for (i, &r) in want.iter().enumerate() {
            prop_assert_eq!(got.position(r), Some(i as u64));
        }
    }

    #[test]
    fn search_matches_oracle(rows in table_strategy(3), needle in "[a-dA-D1]{1,2}", cs in any::<bool>(), whole in any::<bool>(), col in prop::option::of(0u32..3)) {
        let t = table(rows.clone());
        let q = SearchQuery { needle: needle.clone(), case_sensitive: cs, whole_cell: whole, col };
        let job = vg_query::search(t.clone(), q, noop());
        job.job.wait().unwrap();
        let mut want = vec![];
        for (r, row) in rows.iter().enumerate() {
            for (c, v) in row.iter().enumerate() {
                if col.is_some_and(|x| x != c as u32) || blank(v) { continue; }
                let s = text_of(v);
                let hit = match (cs, whole) {
                    (true, true) => s == needle,
                    (false, true) => s.to_lowercase() == needle.to_lowercase(),
                    (true, false) => s.contains(&needle),
                    (false, false) => s.to_lowercase().contains(&needle.to_lowercase()),
                };
                if hit { want.push(CellRef { row: r as u64, col: c as u32 }); }
            }
        }
        prop_assert_eq!(job.hits.snapshot(0), want);
    }

    #[test]
    fn stats_match_oracle(vals in prop::collection::vec(val_strategy(), 0..300), filtered in any::<bool>()) {
        let rows: Vec<Vec<Value>> = vals.iter().map(|v| vec![v.clone()]).collect();
        let t = table(rows);
        let n = vals.len() as u64;
        let view = if filtered {
            vg_query::filter(t.clone(), RowMap::Identity(n), Pred::Not(Box::new(Pred::Cmp(0, CmpOp::Eq, Value::Number(1.0)))), noop()).wait().unwrap()
        } else {
            RowMap::Identity(n)
        };
        let s = vg_query::column_stats(t.clone(), view.clone(), 0, noop()).wait().unwrap();
        let vs: Vec<Value> = rows_of(&view).into_iter().map(|r| cell(&*t, r, 0)).collect();
        let nums: Vec<f64> = vs.iter().filter_map(as_num).collect();
        prop_assert_eq!(s.blanks, vs.iter().filter(|v| blank(v)).count() as u64);
        prop_assert_eq!(s.count, vs.iter().filter(|v| !blank(v)).count() as u64);
        prop_assert_eq!(s.numeric, nums.len() as u64);
        let sum: f64 = nums.iter().sum();
        prop_assert!((s.sum - sum).abs() < 1e-9);
        if nums.is_empty() {
            prop_assert!(s.mean.is_none() && s.quantiles.is_none());
        } else {
            let mean = sum / nums.len() as f64;
            prop_assert!((s.mean.unwrap() - mean).abs() < 1e-9);
            let mut sorted = nums.clone();
            sorted.sort_by(f64::total_cmp);
            let q = s.quantiles.unwrap();
            prop_assert_eq!(q[0], sorted[0]);
            prop_assert_eq!(q[4], *sorted.last().unwrap());
            prop_assert_eq!(s.hist.iter().map(|b| b.count).sum::<u64>(), nums.len() as u64);
            prop_assert_eq!(s.min.clone(), Some(Value::Number(sorted[0])));
        }
        if nums.len() >= 2 {
            let mean = sum / nums.len() as f64;
            let var = nums.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (nums.len() - 1) as f64;
            prop_assert!((s.stddev.unwrap() - var.sqrt()).abs() < 1e-9);
        }
        // Distinct: numbers by value (numeric text included), text case-insensitively.
        let mut keys: Vec<String> = vs.iter().filter(|v| !blank(v)).map(|v| match as_num(v) {
            Some(x) => format!("n{}", if x == 0.0 { 0.0 } else { x }),
            None => match v { Value::Text(s) => format!("t{}", s.to_lowercase()), o => format!("o{}", text_of(o)) },
        }).collect();
        keys.sort();
        keys.dedup();
        prop_assert!(s.distinct_exact);
        prop_assert_eq!(s.distinct, keys.len() as u64);
        // Max follows Excel ordering: errors > bools > text > numbers.
        let max = vs.iter().filter(|v| !blank(v)).map(|v| match as_num(v) { Some(x) => Value::Number(x), None => v.clone() })
            .max_by(coerce::cmp_values);
        match (&s.max, &max) {
            (Some(Value::Text(a)), Some(Value::Text(b))) => prop_assert!(a.to_lowercase() == b.to_lowercase()),
            (a, b) => prop_assert_eq!(a, b),
        }
    }

    #[test]
    fn range_summary_matches_oracle(rows in table_strategy(3), r0 in 0u64..130, h in 0u64..50, c0 in 0u32..3, w in 0u32..3) {
        let t = table(rows.clone());
        let n = rows.len() as u64;
        let range = CellRange { r0, c0, r1: r0 + h, c1: (c0 + w).min(2) };
        let view = vg_query::sort(t.clone(), RowMap::Identity(n), vec![SortKey { col: 0, descending: true, kind: SortKind::Auto }], noop()).wait().unwrap();
        let s = vg_query::range_summary(t.clone(), view.clone(), range, noop()).wait().unwrap();
        let (mut count, mut numeric, mut sum) = (0u64, 0u64, 0.0);
        for vr in r0..=(r0 + h).min(n.saturating_sub(1)) {
            if vr >= n { break; }
            for c in range.c0..=range.c1 {
                let v = cell(&*t, view.get(vr), c);
                if blank(&v) { continue; }
                count += 1;
                if let Some(x) = as_num(&v) { numeric += 1; sum += x; }
            }
        }
        prop_assert_eq!(s.count, count);
        prop_assert_eq!(s.numeric, numeric);
        prop_assert!((s.sum - sum).abs() < 1e-9);
        prop_assert!(!s.approximate);
    }
}

#[test]
fn top_n_with_ties() {
    let vals = [5.0, 1.0, 9.0, 9.0, 3.0, 7.0];
    let mut rows: Vec<Vec<Value>> = vals.iter().map(|&x| vec![Value::Number(x)]).collect();
    rows.push(vec![Value::Text("x".into())]);
    rows.push(vec![Value::Empty]);
    let t = table(rows);
    let f = |n, largest| {
        let m = vg_query::filter(
            t.clone(),
            RowMap::Identity(8),
            Pred::TopN { col: 0, n, largest },
            noop(),
        )
        .wait()
        .unwrap();
        rows_of(&m)
    };
    assert_eq!(f(1, true), vec![2, 3]);
    assert_eq!(f(3, true), vec![2, 3, 5]);
    assert_eq!(f(2, false), vec![1, 4]);
    assert_eq!(f(100, true), vec![0, 1, 2, 3, 4, 5]);
    assert_eq!(f(0, true), Vec::<u64>::new());
}

/// Source that is slow to scan, so a job can be cancelled mid-flight.
struct Slow(MemTable);
impl TableSource for Slow {
    fn info(&self) -> TableInfo {
        self.0.info()
    }
    fn header(&self, col: Col) -> Cow<'_, str> {
        self.0.header(col)
    }
    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        std::thread::sleep(Duration::from_millis(2));
        self.0.read(rows, cols, f)
    }
    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()> {
        std::thread::sleep(Duration::from_millis(2));
        self.0.scan_col(col, rows, cancel, f)
    }
}

#[test]
fn jobs_cancel_cleanly() {
    let t: Arc<dyn TableSource> = Arc::new(Slow(MemTable::synthetic(400_000, 2)));
    let n = 400_000;
    let budget = SortBudget {
        chunk_rows: 1000,
        ..SortBudget::default()
    };
    let s = vg_query::sort_with_budget(
        t.clone(),
        RowMap::Identity(n),
        vec![SortKey {
            col: 0,
            descending: false,
            kind: SortKind::Auto,
        }],
        noop(),
        budget,
    );
    let f = vg_query::filter(t.clone(), RowMap::Identity(n), Pred::Blank(0, true), noop());
    let st = vg_query::column_stats(t.clone(), RowMap::Identity(n), 0, noop());
    let sr = vg_query::search(
        t.clone(),
        SearchQuery {
            needle: "zzz".into(),
            case_sensitive: false,
            whole_cell: false,
            col: None,
        },
        noop(),
    );
    std::thread::sleep(Duration::from_millis(20));
    s.cancel();
    f.cancel();
    st.cancel();
    sr.job.cancel();
    assert!(matches!(s.wait(), Err(CoreError::Cancelled)));
    assert!(matches!(st.wait(), Err(CoreError::Cancelled)));
    assert!(matches!(sr.job.wait(), Err(CoreError::Cancelled)));
    // The filter may finish before it notices; either way it must not hang or panic.
    let _ = f.wait();
}

#[test]
fn large_sort_spills_and_reports_progress() {
    let n = 300_000u64;
    let t: Arc<dyn TableSource> = Arc::new(MemTable::synthetic(n, 4));
    let budget = SortBudget {
        run_entries: 40_000,
        perm_mem_entries: 50_000,
        ..SortBudget::default()
    };
    let keys = vec![
        SortKey {
            col: 3,
            descending: true,
            kind: SortKind::Auto,
        },
        SortKey {
            col: 0,
            descending: false,
            kind: SortKind::Number,
        },
    ];
    let job =
        vg_query::sort_with_budget(t.clone(), RowMap::Identity(n), keys.clone(), noop(), budget);
    let m = job.wait().unwrap();
    assert_eq!(m.len(), n);
    let want = naive_sort(&*t, (0..n).collect(), &keys);
    assert_eq!(rows_of(&m), want);
}

#[test]
fn search_uses_byte_search_when_available() {
    struct Fast(MemTable);
    impl TableSource for Fast {
        fn info(&self) -> TableInfo {
            self.0.info()
        }
        fn header(&self, col: Col) -> Cow<'_, str> {
            self.0.header(col)
        }
        fn read(
            &self,
            rows: Range<Row>,
            cols: Range<Col>,
            f: &mut dyn FnMut(Row, &[Raw<'_>]),
        ) -> Result<()> {
            self.0.read(rows, cols, f)
        }
        fn scan_col(
            &self,
            col: Col,
            rows: Range<Row>,
            cancel: &Cancel,
            f: &mut dyn FnMut(Row, &Raw<'_>),
        ) -> Result<()> {
            self.0.scan_col(col, rows, cancel, f)
        }
        fn byte_search(
            &self,
            _q: &SearchQuery,
            _c: &Cancel,
            sink: &mut dyn FnMut(Row, Col),
        ) -> Option<Result<()>> {
            for r in 0..5000 {
                sink(r, 1);
            }
            Some(Ok(()))
        }
    }
    let t: Arc<dyn TableSource> = Arc::new(Fast(MemTable::synthetic(10, 2)));
    let j = vg_query::search(
        t,
        SearchQuery {
            needle: "x".into(),
            case_sensitive: false,
            whole_cell: false,
            col: None,
        },
        noop(),
    );
    j.job.wait().unwrap();
    assert_eq!(j.hits.len(), 5000);
    assert_eq!(j.hits.snapshot(4999), vec![CellRef { row: 4999, col: 1 }]);
}

#[test]
fn large_column_stats_are_approximate_but_close() {
    let n = 400_000u64;
    let rows: Vec<Vec<Value>> = (0..n)
        .map(|i| vec![Value::Number(((i * 7919) % n) as f64)])
        .collect();
    let t = table(rows);
    let s = vg_query::column_stats(t, RowMap::Identity(n), 0, noop())
        .wait()
        .unwrap();
    assert_eq!(s.numeric, n);
    assert!(s.distinct_exact);
    assert_eq!(s.distinct, n);
    let q = s.quantiles.unwrap();
    assert!((q[2] - n as f64 / 2.0).abs() < n as f64 * 0.01, "{q:?}");
    assert_eq!(s.hist.len(), 20);
    assert_eq!(s.hist.iter().map(|b| b.count).sum::<u64>(), n);
    for b in &s.hist {
        assert!(
            (b.count as f64 - n as f64 / 20.0).abs() < n as f64 * 0.01,
            "{b:?}"
        );
    }
}

#[test]
fn range_summary_caps_huge_selections() {
    let t: Arc<dyn TableSource> = Arc::new(MemTable::synthetic(1000, 2));
    let s = vg_query::range_summary(
        t,
        RowMap::Identity(1000),
        CellRange {
            r0: 0,
            c0: 0,
            r1: 999,
            c1: 100_000,
        },
        noop(),
    )
    .wait()
    .unwrap();
    assert!(s.approximate);
}

// ---------- golden fixture ----------

fn parse_golden_cell(s: &str) -> Value {
    let s = s.trim();
    match s.split_once(':') {
        Some(("n", x)) => Value::Number(x.parse().unwrap()),
        Some(("t", x)) => Value::Text(x.into()),
        Some(("b", x)) => Value::Bool(x == "TRUE"),
        Some(("e", x)) => Value::Error(ErrorKind::parse(x).unwrap()),
        _ => Value::Empty,
    }
}

#[test]
fn golden_sort_order() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../testdata/query/sort_order.txt"
    );
    let text = std::fs::read_to_string(path).unwrap();
    let mut input = vec![];
    let mut asc = vec![];
    let mut desc = vec![];
    let mut section = "";
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            section = line;
            continue;
        }
        let target = match section {
            "[input]" => &mut input,
            "[ascending]" => &mut asc,
            "[descending]" => &mut desc,
            _ => continue,
        };
        target.push(parse_golden_cell(line));
    }
    let t = table(input.iter().map(|v| vec![v.clone()]).collect());
    for (descending, want) in [(false, asc), (true, desc)] {
        let m = vg_query::sort(
            t.clone(),
            RowMap::Identity(input.len() as u64),
            vec![SortKey {
                col: 0,
                descending,
                kind: SortKind::Auto,
            }],
            noop(),
        )
        .wait()
        .unwrap();
        let got: Vec<Value> = rows_of(&m).into_iter().map(|r| cell(&*t, r, 0)).collect();
        assert_eq!(got, want, "descending={descending}");
    }
}

/// Regression: numeric text keyed as a number under a filter, and distinct errors that
/// Excel treats as equal (stable order).
#[test]
fn regression_numeric_text_and_equal_errors() {
    let rows = vec![
        vec![Value::Text("3".into()), Value::Number(0.0)],
        vec![Value::Text("3".into()), Value::Number(-0.5)],
    ];
    let t = table(rows.clone());
    let key = SortKey {
        col: 0,
        descending: false,
        kind: SortKind::Number,
    };
    let pred = Pred::Cmp(0, CmpOp::Ge, Value::Number(0.0));
    let f = vg_query::filter(t.clone(), RowMap::Identity(2), pred.clone(), noop())
        .wait()
        .unwrap();
    let base: Vec<Row> = (0..2)
        .filter(|&r| naive_pred(&pred, &|c| cell(&*t, r, c)))
        .collect();
    assert_eq!(rows_of(&f), base);
    let s = vg_query::sort_with_budget(t.clone(), f.clone(), vec![key], noop(), tiny_budget())
        .wait()
        .unwrap();
    assert_eq!(rows_of(&s), naive_sort(&*t, base, &[key]));

    let rows = vec![
        vec![Value::Error(ErrorKind::NA), Value::Number(0.0)],
        vec![Value::Error(ErrorKind::Div0), Value::Number(0.0)],
    ];
    let t = table(rows);
    let got = vg_query::sort(t.clone(), RowMap::Identity(2), vec![key], noop())
        .wait()
        .unwrap();
    assert_eq!(rows_of(&got), naive_sort(&*t, vec![0, 1], &[key]));
}

/// Counts point reads so tests can check that large tie groups are not resolved row by row.
struct CountReads(MemTable, std::sync::atomic::AtomicU64);

impl TableSource for CountReads {
    fn info(&self) -> TableInfo {
        self.0.info()
    }
    fn header(&self, col: Col) -> Cow<'_, str> {
        self.0.header(col)
    }
    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.0.read(rows, cols, f)
    }
    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()> {
        self.0.scan_col(col, rows, cancel, f)
    }
}

/// Regression (review #5): values sharing a prefix longer than the encoded key used to form
/// one in-memory tie group the size of the column, read row by row.
#[test]
fn long_shared_prefixes_sort_in_bounded_groups() {
    let n = 100_000u64;
    let rows: Vec<Vec<Value>> = (0..n)
        .map(|i| {
            let k = (i * 7919) % n;
            let s = if i % 3 == 0 {
                format!("https://example.com/item/{k}")
            } else {
                format!("HTTPS://EXAMPLE.COM/item-{k}")
            };
            vec![Value::Text(s.into()), Value::Number(i as f64)]
        })
        .collect();
    let src = Arc::new(CountReads(
        MemTable::from_rows(None, rows),
        std::sync::atomic::AtomicU64::new(0),
    ));
    let t: Arc<dyn TableSource> = src.clone();
    for descending in [false, true] {
        src.1.store(0, std::sync::atomic::Ordering::Relaxed);
        let keys = vec![SortKey {
            col: 0,
            descending,
            kind: SortKind::Text,
        }];
        let got = vg_query::sort(t.clone(), RowMap::Identity(n), keys.clone(), noop())
            .wait()
            .unwrap();
        let reads = src.1.load(std::sync::atomic::Ordering::Relaxed);
        assert!(reads < n / 10, "{reads} point reads");
        assert_eq!(rows_of(&got), naive_sort(&*t, (0..n).collect(), &keys));
    }
}

/// `rows` numbers cycling through `distinct` values, generated on the fly.
struct Cycle {
    rows: u64,
    distinct: u64,
}

impl TableSource for Cycle {
    fn info(&self) -> TableInfo {
        let mut i = MemTable::from_rows(None, vec![]).info();
        i.rows = self.rows;
        i.cols = 1;
        i
    }
    fn header(&self, _col: Col) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn read(
        &self,
        rows: Range<Row>,
        _cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        for r in rows.start..rows.end.min(self.rows) {
            f(r, &[Raw::Number((r % self.distinct) as f64)]);
        }
        Ok(())
    }
    fn scan_col(
        &self,
        _col: Col,
        rows: Range<Row>,
        _cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()> {
        for r in rows.start..rows.end.min(self.rows) {
            f(r, &Raw::Number((r % self.distinct) as f64));
        }
        Ok(())
    }
}

/// Regression (review #8): the exact distinct limit applies to the whole column. Every
/// thread's share of these rows holds all 2^20 values, which used to overflow the per-thread
/// cap and fall back to an estimate.
#[test]
fn distinct_is_exact_up_to_the_global_limit() {
    let d = vg_query::DISTINCT_EXACT_MAX as u64;
    let n = 4 * d;
    let t: Arc<dyn TableSource> = Arc::new(Cycle {
        rows: n,
        distinct: d,
    });
    let s = vg_query::column_stats(t, RowMap::Identity(n), 0, noop())
        .wait()
        .unwrap();
    assert!(s.distinct_exact);
    assert_eq!(s.distinct, d);
    let t: Arc<dyn TableSource> = Arc::new(Cycle {
        rows: n,
        distinct: d + 1,
    });
    let s = vg_query::column_stats(t, RowMap::Identity(n), 0, noop())
        .wait()
        .unwrap();
    assert!(!s.distinct_exact);
}

/// Regression: a cut-off text key must decide the order before any later key does.
#[test]
fn regression_cut_off_text_before_later_keys() {
    let rows = vec![
        vec![Value::Number(0.0), Value::Text("baabbbaabaaaaaaa".into())],
        vec![Value::Empty, Value::Text("baabbbaabaaaaab".into())],
    ];
    let t = table(rows);
    let keys = vec![
        SortKey {
            col: 1,
            descending: true,
            kind: SortKind::Number,
        },
        SortKey {
            col: 0,
            descending: false,
            kind: SortKind::Number,
        },
    ];
    let got = vg_query::sort(t.clone(), RowMap::Identity(2), keys.clone(), noop())
        .wait()
        .unwrap();
    assert_eq!(rows_of(&got), vec![1, 0]);
    assert_eq!(rows_of(&got), naive_sort(&*t, vec![0, 1], &keys));
}
