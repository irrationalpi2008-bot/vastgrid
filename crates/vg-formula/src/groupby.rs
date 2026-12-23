//! GROUPBY and PIVOTBY: group the rows of a table by one or more key columns and aggregate a
//! value column per group with a lambda (`SUM`, `PERCENTOF`, `LAMBDA(x, ...)`). They take a
//! function argument, so like MAP and BYROW they are special forms of the evaluator.
//!
//! Layout (Excel 365 semantics):
//! - GROUPBY spills the key columns followed by one column per aggregated value: an optional
//!   header row, one row per group, subtotal rows (key prefix, the deeper key cells blank) and a
//!   grand-total row whose first cell is `Total`.
//! - PIVOTBY spills a cross table: column-key header rows across the top, row keys down the
//!   left, the aggregate of each (row group, column group) intersection in the body (blank when
//!   no source row falls in both), with total rows and columns.
//!
//! Groups are formed hierarchically (each key column subdivides the groups of the previous
//! one) and keys compare like SORT does (numbers < text < logicals < errors < blanks, text
//! case-insensitively; the first occurrence of a key is shown). A function taking two
//! parameters (`PERCENTOF` or a two-parameter LAMBDA) receives the group's values and the
//! values of the reference set (GROUPBY: every row kept by the filter; PIVOTBY: chosen by
//! `relative_to`).
use crate::eval::{Ev, R};
use crate::lambda::{bare, one, Bound, Closure, MAX_CELLS};
use crate::Expr;
use std::cell::{OnceCell, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use vg_core::coerce::{cmp_values, to_bool, to_number};
use vg_core::{ArrayVal, ErrorKind, Locale, Value};

type Res<T> = Result<T, ErrorKind>;

/// One aggregation function.
struct Agg {
    f: Rc<Closure>,
    /// Called with (group values, reference values), as PERCENTOF.
    two: bool,
    /// Header of its result column when several functions are given.
    name: Value,
    /// For PERCENTOF passed by name: SUM, so that the reference total is summed once per
    /// reference set instead of once per group.
    sum: Option<Rc<Closure>>,
}

/// One value column of the rows a two-parameter function compares a group with, built once
/// and shared by every group that uses the same reference set.
struct Reference {
    col: Value,
    /// SUM of `col` (PERCENTOF's denominator), computed on first use.
    sum: OnceCell<Res<Value>>,
}

/// References by (row group, column group, value column): the rows in both groups. Node 0 of
/// a tree is its root (every kept row); GROUPBY uses (0, 0, column).
type RefCache = RefCell<HashMap<(usize, usize, usize), Rc<Reference>>>;

/// PERCENTOF from the two sums: errors first, a zero total is #DIV/0!.
fn percent(part: Value, total: Value) -> Value {
    match (part, total) {
        (Value::Error(k), _) | (_, Value::Error(k)) => Value::Error(k),
        (Value::Number(_), Value::Number(0.0)) => Value::Error(ErrorKind::Div0),
        (Value::Number(p), Value::Number(t)) if (p / t).is_finite() => Value::Number(p / t),
        (Value::Number(_), Value::Number(_)) => Value::Error(ErrorKind::Num),
        _ => Value::Error(ErrorKind::Value),
    }
}

/// Header-row handling of `field_headers`.
#[derive(Clone, Copy)]
struct Headers {
    /// The first row of the inputs is a header row (not data).
    has: bool,
    /// The result starts with header labels.
    show: bool,
}

/// What a row (or, in PIVOTBY, a column) of the result shows.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    /// A group of the deepest level.
    Leaf,
    /// The subtotal of a group above the deepest level.
    Sub,
    /// The grand total.
    Grand,
}

/// A group: the rows whose keys start with `key`.
struct Node {
    key: Vec<Value>,
    /// Data rows of the group, ascending.
    rows: Vec<usize>,
    children: Vec<usize>,
    parent: usize,
    level: usize,
}

/// The groups of one axis. Node 0 is the root (every kept row).
struct Tree {
    nodes: Vec<Node>,
    /// `path[level][row]`: the node of that level holding a data row (usize::MAX when the row
    /// was filtered out).
    path: Vec<Vec<usize>>,
    /// Number of key columns.
    k: usize,
}

fn at(a: &ArrayVal, r: usize, c: usize) -> &Value {
    &a.data[r * a.cols as usize + c]
}

/// Group/sort order of keys: SORT's order, distinct errors kept apart.
fn key_cmp(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Error(x), Value::Error(y)) => (*x as u8).cmp(&(*y as u8)),
        _ => cmp_values(a, b),
    }
}

/// Rows `skip..` of `a` (the data below a header row).
fn body(a: &ArrayVal, skip: usize) -> ArrayVal {
    let cols = a.cols as usize;
    ArrayVal {
        rows: a.rows - skip as u32,
        cols: a.cols,
        data: a.data[skip * cols..].to_vec(),
    }
}

impl Tree {
    /// Groups `rows` (ascending data-row indices of `keys`) level by level; `table` groups by
    /// the whole key at once (GROUPBY's field_relationship 1).
    fn build(keys: &ArrayVal, rows: Vec<usize>, total: usize, table: bool) -> Tree {
        let k = keys.cols as usize;
        let levels = if table { 1 } else { k };
        let mut path = vec![vec![usize::MAX; total]; levels + 1];
        for &r in &rows {
            path[0][r] = 0;
        }
        let mut t = Tree {
            nodes: vec![Node {
                key: Vec::new(),
                rows,
                children: Vec::new(),
                parent: 0,
                level: 0,
            }],
            path,
            k,
        };
        let mut todo = vec![0usize];
        while let Some(id) = todo.pop() {
            let level = t.nodes[id].level;
            if level == levels {
                continue;
            }
            let cols = if table { 0..k } else { level..level + 1 };
            let cmp = |a: &usize, b: &usize| {
                cols.clone()
                    .map(|c| key_cmp(at(keys, *a, c), at(keys, *b, c)))
                    .find(|o| o.is_ne())
                    .unwrap_or(Ordering::Equal)
            };
            let mut sorted = t.nodes[id].rows.clone();
            // Stable: each group keeps its rows ascending.
            sorted.sort_by(cmp);
            let mut start = 0;
            while start < sorted.len() {
                let mut end = start + 1;
                while end < sorted.len() && cmp(&sorted[start], &sorted[end]).is_eq() {
                    end += 1;
                }
                let first = sorted[start];
                let mut key = t.nodes[id].key.clone();
                key.extend(cols.clone().map(|c| at(keys, first, c).clone()));
                let child = t.nodes.len();
                for &r in &sorted[start..end] {
                    t.path[level + 1][r] = child;
                }
                t.nodes.push(Node {
                    key,
                    rows: sorted[start..end].to_vec(),
                    children: Vec::new(),
                    parent: id,
                    level: level + 1,
                });
                t.nodes[id].children.push(child);
                todo.push(child);
                start = end;
            }
        }
        t
    }

    /// Orders the children of every group by `spec` ((0-based column, descending): key
    /// columns first, then value columns compared through `vals[node][j]`), ties by key.
    fn sort(&mut self, spec: &[(usize, bool)], vals: &[Vec<Value>]) {
        let k = self.k;
        for id in 0..self.nodes.len() {
            let mut ch = std::mem::take(&mut self.nodes[id].children);
            let nodes = &self.nodes;
            ch.sort_by(|&a, &b| {
                let (na, nb) = (&nodes[a], &nodes[b]);
                for &(i, desc) in spec {
                    let o = if i < k {
                        match (na.key.get(i), nb.key.get(i)) {
                            (Some(x), Some(y)) => key_cmp(x, y),
                            _ => Ordering::Equal,
                        }
                    } else {
                        key_cmp(&vals[a][i - k], &vals[b][i - k])
                    };
                    let o = if desc { o.reverse() } else { o };
                    if o.is_ne() {
                        return o;
                    }
                }
                na.key
                    .iter()
                    .zip(&nb.key)
                    .map(|(x, y)| key_cmp(x, y))
                    .find(|o| o.is_ne())
                    .unwrap_or(Ordering::Equal)
            });
            self.nodes[id].children = ch;
        }
    }

    /// The rows (columns) of the result in order: groups depth-first, subtotals of the levels
    /// 1..|depth|-1 after (depth < 0: before) their groups, the grand total last (first).
    fn slots(&self, depth: i64, table: bool) -> Vec<(usize, Kind)> {
        let top = depth < 0;
        let d = depth.unsigned_abs() as usize;
        let sub_levels = if table {
            0
        } else {
            d.saturating_sub(1).min(self.k.saturating_sub(1))
        };
        let mut out = Vec::new();
        if d > 0 && top {
            out.push((0, Kind::Grand));
        }
        self.walk(0, sub_levels, top, &mut out);
        if d > 0 && !top {
            out.push((0, Kind::Grand));
        }
        out
    }

    fn walk(&self, id: usize, sub_levels: usize, top: bool, out: &mut Vec<(usize, Kind)>) {
        let n = &self.nodes[id];
        if n.children.is_empty() {
            out.push((id, Kind::Leaf));
            return;
        }
        let sub = n.level >= 1 && n.level <= sub_levels;
        if sub && top {
            out.push((id, Kind::Sub));
        }
        for &c in &n.children {
            self.walk(c, sub_levels, top, out);
        }
        if sub && !top {
            out.push((id, Kind::Sub));
        }
    }

    /// Key cells of a result row (column): the key of a group, the key prefix of a subtotal
    /// (deeper cells blank), `Total` and blanks for the grand total.
    fn labels(&self, id: usize, kind: Kind) -> Vec<Value> {
        let mut v: Vec<Value> = match kind {
            Kind::Grand => vec![Value::Text("Total".into())],
            _ => self.nodes[id].key.clone(),
        };
        v.resize(self.k, Value::Empty);
        v
    }

    /// The rows of `id` that are also in node `other` of tree `t` (on the other axis).
    fn meet(&self, id: usize, t: &Tree, other: usize) -> Vec<usize> {
        let lv = t.nodes[other].level;
        self.nodes[id]
            .rows
            .iter()
            .copied()
            .filter(|&r| t.path[lv][r] == other)
            .collect()
    }
}

/// The aggregated result columns: (function, value column) pairs, function-major.
fn outputs(funcs: &[Agg], nvals: usize) -> Vec<(usize, usize)> {
    (0..funcs.len())
        .flat_map(|f| (0..nvals).map(move |v| (f, v)))
        .collect()
}

/// Shape check and conversion of an output grid.
fn grid(rows: Vec<Vec<Value>>) -> Res<R> {
    let cols = rows.first().map_or(0, Vec::len);
    if rows.is_empty() || cols == 0 {
        return Err(ErrorKind::Calc);
    }
    let data: Vec<Value> = rows.into_iter().flatten().collect();
    Ok(R::V(Value::Array(Arc::new(ArrayVal {
        rows: (data.len() / cols) as u32,
        cols: cols as u32,
        data,
    }))))
}

fn too_big(rows: usize, cols: usize) -> Res<()> {
    if rows as u64 * cols as u64 > MAX_CELLS {
        Err(ErrorKind::Num)
    } else {
        Ok(())
    }
}

fn column(vals: &ArrayVal, c: usize, rows: &[usize]) -> Value {
    Value::Array(Arc::new(ArrayVal {
        rows: rows.len() as u32,
        cols: 1,
        data: rows.iter().map(|&r| at(vals, r, c).clone()).collect(),
    }))
}

impl Ev<'_> {
    /// An optional whole-number argument (None when absent or omitted).
    fn opt_int(&self, args: &[Expr], i: usize) -> Res<Option<i64>> {
        match args.get(i) {
            None | Some(Expr::Missing) => Ok(None),
            Some(e) => Ok(Some(self.count_arg(e)? as i64)),
        }
    }

    /// An optional whole number restricted to `lo..=hi` (else #VALUE!).
    fn opt_choice(&self, args: &[Expr], i: usize, lo: i64, hi: i64) -> Res<Option<i64>> {
        match self.opt_int(args, i)? {
            Some(x) if !(lo..=hi).contains(&x) => Err(ErrorKind::Value),
            x => Ok(x),
        }
    }

    /// The function argument: one lambda or eta-reduced function, or several stacked with
    /// HSTACK/VSTACK (`HSTACK(SUM, PERCENTOF)`), one result column each.
    fn agg_fns(&self, e: &Expr) -> Res<Vec<Agg>> {
        let parts: Vec<&Expr> = match e {
            Expr::Call { name, args }
                if !args.is_empty()
                    && matches!(
                        bare(name).to_ascii_uppercase().as_str(),
                        "HSTACK" | "VSTACK"
                    ) =>
            {
                args.iter().collect()
            }
            e => vec![e],
        };
        let mut out = Vec::with_capacity(parts.len());
        for p in parts {
            let c = match self.eval_any(p, false) {
                Bound::Fn(c) => c,
                Bound::Val(R::V(Value::Error(k))) => return Err(k),
                _ => return Err(ErrorKind::Value),
            };
            let (two, name) = match &*c {
                Closure::Builtin(n) => (n == "PERCENTOF", Value::Text(n.as_str().into())),
                Closure::Lambda { .. } => {
                    if c.accepts(1) {
                        (false, Value::Text("LAMBDA".into()))
                    } else if c.accepts(2) {
                        (true, Value::Text("LAMBDA".into()))
                    } else {
                        return Err(ErrorKind::Value);
                    }
                }
            };
            let sum = matches!(&*c, Closure::Builtin(n) if n == "PERCENTOF")
                .then(|| Rc::new(Closure::Builtin("SUM".into())));
            out.push(Agg {
                f: c,
                two,
                name,
                sum,
            });
        }
        Ok(out)
    }

    /// `field_headers` (0 no, 1 yes but hidden, 2 no but generated, 3 yes and shown; omitted:
    /// yes and shown when the first value is text and the one below it a number).
    fn headers(&self, args: &[Expr], i: usize, values: &ArrayVal) -> Res<Headers> {
        let h = match self.opt_choice(args, i, 0, 3)? {
            Some(h) => h,
            None => {
                let looks = values.rows >= 2
                    && matches!(at(values, 0, 0), Value::Text(_))
                    && matches!(at(values, 1, 0), Value::Number(_));
                if looks {
                    3
                } else {
                    0
                }
            }
        };
        Ok(Headers {
            has: h == 1 || h == 3,
            show: h == 2 || h == 3,
        })
    }

    /// Data rows kept by `filter_array` (a column of logicals as tall as the inputs, header
    /// row included); every row when it is omitted.
    fn kept_rows(&self, args: &[Expr], i: usize, total: usize, skip: usize) -> Res<Vec<usize>> {
        let f = match args.get(i) {
            None | Some(Expr::Missing) => return Ok((0..total).collect()),
            Some(e) => self.array_arg(e)?,
        };
        if f.cols != 1 || f.rows as usize != total + skip {
            return Err(ErrorKind::Value);
        }
        let mut out = Vec::new();
        for r in 0..total {
            let v = &f.data[r + skip];
            let keep = match v {
                Value::Error(k) => return Err(*k),
                Value::Text(t) => match to_number(v, Locale::en_us()) {
                    Ok(x) => x != 0.0,
                    Err(_) if t.eq_ignore_ascii_case("TRUE") => true,
                    Err(_) if t.eq_ignore_ascii_case("FALSE") => false,
                    Err(_) => return Err(ErrorKind::Value),
                },
                v => to_bool(v)?,
            };
            if keep {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// A sort-order argument: 1-based column numbers (negative = descending) up to `max`.
    fn sort_spec(&self, args: &[Expr], i: usize, max: usize) -> Res<Vec<(usize, bool)>> {
        let a = match args.get(i) {
            None | Some(Expr::Missing) => return Ok(Vec::new()),
            Some(e) => self.array_arg(e)?,
        };
        let mut out = Vec::with_capacity(a.data.len());
        for v in a.data.iter() {
            if let Value::Error(k) = v {
                return Err(*k);
            }
            let x = to_number(v, Locale::en_us())?.trunc();
            if x == 0.0 || x.abs() > max as f64 {
                return Err(ErrorKind::Value);
            }
            out.push((x.abs() as usize - 1, x < 0.0));
        }
        Ok(out)
    }

    /// One aggregate: `f` over the values of column `c` in `rows` (and the reference
    /// values, for a two-parameter function).
    fn agg(
        &self,
        f: &Agg,
        vals: &ArrayVal,
        c: usize,
        rows: &[usize],
        reference: Option<&Reference>,
    ) -> Res<Value> {
        let part = column(vals, c, rows);
        match (reference, &f.sum) {
            (Some(r), Some(sum)) => {
                let s = self.cell_of(self.apply(sum, vec![one(part)], false))?;
                let total = r
                    .sum
                    .get_or_init(|| self.cell_of(self.apply(sum, vec![one(r.col.clone())], false)))
                    .clone()?;
                Ok(percent(s, total))
            }
            (Some(r), None) if f.two => {
                self.cell_of(self.apply(&f.f, vec![one(part), one(r.col.clone())], false))
            }
            _ => self.cell_of(self.apply(&f.f, vec![one(part)], false)),
        }
    }

    /// The reference of `key` (row group, column group, value column) from `cache`, built
    /// from `rows` (the rows in both groups) when first asked for.
    fn reference(
        cache: &RefCache,
        key: (usize, usize, usize),
        vals: &ArrayVal,
        rows: impl FnOnce() -> Vec<usize>,
    ) -> Rc<Reference> {
        if let Some(r) = cache.borrow().get(&key) {
            return r.clone();
        }
        let r = Rc::new(Reference {
            col: column(vals, key.2, &rows()),
            sum: OnceCell::new(),
        });
        cache.borrow_mut().insert(key, r.clone());
        r
    }

    /// Sort values of every group of `t` for the value columns `spec` refers to (a
    /// two-parameter function compares with every kept row).
    fn sort_vals(
        &self,
        t: &Tree,
        spec: &[(usize, bool)],
        funcs: &[Agg],
        outs: &[(usize, usize)],
        vals: &ArrayVal,
        cache: &RefCache,
    ) -> Res<Vec<Vec<Value>>> {
        let mut sv = vec![vec![Value::Empty; outs.len()]; t.nodes.len()];
        for &(i, _) in spec {
            let Some(j) = i.checked_sub(t.k) else {
                continue;
            };
            let (f, c) = outs[j];
            let r = funcs[f]
                .two
                .then(|| Self::reference(cache, (0, 0, c), vals, || t.nodes[0].rows.clone()));
            for (id, n) in t.nodes.iter().enumerate().skip(1) {
                sv[id][j] = self.agg(&funcs[f], vals, c, &n.rows, r.as_deref())?;
            }
        }
        Ok(sv)
    }

    /// Header of result column `(f, v)`: the value column's header (or `Value n`) for a
    /// single function, else the function's name.
    fn out_header(funcs: &[Agg], f: usize, v: usize, vals_head: &[Value]) -> Value {
        if funcs.len() > 1 {
            funcs[f].name.clone()
        } else {
            vals_head[v].clone()
        }
    }

    /// Header labels of the columns of `a`: its first row when it has headers, else
    /// `"{generated} n"`.
    fn head_labels(a: &ArrayVal, has: bool, generated: &str) -> Vec<Value> {
        (0..a.cols as usize)
            .map(|c| {
                if has {
                    at(a, 0, c).clone()
                } else {
                    Value::Text(format!("{generated} {}", c + 1).into())
                }
            })
            .collect()
    }

    /// GROUPBY(row_fields, values, function, [field_headers], [total_depth], [sort_order],
    /// [filter_array], [field_relationship]).
    pub(crate) fn f_groupby(&self, args: &[Expr]) -> R {
        if !(3..=8).contains(&args.len()) {
            return R::V(Value::Error(ErrorKind::Value));
        }
        self.groupby(args).unwrap_or_else(|k| R::V(Value::Error(k)))
    }

    fn groupby(&self, args: &[Expr]) -> Res<R> {
        let keys_raw = self.array_arg(&args[0])?;
        let vals_raw = self.array_arg(&args[1])?;
        if keys_raw.rows != vals_raw.rows {
            return Err(ErrorKind::Value);
        }
        let funcs = self.agg_fns(&args[2])?;
        let h = self.headers(args, 3, &vals_raw)?;
        let skip = h.has as usize;
        if keys_raw.rows as usize <= skip {
            return Err(ErrorKind::Calc);
        }
        let table = self.opt_choice(args, 7, 0, 1)? == Some(1);
        let k = keys_raw.cols as usize;
        let depth = self
            .opt_int(args, 4)?
            .unwrap_or(if table { 1 } else { k as i64 });
        let outs = outputs(&funcs, vals_raw.cols as usize);
        let spec = self.sort_spec(args, 5, k + outs.len())?;
        let keys = body(&keys_raw, skip);
        let vals = body(&vals_raw, skip);
        let total = keys.rows as usize;
        let rows = self.kept_rows(args, 6, total, skip)?;
        if rows.is_empty() {
            return Err(ErrorKind::Calc);
        }
        let mut t = Tree::build(&keys, rows, total, table);
        let cache = RefCache::default();
        let sv = self.sort_vals(&t, &spec, &funcs, &outs, &vals, &cache)?;
        t.sort(&spec, &sv);
        let slots = t.slots(depth, table);
        too_big(slots.len() + h.show as usize, k + outs.len())?;

        let mut out = Vec::with_capacity(slots.len() + 1);
        if h.show {
            let mut row = Self::head_labels(&keys_raw, h.has, "Row Field");
            let vh = Self::head_labels(&vals_raw, h.has, "Value");
            row.extend(
                outs.iter()
                    .map(|&(f, v)| Self::out_header(&funcs, f, v, &vh)),
            );
            out.push(row);
        }
        // A two-parameter function compares each group with every kept row.
        let refs: Vec<Option<Rc<Reference>>> = outs
            .iter()
            .map(|&(f, c)| {
                funcs[f]
                    .two
                    .then(|| Self::reference(&cache, (0, 0, c), &vals, || t.nodes[0].rows.clone()))
            })
            .collect();
        for (id, kind) in slots {
            let mut row = t.labels(id, kind);
            for (j, &(f, c)) in outs.iter().enumerate() {
                let r = refs[j].as_deref();
                row.push(self.agg(&funcs[f], &vals, c, &t.nodes[id].rows, r)?);
            }
            out.push(row);
        }
        grid(out)
    }

    /// PIVOTBY(row_fields, col_fields, values, function, [field_headers], [row_total_depth],
    /// [row_sort_order], [col_total_depth], [col_sort_order], [filter_array], [relative_to]).
    pub(crate) fn f_pivotby(&self, args: &[Expr]) -> R {
        if !(4..=11).contains(&args.len()) {
            return R::V(Value::Error(ErrorKind::Value));
        }
        self.pivotby(args).unwrap_or_else(|k| R::V(Value::Error(k)))
    }

    fn pivotby(&self, args: &[Expr]) -> Res<R> {
        let rk_raw = self.array_arg(&args[0])?;
        let ck_raw = self.array_arg(&args[1])?;
        let vals_raw = self.array_arg(&args[2])?;
        if rk_raw.rows != vals_raw.rows || ck_raw.rows != vals_raw.rows {
            return Err(ErrorKind::Value);
        }
        let funcs = self.agg_fns(&args[3])?;
        let h = self.headers(args, 4, &vals_raw)?;
        let skip = h.has as usize;
        if vals_raw.rows as usize <= skip {
            return Err(ErrorKind::Calc);
        }
        let (kr, kc) = (rk_raw.cols as usize, ck_raw.cols as usize);
        let row_depth = self.opt_int(args, 5)?.unwrap_or(kr as i64);
        let col_depth = self.opt_int(args, 7)?.unwrap_or(kc as i64);
        let outs = outputs(&funcs, vals_raw.cols as usize);
        let rspec = self.sort_spec(args, 6, kr + outs.len())?;
        let cspec = self.sort_spec(args, 8, kc + outs.len())?;
        let relative = self.opt_choice(args, 10, 0, 4)?.unwrap_or(0);
        let rk = body(&rk_raw, skip);
        let ck = body(&ck_raw, skip);
        let vals = body(&vals_raw, skip);
        let total = vals.rows as usize;
        let rows = self.kept_rows(args, 9, total, skip)?;
        if rows.is_empty() {
            return Err(ErrorKind::Calc);
        }
        let mut rt = Tree::build(&rk, rows.clone(), total, false);
        let mut ct = Tree::build(&ck, rows, total, false);
        let cache = RefCache::default();
        let sv = self.sort_vals(&rt, &rspec, &funcs, &outs, &vals, &cache)?;
        rt.sort(&rspec, &sv);
        let sv = self.sort_vals(&ct, &cspec, &funcs, &outs, &vals, &cache)?;
        ct.sort(&cspec, &sv);
        let rslots = rt.slots(row_depth, false);
        let cslots = ct.slots(col_depth, false);
        let extra = (outs.len() > 1 || h.show) as usize;
        let width = kr + cslots.len() * outs.len();
        too_big(kc + extra + rslots.len(), width)?;

        let mut out = Vec::with_capacity(kc + extra + rslots.len());
        let col_labels: Vec<Vec<Value>> = cslots.iter().map(|&(id, k)| ct.labels(id, k)).collect();
        let col_heads = Self::head_labels(&ck_raw, h.has, "Col Field");
        for i in 0..kc {
            let mut row = vec![Value::Empty; kr];
            if h.show {
                row[kr - 1] = col_heads[i].clone();
            }
            for l in &col_labels {
                row.extend(std::iter::repeat_n(l[i].clone(), outs.len()));
            }
            out.push(row);
        }
        if extra == 1 {
            let mut row = if h.show {
                Self::head_labels(&rk_raw, h.has, "Row Field")
            } else {
                vec![Value::Empty; kr]
            };
            let vh = Self::head_labels(&vals_raw, h.has, "Value");
            for _ in &cslots {
                row.extend(
                    outs.iter()
                        .map(|&(f, v)| Self::out_header(&funcs, f, v, &vh)),
                );
            }
            out.push(row);
        }
        // The rows of the current row group, bucketed by column group (every level), filled
        // in one pass over the group's rows.
        let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); ct.nodes.len()];
        let mut touched: Vec<usize> = Vec::new();
        for &(rid, rkind) in &rslots {
            for &r in &rt.nodes[rid].rows {
                for level in &ct.path {
                    let n = level[r];
                    if buckets[n].is_empty() {
                        touched.push(n);
                    }
                    buckets[n].push(r);
                }
            }
            let mut row = rt.labels(rid, rkind);
            let rparent = rt.nodes[rid].parent;
            for &(cid, _) in &cslots {
                let cell = &buckets[cid];
                for &(f, c) in &outs {
                    if cell.is_empty() {
                        row.push(Value::Empty);
                        continue;
                    }
                    let reference = funcs[f].two.then(|| {
                        // The (row group, column group) whose rows the cell is compared with.
                        let (rg, cg) = match relative {
                            // Column total: every row of the column group.
                            0 => (0, cid),
                            // Row total: every column of the row group.
                            1 => (rid, 0),
                            // Grand total.
                            2 => (0, 0),
                            // Parent column total (same row group).
                            3 => (rid, ct.nodes[cid].parent),
                            // Parent row total (same column group).
                            _ => (rparent, cid),
                        };
                        Self::reference(&cache, (rg, cg, c), &vals, || {
                            if rg == rid {
                                buckets[cg].clone()
                            } else if cg == 0 {
                                rt.nodes[rg].rows.clone()
                            } else {
                                rt.meet(rg, &ct, cg)
                            }
                        })
                    });
                    row.push(self.agg(&funcs[f], &vals, c, cell, reference.as_deref())?);
                }
            }
            for n in touched.drain(..) {
                buckets[n].clear();
            }
            out.push(row);
        }
        grid(out)
    }
}

#[cfg(test)]
mod tests {
    use crate::lambda::tests::Col;
    use vg_core::{CellRef, ErrorKind, SheetId, Value};

    fn dynamic(src: &str) -> Value {
        let reg = vg_fn::default_registry();
        let env = crate::EvalEnv {
            sheet: SheetId(0),
            at: CellRef { row: 99, col: 99 },
            now: Some(45000.0),
            rand: Some(0.5),
        };
        crate::eval_dynamic(src, &Col, &reg, &env)
    }

    /// The rows of an array result, cells rendered compactly (`_` = blank).
    fn rows(v: Value) -> Vec<String> {
        let Value::Array(a) = v else {
            return vec![format!("{v:?}")];
        };
        a.data
            .chunks(a.cols as usize)
            .map(|r| {
                r.iter()
                    .map(|c| match c {
                        Value::Empty => "_".to_string(),
                        Value::Text(t) if t.is_empty() => "\"\"".to_string(),
                        Value::Number(x) => format!("{x}"),
                        Value::Text(t) => t.to_string(),
                        Value::Bool(b) => format!("{b}").to_uppercase(),
                        Value::Error(e) => format!("{e:?}"),
                        Value::Array(_) => "{..}".into(),
                    })
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .collect()
    }

    fn check(src: &str, want: &[&str]) {
        assert_eq!(rows(dynamic(src)), want, "{src}");
    }

    fn e(src: &str) -> Value {
        dynamic(src)
    }

    // Sales data in the style of Microsoft's GROUPBY/PIVOTBY examples.
    const REGION: &str = r#"{"Region";"East";"West";"East";"North";"West";"East"}"#;
    const PRODUCT: &str = r#"{"Product";"Pen";"Pen";"Ink";"Ink";"Ink";"Pen"}"#;
    const YEAR: &str = r#"{"Year";2023;2023;2024;2023;2024;2024}"#;
    const SALES: &str = r#"{"Sales";10;20;30;40;50;60}"#;

    fn f(fmt: &str) -> String {
        fmt.replace("REGION", REGION)
            .replace("PRODUCT", PRODUCT)
            .replace("YEAR", YEAR)
            .replace("SALES", SALES)
    }

    #[test]
    fn groupby_basic_with_detected_headers() {
        check(
            &f("GROUPBY(REGION,SALES,SUM)"),
            &[
                "Region | Sales",
                "East | 100",
                "North | 40",
                "West | 70",
                "Total | 210",
            ],
        );
        // No headers: the header row is a group of its own ("Region" sorts after "North").
        check(
            &f("GROUPBY(REGION,SALES,COUNTA,0,0)"),
            &["East | 3", "North | 1", "Region | 1", "West | 2"],
        );
        // 1 = headers present but not shown; 2 = generated.
        check(
            &f("GROUPBY(REGION,SALES,SUM,1,0)"),
            &["East | 100", "North | 40", "West | 70"],
        );
        check(
            "GROUPBY({\"a\";\"b\";\"a\"},{1;2;3},SUM,2,0)",
            &["Row Field 1 | Value 1", "a | 4", "b | 2"],
        );
    }

    #[test]
    fn groupby_totals_and_subtotals() {
        // Two key columns: grand total and level-1 subtotals by default.
        check(
            &f("GROUPBY(HSTACK(REGION,PRODUCT),SALES,SUM)"),
            &[
                "Region | Product | Sales",
                "East | Ink | 30",
                "East | Pen | 70",
                "East | _ | 100",
                "North | Ink | 40",
                "North | _ | 40",
                "West | Ink | 50",
                "West | Pen | 20",
                "West | _ | 70",
                "Total | _ | 210",
            ],
        );
        check(
            &f("GROUPBY(HSTACK(REGION,PRODUCT),SALES,SUM,3,1)"),
            &[
                "Region | Product | Sales",
                "East | Ink | 30",
                "East | Pen | 70",
                "North | Ink | 40",
                "West | Ink | 50",
                "West | Pen | 20",
                "Total | _ | 210",
            ],
        );
        // Totals at the top.
        check(
            &f("GROUPBY(HSTACK(REGION,PRODUCT),SALES,SUM,3,-2)"),
            &[
                "Region | Product | Sales",
                "Total | _ | 210",
                "East | _ | 100",
                "East | Ink | 30",
                "East | Pen | 70",
                "North | _ | 40",
                "North | Ink | 40",
                "West | _ | 70",
                "West | Ink | 50",
                "West | Pen | 20",
            ],
        );
        check(
            &f("GROUPBY(REGION,SALES,SUM,3,-1)"),
            &[
                "Region | Sales",
                "Total | 210",
                "East | 100",
                "North | 40",
                "West | 70",
            ],
        );
    }

    #[test]
    fn groupby_sort_order() {
        // Descending by the value column.
        check(
            &f("GROUPBY(REGION,SALES,SUM,3,1,-2)"),
            &[
                "Region | Sales",
                "East | 100",
                "West | 70",
                "North | 40",
                "Total | 210",
            ],
        );
        // Descending by the key.
        check(
            &f("GROUPBY(REGION,SALES,SUM,3,0,-1)"),
            &["Region | Sales", "West | 70", "North | 40", "East | 100"],
        );
        // Several keys: regions descending, products by value ascending within each region.
        check(
            &f("GROUPBY(HSTACK(REGION,PRODUCT),SALES,SUM,3,0,{-1,3})"),
            &[
                "Region | Product | Sales",
                "West | Pen | 20",
                "West | Ink | 50",
                "North | Ink | 40",
                "East | Ink | 30",
                "East | Pen | 70",
            ],
        );
        // Sorting by a value column orders the level-1 groups by their subtotals.
        check(
            &f("GROUPBY(HSTACK(REGION,PRODUCT),SALES,SUM,3,0,3)"),
            &[
                "Region | Product | Sales",
                "North | Ink | 40",
                "West | Pen | 20",
                "West | Ink | 50",
                "East | Ink | 30",
                "East | Pen | 70",
            ],
        );
        assert_eq!(
            e(&f("GROUPBY(REGION,SALES,SUM,3,1,3)")),
            Value::Error(ErrorKind::Value)
        );
        assert_eq!(
            e(&f("GROUPBY(REGION,SALES,SUM,3,1,0)")),
            Value::Error(ErrorKind::Value)
        );
    }

    #[test]
    fn groupby_filter_and_lambdas() {
        // The filter has a cell for the header row too.
        check(
            &f("GROUPBY(REGION,SALES,SUM,3,1,,REGION<>\"West\")"),
            &["Region | Sales", "East | 100", "North | 40", "Total | 140"],
        );
        check(
            &f("GROUPBY(REGION,SALES,LAMBDA(x,MAX(x)-MIN(x)),3,0)"),
            &["Region | Sales", "East | 50", "North | 0", "West | 30"],
        );
        check(
            &f("GROUPBY(REGION,SALES,AVERAGE,3,0)"),
            &[
                "Region | Sales",
                "East | 33.333333333333336",
                "North | 40",
                "West | 35",
            ],
        );
        check(
            &f("GROUPBY(REGION,SALES,ARRAYTOTEXT,3,0)"),
            &[
                "Region | Sales",
                "East | 10, 30, 60",
                "North | 40",
                "West | 20, 50",
            ],
        );
        // Several functions: one column each, headed by the function name.
        check(
            &f("GROUPBY(REGION,SALES,HSTACK(SUM,COUNT),3,1)"),
            &[
                "Region | SUM | COUNT",
                "East | 100 | 3",
                "North | 40 | 1",
                "West | 70 | 2",
                "Total | 210 | 6",
            ],
        );
        // Several value columns.
        check(
            &f("GROUPBY(REGION,HSTACK(SALES,YEAR),MAX,3,0)"),
            &[
                "Region | Sales | Year",
                "East | 60 | 2024",
                "North | 40 | 2023",
                "West | 50 | 2024",
            ],
        );
        // A filter that keeps nothing.
        assert_eq!(
            e(&f("GROUPBY(REGION,SALES,SUM,3,1,,REGION=\"x\")")),
            Value::Error(ErrorKind::Calc)
        );
    }

    #[test]
    fn groupby_percentof() {
        check(
            "GROUPBY({\"a\";\"b\";\"a\";\"c\"},{1;2;3;4},PERCENTOF,0)",
            &["a | 0.4", "b | 0.2", "c | 0.4", "Total | 1"],
        );
        check(
            "GROUPBY({\"a\";\"b\";\"a\"},{1;2;3},HSTACK(SUM,PERCENTOF),0,0)",
            &["a | 4 | 0.6666666666666666", "b | 2 | 0.3333333333333333"],
        );
        // A two-parameter lambda gets the same reference set.
        check(
            "GROUPBY({\"a\";\"b\";\"a\"},{1;2;3},LAMBDA(x,all,ROWS(x)/ROWS(all)),0,0)",
            &["a | 0.6666666666666666", "b | 0.3333333333333333"],
        );
    }

    #[test]
    fn groupby_keys_and_relationship() {
        // Case-insensitive grouping keeps the first spelling; numbers sort before text,
        // blanks last, distinct errors apart.
        check(
            "GROUPBY({\"b\";\"A\";\"a\";2;1;TRUE},{1;2;3;4;5;6},SUM,0,0)",
            &["1 | 5", "2 | 4", "A | 5", "b | 1", "TRUE | 6"],
        );
        check(
            "GROUPBY({1;#N/A;1;#DIV/0!;#N/A},{1;2;3;4;5},SUM,0,0)",
            &["1 | 4", "Div0 | 4", "NA | 7"],
        );
        // A blank key is a group of its own, sorted last and shown blank.
        check(
            "GROUPBY(IF({1;0;1},{\"x\";0;\"x\"},A9),{1;2;3},SUM,0,0)",
            &["x | 4", "_ | 2"],
        );
        // Table relationship: no subtotals even when asked.
        check(
            &f("GROUPBY(HSTACK(REGION,PRODUCT),SALES,SUM,3,2,,,1)"),
            &[
                "Region | Product | Sales",
                "East | Ink | 30",
                "East | Pen | 70",
                "North | Ink | 40",
                "West | Ink | 50",
                "West | Pen | 20",
                "Total | _ | 210",
            ],
        );
    }

    #[test]
    fn groupby_errors() {
        // Different heights.
        assert_eq!(
            e("GROUPBY({1;2},{1;2;3},SUM)"),
            Value::Error(ErrorKind::Value)
        );
        // Not a function.
        assert_eq!(e("GROUPBY({1;2},{1;2},5)"), Value::Error(ErrorKind::Value));
        assert_eq!(
            e("GROUPBY({1;2},{1;2},NOSUCHFN)"),
            Value::Error(ErrorKind::Name)
        );
        // A lambda of three required parameters cannot aggregate.
        assert_eq!(
            e("GROUPBY({1;2},{1;2},LAMBDA(a,b,c,1))"),
            Value::Error(ErrorKind::Value)
        );
        // A function returning an array.
        assert_eq!(
            e("GROUPBY({1;2},{1;2},LAMBDA(x,x))"),
            Value::Error(ErrorKind::Calc)
        );
        assert_eq!(
            e("GROUPBY({1;2},{1;2},SUM,4)"),
            Value::Error(ErrorKind::Value)
        );
        assert_eq!(
            e("GROUPBY({1;2},{1;2},SUM,,,,,2)"),
            Value::Error(ErrorKind::Value)
        );
        // Filter of the wrong height, or with an error.
        assert_eq!(
            e("GROUPBY({1;2},{1;2},SUM,0,1,,{TRUE})"),
            Value::Error(ErrorKind::Value)
        );
        assert_eq!(
            e("GROUPBY({1;2},{1;2},SUM,0,1,,{TRUE;#N/A})"),
            Value::Error(ErrorKind::NA)
        );
        assert_eq!(e("GROUPBY({1;2},{1;2})"), Value::Error(ErrorKind::Value));
        // An error from the function is a cell of the result.
        check(
            "GROUPBY({\"a\";\"b\"},{1;0},LAMBDA(x,1/x),0,0)",
            &["a | 1", "b | Div0"],
        );
    }

    #[test]
    fn pivotby_basic() {
        check(
            &f("PIVOTBY(REGION,YEAR,SALES,SUM,0,0,,0)"),
            &[
                "_ | 2023 | 2024 | Year",
                "East | 10 | 90 | _",
                "North | 40 | _ | _",
                "Region | _ | _ | 0",
                "West | 20 | 50 | _",
            ],
        );
        // Detected headers, with totals.
        check(
            &f("PIVOTBY(REGION,YEAR,SALES,SUM)"),
            &[
                "Year | 2023 | 2024 | Total",
                "Region | Sales | Sales | Sales",
                "East | 10 | 90 | 100",
                "North | 40 | _ | 40",
                "West | 20 | 50 | 70",
                "Total | 70 | 140 | 210",
            ],
        );
        check(
            &f("PIVOTBY(REGION,YEAR,SALES,SUM,1)"),
            &[
                "_ | 2023 | 2024 | Total",
                "East | 10 | 90 | 100",
                "North | 40 | _ | 40",
                "West | 20 | 50 | 70",
                "Total | 70 | 140 | 210",
            ],
        );
    }

    #[test]
    fn pivotby_depth_sort_and_filter() {
        // Totals at the top and left; columns sorted descending by year.
        check(
            &f("PIVOTBY(REGION,YEAR,SALES,SUM,1,-1,,-1,-1)"),
            &[
                "_ | Total | 2024 | 2023",
                "Total | 210 | 140 | 70",
                "East | 100 | 90 | 10",
                "North | 40 | _ | 40",
                "West | 70 | 50 | 20",
            ],
        );
        // Rows by their totals, descending; filter out North.
        check(
            &f("PIVOTBY(REGION,YEAR,SALES,SUM,1,1,-2,1,,REGION<>\"North\")"),
            &[
                "_ | 2023 | 2024 | Total",
                "East | 10 | 90 | 100",
                "West | 20 | 50 | 70",
                "Total | 30 | 140 | 170",
            ],
        );
        // Columns by their totals (col_sort_order 2 = the value column).
        check(
            &f("PIVOTBY(REGION,YEAR,SALES,SUM,1,0,,0,-2)"),
            &[
                "_ | 2024 | 2023",
                "East | 90 | 10",
                "North | _ | 40",
                "West | 50 | 20",
            ],
        );
        // Two column fields: subtotal columns per year.
        check(
            &f("PIVOTBY(REGION,HSTACK(YEAR,PRODUCT),SALES,SUM,1,0)"),
            &[
                "_ | 2023 | 2023 | 2023 | 2024 | 2024 | 2024 | Total",
                "_ | Ink | Pen | _ | Ink | Pen | _ | _",
                "East | _ | 10 | 10 | 30 | 60 | 90 | 100",
                "North | 40 | _ | 40 | _ | _ | _ | 40",
                "West | _ | 20 | 20 | 50 | _ | 50 | 70",
            ],
        );
    }

    #[test]
    fn pivotby_percentof_relative_to() {
        let base = "PIVOTBY({\"a\";\"a\";\"b\"},{\"x\";\"y\";\"x\"},{1;3;4},PERCENTOF,0,0,,0,,,";
        // Column totals (default): a/x = 1/5.
        check(
            &format!("{base}0)"),
            &["_ | x | y", "a | 0.2 | 1", "b | 0.8 | _"],
        );
        // Row totals: a/x = 1/4.
        check(
            &format!("{base}1)"),
            &["_ | x | y", "a | 0.25 | 0.75", "b | 1 | _"],
        );
        // Grand total: a/x = 1/8.
        check(
            &format!("{base}2)"),
            &["_ | x | y", "a | 0.125 | 0.375", "b | 0.5 | _"],
        );
        assert_eq!(e(&format!("{base}5)")), Value::Error(ErrorKind::Value));
        // Parent totals of a two-level column field: the year's subtotal in the same row.
        check(
            &f("PIVOTBY(REGION,HSTACK(YEAR,PRODUCT),SALES,PERCENTOF,1,0,,1,,,3)"),
            &[
                "_ | 2023 | 2023 | 2024 | 2024 | Total",
                "_ | Ink | Pen | Ink | Pen | _",
                "East | _ | 1 | 0.3333333333333333 | 0.6666666666666666 | 1",
                "North | 1 | _ | _ | _ | 1",
                "West | _ | 1 | 1 | _ | 1",
            ],
        );
    }

    #[test]
    fn pivotby_several_values_and_errors() {
        check(
            "PIVOTBY({\"a\";\"b\"},{\"x\";\"x\"},{1,10;2,20},SUM,0,0,,0)",
            &[
                "_ | x | x",
                "_ | Value 1 | Value 2",
                "a | 1 | 10",
                "b | 2 | 20",
            ],
        );
        check(
            "PIVOTBY({\"a\";\"b\"},{\"x\";\"x\"},{1;2},HSTACK(SUM,MAX),0,0,,0)",
            &["_ | x | x", "_ | SUM | MAX", "a | 1 | 1", "b | 2 | 2"],
        );
        assert_eq!(
            e("PIVOTBY({1;2},{1},{1;2},SUM)"),
            Value::Error(ErrorKind::Value)
        );
        assert_eq!(
            e("PIVOTBY({1;2},{1;2},{1;2})"),
            Value::Error(ErrorKind::Value)
        );
    }

    /// Functions passed by name are calculable; unknown bare names are still undefined.
    #[test]
    fn eta_names_are_supported() {
        let reg = vg_fn::default_registry();
        let check = |src: &str| {
            let ctx = crate::ParseCtx {
                sheet: SheetId(0),
                sheet_names: Vec::new(),
            };
            let e = crate::parse(src, &ctx).expect("parses");
            crate::lambda::unsupported_in(&e, &reg, &|_| None)
        };
        assert_eq!(check("GROUPBY(A1:A3,A1:A3,SUM)"), None);
        assert_eq!(check("PIVOTBY(A1:A3,A1:A3,A1:A3,_xleta.PERCENTOF)"), None);
        assert_eq!(check("BYROW(A1:A3,MAX)"), None);
        assert_eq!(
            check("GROUPBY(A1:A3,A1:A3,Nope)"),
            Some(crate::Unsupported::DefinedName)
        );
        assert_eq!(check("GROUPBY(A1:A3,A1:A3,HSTACK(SUM,_xleta.MAX))"), None);
        // Outside a lambda position a function name is an (undefined) name: RATE is a function.
        assert_eq!(check("A1*Rate"), Some(crate::Unsupported::DefinedName));
        assert_eq!(
            check("SUM(HSTACK(SUM,1))"),
            Some(crate::Unsupported::DefinedName)
        );
    }

    #[test]
    fn from_cells_and_legacy_context() {
        // A1:A3 hold 1, 2, 3.
        check(
            "GROUPBY(A1:A3>1,A1:A3,SUM)",
            &["FALSE | 1", "TRUE | 5", "Total | 6"],
        );
        // Legacy (non-spilling) evaluation keeps the top-left value.
        let reg = vg_fn::default_registry();
        assert_eq!(
            crate::eval_standalone("GROUPBY({\"a\";\"b\"},{1;2},SUM)", &Col, &reg),
            Value::Text("a".into())
        );
    }
}

/// Two-parameter functions build their reference values once per reference set: 200,000
/// rows in 50,000 groups used to take minutes (each group re-copied and re-summed every row).
#[cfg(test)]
mod perf {
    use crate::lambda::tests::Col;
    use std::time::{Duration, Instant};
    use vg_core::{CellRef, SheetId, Value};

    /// Evaluates `src` (spilling), checks it ran within a budget generous enough for debug
    /// builds on slow CI machines, and returns the result's cells.
    fn timed(src: &str) -> (u32, u32, Vec<Value>) {
        let reg = vg_fn::default_registry();
        let env = crate::EvalEnv {
            sheet: SheetId(0),
            at: CellRef { row: 99, col: 99 },
            now: Some(45000.0),
            rand: Some(0.5),
        };
        let t = Instant::now();
        let v = crate::eval_dynamic(src, &Col, &reg, &env);
        let took = t.elapsed();
        assert!(took < Duration::from_secs(20), "{took:?} for {src}");
        let Value::Array(a) = v else {
            panic!("{v:?} for {src}");
        };
        (a.rows, a.cols, a.data.to_vec())
    }

    fn num(v: &Value) -> f64 {
        match v {
            Value::Number(x) => *x,
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn percentof_over_many_groups_is_linear() {
        // Values 1..=200000 in groups k = i mod 50000 (four values each).
        let (rows, cols, d) =
            timed("GROUPBY(MOD(SEQUENCE(200000),50000),SEQUENCE(200000),PERCENTOF,0,1)");
        assert_eq!((rows, cols), (50_001, 2));
        let total = 200_000.0 * 200_001.0 / 2.0;
        // Group 0 holds 50000, 100000, 150000, 200000.
        assert!((num(&d[1]) - 500_000.0 / total).abs() < 1e-15);
        assert_eq!(d[2 * 50_000], Value::Text("Total".into()));
        assert!((num(&d[2 * 50_000 + 1]) - 1.0).abs() < 1e-12);

        let (rows, _, d) = timed(
            "GROUPBY(MOD(SEQUENCE(200000),50000),SEQUENCE(200000),LAMBDA(x,a,ROWS(x)/ROWS(a)),0,0)",
        );
        assert_eq!(rows, 50_000);
        assert_eq!(num(&d[1]), 4.0 / 200_000.0);
    }

    #[test]
    fn pivotby_relative_to_over_many_cells_is_linear() {
        for rel in 0..=4 {
            let (rows, cols, d) = timed(&format!(
                "PIVOTBY(MOD(SEQUENCE(200000),5000),MOD(SEQUENCE(200000),40),SEQUENCE(200000),PERCENTOF,0,1,,1,,,{rel})"
            ));
            assert_eq!((rows, cols), (5_002, 42), "relative_to {rel}");
            // Every reference of the grand-total cell is the whole table: 100%.
            assert!(
                (num(&d[d.len() - 1]) - 1.0).abs() < 1e-12,
                "relative_to {rel}"
            );
        }
    }
}
