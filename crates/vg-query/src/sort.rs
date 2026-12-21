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
use crate::cell;
use crate::index::{self, Base, Perm, PermWriter, QIndex, RowSet};
use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::sync::Arc;
use vg_core::{CoreError, JobCtl, Raw, Result, Row, RowMap, SortKey, SortKind, TableSource};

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
    /// Byte offset into the text collation string that this pass encodes.
    off: usize,
}

/// Low byte of a text key's second word: `MORE` when the collation string goes on past the
/// encoded window, else the ignored-character count (Excel's last tie-break), capped below it.
const MORE: u64 = 0xFF;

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

/// Order-preserving two-word encoding of one key cell: class byte, then for text 14 bytes of
/// the Excel collation string (from `key.off`) and a trailer byte; for numbers their 15-digit
/// key. All errors encode equal (Excel keeps their original order).
fn encode(raw: &Raw<'_>, key: &Key, nbuf: &mut String) -> [u64; 2] {
    let Some((class, num)) = class_of_raw(raw, key.mode) else {
        return BLANK;
    };
    let mut w = match class {
        CLASS_NUM => [CLASS_NUM << 56, cell::num15_key(num.unwrap_or(0.0))],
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
            let mut b = [0u8; TEXT_PREFIX];
            let (more, ignored) = cell::collate_window(text, key.off, &mut b);
            let trailer = if more {
                MORE
            } else {
                (ignored as u64).min(MORE - 1)
            };
            let mut w0 = CLASS_TEXT << 56;
            for (i, &x) in b[..7].iter().enumerate() {
                w0 |= (x as u64) << (48 - 8 * i);
            }
            let mut w1 = trailer;
            for (i, &x) in b[7..].iter().enumerate() {
                w1 |= (x as u64) << (56 - 8 * i);
            }
            [w0, w1]
        }
        CLASS_BOOL => [CLASS_BOOL << 56, matches!(raw, Raw::Bool(true)) as u64],
        _ => [CLASS_ERR << 56, 0],
    };
    if key.desc {
        w = [((0xFE - class) << 56) | (!w[0] & LOW56), !w[1]];
    }
    w
}

/// Whether an encoded text key is cut off (equal keys may still differ further on).
fn needs_full(w: [u64; 2], desc: bool) -> bool {
    if desc {
        w[0] >> 56 == 0xFE - CLASS_TEXT && w[1] & 0xFF == 0
    } else {
        w[0] >> 56 == CLASS_TEXT && w[1] & 0xFF == MORE
    }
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
    /// Rows in the output.
    out_len: u64,
    /// A tie-group re-sort inside another sort (reports no progress of its own).
    nested: bool,
    /// Set for refinement passes: rows still tied after the previous pass, keyed by their
    /// group and the next window of their key stream.
    refine: Option<Refine>,
}

/// One refinement pass over rows whose encoded keys tied while a text key was cut off (or
/// while keys beyond `MAX_ENCODED_KEYS` were not encoded). Each row's *key stream* holds the
/// rest of the first cut-off key (collation bytes after `TEXT_PREFIX`, a 0 terminator and the
/// 4-byte ignored-character count) followed by every later key in a full, prefix-free,
/// order-preserving encoding; descending keys are bit-inverted. Earlier keys were complete
/// and are equal within a group. Each pass sorts on (group, next window of the stream), so a
/// long shared prefix costs one more sequential pass per window (23 bytes, then 119), never
/// per-row reads or a group held in memory.
struct Refine {
    /// Stream offset of this pass's window.
    start: u64,
    /// Group start positions in the pass's `order`.
    starts: RowSet,
}

/// Stream bytes a refinement entry of `w` words holds (one word is the group, one byte the
/// trailer).
const fn refine_bytes(w: usize) -> usize {
    (w - 1) * 8 - 1
}

impl Plan {
    fn progress(&self, ctl: &JobCtl, n: u64) {
        if !self.nested {
            ctl.add(n);
        }
    }
    fn out_row(&self, t: u64) -> Row {
        match &self.order {
            Some(p) => p.get(t),
            None => t,
        }
    }
    fn encoded_keys(&self) -> usize {
        if self.refine.is_some() {
            return MAX_ENCODED_KEYS;
        }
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
            (_, Some(m)) => m.for_each_in(range, &mut |r| rows.push(r)),
            (Base::All(_), _) => rows.extend(range),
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
    if let Some(rf) = &plan.refine {
        refine_entries(plan, rf, &rows, &mut entries, ctl)?;
    } else if !rows.is_empty() {
        let scan = rows[0]..rows[rows.len() - 1] + 1;
        let mut nbuf = String::new();
        for (j, key) in plan.keys.iter().take(plan.encoded_keys()).enumerate() {
            let mut cur = 0usize;
            plan.src
                .scan_col(key.col, scan.clone(), ctl.cancel_token(), &mut |r, raw| {
                    while cur < rows.len() && rows[cur] < r {
                        cur += 1;
                    }
                    if cur < rows.len() && rows[cur] == r {
                        let w = encode(raw, key, &mut nbuf);
                        entries[cur].k[2 * j] = w[0];
                        entries[cur].k[2 * j + 1] = w[1];
                    }
                })?;
        }
        // Keys after a cut-off text key must not order rows that may still differ on it:
        // blank them out; the refinement stream carries them instead.
        let enc = plan.encoded_keys();
        for e in entries.iter_mut() {
            if let Some(j) =
                (0..enc).find(|&j| needs_full([e.k[2 * j], e.k[2 * j + 1]], plan.keys[j].desc))
            {
                for x in &mut e.k[2 * j + 2..2 * enc] {
                    *x = 0;
                }
            }
        }
    }
    plan.progress(ctl, range.end - range.start);
    Ok(entries)
}

/// The text a key cell sorts by, when it sorts as text.
fn key_text<'s>(raw: &'s Raw<'_>, mode: Mode, nbuf: &'s mut String) -> Option<&'s str> {
    let (class, num) = class_of_raw(raw, mode)?;
    if class != CLASS_TEXT {
        return None;
    }
    match (raw, num) {
        (_, Some(n)) => {
            nbuf.clear();
            cell::write_num(nbuf, n);
            Some(nbuf)
        }
        (Raw::Text(s), None) => Some(s),
        _ => None,
    }
}

/// Writes the window of a row's key stream (see [`Refine`]) as it is fed byte by byte.
struct StreamWindow<'b> {
    buf: &'b mut [u8],
    start: u64,
    pos: u64,
    more: bool,
}

impl StreamWindow<'_> {
    #[inline]
    fn put(&mut self, b: u8) -> bool {
        let end = self.start + self.buf.len() as u64;
        if self.pos >= end {
            self.more = true;
            return false;
        }
        if self.pos >= self.start {
            self.buf[(self.pos - self.start) as usize] = b;
        }
        self.pos += 1;
        true
    }

    /// Feeds a text's collation bytes from `skip` on, its terminator and ignored count.
    /// Returns `None` when the text has no more than `skip` bytes (nothing is fed then
    /// unless `skip` is 0), else whether the window still has room.
    fn feed_text(&mut self, text: &str, skip: usize, inv: u8) -> Option<bool> {
        let mut w = cell::Weights::new(text);
        let mut n = 0usize;
        for b in w.by_ref() {
            if n >= skip && !self.put(b ^ inv) {
                return Some(false);
            }
            n += 1;
        }
        if skip > 0 && n <= skip {
            return None;
        }
        if !self.put(inv) {
            return Some(false);
        }
        Some(w.ignored.to_be_bytes().iter().all(|&b| self.put(b ^ inv)))
    }

    /// Feeds a whole key cell: class tag (blanks always last), then its value.
    fn feed_full(&mut self, raw: &Raw<'_>, key: &Key, nbuf: &mut String) -> bool {
        let inv = if key.desc { 0xFF } else { 0 };
        let Some((class, num)) = class_of_raw(raw, key.mode) else {
            return self.put(0xFF);
        };
        let tag = if key.desc { 0xFE - class } else { class } as u8;
        if !self.put(tag) {
            return false;
        }
        match class {
            CLASS_NUM => cell::num15_key(num.unwrap_or(0.0))
                .to_be_bytes()
                .iter()
                .all(|&b| self.put(b ^ inv)),
            CLASS_TEXT => match key_text(raw, key.mode, nbuf) {
                Some(t) => self.feed_text(t, 0, inv).unwrap_or(true),
                None => true,
            },
            CLASS_BOOL => self.put(matches!(raw, Raw::Bool(true)) as u8 ^ inv),
            _ => true,
        }
    }
}

/// Fills refinement-pass entries: word 0 is the row's group, then the stream window.
fn refine_entries<const W: usize>(
    plan: &Plan,
    rf: &Refine,
    rows: &[Row],
    entries: &mut [Entry<W>],
    ctl: &JobCtl,
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let cap = refine_bytes(W);
    let mut bytes = vec![0u8; rows.len() * cap];
    let mut pos = vec![0u64; rows.len()];
    let mut more = vec![false; rows.len()];
    // Whether the row's first cut-off key has been seen (later keys then go in full).
    let mut after = vec![false; rows.len()];
    let start = rf.start;
    let scan = rows[0]..rows[rows.len() - 1] + 1;
    let mut nbuf = String::new();
    for (j, key) in plan.keys.iter().enumerate() {
        if j == MAX_ENCODED_KEYS {
            after.fill(true);
        }
        let mut cur = 0usize;
        let mut seen = vec![false; rows.len()];
        let mut feed = |cur: usize, raw: &Raw<'_>, nbuf: &mut String| {
            if more[cur] {
                return;
            }
            let mut sw = StreamWindow {
                buf: &mut bytes[cur * cap..(cur + 1) * cap],
                start,
                pos: pos[cur],
                more: false,
            };
            if after[cur] {
                sw.feed_full(raw, key, nbuf);
            } else if let Some(text) = key_text(raw, key.mode, nbuf) {
                let inv = if key.desc { 0xFF } else { 0 };
                if sw.feed_text(text, TEXT_PREFIX, inv).is_some() {
                    after[cur] = true;
                }
            }
            pos[cur] = sw.pos;
            more[cur] = sw.more;
        };
        plan.src
            .scan_col(key.col, scan.clone(), ctl.cancel_token(), &mut |r, raw| {
                while cur < rows.len() && rows[cur] < r {
                    cur += 1;
                }
                if cur < rows.len() && rows[cur] == r {
                    seen[cur] = true;
                    feed(cur, raw, &mut nbuf);
                }
            })?;
        // Rows the scan did not report (beyond the source) are blank.
        for (i, s) in seen.iter().enumerate() {
            if !s {
                feed(i, &Raw::Empty, &mut nbuf);
            }
        }
    }
    for (i, e) in entries.iter_mut().enumerate() {
        // Group = start position of the last group starting at or before this row's slot.
        let k = rf.starts.rank(e.t + 1);
        e.k[0] = k
            .checked_sub(1)
            .and_then(|k| rf.starts.select(k))
            .unwrap_or(0);
        let b = &bytes[i * cap..(i + 1) * cap];
        for (w, slot) in e.k.iter_mut().enumerate().skip(1) {
            let mut word = [0u8; 8];
            let lo = (w - 1) * 8;
            let n = (cap - lo).min(8);
            word[..n].copy_from_slice(&b[lo..lo + n]);
            if w == W - 1 {
                word[7] = if more[i] { MORE as u8 } else { 0 };
            }
            *slot = u64::from_be_bytes(word);
        }
    }
    Ok(())
}

/// Turns the ordered entry stream into output rows. Rows whose encoded keys tie while a
/// text key was cut off are written as placeholders and collected (in output order, with
/// their group boundaries) for a refinement pass, whose result fills the placeholders in one
/// sequential merge.
struct Resolver<'a, const W: usize> {
    plan: &'a Plan,
    head: Option<[u64; W]>,
    /// First member of a possible tie group (emitted alone if no second member follows).
    first: Option<u64>,
    items: PermWriter,
    marker: u64,
    pending: PermWriter,
    pending_len: u64,
    /// Bitset over pending slots marking where each group starts.
    starts: Vec<u64>,
    ctl: &'a JobCtl,
    emitted: u64,
}

impl<'a, const W: usize> Resolver<'a, W> {
    fn new(plan: &'a Plan, ctl: &'a JobCtl) -> Self {
        let wide = plan.universe >= u32::MAX as u64 - 1;
        let (marker, max_row) = if wide {
            (u64::MAX, u64::MAX)
        } else {
            (u32::MAX as u64, plan.universe)
        };
        let lim = plan.budget.perm_mem_entries;
        Resolver {
            plan,
            head: None,
            first: None,
            items: PermWriter::new(plan.out_len, max_row, lim),
            marker,
            pending: PermWriter::new(0, plan.universe, lim),
            pending_len: 0,
            starts: Vec::new(),
            ctl,
            emitted: 0,
        }
    }

    /// Whether rows with this encoded key may still differ.
    fn unresolved(&self, k: &[u64; W]) -> bool {
        if self.plan.refine.is_some() {
            return k[W - 1] & 0xFF == MORE;
        }
        self.plan.keys.len() > MAX_ENCODED_KEYS
            || self
                .plan
                .keys
                .iter()
                .take(MAX_ENCODED_KEYS)
                .enumerate()
                .any(|(j, key)| needs_full([k[2 * j], k[2 * j + 1]], key.desc))
    }

    fn push(&mut self, e: Entry<W>) -> Result<()> {
        if self.head == Some(e.k) {
            if let Some(f) = self.first.take() {
                let (w, b) = ((self.pending_len / 64) as usize, self.pending_len % 64);
                if w >= self.starts.len() {
                    self.starts.resize(w + 1, 0);
                }
                self.starts[w] |= 1 << b;
                self.defer(f)?;
            }
            return self.defer(e.t);
        }
        self.flush()?;
        if self.unresolved(&e.k) {
            self.head = Some(e.k);
            self.first = Some(e.t);
            Ok(())
        } else {
            self.emit(e.t)
        }
    }

    fn defer(&mut self, t: u64) -> Result<()> {
        self.pending.push(self.plan.out_row(t))?;
        self.pending_len += 1;
        self.tick()?;
        self.items.push(self.marker)
    }

    fn tick(&mut self) -> Result<()> {
        self.emitted += 1;
        if self.emitted % (1 << 16) == 0 {
            self.ctl.check()?;
            self.plan.progress(self.ctl, 1 << 16);
        }
        Ok(())
    }

    fn emit(&mut self, t: u64) -> Result<()> {
        self.tick()?;
        let r = self.plan.out_row(t);
        self.items.push(r)
    }

    fn flush(&mut self) -> Result<()> {
        self.head = None;
        if let Some(t) = self.first.take() {
            return self.emit(t);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Perm> {
        self.flush()?;
        let items = self.items.finish()?;
        if self.pending_len == 0 {
            return Ok(items);
        }
        let plan = self.plan;
        let order = self.pending.finish()?;
        let n = order.len();
        let ix = QIndex::Perm(order);
        let members = index::membership(&ix, plan.universe);
        let QIndex::Perm(order) = ix else {
            unreachable!("constructed as a permutation above")
        };
        let starts = RowSet::dense(std::mem::take(&mut self.starts));
        // The first pass covers typical shared prefixes (23 more bytes) with narrow entries;
        // longer ones continue in wide windows.
        let (start, narrow) = match &plan.refine {
            None => (0, true),
            Some(r) => (r.start + refine_bytes(W) as u64, false),
        };
        let next = Plan {
            src: plan.src.clone(),
            keys: plan.keys.clone(),
            base: Base::All(plan.universe),
            order: Some(order),
            members: Some(members),
            universe: plan.universe,
            budget: plan.budget,
            out_len: n,
            nested: true,
            refine: Some(Refine { start, starts }),
        };
        let resolved = if narrow {
            run_sort::<4>(next, self.ctl)?
        } else {
            run_sort::<16>(next, self.ctl)?
        };
        let mut out = PermWriter::new(items.len(), plan.universe, plan.budget.perm_mem_entries);
        let mut j = 0;
        for i in 0..items.len() {
            if i % (1 << 16) == 0 {
                self.ctl.check()?;
            }
            let v = items.get(i);
            if v == self.marker {
                out.push(resolved.get(j))?;
                j += 1;
            } else {
                out.push(v)?;
            }
        }
        out.finish()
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
    let total_out = plan.out_len;
    if !plan.nested {
        ctl.set_total(scan_rows + total_out);
    }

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

    let mut res = Resolver::<W>::new(&plan, ctl);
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
            off: 0,
        })
        .collect();
    let out_len = cls.len();
    let plan = Plan {
        src,
        keys,
        base: cls,
        order,
        members,
        universe,
        budget,
        out_len,
        nested: false,
        refine: None,
    };
    let perm = sort_plan(plan, ctl)?;
    Ok(index::into_rowmap(QIndex::Perm(perm)))
}

fn sort_plan(plan: Plan, ctl: &JobCtl) -> Result<Perm> {
    match plan.encoded_keys() {
        0 => {
            let mut w = PermWriter::new(plan.out_len, plan.universe, plan.budget.perm_mem_entries);
            for t in 0..plan.out_len {
                w.push(plan.out_row(t))?;
            }
            w.finish()
        }
        1 => run_sort::<2>(plan, ctl),
        2 => run_sort::<4>(plan, ctl),
        3 | 4 => run_sort::<8>(plan, ctl),
        _ => run_sort::<16>(plan, ctl),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(desc: bool, mode: Mode) -> Key {
        Key {
            col: 0,
            desc,
            mode,
            off: 0,
        }
    }

    fn enc(r: Raw<'_>, k: &Key) -> [u64; 2] {
        encode(&r, k, &mut String::new())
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
