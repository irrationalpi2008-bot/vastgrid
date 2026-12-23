//! External 3D references (`[1]Jan:Mar!A1`) and removing the links nothing reads: what the
//! Edit Links dialog lists, and what an XLSX save keeps, renumbers and writes.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{CellWindow, Col, NoopNotifier, SheetId};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const S0: SheetId = SheetId(0);

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vg-unused-links-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn link_part(sheets: &[&str], cell: Option<(&str, &str)>) -> String {
    let names: String = sheets
        .iter()
        .map(|s| format!(r#"<sheetName val="{s}"/>"#))
        .collect();
    let data: String = sheets
        .iter()
        .enumerate()
        .map(|(i, _)| match cell {
            Some((r, v)) => {
                let row: String = r.chars().filter(char::is_ascii_digit).collect();
                format!(
                    r#"<sheetData sheetId="{i}"><row r="{row}"><cell r="{r}"><v>{v}</v></cell></row></sheetData>"#
                )
            }
            None => format!(r#"<sheetData sheetId="{i}"/>"#),
        })
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><externalBook r:id="rId1"><sheetNames>{names}</sheetNames><sheetDataSet>{data}</sheetDataSet></externalBook></externalLink>"#
    )
}

fn link_rels(target: &str) -> String {
    format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath" Target="{target}" TargetMode="External"/></Relationships>"#
    )
}

/// A workbook with four links: 1 (`Jan`, `Feb`, `Mar`, read through a 3D reference), 2 (read by
/// nothing), 3 (read by a cell) and 4 (read only by a defined name).
fn four_links(path: &Path, sheet_formulas: &str) {
    let links = [
        (vec!["Jan", "Feb", "Mar"], ("A1", "1"), "Q1.xlsx"),
        (vec!["Old"], ("A1", "99"), "Old.xlsx"),
        (vec!["Data"], ("C3", "5"), "Data.xlsx"),
        (vec!["Data"], ("C3", "7"), "Rates.xlsx"),
    ];
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let o = zip::write::SimpleFileOptions::default();
    let mut put = |name: &str, body: &str| {
        z.start_file(name, o).unwrap();
        z.write_all(body.as_bytes()).unwrap();
    };
    let ct_links: String = (1..=links.len())
        .map(|i| format!(r#"<Override PartName="/xl/externalLinks/externalLink{i}.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.externalLink+xml"/>"#))
        .collect();
    put(
        "[Content_Types].xml",
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>{ct_links}</Types>"#
        ),
    );
    put(
        "_rels/.rels",
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
    );
    let refs: String = (1..=links.len())
        .map(|i| format!(r#"<externalReference r:id="rIdE{i}"/>"#))
        .collect();
    put(
        "xl/workbook.xml",
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets><externalReferences>{refs}</externalReferences><definedNames><definedName name="Tax">[4]Data!$C$3</definedName></definedNames></workbook>"#
        ),
    );
    let rels: String = (1..=links.len())
        .map(|i| format!(r#"<Relationship Id="rIdE{i}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLink" Target="externalLinks/externalLink{i}.xml"/>"#))
        .collect();
    put(
        "xl/_rels/workbook.xml.rels",
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>{rels}</Relationships>"#
        ),
    );
    put(
        "xl/worksheets/sheet1.xml",
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{sheet_formulas}</sheetData></worksheet>"#
        ),
    );
    for (i, (sheets, cell, file)) in links.iter().enumerate() {
        let n = i + 1;
        put(
            &format!("xl/externalLinks/externalLink{n}.xml"),
            &link_part(sheets, Some(*cell)),
        );
        put(
            &format!("xl/externalLinks/_rels/externalLink{n}.xml.rels"),
            &link_rels(file),
        );
    }
    z.finish().unwrap();
}

/// `A1` reads link 1 through a 3D reference, `A2` link 3, `A3` the name of link 4.
fn standard(dir: &Path) -> PathBuf {
    let p = dir.join("four.xlsx");
    four_links(
        &p,
        r#"<row r="1"><c r="A1"><f>SUM('[1]Jan:Mar'!A1)</f><v>3</v></c></row><row r="2"><c r="A2"><f>[3]Data!C3*2</f><v>10</v></c></row><row r="3"><c r="A3"><f>Tax</f><v>7</v></c></row>"#,
    );
    p
}

fn open_ready(path: &Path) -> Document {
    let mut doc = Document::open(path, Arc::new(NoopNotifier)).unwrap();
    wait(&mut doc, |d| d.source_formulas_ready());
    wait(&mut doc, |_| true);
    doc
}

fn wait(doc: &mut Document, mut cond: impl FnMut(&Document) -> bool) {
    let start = Instant::now();
    loop {
        doc.poll();
        if !doc.is_recalculating() && cond(doc) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn edit_text(doc: &Document, row: u64, col: Col) -> String {
    doc.grid(S0).edit_text(row, col)
}

fn text(doc: &Document, row: u64, col: Col) -> String {
    let g = doc.grid(S0);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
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

fn save(doc: &mut Document, path: &Path) {
    let id = doc.save(path, SaveFormat::Xlsx, SaveScope::WholeSheet);
    let r = wait_job(doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
    wait(doc, |d| d.source_formulas_ready());
}

fn raw(path: &Path, name: &str) -> Option<String> {
    let mut z = zip::ZipArchive::new(std::fs::File::open(path).ok()?).ok()?;
    let mut e = z.by_name(name).ok()?;
    let mut v = String::new();
    e.read_to_string(&mut v).ok()?;
    Some(v)
}

fn link_parts(path: &Path) -> usize {
    (1..10)
        .filter(|i| raw(path, &format!("xl/externalLinks/externalLink{i}.xml")).is_some())
        .count()
}

#[test]
fn a_3d_reference_into_a_linked_workbook_calculates_and_round_trips() {
    let dir = tmp("3d");
    let p = standard(&dir);
    let mut doc = open_ready(&p);
    // Sheets Jan, Feb, Mar of the link each cache A1 = 1.
    assert_eq!(text(&doc, 0, 0), "3");
    assert_eq!(edit_text(&doc, 0, 0), "=SUM([Q1.xlsx]Jan:Mar!A1)");
    // Typing one against the link (by file name) stores it as the file does.
    doc.set_cell(S0, 4, 0, "=SUM('[Q1.xlsx]Jan:Feb'!A1)")
        .unwrap();
    wait(&mut doc, |_| true);
    assert_eq!(text(&doc, 4, 0), "2");
    let out = dir.join("out.xlsx");
    save(&mut doc, &out);
    let sheet = raw(&out, "xl/worksheets/sheet1.xml").unwrap();
    assert!(sheet.contains("SUM([1]Jan:Mar!A1)"), "{sheet}");
    assert!(sheet.contains("SUM([1]Jan:Feb!A1)"), "{sheet}");
    let doc = open_ready(&out);
    assert_eq!(text(&doc, 0, 0), "3");
    assert_eq!(text(&doc, 4, 0), "2");
}

#[test]
fn unused_links_are_found_by_formulas_and_names() {
    let dir = tmp("find");
    let doc = open_ready(&standard(&dir));
    // Link 2 only; 3 is read by a cell, 4 by a defined name, 1 by a 3D reference.
    assert_eq!(doc.unused_links().unwrap(), vec![2]);
}

#[test]
fn remove_unused_links_drops_them_from_the_list_and_the_file() {
    let dir = tmp("remove");
    let mut doc = open_ready(&standard(&dir));
    assert_eq!(doc.external_links().len(), 4);
    assert_eq!(doc.remove_unused_links().unwrap(), 1);
    // The others keep their numbers in this session.
    let idx: Vec<usize> = doc.external_links().iter().map(|l| l.index).collect();
    assert_eq!(idx, vec![1, 3, 4]);
    assert_eq!(doc.unused_links().unwrap(), Vec::<usize>::new());
    assert_eq!(doc.remove_unused_links().unwrap(), 0);
    assert_eq!(text(&doc, 1, 0), "10");
    let out = dir.join("out.xlsx");
    save(&mut doc, &out);
    // Three link parts; formulas and the defined name follow the renumbering.
    assert_eq!(link_parts(&out), 3);
    let sheet = raw(&out, "xl/worksheets/sheet1.xml").unwrap();
    assert!(sheet.contains("SUM([1]Jan:Mar!A1)"), "{sheet}");
    assert!(sheet.contains("[2]Data!C3*2"), "{sheet}");
    let wb = raw(&out, "xl/workbook.xml").unwrap();
    assert!(wb.contains("[3]Data!$C$3"), "{wb}");
    assert!(!wb.contains("[4]"), "{wb}");
    let rels = |n: usize| {
        raw(
            &out,
            &format!("xl/externalLinks/_rels/externalLink{n}.xml.rels"),
        )
    };
    assert!(rels(1).unwrap().contains("Q1.xlsx"));
    assert!(rels(2).unwrap().contains("Data.xlsx"));
    assert!(rels(3).unwrap().contains("Rates.xlsx"));
    // And it reads back the same.
    let doc = open_ready(&out);
    assert_eq!(doc.external_links().len(), 3);
    assert_eq!(text(&doc, 0, 0), "3");
    assert_eq!(text(&doc, 1, 0), "10");
    assert_eq!(text(&doc, 2, 0), "7");
    assert_eq!(edit_text(&doc, 1, 0), "=[Data.xlsx]Data!C3*2");
}

#[test]
fn a_save_drops_links_nothing_reads_without_being_asked() {
    let dir = tmp("save");
    let mut doc = open_ready(&standard(&dir));
    let out = dir.join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(link_parts(&out), 3);
    // Edit away the only formula reading link 3: the next save drops it too.
    let mut doc = open_ready(&out);
    doc.set_cell(S0, 1, 0, "5").unwrap();
    wait(&mut doc, |_| true);
    let out2 = dir.join("out2.xlsx");
    save(&mut doc, &out2);
    assert_eq!(link_parts(&out2), 2);
    let sheet = raw(&out2, "xl/worksheets/sheet1.xml").unwrap();
    assert!(sheet.contains("SUM([1]Jan:Mar!A1)"), "{sheet}");
    let wb = raw(&out2, "xl/workbook.xml").unwrap();
    assert!(wb.contains("[2]Data!$C$3"), "{wb}");
}

#[test]
fn a_link_a_formula_that_does_not_parse_names_is_never_renumbered() {
    let dir = tmp("pinned");
    let p = dir.join("p.xlsx");
    // Link 2 is named by text the engine cannot read, so it cannot be rewritten: links 1 and
    // 2 stay (renumbering 2 would leave that text pointing elsewhere); 3, which nothing reads,
    // goes.
    four_links(
        &p,
        r#"<row r="1"><c r="A1"><f>[2]Old!A1+[2]Old!A1:</f><v>1</v></c></row>"#,
    );
    let mut doc = open_ready(&p);
    assert_eq!(doc.unused_links().unwrap(), vec![3]);
    assert_eq!(doc.remove_unused_links().unwrap(), 1);
    let out = dir.join("out.xlsx");
    save(&mut doc, &out);
    let sheet = raw(&out, "xl/worksheets/sheet1.xml").unwrap();
    assert!(sheet.contains("[2]Old!A1"), "{sheet}");
    let rels = raw(&out, "xl/externalLinks/_rels/externalLink2.xml.rels").unwrap();
    assert!(rels.contains("Old.xlsx"), "{rels}");
}

#[test]
fn vstack_of_an_external_3d_reference_stacks_every_sheet() {
    let dir = tmp("vstack");
    let mut doc = open_ready(&standard(&dir));
    doc.set_cell(S0, 0, 2, "=VSTACK('[Q1.xlsx]Jan:Mar'!A1)")
        .unwrap();
    wait(&mut doc, |_| true);
    for r in 0..3 {
        assert_eq!(text(&doc, r, 2), "1", "row {r}");
    }
    assert_eq!(text(&doc, 3, 2), "");
}

#[test]
fn formulas_of_a_filled_column_keep_their_link() {
    let dir = tmp("fill");
    let mut doc = open_ready(&standard(&dir));
    // Link 3 is read by A2 only; fill it down (a block, not cells) and overwrite the first cell:
    // the rest of the column still reads it.
    let range = vg_core::CellRange {
        r0: 1,
        c0: 0,
        r1: 200_000,
        c1: 0,
    };
    doc.fill_down(S0, range).unwrap();
    doc.set_cell(S0, 1, 0, "1").unwrap();
    wait(&mut doc, |_| true);
    let unused = doc.unused_links().unwrap();
    assert_eq!(unused, vec![2]);
    let out = dir.join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(link_parts(&out), 3);
    let sheet = raw(&out, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains("[2]Data!C"),
        "{}",
        &sheet[300..900.min(sheet.len())]
    );
}

#[test]
fn a_removed_link_cannot_be_typed_again() {
    let dir = tmp("typed");
    let mut doc = open_ready(&standard(&dir));
    assert_eq!(doc.remove_unused_links().unwrap(), 1);
    assert!(doc.set_cell(S0, 5, 0, "=[2]Old!A1").is_err());
    assert!(doc.set_cell(S0, 5, 0, "=[Old.xlsx]Old!A1").is_err());
    let out = dir.join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(link_parts(&out), 3);
}
