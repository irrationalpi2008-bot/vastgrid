//! Columnar in-memory cell store.
//!
//! Each column is a sorted list of its populated 4096-row chunks (blank runs cost nothing); a
//! chunk is sparse (`(offset, cell)` pairs) while less than a quarter full and dense otherwise. A cell is 8 bytes:
//! an `f64` for numbers, otherwise a NaN-boxed tag + payload (shared-string id, bool, error).
//! Styles are per-column runs, formulas live in a sparse side table. A dense numeric sheet costs
//! about 8 bytes per cell plus the style runs.
use rustc_hash::{FxBuildHasher, FxHashMap};
use std::hash::BuildHasher;
use std::mem::size_of;
use vg_core::{ErrorKind, StyleId};

pub(crate) const CHUNK_BITS: u32 = 12;
pub(crate) const CHUNK: usize = 1 << CHUNK_BITS;
const DENSIFY_AT: usize = CHUNK / 4;

const TAG_SHIFT: u32 = 48;
const T_EMPTY: u64 = 0xFFF1;
const T_TEXT: u64 = 0xFFF2;
const T_BOOL: u64 = 0xFFF3;
const T_ERROR: u64 = 0xFFF4;

pub(crate) const EMPTY: u64 = T_EMPTY << TAG_SHIFT;

/// Decoded view of an 8-byte cell.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) enum Cell {
    Empty,
    Number(f64),
    Text(u32),
    Bool(bool),
    Error(ErrorKind),
}

const ERRORS: [ErrorKind; 14] = [
    ErrorKind::Null,
    ErrorKind::Div0,
    ErrorKind::Value,
    ErrorKind::Ref,
    ErrorKind::Name,
    ErrorKind::Num,
    ErrorKind::NA,
    ErrorKind::GettingData,
    ErrorKind::Spill,
    ErrorKind::Calc,
    ErrorKind::Field,
    ErrorKind::Blocked,
    ErrorKind::Unknown,
    ErrorKind::Connect,
];

impl Cell {
    /// Numbers must not be NaN (callers store NaN/Inf text as text).
    pub fn encode(self) -> u64 {
        match self {
            Cell::Empty => EMPTY,
            Cell::Number(x) => {
                debug_assert!(!x.is_nan());
                if x == 0.0 {
                    0 // normalise -0
                } else {
                    x.to_bits()
                }
            }
            Cell::Text(id) => (T_TEXT << TAG_SHIFT) | id as u64,
            Cell::Bool(b) => (T_BOOL << TAG_SHIFT) | b as u64,
            Cell::Error(e) => {
                let i = ERRORS.iter().position(|k| *k == e).unwrap_or(12);
                (T_ERROR << TAG_SHIFT) | i as u64
            }
        }
    }

    #[inline]
    pub fn decode(v: u64) -> Cell {
        match v >> TAG_SHIFT {
            T_EMPTY => Cell::Empty,
            T_TEXT => Cell::Text(v as u32),
            T_BOOL => Cell::Bool(v & 1 == 1),
            T_ERROR => Cell::Error(
                ERRORS
                    .get((v & 0xFF) as usize)
                    .copied()
                    .unwrap_or(ErrorKind::Unknown),
            ),
            _ => Cell::Number(f64::from_bits(v)),
        }
    }
}

enum Chunk {
    Sparse(Vec<(u16, u64)>),
    Dense(Box<[u64]>),
}

impl Chunk {
    #[inline]
    fn get(&self, off: usize) -> u64 {
        match self {
            Chunk::Dense(d) => d[off],
            Chunk::Sparse(v) => match v.binary_search_by_key(&(off as u16), |e| e.0) {
                Ok(i) => v[i].1,
                Err(_) => EMPTY,
            },
        }
    }

    /// Stores `val`; returns the change in [`Chunk::bytes`].
    fn set(&mut self, off: usize, val: u64) -> isize {
        match self {
            Chunk::Dense(d) => {
                d[off] = val;
                0
            }
            Chunk::Sparse(v) => {
                let cap0 = v.capacity();
                let o = off as u16;
                match v.last() {
                    Some(&(last, _)) if last < o => v.push((o, val)),
                    None => v.push((o, val)),
                    _ => match v.binary_search_by_key(&o, |e| e.0) {
                        Ok(i) => v[i].1 = val,
                        Err(i) => v.insert(i, (o, val)),
                    },
                }
                if v.len() >= DENSIFY_AT {
                    let mut d = vec![EMPTY; CHUNK].into_boxed_slice();
                    for &(o, x) in v.iter() {
                        d[o as usize] = x;
                    }
                    *self = Chunk::Dense(d);
                    return (CHUNK * 8) as isize - (cap0 * 16) as isize;
                }
                (v.capacity() as isize - cap0 as isize) * 16
            }
        }
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        match self {
            Chunk::Dense(_) => CHUNK * 8,
            Chunk::Sparse(v) => v.capacity() * 16,
        }
    }
}

/// A run of rows `[start, end)` sharing one style.
#[derive(Copy, Clone, Debug, PartialEq)]
struct StyleRun {
    start: u32,
    end: u32,
    style: StyleId,
}

/// One column: populated chunks sorted by chunk index, plus style runs.
///
/// Memory is proportional to the number of populated chunks, not to the highest row. Lookups
/// are O(1) whenever the populated chunks form a contiguous range (the usual case) and fall
/// back to a binary search over a short prefix otherwise.
#[derive(Default)]
pub(crate) struct Column {
    /// `(chunk index, chunk)`, strictly increasing by chunk index.
    chunks: Vec<(u32, Chunk)>,
    styles: Vec<StyleRun>,
}

impl Column {
    /// Position of chunk `ci` in `self.chunks`, or the insertion point.
    #[inline]
    fn find(&self, ci: u32) -> Result<usize, usize> {
        let Some(&(base, _)) = self.chunks.first() else {
            return Err(0);
        };
        if ci < base {
            return Err(0);
        }
        // Keys are unique and increasing, so `chunks[i].0 >= base + i`: chunk `ci` can only sit
        // at an index `<= ci - base`. If the chunks are contiguous it sits exactly there.
        let guess = (ci - base) as usize;
        match self.chunks.get(guess) {
            Some(&(k, _)) if k == ci => Ok(guess),
            Some(_) => self.chunks[..guess].binary_search_by_key(&ci, |e| e.0),
            None => self.chunks.binary_search_by_key(&ci, |e| e.0),
        }
    }

    #[inline]
    pub fn get(&self, row: u32) -> u64 {
        match self.find(row >> CHUNK_BITS) {
            Ok(i) => self.chunks[i].1.get(row as usize & (CHUNK - 1)),
            Err(_) => EMPTY,
        }
    }

    /// Stores `v` at `row`; returns the change in [`Column::bytes`] (kept incrementally by
    /// [`SheetData`] so the memory budget costs no per-cell scan).
    pub fn set(&mut self, row: u32, v: u64) -> isize {
        let ci = row >> CHUNK_BITS;
        let off = row as usize & (CHUNK - 1);
        let cap0 = self.chunks.capacity();
        let n0 = self.chunks.len();
        // Fast path: sequential loading writes into the last chunk or appends a new one.
        let i = match self.chunks.last() {
            Some(&(k, _)) if k == ci => self.chunks.len() - 1,
            Some(&(k, _)) if k > ci => match self.find(ci) {
                Ok(i) => i,
                Err(i) => {
                    self.chunks
                        .insert(i, (ci, Chunk::Sparse(Vec::with_capacity(1))));
                    i
                }
            },
            _ => {
                if self.chunks.is_empty() {
                    // Most columns of a sparse sheet hold a single chunk.
                    self.chunks.reserve_exact(1);
                }
                self.chunks.push((ci, Chunk::Sparse(Vec::with_capacity(1))));
                self.chunks.len() - 1
            }
        };
        let d = self.chunks[i].1.set(off, v);
        // A new chunk starts as an empty sparse Vec with capacity 1 (16 bytes).
        let new_chunk = (self.chunks.len() - n0) as isize * 16;
        d + new_chunk
            + (self.chunks.capacity() as isize - cap0 as isize) * size_of::<(u32, Chunk)>() as isize
    }

    pub fn style(&self, row: u32) -> StyleId {
        let i = self.styles.partition_point(|r| r.end <= row);
        match self.styles.get(i) {
            Some(r) if r.start <= row => r.style,
            _ => 0,
        }
    }

    pub fn set_style(&mut self, row: u32, style: StyleId) {
        let end = row.saturating_add(1);
        if let Some(last) = self.styles.last_mut() {
            if last.end == row && last.style == style {
                last.end = end;
                return;
            }
            if last.end <= row {
                if style != 0 {
                    self.styles.push(StyleRun {
                        start: row,
                        end,
                        style,
                    });
                }
                return;
            }
        } else {
            if style != 0 {
                self.styles.push(StyleRun {
                    start: row,
                    end,
                    style,
                });
            }
            return;
        }
        // Out-of-order write: split the covering run (rare path).
        let i = self.styles.partition_point(|r| r.end <= row);
        let mut repl = Vec::with_capacity(3);
        match self.styles.get(i).copied() {
            Some(r) if r.start <= row => {
                if r.style == style {
                    return;
                }
                if r.start < row {
                    repl.push(StyleRun { end: row, ..r });
                }
                if style != 0 {
                    repl.push(StyleRun {
                        start: row,
                        end,
                        style,
                    });
                }
                if end < r.end {
                    repl.push(StyleRun { start: end, ..r });
                }
                self.styles.splice(i..i + 1, repl);
            }
            _ => {
                if style != 0 {
                    self.styles.insert(
                        i,
                        StyleRun {
                            start: row,
                            end,
                            style,
                        },
                    );
                }
            }
        }
    }

    /// Approximate heap bytes (the reference for `SheetData`'s incremental count).
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.chunks.iter().map(|(_, c)| c.bytes()).sum::<usize>()
            + self.chunks.capacity() * size_of::<(u32, Chunk)>()
            + self.styles.capacity() * size_of::<StyleRun>()
    }
}

/// Formula side-table entry: own text or a shared-formula group.
const SHARED_BIT: u32 = 1 << 31;

pub(crate) struct SharedGroup {
    pub row: u32,
    pub col: u32,
    pub text: u32,
}

/// One sheet's cells, styles and formulas.
#[derive(Default)]
pub(crate) struct SheetData {
    pub cols: Vec<Column>,
    formulas: FxHashMap<u64, u32>,
    pub ftexts: Vec<Box<str>>,
    pub groups: Vec<SharedGroup>,
    /// Array-formula anchors: key = [`fkey`], value = (last row, last col, dynamic).
    arrays: FxHashMap<u64, (u32, u32, bool)>,
    /// [`SheetData::recompute_bytes`], maintained incrementally by every mutator.
    bytes: usize,
}

#[inline]
fn add(total: &mut usize, d: isize) {
    *total = total.saturating_add_signed(d);
}

#[inline]
pub(crate) fn unkey(k: u64) -> (u32, u32) {
    ((k >> 16) as u32, (k & 0xffff) as u32)
}

#[inline]
fn fkey(row: u32, col: u32) -> u64 {
    ((row as u64) << 16) | col as u64
}

/// Resolved formula reference for a cell.
pub(crate) enum FormulaRef<'a> {
    Own(&'a str),
    Shared { text: &'a str, row: u32, col: u32 },
}

impl SheetData {
    fn col_mut(&mut self, col: u32) -> &mut Column {
        let c = col as usize;
        if self.cols.len() <= c {
            let cap0 = self.cols.capacity();
            self.cols.resize_with(c + 1, Column::default);
            self.bytes += (self.cols.capacity() - cap0) * size_of::<Column>();
        }
        &mut self.cols[c]
    }

    pub fn set(&mut self, row: u32, col: u32, v: u64) {
        let d = self.col_mut(col).set(row, v);
        add(&mut self.bytes, d);
    }

    #[inline]
    pub fn get(&self, row: u32, col: u32) -> u64 {
        self.cols.get(col as usize).map_or(EMPTY, |c| c.get(row))
    }

    pub fn set_style(&mut self, row: u32, col: u32, s: StyleId) {
        let c = self.col_mut(col);
        let cap0 = c.styles.capacity();
        c.set_style(row, s);
        let d = (c.styles.capacity() as isize - cap0 as isize) * size_of::<StyleRun>() as isize;
        add(&mut self.bytes, d);
    }

    pub fn style(&self, row: u32, col: u32) -> StyleId {
        self.cols.get(col as usize).map_or(0, |c| c.style(row))
    }

    /// Bytes of the formula side tables' containers (texts excluded).
    fn side_bytes(&self) -> usize {
        self.formulas.capacity() * 16
            + self.ftexts.capacity() * size_of::<Box<str>>()
            + self.groups.capacity() * size_of::<SharedGroup>()
            + self.arrays.capacity() * size_of::<(u64, (u32, u32, bool))>()
    }

    /// Runs a side-table mutation and accounts for its container growth.
    fn side<T>(&mut self, f: impl FnOnce(&mut SheetData) -> T) -> T {
        let b0 = self.side_bytes();
        let r = f(self);
        let b1 = self.side_bytes();
        add(&mut self.bytes, b1 as isize - b0 as isize);
        r
    }

    pub fn set_formula_text(&mut self, row: u32, col: u32, text: Box<str>) {
        self.bytes += text.len();
        self.side(|d| {
            let id = d.ftexts.len() as u32;
            d.ftexts.push(text);
            d.formulas.insert(fkey(row, col), id);
        })
    }

    /// Registers a shared-formula master; returns the group id.
    pub fn add_group(&mut self, row: u32, col: u32, text: Box<str>) -> u32 {
        self.bytes += text.len();
        self.side(|d| {
            let t = d.ftexts.len() as u32;
            d.ftexts.push(text);
            let g = d.groups.len() as u32;
            d.groups.push(SharedGroup { row, col, text: t });
            d.formulas.insert(fkey(row, col), g | SHARED_BIT);
            g
        })
    }

    pub fn set_formula_group(&mut self, row: u32, col: u32, group: u32) {
        if (group as usize) < self.groups.len() {
            self.side(|d| d.formulas.insert(fkey(row, col), group | SHARED_BIT));
        }
    }

    /// Marks the formula at (row, col) as the anchor of an array formula.
    pub fn set_array(&mut self, row: u32, col: u32, last_row: u32, last_col: u32, dynamic: bool) {
        self.side(|d| {
            d.arrays
                .insert(fkey(row, col), (last_row, last_col, dynamic))
        });
    }

    pub fn array(&self, row: u32, col: u32) -> Option<(u32, u32, bool)> {
        self.arrays.get(&fkey(row, col)).copied()
    }

    /// The array formulas: key of the anchor, and what [`SheetData::array`] returns for it.
    pub fn arrays(&self) -> impl Iterator<Item = (u64, (u32, u32, bool))> + '_ {
        self.arrays.iter().map(|(k, a)| (*k, *a))
    }

    /// Positions of all formula cells, row-major.
    pub fn formula_positions(&self) -> Vec<u64> {
        let mut v: Vec<u64> = self.formulas.keys().copied().collect();
        v.sort_unstable();
        v
    }

    pub fn formula(&self, row: u32, col: u32) -> Option<FormulaRef<'_>> {
        let v = *self.formulas.get(&fkey(row, col))?;
        if v & SHARED_BIT != 0 {
            let g = self.groups.get((v & !SHARED_BIT) as usize)?;
            Some(FormulaRef::Shared {
                text: self.ftexts.get(g.text as usize)?,
                row: g.row,
                col: g.col,
            })
        } else {
            self.ftexts.get(v as usize).map(|t| FormulaRef::Own(t))
        }
    }

    /// Approximate heap bytes (for the memory budget and the bytes-per-cell numbers). O(1): kept
    /// up to date by every mutator; equal to [`SheetData::recompute_bytes`].
    #[inline]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Heap bytes computed from scratch (column chunks, style runs, formula side tables).
    #[cfg(test)]
    pub fn recompute_bytes(&self) -> usize {
        self.cols.iter().map(Column::bytes).sum::<usize>()
            + self.cols.capacity() * size_of::<Column>()
            + self.side_bytes()
            + self.ftexts.iter().map(|t| t.len()).sum::<usize>()
    }
}

/// Workbook-wide interned string table (shared strings + inline strings, deduplicated).
#[derive(Default)]
pub(crate) struct StringPool {
    strs: Vec<Box<str>>,
    heads: FxHashMap<u64, u32>,
    next: Vec<u32>,
    bytes: usize,
    /// `bytes()` already charged to the workbook's memory budget.
    charged: usize,
}

const NONE: u32 = u32::MAX;

impl StringPool {
    #[cfg(test)]
    pub fn intern(&mut self, s: &str) -> u32 {
        self.intern_checked(s, |_, _| true).unwrap_or(0)
    }

    /// Like [`StringPool::intern`], but a string that is not in the pool yet is only added if
    /// `admit(pool, bound)` agrees, where `bound` is an upper bound of the bytes it will add to
    /// [`StringPool::bytes`] (text plus any index reallocation). `None` when refused.
    pub fn intern_checked(
        &mut self,
        s: &str,
        admit: impl FnOnce(&mut StringPool, usize) -> bool,
    ) -> Option<u32> {
        let h = FxBuildHasher.hash_one(s);
        let mut cur = self.heads.get(&h).copied().unwrap_or(NONE);
        let head = cur;
        while cur != NONE {
            if &*self.strs[cur as usize] == s {
                return Some(cur);
            }
            cur = self.next[cur as usize];
        }
        let bound = self.growth_bound(s.len());
        if !admit(self, bound) {
            return None;
        }
        let id = self.strs.len() as u32;
        self.strs.push(s.into());
        self.next.push(head);
        self.heads.insert(h, id);
        self.bytes += s.len();
        Some(id)
    }

    /// Upper bound of the growth of [`StringPool::bytes`] when a new string of `len` bytes is
    /// added: its text plus the reallocation of any index structure that is full.
    fn growth_bound(&self, len: usize) -> usize {
        fn vec_growth(len: usize, cap: usize, elem: usize) -> usize {
            if len < cap {
                0
            } else {
                ((cap * 2).max(cap + 1).max(4) - cap) * elem
            }
        }
        let map = if self.heads.len() >= self.heads.capacity() {
            // hashbrown at most doubles its buckets: new capacity <= 2 * cap + 3.
            (self.heads.capacity() + 8) * 16
        } else {
            0
        };
        len + vec_growth(self.strs.len(), self.strs.capacity(), size_of::<Box<str>>())
            + vec_growth(self.next.len(), self.next.capacity(), 4)
            + map
    }

    /// Growth of [`StringPool::bytes`] not charged to the memory budget yet.
    pub fn uncharged(&self) -> usize {
        self.bytes().saturating_sub(self.charged)
    }

    #[inline]
    pub fn get(&self, id: u32) -> &str {
        self.strs.get(id as usize).map_or("", |s| s)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.strs.len()
    }

    /// Bytes added since the last call (the pool never shrinks); for the memory budget.
    pub fn take_uncharged(&mut self) -> usize {
        let b = self.bytes();
        let d = b.saturating_sub(self.charged);
        self.charged = b;
        d
    }

    /// Heap bytes: string bytes plus the capacity of the index structures.
    pub fn bytes(&self) -> usize {
        self.bytes
            + self.strs.capacity() * size_of::<Box<str>>()
            + self.next.capacity() * 4
            + self.heads.capacity() * 16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_encoding_roundtrip() {
        for c in [
            Cell::Empty,
            Cell::Number(1.5),
            Cell::Number(-1e300),
            Cell::Number(f64::INFINITY),
            Cell::Number(f64::NEG_INFINITY),
            Cell::Text(0),
            Cell::Text(u32::MAX),
            Cell::Bool(true),
            Cell::Bool(false),
            Cell::Error(ErrorKind::NA),
            Cell::Error(ErrorKind::Connect),
        ] {
            assert_eq!(Cell::decode(c.encode()), c);
        }
        assert_eq!(Cell::decode(Cell::Number(-0.0).encode()), Cell::Number(0.0));
    }

    #[test]
    fn sparse_then_dense_chunks() {
        let mut col = Column::default();
        col.set(10_000, Cell::Number(1.0).encode());
        col.set(5, Cell::Number(2.0).encode());
        col.set(3, Cell::Number(3.0).encode());
        assert_eq!(Cell::decode(col.get(3)), Cell::Number(3.0));
        assert_eq!(Cell::decode(col.get(4)), Cell::Empty);
        assert_eq!(Cell::decode(col.get(10_000)), Cell::Number(1.0));
        for r in 0..CHUNK as u32 {
            col.set(r, Cell::Number(r as f64).encode());
        }
        assert!(matches!(col.chunks[0], (0, Chunk::Dense(_))));
        assert_eq!(Cell::decode(col.get(4095)), Cell::Number(4095.0));
        assert_eq!(Cell::decode(col.get(99_999)), Cell::Empty);
    }

    #[test]
    fn style_runs() {
        let mut c = Column::default();
        for r in 0..10 {
            c.set_style(r, 3);
        }
        c.set_style(12, 3);
        assert_eq!(c.styles.len(), 2);
        assert_eq!(c.style(9), 3);
        assert_eq!(c.style(10), 0);
        assert_eq!(c.style(12), 3);
        c.set_style(5, 7);
        assert_eq!((c.style(4), c.style(5), c.style(6)), (3, 7, 3));
        c.set_style(11, 2);
        assert_eq!((c.style(10), c.style(11), c.style(12)), (0, 2, 3));
    }

    #[test]
    fn formulas_and_pool() {
        let mut d = SheetData::default();
        d.set_formula_text(0, 0, "A1+1".into());
        let g = d.add_group(1, 0, "B2*2".into());
        d.set_formula_group(2, 0, g);
        d.set_formula_group(3, 0, 99);
        assert!(matches!(d.formula(0, 0), Some(FormulaRef::Own("A1+1"))));
        assert!(matches!(
            d.formula(2, 0),
            Some(FormulaRef::Shared { row: 1, col: 0, .. })
        ));
        assert!(d.formula(3, 0).is_none());
        assert_eq!(d.bytes(), d.recompute_bytes());
        let mut p = StringPool::default();
        let a = p.intern("x");
        let b = p.intern("y");
        for i in 0..1000 {
            let before = p.bytes();
            let t = format!("s{i}");
            let bound = p.growth_bound(t.len());
            p.intern(&t);
            assert!(p.bytes() - before <= bound, "string {i}");
        }
        assert_eq!(p.intern("x"), a);
        assert_ne!(a, b);
        assert_eq!(p.get(b), "y");
        assert_eq!(p.len(), 1002);
    }

    #[test]
    fn far_row_in_every_column_is_cheap() {
        // One value at the last Excel row in all 16,384 columns: used to cost ~97 MiB because
        // each column allocated a slot for every chunk up to row 1,048,575.
        let mut d = SheetData::default();
        for c in 0..16_384 {
            d.set(1_048_575, c, Cell::Number(c as f64 + 1.0).encode());
        }
        let bytes = d.bytes();
        assert!(bytes < 4 << 20, "store uses {bytes} bytes");
        assert_eq!(bytes, d.recompute_bytes());
        for c in [0, 1, 8_000, 16_383] {
            assert_eq!(
                Cell::decode(d.get(1_048_575, c)),
                Cell::Number(c as f64 + 1.0)
            );
            assert_eq!(Cell::decode(d.get(1_048_574, c)), Cell::Empty);
            assert_eq!(Cell::decode(d.get(0, c)), Cell::Empty);
        }
    }

    #[test]
    fn contiguous_chunks_not_starting_at_zero() {
        let mut col = Column::default();
        let base = 100 * CHUNK as u32;
        for r in base..base + 3 * CHUNK as u32 {
            col.set(r, Cell::Number(r as f64).encode());
        }
        assert_eq!(col.chunks.len(), 3);
        assert_eq!(col.find(100), Ok(0));
        assert_eq!(col.find(102), Ok(2));
        assert_eq!(col.find(99), Err(0));
        assert_eq!(col.find(103), Err(3));
        assert_eq!(
            Cell::decode(col.get(base + 5)),
            Cell::Number((base + 5) as f64)
        );
        assert_eq!(Cell::decode(col.get(base - 1)), Cell::Empty);
        // A gap-filling chunk keeps order.
        col.set(0, Cell::Bool(true).encode());
        col.set(50 * CHUNK as u32, Cell::Bool(false).encode());
        let keys: Vec<u32> = col.chunks.iter().map(|e| e.0).collect();
        assert_eq!(keys, [0, 50, 100, 101, 102]);
        assert_eq!(Cell::decode(col.get(0)), Cell::Bool(true));
        assert_eq!(Cell::decode(col.get(50 * CHUNK as u32)), Cell::Bool(false));
        assert_eq!(
            Cell::decode(col.get(base + 5)),
            Cell::Number((base + 5) as f64)
        );
    }

    /// SplitMix64, deterministic.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    #[test]
    fn random_set_get_matches_model() {
        const MAX_ROW: u64 = 1 << 20;
        for seed in 0..8u64 {
            let mut rng = Rng(seed);
            let mut d = SheetData::default();
            let mut model: FxHashMap<(u32, u32), u64> = FxHashMap::default();
            let mut written: Vec<(u32, u32)> = Vec::new();
            for step in 0..60_000u32 {
                let col = rng.below(4) as u32;
                let row = match rng.below(4) {
                    // Anywhere, out of order across chunks.
                    0 => rng.below(MAX_ROW) as u32,
                    // A handful of hot chunks so some become dense (sparse -> dense).
                    1 | 2 => {
                        (rng.below(3) as u32 * 37 + 1) * CHUNK as u32
                            + rng.below(CHUNK as u64) as u32
                    }
                    // Overwrite an existing cell if any.
                    _ if !written.is_empty() => {
                        let (r, c) = written[rng.below(written.len() as u64) as usize];
                        d.set(r, c, Cell::Number(-1.0).encode());
                        model.insert((r, c), Cell::Number(-1.0).encode());
                        r
                    }
                    _ => rng.below(MAX_ROW) as u32,
                };
                let v = match rng.below(4) {
                    0 => Cell::Number(step as f64 + 0.5),
                    1 => Cell::Text(step),
                    2 => Cell::Bool(step % 2 == 0),
                    _ => Cell::Empty,
                }
                .encode();
                d.set(row, col, v);
                if step % 7 == 0 {
                    d.set_style(row, col, (step % 5) as StyleId);
                }
                if step % 11 == 0 {
                    d.set_formula_text(row, col, format!("A{step}").into());
                }
                model.insert((row, col), v);
                written.push((row, col));
                if step % 997 == 0 {
                    let (r, c) = (rng.below(MAX_ROW) as u32, rng.below(5) as u32);
                    assert_eq!(d.get(r, c), model.get(&(r, c)).copied().unwrap_or(EMPTY));
                }
            }
            for (&(r, c), &v) in &model {
                assert_eq!(d.get(r, c), v, "seed {seed} row {r} col {c}");
            }
            assert_eq!(d.bytes(), d.recompute_bytes(), "seed {seed}: tracked bytes");
            for col in &d.cols {
                assert!(col.chunks.windows(2).all(|w| w[0].0 < w[1].0));
            }
            assert!(d.cols[0]
                .chunks
                .iter()
                .any(|(_, c)| matches!(c, Chunk::Dense(_))));
        }
    }
}
