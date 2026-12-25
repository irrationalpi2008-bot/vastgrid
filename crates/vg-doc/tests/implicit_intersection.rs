//! Ordinary formulas of an XLSX file (a plain `<f>`: no `t="array"`, no `cm`) were written for
//! legacy implicit intersection. Like Excel 365, the document evaluates them that way, shows
//! the intersection with `@` in the formula bar (`=SUM(@H1:H3*2)`), and writes them back
//! unchanged; formulas typed in vastgrid keep dynamic-array semantics.
use std::borrow::Cow;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellRange, CellWindow, Col, DateSystem, DefinedName, ListColumn, ListObject,
    NoopNotifier, OutCell, Raw, Row, SheetFeed, SheetId, StyleSheet,
};
use vg_doc::{DocEvent, Document, JobResult, SaveFormat, SaveScope};

const S0: SheetId = SheetId(0);

/// One cell of a hand-written sheet.
#[derive(Clone)]
enum C {
    Num(f64),
    Str(&'static str),
    /// Plain formula (without '='), no cached value: computed when the file is opened.
    F(&'static str),
}

struct Feed(Vec<(Row, Col, C)>);

impl SheetFeed for Feed {
    fn name(&self) -> &str {
        "S"
    }
    fn cols(&self) -> Col {
        self.0.iter().map(|c| c.1 + 1).max().unwrap_or(0)
    }
    fn rows(&self) -> u64 {
        self.0.iter().map(|c| c.0 + 1).max().unwrap_or(0)
    }
    fn for_each_row(
        &self,
        _cancel: &Cancel,
        f: &mut dyn FnMut(Row, &[OutCell<'_>]),
    ) -> vg_core::Result<()> {
        let cols = self.cols() as usize;
        for r in 0..self.rows() {
            let mut row = vec![OutCell::new(Raw::Empty, None, 0); cols];
            for (_, c, cell) in self.0.iter().filter(|x| x.0 == r) {
                row[*c as usize] = match cell {
                    C::Num(x) => OutCell::new(Raw::Number(*x), None, 0),
                    C::Str(s) => OutCell::new(Raw::Text(Cow::Borrowed(*s)), None, 0),
                    C::F(t) => OutCell::new(Raw::Empty, Some(Cow::Borrowed(*t)), 0),
                };
            }
            f(r, &row);
        }
        Ok(())
    }
}

/// H1:H3 = 1, 2, 3; G1:G3 = 10, 20, 30; `Rng` = S!$H$1:$H$3; table `T` over L1:M4 (Item,
/// Qty = 1, 2, 3); and the plain formulas of [`FORMULAS`].
fn source(path: &Path) {
    let mut cells = Vec::new();
    for r in 0..3u64 {
        cells.push((r, 7, C::Num(r as f64 + 1.0)));
        cells.push((r, 6, C::Num((r as f64 + 1.0) * 10.0)));
        cells.push((r + 1, 11, C::Str("x")));
        cells.push((r + 1, 12, C::Num(r as f64 + 1.0)));
    }
    cells.push((0, 11, C::Str("Item")));
    cells.push((0, 12, C::Str("Qty")));
    for &(r, c, f, _, _) in FORMULAS {
        cells.push((r, c, C::F(f)));
    }
    let name = |n: &str, r: &str| DefinedName {
        name: n.into(),
        refers_to: r.into(),
        ..DefinedName::default()
    };
    let names = [
        name("Rng", "S!$H$1:$H$3"),
        name("Rate", "0.5"),
        name("One", "S!$H$1"),
    ];
    let tables = [ListObject {
        name: "T".into(),
        sheet: S0,
        range: CellRange {
            r0: 0,
            c0: 11,
            r1: 3,
            c1: 12,
        },
        header_rows: 1,
        totals_rows: 0,
        columns: ["Item", "Qty"]
            .iter()
            .map(|c| ListColumn {
                name: c.to_string(),
                ..ListColumn::default()
            })
            .collect(),
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        style: None,
        dxfs: Default::default(),
    }];
    let feed = Feed(cells);
    let refs: Vec<&dyn SheetFeed> = vec![&feed];
    vg_xlsx::write_workbook(
        path,
        &vg_xlsx::WriteBook {
            sheets: &refs,
            styles: &StyleSheet::default(),
            names: &names,
            tables: &tables,
            keep: None,
        },
        &vg_xlsx::WriteOptions {
            full_calc_on_load: false,
            date_system: DateSystem::Y1900,
            split_over_limit: false,
            max_rows: vg_core::MAX_ROWS_XLSX,
            active: None,
        },
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
}

/// (row, col, plain formula, value Excel shows, formula bar text).
const FORMULAS: &[(Row, Col, &str, &str, &str)] = &[
    // The repro: row 7 is outside H1:H3.
    (6, 7, "SUM(H1:H3*2)", "#VALUE!", "=SUM(@H1:H3*2)"),
    // Inside the rows: the cell of the formula's row.
    (1, 9, "H1:H3*2", "4", "=@H1:H3*2"),
    (1, 10, "SUM(H1:H3*2)", "4", "=SUM(@H1:H3*2)"),
    // Whole columns.
    (0, 9, "H:H*10", "10", "=@H:H*10"),
    (8, 9, "SUM(G:G)", "60", "=SUM(G:G)"),
    // Names pointing to ranges.
    (2, 9, "Rng+1", "4", "=@Rng+1"),
    (6, 9, "Rng*2", "#VALUE!", "=@Rng*2"),
    (9, 9, "SUM(Rng)", "6", "=SUM(Rng)"),
    // Names of a constant or of one cell get no `@`, as in Excel.
    (10, 9, "Rate*2", "1", "=Rate*2"),
    (0, 10, "One*2+Rng", "3", "=One*2+@Rng"),
    // Nested.
    (
        7,
        9,
        "IF(H1>0,SUM(H1:H3*G1:G3),0)",
        "#VALUE!",
        "=IF(H1>0,SUM(@H1:H3*@G1:G3),0)",
    ),
    (
        2,
        10,
        "ROUND(SUM(H1:H3*G1:G3)/2,0)",
        "45",
        "=ROUND(SUM(@H1:H3*@G1:G3)/2,0)",
    ),
    // Range and array parameters are left alone.
    (
        3,
        9,
        "SUMPRODUCT(H1:H3*G1:G3)",
        "140",
        "=SUMPRODUCT(H1:H3*G1:G3)",
    ),
    (4, 9, "SUM(H1:H3)", "6", "=SUM(H1:H3)"),
    (
        5,
        9,
        "INDEX(G1:G3,MATCH(2,H1:H3,0))",
        "20",
        "=INDEX(G1:G3,MATCH(2,H1:H3,0))",
    ),
    // Table references.
    (2, 13, "T[Qty]*10", "20", "=@T[Qty]*10"),
    (8, 13, "T[Qty]*10", "#VALUE!", "=@T[Qty]*10"),
    (9, 13, "SUM(T[Qty])", "6", "=SUM(T[Qty])"),
];

fn text(doc: &Document, row: u64, col: Col) -> String {
    let g = doc.grid(S0);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
}

fn wait(doc: &mut Document, what: &str, mut cond: impl FnMut(&Document) -> bool) {
    let start = Instant::now();
    loop {
        doc.poll();
        if !doc.is_recalculating() && cond(doc) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn expect(doc: &mut Document, row: u64, col: Col, want: &str) {
    let mut last = String::new();
    let start = Instant::now();
    loop {
        doc.poll();
        if !doc.is_recalculating() {
            last = text(doc, row, col);
            if last == want {
                return;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "cell ({row},{col}): want {want:?}, still {last:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn open_ready(path: &Path) -> Document {
    let mut doc = Document::open(path, Arc::new(NoopNotifier)).unwrap();
    wait(&mut doc, "source formulas registered", |d| {
        d.source_formulas_ready()
    });
    for _ in 0..5 {
        doc.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    wait(&mut doc, "settled", |_| true);
    doc
}

fn save_xlsx(doc: &mut Document, path: &Path) {
    let id = doc.save(path, SaveFormat::Xlsx, SaveScope::WholeSheet);
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    assert!(matches!(result, JobResult::Saved(_)), "{result:?}");
                    return;
                }
            }
        }
        assert!(start.elapsed() < Duration::from_secs(60), "save timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The `<f>` elements of the first sheet's XML, by cell reference (`("H7", "<f>...</f>")`).
fn f_elements(path: &Path) -> Vec<(String, String)> {
    let file = std::fs::File::open(path).unwrap();
    let mut zip = zip::ZipArchive::new(file).unwrap();
    let mut xml = String::new();
    zip.by_name("xl/worksheets/sheet1.xml")
        .unwrap()
        .read_to_string(&mut xml)
        .unwrap();
    let mut out = Vec::new();
    for cell in xml.split("<c ").skip(1) {
        let Some(f0) = cell.find("<f") else { continue };
        let end = cell.find("</c>").unwrap_or(cell.len());
        if f0 > end {
            continue;
        }
        let r = cell.split("r=\"").nth(1).and_then(|s| s.split('"').next());
        let head = &cell[..cell.find('>').unwrap_or(0)];
        let f1 = cell[f0..].find("</f>").map_or(end, |i| f0 + i + 4);
        out.push((
            r.unwrap_or_default().to_string(),
            format!("{} | {}", head, &cell[f0..f1]),
        ));
    }
    out
}

/// The `<f>` element of cell `a1` (with its cell attributes).
fn f_of(path: &Path, a1: &str) -> String {
    f_elements(path)
        .into_iter()
        .find(|(r, _)| r == a1)
        .map(|x| x.1)
        .unwrap_or_else(|| panic!("no formula in {a1}"))
}

fn a1(r: Row, c: Col) -> String {
    format!("{}{}", vg_core::col_name(c), r + 1)
}

#[test]
fn plain_formulas_from_a_file_use_implicit_intersection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ii.xlsx");
    source(&path);
    let mut doc = open_ready(&path);
    let g = doc.grid(S0);
    for &(r, c, f, want, shown) in FORMULAS {
        expect(&mut doc, r, c, want);
        assert_eq!(g.edit_text(r, c), shown, "{f} at {}", a1(r, c));
    }
    // An edit recalculates them with the same semantics.
    doc.set_cell(S0, 1, 7, "5").unwrap();
    expect(&mut doc, 1, 9, "10");
    expect(&mut doc, 1, 10, "10");
    expect(&mut doc, 6, 7, "#VALUE!");
    expect(&mut doc, 3, 9, "200");
    // Copied as shown: pasted elsewhere it keeps the intersection.
    doc.set_cell(S0, 20, 7, "=SUM(@H1:H3*2)").unwrap();
    expect(&mut doc, 20, 7, "#VALUE!");
}

#[test]
fn plain_formulas_are_saved_back_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ii.xlsx");
    source(&path);
    let before = f_elements(&path);
    assert!(before
        .iter()
        .all(|(_, f)| !f.contains("cm=") && !f.contains("t=\"array\"")));
    let mut doc = open_ready(&path);
    let out = dir.path().join("ii-saved.xlsx");
    save_xlsx(&mut doc, &out);
    let saved = f_elements(&out);
    assert!(saved
        .iter()
        .all(|(_, f)| !f.contains("cm=") && !f.contains("t=\"array\"")));
    assert_eq!(
        formula_texts(saved),
        formula_texts(before.clone()),
        "unchanged formulas round-trip byte for byte"
    );
    // Reopened: the same values.
    let mut again = open_ready(&out);
    for &(r, c, _, want, _) in FORMULAS {
        expect(&mut again, r, c, want);
    }
    // After an edit of an input they are still written as they were.
    doc.set_cell(S0, 0, 7, "7").unwrap();
    wait(&mut doc, "recalculated", |_| true);
    let out2 = dir.path().join("ii-edited.xlsx");
    save_xlsx(&mut doc, &out2);
    assert_eq!(formula_texts(f_elements(&out2)), formula_texts(before));
}

/// The `<f>` elements alone (without the cell attributes, such as the cached value's type).
fn formula_texts(cells: Vec<(String, String)>) -> Vec<(String, String)> {
    cells
        .into_iter()
        .map(|(r, f)| (r, f.split(" | ").nth(1).unwrap_or_default().to_string()))
        .collect()
}

#[test]
fn a_structural_edit_keeps_legacy_semantics_and_the_plain_form() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ii.xlsx");
    source(&path);
    let mut doc = open_ready(&path);
    doc.insert_rows(S0, 0, 1).unwrap();
    wait(&mut doc, "recalculated", |_| true);
    // H7 moved to H8: still outside H2:H4.
    expect(&mut doc, 7, 7, "#VALUE!");
    expect(&mut doc, 2, 9, "4");
    assert_eq!(doc.grid(S0).edit_text(7, 7), "=SUM(@H2:H4*2)");
    // A recalculation after an input edit keeps legacy semantics.
    doc.set_cell(S0, 2, 7, "5").unwrap();
    expect(&mut doc, 2, 9, "10");
    expect(&mut doc, 7, 7, "#VALUE!");
    let out = dir.path().join("ii-rows.xlsx");
    save_xlsx(&mut doc, &out);
    assert_eq!(
        f_of(&out, "H8").split(" | ").nth(1),
        Some("<f>SUM(H2:H4*2)</f>")
    );
    assert_eq!(f_of(&out, "J3").split(" | ").nth(1), Some("<f>H2:H4*2</f>"));
    assert!(!f_of(&out, "H8").contains("cm="));
    // Rewritten formulas with names of single values stay plain too.
    assert_eq!(f_of(&out, "J12").split(" | ").nth(1), Some("<f>Rate*2</f>"));
    assert_eq!(
        f_of(&out, "K2").split(" | ").nth(1),
        Some("<f>One*2+Rng</f>")
    );
    assert_eq!(doc.grid(S0).edit_text(1, 10), "=One*2+@Rng");
    let mut again = open_ready(&out);
    expect(&mut again, 7, 7, "#VALUE!");
    expect(&mut again, 2, 9, "10");
    // A second edit rewrites the edited formula again: still legacy, still written plain.
    doc.insert_cols(S0, 0, 1).unwrap();
    wait(&mut doc, "recalculated", |_| true);
    assert_eq!(doc.grid(S0).edit_text(7, 8), "=SUM(@I2:I4*2)");
    expect(&mut doc, 7, 8, "#VALUE!");
    expect(&mut doc, 2, 10, "10");
    let out = dir.path().join("ii-cols.xlsx");
    save_xlsx(&mut doc, &out);
    assert_eq!(
        f_of(&out, "I8").split(" | ").nth(1),
        Some("<f>SUM(I2:I4*2)</f>")
    );
}

#[test]
fn typed_formulas_stay_dynamic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ii.xlsx");
    source(&path);
    let mut doc = open_ready(&path);
    // Typed without `@`: Excel 365 semantics, saved as a single-cell dynamic array.
    doc.set_cell(S0, 11, 7, "=SUM(H1:H3*2)").unwrap();
    // Typed (or edited in the formula bar) with the `@` shown: legacy, saved plain.
    doc.set_cell(S0, 12, 7, "=SUM(@H1:H3*2)").unwrap();
    // An `@` legacy Excel would not apply is kept.
    doc.set_cell(S0, 13, 7, "=SUM(@H1:H3)").unwrap();
    expect(&mut doc, 11, 7, "12");
    expect(&mut doc, 12, 7, "#VALUE!");
    expect(&mut doc, 13, 7, "#VALUE!");
    let out = dir.path().join("ii-typed.xlsx");
    save_xlsx(&mut doc, &out);
    let dynamic = f_of(&out, "H12");
    assert!(
        dynamic.contains("cm=\"1\"") && dynamic.contains("t=\"array\""),
        "{dynamic}"
    );
    assert_eq!(
        f_of(&out, "H13").split(" | ").nth(1),
        Some("<f>SUM(H1:H3*2)</f>")
    );
    assert!(!f_of(&out, "H13").contains("cm="));
    assert!(
        f_of(&out, "H14").contains("_xlfn.SINGLE(H1:H3)"),
        "{}",
        f_of(&out, "H14")
    );
    let mut again = open_ready(&out);
    expect(&mut again, 11, 7, "12");
    expect(&mut again, 12, 7, "#VALUE!");
    expect(&mut again, 13, 7, "#VALUE!");
}

#[test]
fn fill_and_copy_keep_legacy_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ii.xlsx");
    source(&path);
    let mut doc = open_ready(&path);
    // K2 = SUM(H1:H3*2) filled down to J2:J2..J3 → J3 = H2:H4*2 → @ picks H3 = 3.
    doc.fill_down(
        S0,
        CellRange {
            r0: 1,
            c0: 10,
            r1: 2,
            c1: 10,
        },
    )
    .unwrap();
    expect(&mut doc, 2, 10, "6");
    assert_eq!(doc.grid(S0).edit_text(2, 10), "=SUM(@H2:H4*2)");
    let out = dir.path().join("ii-fill.xlsx");
    save_xlsx(&mut doc, &out);
    assert_eq!(
        f_of(&out, "K3").split(" | ").nth(1),
        Some("<f>SUM(H2:H4*2)</f>")
    );
}

#[test]
fn large_fills_lift_array_parameters() {
    // A fill of more than 10k rows becomes a formula block; its template is evaluated with
    // array arguments lifted like any formula (pre-existing: #DIV/0! past row 9000).
    let mut doc = Document::new_empty(Arc::new(NoopNotifier));
    for r in 0..3 {
        doc.set_cell(S0, r, 7, &(r + 1).to_string()).unwrap();
    }
    doc.set_cell(S0, 0, 9, "=SUMPRODUCT(1/COUNTIF($H$1:$H$3,$H$1:$H$3))")
        .unwrap();
    doc.fill_down(
        S0,
        CellRange {
            r0: 0,
            c0: 9,
            r1: 11_999,
            c1: 9,
        },
    )
    .unwrap();
    for r in [0, 1, 9_000, 9_001, 11_999] {
        expect(&mut doc, r, 9, "3");
    }
}
