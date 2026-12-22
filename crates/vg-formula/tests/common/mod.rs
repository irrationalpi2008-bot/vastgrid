//! Shared by the golden test and the `dump_golden` example: a tiny TOML-subset reader for
//! `testdata/formula/*.toml` and a MemTable-backed multi-sheet `CellProvider`.
#![allow(dead_code)]
use std::collections::BTreeMap;
use std::sync::Arc;
use vg_core::{
    parse_a1, Cancel, CellProvider, CellRange, CellRef, DateSystem, ErrorKind, MemTable, SheetId,
    TableSource, Value,
};

/// A TOML value of the supported subset.
#[derive(Clone, Debug, PartialEq)]
pub enum TVal {
    Str(String),
    Num(f64),
    Bool(bool),
    Table(Vec<(String, TVal)>),
}

/// One golden case.
#[derive(Clone, Debug)]
pub struct Case {
    pub file: String,
    pub line: usize,
    pub formula: String,
    pub inputs: Vec<(String, TVal)>,
    pub expected: TVal,
    pub status: String,
    pub note: String,
    pub tol: Option<f64>,
    pub cell: Option<String>,
    /// Dynamic-array case: the formula is evaluated with spill semantics and the whole result is
    /// compared with this Excel array constant (`"{1,2;3,4}"`; a scalar literal for 1x1).
    pub array: Option<String>,
}

struct Cur<'a> {
    s: &'a [u8],
    i: usize,
}

impl Cur<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && (self.s[self.i] == b' ' || self.s[self.i] == b'\t') {
            self.i += 1;
        }
    }
    fn key(&mut self) -> Result<String, String> {
        self.ws();
        if self.s.get(self.i) == Some(&b'"') {
            return match self.value()? {
                TVal::Str(s) => Ok(s),
                _ => Err("bad key".into()),
            };
        }
        let st = self.i;
        while self.i < self.s.len()
            && (self.s[self.i].is_ascii_alphanumeric() || b"_-$!.".contains(&self.s[self.i]))
        {
            self.i += 1;
        }
        if st == self.i {
            return Err(format!("expected key at byte {}", self.i));
        }
        Ok(String::from_utf8_lossy(&self.s[st..self.i]).into_owned())
    }
    fn value(&mut self) -> Result<TVal, String> {
        self.ws();
        match self.s.get(self.i) {
            Some(b'"') => {
                self.i += 1;
                let mut out = Vec::new();
                loop {
                    match self.s.get(self.i) {
                        None => return Err("unterminated string".into()),
                        Some(b'"') => {
                            self.i += 1;
                            break;
                        }
                        Some(b'\\') => {
                            let c = *self.s.get(self.i + 1).ok_or("bad escape")?;
                            self.i += 2;
                            match c {
                                b'"' => out.push(b'"'),
                                b'\\' => out.push(b'\\'),
                                b'n' => out.push(b'\n'),
                                b't' => out.push(b'\t'),
                                b'r' => out.push(b'\r'),
                                b'u' | b'U' => {
                                    let n = if c == b'u' { 4 } else { 8 };
                                    let hex = std::str::from_utf8(&self.s[self.i..self.i + n])
                                        .map_err(|e| e.to_string())?;
                                    let cp =
                                        u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                                    let ch = char::from_u32(cp).ok_or("bad codepoint")?;
                                    let mut b = [0u8; 4];
                                    out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                                    self.i += n;
                                }
                                _ => return Err(format!("unknown escape \\{}", c as char)),
                            }
                        }
                        Some(&c) => {
                            out.push(c);
                            self.i += 1;
                        }
                    }
                }
                Ok(TVal::Str(
                    String::from_utf8(out).map_err(|e| e.to_string())?,
                ))
            }
            Some(b'\'') => {
                self.i += 1;
                let st = self.i;
                while self.i < self.s.len() && self.s[self.i] != b'\'' {
                    self.i += 1;
                }
                let v = String::from_utf8_lossy(&self.s[st..self.i]).into_owned();
                self.i += 1;
                Ok(TVal::Str(v))
            }
            Some(b'{') => {
                self.i += 1;
                let mut items = Vec::new();
                loop {
                    self.ws();
                    if self.s.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        break;
                    }
                    let k = self.key()?;
                    self.ws();
                    if self.s.get(self.i) != Some(&b'=') {
                        return Err(format!("expected '=' in inline table at {}", self.i));
                    }
                    self.i += 1;
                    let v = self.value()?;
                    items.push((k, v));
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {}
                        _ => return Err("expected ',' or '}'".into()),
                    }
                }
                Ok(TVal::Table(items))
            }
            _ => {
                let st = self.i;
                while self.i < self.s.len() && !b",} \t#".contains(&self.s[self.i]) {
                    self.i += 1;
                }
                let t = std::str::from_utf8(&self.s[st..self.i]).map_err(|e| e.to_string())?;
                match t {
                    "true" => Ok(TVal::Bool(true)),
                    "false" => Ok(TVal::Bool(false)),
                    "inf" | "+inf" => Ok(TVal::Num(f64::INFINITY)),
                    "-inf" => Ok(TVal::Num(f64::NEG_INFINITY)),
                    _ => t
                        .replace('_', "")
                        .parse::<f64>()
                        .map(TVal::Num)
                        .map_err(|_| format!("bad value '{t}'")),
                }
            }
        }
    }
}

/// Parses one golden file.
pub fn parse_cases(file: &str, text: &str) -> Result<Vec<Case>, String> {
    let mut out = Vec::new();
    let mut cur: Option<(usize, BTreeMap<String, TVal>)> = None;
    let flush = |cur: &mut Option<(usize, BTreeMap<String, TVal>)>,
                 out: &mut Vec<Case>|
     -> Result<(), String> {
        if let Some((line, mut m)) = cur.take() {
            let s = |m: &mut BTreeMap<String, TVal>, k: &str| match m.remove(k) {
                Some(TVal::Str(s)) => Some(s),
                _ => None,
            };
            let formula = s(&mut m, "formula").ok_or(format!("{file}:{line}: no formula"))?;
            let array = s(&mut m, "array");
            let expected = match (m.remove("expected"), &array) {
                (Some(e), _) => e,
                (None, Some(a)) => TVal::Str(a.clone()),
                (None, None) => return Err(format!("{file}:{line}: no expected")),
            };
            let inputs = match m.remove("inputs") {
                Some(TVal::Table(t)) => t,
                None => Vec::new(),
                _ => return Err(format!("{file}:{line}: inputs must be a table")),
            };
            let tol = match m.remove("tol") {
                Some(TVal::Num(x)) => Some(x),
                _ => None,
            };
            out.push(Case {
                file: file.to_string(),
                line,
                formula,
                inputs,
                expected,
                status: s(&mut m, "status").unwrap_or_else(|| "unverified".into()),
                note: s(&mut m, "note").unwrap_or_default(),
                tol,
                cell: s(&mut m, "cell"),
                array,
            });
        }
        Ok(())
    };
    for (ln, line) in text.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t == "[[case]]" {
            flush(&mut cur, &mut out)?;
            cur = Some((ln + 1, BTreeMap::new()));
            continue;
        }
        let Some((_, m)) = cur.as_mut() else {
            return Err(format!("{file}:{}: key outside [[case]]", ln + 1));
        };
        let mut c = Cur {
            s: t.as_bytes(),
            i: 0,
        };
        let k = c.key().map_err(|e| format!("{file}:{}: {e}", ln + 1))?;
        c.ws();
        if c.s.get(c.i) != Some(&b'=') {
            return Err(format!("{file}:{}: expected '='", ln + 1));
        }
        c.i += 1;
        let v = c.value().map_err(|e| format!("{file}:{}: {e}", ln + 1))?;
        c.ws();
        if c.i < c.s.len() && c.s[c.i] != b'#' {
            return Err(format!("{file}:{}: trailing characters", ln + 1));
        }
        m.insert(k, v);
    }
    flush(&mut cur, &mut out)?;
    Ok(out)
}

/// All golden files, sorted by name.
pub fn load_all() -> Vec<Case> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/formula");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .expect("testdata/formula")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .filter(|p| !p.file_name().is_some_and(|n| n == "known-excel-diffs.toml"))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let text = std::fs::read_to_string(&f).expect("read golden");
        let name = f
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.extend(parse_cases(&name, &text).unwrap_or_else(|e| panic!("{e}")));
    }
    out
}

/// TOML value to a cell value: strings that are Excel error literals become errors.
pub fn to_value(v: &TVal) -> Value {
    match v {
        TVal::Str(s) => match ErrorKind::parse(s) {
            Some(e) => Value::Error(e),
            None => Value::Text(Arc::from(s.as_str())),
        },
        TVal::Num(n) => Value::Number(*n),
        TVal::Bool(b) => Value::Bool(*b),
        TVal::Table(_) => Value::Error(ErrorKind::Value),
    }
}

pub const SHEETS: [&str; 3] = ["Sheet1", "Sheet2", "My Sheet"];

/// Multi-sheet provider backed by one MemTable per sheet.
pub struct Book {
    pub sheets: Vec<MemTable>,
}

/// Splits "Sheet2!B3" into (sheet index, cell).
pub fn split_key(k: &str) -> Option<(usize, CellRef)> {
    let (sheet, a1) = match k.rsplit_once('!') {
        Some((s, a)) => {
            let s = s.trim_matches('\'');
            (SHEETS.iter().position(|x| x.eq_ignore_ascii_case(s))?, a)
        }
        None => (0, k),
    };
    Some((sheet, parse_a1(a1)?))
}

impl Book {
    pub fn new(inputs: &[(String, TVal)]) -> Book {
        let mut grids: Vec<Vec<Vec<Value>>> = vec![Vec::new(); SHEETS.len()];
        for (k, v) in inputs {
            let (s, at) = split_key(k).unwrap_or_else(|| panic!("bad input key {k}"));
            let g = &mut grids[s];
            let r = at.row as usize;
            if g.len() <= r {
                g.resize(r + 1, Vec::new());
            }
            let row = &mut g[r];
            if row.len() <= at.col as usize {
                row.resize(at.col as usize + 1, Value::Empty);
            }
            row[at.col as usize] = to_value(v);
        }
        Book {
            sheets: grids
                .into_iter()
                .map(|g| MemTable::from_rows(None, g))
                .collect(),
        }
    }
}

impl CellProvider for Book {
    fn value(&self, sheet: SheetId, at: CellRef) -> Value {
        let Some(t) = self.sheets.get(sheet.0 as usize) else {
            return Value::Empty;
        };
        let mut out = Value::Empty;
        let _ = t.read(at.row..at.row + 1, at.col..at.col + 1, &mut |_, cells| {
            if let Some(c) = cells.first() {
                out = c.to_value();
            }
        });
        out
    }
    fn scan(
        &self,
        sheet: SheetId,
        range: CellRange,
        _cancel: &Cancel,
        f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> vg_core::Result<()> {
        let Some(t) = self.sheets.get(sheet.0 as usize) else {
            return Ok(());
        };
        let info = t.info();
        let r1 = range.r1.min(info.rows.saturating_sub(1));
        if info.rows == 0 || range.r0 > r1 {
            return Ok(());
        }
        let c1 = range.c1.min(info.cols.saturating_sub(1));
        if info.cols == 0 || range.c0 > c1 {
            return Ok(());
        }
        let mut go = true;
        t.read(range.r0..r1 + 1, range.c0..c1 + 1, &mut |row, cells| {
            if !go {
                return;
            }
            for (i, c) in cells.iter().enumerate() {
                let v = c.to_value();
                if matches!(v, Value::Empty) {
                    continue;
                }
                if !f(
                    CellRef {
                        row,
                        col: range.c0 + i as u32,
                    },
                    &v,
                ) {
                    go = false;
                    return;
                }
            }
        })
    }
    fn used_range(&self, sheet: SheetId) -> CellRange {
        let info = self
            .sheets
            .get(sheet.0 as usize)
            .map(|t| t.info())
            .map(|i| (i.rows, i.cols))
            .unwrap_or((0, 0));
        CellRange {
            r0: 0,
            c0: 0,
            r1: info.0.saturating_sub(1),
            c1: info.1.saturating_sub(1),
        }
    }
    fn sheet_id(&self, name: &str) -> Option<SheetId> {
        SHEETS
            .iter()
            .position(|s| s.eq_ignore_ascii_case(name))
            .map(|i| SheetId(i as u32))
    }
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }
}

/// Fixed NOW() of the golden corpus: 2024-03-15 12:00.
pub const GOLDEN_NOW: f64 = 45366.5;

/// Does `got` match the expected TOML value?
pub fn matches(got: &Value, want: &TVal, tol: Option<f64>) -> bool {
    match (got, to_value(want)) {
        (Value::Number(a), Value::Number(b)) => match tol {
            Some(t) => (a - b).abs() <= t,
            None => a == &b || (a - b).abs() <= 1e-12 * b.abs().max(a.abs()).max(1e-300),
        },
        (Value::Text(a), Value::Text(b)) => **a == *b,
        (a, b) => *a == b,
    }
}

/// Does `got` match `want` (both evaluated values; arrays compared elementwise)?
pub fn values_match(got: &Value, want: &Value, tol: Option<f64>) -> bool {
    match (got, want) {
        (Value::Array(a), Value::Array(b)) => {
            a.rows == b.rows
                && a.cols == b.cols
                && a.data.len() == b.data.len()
                && a.data
                    .iter()
                    .zip(&b.data)
                    .all(|(x, y)| values_match(x, y, tol))
        }
        (Value::Number(a), Value::Number(b)) => match tol {
            Some(t) => (a - b).abs() <= t,
            None => a == b || (a - b).abs() <= 1e-12 * b.abs().max(a.abs()).max(1e-300),
        },
        (a, b) => a == b,
    }
}
