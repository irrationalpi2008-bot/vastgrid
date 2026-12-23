//! Test support (hidden from docs): a self-contained mock backend so the document layer can be
//! exercised before vg-csv/vg-xlsx/vg-numfmt/vg-formula are available, and in benches.
//!
//! The mock understands a tiny formula language (`A1+B2*3`, `SUM(A1:B9)`, numbers), formats
//! numbers with "General", "0.00" and "0%", and reads/writes plain CSV and a private text
//! format standing in for XLSX.
use crate::backend::{Backend, Formulas, Opened, SourceKind, XlsxWrite};
use crate::grid::plain_text;
use crate::{DocError, Document};
use rustc_hash::FxHashMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use vg_core::{
    parse_a1, Cancel, CellProvider, CellRange, CellRef, CoreError, DateSystem, Eol, ErrorKind,
    MemTable, Notifier, OutCell, Result, SheetFeed, SheetId, SheetMeta, StyleSheet, TableSource,
    Value, WorkbookProps,
};
use vg_numfmt::{Entry, Formatted};

/// Mock implementation of every external dependency of vg-doc.
#[derive(Default)]
pub struct MockBackend {
    /// Make every replace of a staged save fail (a locked file).
    pub replace_fails: std::sync::atomic::AtomicBool,
    /// Release the source before replacing its file, as on Windows.
    pub release_first: std::sync::atomic::AtomicBool,
}

/// Document over the mock backend with one empty sheet.
pub fn mock_document(notify: Arc<dyn Notifier>) -> Document {
    Document::new_empty_with(Arc::new(MockBackend::default()), notify)
}

/// Opens a file with the mock backend (CSV with a header row, or the mock XLSX format).
pub fn mock_open(
    path: &Path,
    notify: Arc<dyn Notifier>,
) -> std::result::Result<Document, DocError> {
    Document::open_with(Arc::new(MockBackend::default()), path, notify)
}

/// Opens a file with a given mock backend (to script save failures).
pub fn mock_open_with(
    backend: Arc<MockBackend>,
    path: &Path,
    notify: Arc<dyn Notifier>,
) -> std::result::Result<Document, DocError> {
    Document::open_with(backend, path, notify)
}

/// Document over an arbitrary source (e.g. `MemTable::synthetic`) with the mock backend.
pub fn mock_from_table(src: Arc<dyn TableSource>, notify: Arc<dyn Notifier>) -> Document {
    from_table(src, notify, SourceKind::New)
}

/// Like [`mock_from_table`], but the source is treated as a CSV: it stores no formulas, so
/// structural edits need no formula scan however large it is (benches).
pub fn mock_from_formula_free(src: Arc<dyn TableSource>, notify: Arc<dyn Notifier>) -> Document {
    let kind = SourceKind::Csv {
        delimiter: b',',
        bom: false,
        eol: Eol::Lf,
    };
    from_table(src, notify, kind)
}

fn from_table(src: Arc<dyn TableSource>, notify: Arc<dyn Notifier>, kind: SourceKind) -> Document {
    let name = src.info().name;
    let opened = Opened {
        sheets: vec![(
            SheetMeta {
                name,
                hidden: false,
                very_hidden: false,
            },
            src,
        )],
        styles: Arc::default(),
        props: WorkbookProps::default(),
        names: Vec::new(),
        tables: Vec::new(),
        dropped: Vec::new(),
        kind,
        keep: None,
        xlsx: None,
    };
    Document::build(Arc::new(MockBackend::default()), notify, opened, (0, 0))
}

fn general(n: f64) -> String {
    plain_text(&Value::Number(n))
}

impl Backend for MockBackend {
    fn parse_entry(&self, input: &str, _sys: DateSystem) -> Entry {
        if let Some(f) = input.strip_prefix('=') {
            return Entry::Formula(f.to_string());
        }
        if let Some(t) = input.strip_prefix('\'') {
            return Entry::Text(t.to_string());
        }
        if input.eq_ignore_ascii_case("true") {
            return Entry::Bool(true);
        }
        if input.eq_ignore_ascii_case("false") {
            return Entry::Bool(false);
        }
        if let Some(e) = ErrorKind::parse(input) {
            return Entry::Error(e);
        }
        if let Some(p) = input.strip_suffix('%') {
            if let Some(n) = vg_query::parse_num(p) {
                return Entry::Number(n / 100.0, Some("0%".into()));
            }
        }
        match vg_query::parse_num(input) {
            Some(n) => Entry::Number(n, None),
            None => Entry::Text(input.to_string()),
        }
    }
    fn check_format(&self, code: &str) -> std::result::Result<(), String> {
        if code.is_empty() || code.matches('[').count() != code.matches(']').count() {
            Err(format!("invalid number format: {code}"))
        } else {
            Ok(())
        }
    }
    fn format(&self, v: &Value, code: &str, _sys: DateSystem) -> Formatted {
        match v {
            Value::Number(n) => Formatted {
                text: match code {
                    "0.00" => format!("{n:.2}"),
                    "0%" => format!("{}%", general((n * 100.0).round())),
                    "0" => format!("{}", n.round()),
                    _ => general(*n),
                },
                right_align: true,
                ..Formatted::default()
            },
            other => Formatted {
                text: plain_text(other),
                ..Formatted::default()
            },
        }
    }
    fn builtin_code(&self, id: u32) -> Option<&'static str> {
        match id {
            0 => Some("General"),
            1 => Some("0"),
            2 => Some("0.00"),
            9 => Some("0%"),
            14 => Some("m/d/yyyy"),
            _ => None,
        }
    }
    fn shift_formula(
        &self,
        f: &str,
        d_row: i64,
        d_col: i64,
    ) -> std::result::Result<String, String> {
        shift(f, d_row, d_col)
    }
    fn new_formulas(&self, _props: &WorkbookProps) -> Box<dyn Formulas> {
        Box::<MockFormulas>::default()
    }
    fn open(
        &self,
        path: &Path,
        _notify: Arc<dyn Notifier>,
    ) -> std::result::Result<Opened, DocError> {
        let bytes = std::fs::read(path).map_err(CoreError::Io)?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if ext == "xlsx" {
            return open_mock_xlsx(&text);
        }
        if !matches!(ext.as_str(), "csv" | "tsv" | "txt") {
            return Err(DocError::Unsupported(format!(
                "{}: unknown file type",
                path.display()
            )));
        }
        let bom = text.starts_with('\u{feff}');
        let body = text.trim_start_matches('\u{feff}');
        let delimiter = if ext == "tsv" || body.lines().next().is_some_and(|l| l.contains('\t')) {
            b'\t'
        } else {
            b','
        };
        let mut lines = body.lines();
        let header: Vec<String> = lines
            .next()
            .map(|l| l.split(delimiter as char).map(str::to_string).collect())
            .unwrap_or_default();
        let rows: Vec<Vec<Value>> = lines
            .map(|l| {
                l.split(delimiter as char)
                    .map(|c| {
                        if c.is_empty() {
                            Value::Empty
                        } else {
                            Value::Text(c.into())
                        }
                    })
                    .collect()
            })
            .collect();
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Sheet1")
            .to_string();
        Ok(Opened {
            sheets: vec![(
                SheetMeta {
                    name,
                    hidden: false,
                    very_hidden: false,
                },
                Arc::new(MemTable::from_rows(Some(header), rows)) as Arc<dyn TableSource>,
            )],
            styles: Arc::default(),
            props: WorkbookProps::default(),
            names: Vec::new(),
            tables: Vec::new(),
            dropped: Vec::new(),
            kind: SourceKind::Csv {
                delimiter,
                bom,
                eol: Eol::Lf,
            },
            keep: None,
            xlsx: None,
        })
    }
    fn write_csv(
        &self,
        feed: &dyn SheetFeed,
        out: &Path,
        delimiter: u8,
        bom: bool,
        _eol: Eol,
        cancel: &Cancel,
        progress: &dyn Fn(f32),
    ) -> Result<()> {
        let d = delimiter as char;
        let mut s = String::new();
        if bom {
            s.push('\u{feff}');
        }
        let header = feed
            .header()
            .unwrap_or_else(|| (0..feed.cols()).map(vg_core::col_name).collect());
        s.push_str(&header.join(&d.to_string()));
        s.push('\n');
        let rows = feed.rows().max(1);
        feed.for_each_row(cancel, &mut |r, cells| {
            let line: Vec<String> = cells
                .iter()
                .map(|c| plain_text(&c.value.to_value()))
                .collect();
            s.push_str(&line.join(&d.to_string()));
            s.push('\n');
            progress((r + 1) as f32 / rows as f32);
        })?;
        atomic_write(out, s.as_bytes())
    }
    fn write_xlsx(
        &self,
        out: &Path,
        book: &XlsxWrite<'_>,
        cancel: &Cancel,
        _progress: &dyn Fn(f32),
    ) -> Result<()> {
        let mut s = String::from("VGMOCKXLSX\n");
        for feed in book.sheets {
            if feed.rows() > vg_core::MAX_ROWS_XLSX && !book.split {
                return Err(CoreError::Unsupported("too many rows".into()));
            }
            s.push_str(&format!("#sheet {}\n", feed.name()));
            feed.for_each_row(cancel, &mut |_, cells| {
                let line: Vec<String> = cells.iter().map(encode_cell).collect();
                s.push_str(&line.join("\t"));
                s.push('\n');
            })?;
        }
        atomic_write(out, s.as_bytes())
    }
    fn replace_file(&self, staged: &Path, target: &Path) -> std::io::Result<()> {
        if self
            .replace_fails
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "file is locked",
            ));
        }
        std::fs::rename(staged, target)
    }
    fn release_before_replace(&self) -> bool {
        cfg!(windows)
            || self
                .release_first
                .load(std::sync::atomic::Ordering::Relaxed)
    }
}

fn atomic_write(out: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = out.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::File::create(&tmp)?.write_all(bytes)?;
    std::fs::rename(&tmp, out)?;
    Ok(())
}

fn encode_value(v: &Value) -> String {
    match v {
        Value::Empty => String::new(),
        Value::Number(n) => format!("n:{n}"),
        Value::Text(t) => format!("t:{t}"),
        Value::Bool(b) => format!("b:{b}"),
        Value::Error(e) => format!("e:{}", e.as_str()),
        Value::Array(_) => "e:#VALUE!".into(),
    }
}

fn encode_cell(c: &OutCell<'_>) -> String {
    let v = encode_value(&c.value.to_value());
    match &c.formula {
        Some(f) => format!("f:{f}|{v}"),
        None => v,
    }
}

fn decode_value(s: &str) -> Value {
    let s = s.rsplit_once('|').map_or(s, |(_, v)| v);
    match s.split_once(':') {
        Some(("n", x)) => x.parse().map(Value::Number).unwrap_or(Value::Empty),
        Some(("t", x)) => Value::Text(x.into()),
        Some(("b", x)) => Value::Bool(x == "true"),
        Some(("e", x)) => ErrorKind::parse(x).map_or(Value::Empty, Value::Error),
        _ => Value::Empty,
    }
}

fn open_mock_xlsx(text: &str) -> std::result::Result<Opened, DocError> {
    let mut lines = text.lines();
    if lines.next() != Some("VGMOCKXLSX") {
        return Err(DocError::Parse("not a mock xlsx file".into()));
    }
    type MockSheet = (String, Vec<Vec<Value>>, FxHashMap<(u64, u32), String>);
    let mut sheets: Vec<MockSheet> = Vec::new();
    for l in lines {
        if let Some(name) = l.strip_prefix("#sheet ") {
            sheets.push((name.to_string(), Vec::new(), FxHashMap::default()));
        } else if let Some(last) = sheets.last_mut() {
            let r = last.1.len() as u64;
            for (c, cell) in l.split('\t').enumerate() {
                if let Some(f) = cell.strip_prefix("f:").and_then(|x| x.rsplit_once('|')) {
                    last.2.insert((r, c as u32), f.0.to_string());
                }
            }
            last.1.push(l.split('\t').map(decode_value).collect());
        }
    }
    Ok(Opened {
        sheets: sheets
            .into_iter()
            .map(|(name, rows, formulas)| {
                (
                    SheetMeta {
                        name,
                        hidden: false,
                        very_hidden: false,
                    },
                    Arc::new(FormulaTable {
                        table: MemTable::from_rows(None, rows),
                        formulas,
                    }) as Arc<dyn TableSource>,
                )
            })
            .collect(),
        styles: Arc::new(StyleSheet::default()),
        props: WorkbookProps::default(),
        names: Vec::new(),
        tables: Vec::new(),
        dropped: vec!["charts".into()],
        kind: SourceKind::Xlsx,
        keep: None,
        xlsx: None,
    })
}

/// A `MemTable` that also stores formula texts (stands in for an XLSX sheet).
pub struct FormulaTable {
    pub table: MemTable,
    /// (row, col) -> formula text without '='.
    pub formulas: FxHashMap<(u64, u32), String>,
}

impl TableSource for FormulaTable {
    fn info(&self) -> vg_core::TableInfo {
        self.table.info()
    }
    fn header(&self, col: u32) -> std::borrow::Cow<'_, str> {
        self.table.header(col)
    }
    fn read(
        &self,
        rows: std::ops::Range<u64>,
        cols: std::ops::Range<u32>,
        f: &mut dyn FnMut(u64, &[vg_core::Raw<'_>]),
    ) -> Result<()> {
        self.table.read(rows, cols, f)
    }
    fn scan_col(
        &self,
        col: u32,
        rows: std::ops::Range<u64>,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &vg_core::Raw<'_>),
    ) -> Result<()> {
        self.table.scan_col(col, rows, cancel, f)
    }
    fn formula(&self, row: u64, col: u32) -> Option<std::borrow::Cow<'_, str>> {
        self.formulas
            .get(&(row, col))
            .map(|f| std::borrow::Cow::Borrowed(f.as_str()))
    }
}

/// Shifts relative A1 references (`$` parts stay).
pub fn shift(f: &str, d_row: i64, d_col: i64) -> std::result::Result<String, String> {
    let b = f.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let prev_alnum = start > 0 && (b[start - 1].is_ascii_alphanumeric());
        let mut j = i;
        let col_abs = j < b.len() && b[j] == b'$';
        if col_abs {
            j += 1;
        }
        let l0 = j;
        while j < b.len() && b[j].is_ascii_uppercase() {
            j += 1;
        }
        let l1 = j;
        let row_abs = j < b.len() && b[j] == b'$';
        if row_abs {
            j += 1;
        }
        let d0 = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if !prev_alnum && l1 > l0 && j > d0 && (j == b.len() || !b[j].is_ascii_alphanumeric()) {
            let col = vg_core::parse_col_name(&f[l0..l1]).ok_or("bad column")? as i64;
            let row: i64 = f[d0..j].parse::<i64>().map_err(|e| e.to_string())? - 1;
            let col = if col_abs { col } else { col + d_col };
            let row = if row_abs { row } else { row + d_row };
            if col < 0 || row < 0 {
                out.push_str("#REF!");
            } else {
                if col_abs {
                    out.push('$');
                }
                out.push_str(&vg_core::col_name(col as u32));
                if row_abs {
                    out.push('$');
                }
                out.push_str(&(row + 1).to_string());
            }
            i = j;
        } else {
            let ch = f[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

/// Nesting limit of the mock evaluator (no memoisation: mutually recursive SUM ranges cost
/// exponential time in it, so keep it small; deeper chains give #CALC!).
const MOCK_MAX_DEPTH: u32 = 8;

/// Tiny formula engine for tests: `+`, `*`, numbers, A1 refs and `SUM(range)`.
#[derive(Default)]
pub struct MockFormulas {
    cells: FxHashMap<(SheetId, CellRef), String>,
    blocks: Vec<(SheetId, CellRange, String)>,
    values: FxHashMap<(SheetId, CellRef), Value>,
    changed: Vec<(SheetId, CellRange)>,
    dirty: bool,
}

fn validate(src: &str) -> std::result::Result<(), String> {
    let mut depth = 0i32;
    for ch in src.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            c if c.is_ascii_alphanumeric() || "$.:+*#!/".contains(c) => {}
            c => return Err(format!("unexpected '{c}'")),
        }
        if depth < 0 {
            return Err("unbalanced parentheses".into());
        }
    }
    if depth != 0 || src.is_empty() || src.ends_with(['+', '*']) {
        return Err("incomplete formula".into());
    }
    Ok(())
}

fn num(v: &Value) -> std::result::Result<f64, ErrorKind> {
    match v {
        Value::Empty => Ok(0.0),
        Value::Number(n) => Ok(*n),
        Value::Bool(b) => Ok(*b as u8 as f64),
        Value::Text(t) => vg_query::parse_num(t).ok_or(ErrorKind::Value),
        Value::Error(e) => Err(*e),
        Value::Array(_) => Err(ErrorKind::Value),
    }
}

impl MockFormulas {
    fn formula_at(&self, s: SheetId, at: CellRef) -> Option<String> {
        if let Some(f) = self.cells.get(&(s, at)) {
            return Some(f.clone());
        }
        let (_, r, f) = self
            .blocks
            .iter()
            .rev()
            .find(|(bs, r, _)| *bs == s && r.contains(at))?;
        shift(f, at.row as i64 - r.r0 as i64, at.col as i64 - r.c0 as i64).ok()
    }

    fn eval_cell(&self, p: &dyn CellProvider, s: SheetId, at: CellRef, depth: u32) -> Value {
        match self.formula_at(s, at) {
            Some(f) if depth < MOCK_MAX_DEPTH => self.eval(p, s, &f, depth + 1),
            Some(_) => Value::Error(ErrorKind::Calc),
            None => p.value(s, at),
        }
    }

    fn eval(&self, p: &dyn CellProvider, s: SheetId, f: &str, depth: u32) -> Value {
        let mut total = 0.0;
        for term in f.split('+') {
            let mut prod = 1.0;
            for factor in term.split('*') {
                if factor.starts_with('#') {
                    return Value::Error(ErrorKind::parse(factor).unwrap_or(ErrorKind::Ref));
                }
                let x = if let Some(inner) = factor
                    .strip_prefix("SUM(")
                    .and_then(|x| x.strip_suffix(')'))
                {
                    if inner.starts_with('#') {
                        return Value::Error(ErrorKind::Ref);
                    }
                    let (s, inner) = match inner.split_once('!') {
                        Some((name, rest)) => match p.sheet_id(name) {
                            Some(id) => (id, rest),
                            None => return Value::Error(ErrorKind::Ref),
                        },
                        None => (s, inner),
                    };
                    let Some((a, b)) = inner.split_once(':') else {
                        return Value::Error(ErrorKind::Value);
                    };
                    let (Some(a), Some(b)) = (parse_a1(a), parse_a1(b)) else {
                        return Value::Error(ErrorKind::Ref);
                    };
                    let range = CellRange::new(a, b);
                    let mut sum = 0.0;
                    let mut err = None;
                    let _ = p.scan(s, range, &Cancel::new(), &mut |at, v| {
                        let v = match self.formula_at(s, at) {
                            Some(_) => self.eval_cell(p, s, at, depth),
                            None => v.clone(),
                        };
                        match v {
                            Value::Number(n) => sum += n,
                            Value::Error(e) => err = Some(e),
                            _ => {}
                        }
                        true
                    });
                    if let Some(e) = err {
                        return Value::Error(e);
                    }
                    sum
                } else if let Some((name, cell)) = factor.split_once('!') {
                    let (Some(id), Some(at)) = (p.sheet_id(name), parse_a1(cell)) else {
                        return Value::Error(ErrorKind::Ref);
                    };
                    match num(&self.eval_cell(p, id, at, depth)) {
                        Ok(x) => x,
                        Err(e) => return Value::Error(e),
                    }
                } else if let Some(at) = parse_a1(factor) {
                    match num(&self.eval_cell(p, s, at, depth)) {
                        Ok(x) => x,
                        Err(e) => return Value::Error(e),
                    }
                } else {
                    match factor.parse::<f64>() {
                        Ok(x) => x,
                        Err(_) => return Value::Error(ErrorKind::Name),
                    }
                };
                prod *= x;
            }
            total += prod;
        }
        Value::Number(total)
    }
}

impl Formulas for MockFormulas {
    fn set_formula(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
    ) -> std::result::Result<(), String> {
        validate(src)?;
        self.cells.insert((s, at), src.to_string());
        self.dirty = true;
        Ok(())
    }
    fn set_block(
        &mut self,
        s: SheetId,
        range: CellRange,
        anchor: &str,
    ) -> std::result::Result<(), String> {
        validate(anchor)?;
        self.blocks.push((s, range, anchor.to_string()));
        self.dirty = true;
        Ok(())
    }
    fn clear(&mut self, s: SheetId, range: CellRange) {
        self.cells
            .retain(|(cs, at), _| !(*cs == s && range.contains(*at)));
        self.values
            .retain(|(cs, at), _| !(*cs == s && range.contains(*at)));
        self.blocks.retain(|(bs, r, _)| {
            !(*bs == s
                && range.contains(CellRef {
                    row: r.r0,
                    col: r.c0,
                })
                && {
                    range.contains(CellRef {
                        row: r.r1,
                        col: r.c1,
                    })
                })
        });
        self.dirty = true;
    }
    fn mark_changed(&mut self, _s: SheetId, _at: CellRef) {
        self.dirty = true;
    }
    fn recalc(&mut self, p: &dyn CellProvider, _budget: Duration, _cancel: &Cancel) -> bool {
        if !self.dirty {
            return true;
        }
        self.dirty = false;
        let keys: Vec<(SheetId, CellRef)> = self.cells.keys().copied().collect();
        for (s, at) in keys {
            let v = self.eval_cell(p, s, at, 0);
            if self.values.get(&(s, at)) != Some(&v) {
                self.values.insert((s, at), v);
                self.changed.push((s, CellRange::new(at, at)));
            }
        }
        for (s, r, _) in &self.blocks {
            self.changed.push((*s, *r));
        }
        true
    }
    fn value(&self, s: SheetId, at: CellRef) -> Option<Value> {
        self.values.get(&(s, at)).cloned()
    }
    fn ensure(&mut self, p: &dyn CellProvider, s: SheetId, at: CellRef) -> Value {
        let v = self.eval_cell(p, s, at, 0);
        if self.cells.contains_key(&(s, at)) {
            self.values.insert((s, at), v.clone());
        }
        v
    }
    fn formula_text(&self, s: SheetId, at: CellRef) -> Option<String> {
        self.formula_at(s, at)
    }
    fn drain_changed(&mut self) -> Vec<(SheetId, CellRange)> {
        std::mem::take(&mut self.changed)
    }
}

/// Replaces the merged ranges of a sheet (no undo step, no cell clearing): benches and budget
/// tests build sheets with very many merges this way.
pub fn set_merges(doc: &Document, sheet: vg_core::SheetId, merges: Vec<vg_core::CellRange>) {
    use std::sync::Arc;
    if let Some(sh) = doc.shared.sheet(sheet) {
        if let Ok(mut st) = sh.state.write() {
            st.update_overlay(|o| {
                Arc::make_mut(&mut o.style).merges =
                    Some(Arc::new(crate::overlay::MergeSet::new(merges)));
            });
        }
        doc.shared.invalidate(sheet);
    }
}
