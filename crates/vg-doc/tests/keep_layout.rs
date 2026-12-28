//! How a sheet of an XLSX is shown and printed (frozen panes, zoom, tab colour, row heights, page
//! setup, headers, page breaks) survives a save, and follows rows and columns.
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{NoopNotifier, SheetId};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const S0: SheetId = SheetId(0);

const SHEET_PR: &str =
    r#"<sheetPr><tabColor rgb="FF00B050"/><pageSetUpPr fitToPage="1"/></sheetPr>"#;
const VIEW: &str = r#"<sheetViews><sheetView showGridLines="0" zoomScale="85" zoomScaleNormal="85" workbookViewId="0"><pane xSplit="1" ySplit="2" topLeftCell="B3" activePane="bottomRight" state="frozen"/><selection pane="bottomRight" activeCell="B3" sqref="B3"/></sheetView></sheetViews><sheetFormatPr defaultColWidth="12.5" defaultRowHeight="18" customHeight="1"/>"#;
const ROWS: &str = r#"<row r="1" ht="30" customHeight="1"><c r="A1"><v>1</v></c><c r="B1"><v>9</v></c></row><row r="2" ht="44.25" customHeight="1"/><row r="3" ht="99"><c r="A3"><v>3</v></c></row><row r="4" ht="20.5" customHeight="1"><c r="A4"><v>4</v></c></row><row r="5" ht="20.5" customHeight="1"><c r="A5"><v>5</v></c></row><row r="9" ht="12" customHeight="1"/>"#;
const PAGE: &str = r#"<printOptions horizontalCentered="1" gridLines="1"/><pageMargins left="0.25" right="0.25" top="0.5" bottom="0.5" header="0.1" footer="0.1"/><pageSetup paperSize="9" fitToHeight="0" orientation="landscape"/><headerFooter differentFirst="1"><oddHeader>&amp;CR&amp;&amp;D &lt;2026&gt;</oddHeader><oddFooter>&amp;P of &amp;N</oddFooter></headerFooter><rowBreaks count="2" manualBreakCount="2"><brk id="3" max="16383" man="1"/><brk id="4" max="16383" man="1"/></rowBreaks><colBreaks count="1" manualBreakCount="1"><brk id="2" max="1048575" man="1"/></colBreaks>"#;

/// A workbook of one sheet: what comes before the cells, the rows, what comes after.
fn write_book(path: &Path, before: &str, rows: &str, after: &str) {
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let rel = "http://schemas.openxmlformats.org/package/2006/relationships";
    for (n, d) in [
        ("[Content_Types].xml", r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#.to_string()),
        ("_rels/.rels", format!(r#"<Relationships xmlns="{rel}"><Relationship Id="rId1" Type="{NS_R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#)),
        ("xl/workbook.xml", format!(r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets><sheet name="A" sheetId="1" r:id="rId1"/></sheets></workbook>"#)),
        ("xl/_rels/workbook.xml.rels", format!(r#"<Relationships xmlns="{rel}"><Relationship Id="rId1" Type="{NS_R}/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#)),
        ("xl/worksheets/sheet1.xml", format!(r#"<worksheet xmlns="{NS}" xmlns:r="{NS_R}">{before}<sheetData>{rows}</sheetData>{after}</worksheet>"#)),
    ] {
        z.start_file(n, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(d.as_bytes()).unwrap();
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
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn open(p: &Path) -> Document {
    let mut doc = Document::open(p, Arc::new(NoopNotifier)).unwrap();
    let start = Instant::now();
    while !(doc.grid(S0).shape().rows_exact && doc.source_formulas_ready()) {
        doc.poll();
        assert!(start.elapsed() < Duration::from_secs(60), "not loaded");
        std::thread::sleep(Duration::from_millis(2));
    }
    doc
}

fn save(doc: &mut Document, out: &Path, scope: SaveScope) {
    let id = doc.save(out, SaveFormat::Xlsx, scope);
    let r = wait_job(doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
}

/// The worksheet `n` (from 1) of a file.
fn sheet(p: &Path, n: usize) -> String {
    let mut z = zip::ZipArchive::new(std::fs::File::open(p).unwrap()).unwrap();
    let mut s = String::new();
    z.by_name(&format!("xl/worksheets/sheet{n}.xml"))
        .unwrap()
        .read_to_string(&mut s)
        .unwrap();
    s
}

/// The height of every row that has one: `1:30 2:44.25`.
fn heights(xml: &str) -> String {
    let attr = |tag: &str, a: &str| {
        let i = tag.find(&format!(" {a}=\""))? + a.len() + 3;
        tag[i..].split('"').next().map(str::to_string)
    };
    xml.split("<row")
        .skip(1)
        .filter_map(|r| r.split('>').next())
        .filter_map(|t| Some(format!("{}:{}", attr(t, "r")?, attr(t, "ht")?)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn breaks(xml: &str, which: &str) -> Vec<u32> {
    let Some((_, s)) = xml.split_once(&format!("<{which} ")) else {
        return Vec::new();
    };
    let s = s.split(&format!("</{which}>")).next().unwrap();
    s.split("<brk id=\"")
        .skip(1)
        .map(|b| b.split('"').next().unwrap().parse().unwrap())
        .collect()
}

fn full(dir: &Path) -> Document {
    let a = dir.join("a.xlsx");
    write_book(&a, &format!("{SHEET_PR}{VIEW}"), ROWS, PAGE);
    open(&a)
}

#[test]
fn a_save_keeps_how_the_sheet_looks() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = full(dir.path());
    assert!(doc.dropped_on_save().is_empty());
    doc.set_cell(S0, 0, 0, "7").unwrap();
    let b = dir.path().join("b.xlsx");
    save(&mut doc, &b, SaveScope::WholeSheet);
    let x = sheet(&b, 1);
    assert!(x.contains(&format!("{SHEET_PR}<dimension")), "{x}");
    let view = VIEW.replace("<sheetView ", "<sheetView tabSelected=\"1\" ");
    assert!(x.contains(&view), "{x}");
    assert!(x.contains(PAGE), "{x}");
    // Row 3 has the height Excel worked out: it does so again.
    assert_eq!(heights(&x), "1:30 2:44.25 4:20.5 5:20.5 9:12");
    // Nothing is lost by the next save either.
    let mut doc = open(&b);
    doc.set_cell(S0, 0, 0, "8").unwrap();
    let c = dir.path().join("c.xlsx");
    save(&mut doc, &c, SaveScope::WholeSheet);
    assert_eq!(sheet(&c, 1), x.replace("<v>7</v>", "<v>8</v>"));
}

#[test]
fn the_layout_follows_rows_and_columns() {
    let dir = tempfile::tempdir().unwrap();
    let b = dir.path().join("b.xlsx");
    let check = |edit: fn(&mut Document), pane: &str, rows: &str, brk: [&[u32]; 2]| {
        let mut doc = full(dir.path());
        edit(&mut doc);
        save(&mut doc, &b, SaveScope::WholeSheet);
        let x = sheet(&b, 1);
        let got = x
            .split("<pane")
            .nth(1)
            .map_or("", |p| p.split(" activePane").next().unwrap().trim_start());
        assert_eq!(got, pane, "{x}");
        assert_eq!(heights(&x), rows);
        assert_eq!(breaks(&x, "rowBreaks"), brk[0]);
        assert_eq!(breaks(&x, "colBreaks"), brk[1]);
    };
    // Among the frozen rows: they stay together.
    check(
        |d| d.insert_rows(S0, 1, 2).unwrap(),
        r#"xSplit="1" ySplit="4" topLeftCell="B5""#,
        "1:30 4:44.25 6:20.5 7:20.5 11:12",
        [&[5, 6], &[2]],
    );
    // Between two rows of one height.
    check(
        |d| d.insert_rows(S0, 4, 1).unwrap(),
        r#"xSplit="1" ySplit="2" topLeftCell="B3""#,
        "1:30 2:44.25 4:20.5 5:20.5 6:20.5 10:12",
        [&[3, 5], &[2]],
    );
    // The frozen rows, and the row between the breaks.
    check(
        |d| {
            d.delete_rows(S0, 3, 1).unwrap();
            d.delete_rows(S0, 0, 2).unwrap();
        },
        r#"xSplit="1" topLeftCell="B1""#,
        "2:20.5 6:12",
        [&[1], &[2]],
    );
    check(
        |d| {
            d.insert_cols(S0, 1, 1).unwrap();
            d.delete_cols(S0, 0, 1).unwrap();
        },
        r#"ySplit="2" topLeftCell="A3""#,
        "1:30 2:44.25 4:20.5 5:20.5 9:12",
        [&[3, 4], &[2]],
    );
    check(
        |d| {
            d.insert_rows(S0, 1, 2).unwrap();
            assert!(d.undo());
            // (An unedited document is saved as the copy of its file.)
            d.set_cell(S0, 0, 0, "7").unwrap();
        },
        r#"xSplit="1" ySplit="2" topLeftCell="B3""#,
        "1:30 2:44.25 4:20.5 5:20.5 9:12",
        [&[3, 4], &[2]],
    );
}

#[test]
fn a_duplicate_looks_like_its_sheet() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = full(dir.path());
    doc.duplicate_sheet(S0).unwrap();
    let b = dir.path().join("b.xlsx");
    save(&mut doc, &b, SaveScope::WholeSheet);
    let (one, two) = (sheet(&b, 1), sheet(&b, 2));
    assert_eq!(one, two.replace(" tabSelected=\"1\"", ""));
    assert!(two.contains(PAGE));
}

#[test]
fn an_exported_view_keeps_what_is_not_about_single_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = full(dir.path());
    let key = vg_core::SortKey {
        col: 0,
        descending: true,
        kind: vg_core::SortKind::Auto,
    };
    let id = doc.sort(S0, vec![key]);
    wait_job(&mut doc, id);
    let lost = doc.dropped_on_save_as(SaveScope::CurrentView);
    assert!(
        lost.iter()
            .any(|l| l.starts_with("row heights and page breaks between rows on A")),
        "{lost:?}"
    );
    let b = dir.path().join("b.xlsx");
    save(&mut doc, &b, SaveScope::CurrentView);
    let x = sheet(&b, 1);
    assert_eq!(heights(&x), "");
    assert_eq!(breaks(&x, "rowBreaks"), [0u32; 0]);
    assert_eq!(breaks(&x, "colBreaks"), [2]);
    assert!(x.contains(SHEET_PR) && x.contains(r#"xSplit="1" ySplit="2""#));
    assert!(x.contains(r#"orientation="landscape""#));
}

/// A sheet that does not fit in one worksheet any more: what is about its first rows stays with
/// them, the rest is on all of its worksheets.
#[test]
fn a_split_sheet_looks_alike_on_every_worksheet() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.xlsx");
    let rows = format!(r#"{ROWS}<row r="1048576"><c r="A1048576"><v>5</v></c></row>"#);
    write_book(&a, &format!("{SHEET_PR}{VIEW}"), &rows, PAGE);
    let mut doc = open(&a);
    doc.insert_rows(S0, 2, 1).unwrap();
    let b = dir.path().join("b.xlsx");
    save(&mut doc, &b, SaveScope::WholeSheet);
    let (one, two) = (sheet(&b, 1), sheet(&b, 2));
    for x in [&one, &two] {
        assert!(x.contains(SHEET_PR), "{x}");
        assert!(x.contains(r#"showGridLines="0" zoomScale="85""#));
        assert!(x.contains(r#"orientation="landscape""#) && x.contains("<oddHeader>"));
        assert_eq!(breaks(x, "colBreaks"), [2]);
    }
    assert!(one.contains(r#"<pane xSplit="1" ySplit="2" topLeftCell="B3""#));
    assert_eq!(heights(&one), "1:30 2:44.25 5:20.5 6:20.5 10:12");
    assert_eq!(breaks(&one, "rowBreaks"), [4, 5]);
    assert!(two.contains(r#"<pane xSplit="1" topLeftCell="B1" activePane="topRight""#));
    assert_eq!(heights(&two), "");
    assert_eq!(breaks(&two, "rowBreaks"), [0u32; 0]);
}

/// What Excel would call a damaged file is not written, whatever the file has.
#[test]
fn only_valid_settings_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.xlsx");
    write_book(
        &a,
        r#"<sheetPr codeName="x"><tabColor rgb="red" theme="4" tint="9"/></sheetPr><sheetViews><sheetView zoomScale="9999" view="odd" showZeros="maybe" rightToLeft="true"><pane ySplit="-3" xSplit="99999" state="frozen"/></sheetView><sheetView showGridLines="0" workbookViewId="1"/></sheetViews><sheetFormatPr defaultRowHeight="NaN" zeroHeight="1"/>"#,
        r#"<row r="2" ht="-1" customHeight="1"/><row r="3" ht="inf" customHeight="1"/><row r="4" ht="7" customHeight="1"/><row r="4" ht="8" customHeight="1"/>"#,
        &format!(
            r#"<customSheetViews><customSheetView guid="{{0}}"><pane ySplit="5" state="frozen"/><pageMargins left="9" right="9" top="9" bottom="9" header="9" footer="9"/><headerFooter><oddHeader>custom</oddHeader></headerFooter></customSheetView></customSheetViews><pageMargins left="1"/><pageSetup scale="5" orientation="up" copies="2" paperWidth="100mm" paperHeight="-5mm" r:id="rId9"/><headerFooter><oddHeader>&amp;L&amp;G&amp;&amp;G&#xFFFE;</oddHeader><evenHeader>{}</evenHeader><oddFooter/></headerFooter><rowBreaks><brk id="0" man="1"/><brk id="4"/><brk id="9" min="7" max="5" man="1"/></rowBreaks>"#,
            "x".repeat(300)
        ),
    );
    let mut doc = open(&a);
    assert_eq!(
        doc.dropped_on_save(),
        [
            "hidden rows on A",
            "a page header or footer (longer than Excel allows) on A"
        ]
    );
    doc.set_cell(S0, 0, 0, "1").unwrap();
    let b = dir.path().join("b.xlsx");
    save(&mut doc, &b, SaveScope::WholeSheet);
    let x = sheet(&b, 1);
    for want in [
        r#"<sheetPr><tabColor theme="4"/></sheetPr>"#,
        r#"<sheetViews><sheetView tabSelected="1" rightToLeft="1" workbookViewId="0"/></sheetViews><sheetFormatPr defaultRowHeight="15"/>"#,
        r#"<pageMargins left="0.7" right="0.7" top="0.75" bottom="0.75" header="0.3" footer="0.3"/><pageSetup paperWidth="100mm" copies="2"/><headerFooter><oddHeader>&amp;L&amp;&amp;G</oddHeader></headerFooter><rowBreaks count="1" manualBreakCount="1"><brk id="9" min="5" max="5" man="1"/></rowBreaks></worksheet>"#,
    ] {
        assert!(x.contains(want), "{want} in {x}");
    }
    assert_eq!(heights(&x), "4:7");
}
