//! View mapping (sort/filter result): view row -> source row. Implementations of `RowIndex`
//! (roaring bitmap, mmapped permutation file, bitmap+permutation) live in vg-query.
use crate::addr::Row;
use std::fmt;
use std::sync::Arc;

pub trait RowIndex: Send + Sync {
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// view row -> source row (view_row < len()).
    fn get(&self, view_row: u64) -> Row;
    /// source row -> view row, if present (rank for bitmaps; None if unsupported or filtered out).
    fn position(&self, src: Row) -> Option<u64>;
}

#[derive(Clone)]
pub enum RowMap {
    /// All `n` source rows in source order.
    Identity(u64),
    Mapped(Arc<dyn RowIndex>),
}

impl RowMap {
    pub fn len(&self) -> u64 {
        match self {
            RowMap::Identity(n) => *n,
            RowMap::Mapped(m) => m.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, view_row: u64) -> Row {
        match self {
            RowMap::Identity(_) => view_row,
            RowMap::Mapped(m) => m.get(view_row),
        }
    }
    pub fn position(&self, src: Row) -> Option<u64> {
        match self {
            RowMap::Identity(n) => (src < *n).then_some(src),
            RowMap::Mapped(m) => m.position(src),
        }
    }
}

impl fmt::Debug for RowMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RowMap::Identity(n) => write!(f, "RowMap::Identity({n})"),
            RowMap::Mapped(m) => write!(f, "RowMap::Mapped(len={})", m.len()),
        }
    }
}
