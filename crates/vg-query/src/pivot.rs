//! Pivot-table aggregation: one streaming pass over the source rows groups them by their row
//! and column items and summarises the value fields, then the groups are laid out the way
//! Excel lays out a pivot (compact, outline or tabular form, subtotals, grand totals) and the
//! "show values as" calculations are applied to the summaries.
//!
//! Memory depends on the number of distinct items and groups, never on the number of source
//! rows: a multi-gigabyte source is read once, in the order its rows are stored, with
//! constant memory per row. The pass is cancellable and reports progress. Subtotals are merges
//! of the groups' summaries (sums, extremes, products, and mean and variance by their moments),
//! so they need no second pass.
//!
//! Items are grouped like Excel's: text without regard to case (the first spelling seen is
//! shown), numbers by value, blanks as `(blank)`. Items are sorted numbers first, then text,
//! logicals, errors, and the blank item last.
//!
//! Dates are grouped as they are read. So are numbers when the first bin's start is given;
//! otherwise it is the smallest value, known only at the end of the pass, so the distinct
//! numbers are the groups until then (and count towards [`PIVOT_MAX_GROUPS`]).
use crate::pivot_items::{group_items, plain_items, Column, Slot, SlotKind};
use crate::pivot_layout::lay_out;
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::{
    item_text, Cancel, CellRange, CoreError, ErrorKind, JobCtl, JobHandle, Notifier, PivotAgg,
    PivotItems, PivotOutput, PivotRows, PivotSpec, Raw, Result, Value,
};

/// Most (row line, column entry) groups a pivot may have.
pub const PIVOT_MAX_GROUPS: usize = 4_000_000;
/// Most rows a pivot's output may have (a worksheet has 1,048,576).
pub const PIVOT_MAX_ROWS: usize = 1_048_000;
/// Most columns a pivot's output may have (a worksheet has 16,384).
pub const PIVOT_MAX_COLS: usize = 16_000;
/// Most value cells a pivot's output may have.
pub const PIVOT_MAX_CELLS: usize = 4_000_000;

/// Runs [`compute_pivot`] on a background thread.
pub fn pivot(
    rows: Arc<dyn PivotRows>,
    sheet: String,
    range: CellRange,
    spec: PivotSpec,
    notify: Arc<dyn Notifier>,
) -> JobHandle<PivotOutput> {
    JobHandle::spawn("vg-pivot", notify, move |ctl| {
        compute_pivot(&*rows, &sheet, range, &spec, ctl)
    })
}

/// What a summary function needs beyond the sum and the counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Need {
    Sums,
    Min,
    Max,
    Product,
    /// Mean and sum of squared deviations.
    Moments,
}

impl Need {
    pub fn of(agg: PivotAgg) -> Need {
        match agg {
            PivotAgg::Sum | PivotAgg::Count | PivotAgg::CountNums | PivotAgg::Average => Need::Sums,
            PivotAgg::Min => Need::Min,
            PivotAgg::Max => Need::Max,
            PivotAgg::Product => Need::Product,
            PivotAgg::StdDev | PivotAgg::StdDevp | PivotAgg::Var | PivotAgg::Varp => Need::Moments,
        }
    }
}

/// Running summary of one value field in one group (mergeable, so totals are merges).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Acc {
    sum: f64,
    /// As the function needs: the extreme, the product, or the mean and (`b`) the sum of
    /// squared deviations (Welford). Meaningless while `nums` is 0.
    a: f64,
    b: f64,
    nums: u64,
    all: u64,
    err: Option<ErrorKind>,
}

impl Acc {
    #[inline]
    fn add(&mut self, v: &Raw<'_>, need: Need) {
        match v {
            Raw::Empty => return,
            Raw::Number(x) => {
                self.sum += x;
                self.nums += 1;
                if need != Need::Sums {
                    self.extend(*x, need);
                }
            }
            Raw::Error(e) => {
                self.err.get_or_insert(*e);
            }
            Raw::Text(_) | Raw::Bool(_) => {}
        }
        self.all += 1;
    }

    /// Adds `x`, the `nums`th number, to `a` and `b`.
    fn extend(&mut self, x: f64, need: Need) {
        let first = self.nums == 1;
        match need {
            Need::Sums => {}
            Need::Moments => {
                let d = x - self.a;
                self.a += d / self.nums as f64;
                self.b += d * (x - self.a);
            }
            _ if first => self.a = x,
            Need::Min => self.a = self.a.min(x),
            Need::Max => self.a = self.a.max(x),
            Need::Product => self.a *= x,
        }
    }

    pub(crate) fn merge(&mut self, o: &Acc, need: Need) {
        if o.nums > 0 {
            match need {
                Need::Sums => {}
                _ if self.nums == 0 => (self.a, self.b) = (o.a, o.b),
                Need::Min => self.a = self.a.min(o.a),
                Need::Max => self.a = self.a.max(o.a),
                Need::Product => self.a *= o.a,
                Need::Moments => {
                    let (n, m) = (self.nums as f64, o.nums as f64);
                    let d = o.a - self.a;
                    self.a += d * m / (n + m);
                    self.b += o.b + d * d * n * m / (n + m);
                }
            }
        }
        self.sum += o.sum;
        self.nums += o.nums;
        self.all += o.all;
        if self.err.is_none() {
            self.err = o.err;
        }
    }

    /// The cell's value: blank when no row fell into the group. `agg` is the function whose
    /// [`Need`] it was made for.
    pub(crate) fn value(&self, agg: PivotAgg) -> Value {
        if self.all == 0 {
            return Value::Empty;
        }
        match agg {
            PivotAgg::Count => return Value::Number(self.all as f64),
            PivotAgg::CountNums => return Value::Number(self.nums as f64),
            _ => {}
        }
        if let Some(e) = self.err {
            return Value::Error(e);
        }
        let n = self.nums as f64;
        let ratio = |x: f64, d: f64| {
            if d > 0.0 {
                Value::Number(x / d)
            } else {
                Value::Error(ErrorKind::Div0)
            }
        };
        let root = |v: Value| match v {
            Value::Number(x) => Value::Number(x.sqrt()),
            v => v,
        };
        match agg {
            PivotAgg::Sum => Value::Number(self.sum),
            PivotAgg::Average => ratio(self.sum, n),
            PivotAgg::Var => ratio(self.b, n - 1.0),
            PivotAgg::Varp => ratio(self.b, n),
            PivotAgg::StdDev => root(ratio(self.b, n - 1.0)),
            PivotAgg::StdDevp => root(ratio(self.b, n)),
            PivotAgg::Min | PivotAgg::Max | PivotAgg::Product if self.nums == 0 => {
                Value::Number(0.0)
            }
            PivotAgg::Min | PivotAgg::Max | PivotAgg::Product => Value::Number(self.a),
            PivotAgg::Count | PivotAgg::CountNums => unreachable!("counted above"),
        }
    }
}

/// Text of a heading cell.
fn heading(v: &Raw<'_>) -> String {
    match v {
        Raw::Empty => String::new(),
        v => item_text(&v.to_value()),
    }
}

/// The groups of the source rows: per group its key (an item per row field, then per column
/// field) and its summaries (one per value field, in `accs`).
pub(crate) struct Groups {
    pub keys: Vec<(Box<[u32]>, u32)>,
    pub accs: Vec<Acc>,
    pub items: Vec<PivotItems>,
}

/// Summarises rows `range` of sheet `sheet` (its first row holds the field names) as `spec`
/// says. Errors: an empty spec, a field outside the range, a field without a name, a grouped
/// field with text in its column, more groups than [`PIVOT_MAX_GROUPS`] or an output larger
/// than a worksheet.
pub fn compute_pivot(
    rows: &dyn PivotRows,
    sheet: &str,
    range: CellRange,
    spec: &PivotSpec,
    ctl: &JobCtl,
) -> Result<PivotOutput> {
    if spec.is_empty() {
        return Err(bad("the PivotTable has no fields"));
    }
    let width = range.cols();
    if !spec.fits(width) {
        return Err(bad("a PivotTable field is outside the source range"));
    }
    // The heading row.
    let mut fields: Vec<String> = vec![String::new(); width as usize];
    rows.read_rows(
        sheet,
        CellRange {
            r1: range.r0,
            ..range
        },
        ctl.cancel_token(),
        &mut |_, cells| {
            for (f, c) in fields.iter_mut().zip(cells) {
                *f = heading(c);
            }
        },
    )?;
    if spec.fields().any(|f| fields[f as usize].trim().is_empty()) {
        return Err(bad(
            "the PivotTable field name is not valid: every field used needs a heading",
        ));
    }
    let (groups, records) = scan(rows, sheet, range, spec, &fields, ctl)?;
    let out = lay_out(spec, &fields, groups, records, ctl)?;
    Ok(PivotOutput { fields, ..out })
}

pub(crate) fn bad(m: &str) -> CoreError {
    CoreError::Unsupported(m.to_string())
}

/// The streaming pass over the rows below the heading.
fn scan(
    rows: &dyn PivotRows,
    sheet: &str,
    range: CellRange,
    spec: &PivotSpec,
    fields: &[String],
    ctl: &JobCtl,
) -> Result<(Groups, u64)> {
    let date = rows.date_system();
    // One slot per field on an axis or filter, in order rows, cols, filters.
    let mut slots: Vec<Slot> = Vec::new();
    for f in spec.axis_fields() {
        if !slots.iter().any(|s| s.field == f) {
            slots.push(Slot::new(f, spec, date));
        }
    }
    // Fields made by grouping that are not placed have items all the same (XLSX lists them).
    for g in &spec.groups {
        if !slots.iter().any(|s| s.field == g.id) {
            slots.push(Slot::new(g.id, spec, date));
        }
    }
    // The grouped columns. Groups start and end where the column does, so every row counts
    // for them, those a filter leaves out too.
    let mut columns: Vec<Column> = Vec::new();
    for slot in &mut slots {
        if !matches!(slot.kind, SlotKind::Plain) {
            let known = columns.iter().position(|c| c.col == slot.col);
            slot.column = known.unwrap_or(columns.len());
            if known.is_none() {
                columns.push(Column::new(slot));
            }
        }
    }
    let find = |f: u32| slots.iter().position(|s| s.field == f).unwrap_or(0);
    let mut key_slots: Vec<usize> = spec
        .rows
        .iter()
        .chain(&spec.cols)
        .map(|&f| find(f))
        .collect();
    let axis_len = key_slots.len();
    let mut filter_slots: Vec<usize> = Vec::new();
    let filters: Vec<usize> = spec.filters.iter().map(|f| find(f.field)).collect();
    for (flt, &s) in spec.filters.iter().zip(&filters) {
        slots[s].items.hide(&flt.hidden);
        // The labels of groups are known at the end only: such a filter is part of the key
        // until then.
        if matches!(slots[s].kind, SlotKind::Plain) {
            filter_slots.push(s);
        } else {
            key_slots.push(s);
        }
    }
    let nv = spec.values.len();
    let needs: Vec<Need> = spec.values.iter().map(|v| Need::of(v.agg)).collect();
    let value_cols: Vec<(usize, Need)> = spec
        .values
        .iter()
        .zip(&needs)
        .map(|(v, &n)| (v.field as usize, n))
        .collect();

    let mut groups: FxHashMap<Box<[u32]>, u32> = FxHashMap::default();
    let mut accs: Vec<Acc> = Vec::new();
    let mut key: Vec<u32> = Vec::with_capacity(key_slots.len());
    let mut buf = String::new();
    let mut records = 0u64;
    let mut pending = 0u64;
    let mut overflow = false;
    // A cell that cannot be grouped: its column.
    let mut misfit: Option<usize> = None;
    let stop = Cancel::new();
    ctl.set_total(range.r1 - range.r0);
    if range.r1 > range.r0 {
        let data = CellRange {
            r0: range.r0 + 1,
            ..range
        };
        let res = rows.read_rows(sheet, data, &stop, &mut |_, cells| {
            records += 1;
            pending += 1;
            if pending >= 65_536 {
                ctl.add(pending);
                pending = 0;
                if ctl.cancelled() {
                    stop.cancel();
                }
            }
            if overflow || misfit.is_some() {
                return;
            }
            let at = |i: usize| cells.get(i).unwrap_or(&Raw::Empty);
            for (i, c) in columns.iter_mut().enumerate() {
                if !c.read(at(c.col), rows) {
                    misfit = Some(i);
                    stop.cancel();
                    return;
                }
            }
            for &s in &filter_slots {
                let slot = &mut slots[s];
                let id = slot.items.id(at(slot.col), &mut buf);
                if id as usize >= PIVOT_MAX_GROUPS {
                    overflow = true;
                    stop.cancel();
                    return;
                }
                if slot.items.hidden[id as usize] {
                    return;
                }
            }
            key.clear();
            for &s in &key_slots {
                let slot = &mut slots[s];
                key.push(match slot.kind {
                    SlotKind::Plain => slot.items.id(at(slot.col), &mut buf),
                    _ => slot.group_id(columns[slot.column].now, &mut buf),
                });
            }
            let g = match groups.get(&key[..]) {
                Some(&g) => g as usize,
                None => {
                    if groups.len() >= PIVOT_MAX_GROUPS {
                        overflow = true;
                        stop.cancel();
                        return;
                    }
                    let g = groups.len();
                    groups.insert(key.clone().into_boxed_slice(), g as u32);
                    accs.resize(accs.len() + nv, Acc::default());
                    g
                }
            };
            for (k, &(c, need)) in value_cols.iter().enumerate() {
                accs[g * nv + k].add(at(c), need);
            }
        });
        ctl.add(pending);
        if overflow {
            let hint = if slots.iter().any(|s| s.waits_for_start()) {
                " (give the grouped numbers a starting value)"
            } else {
                ""
            };
            return Err(bad(&format!(
                "the PivotTable has more than {PIVOT_MAX_GROUPS} combinations of items{hint}"
            )));
        }
        if let Some(i) = misfit {
            return Err(bad(&format!(
                "cannot group '{}': its column has cells that are not {}",
                fields.get(columns[i].col).map_or("", String::as_str),
                if columns[i].dates { "dates" } else { "numbers" }
            )));
        }
        if ctl.cancelled() {
            return Err(CoreError::Cancelled);
        }
        res?;
    }

    // Each field's items in their order; rank[slot][id while reading] = item.
    let mut items: Vec<PivotItems> = Vec::with_capacity(slots.len());
    let mut rank: Vec<Vec<u32>> = Vec::with_capacity(slots.len());
    for slot in slots {
        let sort = spec.option(slot.field).sort;
        let (it, r) = match slot.kind {
            SlotKind::Plain => plain_items(slot, &sort),
            _ => {
                let column = &columns[slot.column];
                group_items(slot, column, &sort, date)?
            }
        };
        items.push(it);
        rank.push(r);
    }
    let late = key_slots.len() > axis_len;
    let regroup = late
        || spec
            .rows
            .iter()
            .chain(&spec.cols)
            .any(|&f| spec.group(f).is_some());
    let mut keys: Vec<(Box<[u32]>, u32)> = Vec::with_capacity(groups.len());
    let mut merged: FxHashMap<Box<[u32]>, u32> = FxHashMap::default();
    for (n, (mut k, g)) in groups.into_iter().enumerate() {
        if n % 65_536 == 0 && ctl.cancelled() {
            return Err(CoreError::Cancelled);
        }
        let mut hidden = false;
        for (j, (x, &s)) in k.iter_mut().zip(&key_slots).enumerate() {
            *x = rank[s][*x as usize];
            hidden |= j >= axis_len && items[s].hidden[*x as usize];
        }
        if hidden {
            continue;
        }
        if !regroup {
            keys.push((k, g));
            continue;
        }
        let k: Box<[u32]> = k[..axis_len].into();
        match merged.get(&k) {
            Some(&to) => {
                for v in 0..nv {
                    let a = accs[g as usize * nv + v];
                    accs[to as usize * nv + v].merge(&a, needs[v]);
                }
            }
            None => {
                merged.insert(k, g);
            }
        }
    }
    keys.extend(merged);
    Ok((Groups { keys, accs, items }, records))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vg_core::{PivotFilter, PivotValue};

    /// Rows held in memory (first row: headings).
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
                    .map(|c| {
                        self.0[r as usize]
                            .get(c as usize)
                            .map_or(Raw::Empty, Raw::from)
                    })
                    .collect();
                f(r, &cells);
            }
            Ok(())
        }
    }

    fn t(s: &str) -> Value {
        Value::Text(Arc::from(s))
    }
    fn n(x: f64) -> Value {
        Value::Number(x)
    }
    const E: Value = Value::Empty;

    fn sales() -> Mem {
        Mem(vec![
            vec![t("Region"), t("Year"), t("Product"), t("Sales")],
            vec![t("East"), n(2021.0), t("A"), n(10.0)],
            vec![t("West"), n(2020.0), t("B"), n(5.0)],
            vec![t("east"), n(2020.0), t("A"), n(7.0)],
            vec![t("West"), n(2021.0), t("A"), n(1.0)],
            vec![t("North"), n(2021.0), t("B"), t("n/a")],
            vec![E, n(2020.0), t("A"), n(2.0)],
        ])
    }

    fn all(m: &Mem) -> CellRange {
        CellRange {
            r0: 0,
            c0: 0,
            r1: m.0.len() as u64 - 1,
            c1: 3,
        }
    }

    fn run(m: &Mem, spec: &PivotSpec) -> PivotOutput {
        compute_pivot(m, "Data", all(m), spec, &JobCtl::default()).unwrap()
    }

    fn val(field: u32, agg: PivotAgg) -> PivotValue {
        PivotValue::new(field, agg)
    }

    #[test]
    fn rows_only_one_value() {
        let m = sales();
        let o = run(
            &m,
            &PivotSpec {
                rows: vec![0],
                values: vec![val(3, PivotAgg::Sum)],
                ..Default::default()
            },
        );
        assert_eq!(
            o.cells,
            vec![
                vec![t("Region"), t("Sum of Sales")],
                vec![t("East"), n(17.0)],
                vec![t("North"), n(0.0)],
                vec![t("West"), n(6.0)],
                vec![t("(blank)"), n(2.0)],
                vec![t("Grand Total"), n(25.0)],
            ]
        );
        assert_eq!(o.page_rows, 0);
        assert_eq!(o.layout.records, 6);
        assert_eq!(o.layout.header_rows, 1);
        assert_eq!(o.layout.label_cols, 1);
        let lines: Vec<_> = o.layout.row_lines.iter().map(|l| &l.items[..]).collect();
        assert_eq!(lines, [&[0][..], &[1], &[2], &[3], &[]]);
        assert_eq!(
            o.layout.items[0].items,
            vec![t("East"), t("North"), t("West"), E]
        );
    }

    #[test]
    fn rows_and_columns() {
        let m = sales();
        let o = run(
            &m,
            &PivotSpec {
                rows: vec![2],
                cols: vec![1],
                values: vec![val(3, PivotAgg::Sum)],
                ..Default::default()
            },
        );
        assert_eq!(
            o.cells,
            vec![
                vec![t("Sum of Sales"), t("Year"), E, E],
                vec![t("Product"), n(2020.0), n(2021.0), t("Grand Total")],
                vec![t("A"), n(9.0), n(11.0), n(20.0)],
                vec![t("B"), n(5.0), n(0.0), n(5.0)],
                vec![t("Grand Total"), n(14.0), n(11.0), n(25.0)],
            ]
        );
    }

    #[test]
    fn several_values_and_aggregates() {
        let m = sales();
        let o = run(
            &m,
            &PivotSpec {
                rows: vec![2],
                values: vec![
                    val(3, PivotAgg::Count),
                    val(3, PivotAgg::Average),
                    val(3, PivotAgg::Min),
                    val(3, PivotAgg::Max),
                ],
                ..Default::default()
            },
        );
        assert_eq!(
            o.cells[0],
            vec![
                t("Product"),
                t("Count of Sales"),
                t("Average of Sales"),
                t("Min of Sales"),
                t("Max of Sales")
            ]
        );
        assert_eq!(o.cells[1], vec![t("A"), n(4.0), n(5.0), n(1.0), n(10.0)]);
        // B: 5 and a text cell.
        assert_eq!(o.cells[2], vec![t("B"), n(2.0), n(5.0), n(5.0), n(5.0)]);
        assert_eq!(
            o.cells[3],
            vec![t("Grand Total"), n(6.0), n(5.0), n(1.0), n(10.0)]
        );
    }

    #[test]
    fn several_values_with_columns() {
        let m = sales();
        let o = run(
            &m,
            &PivotSpec {
                rows: vec![],
                cols: vec![2],
                values: vec![val(3, PivotAgg::Sum), val(3, PivotAgg::Count)],
                ..Default::default()
            },
        );
        assert_eq!(o.layout.header_rows, 3);
        assert_eq!(
            o.cells,
            vec![
                vec![E, t("Product"), t("Values"), E, E, E, E],
                vec![
                    E,
                    t("A"),
                    E,
                    t("B"),
                    E,
                    t("Total Sum of Sales"),
                    t("Total Count of Sales")
                ],
                vec![
                    E,
                    t("Sum of Sales"),
                    t("Count of Sales"),
                    t("Sum of Sales"),
                    t("Count of Sales"),
                    E,
                    E
                ],
                vec![E, n(20.0), n(4.0), n(5.0), n(2.0), n(25.0), n(6.0)],
            ]
        );
    }

    #[test]
    fn nested_rows_show_outer_label_once() {
        let m = sales();
        let o = run(
            &m,
            &PivotSpec {
                rows: vec![2, 1],
                values: vec![val(3, PivotAgg::Sum)],
                ..Default::default()
            },
        );
        assert_eq!(
            o.cells,
            vec![
                vec![t("Product"), t("Year"), t("Sum of Sales")],
                vec![t("A"), n(2020.0), n(9.0)],
                vec![E, n(2021.0), n(11.0)],
                vec![t("B"), n(2020.0), n(5.0)],
                vec![E, n(2021.0), n(0.0)],
                vec![t("Grand Total"), E, n(25.0)],
            ]
        );
    }

    #[test]
    fn filters_hide_items() {
        let m = sales();
        let spec = PivotSpec {
            rows: vec![0],
            values: vec![val(3, PivotAgg::Sum)],
            filters: vec![PivotFilter {
                field: 1,
                hidden: vec!["2020".into()],
            }],
            ..Default::default()
        };
        let o = run(&m, &spec);
        assert_eq!(o.page_rows, 2);
        assert_eq!(o.cells[0], vec![t("Year"), n(2021.0)]);
        assert!(o.cells[1].is_empty());
        assert_eq!(
            o.cells[2..],
            vec![
                vec![t("Region"), t("Sum of Sales")],
                vec![t("East"), n(10.0)],
                vec![t("North"), n(0.0)],
                vec![t("West"), n(1.0)],
                vec![t("Grand Total"), n(11.0)],
            ]
        );
        let years = o.layout.items_of(1).unwrap();
        assert_eq!(years.hidden, vec![true, false]);
        // Nothing hidden: (All); several shown: (Multiple Items).
        let mut s2 = spec.clone();
        s2.filters[0].hidden.clear();
        assert_eq!(run(&m, &s2).cells[0][1], t("(All)"));
        s2.filters[0].field = 2;
        s2.filters[0].hidden = vec!["zzz".into()];
        assert_eq!(run(&m, &s2).cells[0][1], t("(All)"));
        s2.filters[0].field = 0;
        s2.filters[0].hidden = vec!["EAST".into()];
        let o = run(&m, &s2);
        assert_eq!(o.cells[0][1], t("(Multiple Items)"));
        assert_eq!(o.cells[3][0], t("North"));
    }

    #[test]
    fn errors_and_mixed_items() {
        let m = Mem(vec![
            vec![t("k"), t("v")],
            vec![n(2.0), n(1.0)],
            vec![t("b"), Value::Error(ErrorKind::NA)],
            vec![Value::Bool(true), n(3.0)],
            vec![t("a"), n(4.0)],
            vec![n(1.0), t("x")],
        ]);
        let range = CellRange {
            r0: 0,
            c0: 0,
            r1: 5,
            c1: 1,
        };
        let spec = PivotSpec {
            rows: vec![0],
            values: vec![val(1, PivotAgg::Sum), val(1, PivotAgg::Average)],
            ..Default::default()
        };
        let o = compute_pivot(&m, "s", range, &spec, &JobCtl::default()).unwrap();
        let labels: Vec<Value> = o.cells.iter().map(|r| r[0].clone()).collect();
        assert_eq!(
            labels,
            vec![
                t("k"),
                n(1.0),
                n(2.0),
                t("a"),
                t("b"),
                Value::Bool(true),
                t("Grand Total")
            ]
        );
        assert_eq!(o.cells[1][1..], [n(0.0), Value::Error(ErrorKind::Div0)]);
        assert_eq!(
            o.cells[4][1..],
            [Value::Error(ErrorKind::NA), Value::Error(ErrorKind::NA)]
        );
        assert_eq!(o.cells[6][1], Value::Error(ErrorKind::NA));
    }

    #[test]
    fn rejects_bad_specs() {
        let m = sales();
        let r = |spec: PivotSpec| compute_pivot(&m, "Data", all(&m), &spec, &JobCtl::default());
        assert!(r(PivotSpec::default()).is_err());
        assert!(r(PivotSpec {
            rows: vec![9],
            ..Default::default()
        })
        .is_err());
        let m2 = Mem(vec![vec![t("a"), E], vec![n(1.0), n(2.0)]]);
        let range = CellRange {
            r0: 0,
            c0: 0,
            r1: 1,
            c1: 1,
        };
        assert!(compute_pivot(
            &m2,
            "s",
            range,
            &PivotSpec {
                rows: vec![1],
                ..Default::default()
            },
            &JobCtl::default()
        )
        .is_err());
        // Heading only: an empty table with a grand total.
        let m3 = Mem(vec![vec![t("a"), t("b")]]);
        let o = compute_pivot(
            &m3,
            "s",
            CellRange { r1: 0, ..range },
            &PivotSpec {
                rows: vec![0],
                values: vec![val(1, PivotAgg::Sum)],
                ..Default::default()
            },
            &JobCtl::default(),
        )
        .unwrap();
        assert_eq!(
            o.cells,
            vec![vec![t("a"), t("Sum of b")], vec![t("Grand Total"), E]]
        );
    }

    #[test]
    fn values_only() {
        let m = sales();
        let o = run(
            &m,
            &PivotSpec {
                values: vec![val(3, PivotAgg::Sum)],
                ..Default::default()
            },
        );
        assert_eq!(o.cells, vec![vec![t("Sum of Sales")], vec![n(25.0)]]);
    }

    #[test]
    fn cancel_stops() {
        let m = sales();
        let ctl = JobCtl::default();
        ctl.cancel();
        let r = compute_pivot(
            &m,
            "Data",
            all(&m),
            &PivotSpec {
                rows: vec![0],
                ..Default::default()
            },
            &ctl,
        );
        assert!(matches!(r, Err(CoreError::Cancelled)));
    }
}
