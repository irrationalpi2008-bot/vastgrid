//! Predicate filter: `Pred` is compiled into per-column leaf tests and a boolean tree. Each chunk
//! (<= 64K rows) scans only the referenced columns once, producing one bitset per leaf; the tree
//! combines them word-wise. Chunk results become roaring pieces that are unioned into the final
//! `RowSet` (or, over an ordered base, a `Perm` that keeps the base's order).
use crate::cell::{self, Wildcard};
use crate::index::{self, Base, PermWriter, QIndex, RowSet};
use crate::shown::{self, Needle};
use crate::{CellRules, CharSet, ShownFormats};
use aho_corasick::AhoCorasick;
use memchr::memmem;
use rayon::prelude::*;
use roaring::RoaringTreemap;
use rustc_hash::FxHashSet;
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::Arc;
use vg_core::{
    coerce, CmpOp, Col, ErrorKind, JobCtl, Pred, Raw, Result, Row, RowMap, TableSource, Value,
};

const CHUNK: u64 = 1 << 16;

enum Crit {
    Num(f64),
    Text(String),
    Bool(bool),
    Err(ErrorKind),
    Empty,
}

enum Test {
    Cmp(CmpOp, Crit),
    Contains {
        finder: Box<memmem::Finder<'static>>,
        ac: Option<Box<AhoCorasick>>,
        lower_needle: String,
        case_sensitive: bool,
    },
    StartsWith(String),
    Wildcard(Wildcard),
    Blank(bool),
    InList(FxHashSet<String>),
    /// Resolved by a selection pass: Some(threshold) or None = every numeric cell.
    TopN {
        col: Col,
        n: u64,
        largest: bool,
        threshold: Option<f64>,
    },
}

/// What a condition on the text of a cell does with the text the cell shows.
enum OnShown {
    /// It has no part in the condition.
    No,
    /// The condition also holds when it holds for the shown text.
    Either(Needle),
    /// It fails when the shown text is the text.
    Neither(Needle),
    /// Only the shown text counts.
    Only,
}

impl Test {
    fn on_shown(&self, formats: ShownFormats) -> OnShown {
        let needle = |s: &str| Needle::new(s, CharSet::of(s), formats);
        match self {
            Test::Cmp(CmpOp::Eq, Crit::Text(t)) => OnShown::Either(needle(t)),
            Test::Cmp(CmpOp::Ne, Crit::Text(t)) => OnShown::Neither(needle(t)),
            Test::Contains { lower_needle, .. } => OnShown::Either(needle(lower_needle)),
            Test::StartsWith(p) => OnShown::Either(needle(p)),
            Test::Wildcard(w) => {
                let (piece, chars) = w.literal();
                OnShown::Either(Needle::new(&piece, chars, formats))
            }
            Test::InList(_) => OnShown::Only,
            _ => OnShown::No,
        }
    }
}

/// [`test_cell`] of a cell that may show another text than its raw one; `text` is a buffer.
#[allow(clippy::too_many_arguments)]
fn test_shown(
    test: &Test,
    on: &OnShown,
    raw: &Raw<'_>,
    at: (Row, Col),
    rules: &dyn CellRules,
    buf: &mut String,
    lbuf: &mut String,
    text: &mut String,
) -> bool {
    let needle = match on {
        OnShown::Only if rules.shown(at.0, at.1, raw, true, text) => {
            return test_cell(test, &Raw::Text(text.as_str().into()), buf, lbuf);
        }
        OnShown::Only | OnShown::No => return test_cell(test, raw, buf, lbuf),
        OnShown::Either(n) | OnShown::Neither(n) => n,
    };
    let holds = test_cell(test, raw, buf, lbuf);
    // The shown text can only turn a miss into a hit (of `<>`, a hit into a miss).
    if holds == matches!(on, OnShown::Either(_)) {
        return holds;
    }
    if matches!(test, Test::Cmp(..)) {
        // The other conditions have left it there.
        shown::number_text(raw, buf);
    }
    if !needle.shown(rules, at, raw, buf, text) {
        return holds;
    }
    match test {
        // The shown text as text, also when it reads as a number.
        Test::Cmp(op, Crit::Text(t)) => apply(*op, cell::cmp_ci(text, t)),
        _ => test_cell(test, &Raw::Text(text.as_str().into()), buf, lbuf),
    }
}

struct Leaf {
    col: Col,
    test: Test,
}

enum Node {
    Leaf(usize),
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
}

fn criterion(v: &Value) -> Crit {
    match v {
        Value::Empty => Crit::Empty,
        Value::Number(n) => Crit::Num(*n),
        Value::Bool(b) => Crit::Bool(*b),
        Value::Error(e) => Crit::Err(*e),
        Value::Text(s) if s.is_empty() => Crit::Empty,
        Value::Text(s) => {
            if let Some(n) = cell::parse_num(s) {
                Crit::Num(n)
            } else if s.eq_ignore_ascii_case("true") {
                Crit::Bool(true)
            } else if s.eq_ignore_ascii_case("false") {
                Crit::Bool(false)
            } else if let Some(e) = ErrorKind::parse(s) {
                Crit::Err(e)
            } else {
                Crit::Text(s.to_string())
            }
        }
        Value::Array(_) => Crit::Err(ErrorKind::Value),
    }
}

fn apply(op: CmpOp, o: Ordering) -> bool {
    match op {
        CmpOp::Eq => o == Ordering::Equal,
        CmpOp::Ne => o != Ordering::Equal,
        CmpOp::Lt => o == Ordering::Less,
        CmpOp::Le => o != Ordering::Greater,
        CmpOp::Gt => o == Ordering::Greater,
        CmpOp::Ge => o != Ordering::Less,
    }
}

fn cmp_num(a: f64, b: f64) -> Ordering {
    if coerce::num_eq15(a, b) {
        Ordering::Equal
    } else {
        a.total_cmp(&b)
    }
}

fn raw_bool(raw: &Raw<'_>) -> Option<bool> {
    match raw {
        Raw::Bool(b) => Some(*b),
        Raw::Text(s) if s.eq_ignore_ascii_case("true") => Some(true),
        Raw::Text(s) if s.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

/// Cell test with Excel criteria semantics: a comparison only holds between cells of the
/// criterion's type (numeric text counts as a number); `<>` holds for every other cell.
fn test_cell(test: &Test, raw: &Raw<'_>, buf: &mut String, lbuf: &mut String) -> bool {
    match test {
        Test::Cmp(op, crit) => {
            let o = match crit {
                Crit::Empty => {
                    let blank = cell::is_blank(raw);
                    return match op {
                        CmpOp::Eq => blank,
                        CmpOp::Ne => !blank,
                        _ => false,
                    };
                }
                Crit::Num(x) => cell::raw_num(raw).map(|v| cmp_num(v, *x)),
                Crit::Text(t) => match raw {
                    Raw::Text(s) if !s.is_empty() && cell::parse_num(s).is_none() => {
                        Some(cell::cmp_ci(s, t))
                    }
                    _ => None,
                },
                Crit::Bool(b) => raw_bool(raw).map(|v| v.cmp(b)),
                Crit::Err(e) => match raw {
                    Raw::Error(x) if x == e => Some(Ordering::Equal),
                    Raw::Text(s) if ErrorKind::parse(s) == Some(*e) => Some(Ordering::Equal),
                    _ => None,
                },
            };
            match o {
                Some(o) => apply(*op, o),
                None => *op == CmpOp::Ne,
            }
        }
        Test::Contains {
            finder,
            ac,
            lower_needle,
            case_sensitive,
        } => {
            if cell::is_blank(raw) {
                return false;
            }
            let text = cell::raw_text(raw, buf);
            if *case_sensitive {
                finder.find(text.as_bytes()).is_some()
            } else if let Some(ac) = ac {
                ac.is_match(text)
            } else {
                cell::lower_into(text, lbuf).contains(lower_needle.as_str())
            }
        }
        Test::StartsWith(p) => {
            if cell::is_blank(raw) {
                return p.is_empty();
            }
            let text = cell::raw_text(raw, buf);
            if text.is_ascii() && p.is_ascii() {
                text.len() >= p.len()
                    && text.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes())
            } else {
                cell::lower_into(text, lbuf).starts_with(p.as_str())
            }
        }
        Test::Wildcard(w) => w.matches(cell::raw_text(raw, buf)),
        Test::Blank(b) => cell::is_blank(raw) == *b,
        Test::InList(set) => {
            let text = cell::raw_text(raw, buf);
            set.contains(cell::lower_into(text, lbuf))
        }
        Test::TopN {
            largest, threshold, ..
        } => match cell::raw_num(raw) {
            None => false,
            Some(v) => match threshold {
                None => true,
                Some(t) if *largest => v >= *t,
                Some(t) => v <= *t,
            },
        },
    }
}

fn compile(p: &Pred, leaves: &mut Vec<Leaf>) -> Node {
    let mut leaf = |col: Col, test: Test| {
        leaves.push(Leaf { col, test });
        Node::Leaf(leaves.len() - 1)
    };
    match p {
        Pred::Cmp(c, op, v) => leaf(*c, Test::Cmp(*op, criterion(v))),
        Pred::Contains {
            col,
            needle,
            case_sensitive,
        } => {
            let ac = (!case_sensitive && needle.is_ascii())
                .then(|| {
                    AhoCorasick::builder()
                        .ascii_case_insensitive(true)
                        .build([needle.as_str()])
                        .ok()
                        .map(Box::new)
                })
                .flatten();
            let mut lower = String::new();
            cell::lower_into(needle, &mut lower);
            leaf(
                *col,
                Test::Contains {
                    finder: Box::new(memmem::Finder::new(needle.as_bytes()).into_owned()),
                    ac,
                    lower_needle: lower,
                    case_sensitive: *case_sensitive,
                },
            )
        }
        Pred::StartsWith(c, s) => {
            let mut lower = String::new();
            cell::lower_into(s, &mut lower);
            leaf(*c, Test::StartsWith(lower))
        }
        Pred::Wildcard(c, s) => leaf(*c, Test::Wildcard(Wildcard::new(s))),
        Pred::Blank(c, b) => leaf(*c, Test::Blank(*b)),
        Pred::InList(c, items) => {
            let mut set = FxHashSet::default();
            for s in items {
                let mut lower = String::new();
                cell::lower_into(s, &mut lower);
                set.insert(lower);
            }
            leaf(*c, Test::InList(set))
        }
        Pred::TopN { col, n, largest } => leaf(
            *col,
            Test::TopN {
                col: *col,
                n: *n,
                largest: *largest,
                threshold: None,
            },
        ),
        Pred::And(v) => Node::And(v.iter().map(|p| compile(p, leaves)).collect()),
        Pred::Or(v) => Node::Or(v.iter().map(|p| compile(p, leaves)).collect()),
        Pred::Not(p) => Node::Not(Box::new(compile(p, leaves))),
    }
}

/// Word-wise evaluation of the tree over one chunk of `nbits` rows.
fn combine(node: &Node, bits: &[Vec<u64>], nbits: usize) -> Vec<u64> {
    let nw = nbits.div_ceil(64);
    let tail = |v: &mut Vec<u64>| {
        if nbits % 64 != 0 {
            if let Some(last) = v.last_mut() {
                *last &= (1u64 << (nbits % 64)) - 1;
            }
        }
    };
    match node {
        Node::Leaf(i) => bits[*i].clone(),
        Node::And(v) => {
            let mut acc = vec![u64::MAX; nw];
            for n in v {
                for (a, b) in acc.iter_mut().zip(combine(n, bits, nbits)) {
                    *a &= b;
                }
            }
            tail(&mut acc);
            acc
        }
        Node::Or(v) => {
            let mut acc = vec![0u64; nw];
            for n in v {
                for (a, b) in acc.iter_mut().zip(combine(n, bits, nbits)) {
                    *a |= b;
                }
            }
            acc
        }
        Node::Not(n) => {
            let mut acc = combine(n, bits, nbits);
            for a in acc.iter_mut() {
                *a = !*a;
            }
            tail(&mut acc);
            acc
        }
    }
}

/// Which source rows take part and how to emit the result.
struct Scope {
    universe: u64,
    members: Option<RowSet>,
    base: Base,
}

impl Scope {
    fn set(&self) -> Option<&RowSet> {
        self.members.as_ref().or_else(|| self.base.set())
    }
    fn chunks(&self) -> Vec<Range<Row>> {
        let mut out = Vec::new();
        let mut s = 0;
        while s < self.universe {
            let e = (s + CHUNK).min(self.universe);
            if self.set().is_none_or(|m| m.rank(e) > m.rank(s)) {
                out.push(s..e);
            }
            s = e;
        }
        out
    }
    /// Membership bits of `range` (None = all rows).
    fn member_bits(&self, range: &Range<Row>) -> Option<Vec<u64>> {
        let m = self.set()?;
        let n = (range.end - range.start) as usize;
        let mut w = vec![0u64; n.div_ceil(64)];
        m.for_each_in(range.clone(), &mut |r| {
            let i = (r - range.start) as usize;
            w[i / 64] |= 1 << (i % 64);
        });
        Some(w)
    }
}

/// Selection pass for TopN: the n-th largest/smallest numeric value among scope rows.
fn top_threshold(
    src: &dyn TableSource,
    scope: &Scope,
    col: Col,
    n: u64,
    largest: bool,
    ctl: &JobCtl,
) -> Result<Option<f64>> {
    if n == 0 {
        return Ok(Some(if largest {
            f64::INFINITY
        } else {
            f64::NEG_INFINITY
        }));
    }
    let key = |x: f64| {
        let k = cell::f64_key(x);
        if largest {
            !k
        } else {
            k
        }
    };
    let cap = n.min(1 << 20) as usize;
    let chunks = scope.chunks();
    let parts: Vec<Result<(Vec<u64>, u64)>> = chunks
        .par_iter()
        .map(|range| {
            ctl.check()?;
            let bits = scope.member_bits(range);
            let mut v = Vec::new();
            let mut count = 0u64;
            src.scan_col(col, range.clone(), ctl.cancel_token(), &mut |r, raw| {
                let i = (r - range.start) as usize;
                if bits
                    .as_ref()
                    .is_some_and(|b| b[i / 64] >> (i % 64) & 1 == 0)
                {
                    return;
                }
                if let Some(x) = cell::raw_num(raw) {
                    count += 1;
                    v.push(key(x));
                }
            })?;
            if v.len() > cap {
                v.select_nth_unstable(cap - 1);
                v.truncate(cap);
            }
            Ok((v, count))
        })
        .collect();
    let mut all = Vec::new();
    let mut total = 0u64;
    for p in parts {
        let (v, c) = p?;
        total += c;
        all.extend(v);
        if all.len() > 2 * cap {
            all.select_nth_unstable(cap - 1);
            all.truncate(cap);
        }
    }
    if n >= total {
        return Ok(None);
    }
    if (n as usize) <= cap && n as usize <= all.len() {
        let (_, kth, _) = all.select_nth_unstable(n as usize - 1);
        let k = if largest { !*kth } else { *kth };
        return Ok(Some(cell::f64_from_key(k)));
    }
    // Very large n: exact radix selection, 16 bits per pass over the column.
    drop(all);
    let mut prefix = 0u64;
    let mut need = n;
    for pass in 0..4u32 {
        let shift = 48 - 16 * pass;
        let hist: Vec<Result<Vec<u64>>> = chunks
            .par_iter()
            .map(|range| {
                ctl.check()?;
                let bits = scope.member_bits(range);
                let mut h = vec![0u64; 1 << 16];
                src.scan_col(col, range.clone(), ctl.cancel_token(), &mut |r, raw| {
                    let i = (r - range.start) as usize;
                    if bits
                        .as_ref()
                        .is_some_and(|b| b[i / 64] >> (i % 64) & 1 == 0)
                    {
                        return;
                    }
                    if let Some(x) = cell::raw_num(raw) {
                        let k = key(x);
                        let hi = if pass == 0 { 0 } else { k >> (shift + 16) };
                        if hi == prefix {
                            h[((k >> shift) & 0xFFFF) as usize] += 1;
                        }
                    }
                })?;
                Ok(h)
            })
            .collect();
        let mut h = vec![0u64; 1 << 16];
        for part in hist {
            for (a, b) in h.iter_mut().zip(part?) {
                *a += b;
            }
        }
        let mut bucket = 0usize;
        for (i, &c) in h.iter().enumerate() {
            if need <= c {
                bucket = i;
                break;
            }
            need -= c;
        }
        prefix = (prefix << 16) | bucket as u64;
    }
    let k = if largest { !prefix } else { prefix };
    Ok(Some(cell::f64_from_key(k)))
}

pub(crate) fn filter_blocking(
    src: Arc<dyn TableSource>,
    base: RowMap,
    pred: Pred,
    rules: &dyn CellRules,
    ctl: &JobCtl,
) -> Result<RowMap> {
    let src_rows = src.info().rows;
    let cls = index::classify(&base);
    let mut universe = cls.universe(src_rows);
    let members = match &cls {
        Base::Ordered(m) => {
            let mut max = 0;
            for i in 0..m.len() {
                max = max.max(m.get(i));
            }
            universe = universe.max(if m.is_empty() { 0 } else { max + 1 });
            Some(index::membership(&**m, universe))
        }
        _ => None,
    };
    let scope = Scope {
        universe,
        members,
        base: cls,
    };
    let mut leaves = Vec::new();
    let root = compile(&pred, &mut leaves);
    for leaf in leaves.iter_mut() {
        if let Test::TopN {
            col,
            n,
            largest,
            threshold,
        } = &mut leaf.test
        {
            *threshold = top_threshold(&*src, &scope, *col, *n, *largest, ctl)?;
        }
    }
    let on_shown: Vec<OnShown> = leaves
        .iter()
        .map(|l| l.test.on_shown(rules.formats()))
        .collect();
    let mut cols: Vec<Col> = leaves.iter().map(|l| l.col).collect();
    cols.sort_unstable();
    cols.dedup();

    let chunks = scope.chunks();
    ctl.set_total(chunks.iter().map(|r| r.end - r.start).sum::<u64>() * cols.len().max(1) as u64);
    let pieces: Vec<Result<RoaringTreemap>> = chunks
        .par_iter()
        .map(|range| {
            ctl.check()?;
            let n = (range.end - range.start) as usize;
            let (mut buf, mut lbuf, mut text) = (String::new(), String::new(), String::new());
            // Rows a scan does not visit are blank.
            let mut bits: Vec<Vec<u64>> = leaves
                .iter()
                .map(|l| {
                    let fill = if test_cell(&l.test, &Raw::Empty, &mut buf, &mut lbuf) {
                        u64::MAX
                    } else {
                        0
                    };
                    vec![fill; n.div_ceil(64)]
                })
                .collect();
            for &c in &cols {
                let mine: Vec<usize> = (0..leaves.len()).filter(|&i| leaves[i].col == c).collect();
                src.scan_col(c, range.clone(), ctl.cancel_token(), &mut |r, raw| {
                    let i = (r - range.start) as usize;
                    for &l in &mine {
                        let w = &mut bits[l][i / 64];
                        let (test, on) = (&leaves[l].test, &on_shown[l]);
                        let at = (r, c);
                        if test_shown(test, on, raw, at, rules, &mut buf, &mut lbuf, &mut text) {
                            *w |= 1 << (i % 64);
                        } else {
                            *w &= !(1 << (i % 64));
                        }
                    }
                })?;
                ctl.add(n as u64);
            }
            let mut res = combine(&root, &bits, n);
            if let Some(mb) = scope.member_bits(range) {
                for (a, b) in res.iter_mut().zip(mb) {
                    *a &= b;
                }
            }
            let mut piece = RoaringTreemap::new();
            for (wi, &w) in res.iter().enumerate() {
                let mut w = w;
                while w != 0 {
                    let i = wi as u64 * 64 + w.trailing_zeros() as u64;
                    w &= w - 1;
                    if i < n as u64 {
                        piece.push(range.start + i);
                    }
                }
            }
            Ok(piece)
        })
        .collect();
    let mut all = RoaringTreemap::new();
    for p in pieces {
        all |= p?;
    }
    ctl.check()?;
    let set = RowSet::from_sorted(all.iter(), all.len(), universe);
    drop(all);
    match &scope.base {
        Base::Ordered(m) => {
            let mut w = PermWriter::new(set.count(), universe, index::PERM_MEM_LIMIT);
            for i in 0..m.len() {
                if i % (1 << 16) == 0 {
                    ctl.check()?;
                }
                let r = m.get(i);
                if set.contains(r) {
                    w.push(r)?;
                }
            }
            Ok(index::into_rowmap(QIndex::Perm(w.finish()?)))
        }
        _ => Ok(index::into_rowmap(QIndex::Set(set))),
    }
}
