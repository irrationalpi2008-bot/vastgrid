//! Pivot-table aggregation: one streaming pass over the source rows groups them by their row
//! and column items and summarises the value fields, then the groups are laid out the way
//! Excel lays out a pivot in tabular form (no subtotals, grand totals for rows and columns).
//!
//! Memory depends on the number of distinct items and groups, never on the number of source
//! rows: a multi-gigabyte source is read once, in the order its rows are stored, with
//! constant memory per row. The pass is cancellable and reports progress.
//!
//! Items are grouped like Excel's: text without regard to case (the first spelling seen is
//! shown), numbers by value, blanks as `(blank)`. Items are sorted numbers first, then text,
//! logicals, errors, and the blank item last.
use rustc_hash::{FxHashMap, FxHashSet};
use std::cmp::Ordering;
use std::sync::Arc;
use vg_core::{
    item_text, Cancel, CellRange, CoreError, ErrorKind, JobCtl, JobHandle, Notifier, PivotAgg,
    PivotItems, PivotLayout, PivotOutput, PivotRows, PivotSpec, Raw, Result, Value,
};

/// Most (row line, column entry) groups a pivot may have.
pub const PIVOT_MAX_GROUPS: usize = 4_000_000;
/// Most rows a pivot's output may have (a worksheet has 1,048,576).
pub const PIVOT_MAX_ROWS: usize = 1_048_000;
/// Most columns a pivot's output may have (a worksheet has 16,384).
pub const PIVOT_MAX_COLS: usize = 16_000;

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

/// Running summary of one value field in one group (mergeable, so totals are merges).
#[derive(Clone, Copy, Debug, Default)]
struct Acc {
    sum: f64,
    nums: u64,
    all: u64,
    min: f64,
    max: f64,
    err: Option<ErrorKind>,
}

impl Acc {
    fn add(&mut self, v: &Raw<'_>) {
        match v {
            Raw::Empty => return,
            Raw::Number(x) => {
                if self.nums == 0 {
                    self.min = *x;
                    self.max = *x;
                } else {
                    self.min = self.min.min(*x);
                    self.max = self.max.max(*x);
                }
                self.sum += x;
                self.nums += 1;
            }
            Raw::Error(e) => {
                self.err.get_or_insert(*e);
            }
            Raw::Text(_) | Raw::Bool(_) => {}
        }
        self.all += 1;
    }

    fn merge(&mut self, o: &Acc) {
        if o.nums > 0 {
            if self.nums == 0 {
                self.min = o.min;
                self.max = o.max;
            } else {
                self.min = self.min.min(o.min);
                self.max = self.max.max(o.max);
            }
        }
        self.sum += o.sum;
        self.nums += o.nums;
        self.all += o.all;
        if self.err.is_none() {
            self.err = o.err;
        }
    }

    /// The cell's value: blank when no row fell into the group.
    fn value(&self, agg: PivotAgg) -> Value {
        if self.all == 0 {
            return Value::Empty;
        }
        if agg == PivotAgg::Count {
            return Value::Number(self.all as f64);
        }
        if let Some(e) = self.err {
            return Value::Error(e);
        }
        Value::Number(match agg {
            PivotAgg::Sum => self.sum,
            PivotAgg::Average if self.nums == 0 => return Value::Error(ErrorKind::Div0),
            PivotAgg::Average => self.sum / self.nums as f64,
            PivotAgg::Min if self.nums == 0 => 0.0,
            PivotAgg::Min => self.min,
            PivotAgg::Max if self.nums == 0 => 0.0,
            PivotAgg::Max => self.max,
            PivotAgg::Count => unreachable!(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum OtherKey {
    Blank,
    Bool(bool),
    Err(ErrorKind),
}

/// The distinct items of one field, numbered as they are first seen.
#[derive(Default)]
struct Interner {
    text: FxHashMap<Box<str>, u32>,
    num: FxHashMap<u64, u32>,
    other: FxHashMap<OtherKey, u32>,
    values: Vec<Value>,
    hidden: Vec<bool>,
    /// Lower-case display texts of the items a filter hides.
    hide: Option<FxHashSet<String>>,
}

impl Interner {
    fn push(&mut self, v: Value) -> u32 {
        let id = self.values.len() as u32;
        let hidden = self
            .hide
            .as_ref()
            .is_some_and(|h| h.contains(&item_text(&v).to_lowercase()));
        self.values.push(v);
        self.hidden.push(hidden);
        id
    }

    fn id(&mut self, v: &Raw<'_>, buf: &mut String) -> u32 {
        match v {
            Raw::Number(x) => {
                let x = if *x == 0.0 { 0.0 } else { *x };
                if let Some(&i) = self.num.get(&x.to_bits()) {
                    return i;
                }
                let i = self.push(Value::Number(x));
                self.num.insert(x.to_bits(), i);
                i
            }
            Raw::Text(t) => {
                let key: &str = if t.bytes().any(|b| b.is_ascii_uppercase() || b >= 0x80) {
                    buf.clear();
                    for c in t.chars() {
                        buf.extend(c.to_lowercase());
                    }
                    buf
                } else {
                    t
                };
                if let Some(&i) = self.text.get(key) {
                    return i;
                }
                let key: Box<str> = key.into();
                let i = self.push(Value::Text(Arc::from(&**t)));
                self.text.insert(key, i);
                i
            }
            Raw::Empty | Raw::Bool(_) | Raw::Error(_) => {
                let (k, val) = match v {
                    Raw::Bool(b) => (OtherKey::Bool(*b), Value::Bool(*b)),
                    Raw::Error(e) => (OtherKey::Err(*e), Value::Error(*e)),
                    _ => (OtherKey::Blank, Value::Empty),
                };
                if let Some(&i) = self.other.get(&k) {
                    return i;
                }
                let i = self.push(val);
                self.other.insert(k, i);
                i
            }
        }
    }
}

/// Excel's order of pivot items.
pub fn item_cmp(a: &Value, b: &Value) -> Ordering {
    fn class(v: &Value) -> u8 {
        match v {
            Value::Number(_) => 0,
            Value::Text(_) => 1,
            Value::Bool(_) => 2,
            Value::Error(_) => 3,
            Value::Empty | Value::Array(_) => 4,
        }
    }
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.total_cmp(y),
        (Value::Text(x), Value::Text(y)) => {
            let lx = x.to_lowercase();
            let ly = y.to_lowercase();
            lx.cmp(&ly).then_with(|| x.cmp(y))
        }
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Error(x), Value::Error(y)) => (*x as u8).cmp(&(*y as u8)),
        _ => class(a).cmp(&class(b)),
    }
}

/// Text of a heading cell.
fn heading(v: &Raw<'_>) -> String {
    match v {
        Raw::Empty => String::new(),
        v => item_text(&v.to_value()),
    }
}

/// Summarises rows `range` of sheet `sheet` (its first row holds the field names) as `spec`
/// says. Errors: an empty spec, a field outside the range, a field without a name, more
/// groups than [`PIVOT_MAX_GROUPS`] or an output larger than a worksheet.
pub fn compute_pivot(
    rows: &dyn PivotRows,
    sheet: &str,
    range: CellRange,
    spec: &PivotSpec,
    ctl: &JobCtl,
) -> Result<PivotOutput> {
    let bad = |m: &str| CoreError::Unsupported(m.to_string());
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

    // One interner per field on an axis or filter, in order rows, cols, filters.
    let mut slot_fields: Vec<u32> = Vec::new();
    for f in spec
        .rows
        .iter()
        .chain(&spec.cols)
        .chain(spec.filters.iter().map(|f| &f.field))
    {
        if !slot_fields.contains(f) {
            slot_fields.push(*f);
        }
    }
    let slot = |f: u32| slot_fields.iter().position(|&x| x == f).unwrap_or(0);
    let mut interners: Vec<Interner> = slot_fields.iter().map(|_| Interner::default()).collect();
    for flt in &spec.filters {
        let set = interners[slot(flt.field)]
            .hide
            .get_or_insert_with(FxHashSet::default);
        set.extend(flt.hidden.iter().map(|h| h.to_lowercase()));
    }
    let row_slots: Vec<(usize, usize)> = spec
        .rows
        .iter()
        .chain(&spec.cols)
        .map(|&f| (slot(f), f as usize))
        .collect();
    let filter_slots: Vec<(usize, usize)> = spec
        .filters
        .iter()
        .map(|f| (slot(f.field), f.field as usize))
        .collect();
    let nv = spec.values.len();
    let value_cols: Vec<usize> = spec.values.iter().map(|v| v.field as usize).collect();

    let mut groups: FxHashMap<Box<[u32]>, u32> = FxHashMap::default();
    let mut accs: Vec<Acc> = Vec::new();
    let mut key: Vec<u32> = Vec::with_capacity(row_slots.len());
    let mut buf = String::new();
    let mut records = 0u64;
    let mut pending = 0u64;
    let mut overflow = false;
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
            if overflow {
                return;
            }
            let at = |i: usize| cells.get(i).unwrap_or(&Raw::Empty);
            for &(s, c) in &filter_slots {
                let id = interners[s].id(at(c), &mut buf);
                if interners[s].hidden[id as usize] {
                    return;
                }
            }
            key.clear();
            for &(s, c) in &row_slots {
                key.push(interners[s].id(at(c), &mut buf));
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
            for (k, &c) in value_cols.iter().enumerate() {
                accs[g * nv + k].add(at(c));
            }
        });
        ctl.add(pending);
        if overflow {
            return Err(bad(&format!(
                "the PivotTable has more than {PIVOT_MAX_GROUPS} combinations of items"
            )));
        }
        if ctl.cancelled() {
            return Err(CoreError::Cancelled);
        }
        res?;
    }

    // Sort each field's items; rank[slot][old id] = new id.
    let mut items: Vec<PivotItems> = Vec::with_capacity(interners.len());
    let mut rank: Vec<Vec<u32>> = Vec::with_capacity(interners.len());
    for (s, it) in interners.into_iter().enumerate() {
        let mut order: Vec<u32> = (0..it.values.len() as u32).collect();
        order.sort_by(|&a, &b| item_cmp(&it.values[a as usize], &it.values[b as usize]));
        let mut r = vec![0u32; order.len()];
        for (new, &old) in order.iter().enumerate() {
            r[old as usize] = new as u32;
        }
        items.push(PivotItems {
            field: slot_fields[s],
            items: order
                .iter()
                .map(|&o| it.values[o as usize].clone())
                .collect(),
            hidden: order.iter().map(|&o| it.hidden[o as usize]).collect(),
        });
        rank.push(r);
    }

    let nr = spec.rows.len();
    let nc = spec.cols.len();
    // Groups with their keys in sorted item ids, split into row tuple and column tuple.
    let mut keyed: Vec<(Vec<u32>, u32)> = groups
        .into_iter()
        .map(|(k, g)| {
            let k: Vec<u32> = k
                .iter()
                .zip(&row_slots)
                .map(|(&id, &(s, _))| rank[s][id as usize])
                .collect();
            (k, g)
        })
        .collect();
    keyed.sort_unstable();
    let mut row_tuples: Vec<Vec<u32>> = keyed.iter().map(|(k, _)| k[..nr].to_vec()).collect();
    row_tuples.sort_unstable();
    row_tuples.dedup();
    let mut col_tuples: Vec<Vec<u32>> = keyed.iter().map(|(k, _)| k[nr..].to_vec()).collect();
    col_tuples.sort_unstable();
    col_tuples.dedup();
    if nr == 0 && row_tuples.is_empty() {
        row_tuples.push(Vec::new());
    }
    if nc == 0 && col_tuples.is_empty() {
        col_tuples.push(Vec::new());
    }
    if row_tuples.len() > PIVOT_MAX_ROWS {
        return Err(bad(&format!(
            "the PivotTable would have {} rows, more than a worksheet holds",
            row_tuples.len()
        )));
    }
    let per = nv.max(1);
    let data_cols = if nc == 0 {
        nv
    } else {
        col_tuples.len() * per + nv
    };
    if data_cols + nr + 1 > PIVOT_MAX_COLS {
        return Err(bad(&format!(
            "the PivotTable would have {data_cols} columns, more than a worksheet holds"
        )));
    }
    let row_of: FxHashMap<&[u32], usize> = row_tuples
        .iter()
        .enumerate()
        .map(|(i, t)| (&t[..], i))
        .collect();
    let col_of: FxHashMap<&[u32], usize> = col_tuples
        .iter()
        .enumerate()
        .map(|(i, t)| (&t[..], i))
        .collect();
    let mut cell: FxHashMap<(u32, u32), u32> = FxHashMap::default();
    let mut row_tot = vec![Acc::default(); row_tuples.len() * nv];
    let mut col_tot = vec![Acc::default(); col_tuples.len() * nv];
    let mut grand = vec![Acc::default(); nv];
    for (k, g) in &keyed {
        let ri = row_of[&k[..nr]];
        let ci = col_of[&k[nr..]];
        cell.insert((ri as u32, ci as u32), *g);
        for v in 0..nv {
            let a = accs[*g as usize * nv + v];
            row_tot[ri * nv + v].merge(&a);
            col_tot[ci * nv + v].merge(&a);
            grand[v].merge(&a);
        }
    }

    // Layout (tabular form).
    let text = |s: &str| Value::Text(Arc::from(s));
    let item = |field: u32, id: u32| -> Value {
        let it = items
            .iter()
            .find(|i| i.field == field)
            .and_then(|i| i.items.get(id as usize));
        match it {
            Some(Value::Empty) | None => text("(blank)"),
            Some(v) => v.clone(),
        }
    };
    let captions: Vec<String> = spec
        .values
        .iter()
        .map(|v| v.agg.caption(&fields[v.field as usize]))
        .collect();
    let label_cols = if nc > 0 { nr.max(1) } else { nr };
    let header_rows = if nc == 0 {
        1
    } else {
        1 + nc + usize::from(nv > 1)
    };
    let w = label_cols + data_cols;
    let mut out: Vec<Vec<Value>> = Vec::new();

    // Report filters above the body.
    for flt in &spec.filters {
        let it = items.iter().find(|i| i.field == flt.field);
        let shown: Vec<&Value> = it
            .map(|i| {
                i.items
                    .iter()
                    .zip(&i.hidden)
                    .filter(|(_, h)| !**h)
                    .map(|(v, _)| v)
                    .collect()
            })
            .unwrap_or_default();
        let any_hidden = it.is_some_and(|i| i.hidden.iter().any(|h| *h));
        let shows = if !any_hidden {
            text("(All)")
        } else if shown.len() == 1 {
            match shown[0] {
                Value::Empty => text("(blank)"),
                v => v.clone(),
            }
        } else {
            text("(Multiple Items)")
        };
        out.push(vec![text(&fields[flt.field as usize]), shows]);
    }
    let page_rows = if spec.filters.is_empty() {
        0
    } else {
        out.push(Vec::new());
        out.len() as u32
    };

    // Header rows.
    let mut head = vec![vec![Value::Empty; w]; header_rows];
    if nc == 0 {
        for (i, &f) in spec.rows.iter().enumerate() {
            head[0][i] = text(&fields[f as usize]);
        }
        for (k, c) in captions.iter().enumerate() {
            head[0][label_cols + k] = text(c);
        }
    } else {
        if nv == 1 {
            head[0][0] = text(&captions[0]);
        }
        for (i, &f) in spec.cols.iter().enumerate() {
            head[0][label_cols + i] = text(&fields[f as usize]);
        }
        if nv > 1 {
            head[0][label_cols + nc] = text("Values");
        }
        for (ci, t) in col_tuples.iter().enumerate() {
            for l in 0..nc {
                let first = ci == 0 || col_tuples[ci - 1][..=l] != t[..=l];
                if first {
                    head[1 + l][label_cols + ci * per] = item(spec.cols[l], t[l]);
                }
            }
            if nv > 1 {
                for (k, c) in captions.iter().enumerate() {
                    head[1 + nc][label_cols + ci * per + k] = text(c);
                }
            }
        }
        let tot = label_cols + col_tuples.len() * per;
        for (k, c) in captions.iter().enumerate() {
            head[1][tot + k] = if nv == 1 {
                text("Grand Total")
            } else {
                text(&format!("Total {c}"))
            };
        }
        for (i, &f) in spec.rows.iter().enumerate() {
            head[header_rows - 1][i] = text(&fields[f as usize]);
        }
    }
    out.extend(head);

    // Data rows.
    let line = |ri: Option<usize>, out: &mut Vec<Vec<Value>>| {
        let mut row = vec![Value::Empty; w];
        let accs_of = |ci: usize, v: usize| -> Acc {
            match ri {
                Some(ri) => cell
                    .get(&(ri as u32, ci as u32))
                    .map(|&g| accs[g as usize * nv + v])
                    .unwrap_or_default(),
                None => col_tot[ci * nv + v],
            }
        };
        match ri {
            Some(ri) => {
                let t = &row_tuples[ri];
                for l in 0..nr {
                    let first = ri == 0 || row_tuples[ri - 1][..=l] != t[..=l];
                    if first || l + 1 == nr {
                        row[l] = item(spec.rows[l], t[l]);
                    }
                }
            }
            None => row[0] = text("Grand Total"),
        }
        if nv > 0 {
            for ci in 0..col_tuples.len() {
                for (v, val) in spec.values.iter().enumerate() {
                    row[label_cols + ci * per + v] = accs_of(ci, v).value(val.agg);
                }
            }
            if nc > 0 {
                let tot = label_cols + col_tuples.len() * per;
                for (v, val) in spec.values.iter().enumerate() {
                    let a = match ri {
                        Some(ri) => row_tot[ri * nv + v],
                        None => grand[v],
                    };
                    row[tot + v] = a.value(val.agg);
                }
            }
        }
        out.push(row);
    };
    for ri in 0..row_tuples.len() {
        line(Some(ri), &mut out);
    }
    if nr > 0 {
        line(None, &mut out);
    }
    let width = out.iter().map(Vec::len).max().unwrap_or(0) as u32;
    Ok(PivotOutput {
        cells: out,
        page_rows,
        width,
        layout: PivotLayout {
            items,
            row_tuples,
            col_tuples,
            header_rows: header_rows as u32,
            label_cols: label_cols as u32,
            records,
        },
        fields,
    })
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
        PivotValue { field, agg }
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
        assert_eq!(
            o.layout.row_tuples,
            vec![vec![0], vec![1], vec![2], vec![3]]
        );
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
