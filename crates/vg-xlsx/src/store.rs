//! Columnar in-memory cell store.
//!
//! Each column is a vector of 4096-row chunks; a chunk is absent for blank runs, sparse
//! (`(offset, cell)` pairs) while less than a quarter full and dense otherwise. A cell is 8 bytes:
//! an `f64` for numbers, otherwise a NaN-boxed tag + payload (shared-string id, bool, error).
//! Styles are per-column runs, formulas live in a sparse side table. A dense numeric sheet costs
//! about 8 bytes per cell plus the style runs.
use rustc_hash::{FxBuildHasher, FxHashMap};
use std::hash::BuildHasher;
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

    fn set(&mut self, off: usize, val: u64) {
        match self {
            Chunk::Dense(d) => d[off] = val,
            Chunk::Sparse(v) => {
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
                }
            }
        }
    }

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

#[derive(Default)]
pub(crate) struct Column {
    chunks: Vec<Option<Chunk>>,
    styles: Vec<StyleRun>,
}

impl Column {
    #[inline]
    pub fn get(&self, row: u32) -> u64 {
        let ci = (row >> CHUNK_BITS) as usize;
        match self.chunks.get(ci) {
            Some(Some(c)) => c.get(row as usize & (CHUNK - 1)),
            _ => EMPTY,
        }
    }

    pub fn set(&mut self, row: u32, v: u64) {
        let ci = (row >> CHUNK_BITS) as usize;
        if self.chunks.len() <= ci {
            self.chunks.resize_with(ci + 1, || None);
        }
        self.chunks[ci]
            .get_or_insert_with(|| Chunk::Sparse(Vec::new()))
            .set(row as usize & (CHUNK - 1), v);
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

    /// Approximate heap bytes.
    pub fn bytes(&self) -> usize {
        self.chunks
            .iter()
            .flatten()
            .map(Chunk::bytes)
            .sum::<usize>()
            + self.chunks.capacity() * std::mem::size_of::<Option<Chunk>>()
            + self.styles.capacity() * std::mem::size_of::<StyleRun>()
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
            self.cols.resize_with(c + 1, Column::default);
        }
        &mut self.cols[c]
    }

    pub fn set(&mut self, row: u32, col: u32, v: u64) {
        self.col_mut(col).set(row, v);
    }

    #[inline]
    pub fn get(&self, row: u32, col: u32) -> u64 {
        self.cols.get(col as usize).map_or(EMPTY, |c| c.get(row))
    }

    pub fn set_style(&mut self, row: u32, col: u32, s: StyleId) {
        self.col_mut(col).set_style(row, s);
    }

    pub fn style(&self, row: u32, col: u32) -> StyleId {
        self.cols.get(col as usize).map_or(0, |c| c.style(row))
    }

    pub fn set_formula_text(&mut self, row: u32, col: u32, text: Box<str>) {
        let id = self.ftexts.len() as u32;
        self.ftexts.push(text);
        self.formulas.insert(fkey(row, col), id);
    }

    /// Registers a shared-formula master; returns the group id.
    pub fn add_group(&mut self, row: u32, col: u32, text: Box<str>) -> u32 {
        let t = self.ftexts.len() as u32;
        self.ftexts.push(text);
        let g = self.groups.len() as u32;
        self.groups.push(SharedGroup { row, col, text: t });
        self.formulas.insert(fkey(row, col), g | SHARED_BIT);
        g
    }

    pub fn set_formula_group(&mut self, row: u32, col: u32, group: u32) {
        if (group as usize) < self.groups.len() {
            self.formulas.insert(fkey(row, col), group | SHARED_BIT);
        }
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

    /// Approximate heap bytes (for budgets and the PR's bytes-per-cell numbers).
    pub fn bytes(&self) -> usize {
        self.cols.iter().map(Column::bytes).sum::<usize>()
            + self.formulas.capacity() * 16
            + self.ftexts.iter().map(|t| t.len() + 16).sum::<usize>()
    }
}

/// Workbook-wide interned string table (shared strings + inline strings, deduplicated).
#[derive(Default)]
pub(crate) struct StringPool {
    strs: Vec<Box<str>>,
    heads: FxHashMap<u64, u32>,
    next: Vec<u32>,
    bytes: usize,
}

const NONE: u32 = u32::MAX;

impl StringPool {
    pub fn intern(&mut self, s: &str) -> u32 {
        let h = FxBuildHasher.hash_one(s);
        let mut cur = self.heads.get(&h).copied().unwrap_or(NONE);
        let head = cur;
        while cur != NONE {
            if &*self.strs[cur as usize] == s {
                return cur;
            }
            cur = self.next[cur as usize];
        }
        let id = self.strs.len() as u32;
        self.strs.push(s.into());
        self.next.push(head);
        self.heads.insert(h, id);
        self.bytes += s.len();
        id
    }

    #[inline]
    pub fn get(&self, id: u32) -> &str {
        self.strs.get(id as usize).map_or("", |s| s)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.strs.len()
    }

    pub fn bytes(&self) -> usize {
        self.bytes + self.strs.len() * 28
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
        assert!(matches!(col.chunks[0], Some(Chunk::Dense(_))));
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
        let mut p = StringPool::default();
        let a = p.intern("x");
        let b = p.intern("y");
        assert_eq!(p.intern("x"), a);
        assert_ne!(a, b);
        assert_eq!(p.get(b), "y");
        assert_eq!(p.len(), 2);
    }
}
