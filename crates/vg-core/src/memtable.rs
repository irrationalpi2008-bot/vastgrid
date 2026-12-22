//! In-memory table: test double for every crate, and the demo/empty-document backing store.
use crate::addr::{col_name, Col, Row};
use crate::error::{CoreError, Result};
use crate::job::{Cancel, Progress};
use crate::table::{TableInfo, TableSource};
use crate::value::{Raw, Value};
use std::borrow::Cow;
use std::ops::Range;
use vg_datetime::DateSystem;

pub struct MemTable {
    name: String,
    header: Option<Vec<String>>,
    rows: Vec<Vec<Value>>,
    cols: Col,
}

impl MemTable {
    pub fn from_rows(header: Option<Vec<String>>, rows: Vec<Vec<Value>>) -> Self {
        let widest = rows.iter().map(Vec::len).max().unwrap_or(0);
        let cols = header.as_ref().map_or(0, Vec::len).max(widest) as Col;
        MemTable {
            name: "Sheet1".into(),
            header,
            rows,
            cols,
        }
    }
    /// Deterministic procedural table: numbers in most columns, text in every 4th, blanks sparse.
    pub fn synthetic(rows: u64, cols: Col) -> Self {
        let data = (0..rows)
            .map(|r| {
                (0..cols)
                    .map(|c| match (r + c as u64) % 11 {
                        0 => Value::Empty,
                        _ if c % 4 == 3 => Value::Text(format!("row {r} col {c}").into()),
                        _ => Value::Number((r * cols as u64 + c as u64) as f64 / 4.0),
                    })
                    .collect()
            })
            .collect();
        let header = (0..cols).map(|c| format!("Col{}", c + 1)).collect();
        MemTable::from_rows(Some(header), data)
    }
}

impl TableSource for MemTable {
    fn info(&self) -> TableInfo {
        TableInfo {
            name: self.name.clone(),
            rows: self.rows.len() as u64,
            rows_exact: true,
            cols: self.cols,
            has_header: self.header.is_some(),
            date_system: DateSystem::Y1900,
            progress: Progress { done: 1, total: 1 },
            done: true,
        }
    }
    fn header(&self, col: Col) -> Cow<'_, str> {
        match self.header.as_ref().and_then(|h| h.get(col as usize)) {
            Some(s) => Cow::Borrowed(s.as_str()),
            None => Cow::Owned(col_name(col)),
        }
    }
    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        let mut buf: Vec<Raw<'_>> = Vec::with_capacity(cols.len());
        for r in rows.start..rows.end.min(self.rows.len() as u64) {
            buf.clear();
            let row = &self.rows[r as usize];
            for c in cols.clone() {
                buf.push(row.get(c as usize).map_or(Raw::Empty, Raw::from));
            }
            f(r, &buf);
        }
        Ok(())
    }
    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()> {
        for r in rows.start..rows.end.min(self.rows.len() as u64) {
            if r % 4096 == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let raw = self.rows[r as usize]
                .get(col as usize)
                .map_or(Raw::Empty, Raw::from);
            f(r, &raw);
        }
        Ok(())
    }
}
