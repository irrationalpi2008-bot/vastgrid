//! Extended (x14) conditional formats and data validations, formulas that refer to other
//! sheets, and comments of a sorted or filtered sheet, through `Document::save`.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{CmpOp, NoopNotifier, Notifier, Pred, SheetId, SortKey, Value};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const X14: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
const XM: &str = "http://schemas.microsoft.com/office/excel/2006/main";
const BAR: &str = "{11111111-2222-3333-4444-555555555555}";
const ICONS: &str = "{22222222-2222-3333-4444-555555555555}";
const CROSS: &str = "{33333333-2222-3333-4444-555555555555}";

/// The base rule of the extended data bar on B2:B6 and a rule reading sheet "Lists".
fn base_cf() -> String {
    format!(
        r#"<conditionalFormatting sqref="B2:B6"><cfRule type="dataBar" priority="1"><dataBar><cfvo type="min"/><cfvo type="max"/><color rgb="FF638EC6"/></dataBar><extLst><ext uri="{{B025F937-C7B1-47D3-B67F-A62EFF666E3E}}" xmlns:x14="{X14}"><x14:id>{BAR}</x14:id></ext></extLst></cfRule></conditionalFormatting><conditionalFormatting sqref="A2:A6"><cfRule type="expression" priority="2"><formula>Lists!$B$3&gt;0</formula></cfRule></conditionalFormatting>"#
    )
}

const BASE_DV: &str = r#"<dataValidations count="2"><dataValidation type="list" allowBlank="1" sqref="D2:D6"><formula1>Lists!$A$2:$A$5</formula1></dataValidation><dataValidation type="list" sqref="E2:E6"><formula1>$A$2:$A$6</formula1></dataValidation></dataValidations>"#;

/// The worksheet extensions Excel writes: a gradient-less data bar, a custom icon set with a
/// formula threshold, a rule that reads another sheet (with its own format) and a list over
/// another sheet.
fn ext() -> String {
    format!(
        concat!(
            r#"<extLst><ext uri="{{78C0D931-6437-407d-A8EE-F0AAD7539E65}}" xmlns:x14="{x14}"><x14:conditionalFormattings>"#,
            r#"<x14:conditionalFormatting xmlns:xm="{xm}"><x14:cfRule type="dataBar" id="{bar}"><x14:dataBar minLength="0" maxLength="100" border="1" gradient="0"><x14:cfvo type="autoMin"/><x14:cfvo type="autoMax"/><x14:borderColor rgb="FF638EC6"/><x14:negativeFillColor rgb="FFFF0000"/><x14:axisColor rgb="FF000000"/></x14:dataBar></x14:cfRule><xm:sqref>B2:B6</xm:sqref></x14:conditionalFormatting>"#,
            r#"<x14:conditionalFormatting xmlns:xm="{xm}"><x14:cfRule type="iconSet" priority="3" id="{icons}"><x14:iconSet iconSet="3Stars"><x14:cfvo type="percent"><xm:f>0</xm:f></x14:cfvo><x14:cfvo type="num"><xm:f>$A$3</xm:f></x14:cfvo><x14:cfvo type="percent"><xm:f>67</xm:f></x14:cfvo></x14:iconSet></x14:cfRule><xm:sqref>C2:C6</xm:sqref></x14:conditionalFormatting>"#,
            r#"<x14:conditionalFormatting xmlns:xm="{xm}"><x14:cfRule type="expression" priority="4" id="{cross}"><xm:f>A2&gt;Lists!$A$4</xm:f><x14:dxf><font><b/><color rgb="FF9C0006"/></font><fill><patternFill><bgColor rgb="FFFFC7CE"/></patternFill></fill></x14:dxf></x14:cfRule><xm:sqref>A2:A6</xm:sqref></x14:conditionalFormatting>"#,
            r#"</x14:conditionalFormattings></ext>"#,
            r#"<ext uri="{{CCE6A557-97BC-4b89-ADB6-D9C93CAAB3DF}}" xmlns:x14="{x14}"><x14:dataValidations count="1" xmlns:xm="{xm}"><x14:dataValidation type="list" allowBlank="1" showErrorMessage="1" errorTitle="No &amp; no"><x14:formula1><xm:f>Lists!$A$2:$A$5</xm:f></x14:formula1><xm:sqref>F2:F6 H2</xm:sqref></x14:dataValidation></x14:dataValidations></ext></extLst>"#
        ),
        x14 = X14,
        xm = XM,
        bar = BAR,
        icons = ICONS,
        cross = CROSS
    )
}

/// Comments on A2 ("two"), A4 ("four") and B5 ("five"), with note shapes and a thread on A4.
fn comment_parts() -> [(&'static str, String); 4] {
    let shape = |r: u32, c: u32| {
        format!(
            r#"<v:shape id="s{r}"><x:ClientData ObjectType="Note"><x:Anchor>1, 15, {r}, 2, 3, 15, {}, 16</x:Anchor><x:Row>{r}</x:Row><x:Column>{c}</x:Column></x:ClientData></v:shape>"#,
            r + 4
        )
    };
    let note = |a: &str, t: &str| {
        format!(r#"<comment ref="{a}" authorId="0"><text><t>{t}</t></text></comment>"#)
    };
    [
        (
            "xl/comments1.xml",
            format!(
                r#"<comments xmlns="{NS}"><authors><author>A</author></authors><commentList>{}{}{}</commentList></comments>"#,
                note("A2", "two"),
                note("A4", "four"),
                note("B5", "five")
            ),
        ),
        (
            "xl/drawings/vmlDrawing1.vml",
            format!(
                r#"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel">{}{}{}</xml>"#,
                shape(1, 0),
                shape(3, 0),
                shape(4, 1)
            ),
        ),
        (
            "xl/threadedComments/threadedComment1.xml",
            r#"<ThreadedComments xmlns="http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments"><threadedComment ref="A4" personId="{A}" id="{1}"><text>thread four</text></threadedComment></ThreadedComments>"#.into(),
        ),
        (
            "xl/persons/person.xml",
            r#"<personList xmlns="http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments"><person displayName="Ann" id="{A}"/></personList>"#.into(),
        ),
    ]
}

/// Sheets "Data" (A1:B6: a heading row and 5, 3, 1, 4, 2 in column A), `lists` (A1:B6) and
/// "Other", with `after` following Data's rows.
fn write_book(path: &Path, lists: &str, after: &str) {
    let rows = |vals: [&str; 6]| -> String {
        vals.iter()
            .enumerate()
            .map(|(i, v)| {
                let r = i + 1;
                format!(
                    r#"<row r="{r}"><c r="A{r}"><v>{v}</v></c><c r="B{r}"><v>{r}0</v></c></row>"#
                )
            })
            .collect()
    };
    let sheet = |rows: String, after: &str| {
        format!(
            r#"<worksheet xmlns="{NS}" xmlns:r="{NS_R}"><sheetData>{rows}</sheetData>{after}</worksheet>"#
        )
    };
    let rel = |id: u32, ty: &str, target: &str| {
        let ty = match ty {
            "person" | "threadedComment" => {
                format!("http://schemas.microsoft.com/office/2017/10/relationships/{ty}")
            }
            _ => format!("{NS_R}/{ty}"),
        };
        format!(r#"<Relationship Id="rId{id}" Type="{ty}" Target="{target}"/>"#)
    };
    let rels = |body: String| {
        format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{body}</Relationships>"#
        )
    };
    let ss = "application/vnd.openxmlformats-officedocument.spreadsheetml";
    let over = |p: &str, t: &str| format!(r#"<Override PartName="/xl/{p}" ContentType="{t}"/>"#);
    let ct = format!(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="vml" ContentType="application/vnd.openxmlformats-officedocument.vmlDrawing"/>{}{}{}{}{}{}{}</Types>"#,
        over("workbook.xml", &format!("{ss}.sheet.main+xml")),
        over("worksheets/sheet1.xml", &format!("{ss}.worksheet+xml")),
        over("worksheets/sheet2.xml", &format!("{ss}.worksheet+xml")),
        over("worksheets/sheet3.xml", &format!("{ss}.worksheet+xml")),
        over("comments1.xml", &format!("{ss}.comments+xml")),
        over(
            "threadedComments/threadedComment1.xml",
            "application/vnd.ms-excel.threadedcomments+xml"
        ),
        over("persons/person.xml", "application/vnd.ms-excel.person+xml"),
    );
    let mut parts: Vec<(&str, String)> = vec![
        ("[Content_Types].xml", ct),
        (
            "_rels/.rels",
            rels(rel(1, "officeDocument", "xl/workbook.xml")),
        ),
        (
            "xl/workbook.xml",
            format!(
                r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/><sheet name="{lists}" sheetId="2" r:id="rId2"/><sheet name="Other" sheetId="3" r:id="rId3"/></sheets></workbook>"#
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            rels(
                rel(1, "worksheet", "worksheets/sheet1.xml")
                    + &rel(2, "worksheet", "worksheets/sheet2.xml")
                    + &rel(3, "worksheet", "worksheets/sheet3.xml")
                    + &rel(4, "person", "persons/person.xml"),
            ),
        ),
        (
            "xl/worksheets/sheet1.xml",
            sheet(rows(["9", "5", "3", "1", "4", "2"]), after),
        ),
        (
            "xl/worksheets/_rels/sheet1.xml.rels",
            rels(
                rel(1, "vmlDrawing", "../drawings/vmlDrawing1.vml")
                    + &rel(2, "comments", "../comments1.xml")
                    + &rel(
                        3,
                        "threadedComment",
                        "../threadedComments/threadedComment1.xml",
                    ),
            ),
        ),
        (
            "xl/worksheets/sheet2.xml",
            sheet(rows(["1", "2", "3", "4", "5", "6"]), ""),
        ),
        (
            "xl/worksheets/sheet3.xml",
            sheet(rows(["1", "2", "3", "4", "5", "6"]), ""),
        ),
    ];
    parts.extend(comment_parts());
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, data) in parts {
        z.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(data.as_bytes()).unwrap();
    }
    z.finish().unwrap();
}

const LEGACY: &str = r#"<legacyDrawing r:id="rId1"/>"#;

fn full() -> String {
    format!("{}{BASE_DV}{LEGACY}{}", base_cf(), ext())
}

fn open(path: &Path) -> Document {
    let doc = Document::open(path, Arc::new(NoopNotifier) as Arc<dyn Notifier>).unwrap();
    for s in 0..3 {
        let g = doc.grid(SheetId(s));
        let start = Instant::now();
        while !g.shape().rows_exact {
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    doc
}

fn wait(doc: &mut Document, id: JobId) -> JobResult {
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

struct T {
    _dir: tempfile::TempDir,
    out: PathBuf,
    doc: Document,
}

fn setup_with(lists: &str, after: &str) -> T {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_book(&src, lists, after);
    let doc = open(&src);
    T {
        out: dir.path().join("out.xlsx"),
        _dir: dir,
        doc,
    }
}

fn setup() -> T {
    setup_with("Lists", &full())
}

impl T {
    fn save(&mut self, scope: SaveScope) {
        let out = self.out.clone();
        let id = self.doc.save(&out, SaveFormat::Xlsx, scope);
        let r = wait(&mut self.doc, id);
        assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
    }

    fn part(&self, name: &str) -> String {
        let mut z = zip::ZipArchive::new(std::fs::File::open(&self.out).unwrap()).unwrap();
        let mut s = String::new();
        if let Ok(mut f) = z.by_name(name) {
            f.read_to_string(&mut s).unwrap();
        }
        s
    }

    /// Saves and returns the XML of sheet "Data", checked to be well-formed.
    fn saved(&mut self) -> String {
        self.save(SaveScope::WholeSheet);
        let x = self.part("xl/worksheets/sheet1.xml");
        well_formed(&x);
        x
    }
}

/// Every prefix is declared and every element closed.
fn well_formed(xml: &str) {
    let mut r = quick_xml::NsReader::from_str(xml);
    loop {
        match r.read_resolved_event().expect("well-formed") {
            (_, quick_xml::events::Event::Eof) => break,
            (ns, quick_xml::events::Event::Start(_) | quick_xml::events::Event::Empty(_)) => {
                assert!(
                    matches!(ns, quick_xml::name::ResolveResult::Bound(_)),
                    "undeclared prefix in {xml}"
                )
            }
            _ => {}
        }
    }
}

fn has(x: &str, want: &[&str]) {
    for w in want {
        assert!(x.contains(w), "missing {w}\nin {x}");
    }
}

#[test]
fn a_cell_edit_keeps_the_extended_rules() {
    let mut t = setup();
    t.doc.set_cell(SheetId(0), 0, 0, "10").unwrap();
    assert_eq!(t.doc.dropped_on_save(), Vec::<String>::new());
    let x = t.saved();
    has(
        &x,
        &[
            &format!("<x14:id>{BAR}</x14:id>"),
            &format!(
                r#"<x14:cfRule type="dataBar" id="{BAR}"><x14:dataBar minLength="0" maxLength="100" border="1" gradient="0"><x14:cfvo type="autoMin"/>"#
            ),
            r#"<x14:iconSet iconSet="3Stars">"#,
            "<xm:f>A2&gt;Lists!$A$4</xm:f><x14:dxf><font><b/><color",
            "<xm:sqref>B2:B6</xm:sqref>",
            r#"errorTitle="No &amp; no"><x14:formula1><xm:f>Lists!$A$2:$A$5</xm:f></x14:formula1><xm:sqref>F2:F6 H2</xm:sqref>"#,
        ],
    );
    // Schema order: the extension list is the worksheet's last child.
    assert!(x.ends_with("</extLst></worksheet>"), "{x}");
    // And vastgrid reads its own output without a loss.
    assert_eq!(open(&t.out).dropped_on_save(), Vec::<String>::new());
}

#[test]
fn extended_rules_follow_rows_and_columns_of_their_sheet() {
    let mut t = setup();
    t.doc.insert_rows(SheetId(0), 2, 2).unwrap(); // two rows above row 3
    t.doc.insert_cols(SheetId(0), 0, 1).unwrap(); // a column before A
    assert_eq!(t.doc.dropped_on_save(), Vec::<String>::new());
    let x = t.saved();
    has(
        &x,
        &[
            r#"<conditionalFormatting sqref="C2:C8">"#,
            "<xm:sqref>C2:C8</xm:sqref>",
            "<xm:f>$B$5</xm:f>",
            "<xm:sqref>D2:D8</xm:sqref>",
            // Its own sheet moved, Lists did not.
            "<xm:f>B2&gt;Lists!$A$4</xm:f>",
            "<xm:sqref>G2:G8 I2</xm:sqref>",
            "<formula1>$B$2:$B$8</formula1>",
        ],
    );
}

#[test]
fn formulas_follow_edits_of_the_sheet_they_name() {
    let mut t = setup();
    t.doc.insert_rows(SheetId(1), 0, 3).unwrap();
    t.doc.insert_cols(SheetId(1), 0, 1).unwrap();
    assert_eq!(t.doc.dropped_on_save(), Vec::<String>::new());
    let x = t.saved();
    has(
        &x,
        &[
            "<formula>Lists!$C$6&gt;0</formula>",
            "<formula1>Lists!$B$5:$B$8</formula1>",
            "<xm:f>A2&gt;Lists!$B$7</xm:f>",
            "<x14:formula1><xm:f>Lists!$B$5:$B$8</xm:f></x14:formula1>",
            // Areas and same-sheet formulas stay.
            "<formula1>$A$2:$A$6</formula1>",
            r#"sqref="A2:A6""#,
            "<xm:sqref>F2:F6 H2</xm:sqref>",
        ],
    );
}

#[test]
fn formulas_ignore_edits_of_other_sheets() {
    let mut t = setup();
    t.doc.delete_rows(SheetId(2), 0, 4).unwrap();
    assert_eq!(t.doc.dropped_on_save(), Vec::<String>::new());
    has(
        &t.saved(),
        &["Lists!$B$3&gt;0", "Lists!$A$2:$A$5", "Lists!$A$4"],
    );
}

#[test]
fn deleting_the_cells_a_formula_names_drops_the_rule_and_says_so() {
    let mut t = setup();
    // Rows 3 and 4 of Lists: `$B$3` and `$A$4` go, `$A$2:$A$5` shrinks.
    t.doc.delete_rows(SheetId(1), 2, 2).unwrap();
    let d = t.doc.dropped_on_save();
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(
        d[0].starts_with("2 of 4 conditional formatting rules on Data ("),
        "{d:?}"
    );
    let x = t.saved();
    assert!(!x.contains(CROSS) && !x.contains("#REF!"), "{x}");
    has(&x, &["<formula1>Lists!$A$2:$A$3</formula1>", BAR, ICONS]);
    // The lists themselves deleted: the validations over them go too.
    let mut t = setup();
    t.doc.delete_rows(SheetId(1), 1, 4).unwrap();
    let d = t.doc.dropped_on_save();
    assert!(
        d.iter()
            .any(|l| l.starts_with("2 of 3 data validations on Data (")),
        "{d:?}"
    );
    let x = t.saved();
    assert!(!x.contains("x14:dataValidation"), "{x}");
    has(&x, &[r#"<dataValidations count="1">"#]);
}

#[test]
fn a_data_bar_and_its_extension_go_together() {
    let mut t = setup();
    t.doc.delete_cols(SheetId(0), 1, 1).unwrap(); // column B
    let d = t.doc.dropped_on_save();
    assert!(
        d.iter()
            .any(|l| l.starts_with("1 of 4 conditional formatting rules on Data (")),
        "{d:?}"
    );
    let x = t.saved();
    assert!(!x.contains(BAR), "{x}");
    has(&x, &[ICONS, CROSS]);
}

#[test]
fn undo_restores_the_rules() {
    let mut t = setup();
    t.doc.delete_rows(SheetId(1), 0, 6).unwrap();
    assert!(!t.doc.dropped_on_save().is_empty());
    assert!(t.doc.undo());
    assert_eq!(t.doc.dropped_on_save(), Vec::<String>::new());
    t.doc.set_cell(SheetId(0), 0, 0, "10").unwrap();
    has(&t.saved(), &["A2&gt;Lists!$A$4", "Lists!$A$2:$A$5"]);
}

#[test]
fn a_sheet_the_writer_renames_is_renamed_in_the_rules() {
    // 35 characters: Excel allows 31, so the sheet is saved under a shorter name.
    let long = "Lists_with_a_name_that_is_too_long!".replace('!', "x");
    let after = full().replace("Lists!", &format!("{long}!"));
    let mut t = setup_with(&long, &after);
    t.doc.set_cell(SheetId(0), 0, 0, "10").unwrap();
    assert_eq!(t.doc.dropped_on_save(), Vec::<String>::new());
    let x = t.saved();
    let short = &long[..31];
    assert!(t.part("xl/workbook.xml").contains(&format!("\"{short}\"")));
    assert!(!x.contains(&long), "{x}");
    has(
        &x,
        &[
            &format!("<formula>{short}!$B$3&gt;0</formula>"),
            &format!("<xm:f>A2&gt;{short}!$A$4</xm:f>"),
            &format!("<formula1>{short}!$A$2:$A$5</formula1>"),
        ],
    );
}

/// (ref, text) of every comment, in file order.
fn comments(t: &T) -> Vec<(String, String)> {
    let x = t.part("xl/comments1.xml");
    x.split("<comment ref=\"")
        .skip(1)
        .map(|c| {
            let text = c.split("<t>").nth(1).unwrap();
            (
                c[..c.find('"').unwrap()].to_string(),
                text[..text.find('<').unwrap()].to_string(),
            )
        })
        .collect()
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

fn sort_a(t: &mut T) {
    let id = t.doc.sort(
        SheetId(0),
        vec![SortKey {
            col: 0,
            descending: false,
            kind: Default::default(),
        }],
    );
    assert!(!matches!(wait(&mut t.doc, id), JobResult::Failed(_)));
}

#[test]
fn saving_a_sorted_sheet_keeps_comments_on_their_rows() {
    // The file keeps its own row order; the sort is only a view.
    let mut t = setup();
    sort_a(&mut t);
    t.doc.set_cell(SheetId(1), 0, 0, "7").unwrap();
    assert_eq!(t.doc.dropped_on_save(), Vec::<String>::new());
    t.save(SaveScope::WholeSheet);
    assert_eq!(
        comments(&t),
        pairs(&[("A2", "two"), ("A4", "four"), ("B5", "five")])
    );
}

#[test]
fn exporting_a_sorted_view_moves_comments_with_their_rows() {
    let mut t = setup();
    sort_a(&mut t); // 1 2 3 4 5 9: rows 4, 6, 3, 5, 2, 1 of the file
    let d = t.doc.dropped_on_save_as(SaveScope::CurrentView);
    assert!(!d.iter().any(|l| l.contains("comments")), "{d:?}");
    assert!(
        d.iter()
            .any(|l| l.starts_with("conditional formatting on Data (")),
        "{d:?}"
    );
    assert!(
        d.iter().any(|l| l.starts_with("data validation on Data (")),
        "{d:?}"
    );
    t.save(SaveScope::CurrentView);
    assert_eq!(
        comments(&t),
        pairs(&[("A5", "two"), ("A1", "four"), ("B4", "five")])
    );
    assert!(t
        .part("xl/threadedComments/threadedComment1.xml")
        .contains(r#"ref="A1""#));
    let vml = t.part("xl/drawings/vmlDrawing1.vml");
    has(
        &vml,
        &[
            "<x:Row>4</x:Row><x:Column>0<",
            "<x:Row>0</x:Row><x:Column>0<",
            "<x:Row>3</x:Row><x:Column>1<",
        ],
    );
    let x = t.part("xl/worksheets/sheet1.xml");
    has(&x, &["<legacyDrawing"]);
    assert!(
        !x.contains("conditionalFormatting") && !x.contains("dataValidation"),
        "{x}"
    );
    assert_eq!(t.doc.dropped_by_last_save(), d);
}

#[test]
fn exporting_a_filtered_view_drops_the_comments_of_hidden_rows_only() {
    let mut t = setup();
    let id = t
        .doc
        .filter(SheetId(0), Pred::Cmp(0, CmpOp::Ge, Value::Number(3.0)));
    assert!(!matches!(wait(&mut t.doc, id), JobResult::Failed(_)));
    // Rows 1, 2, 3 and 5 stay: the comment on A4 is hidden, B5 moves to B4.
    let d = t.doc.dropped_on_save_as(SaveScope::CurrentView);
    assert!(
        d.iter().any(|l| l.starts_with("1 of 3 comments on Data (")),
        "{d:?}"
    );
    t.save(SaveScope::CurrentView);
    assert_eq!(comments(&t), pairs(&[("A2", "two"), ("B4", "five")]));
    assert_eq!(t.part("xl/threadedComments/threadedComment1.xml"), "");
}

#[test]
fn a_sorted_view_after_a_row_edit_uses_both() {
    let mut t = setup();
    t.doc.insert_rows(SheetId(0), 0, 1).unwrap(); // a blank row on top, sorted last
    sort_a(&mut t);
    t.save(SaveScope::CurrentView);
    assert_eq!(
        comments(&t),
        pairs(&[("A5", "two"), ("A1", "four"), ("B4", "five")])
    );
}

#[test]
fn rules_that_read_a_sorted_sheet_are_not_exported() {
    let mut t = setup();
    let id = t.doc.sort(
        SheetId(1),
        vec![SortKey {
            col: 0,
            descending: true,
            kind: Default::default(),
        }],
    );
    wait(&mut t.doc, id);
    let d = t.doc.dropped_on_save_as(SaveScope::CurrentView);
    assert!(
        d.iter()
            .any(|l| l.starts_with("2 of 4 conditional formatting rules on Data (")),
        "{d:?}"
    );
    t.save(SaveScope::CurrentView);
    let x = t.part("xl/worksheets/sheet1.xml");
    assert!(!x.contains("Lists!"), "{x}");
    has(&x, &[BAR, ICONS, "<formula1>$A$2:$A$6</formula1>"]);
    assert_eq!(
        comments(&t),
        pairs(&[("A2", "two"), ("A4", "four"), ("B5", "five")])
    );
}
