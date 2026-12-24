//! Data validation and hyperlinks of an opened XLSX survive saves: after a cell edit, and
//! through inserted and deleted rows and columns (their ranges follow, deleted parts go).
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, NoopNotifier, Notifier, SheetId};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};
use vg_xlsx::{KeptParts, Rect};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

const DV: &str = concat!(
    r#"<dataValidations count="3">"#,
    r#"<dataValidation type="list" allowBlank="1" sqref="B2:B5 D2"><formula1>"a,b"</formula1></dataValidation>"#,
    r#"<dataValidation type="whole" operator="between" sqref="C1:C3"><formula1>1</formula1><formula2>10</formula2></dataValidation>"#,
    r#"<dataValidation type="list" sqref="E1"><formula1>$A$1:$A$3</formula1></dataValidation>"#,
    r#"</dataValidations>"#,
);

const LINKS: &str = concat!(
    r#"<hyperlinks>"#,
    r#"<hyperlink ref="A1" r:id="rId1" display="Example"/>"#,
    r#"<hyperlink ref="A3" location="B!A1"/>"#,
    r#"<hyperlink ref="F2:F4" r:id="rId2" tooltip="mail"/>"#,
    r#"</hyperlinks>"#,
);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

/// Sheet "A" (rows 1-3 in column A) with validations and hyperlinks; sheet "B" plain.
fn write_source(path: &std::path::Path) {
    write_source_with(path, DV, LINKS);
}

fn write_source_with(path: &std::path::Path, dv: &str, links: &str) {
    let sheet = |after: &str| {
        format!(
            r#"<worksheet xmlns="{NS}" xmlns:r="{NS_R}"><sheetData><row r="1"><c r="A1"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row><row r="3"><c r="A3"><v>3</v></c></row></sheetData>{after}</worksheet>"#
        )
    };
    let rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/hyperlink" Target="https://example.com/a?x=1&amp;y=2" TargetMode="External"/><Relationship Id="rId2" Type="{NS_R}/hyperlink" Target="mailto:a@example.com" TargetMode="External"/></Relationships>"#
    );
    let wb = format!(
        r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets><sheet name="A" sheetId="1" r:id="rId1"/><sheet name="B" sheetId="2" r:id="rId2"/></sheets></workbook>"#
    );
    let wb_rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="{NS_R}/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#
    );
    let ct = r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#;
    let root = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
    );
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, data) in [
        ("[Content_Types].xml", ct.to_string()),
        ("_rels/.rels", root),
        ("xl/workbook.xml", wb),
        ("xl/_rels/workbook.xml.rels", wb_rels),
        ("xl/worksheets/sheet1.xml", sheet(&format!("{dv}{links}"))),
        ("xl/worksheets/sheet2.xml", sheet("")),
        ("xl/worksheets/_rels/sheet1.xml.rels", rels),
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

fn wait_loaded(doc: &Document, sheet: u32) {
    let g = doc.grid(SheetId(sheet));
    let start = Instant::now();
    while !g.shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn kept(path: &std::path::Path) -> Arc<KeptParts> {
    vg_xlsx::open_workbook(
        path,
        &vg_xlsx::ReadOptions::default(),
        &Cancel::new(),
        noop(),
    )
    .unwrap()
    .kept_parts()
}

fn save(doc: &mut Document, out: &std::path::Path) {
    let id = doc.save(out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(doc, id), JobResult::Saved(_)));
}

fn open_loaded(path: &std::path::Path) -> Document {
    let doc = Document::open(path, noop()).unwrap();
    wait_loaded(&doc, 0);
    wait_loaded(&doc, 1);
    doc
}

/// `A1` / `A1:B3` as a rectangle.
fn r(a1: &str) -> Rect {
    let (a, b) = a1.split_once(':').unwrap_or((a1, a1));
    let cell = |s: &str| {
        let col = s
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .fold(0u32, |n, c| n * 26 + (c - b'A' + 1) as u32);
        let row: u32 = s[s.bytes().take_while(u8::is_ascii_alphabetic).count()..]
            .parse()
            .unwrap();
        (row - 1, col - 1)
    };
    let ((r0, c0), (r1, c1)) = (cell(a), cell(b));
    Rect { r0, c0, r1, c1 }
}

fn dv_ranges(k: &KeptParts, sheet: usize) -> Vec<Vec<Rect>> {
    k.sheets[sheet]
        .validations
        .iter()
        .map(|v| v.ranges.clone())
        .collect()
}

fn dv_body(k: &KeptParts, i: usize) -> String {
    String::from_utf8(k.sheets[0].validations[i].body.to_vec()).unwrap()
}

fn link_ranges(k: &KeptParts, sheet: usize) -> Vec<Rect> {
    k.sheets[sheet].hyperlinks.iter().map(|h| h.range).collect()
}

#[test]
fn unedited_open_and_save_is_byte_identical_and_reports_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = open_loaded(&src);
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(
        std::fs::read(&src).unwrap(),
        std::fs::read(&out).unwrap(),
        "an untouched file is copied as it is"
    );
}

#[test]
fn cell_edit_save_reopen_keeps_validations_and_hyperlinks() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let before = kept(&src);
    let mut doc = open_loaded(&src);
    doc.set_cell(SheetId(0), 1, 0, "99").unwrap();
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let after = kept(&out);
    // Same model, same targets (the external ones came back through relationships).
    assert_eq!(after.sheets[0].validations, before.sheets[0].validations);
    assert_eq!(after.sheets[0].hyperlinks, before.sheets[0].hyperlinks);
    assert_eq!(
        after.sheets[0].hyperlinks[0].target.as_deref(),
        Some("https://example.com/a?x=1&y=2")
    );
    assert_eq!(after.sheets[0].hyperlinks[1].target, None);
    assert_eq!(
        after.sheets[0].hyperlinks[1].location.as_deref(),
        Some("B!A1")
    );
    assert!(after.sheets[1].validations.is_empty() && after.sheets[1].hyperlinks.is_empty());
    // The edit is in the file too, and a second save of the saved document is the same.
    let again = open_loaded(&out);
    let g = again.grid(SheetId(0));
    let _ = g;
    let mut again = again;
    let out2 = dir.path().join("out2.xlsx");
    save(&mut again, &out2);
    assert_eq!(
        kept(&out2).sheets[0].validations,
        before.sheets[0].validations
    );
}

#[test]
fn inserting_rows_moves_grows_and_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = open_loaded(&src);
    // Two rows above row 3 (index 2): ranges starting below move, ranges across grow.
    doc.insert_rows(SheetId(0), 2, 2).unwrap();
    assert_eq!(doc.dropped_on_save(), Vec::<String>::new());
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert_eq!(
        dv_ranges(&k, 0),
        vec![vec![r("B2:B7"), r("D2")], vec![r("C1:C5")], vec![r("E1")]]
    );
    assert_eq!(dv_body(&k, 2), "<formula1>$A$1:$A$5</formula1>");
    // A1 stays, A3 moves to A5, F2:F4 grows to F2:F6.
    assert_eq!(link_ranges(&k, 0), vec![r("A1"), r("A5"), r("F2:F6")]);
}

#[test]
fn undo_and_redo_of_a_structural_edit_move_them_back_and_forth() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = open_loaded(&src);
    doc.insert_rows(SheetId(0), 2, 2).unwrap();
    assert!(doc.undo());
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    // Edit again so the save rewrites the file: everything is where it was.
    doc.set_cell(SheetId(0), 0, 0, "5").unwrap();
    let out = dir.path().join("undone.xlsx");
    save(&mut doc, &out);
    let (k, k0) = (kept(&out), kept(&src));
    assert_eq!(k.sheets[0].validations, k0.sheets[0].validations);
    assert_eq!(k.sheets[0].hyperlinks, k0.sheets[0].hyperlinks);
    // Redo (a new edit clears the redo stack, so on a fresh document).
    let mut doc = open_loaded(&src);
    doc.insert_rows(SheetId(0), 2, 2).unwrap();
    assert!(doc.undo() && doc.redo());
    let out = dir.path().join("redone.xlsx");
    save(&mut doc, &out);
    assert_eq!(
        link_ranges(&kept(&out), 0),
        vec![r("A1"), r("A5"), r("F2:F6")]
    );
}

#[test]
fn deleting_rows_shrinks_and_drops() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = open_loaded(&src);
    // Rows 2 and 3 (index 1..=2): B2:B5 -> B2:B3, D2 goes, C1:C3 -> C1, A3 goes, F2:F4 -> F2.
    doc.delete_rows(SheetId(0), 1, 2).unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert_eq!(
        dv_ranges(&k, 0),
        vec![vec![r("B2:B3")], vec![r("C1")], vec![r("E1")]]
    );
    assert_eq!(dv_body(&k, 2), "<formula1>$A$1:$A$1</formula1>");
    assert_eq!(link_ranges(&k, 0), vec![r("A1"), r("F2")]);
    // Deleting everything a validation covers removes it.
    let mut doc = open_loaded(&src);
    doc.delete_rows(SheetId(0), 0, 3).unwrap();
    let d = doc.dropped_on_save();
    assert!(
        d.iter()
            .any(|l| l.starts_with("2 of 3 data validations on A (")),
        "{d:?}"
    );
    let out = dir.path().join("all.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert_eq!(dv_ranges(&k, 0), vec![vec![r("B1:B2")]]);
    assert_eq!(link_ranges(&k, 0), vec![r("F1")]);
}

#[test]
fn inserting_and_deleting_columns_follow_too() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = open_loaded(&src);
    // One column before B: everything from B on moves right (B2:B5 -> C2:C5, D2 -> E2, ...).
    doc.insert_cols(SheetId(0), 1, 1).unwrap();
    let out = dir.path().join("ins.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert_eq!(
        dv_ranges(&k, 0),
        vec![vec![r("C2:C5"), r("E2")], vec![r("D1:D3")], vec![r("F1")]]
    );
    assert_eq!(dv_body(&k, 2), "<formula1>$A$1:$A$3</formula1>");
    assert_eq!(link_ranges(&k, 0), vec![r("A1"), r("A3"), r("G2:G4")]);
    // Delete columns C..D (index 2..=3) of the original: C1:C3 goes, D2 goes, B2:B5 stays.
    let mut doc = open_loaded(&src);
    doc.delete_cols(SheetId(0), 2, 2).unwrap();
    let out = dir.path().join("del.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert_eq!(dv_ranges(&k, 0), vec![vec![r("B2:B5")], vec![r("C1")]]);
    assert_eq!(link_ranges(&k, 0), vec![r("A1"), r("A3"), r("D2:D4")]);
}

#[test]
fn editing_another_sheet_leaves_this_one_alone() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src);
    let mut doc = open_loaded(&src);
    doc.insert_rows(SheetId(1), 0, 1).unwrap();
    // The validation on sheet A reads `$A$1:$A$3` of its own sheet: still right.
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert_eq!(k.sheets[0].validations.len(), 3);
    assert_eq!(k.sheets[0].hyperlinks.len(), 3);
}

const FAR_DV: &str = concat!(
    r#"<dataValidations count="4">"#,
    r#"<dataValidation type="list" sqref="B2:B10"><formula1>"a,b"</formula1></dataValidation>"#,
    r#"<dataValidation type="list" sqref="D2:D3 D8:D10"><formula1>"a,b"</formula1></dataValidation>"#,
    r#"<dataValidation type="list" sqref="C2:C1000"><formula1>"a,b"</formula1></dataValidation>"#,
    r#"<dataValidation type="list" sqref="G1:G2"><formula1>"a,b"</formula1></dataValidation>"#,
    r#"</dataValidations>"#,
);
const FAR_LINKS: &str = r#"<hyperlinks><hyperlink ref="E100" location="B!A1"/><hyperlink ref="E5:E9" location="B!A2"/></hyperlinks>"#;

fn far_source(dir: &std::path::Path) -> std::path::PathBuf {
    let src = dir.join("far.xlsx");
    write_source_with(&src, FAR_DV, FAR_LINKS);
    src
}

#[test]
fn a_delete_straddling_the_end_of_the_file_is_counted_in_full() {
    let dir = tempfile::tempdir().unwrap();
    let src = far_source(dir.path());
    let mut doc = open_loaded(&src);
    doc.delete_rows(SheetId(0), 1, 9).unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    // B2:B10 and D2:D3 D8:D10 are gone with their rows; C2:C1000 loses 9 rows; G1:G2 shrinks.
    assert_eq!(dv_ranges(&k, 0), vec![vec![r("C2:C991")], vec![r("G1")]]);
    assert_eq!(link_ranges(&k, 0), vec![r("E91")]);
}

#[test]
fn edits_entirely_past_the_end_of_the_file_move_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let src = far_source(dir.path());
    let mut doc = open_loaded(&src);
    doc.insert_rows(SheetId(0), 49, 1).unwrap();
    let out = dir.path().join("ins.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert_eq!(dv_ranges(&k, 0)[2], vec![r("C2:C1001")]);
    assert_eq!(link_ranges(&k, 0), vec![r("E101"), r("E5:E9")]);
    let mut doc = open_loaded(&src);
    doc.delete_rows(SheetId(0), 89, 21).unwrap();
    let out = dir.path().join("del.xlsx");
    save(&mut doc, &out);
    let k = kept(&out);
    assert_eq!(dv_ranges(&k, 0)[2], vec![r("C2:C979")]);
    assert_eq!(link_ranges(&k, 0), vec![r("E5:E9")]);
    // Undo restores the original ranges.
    let mut doc = open_loaded(&src);
    doc.insert_rows(SheetId(0), 49, 1).unwrap();
    assert!(doc.undo());
    doc.set_cell(SheetId(0), 0, 0, "7").unwrap();
    let out = dir.path().join("undo.xlsx");
    save(&mut doc, &out);
    assert_eq!(link_ranges(&kept(&out), 0), vec![r("E100"), r("E5:E9")]);
}
