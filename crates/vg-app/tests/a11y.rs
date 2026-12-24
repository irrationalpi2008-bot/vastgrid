//! Screen-reader support: the AccessKit tree the app publishes (egui_kittest reads it back
//! exactly as an assistive technology would).
mod common;
use common::keys::chord;
use vg_app::keymap::Command;

use egui::accesskit::{Node, NodeId, Role};
use egui::{Event, Key, Modifiers};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};
use vg_app::args::Args;
use vg_app::settings::Settings;
use vg_app::{AppOptions, VastgridApp};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// A two-sheet workbook: `Data` (A1 = 5, B1 = text, C1 = A1*2 as a formula) and `Other`.
fn write_book(path: &Path) {
    write_sheets(
        path,
        &[
            (
                "Data",
                r#"<sheetData><row r="1"><c r="A1"><v>5</v></c><c r="B1" t="inlineStr"><is><t>hello</t></is></c><c r="C1"><f>A1*2</f><v>10</v></c></row></sheetData>"#.to_string(),
            ),
            (
                "Other",
                r#"<sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData>"#.to_string(),
            ),
        ],
    );
}

/// Writes a workbook whose sheets are `(name, worksheet body)` (`<sheetData>`, `<mergeCells>`, ...).
fn write_sheets(path: &Path, sheets: &[(&str, String)]) {
    let mut wb = format!(r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets>"#);
    let mut rels = String::from(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
    );
    let mut ct = String::from(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>"#,
    );
    let mut parts = Vec::new();
    for (i, (name, data)) in sheets.iter().enumerate() {
        let n = i + 1;
        wb.push_str(&format!(
            r#"<sheet name="{name}" sheetId="{n}" r:id="rId{n}"/>"#
        ));
        rels.push_str(&format!(
            r#"<Relationship Id="rId{n}" Type="{NS_R}/worksheet" Target="worksheets/sheet{n}.xml"/>"#
        ));
        ct.push_str(&format!(
            r#"<Override PartName="/xl/worksheets/sheet{n}.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#
        ));
        parts.push((
            format!("xl/worksheets/sheet{n}.xml"),
            format!(r#"<worksheet xmlns="{NS}">{data}</worksheet>"#),
        ));
    }
    wb.push_str("</sheets></workbook>");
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

/// The app driven frame by frame on a bare egui context, keeping the last full AccessKit tree
/// it emitted: the raw `TreeUpdate` is what a platform adapter receives, so every node
/// property (row/column counts and indices, the active descendant) can be inspected.
struct Raw {
    ctx: egui::Context,
    app: VastgridApp,
    t: f64,
    nodes: Vec<(NodeId, Node)>,
    _dir: Option<tempfile::TempDir>,
}

impl Raw {
    fn new(args: Args, dir: Option<tempfile::TempDir>) -> Raw {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let app = VastgridApp::new(AppOptions {
            args,
            settings: Settings::default(),
            settings_path: None,
        });
        let mut r = Raw {
            ctx,
            app,
            t: 0.0,
            nodes: Vec::new(),
            _dir: dir,
        };
        r.until("the grid has cells", |r| {
            r.with_role(Role::Cell).iter().any(|n| n.value().is_some())
        });
        r
    }

    fn frame(&mut self, events: Vec<Event>) {
        self.t += 0.016;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 500.0),
            )),
            time: Some(self.t),
            events,
            ..Default::default()
        };
        let app = &mut self.app;
        let out = self.ctx.run(input, |ctx| app.ui(ctx));
        if let Some(update) = out.platform_output.accesskit_update {
            self.nodes = update.nodes;
        }
    }

    /// Runs frames until `done` holds (the viewport worker answers on its own thread).
    fn until(&mut self, what: &str, done: impl Fn(&Raw) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            self.frame(Vec::new());
            if done(self) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn press(&mut self, key: Key, modifiers: Modifiers) {
        let ev = |pressed| Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        };
        self.frame(vec![ev(true)]);
        self.frame(vec![ev(false)]);
    }

    fn with_role(&self, role: Role) -> Vec<&Node> {
        self.nodes
            .iter()
            .map(|(_, n)| n)
            .filter(|n| n.role() == role)
            .collect()
    }

    fn grid(&self) -> &Node {
        self.with_role(Role::Grid)
            .first()
            .copied()
            .expect("a Grid node")
    }

    fn cell(&self, address: &str) -> Option<&Node> {
        self.with_role(Role::Cell)
            .into_iter()
            .find(|n| n.label() == Some(address) && n.value().is_some())
    }

    /// The node the grid names as its active descendant.
    fn active(&self) -> Option<&Node> {
        let id = self.grid().active_descendant()?;
        self.nodes.iter().find(|(i, _)| *i == id).map(|(_, n)| n)
    }
}

fn book() -> Raw {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.xlsx");
    write_book(&path);
    Raw::new(
        Args {
            file: Some(path),
            demo: None,
        },
        Some(dir),
    )
}

#[test]
fn grid_is_a_grid_with_sheet_extent_and_headers() {
    let r = book();
    let grid = r.grid();
    assert_eq!(grid.label(), Some("Spreadsheet grid"));
    assert!(grid.row_count().unwrap_or(0) >= 1);
    assert!(grid.column_count().unwrap_or(0) >= 3);
    let mut cols: Vec<String> = r
        .with_role(Role::ColumnHeader)
        .iter()
        .map(|n| n.label().unwrap_or_default().to_string())
        .collect();
    cols.sort();
    assert_eq!(&cols[..3], ["A", "B", "C"]);
    let rows = r.with_role(Role::RowHeader);
    assert_eq!(rows[0].label(), Some("Row 1"));
    assert_eq!(rows[0].row_index(), Some(1));
}

#[test]
fn cells_expose_address_value_and_selection() {
    let r = book();
    let cell = |a: &str| r.cell(a).unwrap_or_else(|| panic!("no cell {a}"));
    assert_eq!(cell("A1").value(), Some("5"));
    assert_eq!(cell("B1").value(), Some("hello"));
    assert_eq!(cell("C1").value(), Some("10"));
    assert_eq!(cell("A1").row_index(), Some(1));
    assert_eq!(cell("C1").column_index(), Some(2));
    assert_eq!(cell("A1").is_selected(), Some(true));
    assert_eq!(cell("B1").is_selected(), Some(false));
}

#[test]
fn selection_change_moves_active_descendant_and_announces_formula() {
    let mut r = book();
    assert_eq!(r.active().and_then(|n| n.label()), Some("A1"));
    assert!(r.active().unwrap().description().is_none());
    r.press(Key::ArrowRight, Modifiers::NONE);
    r.press(Key::ArrowRight, Modifiers::NONE);
    // The formula arrives from the worker a frame or two later.
    r.until("the formula of C1", |r| {
        r.active().and_then(|n| n.description()) == Some("Formula =A1*2")
    });
    let c1 = r.active().unwrap();
    assert_eq!(c1.label(), Some("C1"));
    assert_eq!(c1.value(), Some("10"));
    assert_eq!(c1.is_selected(), Some(true));
    r.press(Key::ArrowLeft, Modifiers::NONE);
    assert_eq!(r.active().and_then(|n| n.label()), Some("B1"));
    assert!(r.active().unwrap().description().is_none());
}

#[test]
fn only_visible_cells_make_nodes_in_a_huge_sheet() {
    let mut r = Raw::new(
        Args {
            file: None,
            demo: Some((100_000_000, 16_000)),
        },
        None,
    );
    // The sheet's rows plus the column-header row.
    assert_eq!(r.grid().row_count(), Some(100_000_001));
    assert_eq!(r.grid().column_count(), Some(16_000));
    let rows = r.with_role(Role::RowHeader).len();
    let cols = r.with_role(Role::ColumnHeader).len();
    // 900x500 points: a few dozen rows and columns at most, never the 100M x 16k sheet.
    assert!((5..80).contains(&rows), "{rows} row headers");
    assert!((3..60).contains(&cols), "{cols} column headers");
    assert_eq!(r.with_role(Role::Cell).len(), rows * cols);
    assert!(r.nodes.len() < 10_000, "{} nodes in all", r.nodes.len());
    // Jumping to the end rebuilds the visible set instead of growing the tree.
    r.press(Key::End, Modifiers::COMMAND);
    r.until("the jump to the end", |r| {
        r.with_role(Role::RowHeader)
            .iter()
            .any(|n| n.row_index().unwrap_or(0) > 1_000_000)
    });
    assert_eq!(
        r.with_role(Role::Cell).len(),
        r.with_role(Role::RowHeader).len() * cols
    );
    assert!(r.nodes.len() < 10_000, "{} nodes in all", r.nodes.len());
}

#[test]
fn row_indices_are_unique_and_counted_with_the_header_row() {
    let r = book();
    let header = r.with_role(Role::Row);
    let header = header
        .iter()
        .find(|n| n.label() == Some("Column headers"))
        .expect("the column-header row");
    assert_eq!(header.row_index(), Some(0));
    let mut idx: Vec<usize> = r
        .with_role(Role::Row)
        .iter()
        .map(|n| n.row_index().expect("every row has an index"))
        .collect();
    let n = idx.len();
    idx.sort_unstable();
    idx.dedup();
    assert_eq!(idx.len(), n, "duplicate row indices");
    // Data rows start right below the header row, and the grid counts the header too.
    assert_eq!(idx[..2], [0, 1]);
    let sheet_rows = r.grid().row_count().unwrap();
    assert!(
        idx.iter().all(|&i| i < sheet_rows),
        "{idx:?} vs {sheet_rows}"
    );
    // Row headers and cells agree with their row's index.
    let hdr1 = r.with_role(Role::RowHeader);
    assert_eq!(hdr1[0].row_index(), Some(1));
    assert_eq!(r.cell("A1").unwrap().row_index(), Some(1));
}

#[test]
fn merge_with_anchor_scrolled_off_is_still_published() {
    // A2:B150 is merged; scrolled down so row 2 is off screen, the merge is still visible.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.xlsx");
    let mut rows = String::new();
    rows.push_str(r#"<row r="1"><c r="A1"><v>1</v></c></row>"#);
    rows.push_str(r#"<row r="2"><c r="A2" t="inlineStr"><is><t>merged</t></is></c></row>"#);
    // Data in column C gives the sheet enough rows to scroll through.
    for n in 3..=200 {
        rows.push_str(&format!(r#"<row r="{n}"><c r="C{n}"><v>{n}</v></c></row>"#));
    }
    write_sheets(
        &path,
        &[(
            "Data",
            format!(
                r#"<sheetData>{rows}</sheetData><mergeCells count="1"><mergeCell ref="A2:B150"/></mergeCells>"#
            ),
        )],
    );
    let mut r = Raw::new(
        Args {
            file: Some(path),
            demo: None,
        },
        Some(dir),
    );
    // Rows show while the sheet loads; its merges follow them in the file, so they come later.
    r.until("the merge to load", |r| {
        r.cell("A2").is_some_and(|n| n.row_span().is_some())
    });
    // Anchor on screen: one node, spanning the merge.
    let a2 = r.cell("A2").expect("anchor visible at first");
    assert_eq!(a2.row_span(), Some(149));
    assert_eq!(a2.column_span(), Some(2));
    // Move off the merge (column C) and page down until row 2 is gone from the screen.
    r.press(Key::ArrowRight, Modifiers::NONE);
    r.press(Key::ArrowRight, Modifiers::NONE);
    for _ in 0..4 {
        r.press(Key::PageDown, Modifiers::NONE);
    }
    r.until("row 1 to scroll away", |r| {
        r.with_role(Role::RowHeader)
            .iter()
            .all(|n| n.label() != Some("Row 2"))
    });
    let merged = r
        .cell("A2")
        .expect("merge published without its anchor row");
    assert_eq!(merged.value(), Some("merged"));
    assert_eq!(merged.row_index(), Some(2));
    assert_eq!(merged.column_index(), Some(0));
    assert_eq!(merged.row_span(), Some(149));
    assert_eq!(
        r.with_role(Role::Cell)
            .iter()
            .filter(|n| n.label() == Some("A2"))
            .count(),
        1
    );
}

fn harness_book() -> (tempfile::TempDir, Harness<'static, VastgridApp>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.xlsx");
    write_book(&path);
    let opts = AppOptions {
        args: Args {
            file: Some(path),
            demo: None,
        },
        settings: Settings::default(),
        settings_path: None,
    };
    let mut h = Harness::builder()
        .with_size(egui::vec2(900.0, 500.0))
        .with_pixels_per_point(1.0)
        .build_state(
            |ctx, app: &mut VastgridApp| app.ui(ctx),
            VastgridApp::new(opts),
        );
    common::wait::settle(&mut h);
    (dir, h)
}

#[test]
fn formula_bar_name_box_and_sheet_tabs_are_labelled() {
    let (_d, mut h) = harness_book();
    assert_eq!(h.get_by_label("Name box").role(), Role::TextInput);
    h.get_by_label("Formula bar");
    let tabs: Vec<_> = h
        .get_all_by_role(Role::Tab)
        .map(|n| (n.label().unwrap_or_default(), n.is_selected()))
        .collect();
    assert_eq!(
        tabs,
        [
            ("Data".to_string(), Some(true)),
            ("Other".to_string(), Some(false))
        ]
    );
    h.get_by_role(Role::TabList);
    h.get_by_label("Other").click();
    h.run_steps(4);
    common::wait::settle(&mut h);
    let sel: Vec<_> = h
        .get_all_by_role(Role::Tab)
        .filter(|n| n.is_selected() == Some(true))
        .map(|n| n.label().unwrap_or_default())
        .collect();
    assert_eq!(sel, ["Other"]);
}

#[test]
fn dialogs_are_labelled_windows() {
    let (_d, mut h) = harness_book();
    h.press_key_modifiers(chord(Key::G, Command::GoTo), Key::G);
    common::wait::settle(&mut h);
    h.run_steps(2);
    let w = h.get_by_role(Role::Window);
    assert_eq!(w.label().as_deref(), Some("Go To"));
}
