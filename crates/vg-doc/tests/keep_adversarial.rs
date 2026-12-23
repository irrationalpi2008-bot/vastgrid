//! Adversarial review regression: row edits below the file's last row do not mark the sheet as
//! moved, so comments / conditional formats anchored below the data keep stale addresses.
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, NoopNotifier, Notifier, SheetId};
use vg_doc::{DocEvent, Document, JobResult, SaveFormat, SaveScope};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

/// Data in A1:A3; a comment on A5 and a conditional format on A5:A6 (below the data).
fn write_source(path: &std::path::Path) {
    let comments = format!(
        r#"<comments xmlns="{NS}"><authors><author>A</author></authors><commentList><comment ref="A5" authorId="0"><text><t>hi</t></text></comment></commentList></comments>"#
    );
    let vml = r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shape id="s1"><x:ClientData ObjectType="Note"><x:Row>4</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>"##.to_string();
    let cf = r#"<conditionalFormatting sqref="A5:A6"><cfRule type="expression" priority="1"><formula>TRUE</formula></cfRule></conditionalFormatting>"#;
    let sheet = format!(
        r#"<worksheet xmlns="{NS}" xmlns:r="{NS_R}"><sheetData><row r="1"><c r="A1"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row><row r="3"><c r="A3"><v>3</v></c></row></sheetData>{cf}<legacyDrawing r:id="rId1"/></worksheet>"#
    );
    let rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../comments1.xml"/></Relationships>"#
    );
    let wb = format!(
        r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets><sheet name="A" sheetId="1" r:id="rId1"/></sheets></workbook>"#
    );
    let wb_rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#
    );
    let ct = r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="vml" ContentType="application/vnd.openxmlformats-officedocument.vmlDrawing"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/comments1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml"/></Types>"#.to_string();
    let root = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
    );
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, data) in [
        ("[Content_Types].xml", ct),
        ("_rels/.rels", root),
        ("xl/workbook.xml", wb),
        ("xl/_rels/workbook.xml.rels", wb_rels),
        ("xl/worksheets/sheet1.xml", sheet),
        ("xl/worksheets/_rels/sheet1.xml.rels", rels),
        ("xl/comments1.xml", comments),
        ("xl/drawings/vmlDrawing1.vml", vml),
    ] {
        z.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(data.as_bytes()).unwrap();
    }
    z.finish().unwrap();
}

fn wait_loaded(doc: &Document) {
    let g = doc.grid(SheetId(0));
    let start = Instant::now();
    while !g.shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn inserting_rows_below_the_data_moves_or_reports_comments_and_formats() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc);
    // Two rows inserted before row 4 (0-based 3): A5 is now A7 in Excel's eyes.
    // A value typed below the data (A7) makes the rows below the file's end real rows.
    doc.set_cell(SheetId(0), 6, 0, "x").unwrap();
    doc.insert_rows(SheetId(0), 3, 2).unwrap();
    assert!(doc.is_dirty());
    let d = doc.dropped_on_save();
    let out = dir.path().join("out.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    let start = Instant::now();
    'w: loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    assert!(matches!(result, JobResult::Saved(_)), "{result:?}");
                    break 'w;
                }
            }
        }
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
    let b = vg_xlsx::open_workbook(
        &out,
        &vg_xlsx::ReadOptions::default(),
        &Cancel::new(),
        noop(),
    )
    .unwrap();
    b.wait_all().unwrap();
    // The typed value moved down with the inserted rows (A7 -> A9) ...
    let t = vg_core::WorkbookSource::sheet(&b, 0);
    eprintln!("rows in saved sheet: {}", t.info().rows);
    assert_eq!(t.info().rows, 9);
    let k = b.kept_parts();
    let reported =
        d.iter().any(|f| f.contains("comments")) && d.iter().any(|f| f.contains("conditional"));
    let stale_comment = k.sheets[0]
        .comments
        .as_ref()
        .is_some_and(|c| String::from_utf8_lossy(&c.comments).contains(r#"ref="A5""#));
    let stale_cf = k.sheets[0]
        .cond_formats
        .as_ref()
        .is_some_and(|c| String::from_utf8_lossy(c).contains(r#"sqref="A5:A6""#));
    assert!(
        reported || !(stale_comment || stale_cf),
        "rows inserted above A5 but the comment/format stayed on A5 and nothing was reported: dropped={d:?}"
    );
}
