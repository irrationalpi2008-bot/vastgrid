//! Cell addressing. Rows are 0-based u64 everywhere (100M+ rows); columns are 0-based u32.
pub type Row = u64;
pub type Col = u32;

pub const MAX_ROWS_XLSX: u64 = 1_048_576;
pub const MAX_COLS_XLSX: u32 = 16_384;
pub const MAX_CELL_CHARS: usize = 32_767;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CellRef {
    pub row: Row,
    pub col: Col,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SheetId(pub u32);

/// Inclusive on both ends.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct CellRange {
    pub r0: Row,
    pub c0: Col,
    pub r1: Row,
    pub c1: Col,
}

impl CellRange {
    /// Normalises so r0<=r1 and c0<=c1.
    pub fn new(a: CellRef, b: CellRef) -> Self {
        CellRange {
            r0: a.row.min(b.row),
            c0: a.col.min(b.col),
            r1: a.row.max(b.row),
            c1: a.col.max(b.col),
        }
    }
    pub fn contains(&self, p: CellRef) -> bool {
        (self.r0..=self.r1).contains(&p.row) && (self.c0..=self.c1).contains(&p.col)
    }
    pub fn rows(&self) -> u64 {
        self.r1 - self.r0 + 1
    }
    pub fn cols(&self) -> u32 {
        self.c1 - self.c0 + 1
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct SheetRange {
    pub sheet: SheetId,
    pub range: CellRange,
}

/// 0 -> "A", 25 -> "Z", 26 -> "AA".
pub fn col_name(c: Col) -> String {
    let mut n = c as u64 + 1;
    let mut s = Vec::new();
    while n > 0 {
        n -= 1;
        s.push(b'A' + (n % 26) as u8);
        n /= 26;
    }
    s.reverse();
    String::from_utf8(s).unwrap_or_default()
}

pub fn parse_col_name(s: &str) -> Option<Col> {
    if s.is_empty() {
        return None;
    }
    let mut acc: u64 = 0;
    for ch in s.bytes() {
        if !ch.is_ascii_alphabetic() {
            return None;
        }
        acc = acc * 26 + (ch.to_ascii_uppercase() - b'A' + 1) as u64;
        if acc > u32::MAX as u64 {
            return None;
        }
    }
    Some((acc - 1) as Col)
}

/// "A1" notation for display; row is shown 1-based.
pub fn a1(r: Row, c: Col) -> String {
    format!("{}{}", col_name(c), r + 1)
}

/// Parses "A1" / "$B$7". Returns 0-based coordinates.
pub fn parse_a1(s: &str) -> Option<CellRef> {
    let s = s.replace('$', "");
    let split = s.find(|c: char| c.is_ascii_digit())?;
    let col = parse_col_name(&s[..split])?;
    let row: u64 = s[split..].parse().ok()?;
    if row == 0 {
        return None;
    }
    Some(CellRef { row: row - 1, col })
}
