//! Pivot layouts (compact, outline, tabular, subtotals), sorting, grouping, "show values as"
//! and the summary functions, over a small source with expected cells written from Excel's
//! rules, and against a naive reference (proptest).
use proptest::prelude::*;
use vg_core::{
    Cancel, CellRange, CoreError, DateSystem, ErrorKind, JobCtl, PivotAgg, PivotBase,
    PivotDateUnit, PivotFieldOptions, PivotFilter, PivotForm, PivotLineKind, PivotOutput,
    PivotRows, PivotShow, PivotSort, PivotSpec, PivotValue, Raw, Result, Value,
};
use vg_query::compute_pivot;

/// Rows in memory (row 0: headings); text dates are `yyyy-mm-dd`.
struct Mem(Vec<Vec<Value>>);

impl PivotRows for Mem {
    fn read_rows(
        &self,
        _sheet: &str,
        range: CellRange,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &[Raw<'_>]),
    ) -> Result<()> {
        for r in range.r0..=range.r1.min(self.0.len() as u64 - 1) {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let cells: Vec<Raw<'_>> = (range.c0..=range.c1)
                .map(|c| Raw::from(&self.0[r as usize][c as usize]))
                .collect();
            f(r, &cells);
        }
        Ok(())
    }

    fn text_date(&self, t: &str) -> Option<f64> {
        let p: Vec<i32> = t.split('-').filter_map(|x| x.parse().ok()).collect();
        let [y, m, d] = p[..] else { return None };
        Some(day(y, m as u8, d as u8))
    }
}

fn day(y: i32, m: u8, d: u8) -> f64 {
    vg_datetime::civil_to_serial(vg_datetime::Civil { y, m, d }, DateSystem::Y1900).unwrap()
}

fn t(s: &str) -> Value {
    Value::Text(s.into())
}
fn n(x: f64) -> Value {
    Value::Number(x)
}
const E: Value = Value::Empty;

fn try_run(m: &Mem, spec: &PivotSpec) -> Result<PivotOutput> {
    let range = CellRange {
        r0: 0,
        c0: 0,
        r1: m.0.len() as u64 - 1,
        c1: m.0[0].len() as u32 - 1,
    };
    compute_pivot(m, "s", range, spec, &JobCtl::default())
}

fn run(m: &Mem, spec: &PivotSpec) -> PivotOutput {
    try_run(m, spec).unwrap()
}

/// The cells as text, one string per row, cells separated by `|`.
fn show(o: &PivotOutput) -> Vec<String> {
    o.cells
        .iter()
        .map(|r| {
            r.iter()
                .map(|v| match v {
                    Value::Empty => String::new(),
                    v => vg_core::item_text(v),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

/// Region, Product, Year, Sales.
fn sales() -> Mem {
    let row = |r: &str, p: &str, y: f64, s: f64| vec![t(r), t(p), n(y), n(s)];
    Mem(vec![
        vec![t("Region"), t("Product"), t("Year"), t("Sales")],
        row("East", "A", 2020.0, 10.0),
        row("East", "B", 2020.0, 20.0),
        row("East", "A", 2021.0, 30.0),
        row("West", "A", 2020.0, 5.0),
        row("West", "B", 2021.0, 35.0),
    ])
}

fn subtotals(fields: &[u32]) -> Vec<PivotFieldOptions> {
    fields
        .iter()
        .map(|&field| PivotFieldOptions {
            field,
            subtotal: true,
            sort: PivotSort::Ascending,
        })
        .collect()
}

fn two_rows(form: PivotForm) -> PivotSpec {
    PivotSpec {
        rows: vec![0, 1],
        values: vec![PivotValue::new(3, PivotAgg::Sum)],
        form,
        options: subtotals(&[0, 1]),
        ..Default::default()
    }
}

#[test]
fn compact_form() {
    let o = run(&sales(), &two_rows(PivotForm::Compact));
    assert_eq!(
        show(&o),
        [
            "Row Labels|Sum of Sales",
            "East|60",
            "A|40",
            "B|20",
            "West|40",
            "A|5",
            "B|35",
            "Grand Total|100",
        ]
    );
    assert_eq!(o.layout.label_cols, 1);
    let depth: Vec<usize> = o.layout.row_lines.iter().map(|l| l.items.len()).collect();
    assert_eq!(depth, [1, 2, 2, 1, 2, 2, 0]);
    // Subtotals below their group.
    let spec = PivotSpec {
        subtotals_below: true,
        ..two_rows(PivotForm::Compact)
    };
    assert_eq!(
        show(&run(&sales(), &spec))[1..5],
        ["East|", "A|40", "B|20", "East Total|60"]
    );
}

#[test]
fn outline_form() {
    let o = run(&sales(), &two_rows(PivotForm::Outline));
    assert_eq!(
        show(&o),
        [
            "Region|Product|Sum of Sales",
            "East||60",
            "|A|40",
            "|B|20",
            "West||40",
            "|A|5",
            "|B|35",
            "Grand Total||100",
        ]
    );
    // Without subtotals the outer lines have no values.
    let spec = PivotSpec {
        options: vec![],
        ..two_rows(PivotForm::Outline)
    };
    assert_eq!(show(&run(&sales(), &spec))[1..3], ["East||", "|A|40"]);
}

#[test]
fn tabular_form_with_subtotals() {
    let o = run(&sales(), &two_rows(PivotForm::Tabular));
    assert_eq!(
        show(&o),
        [
            "Region|Product|Sum of Sales",
            "East|A|40",
            "|B|20",
            "East Total||60",
            "West|A|5",
            "|B|35",
            "West Total||40",
            "Grand Total||100",
        ]
    );
    assert_eq!(o.layout.row_lines[2].kind, PivotLineKind::Subtotal);
    assert_eq!(o.layout.row_lines[2].items, [0]);
}

#[test]
fn column_subtotals_and_hidden_grand_totals() {
    let mut spec = PivotSpec {
        rows: vec![1],
        cols: vec![0, 2],
        values: vec![PivotValue::new(3, PivotAgg::Sum)],
        form: PivotForm::Compact,
        options: subtotals(&[0]),
        ..Default::default()
    };
    assert_eq!(
        show(&run(&sales(), &spec)),
        [
            "Sum of Sales|Column Labels||||||",
            "|East||East Total|West||West Total|Grand Total",
            "Row Labels|2020|2021||2020|2021||",
            "A|10|30|40|5||5|45",
            "B|20||20||35|35|55",
            "Grand Total|30|30|60|5|35|40|100",
        ]
    );
    spec.hide_row_totals = true;
    spec.hide_col_totals = true;
    spec.values.push(PivotValue::new(3, PivotAgg::Count));
    let o = run(&sales(), &spec);
    assert_eq!(
        show(&o)[1..],
        [
            "|East||||East Sum of Sales|East Count of Sales|West||||West Sum of Sales|West Count of Sales",
            "|2020||2021||||2020||2021|||",
            "Row Labels|Sum of Sales|Count of Sales|Sum of Sales|Count of Sales|||Sum of Sales|Count of Sales|Sum of Sales|Count of Sales||",
            "A|10|1|30|1|40|2|5|1|||5|1",
            "B|20|1|||20|1|||35|1|35|1",
        ]
    );
}

#[test]
fn three_levels_close_inner_subtotals_first() {
    let spec = PivotSpec {
        rows: vec![0, 1, 2],
        values: vec![PivotValue::new(3, PivotAgg::Sum)],
        options: subtotals(&[0, 1]),
        ..Default::default()
    };
    assert_eq!(
        show(&run(&sales(), &spec)),
        [
            "Region|Product|Year|Sum of Sales",
            "East|A|2020|10",
            "||2021|30",
            "|A Total||40",
            "|B|2020|20",
            "|B Total||20",
            "East Total|||60",
            "West|A|2020|5",
            "|A Total||5",
            "|B|2021|35",
            "|B Total||35",
            "West Total|||40",
            "Grand Total|||100",
        ]
    );
}

#[test]
fn sorting() {
    let with = |field, sort| PivotFieldOptions {
        field,
        subtotal: true,
        sort,
    };
    let mut spec = two_rows(PivotForm::Compact);
    let by_value = |descending| PivotSort::Value {
        value: 0,
        descending,
    };
    spec.options = vec![with(0, PivotSort::Descending), with(1, by_value(true))];
    let labels = |s: &PivotSpec| -> Vec<String> {
        show(&run(&sales(), s))[1..]
            .iter()
            .map(|r| r.replace('|', " "))
            .collect()
    };
    // Products are sorted within their region: A leads in East, B in West.
    assert_eq!(
        labels(&spec),
        [
            "West 40",
            "B 35",
            "A 5",
            "East 60",
            "A 40",
            "B 20",
            "Grand Total 100"
        ]
    );
    spec.options = vec![with(0, by_value(false)), with(1, by_value(false))];
    assert_eq!(
        labels(&spec),
        [
            "West 40",
            "A 5",
            "B 35",
            "East 60",
            "B 20",
            "A 40",
            "Grand Total 100"
        ]
    );
    // Dragged into place; items not listed follow.
    spec.options = vec![with(0, PivotSort::Manual(vec!["west".into()]))];
    assert_eq!(labels(&spec)[..2], ["West 40", "A 5"]);
    // A column field by its totals.
    let spec = PivotSpec {
        cols: vec![1],
        values: vec![PivotValue::new(3, PivotAgg::Sum)],
        options: vec![with(1, by_value(true))],
        ..Default::default()
    };
    assert_eq!(show(&run(&sales(), &spec))[1], "|B|A|Grand Total");
}

fn one_value(v: PivotValue) -> PivotSpec {
    PivotSpec {
        rows: vec![0],
        cols: vec![2],
        values: vec![v],
        ..Default::default()
    }
}

fn shown_as(show: PivotShow) -> PivotSpec {
    one_value(PivotValue {
        show,
        ..PivotValue::new(3, PivotAgg::Sum)
    })
}

/// Sums: East 30, 30 (60); West 5, 35 (40); totals 35, 65 (100).
#[test]
fn percentages() {
    let body = |s| show(&run(&sales(), &shown_as(s)))[2..].to_vec();
    assert_eq!(
        body(PivotShow::PercentOfGrand),
        [
            "East|0.3|0.3|0.6",
            "West|0.05|0.35|0.4",
            "Grand Total|0.35|0.65|1"
        ]
    );
    assert_eq!(
        body(PivotShow::PercentOfRow),
        [
            "East|0.5|0.5|1",
            "West|0.125|0.875|1",
            "Grand Total|0.35|0.65|1"
        ]
    );
    let o = run(&sales(), &shown_as(PivotShow::PercentOfCol));
    assert_eq!(o.cells[2][3], n(0.6));
    assert_eq!(o.cells[3][1], n(5.0 / 35.0));
    assert_eq!(o.cells[4][1..], [n(1.0), n(1.0), n(1.0)]);
}

#[test]
fn differences_running_totals_and_ranks() {
    let body = |s| show(&run(&sales(), &shown_as(s)))[2..].to_vec();
    let diff = |field, base| PivotShow::Difference { field, base };
    // Along the columns: the totals of the years have no difference.
    assert_eq!(
        body(diff(2, PivotBase::Previous)),
        ["East||0|", "West||30|", "Grand Total||30|"]
    );
    assert_eq!(
        body(diff(2, PivotBase::Next)),
        ["East|0||", "West|-30||", "Grand Total|-30||"]
    );
    // Along the rows, from a given item.
    assert_eq!(
        body(diff(0, PivotBase::Item("WEST".into()))),
        ["East|25|-5|20", "West|||", "Grand Total|||"]
    );
    assert_eq!(
        body(diff(0, PivotBase::Item("North".into()))),
        [
            "East|#N/A|#N/A|#N/A",
            "West|#N/A|#N/A|#N/A",
            "Grand Total|#N/A|#N/A|#N/A"
        ]
    );
    // A field that is not in the table.
    assert_eq!(
        body(PivotShow::RunningTotal { field: 1 })[0],
        "East|#N/A|#N/A|#N/A"
    );
    assert_eq!(
        body(PivotShow::RunningTotal { field: 2 }),
        ["East|30|60|", "West|5|40|", "Grand Total|35|100|"]
    );
    assert_eq!(
        body(PivotShow::RunningTotal { field: 0 }),
        ["East|30|30|60", "West|35|65|100", "Grand Total|||"]
    );
    let rank = |descending| PivotShow::Rank {
        field: 0,
        descending,
    };
    assert_eq!(
        body(rank(false)),
        ["East|2|1|2", "West|1|2|1", "Grand Total|||"]
    );
    assert_eq!(
        body(rank(true)),
        ["East|1|2|1", "West|2|1|2", "Grand Total|||"]
    );
}

/// With a base field that is the outer one, inner lines compare with the same inner item.
#[test]
fn base_field_outside_other_fields() {
    let mut spec = two_rows(PivotForm::Compact);
    spec.values[0].show = PivotShow::RunningTotal { field: 0 };
    assert_eq!(
        show(&run(&sales(), &spec))[1..],
        [
            "East|60",
            "A|40",
            "B|20",
            "West|100",
            "A|45",
            "B|55",
            "Grand Total|"
        ]
    );
    spec.values[0].show = PivotShow::RunningTotal { field: 1 };
    assert_eq!(
        show(&run(&sales(), &spec))[1..],
        [
            "East|",
            "A|40",
            "B|60",
            "West|",
            "A|5",
            "B|40",
            "Grand Total|"
        ]
    );
}

#[test]
fn summary_functions() {
    let m = Mem(vec![
        vec![t("k"), t("v")],
        vec![t("a"), n(2.0)],
        vec![t("a"), n(4.0)],
        vec![t("a"), t("x")],
        vec![t("b"), n(5.0)],
        vec![t("c"), t("x")],
    ]);
    let spec = PivotSpec {
        rows: vec![0],
        values: [
            PivotAgg::Product,
            PivotAgg::CountNums,
            PivotAgg::StdDev,
            PivotAgg::StdDevp,
            PivotAgg::Var,
            PivotAgg::Varp,
        ]
        .map(|a| PivotValue::new(1, a))
        .to_vec(),
        ..Default::default()
    };
    let o = run(&m, &spec);
    assert_eq!(
        show(&o)[0],
        "k|Product of v|Count of v|StdDev of v|StdDevp of v|Var of v|Varp of v"
    );
    assert_eq!(
        o.cells[1][1..],
        [8.0, 2.0, 2f64.sqrt(), 1.0, 2.0, 1.0].map(n)
    );
    let div = Value::Error(ErrorKind::Div0);
    // One number has no sample variance; no number has none at all.
    assert_eq!(
        o.cells[2][1..],
        [n(5.0), n(1.0), div.clone(), n(0.0), div.clone(), n(0.0)]
    );
    assert_eq!(
        o.cells[3][1..],
        [n(0.0), n(0.0), div.clone(), div.clone(), div.clone(), div]
    );
    // The grand total merges the groups: 2, 4, 5.
    let Value::Number(var) = o.cells[4][5] else {
        panic!("{:?}", o.cells[4]);
    };
    assert!((var - 7.0 / 3.0).abs() < 1e-12, "{var}");
}

fn dated() -> Mem {
    let row = |y, m, d, x: f64| vec![n(day(y, m, d) + 0.5), n(x)];
    Mem(vec![
        vec![t("Date"), t("Qty")],
        row(2020, 1, 15, 1.0),
        row(2020, 2, 29, 2.0),
        row(2021, 1, 3, 4.0),
        row(2021, 12, 31, 8.0),
        vec![t("2020-05-01"), n(16.0)],
    ])
}

#[test]
fn dates_group_by_units() {
    use PivotDateUnit::*;
    let fields = ["Date".to_string(), "Qty".to_string()];
    let mut spec = PivotSpec {
        rows: vec![0],
        values: vec![PivotValue::new(1, PivotAgg::Sum)],
        ..Default::default()
    };
    spec.group_dates(0, &[Months, Quarters, Years], None, None, &fields);
    let o = run(&dated(), &spec);
    assert_eq!(
        show(&o),
        [
            "Years|Quarters|Date|Sum of Qty",
            "2020|Qtr1|Jan|1",
            "||Feb|2",
            "|Qtr2|May|16",
            "2021|Qtr1|Jan|4",
            "|Qtr4|Dec|8",
            "Grand Total|||31",
        ]
    );
    let years = o.layout.items_of(3).unwrap();
    assert_eq!(
        years.items,
        ["<1/15/2020", "2020", "2021", ">1/1/2022"].map(t)
    );
    assert_eq!(o.layout.items_of(0).unwrap().items.len(), 14);
    let g = years.group.unwrap();
    assert_eq!((g.start, g.end), (day(2020, 1, 15), day(2022, 1, 1)));
    // Days, latest first; a filter on the years.
    spec.group_dates(0, &[Days, Years], None, None, &fields);
    assert_eq!(spec.rows, [2, 0]);
    spec.rows = vec![0];
    spec.filters = vec![PivotFilter {
        field: 2,
        hidden: vec!["2021".into()],
    }];
    spec.set_option(PivotFieldOptions {
        field: 0,
        subtotal: false,
        sort: PivotSort::Descending,
    });
    let o = run(&dated(), &spec);
    assert_eq!(
        show(&o),
        [
            "Years|(Multiple Items)",
            "",
            "Date|Sum of Qty",
            "1-May|16",
            "29-Feb|2",
            "15-Jan|1",
            "Grand Total|19",
        ]
    );
    // The items' numbers in the cache's list are the ascending ones.
    let days = o.layout.items_of(0).unwrap();
    assert_eq!(days.items.len(), 368);
    assert_eq!(days.shared[0], 367);
    // Given limits: other dates share an item at each end.
    spec.filters.clear();
    spec.group_dates(
        0,
        &[Years],
        Some(day(2020, 2, 1)),
        Some(day(2021, 6, 30)),
        &fields,
    );
    assert_eq!(
        show(&run(&dated(), &spec))[1..],
        [
            ">6/30/2021|8",
            "2021|4",
            "2020|18",
            "<2/1/2020|1",
            "Grand Total|31",
        ]
    );
}

#[test]
fn numbers_group_in_bins() {
    let m = |xs: &[f64]| {
        let mut v = vec![vec![t("x")]];
        v.extend(xs.iter().map(|&x| vec![n(x)]));
        Mem(v)
    };
    let mut spec = PivotSpec {
        rows: vec![0],
        values: vec![PivotValue::new(0, PivotAgg::Count)],
        ..Default::default()
    };
    // From the smallest value, whole numbers.
    spec.group_numbers(0, 10.0, None, None, 1);
    let o = run(&m(&[18.0, 27.0, 28.0, 64.0]), &spec);
    assert_eq!(
        show(&o)[1..],
        ["18-27|2", "28-37|1", "58-67|1", "Grand Total|4"]
    );
    let it = &o.layout.items[0].items;
    assert_eq!((it.len(), &it[0], &it[6]), (7, &t("<18"), &t(">68")));
    // Given limits; bins of a fraction hold their lower edge.
    spec.group_numbers(0, 0.1, Some(0.0), Some(0.5), 1);
    assert_eq!(
        show(&run(&m(&[-1.0, 0.05, 0.3, 0.35, 0.7]), &spec))[1..],
        ["<0|1", "0-0.1|1", "0.3-0.4|2", ">0.6|1", "Grand Total|5"]
    );
    // A filter on bins.
    spec.group_numbers(0, 5.0, None, None, 1);
    let bins = std::mem::take(&mut spec.rows);
    spec.filters = vec![PivotFilter {
        field: bins[0],
        hidden: vec!["1-5".into()],
    }];
    assert_eq!(
        show(&run(&m(&[1.0, 5.0, 6.0]), &spec)),
        ["x|(Multiple Items)", "", "Count of x", "1"]
    );
}

#[test]
fn cells_that_cannot_be_grouped() {
    let m = Mem(vec![vec![t("x")], vec![n(1.0)], vec![E], vec![t("n/a")]]);
    let mut spec = PivotSpec {
        rows: vec![0],
        ..Default::default()
    };
    spec.group_numbers(0, 1.0, None, None, 1);
    let e = try_run(&m, &spec).unwrap_err().to_string();
    assert!(
        e.contains("cannot group 'x'") && e.contains("not numbers"),
        "{e}"
    );
    spec.group_dates(0, &[PivotDateUnit::Years], None, None, &["x".into()]);
    assert!(try_run(&m, &spec).is_err());
    // Blank cells are an item of their own.
    let m = Mem(m.0[..3].to_vec());
    spec.group_numbers(0, 1.0, None, None, 1);
    assert_eq!(show(&run(&m, &spec)), ["x", "1", "(blank)", "Grand Total"]);
    // An interval far too small for the values.
    let m = Mem(vec![vec![t("x")], vec![n(0.0)], vec![n(1e9)]]);
    assert!(try_run(&m, &spec).is_err());
}

/// Nothing to show (a heading-only source, or every item left out by a filter) in every
/// combination of form, axes, values and totals.
#[test]
fn empty_pivots_have_a_layout() {
    let heading = Mem(sales().0[..1].to_vec());
    let hide_all = PivotFilter {
        field: 2,
        hidden: vec!["2020".into(), "2021".into()],
    };
    for (m, filters) in [(&heading, vec![]), (&sales(), vec![hide_all])] {
        for bits in 0u32..32 {
            for (form, nv) in PivotForm::ALL
                .into_iter()
                .flat_map(|f| [(f, 0), (f, 1), (f, 2)])
            {
                let on = |b: u32| bits & (1 << b) != 0;
                let spec = PivotSpec {
                    rows: if on(0) { vec![0] } else { vec![] },
                    cols: if on(1) { vec![1] } else { vec![] },
                    values: vec![PivotValue::new(3, PivotAgg::Sum); nv],
                    filters: filters.clone(),
                    form,
                    options: subtotals(&[0, 1]),
                    subtotals_below: on(4),
                    hide_row_totals: on(2),
                    hide_col_totals: on(3),
                    ..Default::default()
                };
                if !spec.is_empty() {
                    let o = run(m, &spec);
                    assert!(o.cells.iter().all(|r| r.len() <= o.width as usize));
                }
            }
        }
    }
}

/// Bins start at the smallest value of the column, not of the rows a filter leaves.
#[test]
fn automatic_bins_ignore_filters() {
    let row = |r: &str, age: f64| vec![t(r), n(age)];
    let m = Mem(vec![
        vec![t("Region"), t("Age")],
        row("East", 18.0),
        row("West", 23.0),
        row("West", 30.0),
        row("West", 41.0),
    ]);
    let mut spec = PivotSpec {
        rows: vec![1],
        values: vec![PivotValue::new(1, PivotAgg::Count)],
        filters: vec![PivotFilter {
            field: 0,
            hidden: vec!["East".into()],
        }],
        ..Default::default()
    };
    spec.group_numbers(1, 10.0, None, None, 2);
    let o = run(&m, &spec);
    assert_eq!(
        show(&o)[3..],
        ["18-27|1", "28-37|1", "38-47|1", "Grand Total|3"]
    );
    let g = o.layout.items_of(1).unwrap().group.unwrap();
    assert_eq!((g.start, g.end), (18.0, 41.0));
}

fn data() -> impl Strategy<Value = Vec<(u8, u8, u8, i32)>> {
    prop::collection::vec((0u8..3, 0u8..4, 0u8..3, -20i32..20), 1..80)
}

fn naive(xs: &[f64], agg: PivotAgg) -> Value {
    let k = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / k;
    let m2: f64 = xs.iter().map(|x| (x - mean).powi(2)).sum();
    match agg {
        _ if xs.is_empty() => E,
        PivotAgg::Var if xs.len() == 1 => Value::Error(ErrorKind::Div0),
        PivotAgg::Var => n(m2 / (k - 1.0)),
        PivotAgg::StdDevp => n((m2 / k).sqrt()),
        PivotAgg::Min => n(xs.iter().copied().fold(f64::INFINITY, f64::min)),
        PivotAgg::Max => n(xs.iter().copied().fold(f64::NEG_INFINITY, f64::max)),
        PivotAgg::Average => n(mean),
        _ => n(xs.iter().sum()),
    }
}

fn close(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => (a - b).abs() < 1e-9,
        (a, b) => a == b,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    /// Every value cell of every form, subtotals included, is the summary of the source rows
    /// its line and column stand for; every line with items appears once.
    #[test]
    fn cells_match_naive(
        data in data(), form in 0usize..3, below: bool, sub in 0u8..4, by_value: bool,
    ) {
        let mut rows = vec![["a", "b", "c", "v"].map(t).to_vec()];
        rows.extend(data.iter().map(|&(a, b, c, v)| {
            vec![n(f64::from(a)), n(f64::from(b)), n(f64::from(c)), n(f64::from(v))]
        }));
        let aggs = [
            PivotAgg::Sum, PivotAgg::Var, PivotAgg::StdDevp, PivotAgg::Min, PivotAgg::Max,
            PivotAgg::Average,
        ];
        let sort = if by_value {
            PivotSort::Value { value: 0, descending: true }
        } else {
            PivotSort::Descending
        };
        let spec = PivotSpec {
            rows: vec![0, 1],
            cols: vec![2],
            values: aggs.map(|a| PivotValue::new(3, a)).to_vec(),
            form: PivotForm::ALL[form],
            subtotals_below: below,
            options: vec![
                PivotFieldOptions { field: 0, subtotal: sub & 1 != 0, sort: sort.clone() },
                PivotFieldOptions { field: 1, subtotal: sub & 2 != 0, sort },
            ],
            ..Default::default()
        };
        let o = run(&Mem(rows), &spec);
        let l = &o.layout;
        let item = |f: u32, i: u32| match &l.items_of(f).unwrap().items[i as usize] {
            Value::Number(x) => *x as u8,
            v => panic!("{v:?}"),
        };
        let mut seen = std::collections::HashSet::new();
        for (ri, line) in l.row_lines.iter().enumerate() {
            prop_assert!(seen.insert((line.kind, line.items.clone())));
            let row = &o.cells[l.header_rows as usize + ri];
            for (ci, col) in l.col_lines.iter().enumerate() {
                let xs: Vec<f64> = data.iter().filter(|d| {
                    line.items.iter().zip([(0, d.0), (1, d.1)]).all(|(&i, (f, x))| item(f, i) == x)
                        && col.items.iter().all(|&i| item(2, i) == d.2)
                }).map(|d| f64::from(d.3)).collect();
                for (k, &agg) in aggs.iter().enumerate() {
                    let got = &row[l.label_cols as usize + ci * aggs.len() + k];
                    let head = line.kind == PivotLineKind::Items && line.items.len() == 1;
                    let bare = head && (below || sub & 1 == 0);
                    let want = if bare { E } else { naive(&xs, agg) };
                    prop_assert!(close(got, &want), "{line:?} {agg:?}: {got:?} != {want:?}");
                }
            }
        }
        let distinct: std::collections::HashSet<_> = data.iter().map(|d| (d.0, d.1)).collect();
        prop_assert_eq!(l.row_lines.iter().filter(|x| x.items.len() == 2).count(), distinct.len());
    }

    /// Bins from the smallest value (found after the pass) equal those with the start given.
    #[test]
    fn late_bins_equal_given_ones(xs in prop::collection::vec(-50i32..50, 1..60), w in 1u8..9) {
        let mut rows = vec![vec![t("x")]];
        rows.extend(xs.iter().map(|&x| vec![n(f64::from(x))]));
        let m = Mem(rows);
        let min = f64::from(*xs.iter().min().unwrap());
        let mut spec = PivotSpec {
            rows: vec![0],
            values: vec![PivotValue::new(0, PivotAgg::StdDevp)],
            ..Default::default()
        };
        spec.group_numbers(0, f64::from(w), None, None, 1);
        let a = run(&m, &spec);
        spec.group_numbers(0, f64::from(w), Some(min), None, 1);
        let b = run(&m, &spec);
        prop_assert_eq!(a.cells.len(), b.cells.len());
        for (x, y) in a.cells.iter().flatten().zip(b.cells.iter().flatten()) {
            prop_assert!(close(x, y), "{x:?} {y:?}");
        }
        prop_assert_eq!(a.layout.items, b.layout.items);
    }
}
