//! XLSX -> XLSX saves carry cell comments and conditional formatting over, and
//! `Document::dropped_on_save` lists exactly what is lost anyway.
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, NoopNotifier, Notifier, SheetId};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const COMMENTS: &str = r#"<comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><authors><author>A</author></authors><commentList><comment ref="A1" authorId="0"><text><t>hi</t></text></comment></commentList></comments>"#;
const VML: &str = r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shape id="s1" type="#_x0000_t202"><x:ClientData ObjectType="Note"><x:Row>0</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>"##;
const CF: &str = r#"<conditionalFormatting sqref="A1:A3"><cfRule type="cellIs" dxfId="0" priority="1" operator="greaterThan"><formula>1</formula></cfRule></conditionalFormatting>"#;
const STYLES: &str = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="1"><font><sz val="11"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs><dxfs count="1"><dxf><font><b/></font></dxf></dxfs></styleSheet>"#;

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

/// Two sheets "A" and "B", both with comments on A1 and conditional formatting on A1:A3.
fn write_source(path: &std::path::Path) {
    write_source_ext(path, "", "", &[]);
}

/// `data_validation`: sheet XML placed between the conditional formats and the legacy drawing;
/// `ct` / `parts`: extra content-type overrides and package parts; every sheet also gets a
/// relationship to a `drawing` part when `parts` is not empty.
fn write_source_ext(
    path: &std::path::Path,
    data_validation: &str,
    ct: &str,
    parts: &[(&str, &str)],
) {
    write_source_full(path, data_validation, ct, parts, CF);
}

/// Like [`write_source_ext`], with `cf_b` as sheet B's conditional formatting.
fn write_source_full(
    path: &std::path::Path,
    data_validation: &str,
    ct: &str,
    parts: &[(&str, &str)],
    cf_b: &str,
) {
    let sheet = format!(
        r#"<worksheet xmlns="{NS}" xmlns:r="{NS_R}"><sheetData><row r="1"><c r="A1"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row><row r="3"><c r="A3"><v>3</v></c></row></sheetData>{CF}{data_validation}<legacyDrawing r:id="rId1"/></worksheet>"#
    );
    let rels = |n: u32| {
        format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/vmlDrawing{n}.vml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../comments{n}.xml"/></Relationships>"#
        )
    };
    let wb = format!(
        r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets><sheet name="A" sheetId="1" r:id="rId1"/><sheet name="B" sheetId="2" r:id="rId2"/></sheets></workbook>"#
    );
    let wb_rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="{NS_R}/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="{NS_R}/styles" Target="styles.xml"/></Relationships>"#
    );
    let ct = format!(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="vml" ContentType="application/vnd.openxmlformats-officedocument.vmlDrawing"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/><Override PartName="/xl/comments1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml"/><Override PartName="/xl/comments2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml"/>{ct}</Types>"#
    );
    let root = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
    );
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, data) in [
        ("[Content_Types].xml", ct),
        ("_rels/.rels", root),
        ("xl/workbook.xml", wb),
        ("xl/_rels/workbook.xml.rels", wb_rels),
        ("xl/styles.xml", STYLES.to_string()),
        ("xl/worksheets/sheet1.xml", sheet.clone()),
        ("xl/worksheets/sheet2.xml", sheet.replace(CF, cf_b)),
        ("xl/worksheets/_rels/sheet1.xml.rels", rels(1)),
        ("xl/worksheets/_rels/sheet2.xml.rels", rels(2)),
        ("xl/comments1.xml", COMMENTS.to_string()),
        ("xl/comments2.xml", COMMENTS.to_string()),
        ("xl/drawings/vmlDrawing1.vml", VML.to_string()),
        ("xl/drawings/vmlDrawing2.vml", VML.to_string()),
    ] {
        z.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(data.as_bytes()).unwrap();
    }
    for (name, data) in parts {
        z.start_file(*name, zip::write::SimpleFileOptions::default())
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

fn wait_loaded(doc: &Document, sheet: u32) {
    let g = doc.grid(SheetId(sheet));
    let start = Instant::now();
    while !g.shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn kept(path: &std::path::Path) -> Arc<vg_xlsx::KeptParts> {
    let b = vg_xlsx::open_workbook(
        path,
        &vg_xlsx::ReadOptions::default(),
        &Cancel::new(),
        noop(),
    )
    .unwrap();
    b.kept_parts()
}

fn save(doc: &mut Document, out: &std::path::Path) {
    let id = doc.save(out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(doc, id), JobResult::Saved(_)));
}

#[test]
fn comments_and_conditional_formats_survive_an_edit_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = Document::open(&src, noop()).unwrap();
    assert!(
        doc.dropped_on_save().is_empty(),
        "nothing is lost: {:?}",
        doc.dropped_on_save()
    );
    doc.set_cell(SheetId(0), 1, 1, "x").unwrap(); // a plain cell edit, no structural change
    assert!(doc.dropped_on_save().is_empty());
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    for i in 0..2 {
        assert!(k.has_comments(i) && k.has_cond_formats(i), "sheet {i}");
    }
    assert_eq!(k.dxfs.len(), 1);
    // The saved document keeps reporting nothing, and saves again the same way.
    assert!(doc.dropped_on_save().is_empty());
    let out2 = dir.path().join("out2.xlsx");
    save(&mut doc, &out2);
    assert!(kept(&out2).has_comments(0));
}

fn comment_refs(k: &vg_xlsx::KeptParts, sheet: usize) -> String {
    let c = k.sheets[sheet].comments.as_ref().expect("comments");
    String::from_utf8_lossy(&c.comments).into_owned()
}

#[test]
fn structural_edits_move_that_sheets_comments_and_formats() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = Document::open(&src, noop()).unwrap();
    // Structural edits need every sheet loaded.
    wait_loaded(&doc, 0);
    wait_loaded(&doc, 1);
    doc.insert_rows(SheetId(0), 0, 1).unwrap();
    assert!(
        doc.dropped_on_save().is_empty(),
        "they follow the edit: {:?}",
        doc.dropped_on_save()
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert!(k.has_comments(0) && k.has_cond_formats(0));
    assert!(comment_refs(&k, 0).contains(r#"ref="A2""#));
    let cf = String::from_utf8_lossy(k.sheets[0].cond_formats.as_ref().unwrap()).into_owned();
    assert!(cf.contains(r#"sqref="A2:A4""#), "{cf}");
    // Sheet B did not move.
    assert!(comment_refs(&k, 1).contains(r#"ref="A1""#));
    let cf = String::from_utf8_lossy(k.sheets[1].cond_formats.as_ref().unwrap()).into_owned();
    assert!(cf.contains(r#"sqref="A1:A3""#), "{cf}");
    assert!(k.dxfs.len() == 1);
}

#[test]
fn deleting_the_commented_row_drops_the_comment_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    wait_loaded(&doc, 1);
    doc.delete_rows(SheetId(0), 0, 1).unwrap();
    let d = doc.dropped_on_save();
    assert_eq!(
        d,
        ["comments on A (their cells were deleted, or rows or columns moved where they could not be followed)"],
        "the format shrinks to A1:A2 and stays"
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert!(!k.has_comments(0), "sheet A lost its only comment");
    assert!(k.has_cond_formats(0) && k.has_comments(1) && k.has_cond_formats(1));
}

#[test]
fn exporting_a_view_does_not_carry_addresses_over() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    wait_loaded(&doc, 1);
    // An untouched file is copied as it is; an edited one is rewritten, in view order.
    doc.set_cell(SheetId(0), 1, 1, "x").unwrap();
    let out = dir.path().join("view.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::CurrentView);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let k = kept(&out);
    assert!(!k.has_comments(0) && !k.has_cond_formats(0));
}

#[test]
fn what_cannot_be_carried_over_is_listed_before_saving() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    let dv = r#"<dataValidations count="1"><dataValidation type="list" sqref="B1"><formula1>"a,b"</formula1></dataValidation></dataValidations>"#;
    let ct = concat!(
        r#"<Override PartName="/xl/charts/chart1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawingml.chart+xml"/>"#,
        r#"<Override PartName="/xl/pivotTables/pivotTable1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotTable+xml"/>"#,
        r#"<Override PartName="/xl/vbaProject.bin" ContentType="application/vnd.ms-office.vbaProject"/>"#
    );
    write_source_ext(
        &src,
        dv,
        ct,
        &[
            ("xl/charts/chart1.xml", "<x/>"),
            ("xl/pivotTables/pivotTable1.xml", "<x/>"),
            ("xl/vbaProject.bin", "x"),
            ("xl/media/image1.png", "x"),
        ],
    );
    let doc = Document::open(&src, noop()).unwrap();
    let d = doc.dropped_on_save();
    for want in ["1 chart", "1 image", "1 pivot table", "VBA macros"] {
        assert!(d.iter().any(|f| f == want), "missing {want:?} in {d:?}");
    }
    // Comments, conditional formats and data validation are carried over, so they are not on
    // the list.
    assert!(
        !d.iter().any(|f| f.contains("comments")
            || f.contains("conditional")
            || f.contains("data validation")),
        "{d:?}"
    );
}

#[test]
fn undoing_a_structural_edit_gives_the_comments_and_formats_back() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    wait_loaded(&doc, 1);
    doc.delete_rows(SheetId(0), 0, 1).unwrap();
    assert!(!doc.dropped_on_save().is_empty());
    doc.undo();
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    doc.redo();
    assert!(!doc.dropped_on_save().is_empty());
    doc.undo();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert!(comment_refs(&k, 0).contains(r#"ref="A1""#));
}

#[test]
fn a_format_that_mentions_another_sheet_is_dropped_when_that_sheet_moves() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    let cross = CF.replace("<formula>1</formula>", "<formula>A!$B$5&gt;0</formula>");
    write_source_full(&src, "", "", &[], &cross);
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    wait_loaded(&doc, 1);
    assert!(doc.dropped_on_save().is_empty());
    doc.insert_rows(SheetId(0), 0, 1).unwrap();
    let d = doc.dropped_on_save();
    assert!(
        d.iter()
            .any(|f| f.starts_with("conditional formatting on B (it refers to another sheet")),
        "{d:?}"
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert!(!k.has_cond_formats(1), "B's format mentions A");
    assert!(k.has_comments(1), "B's comments are untouched");
}

#[test]
fn counter_partial_undo_below_data() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    wait_loaded(&doc, 1);
    // The first edit deletes the commented row; the others are far below the data.
    doc.delete_rows(SheetId(0), 0, 1).unwrap();
    doc.insert_rows(SheetId(0), 10, 1).unwrap();
    doc.delete_rows(SheetId(0), 20, 2).unwrap();
    doc.insert_cols(SheetId(0), 30, 1).unwrap();
    assert!(!doc.dropped_on_save().is_empty());
    doc.undo();
    doc.undo();
    doc.undo();
    assert!(!doc.dropped_on_save().is_empty(), "one edit still applied");
    doc.undo();
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    doc.redo();
    assert!(!doc.dropped_on_save().is_empty());
    doc.undo();
    // Save after all undone: comments and formats are where they were.
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert!(k.has_comments(0) && k.has_cond_formats(0));
    assert!(comment_refs(&k, 0).contains(r#"ref="A1""#));
}
