//! Hidden sheets never get a tab, and the app does not open on one.
use std::io::Write;
use std::sync::Arc;
use vg_app::host::doc::DocHost;
use vg_app::host::DocumentHost;
use vg_core::NoopNotifier;

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// Writes a workbook: `sheets` are (name, state attribute, `<sheetData>` content); `sst` is the
/// inner XML of `<sst>` (empty for no shared strings part).
fn write_book(path: &std::path::Path, sheets: &[(&str, &str, &str)], sst: &str) {
    let mut wb = format!(r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets>"#);
    let mut rels = String::from(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
    );
    let mut ct = String::from(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>"#,
    );
    let mut parts: Vec<(String, String)> = Vec::new();
    for (i, (name, state, data)) in sheets.iter().enumerate() {
        let n = i + 1;
        let st = if state.is_empty() {
            String::new()
        } else {
            format!(r#" state="{state}""#)
        };
        wb.push_str(&format!(
            r#"<sheet name="{name}" sheetId="{n}"{st} r:id="rId{n}"/>"#
        ));
        rels.push_str(&format!(
            r#"<Relationship Id="rId{n}" Type="{NS_R}/worksheet" Target="worksheets/sheet{n}.xml"/>"#
        ));
        ct.push_str(&format!(
            r#"<Override PartName="/xl/worksheets/sheet{n}.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#
        ));
        parts.push((
            format!("xl/worksheets/sheet{n}.xml"),
            format!(r#"<worksheet xmlns="{NS}"><sheetData>{data}</sheetData></worksheet>"#),
        ));
    }
    wb.push_str("</sheets></workbook>");
    if !sst.is_empty() {
        rels.push_str(&format!(
            r#"<Relationship Id="rIdSst" Type="{NS_R}/sharedStrings" Target="sharedStrings.xml"/>"#
        ));
        ct.push_str(r#"<Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>"#);
        parts.push((
            "xl/sharedStrings.xml".into(),
            format!(r#"<sst xmlns="{NS}">{sst}</sst>"#),
        ));
    }
    rels.push_str("</Relationships>");
    ct.push_str("</Types>");
    let root = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
    );
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let all = [
        ("[Content_Types].xml".to_string(), ct),
        ("_rels/.rels".to_string(), root),
        ("xl/workbook.xml".to_string(), wb),
        ("xl/_rels/workbook.xml.rels".to_string(), rels),
    ];
    for (name, data) in all.iter().chain(parts.iter()) {
        z.start_file(name.as_str(), zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(data.as_bytes()).unwrap();
    }
    z.finish().unwrap();
}

#[test]
fn hidden_and_very_hidden_sheets_have_no_tab_and_are_never_active() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.xlsx");
    let one = r#"<row r="1"><c r="A1"><v>1</v></c></row>"#;
    write_book(
        &path,
        &[
            ("Aside", "hidden", one),
            ("Secret", "veryHidden", one),
            ("Shown", "", one),
        ],
        "",
    );
    let mut h = DocHost::open(&path, Arc::new(NoopNotifier)).unwrap();
    let tabs = h.sheets();
    assert_eq!(
        tabs.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["Shown"]
    );
    assert_eq!(
        h.active_sheet(),
        2,
        "opens on the first sheet that has a tab"
    );
    assert!(!h.set_active_sheet(0), "a hidden sheet cannot be activated");
    assert!(!h.set_active_sheet(1), "nor a very hidden one");
    assert!(h.set_active_sheet(2));
}
