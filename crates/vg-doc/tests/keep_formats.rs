//! Colours of the theme and the palette are shown, and what a cell format has that vastgrid
//! does not show survives a save.
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{BorderStyle, CellRange, CellXf, HAlign, NoopNotifier, SheetId, VAlign};
use vg_doc::{DocEvent, Document, JobResult, SaveFormat, SaveScope, StylePatch};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const NS_A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const S0: SheetId = SheetId(0);

const FONTS: &str = r#"<fonts count="4"><font><sz val="11"/><color theme="1"/><name val="Calibri"/></font><font><sz val="11"/><color theme="4" tint="-0.249977111117893"/><name val="Calibri"/></font><font><u val="doubleAccounting"/><vertAlign val="subscript"/><sz val="11"/><color indexed="10"/><name val="Calibri"/></font><font><sz val="11"/><color theme="0"/><name val="Calibri"/></font></fonts>"#;
const THEME_FILL: &str = r#"<fill><patternFill patternType="solid"><fgColor theme="5" tint="0.59999389629810485"/><bgColor indexed="64"/></patternFill></fill>"#;
const PATTERN: &str = r#"<fill><patternFill patternType="darkUp"><fgColor rgb="FFFF0000"/><bgColor rgb="FF00FF00"/></patternFill></fill>"#;
const GRADIENT: &str = r#"<fill><gradientFill degree="90"><stop position="0"><color rgb="FF102030"/></stop><stop position="1"><color theme="4"/></stop></gradientFill></fill>"#;
const EDGES: &str = r#"<left style="dashDot"><color theme="4"/></left><right style="thin"><color indexed="65"/></right><top style="thin"><color auto="1"/></top><bottom/>"#;
const DIAGONAL: &str = r#"<diagonal style="hair"><color indexed="12"/></diagonal>"#;

/// The `<xf>` elements after the first; cell A1 has the first of them, B1 the second...
const XFS: [&str; 7] = [
    r#"<xf numFmtId="0" fontId="1" fillId="2" borderId="0" xfId="0"/>"#,
    r#"<xf numFmtId="0" fontId="2" fillId="3" borderId="1" xfId="0"/>"#,
    r#"<xf numFmtId="0" fontId="3" fillId="4" borderId="0" xfId="0"/>"#,
    r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"><alignment horizontal="centerContinuous" vertical="distributed" textRotation="90" shrinkToFit="1" readingOrder="2"/></xf>"#,
    r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"><protection locked="0" hidden="1"/></xf>"#,
    r#"<xf numFmtId="0" fontId="0" fillId="5" borderId="0" xfId="0"/>"#,
    r#"<xf numFmtId="0" fontId="0" fillId="6" borderId="0" xfId="0"/>"#,
];

/// `colors`: more of the style sheet; `theme`: the namespace of its theme.
fn write_book(path: &Path, sheet: &str, colors: &str, theme: Option<&str>) {
    let theme_rel =
        format!(r#"<Relationship Id="rId3" Type="{NS_R}/theme" Target="theme/theme1.xml"/>"#);
    let mut parts = vec![
        ("[Content_Types].xml", r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/><Override PartName="/xl/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/></Types>"#.to_string()),
        ("_rels/.rels", format!(r#"<Relationships xmlns="{REL}"><Relationship Id="rId1" Type="{NS_R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#)),
        ("xl/workbook.xml", format!(r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets><sheet name="S" sheetId="1" r:id="rId1"/></sheets></workbook>"#)),
        ("xl/_rels/workbook.xml.rels", format!(r#"<Relationships xmlns="{REL}"><Relationship Id="rId1" Type="{NS_R}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="{NS_R}/styles" Target="styles.xml"/>{}</Relationships>"#, if theme.is_some() { &theme_rel } else { "" })),
        ("xl/worksheets/sheet1.xml", format!(r#"<worksheet xmlns="{NS}">{sheet}</worksheet>"#)),
        ("xl/styles.xml", format!(r#"<styleSheet xmlns="{NS}">{FONTS}<fills count="7"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill>{THEME_FILL}{PATTERN}{GRADIENT}<fill><patternFill patternType="solid"><fgColor indexed="13"/></patternFill></fill><fill><patternFill patternType="solid"><fgColor rgb="FF010203"/></patternFill></fill></fills><borders count="2"><border><left/><right/><top/><bottom/><diagonal/></border><border diagonalUp="1">{EDGES}{DIAGONAL}</border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="8"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>{}</cellXfs>{colors}</styleSheet>"#, XFS.concat())),
    ];
    if let Some(ns) = theme {
        let mut slots = String::new();
        for (name, c) in [
            ("dk1", "000000"),
            ("lt1", "FFFFFF"),
            ("dk2", "1F497D"),
            ("lt2", "EEECE1"),
            ("accent1", "4F81BD"),
            ("accent2", "C0504D"),
        ] {
            slots += &format!(r#"<a:{name}><a:srgbClr val="{c}"/></a:{name}>"#);
        }
        parts.push(("xl/theme/theme1.xml", format!(r#"<a:theme xmlns:a="{ns}" name="T"><a:themeElements><a:clrScheme name="C">{slots}</a:clrScheme></a:themeElements></a:theme>"#)));
    }
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (n, d) in parts {
        z.start_file(n, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(d.as_bytes()).unwrap();
    }
    z.finish().unwrap();
}

/// Row 1 with a number in every format of [`XFS`].
fn all_formats() -> String {
    let cells: String = (1..=XFS.len())
        .map(|i| {
            format!(
                r#"<c r="{}1" s="{i}"><v>{i}</v></c>"#,
                (b'A' + i as u8 - 1) as char
            )
        })
        .collect();
    format!(r#"<sheetData><row r="1">{cells}</row></sheetData>"#)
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

/// Edits a cell, so that the file is written anew, and saves.
fn save(doc: &mut Document, out: &Path) {
    doc.set_cell(S0, 9, 0, "1").unwrap();
    let id = doc.save(out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                assert_eq!(i, id);
                assert!(matches!(result, JobResult::Saved(_)), "{result:?}");
                return;
            }
        }
        assert!(start.elapsed() < Duration::from_secs(60), "job timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn part(p: &Path, name: &str) -> Option<String> {
    let mut z = zip::ZipArchive::new(std::fs::File::open(p).unwrap()).unwrap();
    let mut s = String::new();
    z.by_name(name).ok()?.read_to_string(&mut s).unwrap();
    Some(s)
}

fn formats(doc: &Document) -> Vec<CellXf> {
    (0..XFS.len() as u32)
        .map(|c| doc.cell_xf(S0, 0, c))
        .collect()
}

fn assert_near(c: Option<[u8; 3]>, want: [u8; 3]) {
    let c = c.expect("a colour");
    let near = c.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 1);
    assert!(near, "{c:?} is not {want:?}");
}

#[test]
fn colours_are_shown_and_every_format_survives_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    write_book(&a, &all_formats(), "", Some(NS_A));
    let mut doc = open(&a);
    let x = formats(&doc);
    // Accent 1 a quarter darker, accent 2 60 % lighter: what Excel shows, to a rounding.
    assert_near(x[0].font_color, [0x36, 0x60, 0x92]);
    assert_near(x[0].fill, [0xE6, 0xB9, 0xB8]);
    assert_eq!(x[1].font_color, Some([255, 0, 0]), "palette");
    assert_eq!(x[1].fill, Some([0, 255, 0]), "the ground of a pattern");
    assert_eq!(x[1].borders.left.style, BorderStyle::Dashed);
    assert_eq!(x[1].borders.left.color, Some([0x4F, 0x81, 0xBD]));
    assert_eq!(x[1].borders.right.color, Some([255; 3]));
    assert_eq!(x[1].borders.top.color, None);
    assert_eq!(
        x[2].font_color,
        Some([255; 3]),
        "theme colour 0 is the light one"
    );
    assert_eq!(x[2].fill, Some([0x10, 0x20, 0x30]));
    assert_eq!((x[3].halign, x[3].valign), (HAlign::Center, VAlign::Top));
    assert_eq!(x[3].font_color, None, "the theme's black is automatic");
    assert_eq!(x[5].fill, Some([255, 255, 0]));
    assert_eq!(x[6].kept, None, "a plain colour needs nothing else");
    assert_eq!(doc.dropped_on_save(), Vec::<String>::new());

    save(&mut doc, &b);
    let st = part(&b, "xl/styles.xml").unwrap();
    for s in [
        THEME_FILL,
        PATTERN,
        GRADIENT,
        EDGES,
        DIAGONAL,
        r#"<border diagonalUp="1">"#,
        r#"<color theme="4" tint="-0.249977111117893"/>"#,
        r#"<u val="doubleAccounting"/><vertAlign val="subscript"/><sz val="11"/><color indexed="10"/>"#,
        r#"<alignment horizontal="centerContinuous" vertical="distributed" textRotation="90" shrinkToFit="1" readingOrder="2"/>"#,
        r#"<protection locked="0" hidden="1"/>"#,
    ] {
        assert!(st.contains(s), "{s}\nnot in {st}");
    }
    assert_eq!(
        part(&b, "xl/theme/theme1.xml"),
        part(&a, "xl/theme/theme1.xml")
    );
    assert_eq!(formats(&open(&b)), x);
}

#[test]
fn a_changed_attribute_replaces_only_its_own_part() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    write_book(&a, &all_formats(), "", Some(NS_A));
    let mut doc = open(&a);
    let before = formats(&doc);
    let cell = |c| CellRange {
        r0: 0,
        c0: c,
        r1: 0,
        c1: c,
    };
    let mut patch = |c, p: StylePatch| doc.set_style(S0, cell(c), &p).unwrap();
    // The colours they are shown in, but as the user's own.
    patch(
        0,
        StylePatch {
            fill: Some(before[0].fill),
            ..Default::default()
        },
    );
    patch(
        1,
        StylePatch {
            fill: Some(None),
            ..Default::default()
        },
    );
    patch(
        3,
        StylePatch {
            halign: Some(HAlign::Center),
            ..Default::default()
        },
    );
    patch(
        4,
        StylePatch {
            bold: Some(true),
            ..Default::default()
        },
    );
    save(&mut doc, &b);
    let st = part(&b, "xl/styles.xml").unwrap();
    assert!(!st.contains(THEME_FILL), "{st}");
    assert!(
        st.contains(r#"<color theme="4" tint="-0.249977111117893"/>"#),
        "{st}"
    );
    assert!(!st.contains(PATTERN) && st.contains(DIAGONAL), "{st}");
    assert!(
        st.contains(r#"<alignment horizontal="center" vertical="distributed" textRotation="90""#),
        "{st}"
    );
    let x = open(&b).cell_xf(S0, 0, 4);
    assert!(x.bold && x.kept.is_some_and(|k| k.unlocked && k.formula_hidden));
}

#[test]
fn a_palette_of_the_file_and_a_theme_that_cannot_be_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    let palette: String = (0..64)
        .map(|i| format!(r#"<rgbColor rgb="0000{i:02X}00"/>"#))
        .collect();
    let colors = format!("<colors><indexedColors>{palette}</indexedColors></colors>");
    // The theme of a strict file does not belong in the file that is written.
    write_book(
        &a,
        &all_formats(),
        &colors,
        Some("http://purl.oclc.org/ooxml/drawingml/main"),
    );
    let mut doc = open(&a);
    let x = formats(&doc);
    assert_eq!(x[5].fill, Some([0, 13, 0]));
    assert_near(x[0].fill, [0xE6, 0xB9, 0xB8]);
    save(&mut doc, &b);
    let st = part(&b, "xl/styles.xml").unwrap();
    assert_eq!(part(&b, "xl/theme/theme1.xml"), None);
    assert!(!st.contains("theme="), "{st}");
    assert!(st.ends_with(&format!("{colors}</styleSheet>")), "{st}");
    let y = formats(&open(&b));
    let colours = |x: &[CellXf]| -> Vec<_> { x.iter().map(|x| (x.fill, x.font_color)).collect() };
    assert_eq!(colours(&y)[..2], colours(&x)[..2]);
}

#[test]
fn plain_cells_in_formatted_rows_and_columns_stay_plain() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    let sheet = r#"<sheetFormatPr defaultColWidth="10" defaultRowHeight="15"/><cols><col min="1" max="1" width="23.35"/><col min="2" max="2" width="10" style="7"/><col min="3" max="3" width="12" customWidth="1"/><col min="4" max="16384" width="11" style="7"/></cols><sheetData><row r="1"><c r="A1"/><c r="B1"/></row><row r="2" s="6" customFormat="1"><c r="A2" s="0"/><c r="C2"><v>1</v></c></row></sheetData>"#;
    write_book(&a, sheet, "", None);
    let check = |doc: &Document| {
        let fill = |r, c| doc.cell_xf(S0, r, c).fill;
        assert_eq!((fill(0, 1), fill(1, 0), fill(1, 2)), (None, None, None));
        assert_eq!(fill(2, 1), Some([1, 2, 3]), "the column's");
        assert_eq!(fill(1, 3), Some([255, 255, 0]), "the row's");
    };
    let mut doc = open(&a);
    check(&doc);
    save(&mut doc, &b);
    check(&open(&b));
    let xml = part(&b, "xl/worksheets/sheet1.xml").unwrap();
    // Widths some writers do not mark as set by hand; the last columns only carry a format.
    for w in [r#"width="23.35"#, r#"width="12""#] {
        assert!(xml.contains(w), "{w} not in {xml}");
    }
    assert!(!xml.contains(r#"width="11""#), "{xml}");
}

#[test]
fn a_cell_made_plain_in_a_formatted_column_stays_plain() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    let sheet = r#"<cols><col min="2" max="2" width="10" style="7"/></cols><sheetData><row r="1"><c r="A1"><v>1</v></c><c r="B1"/></row><row r="2"><c r="A2"><v>1</v></c></row><row r="3"><c r="A3"><v>1</v></c></row></sheetData>"#;
    write_book(&a, sheet, "", None);
    let mut doc = open(&a);
    let cell = |r| CellRange {
        r0: r,
        c0: 1,
        r1: r,
        c1: 1,
    };
    for bold in [true, false] {
        let patch = StylePatch {
            bold: Some(bold),
            ..Default::default()
        };
        doc.set_style(S0, cell(0), &patch).unwrap();
    }
    // One among the data, one below it.
    doc.set_xf(S0, cell(1), &CellXf::default()).unwrap();
    doc.set_xf(S0, cell(20), &CellXf::default()).unwrap();
    let check = |doc: &Document| {
        let fill = |r| doc.cell_xf(S0, r, 1).fill;
        assert_eq!((fill(0), fill(1), fill(20)), (None, None, None));
        assert_eq!((fill(2), fill(19)), (Some([1, 2, 3]), Some([1, 2, 3])));
    };
    check(&doc);
    save(&mut doc, &b);
    check(&open(&b));
}

#[test]
fn a_chosen_border_replaces_a_similar_one_of_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    write_book(&a, &all_formats(), "", Some(NS_A));
    let mut doc = open(&a);
    let left = doc.cell_xf(S0, 0, 1).borders.left;
    let at = CellRange {
        r0: 0,
        c0: 1,
        r1: 0,
        c1: 1,
    };
    let patch = StylePatch {
        left: Some(left),
        ..Default::default()
    };
    doc.set_style(S0, at, &patch).unwrap();
    save(&mut doc, &b);
    let st = part(&b, "xl/styles.xml").unwrap();
    assert!(st.contains(r#"<left style="dashed">"#), "{st}");
    assert!(!st.contains("dashDot"), "{st}");
}
