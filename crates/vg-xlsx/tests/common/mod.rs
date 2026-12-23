//! Test helpers: build tiny XLSX packages in memory with the zip crate, read sheets back as
//! values, and an in-memory `SheetFeed` for writer tests.
#![allow(dead_code)]
use std::borrow::Cow;
use std::io::{Cursor, Write};
use std::sync::Arc;
use vg_core::{
    Cancel, Col, NoopNotifier, OutCell, Raw, Result, Row, SheetFeed, StyleId, TableSource, Value,
    WorkbookSource,
};
use vg_xlsx::{open_workbook_bytes, ReadOptions, XlsxBook};
use zip::write::SimpleFileOptions;

pub const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
pub const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// Zips `(name, content)` pairs (deflated).
pub fn zip_parts(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in parts {
        z.start_file(*name, SimpleFileOptions::default()).unwrap();
        z.write_all(data).unwrap();
    }
    z.finish().unwrap().into_inner()
}

/// A worksheet XML document around `sheet_data` (the inside of `<sheetData>`) plus `after`
/// (elements after sheetData such as mergeCells).
pub fn sheet_xml(sheet_data: &str, after: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="{NS}" xmlns:r="{NS_R}"><sheetData>{sheet_data}</sheetData>{after}</worksheet>"#
    )
}

/// Builder for a minimal but complete package.
#[derive(Default)]
pub struct Book {
    pub sheets: Vec<(String, String, Option<String>)>,
    pub sst: Option<String>,
    pub styles: Option<String>,
    pub workbook_pr: String,
    pub defined_names: String,
    pub calc_pr: String,
    pub extra_parts: Vec<(String, Vec<u8>)>,
    pub extra_overrides: String,
    pub main_content_type: Option<String>,
    pub sheet_rels: Vec<(usize, String)>,
    /// Extra `<Relationship>` elements of the workbook part.
    pub extra_wb_rels: String,
}

impl Book {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn sheet(mut self, name: &str, xml: String) -> Self {
        self.sheets.push((name.to_string(), xml, None));
        self
    }
    pub fn hidden_sheet(mut self, name: &str, xml: String, state: &str) -> Self {
        self.sheets
            .push((name.to_string(), xml, Some(state.to_string())));
        self
    }
    pub fn sst(mut self, items: &[&str]) -> Self {
        let mut s = format!(
            r#"<sst xmlns="{NS}" count="{0}" uniqueCount="{0}">"#,
            items.len()
        );
        for i in items {
            s.push_str(i);
        }
        s.push_str("</sst>");
        self.sst = Some(s);
        self
    }
    pub fn styles(mut self, xml: &str) -> Self {
        self.styles = Some(xml.to_string());
        self
    }
    pub fn build(&self) -> Vec<u8> {
        let mut ct = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/>"#,
        );
        let main = self.main_content_type.clone().unwrap_or_else(|| {
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml".into()
        });
        ct.push_str(&format!(
            r#"<Override PartName="/xl/workbook.xml" ContentType="{main}"/>"#
        ));
        let mut rels = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        );
        let mut wb = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="{NS}" xmlns:r="{NS_R}">{}<sheets>"#,
            self.workbook_pr
        );
        let mut parts: Vec<(String, Vec<u8>)> = Vec::new();
        for (i, (name, xml, state)) in self.sheets.iter().enumerate() {
            let n = i + 1;
            // Deliberately non-standard part names: the reader must follow relationships.
            let part = format!("xl/worksheets/data{n}.xml");
            ct.push_str(&format!(r#"<Override PartName="/{part}" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#));
            rels.push_str(&format!(r#"<Relationship Id="rIdS{n}" Type="{NS_R}/worksheet" Target="worksheets/data{n}.xml"/>"#));
            let st = state
                .as_ref()
                .map(|s| format!(r#" state="{s}""#))
                .unwrap_or_default();
            wb.push_str(&format!(
                r#"<sheet name="{name}" sheetId="{n}"{st} r:id="rIdS{n}"/>"#
            ));
            parts.push((part, xml.clone().into_bytes()));
        }
        wb.push_str("</sheets>");
        wb.push_str(&self.defined_names);
        wb.push_str(&self.calc_pr);
        wb.push_str("</workbook>");
        if let Some(s) = &self.sst {
            ct.push_str(r#"<Override PartName="/xl/strings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>"#);
            rels.push_str(&format!(
                r#"<Relationship Id="rIdSST" Type="{NS_R}/sharedStrings" Target="strings.xml"/>"#
            ));
            parts.push(("xl/strings.xml".into(), s.clone().into_bytes()));
        }
        if let Some(s) = &self.styles {
            ct.push_str(r#"<Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>"#);
            rels.push_str(&format!(
                r#"<Relationship Id="rIdST" Type="{NS_R}/styles" Target="styles.xml"/>"#
            ));
            parts.push(("xl/styles.xml".into(), s.clone().into_bytes()));
        }
        for (idx, r) in &self.sheet_rels {
            parts.push((
                format!("xl/worksheets/_rels/data{}.xml.rels", idx + 1),
                format!(r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{r}</Relationships>"#).into_bytes(),
            ));
        }
        rels.push_str(&self.extra_wb_rels);
        rels.push_str("</Relationships>");
        ct.push_str(&self.extra_overrides);
        ct.push_str("</Types>");
        parts.push(("xl/workbook.xml".into(), wb.into_bytes()));
        parts.push(("xl/_rels/workbook.xml.rels".into(), rels.into_bytes()));
        parts.push(("[Content_Types].xml".into(), ct.into_bytes()));
        parts.push((
            "_rels/.rels".into(),
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#.to_vec(),
        ));
        parts.extend(self.extra_parts.iter().cloned());
        let refs: Vec<(&str, &[u8])> = parts
            .iter()
            .map(|(n, d)| (n.as_str(), d.as_slice()))
            .collect();
        zip_parts(&refs)
    }
}

pub fn open(bytes: Vec<u8>) -> Result<XlsxBook> {
    open_workbook_bytes(
        bytes,
        &ReadOptions::default(),
        &Cancel::new(),
        Arc::new(NoopNotifier),
    )
}

/// Opens and waits for every sheet.
pub fn open_all(bytes: Vec<u8>) -> XlsxBook {
    let b = open(bytes).expect("open");
    b.wait_all().expect("load");
    b
}

/// Whole sheet as owned values, `rows x cols` from `info()`.
pub fn grid(t: &dyn TableSource) -> Vec<Vec<Value>> {
    let info = t.info();
    let mut out = Vec::new();
    t.read(0..info.rows, 0..info.cols, &mut |_, cells| {
        out.push(cells.iter().map(Raw::to_value).collect());
    })
    .unwrap();
    out
}

pub fn cell(t: &dyn TableSource, r: Row, c: Col) -> Value {
    let mut v = Value::Empty;
    t.read(r..r + 1, c..c + 1, &mut |_, cells| v = cells[0].to_value())
        .unwrap();
    v
}

pub fn text(s: &str) -> Value {
    Value::Text(s.into())
}

pub fn n(x: f64) -> Value {
    Value::Number(x)
}

pub fn sheet0(b: &XlsxBook) -> Arc<dyn TableSource> {
    b.sheet(0)
}

/// In-memory `SheetFeed` for writer tests.
pub struct MemFeed {
    pub name: String,
    pub header: Option<Vec<String>>,
    pub rows: Vec<Vec<(Value, Option<String>, StyleId)>>,
    pub cols: Col,
    pub widths: Vec<Option<f32>>,
    /// Array-formula anchors: (row, col, extent).
    pub arrays: Vec<(Row, Col, vg_core::ArrayFormula)>,
}

impl MemFeed {
    pub fn values(name: &str, rows: Vec<Vec<Value>>) -> MemFeed {
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0) as Col;
        MemFeed {
            name: name.into(),
            header: None,
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(|v| (v, None, 0)).collect())
                .collect(),
            cols,
            widths: Vec::new(),
            arrays: Vec::new(),
        }
    }
}

impl SheetFeed for MemFeed {
    fn name(&self) -> &str {
        &self.name
    }
    fn cols(&self) -> Col {
        self.cols
    }
    fn rows(&self) -> u64 {
        self.rows.len() as u64
    }
    fn header(&self) -> Option<Vec<String>> {
        self.header.clone()
    }
    fn col_width(&self, col: Col) -> Option<f32> {
        self.widths.get(col as usize).copied().flatten()
    }
    fn for_each_row(&self, cancel: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()> {
        let mut buf: Vec<OutCell<'_>> = Vec::new();
        for (i, r) in self.rows.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(vg_core::CoreError::Cancelled);
            }
            buf.clear();
            for (ci, (v, fml, s)) in r.iter().enumerate() {
                buf.push(OutCell {
                    value: Raw::from(v),
                    formula: fml.as_deref().map(Cow::Borrowed),
                    style: *s,
                    array: self
                        .arrays
                        .iter()
                        .find(|(ar, ac, _)| (*ar, *ac) == (i as Row, ci as Col))
                        .map(|x| x.2),
                });
            }
            f(i as Row, &buf);
        }
        Ok(())
    }
}

/// A feed generating `rows` rows procedurally (no storage): column c of row r = r * cols + c.
pub struct GenFeed {
    pub name: String,
    pub rows: u64,
    pub cols: Col,
    pub header: bool,
}

impl SheetFeed for GenFeed {
    fn name(&self) -> &str {
        &self.name
    }
    fn cols(&self) -> Col {
        self.cols
    }
    fn rows(&self) -> u64 {
        self.rows
    }
    fn header(&self) -> Option<Vec<String>> {
        self.header
            .then(|| (0..self.cols).map(|c| format!("H{c}")).collect())
    }
    fn for_each_row(&self, cancel: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()> {
        let mut buf: Vec<OutCell<'_>> = Vec::with_capacity(self.cols as usize);
        for r in 0..self.rows {
            if r % 4096 == 0 && cancel.is_cancelled() {
                return Err(vg_core::CoreError::Cancelled);
            }
            buf.clear();
            for c in 0..self.cols {
                buf.push(OutCell {
                    value: Raw::Number((r * self.cols as u64 + c as u64) as f64),
                    formula: None,
                    style: 0,
                    array: None,
                });
            }
            f(r, &buf);
        }
        Ok(())
    }
}

/// Reads one part of a zip as a string.
pub fn part(zip_bytes: &[u8], name: &str) -> String {
    let mut z = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
    let mut f = z.by_name(name).unwrap();
    let mut s = String::new();
    std::io::Read::read_to_string(&mut f, &mut s).unwrap();
    s
}

/// Every part of a zip as `(name, content)` in archive order, with the wall-clock
/// `dcterms:created`/`dcterms:modified` stamps of `docProps/core.xml` blanked: the writer stamps
/// the save time (one-second resolution), so two saves can differ there when they straddle a
/// second boundary, and the raw zip bytes with them.
pub fn parts_sans_timestamps(zip_bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut z = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
    let mut out = Vec::new();
    for i in 0..z.len() {
        let mut f = z.by_index(i).unwrap();
        let mut d = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut d).unwrap();
        if f.name() == "docProps/core.xml" {
            let mut s = String::from_utf8(d).unwrap();
            for tag in ["dcterms:created", "dcterms:modified"] {
                let open = format!("<{tag} ");
                if let Some(i) = s.find(&open) {
                    let from = i + s[i..].find('>').unwrap() + 1;
                    let to = from + s[from..].find('<').unwrap();
                    s.replace_range(from..to, "");
                }
            }
            d = s.into_bytes();
        }
        out.push((f.name().to_string(), d));
    }
    out
}

/// Asserts two saved packages hold the same parts, in the same order, with the same content
/// (ignoring the save-time stamps; see [`parts_sans_timestamps`]).
pub fn assert_same_parts(a: &[u8], b: &[u8]) {
    let (a, b) = (parts_sans_timestamps(a), parts_sans_timestamps(b));
    let names = |v: &[(String, Vec<u8>)]| v.iter().map(|p| p.0.clone()).collect::<Vec<_>>();
    assert_eq!(names(&a), names(&b), "part names/order differ");
    for (x, y) in a.iter().zip(&b) {
        assert!(x.1 == y.1, "part {} differs", x.0);
    }
}

/// Rewrites `xl/_rels/workbook.xml.rels` of a `Book` package to add the sheetMetadata rel.
pub fn add_metadata_rel(bytes: Vec<u8>) -> Vec<u8> {
    use std::io::Read;
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut parts: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..z.len() {
        let mut f = z.by_index(i).unwrap();
        let mut d = Vec::new();
        f.read_to_end(&mut d).unwrap();
        if f.name() == "xl/_rels/workbook.xml.rels" {
            let s = String::from_utf8(d).unwrap().replace(
                "</Relationships>",
                &format!(r#"<Relationship Id="rIdMD" Type="{NS_R}/sheetMetadata" Target="metadata.xml"/></Relationships>"#),
            );
            d = s.into_bytes();
        }
        parts.push((f.name().to_string(), d));
    }
    let refs: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    zip_parts(&refs)
}
