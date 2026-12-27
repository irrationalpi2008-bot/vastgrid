//! Adding, renaming, moving, hiding and deleting sheets: what refers to them follows, every
//! step is undone and redone exactly, and XLSX saves hold the sheets that are left, in order.
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{CellFlags, CellRange, CellWindow, ChartKind, NoopNotifier, PivotSource, SheetId};
use vg_doc::{DocEvent, Document, JobId, JobResult, PasteMode, SaveFormat, SaveScope};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const NS_P: &str = "http://schemas.openxmlformats.org/package/2006/relationships";

const S0: SheetId = SheetId(0);
const S1: SheetId = SheetId(1);
const S2: SheetId = SheetId(2);
const S3: SheetId = SheetId(3);

fn new() -> Document {
    Document::new_empty(Arc::new(NoopNotifier))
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
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn settle(doc: &mut Document) {
    let start = Instant::now();
    loop {
        doc.poll();
        // A file saved and re-opened loads in the background.
        let loaded =
            (0..doc.sheets().len() as u32).all(|i| doc.grid(SheetId(i)).shape().rows_exact);
        if loaded && doc.source_formulas_ready() && !doc.is_recalculating() {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "not settled");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn save(doc: &mut Document, out: &Path) {
    let id = doc.save(out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    let r = wait_job(doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
}

fn open(p: &Path) -> Document {
    let mut doc = Document::open(p, Arc::new(NoopNotifier)).unwrap();
    settle(&mut doc);
    doc
}

fn text(doc: &Document, s: SheetId, row: u64, col: u32) -> String {
    doc.grid(s).edit_text(row, col)
}

/// The value shown, once calculated.
fn shown(doc: &mut Document, s: SheetId, row: u64, col: u32) -> String {
    settle(doc);
    let start = Instant::now();
    loop {
        let mut w = CellWindow::new(row..row + 1, col..col + 1);
        doc.grid(s).fetch(row..row + 1, col..col + 1, &mut w);
        let (t, f) = w
            .get(row, col)
            .map(|(t, c)| (t.to_string(), c.flags))
            .unwrap_or_default();
        if !f.contains(CellFlags::PENDING) || start.elapsed() > Duration::from_secs(20) {
            return t;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The tabs, left to right.
fn tabs(doc: &Document) -> Vec<String> {
    let all = doc.sheets();
    doc.tab_order()
        .iter()
        .map(|s| all[s.0 as usize].name.clone())
        .collect()
}

/// A document with the sheets Sheet1..Sheet4, the number of the sheet in A1 of each.
fn four() -> Document {
    let mut doc = new();
    for _ in 0..3 {
        let last = doc.tab_order().last().copied();
        doc.add_sheet(last).unwrap();
    }
    for i in 0..4 {
        doc.set_cell(SheetId(i), 0, 0, &(i + 1).to_string())
            .unwrap();
    }
    doc
}

fn part(p: &Path, name: &str) -> String {
    let mut z = zip::ZipArchive::new(std::fs::File::open(p).unwrap()).unwrap();
    let mut s = String::new();
    z.by_name(name)
        .unwrap_or_else(|_| panic!("no {name}"))
        .read_to_string(&mut s)
        .unwrap();
    s
}

fn parts(p: &Path) -> Vec<String> {
    let z = zip::ZipArchive::new(std::fs::File::open(p).unwrap()).unwrap();
    let v = z.file_names().map(String::from).collect();
    v
}

/// Every relationship of every part points at a part of the file, and every part but the roots
/// is pointed at.
fn assert_no_dangling(p: &Path) {
    let all = parts(p);
    let mut used: Vec<String> = vec!["[Content_Types].xml".into()];
    for rels in all.iter().filter(|n| n.ends_with(".rels")) {
        used.push(rels.clone());
        let base = rels.replace("_rels/", "");
        let dir = base.rsplit_once('/').map_or("", |d| d.0);
        for r in part(p, rels).split("<Relationship ").skip(1) {
            if r.contains("TargetMode=\"External\"") {
                continue;
            }
            let t = r.split("Target=\"").nth(1).unwrap();
            let t = t.split('"').next().unwrap();
            let full = match t.strip_prefix('/') {
                Some(t) => t.to_string(),
                None => {
                    let mut d: Vec<&str> = dir.split('/').filter(|x| !x.is_empty()).collect();
                    for x in t.split('/') {
                        if x == ".." {
                            d.pop();
                        } else {
                            d.push(x);
                        }
                    }
                    d.join("/")
                }
            };
            assert!(all.contains(&full), "{rels} points at {full}: {all:?}");
            used.push(full);
        }
    }
    for n in &all {
        assert!(used.contains(n), "nothing refers to {n}");
    }
    let ct = part(p, "[Content_Types].xml");
    for o in ct.split("PartName=\"/").skip(1) {
        let n = o.split('"').next().unwrap().to_string();
        assert!(all.contains(&n), "content type of missing {n}");
    }
}

#[test]
fn names_follow_excels_rules() {
    let mut doc = four();
    for bad in [
        "",
        "  ",
        "a/b",
        "a\\b",
        "a?b",
        "a*b",
        "a[b",
        "a]b",
        "a:b",
        "'a",
        "a'",
        "History",
        "HISTORY",
        "a\nb",
        "sheet2",
        "12345678901234567890123456789012",
        // 16 characters, 32 UTF-16 units.
        "😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    ] {
        assert!(doc.rename_sheet(S0, bad).is_err(), "{bad:?}");
    }
    assert_eq!(tabs(&doc), ["Sheet1", "Sheet2", "Sheet3", "Sheet4"]);
    for good in [
        "1234567890123456789012345678901",
        "it's",
        "a.b (2)",
        "SHEET1",
        "É",
    ] {
        doc.rename_sheet(S0, good).unwrap();
        assert_eq!(tabs(&doc)[0], good);
    }
    assert!(doc.rename_sheet(S1, "é").is_err(), "case is ignored");
    // Renaming to its own name in another case is a change, to the same one is none.
    let gen = doc.edit_generation();
    doc.rename_sheet(S1, "Sheet2").unwrap();
    assert_eq!(doc.edit_generation(), gen);
}

#[test]
fn a_rename_is_followed_and_undone() {
    let mut doc = four();
    doc.set_cell(S0, 1, 0, "=Sheet2!A1*10+A1").unwrap();
    doc.set_cell(S1, 1, 0, "=sheet2!A1+1").unwrap();
    doc.set_cell(S0, 2, 0, "=SUM(Sheet2:Sheet4!A1)").unwrap();
    doc.set_cell(S0, 3, 0, "=INDIRECT(\"Sheet2!A1\")").unwrap();
    assert_eq!(shown(&mut doc, S0, 1, 0), "21");
    doc.rename_sheet(S1, "It's data").unwrap();
    assert_eq!(text(&doc, S0, 1, 0), "='It''s data'!A1*10+A1");
    assert_eq!(text(&doc, S1, 1, 0), "='It''s data'!A1+1");
    assert_eq!(text(&doc, S0, 2, 0), "=SUM('It''s data:Sheet4'!A1)");
    assert_eq!(shown(&mut doc, S0, 1, 0), "21");
    assert_eq!(shown(&mut doc, S0, 2, 0), "9");
    assert_eq!(shown(&mut doc, S0, 3, 0), "#REF!", "text does not follow");
    // It reads the renamed sheet, not what was there.
    doc.set_cell(S1, 0, 0, "5").unwrap();
    assert_eq!(shown(&mut doc, S0, 1, 0), "51");
    assert!(doc.undo() && doc.undo());
    assert_eq!(text(&doc, S0, 1, 0), "=Sheet2!A1*10+A1");
    assert_eq!(shown(&mut doc, S0, 1, 0), "21");
    assert_eq!(shown(&mut doc, S0, 3, 0), "2");
    assert!(doc.redo());
    assert_eq!(tabs(&doc)[1], "It's data");
    assert_eq!(shown(&mut doc, S0, 1, 0), "21");
}

#[test]
fn a_deleted_sheet_leaves_ref_errors_and_comes_back() {
    let mut doc = four();
    doc.set_cell(S0, 1, 0, "=Sheet2!A1+1").unwrap();
    doc.set_cell(S0, 2, 0, "=SUM(Sheet2:Sheet4!A1)").unwrap();
    doc.set_cell(S1, 1, 0, "=Sheet2!A1*3+Sheet1!A1").unwrap();
    assert_eq!(shown(&mut doc, S1, 1, 0), "7");
    doc.set_active_sheet(S1);
    doc.delete_sheet(S1).unwrap();
    assert_eq!(tabs(&doc), ["Sheet1", "Sheet3", "Sheet4"]);
    assert_eq!(doc.active_sheet(), S2, "the next tab");
    assert!(!doc.has_sheet(S1) && doc.sheets()[1].hidden);
    assert_eq!(text(&doc, S0, 1, 0), "=#REF!+1");
    assert_eq!(shown(&mut doc, S0, 1, 0), "#REF!");
    assert_eq!(text(&doc, S0, 2, 0), "=SUM(Sheet3:Sheet4!A1)");
    assert_eq!(shown(&mut doc, S0, 2, 0), "7");
    assert!(doc.set_cell(S1, 0, 0, "x").is_err());
    assert!(doc.rename_sheet(S1, "x").is_err());
    assert!(doc.delete_sheet(S1).is_err());

    // Another sheet can have its name, and edits go on; then all of it is undone.
    let new = doc.add_sheet(Some(S0)).unwrap();
    doc.rename_sheet(new, "Sheet2").unwrap();
    doc.set_cell(new, 0, 0, "100").unwrap();
    doc.set_cell(S0, 0, 0, "4").unwrap();
    doc.rename_sheet(S0, "Start").unwrap();
    assert_eq!(tabs(&doc), ["Start", "Sheet2", "Sheet3", "Sheet4"]);
    assert_eq!(shown(&mut doc, S0, 1, 0), "#REF!");
    for _ in 0..5 {
        assert!(doc.undo());
    }
    assert_eq!(tabs(&doc), ["Sheet1", "Sheet3", "Sheet4"]);
    assert!(doc.undo());
    assert_eq!(tabs(&doc), ["Sheet1", "Sheet2", "Sheet3", "Sheet4"]);
    assert_eq!(doc.active_sheet(), S1, "back on it");
    assert_eq!(text(&doc, S1, 1, 0), "=Sheet2!A1*3+Sheet1!A1");
    assert_eq!(shown(&mut doc, S1, 1, 0), "7");
    assert_eq!(shown(&mut doc, S0, 1, 0), "3");
    assert_eq!(shown(&mut doc, S0, 2, 0), "9");
    while doc.redo() {}
    assert_eq!(tabs(&doc), ["Start", "Sheet2", "Sheet3", "Sheet4"]);
    assert_eq!(shown(&mut doc, S0, 1, 0), "#REF!");
    // Undone and redone once more, the formulas on the deleted sheet still count.
    while doc.undo() {}
    while doc.redo() {}
    for _ in 0..6 {
        doc.undo();
    }
    doc.set_cell(S1, 0, 0, "10").unwrap();
    assert_eq!(shown(&mut doc, S1, 1, 0), "31");
}

#[test]
fn spans_cover_what_is_between_their_ends_now() {
    let mut doc = four();
    doc.set_cell(S0, 1, 0, "=SUM(Sheet2:Sheet4!A1)").unwrap();
    assert_eq!(shown(&mut doc, S0, 1, 0), "9");
    // The middle one out of the span.
    doc.move_sheet(S2, 0).unwrap();
    assert_eq!(tabs(&doc), ["Sheet3", "Sheet1", "Sheet2", "Sheet4"]);
    assert_eq!(text(&doc, S0, 1, 0), "=SUM(Sheet2:Sheet4!A1)");
    assert_eq!(shown(&mut doc, S0, 1, 0), "6");
    // A new one into it.
    let n = doc.add_sheet(Some(S1)).unwrap();
    doc.set_cell(n, 0, 0, "50").unwrap();
    assert_eq!(shown(&mut doc, S0, 1, 0), "56");
    // An end past the other one: its neighbour takes its place.
    doc.move_sheet(S1, 9).unwrap();
    assert_eq!(
        tabs(&doc),
        ["Sheet3", "Sheet1", "Sheet5", "Sheet4", "Sheet2"]
    );
    assert_eq!(text(&doc, S0, 1, 0), "=SUM(Sheet5:Sheet4!A1)");
    assert_eq!(shown(&mut doc, S0, 1, 0), "54");
    while doc.undo() {
        if text(&doc, S0, 1, 0).is_empty() {
            break;
        }
    }
    assert!(doc.redo());
    assert_eq!(shown(&mut doc, S0, 1, 0), "9");
}

#[test]
fn hiding_and_the_last_visible_sheet() {
    let mut doc = new();
    assert!(doc.delete_sheet(S0).is_err());
    assert!(doc.set_sheet_hidden(S0, true).is_err());
    let b = doc.add_sheet(Some(S0)).unwrap();
    assert_eq!(doc.active_sheet(), b);
    doc.set_sheet_hidden(b, true).unwrap();
    assert!(doc.sheets()[1].hidden);
    assert_eq!(doc.active_sheet(), S0);
    assert!(doc.delete_sheet(S0).is_err(), "the other one is hidden");
    doc.set_sheet_hidden(b, false).unwrap();
    assert_eq!(doc.active_sheet(), b);
    doc.delete_sheet(S0).unwrap();
    assert_eq!(tabs(&doc), ["Sheet2"]);
    while doc.undo() {}
    assert_eq!(tabs(&doc), ["Sheet1"]);
    assert!(!doc.is_dirty());
}

#[test]
fn a_formula_naming_a_sheet_added_later_reads_it() {
    let mut doc = new();
    doc.set_cell(S0, 0, 0, "=Later!A1+1").unwrap();
    assert_eq!(shown(&mut doc, S0, 0, 0), "#REF!");
    let s = doc.add_sheet(None).unwrap();
    doc.set_cell(s, 0, 0, "4").unwrap();
    doc.rename_sheet(s, "Later").unwrap();
    assert_eq!(shown(&mut doc, S0, 0, 0), "5");
    doc.undo();
    assert_eq!(shown(&mut doc, S0, 0, 0), "#REF!");
}

#[test]
fn charts_and_pivots_follow_and_come_back() {
    let mut doc = new();
    let b = doc.add_sheet(None).unwrap();
    for (r, row) in [["K", "V"], ["a", "1"], ["b", "2"], ["a", "3"]]
        .iter()
        .enumerate()
    {
        for (c, t) in row.iter().enumerate() {
            doc.set_cell(b, r as u64, c as u32, t).unwrap();
        }
    }
    let data = CellRange {
        r0: 0,
        c0: 0,
        r1: 3,
        c1: 1,
    };
    doc.insert_chart(b, ChartKind::Column, data).unwrap();
    // The same chart on the first sheet, plotting the other one.
    let mut other = doc.charts()[0].chart.clone();
    let i = doc.insert_chart(S0, ChartKind::Column, data).unwrap();
    other.anchor = doc.charts()[i].chart.anchor;
    doc.set_chart(i, other).unwrap();

    let formulas = |doc: &Document, i: usize| -> Vec<String> {
        doc.charts()[i]
            .chart
            .sources()
            .filter_map(|s| s.formula.clone())
            .collect()
    };
    let src = PivotSource::Range(
        doc.charts()[0].chart.series[0]
            .val
            .clone()
            .unwrap()
            .range
            .unwrap(),
    );
    let src = match src {
        PivotSource::Range(mut r) => {
            r.range = data;
            PivotSource::Range(r)
        }
        s => s,
    };
    let spec = vg_core::PivotSpec {
        rows: vec![0],
        values: vec![vg_core::PivotValue::new(1, vg_core::PivotAgg::Sum)],
        ..Default::default()
    };
    let job = doc.start_pivot(&src, &spec).unwrap();
    let out = loop {
        if let Some(r) = job.try_take() {
            break r.unwrap();
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    doc.insert_pivot(src, spec, &out, vg_doc::PivotTarget::NewSheet)
        .unwrap();
    assert_eq!(tabs(&doc).len(), 3);

    let (charts, pivots) = (doc.charts().to_vec(), doc.pivots().to_vec());
    doc.rename_sheet(b, "Src 1").unwrap();
    assert!(formulas(&doc, 1).iter().all(|f| f.starts_with("'Src 1'!")));
    assert_eq!(doc.pivots()[0].pivot.source.range().unwrap().sheet, "Src 1");
    doc.delete_sheet(b).unwrap();
    assert_eq!(doc.charts().len(), 1);
    assert!(formulas(&doc, 0).iter().all(|f| f == "#REF!"));
    assert_eq!(doc.pivots().len(), 1, "the pivot keeps its values");
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.xlsx");
    // Saved from a copy of the state: undo it here first.
    doc.undo();
    assert_eq!(doc.charts().len(), 2);
    doc.undo();
    assert_eq!(doc.charts(), charts);
    assert_eq!(doc.pivots(), pivots);
    doc.redo();
    doc.redo();
    save(&mut doc, &p);
    assert_no_dangling(&p);
    let chart = part(&p, "xl/charts/chart1.xml");
    assert!(
        chart.contains("#REF!") && !chart.contains("Src 1"),
        "{chart}"
    );
}

/// A workbook with everything that can point at a sheet. Sheets: `First`, `Data` (a table and a
/// comment), `Mid`, `Last` (the active one).
fn write_book(path: &Path) {
    let sheet = |rows: &str, after: &str| {
        format!(
            r#"<worksheet xmlns="{NS}" xmlns:r="{NS_R}"><sheetData>{rows}</sheetData>{after}</worksheet>"#
        )
    };
    let f = |a: &str, f: &str, v: &str| format!(r#"<c r="{a}"><f>{f}</f><v>{v}</v></c>"#);
    let s = |a: &str, t: &str| format!(r#"<c r="{a}" t="inlineStr"><is><t>{t}</t></is></c>"#);
    let first = sheet(
        &format!(
            r#"<row r="1">{}{}{}</row><row r="2">{}{}</row>"#,
            f("A1", "Data!B2*2", "20"),
            f("B1", "SUM(Data:Last!B2)", "17"),
            f("C1", "Rate+1", "11"),
            f("A2", "SUM(Sales[Qty])", "30"),
            f("B2", "Data!Own+1", "11"),
        ),
        concat!(
            r#"<conditionalFormatting sqref="A1"><cfRule type="expression" priority="1"><formula>Data!$B$2&gt;1</formula></cfRule></conditionalFormatting>"#,
            r#"<conditionalFormatting sqref="B1"><cfRule type="expression" priority="2"><formula>Mid!$B$2&gt;1</formula></cfRule></conditionalFormatting>"#,
            r#"<dataValidations count="1"><dataValidation type="list" sqref="E1"><formula1>Data!$A$2:$A$3</formula1></dataValidation></dataValidations>"#,
            r#"<hyperlinks><hyperlink ref="A1" location="Data!A1"/><hyperlink ref="A2" location="'Mid'!B2"/></hyperlinks>"#,
        ),
    );
    let data = sheet(
        &format!(
            r#"<row r="1">{}{}</row><row r="2">{}<c r="B2"><v>10</v></c></row><row r="3">{}<c r="B3"><v>20</v></c></row>"#,
            s("A1", "Item"),
            s("B1", "Qty"),
            s("A2", "x"),
            s("A3", "y")
        ),
        r#"<legacyDrawing r:id="rId2"/><tableParts count="1"><tablePart r:id="rId1"/></tableParts>"#,
    );
    let num = |v: &str| sheet(&format!(r#"<row r="2"><c r="B2"><v>{v}</v></c></row>"#), "");
    let mut wb_rels = String::new();
    let mut sheets = String::new();
    let mut ct = String::new();
    for (i, n) in ["First", "Data", "Mid", "Last"].iter().enumerate() {
        let k = i + 1;
        sheets += &format!(r#"<sheet name="{n}" sheetId="{}" r:id="rId{k}"/>"#, k * 3);
        wb_rels += &format!(
            r#"<Relationship Id="rId{k}" Type="{NS_R}/worksheet" Target="worksheets/sheet{k}.xml"/>"#
        );
        ct += &format!(
            r#"<Override PartName="/xl/worksheets/sheet{k}.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#
        );
    }
    let rels = |r: &str| format!(r#"<Relationships xmlns="{NS_P}">{r}</Relationships>"#);
    let files = [
        (
            "[Content_Types].xml",
            format!(
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="vml" ContentType="application/vnd.openxmlformats-officedocument.vmlDrawing"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>{ct}<Override PartName="/xl/tables/table1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml"/><Override PartName="/xl/comments1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml"/></Types>"#
            ),
        ),
        (
            "_rels/.rels",
            rels(&format!(
                r#"<Relationship Id="rId1" Type="{NS_R}/officeDocument" Target="xl/workbook.xml"/>"#
            )),
        ),
        (
            "xl/workbook.xml",
            format!(
                r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><bookViews><workbookView activeTab="3"/></bookViews><sheets>{sheets}</sheets><definedNames><definedName name="Areas">Data!$A$1,Data!$B$2</definedName><definedName name="LastOnly" localSheetId="3">Last!$B$2</definedName><definedName name="Own" localSheetId="1">Data!$B$2</definedName><definedName name="_xlnm.Print_Area" localSheetId="0">First!$A$1:$B$2,First!$D$1</definedName><definedName name="Rate">Data!$B$2</definedName></definedNames></workbook>"#
            ),
        ),
        ("xl/_rels/workbook.xml.rels", rels(&wb_rels)),
        ("xl/worksheets/sheet1.xml", first),
        ("xl/worksheets/sheet2.xml", data),
        ("xl/worksheets/sheet3.xml", num("3")),
        ("xl/worksheets/sheet4.xml", num("4")),
        (
            "xl/worksheets/_rels/sheet2.xml.rels",
            rels(&format!(
                r#"<Relationship Id="rId1" Type="{NS_R}/table" Target="../tables/table1.xml"/><Relationship Id="rId2" Type="{NS_R}/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/><Relationship Id="rId3" Type="{NS_R}/comments" Target="../comments1.xml"/>"#
            )),
        ),
        (
            "xl/tables/table1.xml",
            format!(
                r#"<table xmlns="{NS}" id="1" name="Sales" displayName="Sales" ref="A1:B3"><autoFilter ref="A1:B3"/><tableColumns count="2"><tableColumn id="1" name="Item"/><tableColumn id="2" name="Qty"/></tableColumns></table>"#
            ),
        ),
        (
            "xl/comments1.xml",
            format!(
                r#"<comments xmlns="{NS}"><authors><author>a</author></authors><commentList><comment ref="A2" authorId="0"><text><t>note</t></text></comment></commentList></comments>"#
            ),
        ),
        (
            "xl/drawings/vmlDrawing1.vml",
            r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:o="urn:schemas-microsoft-com:office:office" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shape id="_x0000_s1025" type="#_x0000_t202"><x:ClientData ObjectType="Note"><x:Row>1</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>"##.to_string(),
        ),
    ];
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (n, d) in files {
        z.start_file(n, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(d.as_bytes()).unwrap();
    }
    z.finish().unwrap();
}

#[test]
fn an_xlsx_keeps_everything_through_rename_and_move() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    write_book(&a);
    let mut doc = open(&a);
    assert_eq!(doc.active_sheet(), S3, "the file's active tab");
    doc.rename_sheet(S1, "My Data").unwrap();
    doc.move_sheet(S1, 3).unwrap();
    doc.set_active_sheet(S2);
    assert_eq!(tabs(&doc), ["First", "Mid", "Last", "My Data"]);
    assert_eq!(text(&doc, S0, 0, 0), "='My Data'!B2*2");
    // `Data` was the first end of the span and moved past `Last`.
    assert_eq!(text(&doc, S0, 0, 1), "=SUM(Mid:Last!B2)");
    assert_eq!(shown(&mut doc, S0, 0, 1), "7");
    assert_eq!(shown(&mut doc, S0, 0, 2), "11");
    assert_eq!(shown(&mut doc, S0, 1, 0), "30");
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    save(&mut doc, &b);
    assert_eq!(doc.take_sheet_map(), Some(vec![S0, S2, S3, S1]));
    assert_eq!(doc.take_sheet_map(), None);
    assert_eq!(doc.active_sheet(), S1, "Mid is the second sheet now");
    assert_eq!(doc.tab_order(), [S0, S1, S2, S3]);

    assert_no_dangling(&b);
    let wb = part(&b, "xl/workbook.xml");
    assert!(wb.contains(r#"activeTab="1""#), "{wb}");
    let order: Vec<_> = wb
        .match_indices("<sheet name=\"")
        .map(|(i, m)| wb[i + m.len()..].split('"').next().unwrap())
        .collect();
    assert_eq!(order, ["First", "Mid", "Last", "My Data"]);
    for want in [
        r#"name="LastOnly" localSheetId="2">Last!$B$2<"#,
        r#"name="Own" localSheetId="3">'My Data'!$B$2<"#,
        r#"name="_xlnm.Print_Area" localSheetId="0">First!$A$1:$B$2,First!$D$1<"#,
        r#"name="Rate">'My Data'!$B$2<"#,
        r#"name="Areas">'My Data'!$A$1,'My Data'!$B$2<"#,
    ] {
        assert!(wb.contains(want), "{want} in {wb}");
    }
    let one = part(&b, "xl/worksheets/sheet1.xml").replace("&apos;", "'");
    for want in [
        "'My Data'!$B$2&gt;1",
        "Mid!$B$2&gt;1",
        "'My Data'!$A$2:$A$3",
        r#"location="'My Data'!A1""#,
        r#"location="'Mid'!B2""#,
        "'My Data'!Own+1",
    ] {
        assert!(one.contains(want), "{want} in {one}");
    }
    // Only the active sheet is selected: Excel would edit two together.
    for i in 1..=4 {
        let x = part(&b, &format!("xl/worksheets/sheet{i}.xml"));
        assert_eq!(x.contains("tabSelected"), i == 2, "sheet{i}");
    }
    // The table and the comment are on the sheet they were on.
    let rels = part(&b, "xl/worksheets/_rels/sheet4.xml.rels");
    assert!(rels.contains("/table\"") && rels.contains("/comments\""));
    let mut again = open(&b);
    assert_eq!(again.tables()[0].sheet, S3);
    assert_eq!(shown(&mut again, S0, 1, 0), "30");
    assert_eq!(shown(&mut again, S3, 1, 1), "10");
}

#[test]
fn an_xlsx_saved_without_a_deleted_sheet_has_nothing_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    write_book(&a);
    let mut doc = open(&a);
    // `Data!Own` cannot be read, so it cannot become #REF!: say so and change nothing.
    let e = doc.delete_sheet(S1).unwrap_err().to_string();
    assert!(e.contains("First!B2"), "{e}");
    assert!(!doc.is_dirty());
    doc.set_cell(S0, 1, 1, "").unwrap();
    assert!(doc.sheet_has_data(S1));
    let (tables, names) = (doc.tables().to_vec(), doc.defined_names().to_vec());
    doc.delete_sheet(S1).unwrap();
    assert_eq!(text(&doc, S0, 0, 0), "=#REF!*2");
    assert_eq!(text(&doc, S0, 0, 1), "=SUM(Mid:Last!B2)");
    assert_eq!(text(&doc, S0, 1, 0), "=SUM(#REF!)");
    assert_eq!(shown(&mut doc, S0, 0, 2), "#REF!");
    assert!(doc.tables().is_empty());
    doc.undo();
    assert_eq!(doc.tables(), tables);
    assert_eq!(doc.defined_names().to_vec(), names);
    assert_eq!(text(&doc, S0, 0, 0), "=Data!B2*2");
    assert_eq!(shown(&mut doc, S0, 0, 0), "20");
    assert_eq!(shown(&mut doc, S0, 0, 2), "11");
    assert_eq!(shown(&mut doc, S0, 1, 0), "30");
    doc.redo();
    let lost = doc.dropped_on_save();
    assert!(
        lost.iter()
            .any(|l| l.contains("conditional") && l.contains("First"))
            && lost
                .iter()
                .any(|l| l.contains("validation") && l.contains("First"))
            && lost.len() == 2,
        "{lost:?}"
    );
    // Over the open file: the source is released and the document re-opened on the result.
    save(&mut doc, &a);
    std::fs::copy(&a, &b).unwrap();
    assert_eq!(tabs(&doc), ["First", "Mid", "Last"]);
    assert_eq!(doc.sheets().len(), 3);
    assert!(!doc.is_dirty());
    assert_no_dangling(&b);
    let all = parts(&b);
    assert!(
        !all.iter()
            .any(|n| n.contains("table") || n.contains("comments") || n.contains("sheet4")),
        "{all:?}"
    );
    let wb = part(&b, "xl/workbook.xml");
    assert!(wb.contains(r#"name="LastOnly" localSheetId="2">Last!$B$2<"#));
    assert!(wb.contains(r#"name="Rate">#REF!<"#), "{wb}");
    // Not a definition that can be read: it does not wait for the next sheet called `Data`.
    assert!(wb.contains(r#"name="Areas">#REF!<"#), "{wb}");
    assert!(!wb.contains("Own") && !wb.contains("Data"), "{wb}");
    let one = part(&b, "xl/worksheets/sheet1.xml").replace("&apos;", "'");
    assert!(one.contains(r##"location="#REF!""##) && !one.contains("Data!"));
    assert!(one.contains("Mid!$B$2&gt;1"));
}

/// `First!B2` names `Data` in a way that cannot be read, but `First` is gone: nobody could fix it.
#[test]
fn a_formula_on_a_deleted_sheet_blocks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.xlsx");
    write_book(&p);
    let mut doc = open(&p);
    doc.delete_sheet(S0).unwrap();
    doc.delete_sheet(S1).unwrap();
    assert_eq!(tabs(&doc), ["Mid", "Last"]);
    doc.undo();
    doc.undo();
    assert_eq!(tabs(&doc), ["First", "Data", "Mid", "Last"]);
    assert_eq!(text(&doc, S0, 1, 1), "=Data!Own+1");
    assert_eq!(shown(&mut doc, S0, 0, 0), "20");
}

/// A save gives the sheets new ids: cells cut before it would be moved from another sheet.
#[test]
fn a_cut_ends_when_a_save_renumbers_the_sheets() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = four();
    let cell = |c| CellRange {
        r0: 0,
        c0: c,
        r1: 0,
        c1: c,
    };
    doc.move_sheet(S1, 0).unwrap();
    let clip = doc.cut(S1, cell(0)).unwrap();
    save(&mut doc, &dir.path().join("a.xlsx"));
    assert_eq!(tabs(&doc), ["Sheet2", "Sheet1", "Sheet3", "Sheet4"]);
    let e = doc.paste(S1, cell(2), &clip, PasteMode::All).unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    settle(&mut doc);
    assert_eq!(text(&doc, S1, 0, 0), "1");
    assert_eq!(text(&doc, S1, 0, 2), "");
    assert!(!doc.is_dirty());
}

/// The document would be left with the CSV's one sheet.
#[test]
fn a_csv_is_not_saved_over_itself_while_there_are_other_sheets() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("in.csv");
    std::fs::write(&p, "a,b\n1,2\n").unwrap();
    let mut doc = open(&p);
    let s = doc.add_sheet(Some(S0)).unwrap();
    doc.set_cell(s, 0, 0, "keep me").unwrap();
    let csv = SaveFormat::Csv {
        delimiter: b',',
        bom: false,
    };
    for active in [S0, s] {
        doc.set_active_sheet(active);
        let id = doc.save(&p, csv.clone(), SaveScope::WholeSheet);
        let r = wait_job(&mut doc, id);
        assert!(
            matches!(&r, JobResult::Failed(m) if m.contains("other sheets")),
            "{r:?}"
        );
    }
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "a,b\n1,2\n");
    assert_eq!(text(&doc, s, 0, 0), "keep me");
    // To another file each sheet can be saved, and the document stays as it is.
    let out = dir.path().join("out.csv");
    let id = doc.save(&out, csv.clone(), SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert!(std::fs::read_to_string(&out).unwrap().contains("keep me"));
    assert_eq!(doc.sheets().len(), 2);
    // Alone again, the sheet is saved over its file.
    doc.delete_sheet(s).unwrap();
    doc.set_cell(S0, 0, 0, "9").unwrap();
    let id = doc.save(&p, csv, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert!(std::fs::read_to_string(&p).unwrap().contains("9,2"));
}

#[test]
fn a_sort_follows_its_sheet_through_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.xlsx");
    let mut doc = four();
    for r in 0..5u64 {
        doc.set_cell(S1, r, 0, &r.to_string()).unwrap();
    }
    let id = doc.sort(
        S1,
        vec![vg_core::SortKey {
            col: 0,
            descending: true,
            kind: vg_core::SortKind::Auto,
        }],
    );
    wait_job(&mut doc, id);
    doc.move_sheet(S1, 0).unwrap();
    doc.delete_sheet(S2).unwrap();
    save(&mut doc, &p);
    assert_eq!(doc.take_sheet_map(), Some(vec![S1, S0, S3]));
    // Sorted again in the background when the file was not loaded yet.
    let start = Instant::now();
    while shown(&mut doc, S0, 0, 0) != "4" {
        assert!(start.elapsed() < Duration::from_secs(20), "still sorted");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(shown(&mut doc, S1, 0, 0), "1");
    assert_eq!(shown(&mut doc, S2, 0, 0), "4");
}

#[test]
fn a_csv_with_added_sheets_says_what_a_csv_save_drops() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("in.csv");
    std::fs::write(&p, "a,b\n1,2\n3,4\n").unwrap();
    let mut doc = open(&p);
    assert_eq!(doc.dropped_on_csv_save(S0), None);
    let s = doc.add_sheet(Some(S0)).unwrap();
    doc.set_cell(s, 0, 0, "=SUM(in!A:A)").unwrap();
    let w = doc.dropped_on_csv_save(S0).unwrap();
    assert!(w.contains("only \"in\"") && w.contains("\"Sheet2\""), "{w}");
    assert!(doc.dropped_on_csv_save(s).unwrap().contains("not \"in\""));
    let x = dir.path().join("out.xlsx");
    save(&mut doc, &x);
    let back = open(&x);
    assert_eq!(tabs(&back), ["in", "Sheet2"]);
    assert_eq!(text(&back, S1, 0, 0), "=SUM(in!A:A)");
}

/// Deleting, undoing, moving and renaming a big sheet touches none of its cells.
#[test]
fn a_big_sheet_costs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("big.csv");
    let mut w = std::io::BufWriter::new(std::fs::File::create(&p).unwrap());
    for i in 0..600_000u32 {
        writeln!(w, "{i},{},text {i}", i % 7).unwrap();
    }
    w.flush().unwrap();
    drop(w);
    let mut doc = open(&p);
    let start = Instant::now();
    while !doc.grid(S0).shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
    let last = doc.grid(S0).shape().rows - 1;
    // A filled column of formulas (a virtual block), one of which names the sheet.
    doc.set_cell(S0, 0, 3, "=A1*2+big!B1").unwrap();
    doc.fill_down(
        S0,
        CellRange {
            r0: 0,
            c0: 3,
            r1: last,
            c1: 3,
        },
    )
    .unwrap();
    let s = doc.add_sheet(Some(S0)).unwrap();
    doc.set_cell(s, 0, 0, "=big!A5").unwrap();
    let at = |doc: &mut Document| shown(doc, S0, last, 3);
    let before = at(&mut doc);
    let start = Instant::now();
    doc.rename_sheet(S0, "Huge").unwrap();
    doc.move_sheet(S0, 1).unwrap();
    doc.delete_sheet(S0).unwrap();
    doc.undo();
    let took = start.elapsed();
    assert!(took < Duration::from_secs(1), "{took:?}");
    assert_eq!(doc.grid(S0).shape().rows, last + 1);
    assert!(text(&doc, S0, last, 3).contains("Huge!B"));
    assert_eq!(at(&mut doc), before);
    doc.undo();
    doc.undo();
    assert!(text(&doc, S0, last, 3).contains("big!B"));
    assert_eq!(at(&mut doc), before);
}
