//! External parallel multi-key sort.
//!
//! 1. Every key is encoded as two order-preserving u64 words (class byte + 14 case-folded text
//!    bytes + "truncated" flag, or the sortable bits of an f64). Descending keys invert the
//!    non-blank encodings; blanks are all-ones words so they stay last in both directions.
//! 2. Base rows are scanned in parallel chunks (<= 64K rows, `scan_col` per key column) into
//!    `(key words, tiebreak)` entries. The tiebreak is the source row (monotone bases) or the
//!    base view position (permutation bases), which makes the sort stable.
//! 3. Runs of at most `run_entries` entries are sorted with rayon; if there is more than one run
//!    they are spilled to temp files and k-way merged.
//! 4. Groups whose encoded keys tie but whose text was truncated are re-read through
//!    `TableSource::read` and ordered by the full `coerce::cmp_values` comparison.
//! 5. The ordered source rows stream into a `Perm` (RAM when small, memmapped temp file else).
use crate::cell::{self, f64_key};
use crate::index::{self, Base, Perm, PermWriter, QIndex, RowSet};
use rayon::prelude::*;
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::sync::Arc;
use vg_core::{
    coerce, CoreError, JobCtl, Raw, Result, Row, RowMap, SortKey, SortKind, TableSource, Value,
};

/// Memory knobs of the sort (tests shrink them to force the spill + merge path).
#[doc(hidden)]
#[derive(Copy, Clone, Debug)]
pub struct SortBudget {
    /// Maximum entries per in-memory run.
    pub run_entries: usize,
    /// Byte budget per run (the run size is the smaller of both limits).
    pub run_bytes: usize,
    /// Permutations longer than this are written to a memory-mapped temp file.
    pub perm_mem_entries: u64,
    /// Rows per scan chunk (cancel/progress granularity).
    pub chunk_rows: u64,
}

impl Default for SortBudget {
    fn default() -> Self {
        SortBudget {
            run_entries: 4 << 20,
            run_bytes: 96 << 20,
            perm_mem_entries: index::PERM_MEM_LIMIT,
            chunk_rows: 1 << 16,
        }
    }
}

const CLASS_NUM: u64 = 0;
const CLASS_TEXT: u64 = 1;
const CLASS_BOOL: u64 = 2;
const CLASS_ERR: u64 = 3;
const LOW56: u64 = (1 << 56) - 1;
const BLANK: [u64; 2] = [u64::MAX, u64::MAX];
/// Keys beyond this many are only compared in full (tie resolution).
const MAX_ENCODED_KEYS: usize = 8;
const TEXT_PREFIX: usize = 14;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Mode {
    /// Raw numbers are numbers, text is text.
    Typed,
    /// Numeric text sorts as a number.
    Numeric,
    /// Everything except booleans/errors sorts as text.
    Text,
}

#[derive(Copy, Clone, Debug)]
struct Key {
    col: vg_core::Col,
    desc: bool,
    mode: Mode,
}

fn class_of_raw(raw: &Raw<'_>, mode: Mode) -> Option<(u64, Option<f64>)> {
    if cell::is_blank(raw) {
        return None;
    }
    Some(match (raw, mode) {
        (Raw::Number(n), Mode::Text) => (CLASS_TEXT, Some(*n)),
        (Raw::Number(n), _) => (CLASS_NUM, Some(*n)),
        (Raw::Text(s), Mode::Numeric) => match cell::parse_num(s) {
            Some(n) => (CLASS_NUM, Some(n)),
            None => (CLASS_TEXT, None),
        },
        (Raw::Text(_), _) => (CLASS_TEXT, None),
        (Raw::Bool(_), _) => (CLASS_BOOL, None),
        _ => (CLASS_ERR, None),
    })
}

/// Order-preserving two-word encoding of one key cell.
fn encode(raw: &Raw<'_>, key: &Key, buf: &mut String, nbuf: &mut String) -> [u64; 2] {
    let Some((class, num)) = class_of_raw(raw, key.mode) else {
        return BLANK;
    };
    let mut w = match class {
        CLASS_NUM => [CLASS_NUM << 56, f64_key(num.unwrap_or(0.0))],
        CLASS_TEXT => {
            let text: &str = match (raw, num) {
                (_, Some(n)) => {
                    nbuf.clear();
                    cell::write_num(nbuf, n);
                    nbuf
                }
                (Raw::Text(s), None) => s,
                _ => "",
            };
            let low = cell::lower_into(text, buf).as_bytes();
            let mut b = [0u8; TEXT_PREFIX];
            let n = low.len().min(TEXT_PREFIX);
            b[..n].copy_from_slice(&low[..n]);
            let truncated = low.len() > TEXT_PREFIX || b[..n].contains(&0);
            let mut w0 = CLASS_TEXT << 56;
            for (i, &x) in b[..7].iter().enumerate() {
                w0 |= (x as u64) << (48 - 8 * i);
            }
            let mut w1 = truncated as u64;
            for (i, &x) in b[7..].iter().enumerate() {
                w1 |= (x as u64) << (56 - 8 * i);
            }
            [w0, w1]
        }
        CLASS_BOOL => [CLASS_BOOL << 56, matches!(raw, Raw::Bool(true)) as u64],
        _ => {
            let code = match raw {
                Raw::Error(e) => e.error_type_code().map_or(0, |c| c as u64 + 1),
                _ => 0,
            };
            [CLASS_ERR << 56, code]
        }
    };
    if key.desc {
        w = [((0xFE - class) << 56) | (!w[0] & LOW56), !w[1]];
    }
    w
}

fn needs_full(w: [u64; 2], desc: bool) -> bool {
    if desc {
        w[0] >> 56 == 0xFE - CLASS_TEXT && w[1] & 1 == 0
    } else {
        w[0] >> 56 == CLASS_TEXT && w[1] & 1 == 1
    }
}

/// Full value of a key cell after applying its mode (used for tie resolution).
fn full_value(raw: &Raw<'_>, mode: Mode) -> Value {
    if cell::is_blank(raw) {
        return Value::Empty;
    }
    match (raw, mode) {
        (Raw::Number(n), Mode::Text) => {
            let mut s = String::new();
            cell::write_num(&mut s, *n);
            Value::Text(s.into())
        }
        (Raw::Text(s), Mode::Numeric) => match cell::parse_num(s) {
            Some(n) => Value::Number(n),
            None => raw.to_value(),
        },
        _ => raw.to_value(),
    }
}

fn cmp_full(a: &[Value], b: &[Value], keys: &[Key]) -> Ordering {
    for ((x, y), k) in a.iter().zip(b).zip(keys) {
        let o = match (x, y) {
            (Value::Empty, Value::Empty) => Ordering::Equal,
            (Value::Empty, _) => Ordering::Greater,
            (_, Value::Empty) => Ordering::Less,
            _ => {
                let o = coerce::cmp_values(x, y);
                if k.desc {
                    o.reverse()
                } else {
                    o
                }
            }
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Entry<const W: usize> {
    k: [u64; W],
    t: u64,
}

impl<const W: usize> Entry<W> {
    fn write(&self, w: &mut impl Write) -> std::io::Result<()> {
        for x in &self.k {
            w.write_all(&x.to_le_bytes())?;
        }
        w.write_all(&self.t.to_le_bytes())
    }
    fn read(r: &mut impl Read) -> std::io::Result<Option<Self>> {
        let mut e = Entry { k: [0; W], t: 0 };
        let mut b = [0u8; 8];
        for i in 0..=W {
            match r.read_exact(&mut b) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof && i == 0 => {
                    return Ok(None)
                }
                Err(err) => return Err(err),
            }
            let x = u64::from_le_bytes(b);
            if i < W {
                e.k[i] = x;
            } else {
                e.t = x;
            }
        }
        Ok(Some(e))
    }
}

/// Everything a sort job needs, independent of the entry width.
struct Plan {
    src: Arc<dyn TableSource>,
    keys: Vec<Key>,
    base: Base,
    /// Copy of an ordered base (tiebreak = its view position).
    order: Option<Perm>,
    /// Membership of an ordered base.
    members: Option<RowSet>,
    universe: u64,
    budget: SortBudget,
}

impl Plan {
    fn out_row(&self, t: u64) -> Row {
        match &self.order {
            Some(p) => p.get(t),
            None => t,
        }
    }
    fn encoded_keys(&self) -> usize {
        self.keys.len().min(MAX_ENCODED_KEYS)
    }
    fn chunks(&self) -> Vec<Range<Row>> {
        let threads = rayon::current_num_threads().max(1);
        let mut out = Vec::new();
        for p in self.src.partition(threads * 4) {
            let p = p.start.min(self.universe)..p.end.min(self.universe);
            let mut s = p.start;
            while s < p.end {
                let e = (s + self.budget.chunk_rows).min(p.end);
                out.push(s..e);
                s = e;
            }
        }
        // Rows the partition did not cover (source grew or partition was short).
        let covered = out.last().map_or(0, |r| r.end);
        let mut s = covered;
        while s < self.universe {
            let e = (s + self.budget.chunk_rows).min(self.universe);
            out.push(s..e);
            s = e;
        }
        out
    }
    fn member_rows(&self, range: Range<Row>) -> Vec<Row> {
        let mut rows = Vec::new();
        match (&self.base, &self.members) {
            (Base::All(_), _) => rows.extend(range),
            (_, Some(m)) => m.for_each_in(range, &mut |r| rows.push(r)),
            _ => {
                if let Some(s) = self.base.set() {
                    s.for_each_in(range, &mut |r| rows.push(r));
                }
            }
        }
        rows
    }
    fn tiebreak(&self, r: Row) -> u64 {
        match &self.order {
            Some(p) => p.position(r).unwrap_or(u64::MAX),
            None => r,
        }
    }
}

fn chunk_entries<const W: usize>(
    plan: &Plan,
    range: Range<Row>,
    ctl: &JobCtl,
) -> Result<Vec<Entry<W>>> {
    ctl.check()?;
    let rows = plan.member_rows(range.clone());
    let mut init = [0u64; W];
    for x in init.iter_mut().take(plan.encoded_keys() * 2) {
        *x = u64::MAX;
    }
    let mut entries: Vec<Entry<W>> = rows
        .iter()
        .map(|&r| Entry {
            k: init,
            t: plan.tiebreak(r),
        })
        .collect();
    if !rows.is_empty() {
        let scan = rows[0]..rows[rows.len() - 1] + 1;
        let (mut buf, mut nbuf) = (String::new(), String::new());
        for (j, key) in plan.keys.iter().take(plan.encoded_keys()).enumerate() {
            let mut cur = 0usize;
            plan.src
                .scan_col(key.col, scan.clone(), ctl.cancel_token(), &mut |r, raw| {
                    while cur < rows.len() && rows[cur] < r {
                        cur += 1;
                    }
                    if cur < rows.len() && rows[cur] == r {
                        let w = encode(raw, key, &mut buf, &mut nbuf);
                        entries[cur].k[2 * j] = w[0];
                        entries[cur].k[2 * j + 1] = w[1];
                    }
                })?;
        }
    }
    ctl.add(range.end - range.start);
    Ok(entries)
}

/// Turns the ordered entry stream into output rows, fully re-comparing truncated-text ties.
struct Resolver<'a, const W: usize> {
    plan: &'a Plan,
    group: Vec<Entry<W>>,
    out: PermWriter,
    ctl: &'a JobCtl,
    emitted: u64,
}

impl<'a, const W: usize> Resolver<'a, W> {
    fn group_needs_full(&self, k: &[u64; W]) -> bool {
        if self.plan.keys.len() > MAX_ENCODED_KEYS {
            return true;
        }
        self.plan
            .keys
            .iter()
            .enumerate()
            .any(|(j, key)| needs_full([k[2 * j], k[2 * j + 1]], key.desc))
    }

    fn push(&mut self, e: Entry<W>) -> Result<()> {
        if let Some(first) = self.group.first() {
            if first.k == e.k {
                self.group.push(e);
                return Ok(());
            }
            self.flush()?;
        }
        if self.group_needs_full(&e.k) {
            self.group.push(e);
            Ok(())
        } else {
            self.emit(e.t)
        }
    }

    fn emit(&mut self, t: u64) -> Result<()> {
        self.emitted += 1;
        if self.emitted % (1 << 16) == 0 {
            self.ctl.check()?;
            self.ctl.add(1 << 16);
        }
        let r = self.plan.out_row(t);
        self.out.push(r)
    }

    fn flush(&mut self) -> Result<()> {
        let mut group = std::mem::take(&mut self.group);
        if group.len() > 1 {
            let keys = &self.plan.keys;
            let (cmin, cmax) = keys
                .iter()
                .fold((u32::MAX, 0), |(a, b), k| (a.min(k.col), b.max(k.col)));
            let mut full: Vec<(Vec<Value>, u64)> = Vec::with_capacity(group.len());
            for e in &group {
                let r = self.plan.out_row(e.t);
                let mut vals = vec![Value::Empty; keys.len()];
                self.plan
                    .src
                    .read(r..r + 1, cmin..cmax + 1, &mut |_, cells| {
                        for (v, k) in vals.iter_mut().zip(keys) {
                            if let Some(c) = cells.get((k.col - cmin) as usize) {
                                *v = full_value(c, k.mode);
                            }
                        }
                    })?;
                full.push((vals, e.t));
            }
            full.sort_by(|a, b| cmp_full(&a.0, &b.0, keys).then(a.1.cmp(&b.1)));
            for (_, t) in full {
                self.emit(t)?;
            }
        } else {
            for e in group.drain(..) {
                self.emit(e.t)?;
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Perm> {
        self.flush()?;
        self.out.finish()
    }
}

fn spill<const W: usize>(run: &[Entry<W>]) -> Result<File> {
    let mut w = BufWriter::with_capacity(1 << 20, tempfile::tempfile()?);
    for e in run {
        e.write(&mut w)?;
    }
    let mut f = w.into_inner().map_err(|e| CoreError::Io(e.into_error()))?;
    f.seek(SeekFrom::Start(0))?;
    Ok(f)
}

fn run_sort<const W: usize>(plan: Plan, ctl: &JobCtl) -> Result<Perm> {
    let entry_bytes = std::mem::size_of::<Entry<W>>();
    let run_cap = plan
        .budget
        .run_entries
        .min(plan.budget.run_bytes / entry_bytes)
        .max(1);
    let chunks = plan.chunks();
    let scan_rows: u64 = chunks.iter().map(|r| r.end - r.start).sum();
    let total_out = plan.base.len();
    ctl.set_total(scan_rows + total_out);

    let threads = rayon::current_num_threads().max(1);
    let wave_chunks =
        (run_cap as u64 / plan.budget.chunk_rows).clamp(1, threads as u64 * 4) as usize;
    let mut buf: Vec<Entry<W>> = Vec::new();
    let mut runs: Vec<File> = Vec::new();
    for wave in chunks.chunks(wave_chunks) {
        let parts: Vec<Result<Vec<Entry<W>>>> = wave
            .par_iter()
            .map(|r| chunk_entries::<W>(&plan, r.clone(), ctl))
            .collect();
        for p in parts {
            buf.extend(p?);
            if buf.len() >= run_cap {
                ctl.check()?;
                for run in buf.chunks_mut(run_cap) {
                    run.par_sort_unstable();
                    runs.push(spill(run)?);
                }
                buf.clear();
            }
        }
    }
    ctl.check()?;
    buf.par_sort_unstable();

    let out = PermWriter::new(total_out, plan.universe, plan.budget.perm_mem_entries);
    let mut res = Resolver::<W> {
        plan: &plan,
        group: Vec::new(),
        out,
        ctl,
        emitted: 0,
    };
    if runs.is_empty() {
        for e in buf.drain(..) {
            res.push(e)?;
        }
    } else {
        if !buf.is_empty() {
            runs.push(spill(&buf)?);
        }
        drop(buf);
        let per_reader = ((32 << 20) / runs.len()).clamp(64 << 10, 4 << 20);
        let mut readers: Vec<BufReader<File>> = runs
            .into_iter()
            .map(|f| BufReader::with_capacity(per_reader, f))
            .collect();
        let mut heap = BinaryHeap::with_capacity(readers.len());
        for (i, r) in readers.iter_mut().enumerate() {
            if let Some(e) = Entry::<W>::read(r)? {
                heap.push(Reverse((e, i)));
            }
        }
        while let Some(Reverse((e, i))) = heap.pop() {
            res.push(e)?;
            if let Some(n) = Entry::<W>::read(&mut readers[i])? {
                heap.push(Reverse((n, i)));
            }
        }
    }
    res.finish()
}

fn resolve_mode(src: &dyn TableSource, key: &SortKey, universe: u64, ctl: &JobCtl) -> Mode {
    match key.kind {
        SortKind::Number | SortKind::Date => Mode::Numeric,
        SortKind::Text => Mode::Text,
        SortKind::Auto => {
            let (mut num_text, mut other_text) = (0u32, 0u32);
            let win = 256u64;
            let mid = universe / 2;
            for start in [0, mid.saturating_sub(win / 2), universe.saturating_sub(win)] {
                let range = start..(start + win).min(universe);
                let _ = src.scan_col(key.col, range, ctl.cancel_token(), &mut |_, raw| {
                    if let Raw::Text(s) = raw {
                        if s.is_empty() {
                        } else if cell::parse_num(s).is_some() {
                            num_text += 1;
                        } else {
                            other_text += 1;
                        }
                    }
                });
            }
            if num_text > 0 && num_text >= other_text {
                Mode::Numeric
            } else {
                Mode::Typed
            }
        }
    }
}

/// Runs a sort to completion on the calling thread.
pub(crate) fn sort_blocking(
    src: Arc<dyn TableSource>,
    base: RowMap,
    keys: Vec<SortKey>,
    budget: SortBudget,
    ctl: &JobCtl,
) -> Result<RowMap> {
    if keys.is_empty() {
        return Ok(base);
    }
    let src_rows = src.info().rows;
    let cls = index::classify(&base);
    let universe = cls.universe(src_rows);
    let (order, members) = match &cls {
        Base::Ordered(m) => {
            let mut w = PermWriter::new(m.len(), universe, budget.perm_mem_entries);
            let mut max = 0;
            for i in 0..m.len() {
                if i % (1 << 16) == 0 {
                    ctl.check()?;
                }
                let r = m.get(i);
                max = max.max(r);
                w.push(r)?;
            }
            let p = w.finish()?;
            let members = index::membership(&*m.clone(), universe.max(max + 1));
            (Some(p), Some(members))
        }
        _ => (None, None),
    };
    let universe = match &members {
        Some(m) if m.count() > 0 => universe.max(m.select(m.count() - 1).unwrap_or(0) + 1),
        _ => universe,
    };
    let keys: Vec<Key> = keys
        .iter()
        .map(|k| Key {
            col: k.col,
            desc: k.descending,
            mode: resolve_mode(&*src, k, universe, ctl),
        })
        .collect();
    let plan = Plan {
        src,
        keys,
        base: cls,
        order,
        members,
        universe,
        budget,
    };
    let perm = match plan.encoded_keys() {
        1 => run_sort::<2>(plan, ctl)?,
        2 => run_sort::<4>(plan, ctl)?,
        3 | 4 => run_sort::<8>(plan, ctl)?,
        _ => run_sort::<16>(plan, ctl)?,
    };
    Ok(index::into_rowmap(QIndex::Perm(perm)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(desc: bool, mode: Mode) -> Key {
        Key { col: 0, desc, mode }
    }

    fn enc(r: Raw<'_>, k: &Key) -> [u64; 2] {
        encode(&r, k, &mut String::new(), &mut String::new())
    }

    #[test]
    fn encoding_orders_classes_and_blanks() {
        for desc in [false, true] {
            let k = key(desc, Mode::Numeric);
            let seq = [
                enc(Raw::Number(-3.0), &k),
                enc(Raw::Text("2".into()), &k),
                enc(Raw::Text("apple".into()), &k),
                enc(Raw::Text("Banana".into()), &k),
                enc(Raw::Bool(false), &k),
                enc(Raw::Bool(true), &k),
                enc(Raw::Error(vg_core::ErrorKind::Div0), &k),
            ];
            for w in seq.windows(2) {
                if desc {
                    assert!(w[0] > w[1], "{w:?}");
                } else {
                    assert!(w[0] < w[1], "{w:?}");
                }
            }
            let blank = enc(Raw::Empty, &k);
            assert!(seq.iter().all(|x| *x < blank));
            assert_eq!(enc(Raw::Text("".into()), &k), blank);
        }
    }

    #[test]
    fn truncation_flag_marks_long_text() {
        let k = key(false, Mode::Typed);
        let a = enc(Raw::Text("abcdefghijklmnopq".into()), &k);
        let b = enc(Raw::Text("ABCDEFGHIJKLMNxyz".into()), &k);
        assert_eq!(a, b);
        assert!(needs_full(a, false));
        let kd = key(true, Mode::Typed);
        assert!(needs_full(
            enc(Raw::Text("abcdefghijklmnopq".into()), &kd),
            true
        ));
        assert!(!needs_full(enc(Raw::Text("short".into()), &k), false));
    }
}
