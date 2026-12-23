//! What is tied to the cell addresses of a sheet that an XLSX save splits into worksheets:
//! comments, conditional formats, defined names, an Excel table, and formulas of other
//! sheets that refer into the split sheet. None of it can follow its rows into the worksheet
//! they land on, so it is left out of the file and listed in the confirmation
//! (`Document::split_on_save`), never written at addresses that mean something else.
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{CellWindow, Col, NoopNotifier, SheetId};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const STYLES: &str = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="1"><font><sz val="11"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs><dxfs count="1"><dxf><font><b/></font></dxf></dxfs></styleSheet>"#;

/// Rows per worksheet in these tests (the real limit is 1,048,576).
const LIMIT: u64 = 10;

/// "Big": A1:A31 = 1..=31, a table TBig over C1:C31 (header `v`, values 1..=30), a note on
/// A20 and a conditional format on A1:A25. "Other": formulas into Big, TBig and the names.
/// Names: `Rng` = Big!$A$1:$A$25 (reaches past the first worksheet), `Near` = Big!$A$1:$A$5.
fn write_source(path: &Path) {
    let mut rows = String::new();
    for r in 1..=31u32 {
        let c = if r == 1 {
            r#"<c r="C1" t="inlineStr"><is><t>v</t></is></c>"#.to_string()
        } else {
            format!(r#"<c r="C{r}"><v>{}</v></c>"#, r - 1)
        };
        rows.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c>{c}</row>"#
        ));
    }
    let big = format!(
        r#"<worksheet xmlns="{NS}" xmlns:r="{NS_R}"><sheetData>{rows}</sheetData><conditionalFormatting sqref="A1:A25"><cfRule type="expression" dxfId="0" priority="1"><formula>MOD(ROW(),2)=0</formula></cfRule></conditionalFormatting><legacyDrawing r:id="rId1"/><tableParts count="1"><tablePart r:id="rId3"/></tableParts></worksheet>"#
    );
    let other = format!(
        r#"<worksheet xmlns="{NS}"><sheetData><row r="1"><c r="A1"><f>Big!A20</f><v>20</v></c></row><row r="2"><c r="A2"><f>SUM(TBig[v])</f><v>465</v></c></row><row r="3"><c r="A3"><f>Big!A2</f><v>2</v></c></row><row r="4"><c r="A4"><f>SUM(Rng)</f><v>325</v></c></row><row r="5"><c r="A5"><f>SUM(Near)</f><v>15</v></c></row></sheetData></worksheet>"#
    );
    let rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../comments1.xml"/><Relationship Id="rId3" Type="{NS_R}/table" Target="../tables/table1.xml"/></Relationships>"#
    );
    let wb = format!(
        r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets><sheet name="Big" sheetId="1" r:id="rId1"/><sheet name="Other" sheetId="2" r:id="rId2"/></sheets><definedNames><definedName name="Near">Big!$A$1:$A$5</definedName><definedName name="Rng">Big!$A$1:$A$25</definedName></definedNames></workbook>"#
    );
    let wb_rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="{NS_R}/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="{NS_R}/styles" Target="styles.xml"/></Relationships>"#
    );
    let ct = r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="vml" ContentType="application/vnd.openxmlformats-officedocument.vmlDrawing"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/><Override PartName="/xl/comments1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml"/><Override PartName="/xl/tables/table1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml"/></Types>"#;
    let root = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
    );
    let comments = format!(
        r#"<comments xmlns="{NS}"><authors><author>Ann</author></authors><commentList><comment ref="A20" authorId="0"><text><t>twenty</t></text></comment></commentList></comments>"#
    );
    let vml = r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shape id="_x0000_s1025" type="#_x0000_t202"><x:ClientData ObjectType="Note"><x:Anchor>1, 15, 19, 2, 3, 15, 23, 16</x:Anchor><x:Row>19</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>"##;
    let table = format!(
        r#"<table xmlns="{NS}" id="1" name="TBig" displayName="TBig" ref="C1:C31"><tableColumns count="1"><tableColumn id="1" name="v"/></tableColumns></table>"#
    );
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, data) in [
        ("[Content_Types].xml", ct.to_string()),
        ("_rels/.rels", root),
        ("xl/workbook.xml", wb),
        ("xl/_rels/workbook.xml.rels", wb_rels),
        ("xl/styles.xml", STYLES.to_string()),
        ("xl/worksheets/sheet1.xml", big),
        ("xl/worksheets/sheet2.xml", other),
        ("xl/worksheets/_rels/sheet1.xml.rels", rels),
        ("xl/comments1.xml", comments),
        ("xl/drawings/vmlDrawing1.vml", vml.to_string()),
        ("xl/tables/table1.xml", table),
    ] {
        z.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(data.as_bytes()).unwrap();
    }
    z.finish().unwrap();
}

fn wait_job(doc: &mut Document, id: JobId) -> JobResult {
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    return result;
                }
            }
        }
        assert!(start.elapsed() < Duration::from_secs(60), "job timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Opens the source and waits until its sheets, formulas and kept parts are ready.
fn open_ready(path: &Path) -> Document {
    let mut doc = Document::open(path, Arc::new(NoopNotifier)).unwrap();
    let start = Instant::now();
    loop {
        doc.poll();
        let loaded = (0..2).all(|s| doc.grid(SheetId(s)).shape().rows_exact);
        if loaded && doc.source_formulas_ready() && doc.dropped_on_save_ready() {
            return doc;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "load timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn text(doc: &Document, sheet: SheetId, row: u64, col: Col) -> String {
    let g = doc.grid(sheet);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
}

fn zip_text(path: &Path, name: &str) -> Option<String> {
    let mut z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut f = z.by_name(name).ok()?;
    let mut s = String::new();
    f.read_to_string(&mut s).unwrap();
    Some(s)
}

fn has_entry(path: &Path, prefix: &str) -> bool {
    let z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let found = z.file_names().any(|n| n.starts_with(prefix));
    found
}

#[test]
fn the_confirmation_lists_everything_the_split_cannot_keep() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = open_ready(&src);
    assert!(doc.split_on_save().is_empty(), "31 rows fit the real limit");
    doc.set_xlsx_row_limit(LIMIT);
    let notes = doc.split_on_save();
    let all = notes.join("\n");
    assert_eq!(
        notes[0],
        "Big has 31 rows; it will be saved as 4 worksheets"
    );
    assert!(
        all.contains("Big: comments, conditional formatting are not saved"),
        "{all}"
    );
    assert!(
        all.contains("defined names that refer to rows past the first worksheet")
            && all.contains("Rng"),
        "{all}"
    );
    assert!(
        !all.contains("Near"),
        "a name inside the first worksheet is kept: {all}"
    );
    assert!(
        all.contains("table 'TBig' on Big does not fit its first worksheet"),
        "{all}"
    );
    // Formulas of the other sheet.
    assert!(
        all.contains("Other: formulas refer to rows of Big past its first worksheet"),
        "{all}"
    );
    assert!(
        all.contains("Other: formulas use the name Rng, which is not saved"),
        "{all}"
    );
    assert!(
        all.contains("Other: formulas read the table TBig, which is not saved"),
        "{all}"
    );
}

#[test]
fn what_cannot_follow_the_split_is_left_out_of_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = open_ready(&src);
    doc.set_xlsx_row_limit(LIMIT);
    // An edit, so that the save writes the workbook instead of copying the file.
    doc.set_cell(SheetId(1), 5, 0, "7").unwrap();
    let out = dir.path().join("out.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let wb = zip_text(&out, "xl/workbook.xml").unwrap();
    assert!(wb.contains(r#"name="Big (4)""#), "{wb}");
    assert!(
        wb.contains(r#"name="Near""#),
        "a name inside part 1 stays: {wb}"
    );
    assert!(!wb.contains(r#"name="Rng""#), "{wb}");
    assert!(
        !has_entry(&out, "xl/tables/"),
        "the table does not fit part 1"
    );
    assert!(
        !has_entry(&out, "xl/comments"),
        "no note at a stale address"
    );
    for n in 1..=4 {
        let sheet = zip_text(&out, &format!("xl/worksheets/sheet{n}.xml")).unwrap();
        assert!(!sheet.contains("conditionalFormatting"), "part {n}");
        assert!(!sheet.contains("legacyDrawing"), "part {n}");
        assert!(!sheet.contains("tablePart"), "part {n}");
    }
    // The formula reading the dropped table is saved as its value, not left dangling.
    let other = zip_text(&out, "xl/worksheets/sheet5.xml").unwrap();
    assert!(!other.contains("TBig"), "{other}");
    assert!(other.contains("<v>465</v>"), "{other}");
}

#[test]
fn an_unsplit_save_keeps_them_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = open_ready(&src);
    // Nothing splits at the real limit: note, conditional format, name and table stay.
    assert!(doc.split_on_save().is_empty());
    doc.set_cell(SheetId(1), 5, 0, "7").unwrap();
    let out = dir.path().join("out.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let wb = zip_text(&out, "xl/workbook.xml").unwrap();
    assert!(
        wb.contains(r#"name="Rng""#) && wb.contains(r#"name="Near""#),
        "{wb}"
    );
    assert!(has_entry(&out, "xl/tables/"));
    assert!(has_entry(&out, "xl/comments"));
    assert!(zip_text(&out, "xl/worksheets/sheet1.xml")
        .unwrap()
        .contains("conditionalFormatting"));
    // Keep `text` used: the reopened first sheet still holds its data.
    let start = Instant::now();
    while !doc.grid(SheetId(0)).shape().rows_exact {
        doc.poll();
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(text(&doc, SheetId(0), 19, 0), "20");
}
