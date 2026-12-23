//! Interop regressions: read -> edit -> save -> reopen of real XLSX files.
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{NoopNotifier, Notifier, SheetId};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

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

fn part(path: &std::path::Path, name: &str) -> String {
    let mut z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut s = String::new();
    z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
    s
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

fn save(doc: &mut Document, out: &std::path::Path) {
    let id = doc.save(out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(doc, id), JobResult::Saved(_)));
}

fn wait_loaded(doc: &Document, sheet: u32) {
    let g = doc.grid(SheetId(sheet));
    let start = Instant::now();
    while !g.shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
}

const ONE: &str = r#"<row r="1"><c r="A1"><v>1</v></c></row>"#;

// ---- A: sheet visibility ------------------------------------------------------------------

#[test]
fn hidden_and_very_hidden_sheets_keep_their_state_across_an_edit_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_book(
        &src,
        &[
            ("Shown", "", ONE),
            ("Secret", "veryHidden", ONE),
            ("Aside", "hidden", ONE),
            ("Last", "visible", ONE),
        ],
        "",
    );
    let mut doc = Document::open(&src, noop()).unwrap();
    let metas = doc.sheets();
    assert_eq!(
        metas
            .iter()
            .map(|m| (m.hidden, m.very_hidden))
            .collect::<Vec<_>>(),
        [(false, false), (true, true), (true, false), (false, false)]
    );
    for i in 0..4 {
        wait_loaded(&doc, i);
    }
    doc.set_cell(SheetId(0), 0, 1, "edited").unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let wb = part(&out, "xl/workbook.xml");
    assert!(
        wb.contains(r#"name="Secret" sheetId="2" state="veryHidden""#),
        "{wb}"
    );
    assert!(
        wb.contains(r#"name="Aside" sheetId="3" state="hidden""#),
        "{wb}"
    );
    assert!(!wb.contains(r#"name="Shown" sheetId="1" state"#), "{wb}");
    assert!(!wb.contains(r#"name="Last" sheetId="4" state"#), "{wb}");

    // The saved document keeps the states, and so does a reopened copy.
    let again = Document::open(&out, noop()).unwrap();
    let got: Vec<_> = again
        .sheets()
        .iter()
        .map(|m| (m.hidden, m.very_hidden))
        .collect();
    assert_eq!(
        got,
        [(false, false), (true, true), (true, false), (false, false)]
    );
    let out2 = dir.path().join("out2.xlsx");
    save(&mut doc, &out2);
    assert!(part(&out2, "xl/workbook.xml").contains(r#"state="veryHidden""#));
}

#[test]
fn the_active_tab_is_the_first_visible_sheet() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_book(&src, &[("H", "hidden", ONE), ("V", "", ONE)], "");
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    wait_loaded(&doc, 1);
    doc.set_cell(SheetId(1), 0, 1, "x").unwrap(); // an unedited document is copied byte for byte
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let wb = part(&out, "xl/workbook.xml");
    assert!(wb.contains(r#"activeTab="1""#), "{wb}");
}

fn edit_text(doc: &Document, sheet: u32, row: u64, col: u32) -> String {
    doc.grid(SheetId(sheet)).edit_text(row, col)
}

// ---- B: text longer than a cell holds -------------------------------------------------------

fn units(n: usize) -> String {
    "a".repeat(n)
}

#[test]
fn text_over_32767_utf16_units_is_refused_not_truncated_on_save() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_book(&src, &[("S", "", ONE)], "");
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    // Exactly the limit is fine.
    doc.set_cell(SheetId(0), 0, 1, &units(32_767)).unwrap();
    // One more is refused, with a message that says why.
    let err = doc.set_cell(SheetId(0), 0, 2, &units(32_768)).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("32767") && msg.contains("too long"), "{msg}");
    assert_eq!(edit_text(&doc, 0, 0, 2), "", "nothing was changed");
    // UTF-16 units, not characters: 16,384 emoji are 32,768 units.
    let emoji = "\u{1F600}".repeat(16_384);
    assert_eq!(emoji.chars().count(), 16_384);
    assert!(doc.set_cell(SheetId(0), 0, 2, &emoji).is_err());
    let ok = format!("{}a", "\u{1F600}".repeat(16_383));
    doc.set_cell(SheetId(0), 0, 2, &ok).unwrap();
    // A formula over the limit is refused as well.
    assert!(doc
        .set_cell(SheetId(0), 1, 0, &format!("=\"{}\"", units(32_768)))
        .is_err());

    // Saved as is: nothing is cut.
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let sst = part(&out, "xl/sharedStrings.xml");
    assert!(sst.contains(&units(32_767)));
    assert!(!sst.contains(&units(32_768)));
    let again = Document::open(&out, noop()).unwrap();
    wait_loaded(&again, 0);
    assert_eq!(edit_text(&again, 0, 0, 1).len(), 32_767);
}

#[test]
fn pasting_text_over_the_limit_is_refused_as_a_whole() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_book(&src, &[("S", "", ONE)], "");
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    let tsv = format!("fine\t{}\nrow2\tx", units(40_000));
    let err = doc.paste_tsv(SheetId(0), (3, 0), &tsv).unwrap_err();
    assert!(err.to_string().contains("too long"), "{err}");
    assert_eq!(
        edit_text(&doc, 0, 3, 0),
        "",
        "the cells before it were not pasted"
    );
    // The external-clipboard path refuses it too.
    let cell = vg_core::CellRange {
        r0: 3,
        c0: 0,
        r1: 3,
        c1: 0,
    };
    let r = doc.paste_external(SheetId(0), cell, Some(&tsv), None, vg_doc::PasteMode::All);
    assert!(r.is_err());
    assert_eq!(edit_text(&doc, 0, 3, 0), "");
}

#[test]
fn csv_fields_over_the_limit_are_cut_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("long.csv");
    let long = format!(
        "{}{}",
        units(32_760),
        "\u{1F600}\u{1F600}\u{1F600}\u{1F600}"
    );
    std::fs::write(&src, format!("h1,h2\n1,\"{long}\"\n2,short\n")).unwrap();
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    let cut = edit_text(&doc, 0, 0, 1);
    // 32,760 + 3 emoji (6 units) = 32,766; the fourth would reach 32,768, so it is dropped
    // whole instead of being split.
    assert_eq!(cut.chars().count(), 32_763);
    assert_eq!(cut.encode_utf16().count(), 32_766);
    assert_eq!(edit_text(&doc, 0, 1, 1), "short");
    let warn = doc.dropped_on_save();
    assert!(
        warn.iter()
            .any(|w| w.contains("32767") && w.contains("CSV")),
        "{warn:?}"
    );
    // Saving to XLSX has nothing left to truncate.
    let out = dir.path().join("long.xlsx");
    save(&mut doc, &out);
    assert!(!part(&out, "xl/sharedStrings.xml").contains("truncated"));
}

// ---- C: LET / LAMBDA parameter names --------------------------------------------------------

#[test]
fn let_and_lambda_names_are_written_and_read_with_the_xlpm_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_book(
        &src,
        &[(
            "S",
            "",
            r#"<row r="1"><c r="A1"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row><row r="3"><c r="A3"><v>3</v></c></row><row r="5"><c r="A5"><f>_xlfn.LET(_xlpm.x,A1,_xlpm.x*10)</f><v>10</v></c></row>"#,
        )],
        "",
    );
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    // Loaded: the prefix is not shown to the user.
    assert_eq!(edit_text(&doc, 0, 4, 0), "=LET(x,A1,x*10)");
    let s = SheetId(0);
    doc.set_cell(s, 5, 0, "=LET(x,1,x+1)").unwrap();
    doc.set_cell(s, 6, 0, "=LAMBDA(a,b,a+b)(1,2)").unwrap();
    doc.set_cell(s, 7, 0, "=MAP(A1:A3,LAMBDA(v,v*2))").unwrap();
    doc.set_cell(s, 8, 0, "=REDUCE(0,A1:A3,LAMBDA(acc,v,acc+v))")
        .unwrap();
    doc.set_cell(s, 9, 0, "=SCAN(0,A1:A3,LAMBDA(acc,v,acc+v))")
        .unwrap();
    doc.set_cell(s, 10, 0, "=BYROW(A1:A3,LAMBDA(r,SUM(r)))")
        .unwrap();
    doc.set_cell(s, 11, 0, "=BYCOL(A1:A3,LAMBDA(c,SUM(c)))")
        .unwrap();
    doc.set_cell(s, 12, 0, "=MAKEARRAY(2,2,LAMBDA(r,c,r*c))")
        .unwrap();
    doc.set_cell(s, 13, 0, "=LET(f,LAMBDA(n,n+1),f(2))")
        .unwrap();
    doc.set_cell(s, 14, 0, "=GROUPBY(A1:A3,A1:A3,SUM,0,0)")
        .unwrap();
    doc.set_cell(s, 14, 2, "=PIVOTBY(A1:A3,A1:A3,A1:A3,PERCENTOF,0,0,,0)")
        .unwrap();
    doc.set_cell(
        s,
        18,
        2,
        "=GROUPBY(A1:A3,A1:A3,HSTACK(SUM,LAMBDA(x,MAX(x))),0,0)",
    )
    .unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let sheet = part(&out, "xl/worksheets/sheet1.xml");
    for want in [
        ">_xlfn.LET(_xlpm.x,A1,_xlpm.x*10)</f>",
        ">_xlfn.LET(_xlpm.x,1,_xlpm.x+1)</f>",
        ">_xlfn.LAMBDA(_xlpm.a,_xlpm.b,_xlpm.a+_xlpm.b)(1,2)</f>",
        ">_xlfn.MAP(A1:A3,_xlfn.LAMBDA(_xlpm.v,_xlpm.v*2))</f>",
        ">_xlfn.REDUCE(0,A1:A3,_xlfn.LAMBDA(_xlpm.acc,_xlpm.v,_xlpm.acc+_xlpm.v))</f>",
        ">_xlfn.SCAN(0,A1:A3,_xlfn.LAMBDA(_xlpm.acc,_xlpm.v,_xlpm.acc+_xlpm.v))</f>",
        ">_xlfn.BYROW(A1:A3,_xlfn.LAMBDA(_xlpm.r,SUM(_xlpm.r)))</f>",
        ">_xlfn.BYCOL(A1:A3,_xlfn.LAMBDA(_xlpm.c,SUM(_xlpm.c)))</f>",
        ">_xlfn.MAKEARRAY(2,2,_xlfn.LAMBDA(_xlpm.r,_xlpm.c,_xlpm.r*_xlpm.c))</f>",
        ">_xlfn.LET(_xlpm.f,_xlfn.LAMBDA(_xlpm.n,_xlpm.n+1),_xlpm.f(2))</f>",
        ">_xlfn.GROUPBY(A1:A3,A1:A3,_xleta.SUM,0,0)</f>",
        ">_xlfn.PIVOTBY(A1:A3,A1:A3,A1:A3,_xleta.PERCENTOF,0,0,,0)</f>",
        ">_xlfn.GROUPBY(A1:A3,A1:A3,_xlfn.HSTACK(_xleta.SUM,_xlfn.LAMBDA(_xlpm.x,MAX(_xlpm.x))),0,0)</f>",
    ] {
        assert!(sheet.contains(want), "missing {want} in {sheet}");
    }
    // Reopened: back to what the user typed, and it saves the same way again.
    let mut again = Document::open(&out, noop()).unwrap();
    wait_loaded(&again, 0);
    assert_eq!(edit_text(&again, 0, 5, 0), "=LET(x,1,x+1)");
    assert_eq!(edit_text(&again, 0, 13, 0), "=LET(f,LAMBDA(n,n+1),f(2))");
    assert_eq!(edit_text(&again, 0, 14, 0), "=GROUPBY(A1:A3,A1:A3,SUM,0,0)");
    assert_eq!(
        edit_text(&again, 0, 14, 2),
        "=PIVOTBY(A1:A3,A1:A3,A1:A3,PERCENTOF,0,0,,0)"
    );
    again.set_cell(SheetId(0), 20, 0, "1").unwrap();
    let out2 = dir.path().join("out2.xlsx");
    save(&mut again, &out2);
    assert!(part(&out2, "xl/worksheets/sheet1.xml").contains(">_xlfn.LET(_xlpm.x,1,_xlpm.x+1)</f>"));
}

// ---- D: rich-text runs ----------------------------------------------------------------------

const RICH_SST: &str = r#"<si><r><rPr><b/><sz val="11"/></rPr><t>Bold</t></r><r><t xml:space="preserve"> and plain</t></r></si><si><t>plain</t></si><si><r><rPr><i/></rPr><t>Ital</t></r><r><t>ic</t></r></si>"#;

fn rich_book(path: &std::path::Path) {
    write_book(
        path,
        &[(
            "S",
            "",
            r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c><c r="C1" t="s"><v>2</v></c><c r="D1" t="inlineStr"><is><r><rPr><u/></rPr><t>Under</t></r><r><t>line</t></r></is></c></row>"#,
        )],
        RICH_SST,
    );
}

#[test]
fn rich_text_survives_for_unedited_cells_and_edited_ones_become_plain() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    rich_book(&src);
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    assert!(
        doc.dropped_on_save().iter().all(|d| !d.contains("rich")),
        "nothing is lost: {:?}",
        doc.dropped_on_save()
    );
    // Edit one rich cell (becomes plain) and an unrelated cell.
    doc.set_cell(SheetId(0), 0, 2, "typed").unwrap();
    doc.set_cell(SheetId(0), 1, 0, "other").unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let sst = part(&out, "xl/sharedStrings.xml");
    assert!(
        sst.contains(r#"<si><r><rPr><b/><sz val="11"/></rPr><t>Bold</t></r><r><t xml:space="preserve"> and plain</t></r></si>"#),
        "A1 keeps its runs: {sst}"
    );
    assert!(
        sst.contains("<r><rPr><u/></rPr><t>Under</t></r><r><t>line</t></r>"),
        "{sst}"
    );
    assert!(!sst.contains("<i/>"), "the edited cell is plain: {sst}");
    assert!(sst.contains("<t>typed</t>"), "{sst}");
    // Reopened: the text is intact and the runs are still there.
    let again = Document::open(&out, noop()).unwrap();
    wait_loaded(&again, 0);
    assert_eq!(edit_text(&again, 0, 0, 0), "Bold and plain");
    assert_eq!(edit_text(&again, 0, 0, 2), "typed");
    assert_eq!(edit_text(&again, 0, 0, 3), "Underline");
    // ... and survive another save.
    let mut again = again;
    again.set_cell(SheetId(0), 3, 0, "z").unwrap();
    let out2 = dir.path().join("out2.xlsx");
    save(&mut again, &out2);
    assert!(part(&out2, "xl/sharedStrings.xml").contains("<b/><sz val=\"11\"/>"));
}

#[test]
fn rich_text_follows_its_cell_through_row_inserts() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    rich_book(&src);
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    doc.insert_rows(SheetId(0), 0, 2).unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let sheet = part(&out, "xl/worksheets/sheet1.xml");
    assert!(sheet.contains(r#"r="A3""#), "{sheet}");
    assert!(part(&out, "xl/sharedStrings.xml").contains("<b/>"));
}

#[test]
fn identical_rich_items_share_one_shared_string() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_book(
        &src,
        &[(
            "S",
            "",
            r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>0</v></c></row>"#,
        )],
        r#"<si><r><rPr><b/></rPr><t>x</t></r></si>"#,
    );
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    doc.set_cell(SheetId(0), 1, 0, "n").unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let sst = part(&out, "xl/sharedStrings.xml");
    assert_eq!(sst.matches("<b/>").count(), 1, "{sst}");
}

// ---- review follow-ups -----------------------------------------------------------------------

/// 1,000 rich shared strings used by `rows` x 5 cells.
fn many_rich_cells(path: &std::path::Path, rows: usize) {
    let sst: String = (0..1000)
        .map(|i| format!("<si><r><rPr><b/></rPr><t>b{i}</t></r><r><t> x</t></r></si>"))
        .collect();
    let mut data = String::new();
    for r in 1..=rows {
        data.push_str(&format!("<row r=\"{r}\">"));
        for c in 0..5 {
            let col = (b'A' + c as u8) as char;
            data.push_str(&format!(
                "<c r=\"{col}{r}\" t=\"s\"><v>{}</v></c>",
                (r * 5 + c) % 1000
            ));
        }
        data.push_str("</row>");
    }
    write_book(path, &[("S", "", &data)], &sst);
}

#[test]
fn rich_cells_past_the_cell_cap_are_reported_as_lost() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("big.xlsx");
    many_rich_cells(&src, 110_000); // 550,000 cells, over the 500,000 cap
    let mut doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    doc.set_cell(SheetId(0), 0, 6, "edit").unwrap();
    let lost = doc.dropped_on_save();
    assert!(
        lost.iter()
            .any(|d| d.starts_with("rich text formatting in")),
        "{lost:?}"
    );
    // Still reported once the save finished and the document reopened its own output.
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let start = Instant::now();
    while !doc.dropped_on_save_ready() && start.elapsed() < Duration::from_secs(60) {
        doc.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    wait_loaded(&doc, 0);
    let lost = doc.dropped_by_last_save();
    assert!(
        lost.iter()
            .any(|d| d.starts_with("rich text formatting in")),
        "after save: {lost:?}"
    );
}

#[test]
fn rich_inline_strings_without_a_shared_strings_part_are_reported_when_over_a_cap() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("inline.xlsx");
    // One run over the 8 KiB per-run cap, in a book that has no sharedStrings part.
    let big = "y".repeat(20_000);
    let data = format!(
        r#"<row r="1"><c r="A1" t="inlineStr"><is><r><rPr><b/></rPr><t>{big}</t></r></is></c></row>"#
    );
    write_book(&src, &[("S", "", &data)], "");
    let doc = Document::open(&src, noop()).unwrap();
    wait_loaded(&doc, 0);
    let lost = doc.dropped_on_save();
    assert!(
        lost.iter()
            .any(|d| d.starts_with("rich text formatting in 1 cell")),
        "{lost:?}"
    );
}

#[test]
fn a_workbook_whose_sheets_are_all_hidden_gets_its_first_sheet_visible() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_book(
        &src,
        &[
            ("A", "hidden", ONE),
            ("B", "veryHidden", ONE),
            ("C", "hidden", ONE),
        ],
        "",
    );
    let mut doc = Document::open(&src, noop()).unwrap();
    for i in 0..3 {
        wait_loaded(&doc, i);
    }
    doc.set_cell(SheetId(0), 1, 0, "x").unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let wb = part(&out, "xl/workbook.xml");
    assert!(
        wb.contains(r#"name="A" sheetId="1" r:id="rId1""#),
        "A is visible: {wb}"
    );
    assert!(
        wb.contains(r#"name="B" sheetId="2" state="veryHidden""#),
        "{wb}"
    );
    assert!(
        wb.contains(r#"name="C" sheetId="3" state="hidden""#),
        "{wb}"
    );
    assert!(wb.contains(r#"activeTab="0""#));
}
