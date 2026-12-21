//! `RowIndex` implementations produced by vg-query:
//!
//! * [`RowSet`]: a set of source rows in ascending order (filter results). Dense sets are a
//!   bitset with a rank directory (rank O(1), select O(log n)); sparse sets a sorted vector.
//! * [`Perm`]: an ordered list of source rows (sort results, or filters over a sorted base),
//!   held in memory when small and in a memory-mapped temp file otherwise.
//!
//! Every index created here is registered so that later jobs can recognise their `base`
//! (`classify`) and take fast paths (membership tests, monotone order) without a downcast API.
use rustc_hash::FxHashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use vg_core::{CoreError, Result, Row, RowIndex, RowMap};

/// Words per rank-directory block (512 bits).
const BLOCK_WORDS: usize = 8;

/// Ascending set of source rows.
pub struct RowSet {
    repr: SetRepr,
}

enum SetRepr {
    Sparse(Vec<u64>),
    Dense {
        words: Vec<u64>,
        /// Population count before each block of `BLOCK_WORDS` words; one extra trailing entry.
        cum: Vec<u64>,
        len: u64,
    },
}

impl RowSet {
    /// Builds a set from ascending, de-duplicated rows. `universe` is an upper bound of the rows
    /// (used to choose the dense representation when that is smaller).
    pub fn from_sorted(rows: impl IntoIterator<Item = u64>, count: u64, universe: u64) -> RowSet {
        // Dense costs universe/8 bytes, sparse 8 bytes per member.
        if count.saturating_mul(64) < universe {
            let mut v = Vec::with_capacity(count as usize);
            v.extend(rows);
            return RowSet {
                repr: SetRepr::Sparse(v),
            };
        }
        let nwords = universe.div_ceil(64) as usize;
        let mut words = vec![0u64; nwords];
        for r in rows {
            let w = (r / 64) as usize;
            if w >= words.len() {
                words.resize(w + 1, 0);
            }
            words[w] |= 1u64 << (r % 64);
        }
        Self::dense(words)
    }

    /// Dense set from raw bitset words (bit `r % 64` of word `r / 64` = row `r`).
    pub fn dense(words: Vec<u64>) -> RowSet {
        let mut cum = Vec::with_capacity(words.len() / BLOCK_WORDS + 2);
        let mut acc = 0u64;
        for (i, w) in words.iter().enumerate() {
            if i % BLOCK_WORDS == 0 {
                cum.push(acc);
            }
            acc += w.count_ones() as u64;
        }
        cum.push(acc);
        RowSet {
            repr: SetRepr::Dense {
                words,
                cum,
                len: acc,
            },
        }
    }

    pub fn contains(&self, r: Row) -> bool {
        match &self.repr {
            SetRepr::Sparse(v) => v.binary_search(&r).is_ok(),
            SetRepr::Dense { words, .. } => words
                .get((r / 64) as usize)
                .is_some_and(|w| w >> (r % 64) & 1 == 1),
        }
    }

    /// Number of members `< r`.
    pub fn rank(&self, r: Row) -> u64 {
        match &self.repr {
            SetRepr::Sparse(v) => v.partition_point(|&x| x < r) as u64,
            SetRepr::Dense { words, cum, len } => {
                let w = (r / 64) as usize;
                if w >= words.len() {
                    return *len;
                }
                let b = w / BLOCK_WORDS;
                let mut n = cum[b];
                for x in &words[b * BLOCK_WORDS..w] {
                    n += x.count_ones() as u64;
                }
                let mask = (1u64 << (r % 64)) - 1;
                n + (words[w] & mask).count_ones() as u64
            }
        }
    }

    /// The `n`-th member (0-based), `n < len()`.
    pub fn select(&self, n: u64) -> Option<Row> {
        match &self.repr {
            SetRepr::Sparse(v) => v.get(n as usize).copied(),
            SetRepr::Dense { words, cum, len } => {
                if n >= *len {
                    return None;
                }
                // Last block whose cumulative count is <= n.
                let b = cum.partition_point(|&c| c <= n) - 1;
                let mut rem = n - cum[b];
                let start = b * BLOCK_WORDS;
                for (i, &w) in words[start..].iter().enumerate() {
                    let c = w.count_ones() as u64;
                    if rem < c {
                        return Some((start + i) as u64 * 64 + select_in_word(w, rem as u32));
                    }
                    rem -= c;
                }
                None
            }
        }
    }

    pub fn count(&self) -> u64 {
        match &self.repr {
            SetRepr::Sparse(v) => v.len() as u64,
            SetRepr::Dense { len, .. } => *len,
        }
    }

    /// Calls `f` for every member in `range`, ascending.
    pub fn for_each_in(&self, range: std::ops::Range<Row>, f: &mut dyn FnMut(Row)) {
        match &self.repr {
            SetRepr::Sparse(v) => {
                let i = v.partition_point(|&x| x < range.start);
                for &r in v[i..].iter().take_while(|&&x| x < range.end) {
                    f(r);
                }
            }
            SetRepr::Dense { words, .. } => {
                if range.start >= range.end {
                    return;
                }
                let w0 = (range.start / 64) as usize;
                let w1 = (range.end.div_ceil(64) as usize).min(words.len());
                for (wi, &word) in words.iter().enumerate().take(w1).skip(w0) {
                    let mut w = word;
                    while w != 0 {
                        let r = wi as u64 * 64 + w.trailing_zeros() as u64;
                        w &= w - 1;
                        if r >= range.start && r < range.end {
                            f(r);
                        }
                    }
                }
            }
        }
    }

    /// Bytes held (for budget tests / diagnostics).
    pub fn heap_bytes(&self) -> usize {
        match &self.repr {
            SetRepr::Sparse(v) => v.capacity() * 8,
            SetRepr::Dense { words, cum, .. } => words.capacity() * 8 + cum.capacity() * 8,
        }
    }
}

fn select_in_word(mut w: u64, mut n: u32) -> u64 {
    while n > 0 {
        w &= w - 1;
        n -= 1;
    }
    w.trailing_zeros() as u64
}

/// Ordered list of source rows.
pub struct Perm {
    store: PermStore,
    len: u64,
    inverse: OnceLock<Option<Inverse>>,
}

enum PermStore {
    U32(Vec<u32>),
    U64(Vec<u64>),
    Mapped { map: memmap2::Mmap, wide: bool },
}

/// source row -> view row + 1 (0 = absent).
enum Inverse {
    Mem(Vec<u32>),
    Map(memmap2::Mmap),
    Wide(Vec<u64>),
}

/// Entries above this are written to a memory-mapped temp file instead of RAM.
pub(crate) const PERM_MEM_LIMIT: u64 = 4 << 20;

impl Perm {
    pub fn from_vec(rows: Vec<u64>) -> Perm {
        let len = rows.len() as u64;
        let max = rows.iter().copied().max().unwrap_or(0);
        let store = if max < u32::MAX as u64 {
            PermStore::U32(rows.into_iter().map(|r| r as u32).collect())
        } else {
            PermStore::U64(rows)
        };
        Perm {
            store,
            len,
            inverse: OnceLock::new(),
        }
    }

    pub fn get(&self, i: u64) -> Row {
        match &self.store {
            PermStore::U32(v) => v[i as usize] as u64,
            PermStore::U64(v) => v[i as usize],
            PermStore::Mapped { map, wide } => {
                if *wide {
                    let o = i as usize * 8;
                    let mut b = [0u8; 8];
                    b.copy_from_slice(&map[o..o + 8]);
                    u64::from_le_bytes(b)
                } else {
                    let o = i as usize * 4;
                    let mut b = [0u8; 4];
                    b.copy_from_slice(&map[o..o + 4]);
                    u32::from_le_bytes(b) as u64
                }
            }
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_mapped(&self) -> bool {
        matches!(self.store, PermStore::Mapped { .. })
    }

    fn inverse(&self) -> Option<&Inverse> {
        self.inverse
            .get_or_init(|| {
                let mut max = 0u64;
                for i in 0..self.len {
                    max = max.max(self.get(i));
                }
                let n = if self.len == 0 { 0 } else { max + 1 };
                if self.len >= u32::MAX as u64 {
                    let mut v = vec![0u64; n as usize];
                    for i in 0..self.len {
                        v[self.get(i) as usize] = i + 1;
                    }
                    return Some(Inverse::Wide(v));
                }
                if n <= 4 * PERM_MEM_LIMIT {
                    let mut v = vec![0u32; n as usize];
                    for i in 0..self.len {
                        v[self.get(i) as usize] = (i + 1) as u32;
                    }
                    return Some(Inverse::Mem(v));
                }
                // Large: build in an anonymous temp file to keep RAM bounded.
                let file = tempfile::tempfile().ok()?;
                file.set_len(n * 4).ok()?;
                // SAFETY: the file is a private anonymous temp file nobody else can truncate.
                let mut m = unsafe { memmap2::MmapMut::map_mut(&file) }.ok()?;
                for i in 0..self.len {
                    let o = self.get(i) as usize * 4;
                    m[o..o + 4].copy_from_slice(&((i + 1) as u32).to_le_bytes());
                }
                m.make_read_only().ok().map(Inverse::Map)
            })
            .as_ref()
    }

    pub fn position(&self, src: Row) -> Option<u64> {
        let p = match self.inverse()? {
            Inverse::Mem(v) => *v.get(src as usize)? as u64,
            Inverse::Wide(v) => *v.get(src as usize)?,
            Inverse::Map(m) => {
                let o = src as usize * 4;
                let s = m.get(o..o + 4)?;
                let mut b = [0u8; 4];
                b.copy_from_slice(s);
                u32::from_le_bytes(b) as u64
            }
        };
        p.checked_sub(1)
    }
}

/// Streams rows into a `Perm`, switching to a memory-mapped temp file above `PERM_MEM_LIMIT`
/// entries (or always when `expected` says so).
pub struct PermWriter {
    mem: Vec<u64>,
    file: Option<BufWriter<File>>,
    wide: bool,
    len: u64,
    limit: u64,
}

impl PermWriter {
    /// `max_row` decides the entry width (u32 unless rows >= 2^32).
    pub fn new(expected: u64, max_row: u64, limit: u64) -> PermWriter {
        PermWriter {
            mem: Vec::with_capacity(expected.min(limit) as usize),
            file: None,
            wide: max_row >= u32::MAX as u64,
            len: 0,
            limit,
        }
    }

    pub fn push(&mut self, r: Row) -> Result<()> {
        self.len += 1;
        if let Some(f) = &mut self.file {
            return write_entry(f, r, self.wide);
        }
        self.mem.push(r);
        if self.mem.len() as u64 > self.limit {
            let mut f = BufWriter::with_capacity(1 << 20, tempfile::tempfile()?);
            for &x in &self.mem {
                write_entry(&mut f, x, self.wide)?;
            }
            self.mem = Vec::new();
            self.file = Some(f);
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Perm> {
        match self.file {
            None => Ok(Perm::from_vec(self.mem)),
            Some(f) => {
                let file = f.into_inner().map_err(|e| CoreError::Io(e.into_error()))?;
                // SAFETY: anonymous private temp file, never truncated while mapped.
                let map = unsafe { memmap2::Mmap::map(&file) }?;
                Ok(Perm {
                    store: PermStore::Mapped {
                        map,
                        wide: self.wide,
                    },
                    len: self.len,
                    inverse: OnceLock::new(),
                })
            }
        }
    }
}

fn write_entry(f: &mut BufWriter<File>, r: Row, wide: bool) -> Result<()> {
    if wide {
        f.write_all(&r.to_le_bytes())?;
    } else {
        f.write_all(&(r as u32).to_le_bytes())?;
    }
    Ok(())
}

/// The concrete index behind every `RowMap::Mapped` that vg-query returns.
pub enum QIndex {
    Set(RowSet),
    Perm(Perm),
}

impl RowIndex for QIndex {
    fn len(&self) -> u64 {
        match self {
            QIndex::Set(s) => s.count(),
            QIndex::Perm(p) => p.len(),
        }
    }
    fn get(&self, view_row: u64) -> Row {
        match self {
            QIndex::Set(s) => s.select(view_row).unwrap_or(u64::MAX),
            QIndex::Perm(p) => p.get(view_row),
        }
    }
    fn position(&self, src: Row) -> Option<u64> {
        match self {
            QIndex::Set(s) => s.contains(src).then(|| s.rank(src)),
            QIndex::Perm(p) => p.position(src),
        }
    }
}

type Registry = Mutex<FxHashMap<usize, Weak<QIndex>>>;

fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(|| Mutex::new(FxHashMap::default()))
}

/// Wraps an index as a RowMap and registers it so `classify` recognises it later.
pub fn into_rowmap(ix: QIndex) -> RowMap {
    let arc = Arc::new(ix);
    if let Ok(mut reg) = registry().lock() {
        reg.retain(|_, w| w.strong_count() > 0);
        reg.insert(Arc::as_ptr(&arc) as usize, Arc::downgrade(&arc));
    }
    RowMap::Mapped(arc)
}

/// How a job's `base` view can be traversed.
pub enum Base {
    /// Rows `0..n` in source order.
    All(u64),
    /// An ascending subset of source rows.
    Set(Arc<QIndex>),
    /// An arbitrary ordered list (a sort permutation or a foreign RowIndex).
    Ordered(Arc<dyn RowIndex>),
}

pub fn classify(base: &RowMap) -> Base {
    match base {
        RowMap::Identity(n) => Base::All(*n),
        RowMap::Mapped(m) => {
            let addr = Arc::as_ptr(m) as *const () as usize;
            let known = registry()
                .lock()
                .ok()
                .and_then(|reg| reg.get(&addr).and_then(Weak::upgrade));
            match known {
                Some(q)
                    if std::ptr::eq(Arc::as_ptr(&q) as *const (), Arc::as_ptr(m) as *const ())
                        && matches!(*q, QIndex::Set(_)) =>
                {
                    Base::Set(q)
                }
                _ => Base::Ordered(m.clone()),
            }
        }
    }
}

impl Base {
    /// Exclusive upper bound of the source rows this base can contain.
    pub fn universe(&self, src_rows: u64) -> u64 {
        match self {
            Base::All(n) => *n,
            _ => src_rows,
        }
    }
    pub fn len(&self) -> u64 {
        match self {
            Base::All(n) => *n,
            Base::Set(q) => q.len(),
            Base::Ordered(m) => m.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn set(&self) -> Option<&RowSet> {
        match self {
            Base::Set(q) => match &**q {
                QIndex::Set(s) => Some(s),
                QIndex::Perm(_) => None,
            },
            _ => None,
        }
    }
}

/// Membership bitset (dense) of an arbitrary ordered base, built by one pass over it.
pub fn membership(m: &dyn RowIndex, universe: u64) -> RowSet {
    let mut words = vec![0u64; universe.div_ceil(64) as usize];
    for i in 0..m.len() {
        let r = m.get(i);
        if let Some(w) = words.get_mut((r / 64) as usize) {
            *w |= 1u64 << (r % 64);
        }
    }
    RowSet::dense(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rowset_dense_and_sparse_agree() {
        let rows: Vec<u64> = (0..5000u64).filter(|r| r % 7 == 0 || r % 13 == 1).collect();
        let n = rows.len() as u64;
        let dense = RowSet::from_sorted(rows.iter().copied(), n, 5000);
        let sparse = RowSet::from_sorted(rows.iter().copied(), n, u64::MAX / 2);
        for s in [&dense, &sparse] {
            assert_eq!(s.count(), n);
            for (i, &r) in rows.iter().enumerate() {
                assert_eq!(s.select(i as u64), Some(r));
                assert_eq!(s.rank(r), i as u64);
                assert!(s.contains(r));
            }
            assert_eq!(s.select(n), None);
            assert!(!s.contains(2));
            let mut got = vec![];
            s.for_each_in(100..900, &mut |r| got.push(r));
            let want: Vec<u64> = rows
                .iter()
                .copied()
                .filter(|r| (100..900).contains(r))
                .collect();
            assert_eq!(got, want);
        }
    }

    #[test]
    fn perm_inverse_and_spill() {
        let rows: Vec<u64> = (0..1000u64).rev().collect();
        let mut w = PermWriter::new(1000, 999, 10);
        for &r in &rows {
            w.push(r).unwrap();
        }
        let p = w.finish().unwrap();
        assert!(p.is_mapped());
        for (i, &r) in rows.iter().enumerate() {
            assert_eq!(p.get(i as u64), r);
            assert_eq!(p.position(r), Some(i as u64));
        }
        assert_eq!(p.position(5000), None);
    }

    #[test]
    fn classify_recognises_own_sets() {
        let m = into_rowmap(QIndex::Set(RowSet::from_sorted([1, 2, 3], 3, 10)));
        assert!(matches!(classify(&m), Base::Set(_)));
        let p = into_rowmap(QIndex::Perm(Perm::from_vec(vec![3, 1])));
        assert!(matches!(classify(&p), Base::Ordered(_)));
        assert!(matches!(classify(&RowMap::Identity(4)), Base::All(4)));
    }
}
