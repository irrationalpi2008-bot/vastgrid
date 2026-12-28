//! Interop corpus generator: writes a set of XLSX files through vastgrid's real save path
//! (`Document::save`, or the streaming writer where a case is about the writer itself) plus a
//! `manifest.json` describing what every file must contain. `scripts/interop/run.py` feeds the
//! files to openpyxl and LibreOffice and checks them against the manifest.
//!
//! Usage: `cargo run -p vg-doc --example interop_corpus -- <out-dir> [--no-big]`
//!
//! Expected values are written by hand from Excel's semantics (not read back from vastgrid), so
//! the manifest is an independent oracle for both vastgrid's calculation and its file output.
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellRange, ChartKind, Col, DateSystem, DefinedName, ErrorKind, ListColumn, ListObject,
    MemTable, NoopNotifier, SheetFeed, SheetId, StyleSheet, Value,
};
use vg_doc::{DocEvent, Document, JobResult, SaveFormat, SaveScope};
use vg_xlsx::{TableFeed, WriteBook, WriteOptions};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

// ------------------------------------------------------------------ manifest model

/// Expected value of a cell.
#[derive(Clone, Debug)]
enum V {
    N(f64),
    S(String),
    B(bool),
    E(&'static str),
}

/// One expected cell.
#[derive(Clone, Debug)]
struct Ex {
    sheet: String,
    addr: String,
    v: V,
    /// Expected formula (file dialect, no '='); None = not checked / not a formula.
    f: Option<String>,
    /// The cell must be a formula (even when `f` is None).
    is_formula: bool,
    /// Expected number format (openpyxl `number_format`).
    fmt: Option<String>,
    /// The cell must be recognised as a date by openpyxl.
    date: bool,
    /// Compare LibreOffice's recalculated value with `v` (false: LibreOffice lacks the function).
    lo: bool,
}

impl Ex {
    fn new(sheet: &str, addr: &str, v: V) -> Ex {
        Ex {
            sheet: sheet.into(),
            addr: addr.into(),
            v,
            f: None,
            is_formula: false,
            fmt: None,
            date: false,
            lo: true,
        }
    }
    fn formula(mut self, f: &str) -> Ex {
        self.f = Some(f.into());
        self.is_formula = true;
        self
    }
    fn any_formula(mut self) -> Ex {
        self.is_formula = true;
        self
    }
    fn fmt(mut self, f: &str) -> Ex {
        self.fmt = Some(f.into());
        self
    }
    fn date(mut self) -> Ex {
        self.date = true;
        self
    }
    fn no_lo(mut self) -> Ex {
        self.lo = false;
        self
    }
}

#[derive(Default)]
struct Case {
    file: String,
    sheets: Vec<String>,
    cells: Vec<Ex>,
    tables: Vec<(String, String, String)>,
    names: Vec<(String, Option<String>, String)>,
    comments: Vec<(String, String, String)>,
    cond_formats: Vec<(String, String)>,
    /// Extended (x14) conditional-format rules: (sheet, sqref, rule type, formulas).
    ext_formats: Vec<(String, String, String, Vec<String>)>,
    /// Data validations: (sheet, extended (x14), sqref, formulas).
    validations: Vec<(String, bool, String, Vec<String>)>,
    /// Charts per sheet in drawing order: (sheet, openpyxl tag such as `barChart`, the value
    /// formula of each series).
    charts: Vec<(String, String, Vec<String>)>,
    /// Pivot tables per sheet: (sheet, location ref, source ref).
    pivots: Vec<(String, String, String)>,
    /// Too big for openpyxl's normal mode and LibreOffice by default.
    big: bool,
    /// Cells whose value must be present but that LibreOffice must not be asked about
    /// (kept for documentation in the manifest).
    note: String,
    /// Skip the LibreOffice recalculation comparison (the file is still converted).
    lo_values: bool,
}

fn jstr(s: &str) -> String {
    let mut o = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                o.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn jv(v: &V) -> String {
    match v {
        V::N(n) => format!("{{\"t\":\"n\",\"v\":{n:?}}}"),
        V::S(s) => format!("{{\"t\":\"s\",\"v\":{}}}", jstr(s)),
        V::B(b) => format!("{{\"t\":\"b\",\"v\":{b}}}"),
        V::E(e) => format!("{{\"t\":\"e\",\"v\":{}}}", jstr(e)),
    }
}

fn opt(s: &Option<String>) -> String {
    s.as_deref().map_or("null".into(), jstr)
}

impl Case {
    fn json(&self) -> String {
        let cells: Vec<String> = self
            .cells
            .iter()
            .map(|c| {
                format!(
                    "{{\"sheet\":{},\"ref\":{},\"exp\":{},\"formula\":{},\"is_formula\":{},\"fmt\":{},\"date\":{},\"lo\":{}}}",
                    jstr(&c.sheet),
                    jstr(&c.addr),
                    jv(&c.v),
                    opt(&c.f),
                    c.is_formula,
                    opt(&c.fmt),
                    c.date,
                    // LibreOffice shows serials below 61 a day off (Excel's 1900 leap-year bug).
                    c.lo && !(c.date && matches!(c.v, V::N(x) if x < 61.0))
                )
            })
            .collect();
        let sheets: Vec<String> = self.sheets.iter().map(|s| jstr(s)).collect();
        let tables: Vec<String> = self
            .tables
            .iter()
            .map(|(n, s, r)| {
                format!(
                    "{{\"name\":{},\"sheet\":{},\"ref\":{}}}",
                    jstr(n),
                    jstr(s),
                    jstr(r)
                )
            })
            .collect();
        let names: Vec<String> = self
            .names
            .iter()
            .map(|(n, s, r)| {
                format!(
                    "{{\"name\":{},\"sheet\":{},\"refers_to\":{}}}",
                    jstr(n),
                    opt(s),
                    jstr(r)
                )
            })
            .collect();
        let comments: Vec<String> = self
            .comments
            .iter()
            .map(|(s, a, t)| {
                format!(
                    "{{\"sheet\":{},\"ref\":{},\"text\":{}}}",
                    jstr(s),
                    jstr(a),
                    jstr(t)
                )
            })
            .collect();
        let cfs: Vec<String> = self
            .cond_formats
            .iter()
            .map(|(s, r)| format!("{{\"sheet\":{},\"sqref\":{}}}", jstr(s), jstr(r)))
            .collect();
        let list = |v: &[String]| v.iter().map(|f| jstr(f)).collect::<Vec<_>>().join(",");
        let ext: Vec<String> = self
            .ext_formats
            .iter()
            .map(|(s, r, t, f)| {
                format!(
                    "{{\"sheet\":{},\"sqref\":{},\"type\":{},\"formulas\":[{}]}}",
                    jstr(s),
                    jstr(r),
                    jstr(t),
                    list(f)
                )
            })
            .collect();
        let dvs: Vec<String> = self
            .validations
            .iter()
            .map(|(s, x, r, f)| {
                format!(
                    "{{\"sheet\":{},\"ext\":{x},\"sqref\":{},\"formulas\":[{}]}}",
                    jstr(s),
                    jstr(r),
                    list(f)
                )
            })
            .collect();
        let charts: Vec<String> = self
            .charts
            .iter()
            .map(|(s, t, v)| {
                let vals: Vec<String> = v.iter().map(|f| jstr(f)).collect();
                format!(
                    "{{\"sheet\":{},\"type\":{},\"vals\":[{}]}}",
                    jstr(s),
                    jstr(t),
                    vals.join(",")
                )
            })
            .collect();
        let pivots: Vec<String> = self
            .pivots
            .iter()
            .map(|(s, l, r)| {
                format!(
                    "{{\"sheet\":{},\"location\":{},\"source\":{}}}",
                    jstr(s),
                    jstr(l),
                    jstr(r)
                )
            })
            .collect();
        format!(
            "{{\"file\":{},\"big\":{},\"lo_values\":{},\"note\":{},\"sheets\":[{}],\"cells\":[\n{}\n],\"tables\":[{}],\"names\":[{}],\"comments\":[{}],\"cond_formats\":[{}],\"ext_formats\":[{}],\"validations\":[{}],\"charts\":[{}],\"pivots\":[{}]}}",
            jstr(&self.file),
            self.big,
            self.lo_values,
            jstr(&self.note),
            sheets.join(","),
            cells.join(",\n"),
            tables.join(","),
            names.join(","),
            comments.join(","),
            cfs.join(","),
            ext.join(","),
            dvs.join(","),
            charts.join(","),
            pivots.join(",")
        )
    }
}

// ------------------------------------------------------------------ helpers

fn col_letters(mut c: u32) -> String {
    let mut s = Vec::new();
    loop {
        s.push(b'A' + (c % 26) as u8);
        if c < 26 {
            break;
        }
        c = c / 26 - 1;
    }
    s.reverse();
    String::from_utf8(s).unwrap_or_default()
}

fn addr_of(row: u64, col: Col) -> String {
    format!("{}{}", col_letters(col), row + 1)
}

/// "B12" -> (11, 1).
fn parse_addr(a: &str) -> (u64, Col) {
    let letters: String = a.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    let digits = &a[letters.len()..];
    let col = letters.bytes().fold(0u32, |acc, b| {
        acc * 26 + (b.to_ascii_uppercase() - b'A' + 1) as u32
    }) - 1;
    (digits.parse::<u64>().unwrap_or(1) - 1, col)
}

fn wait_for(doc: &mut Document, what: &str, mut cond: impl FnMut(&Document) -> bool) {
    let start = Instant::now();
    loop {
        doc.poll();
        if !doc.is_recalculating() && cond(doc) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn open_ready(path: &Path) -> Document {
    let mut doc = Document::open(path, Arc::new(NoopNotifier)).expect("open source");
    let n = doc.sheets().len() as u32;
    for s in 0..n {
        let g = doc.grid(SheetId(s));
        let start = Instant::now();
        while !g.shape().rows_exact {
            assert!(start.elapsed() < Duration::from_secs(120), "load timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    wait_for(&mut doc, "formulas registered", |d| {
        d.source_formulas_ready()
    });
    doc
}

fn save_doc(doc: &mut Document, out: &Path) {
    save_as(doc, out, SaveScope::WholeSheet);
}

fn save_as(doc: &mut Document, out: &Path, scope: SaveScope) {
    wait_for(doc, "recalculated", |_| true);
    let id = doc.save(out, SaveFormat::Xlsx, scope);
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    assert!(
                        matches!(result, JobResult::Saved(_)),
                        "save failed: {result:?}"
                    );
                    return;
                }
            }
        }
        assert!(start.elapsed() < Duration::from_secs(300), "save timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn set(doc: &mut Document, sheet: u32, addr: &str, input: &str) {
    let (r, c) = parse_addr(addr);
    doc.set_cell(SheetId(sheet), r, c, input)
        .unwrap_or_else(|e| panic!("set {addr} = {input:?}: {e:?}"));
}

fn numfmt(doc: &mut Document, sheet: u32, addr: &str, code: &str) {
    let (r, c) = parse_addr(addr);
    doc.set_numfmt(
        SheetId(sheet),
        CellRange {
            r0: r,
            c0: c,
            r1: r,
            c1: c,
        },
        code,
    )
    .unwrap_or_else(|e| panic!("numfmt {addr} {code:?}: {e:?}"));
}

/// Writes a source workbook with the streaming writer from in-memory sheets.
fn write_source(
    path: &Path,
    sheets: Vec<(&str, Vec<Vec<Value>>)>,
    names: &[DefinedName],
    tables: &[ListObject],
) {
    let mems: Vec<(String, MemTable)> = sheets
        .into_iter()
        .map(|(n, rows)| (n.to_string(), MemTable::from_rows(None, rows)))
        .collect();
    let feeds: Vec<TableFeed<'_>> = mems
        .iter()
        .map(|(n, t)| TableFeed::new(t, n.clone()))
        .collect();
    let refs: Vec<&dyn SheetFeed> = feeds.iter().map(|f| f as &dyn SheetFeed).collect();
    let styles = StyleSheet::default();
    vg_xlsx::write_workbook(
        path,
        &WriteBook {
            sheets: &refs,
            styles: &styles,
            names,
            tables,
            keep: None,
        },
        &WriteOptions {
            full_calc_on_load: false,
            date_system: DateSystem::Y1900,
            split_over_limit: false,
            max_rows: vg_core::MAX_ROWS_XLSX,
            active: None,
        },
        &Cancel::new(),
        &|_| {},
    )
    .expect("write source");
}

/// Hand-written package: (sheet name, sheet xml, optional extra rels xml) + extra parts +
/// extra content types. Wrapped in the minimal workbook, styles and rels.
fn raw_xlsx(
    path: &Path,
    sheets: &[(&str, String, Option<String>)],
    parts: &[(&str, String)],
    ct: &str,
) {
    let mut sheets_xml = String::new();
    let mut wb_rels = String::new();
    let mut overrides = String::new();
    for (i, (name, _, _)) in sheets.iter().enumerate() {
        let n = i + 1;
        sheets_xml.push_str(&format!(
            "<sheet name=\"{name}\" sheetId=\"{n}\" r:id=\"rId{n}\"/>"
        ));
        wb_rels.push_str(&format!("<Relationship Id=\"rId{n}\" Type=\"{NS_R}/worksheet\" Target=\"worksheets/sheet{n}.xml\"/>"));
        overrides.push_str(&format!("<Override PartName=\"/xl/worksheets/sheet{n}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"));
    }
    let sid = sheets.len() + 1;
    wb_rels.push_str(&format!(
        "<Relationship Id=\"rId{sid}\" Type=\"{NS_R}/styles\" Target=\"styles.xml\"/>"
    ));
    let wb = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><workbook xmlns=\"{NS}\" xmlns:r=\"{NS_R}\"><sheets>{sheets_xml}</sheets></workbook>"
    );
    let styles = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><styleSheet xmlns=\"{NS}\"><fonts count=\"1\"><font><sz val=\"11\"/><name val=\"Calibri\"/></font></fonts><fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills><borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs><cellXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/></cellXfs><dxfs count=\"1\"><dxf><font><b/></font></dxf></dxfs></styleSheet>"
    );
    let content_types = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Default Extension=\"vml\" ContentType=\"application/vnd.openxmlformats-officedocument.vmlDrawing\"/><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>{overrides}{ct}</Types>"
    );
    let root = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"{NS_R}/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>"
    );
    let wbr = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{wb_rels}</Relationships>"
    );
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).expect("create raw xlsx"));
    let mut put = |name: String, data: &str| {
        z.start_file(name, zip::write::SimpleFileOptions::default())
            .expect("zip entry");
        z.write_all(data.as_bytes()).expect("zip write");
    };
    put("[Content_Types].xml".into(), &content_types);
    put("_rels/.rels".into(), &root);
    put("xl/workbook.xml".into(), &wb);
    put("xl/_rels/workbook.xml.rels".into(), &wbr);
    put("xl/styles.xml".into(), &styles);
    for (i, (_, xml, rels)) in sheets.iter().enumerate() {
        put(format!("xl/worksheets/sheet{}.xml", i + 1), xml);
        if let Some(r) = rels {
            put(format!("xl/worksheets/_rels/sheet{}.xml.rels", i + 1), r);
        }
    }
    for (n, d) in parts {
        put((*n).to_string(), d);
    }
    z.finish().expect("zip finish");
}

fn nums(rows: &[&[f64]]) -> Vec<Vec<Value>> {
    rows.iter()
        .map(|r| r.iter().map(|&n| Value::Number(n)).collect())
        .collect()
}

fn text(s: &str) -> Value {
    Value::Text(Arc::from(s))
}

fn n(sheet: &str, addr: &str, v: f64) -> Ex {
    Ex::new(sheet, addr, V::N(v))
}
fn s(sheet: &str, addr: &str, v: &str) -> Ex {
    Ex::new(sheet, addr, V::S(v.into()))
}

fn case(file: &str, sheets: &[&str]) -> Case {
    Case {
        file: file.into(),
        sheets: sheets.iter().map(|s| s.to_string()).collect(),
        lo_values: true,
        ..Default::default()
    }
}

// ------------------------------------------------------------------ cases

/// Numbers, strings, booleans and errors, loaded from a streamed source and re-saved.
fn scalars(dir: &Path) -> Case {
    let src = dir.join("_src_scalars.xlsx");
    let errs = [
        ("#NULL!", ErrorKind::Null),
        ("#DIV/0!", ErrorKind::Div0),
        ("#VALUE!", ErrorKind::Value),
        ("#REF!", ErrorKind::Ref),
        ("#NAME?", ErrorKind::Name),
        ("#NUM!", ErrorKind::Num),
        ("#N/A", ErrorKind::NA),
    ];
    let numbers = [
        0.0,
        1.0,
        -1.0,
        0.5,
        -1.5,
        0.1 + 0.2,
        1e300,
        1e-300,
        123456789012345.0,
        1234567890123456789.0,
        std::f64::consts::PI,
        -0.0001234,
        2147483648.0,
        4294967296.0,
    ];
    let mut rows: Vec<Vec<Value>> = Vec::new();
    for x in numbers {
        rows.push(vec![Value::Number(x)]);
    }
    rows.push(vec![Value::Bool(true)]);
    rows.push(vec![Value::Bool(false)]);
    for (_, e) in errs {
        rows.push(vec![Value::Error(e)]);
    }
    rows.push(vec![text("plain")]);
    rows.push(vec![Value::Empty, text("after blank")]);
    write_source(&src, vec![("Scalars", rows)], &[], &[]);
    let mut doc = open_ready(&src);
    // One edit so the save is a real edit-and-save of the document.
    set(&mut doc, 0, "C1", "7");
    let mut c = case("scalars.xlsx", &["Scalars"]);
    save_doc(&mut doc, &dir.join(&c.file));
    let mut r = 0u64;
    for x in numbers {
        c.cells.push(n("Scalars", &addr_of(r, 0), x));
        r += 1;
    }
    c.cells.push(Ex::new("Scalars", &addr_of(r, 0), V::B(true)));
    r += 1;
    c.cells
        .push(Ex::new("Scalars", &addr_of(r, 0), V::B(false)));
    r += 1;
    for (e, _) in errs {
        let mut ex = Ex::new("Scalars", &addr_of(r, 0), V::E(e));
        // LibreOffice 26.2 (Ubuntu 26.04, the CI runner) imports a literal `#REF!` error cell
        // as `#NAME?`; 24.2 keeps it. The file is valid (the same `<c t="e"><v>#REF!</v>` that
        // Excel writes), so only the LibreOffice comparison skips it.
        if e == "#REF!" {
            ex = ex.no_lo();
        }
        c.cells.push(ex);
        r += 1;
    }
    c.cells.push(s("Scalars", &addr_of(r, 0), "plain"));
    r += 1;
    c.cells.push(s("Scalars", &addr_of(r, 1), "after blank"));
    c.cells.push(n("Scalars", "C1", 7.0));
    c
}

/// Strings that stress the shared string table and XML escaping.
fn strings(dir: &Path) -> Case {
    let src = dir.join("_src_strings.xlsx");
    let long: String = "x".repeat(32767);
    let samples: Vec<(&str, String)> = vec![
        ("ascii", "hello".into()),
        ("unicode", "héllo wörld — Ünïcödé".into()),
        ("cjk", "日本語のテキスト 中文 한국어".into()),
        ("emoji", "smile 😀 family 👨‍👩‍👧 flag 🇮🇳".into()),
        ("rtl", "שלום עולם مرحبا".into()),
        ("combining", "e\u{301} a\u{308}".into()),
        ("lead_space", "  leading".into()),
        ("trail_space", "trailing  ".into()),
        ("inner_spaces", "a   b".into()),
        ("only_spaces", "   ".into()),
        ("newline", "line1\nline2".into()),
        ("crlf", "a\r\nb".into()),
        ("tab", "a\tb".into()),
        ("xml_special", "<tag attr=\"v\"> & 'q' ]]> &amp;".into()),
        ("ctrl_01", "a\u{1}b".into()),
        ("ctrl_1f", "a\u{1f}b".into()),
        ("vt_ff", "a\u{b}b\u{c}c".into()),
        ("escape_lookalike", "_x0041_".into()),
        ("escape_lookalike2", "_x005F_".into()),
        ("nbsp", "a\u{a0}b".into()),
        ("zwj_bom", "a\u{200d}b\u{feff}c".into()),
        ("looks_numeric", "00123".into()),
        ("looks_formula", "=1+1".into()),
        ("looks_bool", "TRUE".into()),
        ("long_32767", long),
    ];
    let mut rows: Vec<Vec<Value>> = samples.iter().map(|(_, t)| vec![text(t)]).collect();
    // Duplicates exercise shared-string deduplication.
    rows.push(vec![text("hello")]);
    rows.push(vec![text("hello"), text("  leading")]);
    write_source(&src, vec![("Strings", rows)], &[], &[]);
    let mut doc = open_ready(&src);
    // Typed entries: text with a leading apostrophe stays text; unicode via the entry path.
    set(&mut doc, 0, "C1", "'00789");
    set(&mut doc, 0, "C2", "naïve café ☕");
    let mut c = case("strings.xlsx", &["Strings"]);
    save_doc(&mut doc, &dir.join(&c.file));
    for (i, (_, t)) in samples.iter().enumerate() {
        c.cells.push(s("Strings", &addr_of(i as u64, 0), t));
    }
    let k = samples.len() as u64;
    c.cells.push(s("Strings", &addr_of(k, 0), "hello"));
    c.cells.push(s("Strings", &addr_of(k + 1, 0), "hello"));
    c.cells.push(s("Strings", &addr_of(k + 1, 1), "  leading"));
    c.cells.push(s("Strings", "C1", "00789"));
    c.cells.push(s("Strings", "C2", "naïve café ☕"));
    c
}

/// Typed entries: dates, times, percentages, currency, plus explicit number formats.
fn dates_formats(dir: &Path) -> Case {
    let mut doc = Document::new_empty(Arc::new(NoopNotifier));
    let mut c = case("dates_formats.xlsx", &["Sheet1"]);
    let sh = "Sheet1";
    let entries: &[(&str, &str, f64, bool)] = &[
        ("A1", "2024-01-15", 45306.0, true),
        ("A2", "2024-02-29", 45351.0, true),
        ("A3", "1900-03-01", 61.0, true),
        ("A4", "12:30", 0.5208333333333334, true),
        ("A5", "2024-01-15 18:00", 45306.75, true),
        ("A6", "50%", 0.5, false),
        ("A7", "1.5E3", 1500.0, false),
        ("A8", "-0.25", -0.25, false),
        ("A9", "1,234.5", 1234.5, false),
    ];
    for (a, input, v, date) in entries {
        set(&mut doc, 0, a, input);
        let mut e = n(sh, a, *v);
        if *date {
            e = e.date();
        }
        c.cells.push(e);
    }
    // Explicit number formats on numeric cells.
    let fm: &[(&str, f64, &str)] = &[
        ("C1", 1234.5678, "0.00"),
        ("C2", 1234.5678, "#,##0"),
        ("C3", 0.256, "0.0%"),
        ("C4", 45306.0, "yyyy-mm-dd"),
        ("C5", 45306.0, "dd/mm/yyyy"),
        ("C6", 0.75, "h:mm:ss"),
        ("C7", 45306.75, "yyyy-mm-dd hh:mm"),
        ("C8", 1234.5, "\"$\"#,##0.00"),
        ("C9", -5.0, "[Red]0.00;[Blue]-0.00"),
        ("C10", 0.5, "# ?/?"),
        ("C11", 12345.0, "0.00E+00"),
        ("C12", 7.0, "000000"),
    ];
    for (a, v, code) in fm {
        set(&mut doc, 0, a, &format!("{v}"));
        numfmt(&mut doc, 0, a, code);
        let mut e = n(sh, a, *v).fmt(code);
        if code.contains('y') || code.contains('h') {
            e = e.date();
        }
        c.cells.push(e);
    }
    set(&mut doc, 0, "C13", "hello");
    numfmt(&mut doc, 0, "C13", "@");
    c.cells.push(s(sh, "C13", "hello").fmt("@"));
    // Formulas that return dates.
    set(&mut doc, 0, "E1", "=DATE(2024,2,29)");
    numfmt(&mut doc, 0, "E1", "yyyy-mm-dd");
    c.cells.push(
        n(sh, "E1", 45351.0)
            .formula("DATE(2024,2,29)")
            .fmt("yyyy-mm-dd")
            .date(),
    );
    set(&mut doc, 0, "E2", "=E1+1");
    c.cells.push(n(sh, "E2", 45352.0).formula("E1+1"));
    set(&mut doc, 0, "E3", "=TEXT(E1,\"yyyy-mm-dd\")");
    c.cells
        .push(s(sh, "E3", "2024-02-29").formula("TEXT(E1,\"yyyy-mm-dd\")"));
    save_doc(&mut doc, &dir.join(&c.file));
    c
}

/// Formulas computed by vastgrid and written with cached values.
fn formulas(dir: &Path) -> Case {
    let src = dir.join("_src_formulas.xlsx");
    write_source(
        &src,
        vec![("Data", nums(&[&[1.0], &[2.0], &[3.0], &[4.0], &[5.0]]))],
        &[],
        &[],
    );
    let mut doc = open_ready(&src);
    let mut c = case("formulas.xlsx", &["Data"]);
    let sh = "Data";
    let list: Vec<(&str, &str, V)> = vec![
        ("B1", "SUM(A1:A5)", V::N(15.0)),
        ("B2", "AVERAGE(A1:A5)", V::N(3.0)),
        ("B3", "IF(A1>0,\"pos\",\"neg\")", V::S("pos".into())),
        ("B4", "VLOOKUP(3,A1:B5,1,FALSE)", V::N(3.0)),
        ("B5", "CONCATENATE(\"a\",\"b\")", V::S("ab".into())),
        ("B6", "UPPER(\"héllo\")", V::S("HÉLLO".into())),
        ("B7", "LEN(\"日本語\")", V::N(3.0)),
        ("B8", "ROUND(2.675,2)", V::N(2.68)),
        ("B9", "1/0", V::E("#DIV/0!")),
        ("B10", "NA()", V::E("#N/A")),
        ("B11", "TRUE()", V::B(true)),
        ("B12", "DATE(2024,2,29)", V::N(45351.0)),
        ("B13", "EDATE(DATE(2024,1,31),1)", V::N(45351.0)),
        ("B14", "TEXT(1234.5,\"#,##0.00\")", V::S("1,234.50".into())),
        ("B15", "SUMPRODUCT(A1:A5,A1:A5)", V::N(55.0)),
        ("B16", "COUNTIF(A1:A5,\">2\")", V::N(3.0)),
        ("B17", "INDEX(A1:A5,MATCH(4,A1:A5,0))", V::N(4.0)),
        ("B18", "SUMIF(A1:A5,\">=2\",A1:A5)", V::N(14.0)),
        ("B19", "IFERROR(1/0,\"err\")", V::S("err".into())),
        ("B20", "MOD(-7,3)", V::N(2.0)),
        ("B21", "A1&\"-\"&A2", V::S("1-2".into())),
        ("B22", "A1=1", V::B(true)),
        ("B23", "\"a\"<\"B\"", V::B(true)),
        ("B24", "2^10", V::N(1024.0)),
        ("B25", "-2^2", V::N(4.0)),
        ("B26", "10%", V::N(0.1)),
        ("B27", "MAX(A1:A5)-MIN(A1:A5)", V::N(4.0)),
        ("B28", "ISNUMBER(A1)", V::B(true)),
        ("B29", "ROUND(-1.5,0)", V::N(-2.0)),
        ("B30", "INT(-1.5)", V::N(-2.0)),
        (
            "B31",
            "LEFT(\"abcdef\",3)&RIGHT(\"abcdef\",2)",
            V::S("abcef".into()),
        ),
        (
            "B32",
            "SUBSTITUTE(\"a-b-c\",\"-\",\"+\")",
            V::S("a+b+c".into()),
        ),
        ("B33", "SQRT(-1)", V::E("#NUM!")),
        ("B34", "\"x\"+1", V::E("#VALUE!")),
        ("B35", "XLOOKUP(3,A1:A5,A1:A5)", V::N(3.0)),
        (
            "B36",
            "IFS(A1>5,\"big\",A1>0,\"small\")",
            V::S("small".into()),
        ),
    ];
    for (a, f, v) in &list {
        set(&mut doc, 0, a, &format!("={f}"));
        let mut e = Ex::new(sh, a, v.clone()).any_formula();
        e.f = Some(
            f.replace("XLOOKUP", "_xlfn.XLOOKUP")
                .replace("IFS(", "_xlfn.IFS("),
        );
        // LibreOffice has no XLOOKUP/IFS before 24.8 / maps SQRT(-1) to #VALUE! (Err:502).
        if f.starts_with("XLOOKUP") || f.starts_with("IFS") || f.starts_with("SQRT(-1") {
            e = e.no_lo();
        }
        c.cells.push(e);
    }
    for r in 0..5 {
        c.cells.push(n(sh, &addr_of(r, 0), (r + 1) as f64));
    }
    save_doc(&mut doc, &dir.join(&c.file));
    c
}

/// Shared formulas, legacy array (CSE) formulas, written by hand and carried through the editor.
fn shared_and_arrays(dir: &Path) -> Case {
    let src = dir.join("_src_shared.xlsx");
    let mut rows = String::new();
    for r in 1..=6 {
        rows.push_str(&format!("<row r=\"{r}\"><c r=\"A{r}\"><v>{r}</v></c>"));
        if r == 1 {
            rows.push_str(
                "<c r=\"B1\"><f t=\"shared\" ref=\"B1:B6\" si=\"0\">A1*2+1</f><v>3</v></c>",
            );
        } else {
            rows.push_str(&format!(
                "<c r=\"B{r}\"><f t=\"shared\" si=\"0\"/><v>{}</v></c>",
                r * 2 + 1
            ));
        }
        // Column C: a second shared group with relative and absolute references.
        if r == 1 {
            rows.push_str(
                "<c r=\"C1\"><f t=\"shared\" ref=\"C1:C6\" si=\"1\">$A$1+A1</f><v>2</v></c>",
            );
        } else {
            rows.push_str(&format!(
                "<c r=\"C{r}\"><f t=\"shared\" si=\"1\"/><v>{}</v></c>",
                1 + r
            ));
        }
        // Column E: a legacy single-cell array formula; E2:E4 a multi-cell array.
        match r {
            1 => {
                rows.push_str("<c r=\"E1\"><f t=\"array\" ref=\"E1\">SUM(A1:A3*2)</f><v>12</v></c>")
            }
            2 => rows.push_str("<c r=\"E2\"><f t=\"array\" ref=\"E2:E4\">A1:A3*2</f><v>2</v></c>"),
            3 => rows.push_str("<c r=\"E3\"><v>4</v></c>"),
            4 => rows.push_str("<c r=\"E4\"><v>6</v></c>"),
            _ => {}
        }
        rows.push_str("</row>");
    }
    let sheet = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><worksheet xmlns=\"{NS}\"><sheetData>{rows}</sheetData></worksheet>"
    );
    raw_xlsx(&src, &[("Shared", sheet, None)], &[], "");
    let mut doc = open_ready(&src);
    // Edit the master's input so the whole shared group, and the arrays, recalculate.
    set(&mut doc, 0, "A1", "10");
    // A dynamic-array formula typed after loading.
    set(&mut doc, 0, "G1", "=SEQUENCE(3,1)");
    set(&mut doc, 0, "H1", "=SORT(A1:A3,,-1)");
    let mut c = case("shared_arrays.xlsx", &["Shared"]);
    save_doc(&mut doc, &dir.join(&c.file));
    let sh = "Shared";
    // A1 = 10: B = 2*A+1, C = $A$1 + A.
    c.cells.push(n(sh, "A1", 10.0));
    let a = [10.0, 2.0, 3.0, 4.0, 5.0, 6.0];
    for (i, av) in a.iter().enumerate() {
        let r = i + 1;
        c.cells
            .push(n(sh, &format!("B{r}"), av * 2.0 + 1.0).any_formula());
        c.cells
            .push(n(sh, &format!("C{r}"), 10.0 + av).any_formula());
    }
    c.cells
        .push(n(sh, "E1", 2.0 * (10.0 + 2.0 + 3.0)).any_formula());
    c.cells.push(n(sh, "E2", 20.0).any_formula());
    c.cells.push(n(sh, "E3", 4.0));
    c.cells.push(n(sh, "E4", 6.0));
    for (i, v) in [1.0, 2.0, 3.0].iter().enumerate() {
        let mut e = n(sh, &format!("G{}", i + 1), *v);
        if i == 0 {
            e = e.any_formula();
        }
        c.cells.push(e.no_lo());
    }
    for (i, v) in [10.0, 3.0, 2.0].iter().enumerate() {
        let mut e = n(sh, &format!("H{}", i + 1), *v);
        if i == 0 {
            e = e.any_formula();
        }
        c.cells.push(e.no_lo());
    }
    c
}

/// Plain (legacy) formulas of sheet `Legacy` of the implicit-intersection case: (cell,
/// formula, value Excel shows). H1:H3 = 1, 2, 3 and G1:G3 = 10, 20, 30.
const LEGACY_II: [(&str, &str, V); 8] = [
    // Row 7 is outside H1:H3: implicit intersection fails, SUM(#VALUE!) is #VALUE!.
    ("H7", "SUM(H1:H3*2)", V::E("#VALUE!")),
    ("J2", "H1:H3*2", V::N(4.0)),
    ("K2", "SUM(H1:H3*2)", V::N(4.0)),
    ("J1", "H:H*10", V::N(10.0)),
    ("J4", "SUMPRODUCT(H1:H3*G1:G3)", V::N(140.0)),
    ("J5", "SUM(H1:H3)", V::N(6.0)),
    ("J6", "INDEX(G1:G3,MATCH(2,H1:H3,0))", V::N(20.0)),
    ("J8", "IF(H1>0,SUM(H1:H3*G1:G3),0)", V::E("#VALUE!")),
];

/// Formulas that need array evaluation: Excel 365 stores them as single-cell dynamic arrays;
/// as plain formulas other engines apply implicit intersection and change the result. Sheet
/// `Legacy` holds plain formulas of a file (no cached values, so vastgrid computes them on
/// load): they are evaluated with implicit intersection and written back unchanged.
fn implicit_intersection(dir: &Path) -> Case {
    let src = dir.join("_src_ii.xlsx");
    let row = |r: u64, cells: &[(&str, String)]| {
        let mut x = format!("<row r=\"{r}\">");
        for (a, c) in cells {
            x.push_str(&format!("<c r=\"{a}\">{c}</c>"));
        }
        x + "</row>"
    };
    let v = |n: f64| format!("<v>{n}</v>");
    let mut legacy: Vec<Vec<(&str, String)>> = vec![Vec::new(); 8];
    for (i, (g, h)) in [("G1", "H1"), ("G2", "H2"), ("G3", "H3")]
        .into_iter()
        .enumerate()
    {
        legacy[i].push((g, v((i as f64 + 1.0) * 10.0)));
        legacy[i].push((h, v(i as f64 + 1.0)));
    }
    for (a, f, _) in &LEGACY_II {
        let r = parse_addr(a).0 as usize;
        let f = f.replace('>', "&gt;");
        legacy[r].push((a, format!("<f>{f}</f>")));
    }
    let mut legacy_rows = String::new();
    for (i, cells) in legacy.iter_mut().enumerate() {
        cells.sort_by_key(|(a, _)| parse_addr(a).1);
        legacy_rows.push_str(&row(i as u64 + 1, cells));
    }
    let mut ii_rows = String::new();
    for (i, (a, b)) in [(1.0, 10.0), (2.0, 20.0), (3.0, 30.0)]
        .into_iter()
        .enumerate()
    {
        let r = i + 1;
        ii_rows.push_str(&row(
            r as u64,
            &[(&format!("A{r}"), v(a)), (&format!("B{r}"), v(b))],
        ));
    }
    let sheet = |rows: &str| {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><worksheet xmlns=\"{NS}\"><sheetData>{rows}</sheetData></worksheet>"
        )
    };
    raw_xlsx(
        &src,
        &[
            ("II", sheet(&ii_rows), None),
            ("Legacy", sheet(&legacy_rows), None),
        ],
        &[],
        "",
    );
    let mut doc = open_ready(&src);
    let list: [(&str, &str, f64); 12] = [
        ("C1", "SUM(A1:A3*B1:B3)", 140.0),
        ("C2", "SUMPRODUCT(A1:A3,B1:B3)", 140.0),
        ("C3", "SUM(A1:A3*2)", 12.0),
        ("C4", "MAX(IF(A1:A3>1,B1:B3))", 30.0),
        ("C5", "SUM(A1:A3)", 6.0),
        ("C6", "SUM(--(B1:B3>10))", 2.0),
        ("C7", "A1*B1", 10.0),
        ("C8", "SUM(OFFSET(A1,0,0,3,1)*2)", 12.0),
        ("C9", "SUM(INDIRECT(\"A1:A3\")*2)", 12.0),
        ("C10", "SUM(INDEX(A1:B3,0,1)*2)", 12.0),
        ("C11", "SUM(IF(A1>0,A1:A3)*2)", 12.0),
        ("C12", "SUM(CHOOSE(1,A1:A3)*2)", 12.0),
    ];
    let mut c = case("implicit_intersection.xlsx", &["II", "Legacy"]);
    for (a, f, _) in list {
        set(&mut doc, 0, a, &format!("={f}"));
    }
    save_doc(&mut doc, &dir.join(&c.file));
    for (a, f, v) in list {
        c.cells.push(n("II", a, v).formula(f));
    }
    for (a, f, v) in LEGACY_II {
        c.cells.push(Ex::new("Legacy", a, v).formula(f));
    }
    c
}

/// Defined names (workbook and sheet scoped, constants, formulas) used by formulas.
fn names(dir: &Path) -> Case {
    let src = dir.join("_src_names.xlsx");
    let dn = |name: &str, refers: &str, scope: Option<u32>| DefinedName {
        name: name.into(),
        refers_to: refers.into(),
        scope: scope.map(SheetId),
        hidden: false,
    };
    let names = vec![
        dn("Total", "Data!$A$1:$A$3", None),
        dn("Rate", "Data!$B$1", None),
        dn("K", "42", None),
        dn("Dbl", "Data!$A$1*2", None),
        dn("Local", "'Other Sheet'!$A$1", Some(1)),
        dn("Rate", "'Other Sheet'!$B$1", Some(1)),
        dn("_hidden_ok", "Data!$A$2", None),
    ];
    write_source(
        &src,
        vec![
            ("Data", nums(&[&[1.0, 0.5], &[2.0], &[3.0]])),
            ("Other Sheet", nums(&[&[10.0, 0.25]])),
        ],
        &names,
        &[],
    );
    let mut doc = open_ready(&src);
    set(&mut doc, 0, "D1", "=SUM(Total)*Rate");
    set(&mut doc, 0, "D2", "=Dbl");
    set(&mut doc, 0, "D3", "=K+1");
    set(&mut doc, 1, "D1", "=Local*2");
    set(&mut doc, 1, "D2", "=Rate*4");
    set(&mut doc, 1, "D3", "=Data!A3+K");
    let mut c = case("names.xlsx", &["Data", "Other Sheet"]);
    save_doc(&mut doc, &dir.join(&c.file));
    c.cells
        .push(n("Data", "D1", 3.0).formula("SUM(Total)*Rate"));
    c.cells.push(n("Data", "D2", 2.0).formula("Dbl"));
    c.cells.push(n("Data", "D3", 43.0).formula("K+1"));
    c.cells
        .push(n("Other Sheet", "D1", 20.0).formula("Local*2"));
    c.cells.push(n("Other Sheet", "D2", 1.0).formula("Rate*4"));
    c.cells
        .push(n("Other Sheet", "D3", 45.0).formula("Data!A3+K"));
    for (name, refers, scope) in [
        ("Total", "Data!$A$1:$A$3", None),
        ("Rate", "Data!$B$1", None),
        ("K", "42", None),
        ("Dbl", "Data!$A$1*2", None),
        ("Local", "'Other Sheet'!$A$1", Some("Other Sheet")),
        ("Rate", "'Other Sheet'!$B$1", Some("Other Sheet")),
    ] {
        c.names
            .push((name.into(), scope.map(|s| s.to_string()), refers.into()));
    }
    c
}

/// Excel table with structured references.
fn tables(dir: &Path) -> Case {
    let src = dir.join("_src_tables.xlsx");
    let col = |n: &str| ListColumn {
        name: n.into(),
        ..Default::default()
    };
    let sales = ListObject {
        name: "Sales".into(),
        sheet: SheetId(0),
        range: CellRange {
            r0: 0,
            c0: 0,
            r1: 4,
            c1: 2,
        },
        header_rows: 1,
        totals_rows: 0,
        columns: vec![col("Item"), col("Qty"), col("Unit Price")],
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    };
    let rows = vec![
        vec![Value::Empty, Value::Empty, Value::Empty],
        vec![text("Apple"), Value::Number(2.0), Value::Number(1.5)],
        vec![text("Pear"), Value::Number(4.0), Value::Number(2.0)],
        vec![text("Fig"), Value::Number(10.0), Value::Number(0.25)],
        vec![text("Plum"), Value::Number(1.0), Value::Number(3.0)],
    ];
    write_source(
        &src,
        vec![("Orders", rows)],
        &[],
        std::slice::from_ref(&sales),
    );
    let mut doc = open_ready(&src);
    set(&mut doc, 0, "E1", "=SUM(Sales[Qty])");
    set(
        &mut doc,
        0,
        "E2",
        "=SUMPRODUCT(Sales[Qty],Sales[Unit Price])",
    );
    set(&mut doc, 0, "E3", "=ROWS(Sales)");
    set(&mut doc, 0, "E4", "=COUNTA(Sales[#Headers])");
    set(&mut doc, 0, "E5", "=INDEX(Sales[Item],2)");
    set(
        &mut doc,
        0,
        "F2",
        "=Sales[[#This Row],[Qty]]*Sales[[#This Row],[Unit Price]]",
    );
    let mut c = case("tables.xlsx", &["Orders"]);
    save_doc(&mut doc, &dir.join(&c.file));
    let sh = "Orders";
    for (a, v) in [("A1", "Item"), ("B1", "Qty"), ("C1", "Unit Price")] {
        c.cells.push(s(sh, a, v));
    }
    c.cells.push(n(sh, "E1", 17.0).formula("SUM(Sales[Qty])"));
    c.cells.push(
        n(sh, "E2", 2.0 * 1.5 + 8.0 + 2.5 + 3.0)
            .formula("SUMPRODUCT(Sales[Qty],Sales[Unit Price])"),
    );
    c.cells
        .push(n(sh, "E3", 4.0).formula("ROWS(Sales)").no_lo());
    c.cells
        .push(n(sh, "E4", 3.0).formula("COUNTA(Sales[#Headers])"));
    c.cells
        .push(s(sh, "E5", "Pear").formula("INDEX(Sales[Item],2)"));
    c.cells
        .push(n(sh, "F2", 3.0).formula("Sales[[#This Row],[Qty]]*Sales[[#This Row],[Unit Price]]"));
    c.tables.push(("Sales".into(), sh.into(), "A1:C5".into()));
    c
}

/// Comments and conditional formatting carried over from a loaded file.
fn comments_cf(dir: &Path) -> Case {
    let src = dir.join("_src_comments_cf.xlsx");
    let sheet = |extra: &str| {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><worksheet xmlns=\"{NS}\" xmlns:r=\"{NS_R}\"><sheetData><row r=\"1\"><c r=\"A1\"><v>1</v></c></row><row r=\"2\"><c r=\"A2\"><v>2</v></c></row><row r=\"3\"><c r=\"A3\"><v>3</v></c></row></sheetData><conditionalFormatting sqref=\"A1:A3\"><cfRule type=\"cellIs\" dxfId=\"0\" priority=\"1\" operator=\"greaterThan\"><formula>1</formula></cfRule></conditionalFormatting><conditionalFormatting sqref=\"B1:B3\"><cfRule type=\"colorScale\" priority=\"2\"><colorScale><cfvo type=\"min\"/><cfvo type=\"max\"/><color rgb=\"FFFF0000\"/><color rgb=\"FF00FF00\"/></colorScale></cfRule></conditionalFormatting>{extra}<legacyDrawing r:id=\"rId1\"/></worksheet>"
        )
    };
    let rels = |n: u32| {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"{NS_R}/vmlDrawing\" Target=\"../drawings/vmlDrawing{n}.vml\"/><Relationship Id=\"rId2\" Type=\"{NS_R}/comments\" Target=\"../comments{n}.xml\"/></Relationships>"
        )
    };
    let comments = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><comments xmlns=\"{NS}\"><authors><author>Tester</author></authors><commentList><comment ref=\"A1\" authorId=\"0\"><text><r><t>First &amp; note</t></r></text></comment><comment ref=\"A3\" authorId=\"0\"><text><r><t xml:space=\"preserve\">Third note, ünïcode </t></r></text></comment></commentList></comments>"
    );
    let vml = "<xml xmlns:v=\"urn:schemas-microsoft-com:vml\" xmlns:o=\"urn:schemas-microsoft-com:office:office\" xmlns:x=\"urn:schemas-microsoft-com:office:excel\"><o:shapelayout v:ext=\"edit\"><o:idmap v:ext=\"edit\" data=\"1\"/></o:shapelayout><v:shapetype id=\"_x0000_t202\" coordsize=\"21600,21600\" o:spt=\"202\" path=\"m,l,21600r21600,l21600,xe\"><v:stroke joinstyle=\"miter\"/><v:path gradientshapeok=\"t\" o:connecttype=\"rect\"/></v:shapetype><v:shape id=\"_x0000_s1025\" type=\"#_x0000_t202\" style=\"position:absolute;margin-left:80pt;margin-top:5pt;width:120pt;height:40pt;z-index:1;visibility:hidden\" fillcolor=\"#ffffe1\" o:insetmode=\"auto\"><v:textbox/><x:ClientData ObjectType=\"Note\"><x:MoveWithCells/><x:SizeWithCells/><x:Anchor>1, 15, 0, 2, 3, 15, 3, 16</x:Anchor><x:AutoFill>False</x:AutoFill><x:Row>0</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>";
    let ct = "<Override PartName=\"/xl/comments1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml\"/><Override PartName=\"/xl/comments2.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml\"/>";
    raw_xlsx(
        &src,
        &[
            ("Notes", sheet(""), Some(rels(1))),
            ("More Notes", sheet(""), Some(rels(2))),
        ],
        &[
            ("xl/comments1.xml", comments.clone()),
            ("xl/comments2.xml", comments),
            ("xl/drawings/vmlDrawing1.vml", vml.to_string()),
            ("xl/drawings/vmlDrawing2.vml", vml.to_string()),
        ],
        ct,
    );
    let mut doc = open_ready(&src);
    set(&mut doc, 0, "A2", "20");
    set(&mut doc, 0, "C1", "=SUM(A1:A3)");
    let mut c = case("comments_cf.xlsx", &["Notes", "More Notes"]);
    save_doc(&mut doc, &dir.join(&c.file));
    c.cells.push(n("Notes", "A2", 20.0));
    c.cells.push(n("Notes", "C1", 24.0).formula("SUM(A1:A3)"));
    c.cells.push(n("More Notes", "A2", 2.0));
    for sh in ["Notes", "More Notes"] {
        c.comments
            .push((sh.into(), "A1".into(), "First & note".into()));
        c.comments
            .push((sh.into(), "A3".into(), "Third note, ünïcode ".into()));
        c.cond_formats.push((sh.into(), "A1:A3".into()));
        c.cond_formats.push((sh.into(), "B1:B3".into()));
    }
    c
}

/// Extended (x14) conditional formats and validations of a loaded file, as Excel writes them,
/// after rows and columns were inserted on their sheet and on the sheet their formulas read.
fn x14_rules(dir: &Path) -> Case {
    let src = dir.join("_src_x14_rules.xlsx");
    let x14 = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
    let xm = "http://schemas.microsoft.com/office/excel/2006/main";
    let bar = "{DA7ABA51-AAAA-BBBB-0001-000000000001}";
    let rows = |f: &dyn Fn(u32) -> String| -> String {
        (1..=5)
            .map(|r| format!("<row r=\"{r}\">{}</row>", f(r)))
            .collect()
    };
    let data = rows(&|r| {
        ["A", "B", "C"]
            .map(|c| format!("<c r=\"{c}{r}\"><v>{r}</v></c>"))
            .concat()
    });
    let lists = rows(&|r| format!("<c r=\"A{r}\"><v>{}</v></c>", r * 10));
    let after = format!(
        concat!(
            "<conditionalFormatting sqref=\"A1:A5\"><cfRule type=\"dataBar\" priority=\"1\"><dataBar><cfvo type=\"min\"/><cfvo type=\"max\"/><color rgb=\"FF638EC6\"/></dataBar><extLst><ext xmlns:x14=\"{x14}\" uri=\"{{B025F937-C7B1-47D3-B67F-A62EFF666E3E}}\"><x14:id>{bar}</x14:id></ext></extLst></cfRule></conditionalFormatting>",
            "<conditionalFormatting sqref=\"C1:C5\"><cfRule type=\"expression\" dxfId=\"0\" priority=\"2\"><formula>C1&gt;Lists!$A$3</formula></cfRule></conditionalFormatting>",
            "<dataValidations count=\"1\"><dataValidation type=\"list\" allowBlank=\"1\" sqref=\"D1:D5\"><formula1>Lists!$A$1:$A$5</formula1></dataValidation></dataValidations>",
            "<extLst><ext uri=\"{{78C0D931-6437-407d-A8EE-F0AAD7539E65}}\" xmlns:x14=\"{x14}\"><x14:conditionalFormattings>",
            "<x14:conditionalFormatting xmlns:xm=\"{xm}\"><x14:cfRule type=\"dataBar\" id=\"{bar}\"><x14:dataBar minLength=\"0\" maxLength=\"100\" border=\"1\" gradient=\"0\"><x14:cfvo type=\"autoMin\"/><x14:cfvo type=\"autoMax\"/><x14:borderColor rgb=\"FF638EC6\"/><x14:negativeFillColor rgb=\"FFFF0000\"/><x14:axisColor rgb=\"FF000000\"/></x14:dataBar></x14:cfRule><xm:sqref>A1:A5</xm:sqref></x14:conditionalFormatting>",
            "<x14:conditionalFormatting xmlns:xm=\"{xm}\"><x14:cfRule type=\"iconSet\" priority=\"3\" id=\"{{DA7ABA51-AAAA-BBBB-0001-000000000002}}\"><x14:iconSet iconSet=\"3Stars\"><x14:cfvo type=\"percent\"><xm:f>0</xm:f></x14:cfvo><x14:cfvo type=\"num\"><xm:f>$A$2</xm:f></x14:cfvo><x14:cfvo type=\"num\"><xm:f>$A$4</xm:f></x14:cfvo></x14:iconSet></x14:cfRule><xm:sqref>B1:B5</xm:sqref></x14:conditionalFormatting>",
            "</x14:conditionalFormattings></ext><ext uri=\"{{CCE6A557-97BC-4b89-ADB6-D9C93CAAB3DF}}\" xmlns:x14=\"{x14}\"><x14:dataValidations count=\"1\" xmlns:xm=\"{xm}\"><x14:dataValidation type=\"list\" allowBlank=\"1\"><x14:formula1><xm:f>Lists!$A$2:$A$4</xm:f></x14:formula1><xm:sqref>E1:E5</xm:sqref></x14:dataValidation></x14:dataValidations></ext></extLst>"
        ),
        x14 = x14,
        xm = xm,
        bar = bar
    );
    let sheet = |rows: &str, after: &str| {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><worksheet xmlns=\"{NS}\" xmlns:r=\"{NS_R}\"><sheetData>{rows}</sheetData>{after}</worksheet>"
        )
    };
    raw_xlsx(
        &src,
        &[
            ("Rules", sheet(&data, &after), None),
            ("Lists", sheet(&lists, ""), None),
        ],
        &[],
        "",
    );
    let mut doc = open_ready(&src);
    doc.insert_rows(SheetId(0), 2, 2).expect("insert rows");
    doc.insert_rows(SheetId(1), 0, 1).expect("insert rows");
    doc.insert_cols(SheetId(1), 0, 1).expect("insert columns");
    assert!(doc.dropped_on_save().is_empty(), "nothing is lost");
    let mut c = case("x14_rules.xlsx", &["Rules", "Lists"]);
    save_doc(&mut doc, &dir.join(&c.file));
    c.cells.push(n("Rules", "A7", 5.0));
    c.cells.push(n("Lists", "B6", 50.0));
    let (r, l) = ("Rules".to_string(), |s: &str| s.to_string());
    c.cond_formats.push((r.clone(), l("A1:A7")));
    c.cond_formats.push((r.clone(), l("C1:C7")));
    c.ext_formats
        .push((r.clone(), l("A1:A7"), l("dataBar"), vec![]));
    c.ext_formats.push((
        r.clone(),
        l("B1:B7"),
        l("iconSet"),
        vec![l("0"), l("$A$2"), l("$A$6")],
    ));
    c.validations
        .push((r.clone(), false, l("D1:D7"), vec![l("Lists!$B$2:$B$6")]));
    c.validations
        .push((r, true, l("E1:E7"), vec![l("Lists!$B$3:$B$5")]));
    c
}

/// The commented sheet of `comments_cf` exported while sorted: every comment is on the cell it
/// was written for.
fn comments_sorted(dir: &Path) -> Case {
    let mut doc = open_ready(&dir.join("_src_comments_cf.xlsx"));
    let key = vg_core::SortKey {
        col: 0,
        descending: true,
        kind: Default::default(),
    };
    let id = doc.sort(SheetId(0), vec![key]);
    let done = std::cell::Cell::new(false);
    let start = Instant::now();
    while !done.get() {
        for e in doc.poll() {
            if matches!(e, DocEvent::JobDone { id: i, .. } if i == id) {
                done.set(true);
            }
        }
        assert!(start.elapsed() < Duration::from_secs(60), "sort timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
    let mut c = case("comments_sorted.xlsx", &["Notes", "More Notes"]);
    save_as(&mut doc, &dir.join(&c.file), SaveScope::CurrentView);
    for (a, v) in [("A1", 3.0), ("A2", 2.0), ("A3", 1.0)] {
        c.cells.push(n("Notes", a, v));
    }
    for (sh, first, third) in [("Notes", "A3", "A1"), ("More Notes", "A1", "A3")] {
        c.comments
            .push((sh.into(), first.into(), "First & note".into()));
        c.comments
            .push((sh.into(), third.into(), "Third note, ünïcode ".into()));
    }
    c.cond_formats.push(("More Notes".into(), "A1:A3".into()));
    c
}

/// Charts: the repository's chart fixture (Excel-style parts with style and colours) after rows
/// were inserted into its data, plus a new chart of every kind inserted from a selection.
fn charts(dir: &Path) -> Case {
    let src = dir.join("_src_charts.xlsx");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/charts.xlsx");
    std::fs::copy(&fixture, &src).expect("copy the chart fixture");
    let mut doc = open_ready(&src);
    // Two blank rows inside the data: the series grow and the charts move down.
    doc.insert_rows(SheetId(0), 3, 2).expect("insert rows");
    set(&mut doc, 0, "A4", "Mid");
    set(&mut doc, 0, "B4", "140");
    set(&mut doc, 0, "C4", "=B4/2");
    let sel = vg_core::CellRange {
        r0: 0,
        c0: 0,
        r1: 12,
        c1: 2,
    };
    for (k, kind) in [
        ChartKind::Column,
        ChartKind::Bar,
        ChartKind::Line,
        ChartKind::Area,
        ChartKind::Pie,
        ChartKind::Scatter,
    ]
    .into_iter()
    .enumerate()
    {
        let i = doc
            .insert_chart(SheetId(0), kind, sel)
            .expect("insert chart");
        // Side by side below the file's charts.
        let (row, col) = (34 + 16 * (k as u32 / 2), 4 + 8 * (k as u32 % 2));
        doc.set_chart_anchor(i, vg_core::ChartAnchor::cells(row, col, 15, 7))
            .expect("place chart");
    }
    let mut c = case("charts.xlsx", &["Data", "My Summary"]);
    save_doc(&mut doc, &dir.join(&c.file));
    c.cells.push(n("Data", "B4", 140.0));
    c.cells.push(n("Data", "C4", 70.0).formula("B4/2"));
    c.cells.push(n("Data", "B13", 210.0));
    let two = |s: &str| vec![format!("{s}!$B$2:$B$13"), format!("{s}!$C$2:$C$13")];
    for (t, vals) in [
        ("barChart", two("Data")),
        ("lineChart", vec!["Data!$B$2:$B$13".to_string()]),
        ("barChart", two("Data")),
        ("barChart", two("Data")),
        ("lineChart", two("Data")),
        ("areaChart", two("Data")),
        ("pieChart", vec!["Data!$B$2:$B$13".to_string()]),
        // A scatter chart takes its X values from the first column: B against A.
        ("scatterChart", two("Data")),
    ] {
        c.charts.push(("Data".into(), t.into(), vals));
    }
    c.charts.push((
        "My Summary".into(),
        "pieChart".into(),
        vec!["Data!$C$2:$C$13".into()],
    ));
    c
}

/// Edited charts: the combination chart fixture (bars and a line on a secondary axis, theme
/// colours) with a chart edited in every way at once in the first file, and its charts changed
/// to other types in the others.
fn charts_edited(dir: &Path, types: Option<[ChartKind; 3]>, file: &str) -> Case {
    use vg_core::{ChartGrouping, ChartRef, ChartSeries, ChartSource, LegendPos};
    let src = dir.join(format!("_src_{file}"));
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/charts_combo.xlsx");
    std::fs::copy(&fixture, &src).expect("copy the chart fixture");
    let mut doc = open_ready(&src);
    let range = |f: &str| Some(ChartSource::of(ChartRef::parse(f).expect("a range")));
    let text = |t: &str| Some(ChartSource::text(t));
    let mut c = case(file, &["Data", "My Summary"]);
    let mut charts: Vec<vg_core::Chart> = doc.charts().iter().map(|c| c.chart.clone()).collect();
    match types {
        None => {
            // Still a combination chart: ranges, titles, legend, a series added.
            let a = &mut charts[0];
            a.series[1].val = range("Data!$C$2:$C$9");
            a.title = text("Edited & <kept>");
            a.val2_title = range("Data!$C$1");
            a.legend_pos = LegendPos::Top;
            a.add_series(ChartSeries {
                name: text("Half"),
                cat: range("Data!$A$2:$A$11"),
                val: range("Data!$C$2:$C$11"),
                ..ChartSeries::default()
            });
            // A line chart as a stacked bar chart with titled axes.
            let b = &mut charts[1];
            b.set_type(ChartKind::Bar, ChartGrouping::Stacked);
            b.cat_title = text("Month");
            b.val_title = text("Sales");
            b.legend = false;
            charts[2].title = None;
            let mut to = charts[0].anchor;
            to.from.row = 13;
            to.to = Some(vg_core::AnchorPoint {
                row: 40,
                col: 12,
                ..Default::default()
            });
            doc.set_chart_anchor(0, to).expect("move the chart");
            charts[0].anchor = to;
        }
        Some(kinds) => {
            for (c, k) in charts.iter_mut().zip(kinds) {
                c.set_type(k, ChartGrouping::Standard);
            }
        }
    }
    for (i, chart) in charts.iter().enumerate() {
        doc.set_chart(i, chart.clone()).expect("edit the chart");
    }
    save_doc(&mut doc, &dir.join(&c.file));
    for (d, chart) in doc.charts().iter().zip(&charts) {
        let tag = match chart.kind {
            ChartKind::Column | ChartKind::Bar | ChartKind::Other => "barChart",
            ChartKind::Line => "lineChart",
            ChartKind::Area => "areaChart",
            ChartKind::Pie => "pieChart",
            ChartKind::Scatter => "scatterChart",
        };
        let vals = chart
            .series
            .iter()
            .filter_map(|s| s.val.as_ref()?.formula.clone());
        c.charts.push((
            ["Data", "My Summary"][d.sheet.0 as usize].into(),
            tag.into(),
            vals.collect(),
        ));
    }
    c.cells.push(n("Data", "B11", 210.0));
    c
}

/// The repository's pivot fixture after rows were added to its source and one of its pivots
/// was refreshed, plus a new pivot on a new sheet (rows, columns, two value fields) and one
/// with a report filter on an existing sheet. Expected cells written from Excel's semantics.
fn pivots(dir: &Path) -> Case {
    use vg_core::{PivotAgg, PivotFilter, PivotSpec, PivotValue};
    use vg_doc::PivotTarget;
    let src = dir.join("_src_pivots.xlsx");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/pivots.xlsx");
    std::fs::copy(&fixture, &src).expect("copy the pivot fixture");
    let mut doc = open_ready(&src);
    doc.insert_rows(SheetId(0), 3, 2).expect("insert rows");
    for (a, v) in [
        ("A4", "South"),
        ("B4", "B"),
        ("C4", "50"),
        ("A5", "East"),
        ("B5", "A"),
        ("C5", "8"),
    ] {
        set(&mut doc, 0, a, v);
    }
    let run = |doc: &Document, src: &vg_core::PivotSource, spec: &PivotSpec| {
        doc.start_pivot(src, spec)
            .expect("start pivot")
            .wait()
            .expect("compute pivot")
    };
    // Refresh PivotTable1 (it grows by a row: South).
    let p = doc.pivots()[0].pivot.clone();
    let spec = p.spec.clone().expect("understood");
    let out = run(&doc, &p.source, &spec);
    doc.update_pivot(0, spec, &out).expect("refresh");
    let sum = |field| PivotValue::new(field, PivotAgg::Sum);
    // A new pivot on a new sheet.
    let wide = PivotSpec {
        rows: vec![0],
        cols: vec![1],
        values: vec![sum(2), PivotValue::new(2, PivotAgg::Count)],
        filters: vec![],
        ..Default::default()
    };
    let out = run(&doc, &p.source, &wide);
    doc.insert_pivot(p.source.clone(), wide, &out, PivotTarget::NewSheet)
        .expect("insert pivot");
    // A filtered one on Report.
    let filtered = PivotSpec {
        rows: vec![1],
        cols: vec![],
        values: vec![sum(2)],
        filters: vec![PivotFilter {
            field: 0,
            hidden: vec!["West".into()],
        }],
        ..Default::default()
    };
    let out = run(&doc, &p.source, &filtered);
    doc.insert_pivot(
        p.source.clone(),
        filtered,
        &out,
        PivotTarget::Cell(SheetId(1), vg_core::CellRef { row: 0, col: 6 }),
    )
    .expect("insert filtered pivot");
    let mut c = case("pivots.xlsx", &["Data", "Report", "Sheet3"]);
    save_doc(&mut doc, &dir.join(&c.file));
    // The refreshed pivot.
    for (a, v) in [
        ("A4", "East"),
        ("A5", "North"),
        ("A6", "South"),
        ("A7", "West"),
    ] {
        c.cells.push(s("Report", a, v));
    }
    c.cells.push(n("Report", "B4", 48.0));
    c.cells.push(n("Report", "B6", 50.0));
    c.cells.push(n("Report", "B8", 163.0));
    // The new sheet: Sum and Count of Sales by Region (rows) and Product (columns).
    c.cells.push(s("Sheet3", "A6", "East"));
    for (a, v) in [
        ("B6", 18.0),
        ("C6", 2.0),
        ("D6", 30.0),
        ("E6", 1.0),
        ("F6", 48.0),
        ("G6", 3.0),
        ("B10", 63.0),
        ("C10", 4.0),
        ("D10", 100.0),
        ("E10", 3.0),
        ("F10", 163.0),
        ("G10", 7.0),
    ] {
        c.cells.push(n("Sheet3", a, v));
    }
    // The filtered pivot: West left out.
    c.cells.push(s("Report", "G1", "Region"));
    c.cells.push(s("Report", "G4", "A"));
    c.cells.push(n("Report", "H4", 23.0));
    c.cells.push(n("Report", "H5", 80.0));
    c.cells.push(n("Report", "H6", 103.0));
    for (sheet, loc) in [
        ("Report", "A3:B8"),
        ("Report", "D3:E6"),
        ("Report", "G3:H6"),
        ("Sheet3", "A3:G10"),
    ] {
        c.pivots.push((sheet.into(), loc.into(), "A1:C8".into()));
    }
    c
}

/// Pivots with the layouts LibreOffice has too: outline and tabular subtotals, sorting by
/// label and value, dates by year and month, bins, functions, number formats and "show values as". It
/// lays them out again from its own reading of the parts, so its cells must equal vastgrid's.
/// `groups` is what the pivots of the file group by: LibreOffice has one grouping per source
/// range and workbook (the one of the pivot it loads first, which varies), so pivots grouped
/// differently need files of their own.
fn pivot_layouts(dir: &Path, groups: &str) -> Case {
    use vg_core::{
        PivotAgg, PivotBase, PivotDateUnit, PivotFieldOptions, PivotForm, PivotShow, PivotSort,
        PivotSpec, PivotValue,
    };
    let file = format!("pivot_{groups}.xlsx");
    let src = dir.join(format!("_src_{file}"));
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/pivots.xlsx");
    std::fs::copy(&fixture, &src).expect("copy the pivot fixture");
    let mut doc = open_ready(&src);
    while !doc.pivots().is_empty() {
        doc.delete_pivot(0).expect("delete the fixture's pivots");
    }
    for (r, row) in [
        ["Date", "City", "Qty", "Size"],
        ["2023-11-05", "Oslo", "10", "25"],
        ["2024-02-29", "Lima", "20", "3"],
        ["2024-01-15", "Oslo", "30", "19"],
        ["2024-02-01", "Oslo", "44", "59"],
    ]
    .iter()
    .enumerate()
    {
        for (c, v) in row.iter().enumerate() {
            set(
                &mut doc,
                0,
                &format!("{}{}", ["E", "F", "G", "H"][c], r + 1),
                v,
            );
        }
    }
    let source =
        vg_core::PivotSource::Range(vg_core::ChartRef::parse("Data!$E$1:$H$5").expect("ref"));
    let fields = ["Date", "City", "Qty", "Size"].map(String::from);
    let opt = |field, subtotal, sort| PivotFieldOptions {
        field,
        subtotal,
        sort,
    };
    let sum = || PivotValue::new(2, PivotAgg::Sum);
    let base = |form, rows: &[u32]| PivotSpec {
        rows: rows.to_vec(),
        values: vec![sum()],
        form,
        ..Default::default()
    };
    let mut c = case(&file, &["Data", "Report"]);
    let mut add = |doc: &mut Document, spec: PivotSpec, loc: &str, want: &[(&str, &[&str])]| {
        let out = doc
            .start_pivot(&source, &spec)
            .expect("start pivot")
            .wait()
            .expect("compute pivot");
        doc.insert_pivot(source.clone(), spec, &out, vg_doc::PivotTarget::NewSheet)
            .expect("insert pivot");
        let sheet = doc.sheets().last().expect("a sheet").name.clone();
        c.sheets.push(sheet.clone());
        c.pivots.push((sheet.clone(), loc.into(), "E1:H5".into()));
        for (first, row) in want {
            let (col, line) = first.split_at(1);
            for (k, v) in row.iter().enumerate() {
                let a = format!("{}{line}", (col.as_bytes()[0] + k as u8) as char);
                match v.parse::<f64>() {
                    // Group labels are text.
                    _ if v.starts_with('\'') => c.cells.push(s(&sheet, &a, &v[1..])),
                    Ok(x) => c.cells.push(n(&sheet, &a, x)),
                    _ if !v.is_empty() => c.cells.push(s(&sheet, &a, v)),
                    _ => {}
                }
            }
        }
    };
    let text = |x: f64| x.to_string();
    match groups {
        "years" => {
            // Outline: years over cities, the subtotals on the line of the year.
            let mut spec = base(PivotForm::Outline, &[0, 1]);
            spec.group_dates(
                0,
                &[PivotDateUnit::Months, PivotDateUnit::Years],
                None,
                None,
                &fields,
            );
            spec.rows = vec![4, 1];
            spec.set_option(opt(4, true, PivotSort::Descending));
            add(
                &mut doc,
                spec,
                "A3:C9",
                &[
                    ("A4", &["'2024", "", "94"]),
                    ("B5", &["Lima", "20"]),
                    ("B6", &["Oslo", "74"]),
                    ("A7", &["'2023", "", "10"]),
                    ("B8", &["Oslo", "10"]),
                    ("C9", &["104"]),
                ],
            );
        }
        "months" => {
            // Tabular: cities over months, a subtotal below each city.
            let mut spec = base(PivotForm::Tabular, &[1, 0]);
            spec.group_dates(0, &[PivotDateUnit::Months], None, None, &fields);
            spec.set_option(opt(1, true, PivotSort::Ascending));
            add(
                &mut doc,
                spec,
                "A3:C10",
                &[
                    ("A4", &["Lima", "'Feb", "20"]),
                    ("C5", &["20"]),
                    ("A6", &["Oslo", "'Jan", "30"]),
                    ("B7", &["'Feb", "44"]),
                    ("B8", &["'Nov", "10"]),
                    ("C9", &["84"]),
                    ("C10", &["104"]),
                ],
            );
            // Percentages across columns: Feb has both cities, the other months Oslo only.
            for (show, feb, total) in [
                (
                    PivotShow::PercentOfRow,
                    [20.0 / 64.0, 44.0 / 64.0, 1.0],
                    [20.0 / 104.0, 84.0 / 104.0, 1.0],
                ),
                (
                    PivotShow::PercentOfCol,
                    [1.0, 44.0 / 84.0, 64.0 / 104.0],
                    [1.0, 1.0, 1.0],
                ),
            ] {
                let mut spec = base(PivotForm::Tabular, &[0]);
                spec.group_dates(0, &[PivotDateUnit::Months], None, None, &fields);
                spec.cols = vec![1];
                spec.values[0].show = show;
                let (feb, total) = (feb.map(text), total.map(text));
                add(
                    &mut doc,
                    spec,
                    "A3:D8",
                    &[
                        ("B4", &["Lima", "Oslo"]),
                        ("A6", &["'Feb", &feb[0], &feb[1], &feb[2]]),
                        ("B8", &[&total[0], &total[1], &total[2]]),
                    ],
                );
            }
        }
        "bins" => {
            // Bins of one column with the sums of another.
            let mut spec = base(PivotForm::Tabular, &[3]);
            spec.group_numbers(3, 20.0, Some(0.0), Some(59.0), 4);
            add(
                &mut doc,
                spec,
                "A3:B7",
                &[
                    ("A4", &["'0-19", "50"]),
                    ("A5", &["'20-39", "10"]),
                    ("A6", &["'40-59", "44"]),
                    ("B7", &["104"]),
                ],
            );
        }
        _ => {
            // Each function: Oslo 10, 30, 44; Lima 20. LibreOffice mixes up several value fields over
            // one column, so every pivot has one.
            let var = |xs: &[f64], less: f64| {
                let m = xs.iter().sum::<f64>() / xs.len() as f64;
                xs.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / (xs.len() as f64 - less)
            };
            let (oslo, all) = ([10.0, 30.0, 44.0], [10.0, 20.0, 30.0, 44.0]);
            for (agg, lima, city, total) in [
                (PivotAgg::Product, 20.0, 13_200.0, 264_000.0),
                (PivotAgg::CountNums, 1.0, 3.0, 4.0),
                (
                    PivotAgg::StdDevp,
                    0.0,
                    var(&oslo, 0.0).sqrt(),
                    var(&all, 0.0).sqrt(),
                ),
                (PivotAgg::Varp, 0.0, var(&oslo, 0.0), var(&all, 0.0)),
                (
                    PivotAgg::StdDev,
                    f64::NAN,
                    var(&oslo, 1.0).sqrt(),
                    var(&all, 1.0).sqrt(),
                ),
                (PivotAgg::Var, f64::NAN, var(&oslo, 1.0), var(&all, 1.0)),
            ] {
                let mut spec = base(PivotForm::Tabular, &[1]);
                spec.values = vec![PivotValue::new(2, agg)];
                spec.values[0].num_fmt = Some("0.0000".into());
                let lima = if lima.is_nan() {
                    String::new()
                } else {
                    text(lima)
                };
                add(
                    &mut doc,
                    spec,
                    "A3:B6",
                    &[
                        ("A4", &["Lima", &lima]),
                        ("A5", &["Oslo", &text(city)]),
                        ("B6", &[&text(total)]),
                    ],
                );
            }
            // Show values as, sorted by the sum, largest first.
            for (show, first, second, total) in [
                (PivotShow::PercentOfGrand, 84.0 / 104.0, 20.0 / 104.0, "1"),
                (PivotShow::RunningTotal { field: 1 }, 84.0, 104.0, ""),
                (
                    PivotShow::Difference {
                        field: 1,
                        base: PivotBase::Previous,
                    },
                    f64::NAN,
                    -64.0,
                    "",
                ),
            ] {
                let mut spec = base(PivotForm::Tabular, &[1]);
                spec.set_option(opt(
                    1,
                    false,
                    PivotSort::Value {
                        value: 0,
                        descending: true,
                    },
                ));
                spec.values[0].show = show;
                let first = if first.is_nan() {
                    String::new()
                } else {
                    text(first)
                };
                add(
                    &mut doc,
                    spec,
                    "A3:B6",
                    &[
                        ("A4", &["Oslo", &first]),
                        ("A5", &["Lima", &text(second)]),
                        ("B6", &[total]),
                    ],
                );
            }
        }
    }
    save_doc(&mut doc, &dir.join(&c.file));
    c
}

/// Sheet names that need quoting in formulas, with formulas across them.
fn sheets(dir: &Path) -> Case {
    let src = dir.join("_src_sheets.xlsx");
    let nm = [
        "Plain",
        "With Space",
        "It's",
        "2024",
        "Ünï Çode",
        "A-B+C",
        "R1C1x",
        "TRUE x",
        "Sheet (2)",
        "x&y",
        "100%",
        "a,b",
    ];
    let sheets: Vec<(&str, Vec<Vec<Value>>)> = nm
        .iter()
        .enumerate()
        .map(|(i, name)| (*name, nums(&[&[(i + 1) as f64]])))
        .collect();
    write_source(&src, sheets, &[], &[]);
    let mut doc = open_ready(&src);
    let quote = |n: &str| format!("'{}'", n.replace('\'', "''"));
    let mut c = case("sheets.xlsx", &nm);
    let mut total = 0.0;
    let mut f = String::from("=");
    for (i, name) in nm.iter().enumerate() {
        if i > 0 {
            f.push('+');
        }
        f.push_str(&format!("{}!A1", quote(name)));
        total += (i + 1) as f64;
    }
    // Put the sum on the last sheet and also a per-sheet reference back to the first.
    set(&mut doc, 0, "B1", &f);
    set(
        &mut doc,
        2,
        "B1",
        &format!("={}!A1*10", quote("With Space")),
    );
    save_doc(&mut doc, &dir.join(&c.file));
    for (i, name) in nm.iter().enumerate() {
        c.cells.push(n(name, "A1", (i + 1) as f64));
    }
    c.cells.push(n("Plain", "B1", total).any_formula());
    c.cells.push(n("It's", "B1", 20.0).any_formula());
    c
}

/// Sheets renamed, moved, deleted and added, with what refers to them: formulas, a span of
/// sheets, defined names of the workbook and of a sheet, a table, a chart.
fn sheets_edited(dir: &Path) -> Case {
    let src = dir.join("_src_sheets_edited.xlsx");
    let dn = |name: &str, refers: &str, scope: Option<u32>| DefinedName {
        name: name.into(),
        refers_to: refers.into(),
        scope: scope.map(SheetId),
        hidden: false,
    };
    let names = [
        dn("Rate", "'Old Name'!$B$2", None),
        dn("Local", "Tail!$B$2", Some(3)),
        dn("Own", "Gone!$B$2", Some(1)),
    ];
    let col = |n: &str| ListColumn {
        name: n.into(),
        ..Default::default()
    };
    let area = CellRange {
        r0: 0,
        c0: 0,
        r1: 2,
        c1: 1,
    };
    let sales = ListObject {
        name: "Sales".into(),
        sheet: SheetId(2),
        range: area,
        header_rows: 1,
        totals_rows: 0,
        columns: vec![col("Item"), col("Qty")],
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    };
    let one = |x: f64| vec![vec![], vec![Value::Empty, Value::Number(x)]];
    let data = vec![
        vec![text("Item"), text("Qty")],
        vec![text("a"), Value::Number(3.0)],
        vec![text("b"), Value::Number(4.0)],
    ];
    write_source(
        &src,
        vec![
            ("Main", one(1.0)),
            ("Gone", one(100.0)),
            ("Old Name", data),
            ("Tail", one(5.0)),
        ],
        &names,
        std::slice::from_ref(&sales),
    );
    let mut doc = open_ready(&src);
    set(&mut doc, 0, "D1", "='Old Name'!B3*Rate");
    set(&mut doc, 0, "D2", "=SUM(Gone:Tail!B2)");
    set(&mut doc, 0, "D3", "=SUM(Sales[Qty])");
    set(&mut doc, 0, "D4", "=Gone!B2+1");
    set(&mut doc, 3, "D1", "=Local*2");
    doc.insert_chart(SheetId(2), ChartKind::Column, area)
        .expect("chart");
    doc.rename_sheet(SheetId(2), "It's new").expect("rename");
    doc.delete_sheet(SheetId(1)).expect("delete");
    doc.move_sheet(SheetId(3), 1).expect("move");
    let new = doc.add_sheet(Some(SheetId(0))).expect("add");
    set(&mut doc, new.0, "A1", "='It''s new'!B2");
    let copy = doc.duplicate_sheet(SheetId(2)).expect("duplicate");
    set(&mut doc, copy.0, "B3", "40");
    set(&mut doc, copy.0, "D1", "=SUM(Sales_2[Qty])+Rate");
    let mut c = case(
        "sheets_edited.xlsx",
        &["Main", "Sheet4", "Tail", "It's new", "It's new (2)"],
    );
    save_doc(&mut doc, &dir.join(&c.file));
    c.cells
        .push(n("Main", "D1", 12.0).formula("'It''s new'!B3*Rate"));
    // The span began at `Gone`, so now at the sheet next to it. `Tail`, its end, moved before
    // that one: the sheet before `Tail` took its place, which leaves a span of one sheet.
    c.cells
        .push(n("Main", "D2", 3.0).formula("SUM('It''s new'!B2)"));
    c.cells
        .push(n("Main", "D3", 7.0).formula("SUM(Sales[Qty])"));
    // Not compared in LibreOffice: 26.2 reads `#REF!` as `#NAME?` (see `scalars`).
    c.cells.push(
        Ex::new("Main", "D4", V::E("#REF!"))
            .formula("#REF!+1")
            .no_lo(),
    );
    c.cells
        .push(n("Sheet4", "A1", 3.0).formula("'It''s new'!B2"));
    c.cells.push(n("Tail", "D1", 10.0).formula("Local*2"));
    c.cells.push(n("It's new", "B3", 4.0));
    let copy = "It's new (2)";
    c.cells.push(n(copy, "B3", 40.0));
    c.cells
        .push(n(copy, "D1", 46.0).formula("SUM(Sales_2[Qty])+Rate"));
    c.tables
        .push(("Sales_2".into(), copy.into(), "A1:B3".into()));
    c.names.push((
        "Rate".into(),
        Some(copy.into()),
        "'It''s new (2)'!$B$2".into(),
    ));
    c.charts.push((
        copy.into(),
        "barChart".into(),
        vec!["'It''s new (2)'!$B$2:$B$3".into()],
    ));
    c.tables
        .push(("Sales".into(), "It's new".into(), "A1:B3".into()));
    c.names
        .push(("Rate".into(), None, "'It''s new'!$B$2".into()));
    c.names
        .push(("Local".into(), Some("Tail".into()), "Tail!$B$2".into()));
    c.charts.push((
        "It's new".into(),
        "barChart".into(),
        vec!["'It''s new'!$B$2:$B$3".into()],
    ));
    c
}

/// A CSV with a header row saved as XLSX: numbers in every notation are numbers with a format
/// that shows them the same, what would lose digits is text, and formulas moved down with
/// their cells.
fn csv_numbers(dir: &Path) -> Case {
    let src = dir.join("_src_csv.csv");
    let numbers: [(&str, f64, &str); 12] = [
        ("5", 5.0, "General"),
        ("-3.25", -3.25, "General"),
        ("5.10", 5.1, "0.00"),
        ("\"1,234\"", 1234.0, "#,##0"),
        ("\"-1,234.50\"", -1234.5, "#,##0.00"),
        ("12%", 0.12, "0%"),
        ("\"$1,234.50\"", 1234.5, "$#,##0.00"),
        ("(7)", -7.0, "0;(0);(0)"),
        ("+8", 8.0, "+0;-0"),
        ("-0.0", 0.0, "0.0;-0.0;-0.0"),
        ("1.5E+10", 1.5e10, "0.0E+00"),
        ("123456789012345", 123456789012345.0, "0"),
    ];
    let texts = ["00123", "4111111111111111", "2024-01-31", "n/a"];
    let mut csv = String::from("kind,value\n");
    for t in numbers.iter().map(|x| x.0).chain(texts) {
        csv.push_str(&format!("x,{t}\n"));
    }
    std::fs::write(&src, csv).expect("write the CSV");
    let mut doc = open_ready(&src);
    let sheet = doc.sheets()[0].name.clone();
    set(&mut doc, 0, "D1", "=SUM(B1:B5)");
    set(&mut doc, 0, "D2", "=COUNT(B:B)");
    let mut c = case("csv_numbers.xlsx", &[&sheet]);
    save_doc(&mut doc, &dir.join(&c.file));
    c.cells.push(s(&sheet, "B1", "value"));
    for (i, (_, v, fmt)) in numbers.iter().enumerate() {
        c.cells.push(n(&sheet, &format!("B{}", i + 2), *v).fmt(fmt));
    }
    for (i, t) in texts.iter().enumerate() {
        c.cells
            .push(s(&sheet, &format!("B{}", i + 2 + numbers.len()), t));
    }
    let sum = 5.0 - 3.25 + 5.1 + 1234.0 - 1234.5;
    c.cells.push(n(&sheet, "D2", sum).formula("SUM(B2:B6)"));
    c.cells
        .push(n(&sheet, "D3", numbers.len() as f64).formula("COUNT(B:B)"));
    c
}

/// Cells at the sheet's far corners.
fn wide_tall(dir: &Path, big: bool) -> Vec<Case> {
    let mut out = Vec::new();
    // Wide: all 16384 columns of three rows.
    let src = dir.join("_src_wide.xlsx");
    let wide_rows: Vec<Vec<Value>> = (0..3)
        .map(|r| {
            (0..16384u32)
                .map(|c| Value::Number((r * 100_000 + c as u64) as f64))
                .collect()
        })
        .collect();
    write_source(&src, vec![("Wide", wide_rows)], &[], &[]);
    let mut doc = open_ready(&src);
    set(&mut doc, 0, "XFD4", "=XFA1+XFB2");
    set(&mut doc, 0, "XFD5", "=SUM(A1:XFD1)");
    let mut c = case("wide.xlsx", &["Wide"]);
    save_doc(&mut doc, &dir.join(&c.file));
    for (a, r, col) in [
        ("A1", 0u64, 0u32),
        ("XFD1", 0, 16383),
        ("XFD3", 2, 16383),
        ("AAA2", 1, 702),
        ("Z3", 2, 25),
        ("AA1", 0, 26),
    ] {
        c.cells
            .push(n("Wide", a, (r * 100_000 + col as u64) as f64));
    }
    c.cells
        .push(n("Wide", "XFD4", 16380.0 + 100_000.0 + 16381.0).formula("XFA1+XFB2"));
    let sum: f64 = (0..16384u64).map(|x| x as f64).sum();
    c.cells.push(n("Wide", "XFD5", sum).formula("SUM(A1:XFD1)"));
    c.big = false;
    out.push(c);
    if big {
        let src = dir.join("_src_tall.xlsx");
        let rows: Vec<Vec<Value>> = (0..1_048_576u64)
            .map(|r| vec![Value::Number(r as f64)])
            .collect();
        write_source(&src, vec![("Tall", rows)], &[], &[]);
        let mut doc = open_ready(&src);
        let c0 = case("tall.xlsx", &["Tall"]);
        let mut c = c0;
        save_doc(&mut doc, &dir.join(&c.file));
        for r in [0u64, 1, 65535, 65536, 1_000_000, 1_048_575] {
            c.cells.push(n("Tall", &addr_of(r, 0), r as f64));
        }
        c.big = true;
        out.push(c);
    }
    out
}

/// An existing ZIP64 fixture, loaded and re-saved by vastgrid.
fn zip64_resave(dir: &Path) -> Option<Case> {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/zip64.xlsx");
    if !fixture.exists() {
        return None;
    }
    let mut doc = open_ready(&fixture);
    let mut c = case("zip64_resave.xlsx", &[]);
    let metas = doc.sheets();
    c.sheets = metas.iter().map(|m| m.name.clone()).collect();
    save_doc(&mut doc, &dir.join(&c.file));
    c.note = "sparse sheet spanning A1:XFD1048576 (LibreOffice takes minutes to open it, so it is only run with --big); values not asserted".into();
    c.big = true;
    Some(c)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `--resave in.xlsx out.xlsx`: open and save through Document (validator (c)).
    if args.first().map(String::as_str) == Some("--resave") {
        let (Some(input), Some(output)) = (args.get(1), args.get(2)) else {
            eprintln!("usage: interop_corpus --resave <in.xlsx> <out.xlsx>");
            std::process::exit(2);
        };
        let mut doc = open_ready(Path::new(input));
        save_doc(&mut doc, Path::new(output));
        return;
    }
    let Some(out) = args.first() else {
        eprintln!("usage: interop_corpus <out-dir> [--no-big]");
        std::process::exit(2);
    };
    let big = !args.iter().any(|a| a == "--no-big");
    let dir = PathBuf::from(out);
    std::fs::create_dir_all(&dir).expect("create out dir");
    let mut cases = vec![
        scalars(&dir),
        strings(&dir),
        dates_formats(&dir),
        formulas(&dir),
        shared_and_arrays(&dir),
        implicit_intersection(&dir),
        names(&dir),
        tables(&dir),
        comments_cf(&dir),
        comments_sorted(&dir),
        x14_rules(&dir),
        charts(&dir),
        charts_edited(&dir, None, "charts_edited.xlsx"),
        charts_edited(
            &dir,
            Some([ChartKind::Area, ChartKind::Scatter, ChartKind::Column]),
            "charts_types_a.xlsx",
        ),
        charts_edited(
            &dir,
            Some([ChartKind::Scatter, ChartKind::Pie, ChartKind::Line]),
            "charts_types_b.xlsx",
        ),
        charts_edited(
            &dir,
            Some([ChartKind::Pie, ChartKind::Area, ChartKind::Bar]),
            "charts_types_c.xlsx",
        ),
        pivots(&dir),
        pivot_layouts(&dir, "layouts"),
        pivot_layouts(&dir, "years"),
        pivot_layouts(&dir, "months"),
        pivot_layouts(&dir, "bins"),
        sheets(&dir),
        sheets_edited(&dir),
        csv_numbers(&dir),
    ];
    cases.extend(wide_tall(&dir, big));
    cases.extend(zip64_resave(&dir));
    // Intermediate sources are not part of the corpus.
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("_src_") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let body: Vec<String> = cases.iter().map(Case::json).collect();
    let manifest = format!("{{\"cases\":[\n{}\n]}}\n", body.join(",\n"));
    std::fs::write(dir.join("manifest.json"), manifest).expect("write manifest");
    eprintln!("wrote {} files to {}", cases.len(), dir.display());
}
