//! Lays computed groups out as a pivot table: the order of the lines, subtotals, "show values
//! as", and the cells.
use crate::pivot::{bad, Acc, Groups, Need, PIVOT_MAX_CELLS, PIVOT_MAX_COLS, PIVOT_MAX_ROWS};
use rustc_hash::FxHashMap;
use std::cmp::Ordering;
use std::sync::Arc;
use vg_core::{
    item_text, CoreError, ErrorKind, JobCtl, PivotBase, PivotForm, PivotItems, PivotLayout,
    PivotLine, PivotLineKind, PivotOutput, PivotShow, PivotSort, PivotSpec, Result, Value,
};

fn check(ctl: &JobCtl) -> Result<()> {
    if ctl.cancelled() {
        Err(CoreError::Cancelled)
    } else {
        Ok(())
    }
}

/// One axis: its distinct item tuples (leaves) in display order, and the tree of their
/// prefixes. Node 0 is the root (the grand total); a prefix is a node per outer item.
struct Axis {
    /// Number of fields.
    n: usize,
    leaves: Vec<Box<[u32]>>,
    /// `n + 1` nodes per leaf: its prefixes of length 0 (the root) to `n` (itself).
    nodes: Vec<u32>,
    /// Per group: its leaf.
    leaf_of: Vec<u32>,
}

impl Axis {
    /// The axis of fields `fields`, whose items are at `at..` in the groups' keys.
    fn new(spec: &PivotSpec, fields: &[u32], at: usize, g: &Groups, ctl: &JobCtl) -> Result<Axis> {
        let n = fields.len();
        let nv = spec.values.len();
        let part = |i: u32| &g.keys[i as usize].0[at..at + n];
        // Fields sorted by value need the totals of their items (within the outer ones).
        let sorts: Vec<Option<(usize, bool)>> = fields
            .iter()
            .map(|&f| match spec.option(f).sort {
                PivotSort::Value { value, descending } => Some((value, descending)),
                _ => None,
            })
            .collect();
        let mut totals: Vec<FxHashMap<Box<[u32]>, Acc>> = vec![FxHashMap::default(); n];
        for (l, s) in sorts.iter().enumerate() {
            let Some((v, _)) = s else { continue };
            for (i, (_, acc)) in g.keys.iter().enumerate() {
                if i % 65_536 == 0 {
                    check(ctl)?;
                }
                let k = &part(i as u32)[..=l];
                let a = &g.accs[*acc as usize * nv + v];
                match totals[l].get_mut(k) {
                    Some(t) => t.merge(a, Need::of(spec.values[*v].agg)),
                    None => {
                        totals[l].insert(k.into(), *a);
                    }
                }
            }
        }
        let number = |l: usize, k: &[u32], v: usize| -> Option<f64> {
            match totals[l].get(&k[..=l])?.value(spec.values[v].agg) {
                Value::Number(x) => Some(x),
                _ => None,
            }
        };
        let cmp = |a: &[u32], b: &[u32]| -> Ordering {
            let Some(l) = (0..n).find(|&l| a[l] != b[l]) else {
                return Ordering::Equal;
            };
            if let Some((v, desc)) = sorts[l] {
                // Items without a number (blank, an error) go last.
                let by = match (number(l, a, v), number(l, b, v)) {
                    (Some(x), Some(y)) if desc => y.total_cmp(&x),
                    (Some(x), Some(y)) => x.total_cmp(&y),
                    (x, y) => y.is_some().cmp(&x.is_some()),
                };
                if by != Ordering::Equal {
                    return by;
                }
            }
            a[l].cmp(&b[l])
        };
        let mut order: Vec<u32> = (0..g.keys.len() as u32).collect();
        order.sort_unstable_by(|&a, &b| cmp(part(a), part(b)));
        check(ctl)?;
        let mut out = Axis {
            n,
            leaves: Vec::new(),
            nodes: Vec::new(),
            leaf_of: vec![0; order.len()],
        };
        let mut next = 1u32;
        for &i in &order {
            let k = part(i);
            let same = out
                .leaves
                .last()
                .map(|prev| prev.iter().zip(k).take_while(|(a, b)| a == b).count());
            if same != Some(n) {
                let from = out.nodes.len().saturating_sub(n + 1);
                out.nodes.push(0);
                for l in 0..n {
                    let node = match same {
                        Some(s) if l < s => out.nodes[from + l + 1],
                        _ => {
                            next += 1;
                            next - 1
                        }
                    };
                    out.nodes.push(node);
                }
                out.leaves.push(k.into());
            }
            out.leaf_of[i as usize] = out.leaves.len() as u32 - 1;
        }
        if n == 0 && out.leaves.is_empty() {
            out.leaves.push(Box::default());
            out.nodes.push(0);
        }
        Ok(out)
    }

    fn node(&self, leaf: usize, depth: usize) -> u32 {
        self.nodes[leaf * (self.n + 1) + depth]
    }

    /// Levels at which leaf `i` has the same items as the leaf before it.
    fn same_as_previous(&self, i: usize) -> usize {
        if i == 0 {
            return 0;
        }
        let (a, b) = (&self.leaves[i - 1], &self.leaves[i]);
        a.iter().zip(b.iter()).take_while(|(a, b)| a == b).count()
    }
}

/// A row line or column entry being laid out.
#[derive(Clone, Copy, Debug)]
struct Line {
    kind: PivotLineKind,
    /// A leaf it covers, and how many of its items it stands for.
    leaf: u32,
    depth: usize,
    node: u32,
    /// Whether it shows values (an outer item without a subtotal does not).
    values: bool,
}

/// The lines of an axis. `subtotal[d]`: outer items of depth `d` (1-based) have a subtotal;
/// `heads`: outer items have a line of their own; `below`: subtotals follow their group.
fn lines(axis: &Axis, subtotal: &[bool], heads: bool, below: bool, grand: bool) -> Vec<Line> {
    let mut out = Vec::with_capacity(axis.leaves.len() + 1);
    let line = |kind, leaf: usize, depth: usize, values| Line {
        kind,
        leaf: leaf as u32,
        depth,
        node: axis.node(leaf, depth),
        values,
    };
    let n = axis.n;
    let close = |out: &mut Vec<Line>, leaf: usize, down_to: usize| {
        if below {
            for d in (down_to + 1..n).rev().filter(|&d| subtotal[d]) {
                out.push(line(PivotLineKind::Subtotal, leaf, d, true));
            }
        }
    };
    for i in 0..axis.leaves.len() {
        let same = axis.same_as_previous(i);
        if i > 0 {
            close(&mut out, i - 1, same);
        }
        if heads {
            for (d, &sub) in subtotal.iter().enumerate().take(n).skip(same + 1) {
                out.push(line(PivotLineKind::Items, i, d, sub && !below));
            }
        }
        out.push(line(PivotLineKind::Items, i, n, true));
    }
    if let Some(last) = axis.leaves.len().checked_sub(1) {
        close(&mut out, last, 0);
    }
    if grand {
        out.push(Line {
            kind: PivotLineKind::Grand,
            leaf: 0,
            depth: 0,
            node: 0,
            values: true,
        });
    }
    out
}

/// The summaries by (row node, column node).
struct Cube<'a> {
    spec: &'a PivotSpec,
    accs: Vec<Acc>,
    at: FxHashMap<(u32, u32), u32>,
}

impl Cube<'_> {
    fn value(&self, row: u32, col: u32, v: usize) -> Value {
        let nv = self.spec.values.len();
        self.at.get(&(row, col)).map_or(Value::Empty, |&g| {
            self.accs[g as usize * nv + v].value(self.spec.values[v].agg)
        })
    }
}

/// `x` as a number: blank counts as 0; `Err` for an error value.
fn number(x: &Value) -> std::result::Result<f64, Value> {
    match x {
        Value::Number(x) => Ok(*x),
        Value::Empty => Ok(0.0),
        v => Err(v.clone()),
    }
}

fn percent(x: &Value, of: &Value) -> Value {
    if *of == Value::Empty {
        return Value::Empty;
    }
    match (number(x), number(of)) {
        (Err(e), _) | (_, Err(e)) => e,
        (_, Ok(0.0)) => Value::Error(ErrorKind::Div0),
        (Ok(a), Ok(b)) => Value::Number(a / b),
    }
}

fn difference(x: &Value, from: &Value) -> Value {
    if *x == Value::Empty && *from == Value::Empty {
        return Value::Empty;
    }
    match (number(x), number(from)) {
        (Err(e), _) | (_, Err(e)) => e,
        (Ok(a), Ok(b)) => Value::Number(a - b),
    }
}

/// Lines that differ only in the item of the base field, in order: (line, item).
type Series = Vec<Vec<(usize, u32)>>;

/// The series of `lines` along the axis' field `level`. Lines that stand for more than an
/// item of that field (totals over it) are in none.
fn series(axis: &Axis, lines: &[Line], level: usize) -> Series {
    let mut at: FxHashMap<(u32, &[u32]), usize> = FxHashMap::default();
    let mut out: Series = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if !l.values || l.depth <= level {
            continue;
        }
        let t = &axis.leaves[l.leaf as usize];
        let key = (axis.node(l.leaf as usize, level), &t[level + 1..l.depth]);
        let s = *at.entry(key).or_insert_with(|| {
            out.push(Vec::new());
            out.len() - 1
        });
        out[s].push((i, t[level]));
    }
    out
}

/// Applies `show` (one with a base field) along one series: `get` reads the summary at a line,
/// `set` stores what is shown there. `base`: the item a difference is taken from.
fn along(
    show: &PivotShow,
    s: &[(usize, u32)],
    base: Option<u32>,
    get: &dyn Fn(usize) -> Value,
    set: &mut dyn FnMut(usize, Value),
) {
    match show {
        PivotShow::RunningTotal { .. } => {
            let mut sum = Value::Empty;
            for &(i, _) in s {
                let x = get(i);
                if x != Value::Empty {
                    sum = match (number(&sum), number(&x)) {
                        (Err(e), _) | (_, Err(e)) => e,
                        (Ok(a), Ok(b)) => Value::Number(a + b),
                    };
                }
                set(i, sum.clone());
            }
        }
        PivotShow::Rank { descending, .. } => {
            let mut nums: Vec<f64> = s
                .iter()
                .filter_map(|&(i, _)| match get(i) {
                    Value::Number(x) => Some(x),
                    _ => None,
                })
                .collect();
            nums.sort_by(f64::total_cmp);
            nums.dedup();
            for &(i, _) in s {
                let shown = match get(i) {
                    Value::Number(x) => {
                        // Equal values share a rank and the next one follows it.
                        let below = nums.partition_point(|y| y.total_cmp(&x).is_lt());
                        let r = if *descending {
                            nums.len() - below
                        } else {
                            below + 1
                        };
                        Value::Number(r as f64)
                    }
                    v => v,
                };
                set(i, shown);
            }
        }
        PivotShow::Difference { base: from, .. } => {
            let fixed = base.map(|b| {
                s.iter()
                    .find(|(_, item)| *item == b)
                    .map_or(Value::Empty, |&(i, _)| get(i))
            });
            for (k, &(i, item)) in s.iter().enumerate() {
                let other = match from {
                    PivotBase::Previous => k.checked_sub(1).map(|p| get(s[p].0)),
                    PivotBase::Next => s.get(k + 1).map(|n| get(n.0)),
                    PivotBase::Item(_) if Some(item) == base => None,
                    PivotBase::Item(_) => fixed.clone(),
                };
                set(i, other.map_or(Value::Empty, |o| difference(&get(i), &o)));
            }
        }
        _ => {}
    }
}

fn text(s: &str) -> Value {
    Value::Text(Arc::from(s))
}

/// Lays out `groups` as `spec` says. The output's `fields` are left empty.
pub(crate) fn lay_out(
    spec: &PivotSpec,
    fields: &[String],
    groups: Groups,
    records: u64,
    ctl: &JobCtl,
) -> Result<PivotOutput> {
    let nr = spec.rows.len();
    let nc = spec.cols.len();
    let nv = spec.values.len();
    let per = nv.max(1);
    let items_of = |f: u32| groups.items.iter().find(|i| i.field == f);
    let rows = Axis::new(spec, &spec.rows, 0, &groups, ctl)?;
    let cols = Axis::new(spec, &spec.cols, nr, &groups, ctl)?;

    // The lines. Index d of the subtotal flags: outer items of depth d.
    let flags = |fs: &[u32]| -> Vec<bool> {
        std::iter::once(false)
            .chain(fs.iter().map(|&f| spec.option(f).subtotal))
            .collect()
    };
    let (row_sub, col_sub) = (flags(&spec.rows), flags(&spec.cols));
    let heads = spec.form != PivotForm::Tabular;
    let below = !heads || spec.subtotals_below;
    let row_lines = lines(
        &rows,
        &row_sub,
        heads,
        below,
        nr > 0 && !spec.hide_col_totals,
    );
    let grand_col = nc > 0 && nv > 0 && !spec.hide_row_totals;
    let col_lines = lines(&cols, &col_sub, false, true, grand_col);
    if row_lines.len() > PIVOT_MAX_ROWS {
        return Err(bad(&format!(
            "the PivotTable would have {} rows, more than a worksheet holds",
            row_lines.len()
        )));
    }
    let data_cols = if nc == 0 { nv } else { col_lines.len() * per };
    if data_cols + nr + 1 > PIVOT_MAX_COLS {
        return Err(bad(&format!(
            "the PivotTable would have {data_cols} columns, more than a worksheet holds"
        )));
    }
    let size = row_lines.len() * data_cols;
    if size > PIVOT_MAX_CELLS {
        return Err(bad(&format!(
            "the PivotTable would have {size} cells (limit {PIVOT_MAX_CELLS})"
        )));
    }

    // Summaries of every pair of a row prefix and a column prefix that is shown or that a
    // percentage refers to: the groups themselves, and their merges.
    let mut cube = Cube {
        spec,
        accs: groups.accs,
        at: FxHashMap::default(),
    };
    let shown = |sub: &[bool], n: usize| -> Vec<usize> {
        (0..=n).filter(|&d| d == 0 || d == n || sub[d]).collect()
    };
    let (row_depths, col_depths) = (shown(&row_sub, nr), shown(&col_sub, nc));
    let needs: Vec<Need> = spec.values.iter().map(|v| Need::of(v.agg)).collect();
    if nv > 0 {
        for (i, (_, g)) in groups.keys.iter().enumerate() {
            if i % 65_536 == 0 {
                check(ctl)?;
            }
            let (r, c) = (rows.leaf_of[i] as usize, cols.leaf_of[i] as usize);
            for &rd in &row_depths {
                for &cd in &col_depths {
                    let key = (rows.node(r, rd), cols.node(c, cd));
                    if (rd, cd) == (nr, nc) {
                        cube.at.insert(key, *g);
                        continue;
                    }
                    let to = *cube.at.entry(key).or_insert_with(|| {
                        let n = (cube.accs.len() / nv) as u32;
                        cube.accs.resize(cube.accs.len() + nv, Acc::default());
                        n
                    });
                    for v in 0..nv {
                        let a = cube.accs[*g as usize * nv + v];
                        cube.accs[to as usize * nv + v].merge(&a, needs[v]);
                    }
                }
            }
        }
    }

    // Labels.
    let label = |field: u32, id: u32| -> Value {
        match items_of(field).and_then(|i| i.items.get(id as usize)) {
            Some(Value::Empty) | None => text("(blank)"),
            Some(v) => v.clone(),
        }
    };
    let total_label = |field: u32, id: u32, of: &str| -> Value {
        text(&format!("{} {of}", item_text(&label(field, id))))
    };
    let captions = spec.captions(fields);
    let name = |f: u32| text(spec.field_name(f, fields));
    let compact = spec.form == PivotForm::Compact;
    let label_cols = match (nr, nc) {
        (0, 0) => 0,
        (0, _) => 1,
        _ if compact => 1,
        _ => nr,
    };
    let header_rows = if nc == 0 {
        1
    } else {
        1 + nc + usize::from(nv > 1)
    };
    let w = label_cols + data_cols;
    let mut out: Vec<Vec<Value>> = Vec::with_capacity(header_rows + row_lines.len());
    filter_rows(spec, fields, &groups.items, &mut out);
    let page_rows = out.len();

    // Header rows.
    let mut head = vec![vec![Value::Empty; w]; header_rows];
    if nc == 0 {
        for (k, c) in captions.iter().enumerate() {
            head[0][label_cols + k] = text(c);
        }
    } else {
        if nv == 1 {
            head[0][0] = text(&captions[0]);
        }
        if compact {
            // Without entries or totals there is no column to put it in.
            if let Some(cell) = head[0].get_mut(label_cols) {
                *cell = text("Column Labels");
            }
        } else {
            // The names stop at the edge of a pivot narrower than them.
            let names = spec.cols.iter().map(|&f| name(f));
            let names = names
                .chain((nv > 1).then(|| text(spec.values_caption.as_deref().unwrap_or("Values"))));
            for (cell, n) in head[0][label_cols..].iter_mut().zip(names) {
                *cell = n;
            }
        }
        for (ci, l) in col_lines.iter().enumerate() {
            let at = label_cols + ci * per;
            let t = &cols.leaves.get(l.leaf as usize).map_or(&[][..], |t| &t[..]);
            match l.kind {
                PivotLineKind::Items => {
                    for d in cols.same_as_previous(l.leaf as usize)..nc {
                        head[1 + d][at] = label(spec.cols[d], t[d]);
                    }
                    if nv > 1 {
                        for (k, c) in captions.iter().enumerate() {
                            head[1 + nc][at + k] = text(c);
                        }
                    }
                }
                PivotLineKind::Subtotal => {
                    let d = l.depth - 1;
                    for (k, c) in captions.iter().enumerate() {
                        let of = if nv == 1 { "Total" } else { c };
                        head[1 + d][at + k] = total_label(spec.cols[d], t[d], of);
                    }
                }
                PivotLineKind::Grand => {
                    for (k, c) in captions.iter().enumerate() {
                        head[1][at + k] = if nv == 1 {
                            text("Grand Total")
                        } else {
                            text(&format!("Total {c}"))
                        };
                    }
                }
            }
        }
    }
    if compact && nr > 0 {
        head[header_rows - 1][0] = text("Row Labels");
    } else {
        for (i, &f) in spec.rows.iter().enumerate() {
            head[header_rows - 1][i] = name(f);
        }
    }
    out.append(&mut head);

    // Row labels.
    let body = out.len();
    for l in &row_lines {
        let mut row = vec![Value::Empty; w];
        let leaf = l.leaf as usize;
        match l.kind {
            PivotLineKind::Grand => row[0] = text("Grand Total"),
            PivotLineKind::Subtotal => {
                let d = l.depth - 1;
                let c = if compact { 0 } else { d };
                row[c] = total_label(spec.rows[d], rows.leaves[leaf][d], "Total");
            }
            PivotLineKind::Items if heads && l.depth > 0 => {
                let d = l.depth - 1;
                let c = if compact { 0 } else { d };
                row[c] = label(spec.rows[d], rows.leaves[leaf][d]);
            }
            PivotLineKind::Items => {
                // The outer items show on their first line only.
                let same = rows.same_as_previous(leaf).min(nr.saturating_sub(1));
                for (d, cell) in row.iter_mut().enumerate().take(l.depth).skip(same) {
                    *cell = label(spec.rows[d], rows.leaves[leaf][d]);
                }
            }
        }
        out.push(row);
    }

    // Values.
    let mut row_series: FxHashMap<usize, Series> = FxHashMap::default();
    let mut col_series: FxHashMap<usize, Series> = FxHashMap::default();
    for (v, val) in spec.values.iter().enumerate() {
        check(ctl)?;
        let col_at = |ci: usize| label_cols + ci * per + v;
        let show = &val.show;
        if let Some(f) = show.base_field() {
            let base = match show {
                PivotShow::Difference {
                    base: PivotBase::Item(name),
                    ..
                } => {
                    let low = name.to_lowercase();
                    let found = items_of(f).and_then(|it| {
                        it.items
                            .iter()
                            .position(|i| item_text(i).to_lowercase() == low)
                    });
                    Some(found.map(|i| i as u32))
                }
                _ => None,
            };
            let on_rows = spec.rows.iter().position(|&x| x == f);
            let on_cols = spec.cols.iter().position(|&x| x == f);
            // A base field that is not in the table, or an item it does not have.
            if (on_rows.is_none() && on_cols.is_none()) || base == Some(None) {
                for (ri, _) in row_lines.iter().enumerate().filter(|(_, l)| l.values) {
                    for ci in 0..col_lines.len() {
                        out[body + ri][col_at(ci)] = Value::Error(ErrorKind::NA);
                    }
                }
                continue;
            }
            let base = base.flatten();
            if let Some(level) = on_rows {
                let ss = row_series
                    .entry(level)
                    .or_insert_with(|| series(&rows, &row_lines, level));
                for (ci, c) in col_lines.iter().enumerate() {
                    check(ctl)?;
                    for s in ss.iter() {
                        along(
                            show,
                            s,
                            base,
                            &|i| cube.value(row_lines[i].node, c.node, v),
                            &mut |i, x| out[body + i][col_at(ci)] = x,
                        );
                    }
                }
            } else if let Some(level) = on_cols {
                let ss = col_series
                    .entry(level)
                    .or_insert_with(|| series(&cols, &col_lines, level));
                for (ri, r) in row_lines.iter().enumerate().filter(|(_, l)| l.values) {
                    if ri % 4096 == 0 {
                        check(ctl)?;
                    }
                    for s in ss.iter() {
                        along(
                            show,
                            s,
                            base,
                            &|i| cube.value(r.node, col_lines[i].node, v),
                            &mut |i, x| out[body + ri][col_at(i)] = x,
                        );
                    }
                }
            }
            continue;
        }
        for (ri, r) in row_lines.iter().enumerate().filter(|(_, l)| l.values) {
            if ri % 4096 == 0 {
                check(ctl)?;
            }
            for (ci, c) in col_lines.iter().enumerate() {
                let x = cube.value(r.node, c.node, v);
                out[body + ri][col_at(ci)] = match show {
                    PivotShow::PercentOfGrand => percent(&x, &cube.value(0, 0, v)),
                    PivotShow::PercentOfRow => percent(&x, &cube.value(r.node, 0, v)),
                    PivotShow::PercentOfCol => percent(&x, &cube.value(0, c.node, v)),
                    _ => x,
                };
            }
        }
    }

    let describe = |axis: &Axis, ls: &[Line]| -> Vec<PivotLine> {
        ls.iter()
            .map(|l| PivotLine {
                kind: l.kind,
                items: match l.depth {
                    0 => Vec::new(),
                    d => axis.leaves[l.leaf as usize][..d].to_vec(),
                },
            })
            .collect()
    };
    let layout = PivotLayout {
        row_lines: describe(&rows, &row_lines),
        col_lines: describe(&cols, &col_lines),
        header_rows: header_rows as u32,
        label_cols: label_cols as u32,
        records,
        items: groups.items,
    };
    Ok(PivotOutput {
        width: out.iter().map(Vec::len).max().unwrap_or(0) as u32,
        cells: out,
        page_rows: page_rows as u32,
        layout,
        fields: Vec::new(),
    })
}

/// The report filters above the body, and the blank row after them.
fn filter_rows(
    spec: &PivotSpec,
    fields: &[String],
    items: &[PivotItems],
    out: &mut Vec<Vec<Value>>,
) {
    if spec.filters.is_empty() {
        return;
    }
    for flt in &spec.filters {
        let it = items.iter().find(|i| i.field == flt.field);
        let shown: Vec<&Value> = it.map_or_else(Vec::new, |i| {
            let all = i.items.iter().zip(&i.hidden);
            all.filter(|(_, h)| !**h).map(|(v, _)| v).collect()
        });
        let any_hidden = it.is_some_and(|i| i.hidden.iter().any(|h| *h));
        let shows = match shown[..] {
            _ if !any_hidden => text("(All)"),
            [Value::Empty] => text("(blank)"),
            [v] => v.clone(),
            _ => text("(Multiple Items)"),
        };
        out.push(vec![text(spec.field_name(flt.field, fields)), shows]);
    }
    out.push(Vec::new());
}
