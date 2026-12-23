//! egui_kittest tests of cell formatting: shortcuts, the toolbar, the Format Cells dialog,
//! merged cells and the CSV save warning (headless).
use egui::{Key, Modifiers};
#[path = "common/keys.rs"]
mod keys;
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use keys::chord;
use std::path::Path;
use std::time::{Duration, Instant};
use vg_app::args::Args;
use vg_app::host::SaveKind;
use vg_app::keymap::{Command, FormatCmd};
use vg_app::{AppOptions, VastgridApp};
use vg_core::{Col, Underline};
use vg_grid::{Cursor, Selection};

const T: Duration = Duration::from_secs(10);

struct Ui {
    h: Harness<'static, VastgridApp>,
}

fn open(path: &Path) -> Ui {
    let h = Harness::builder()
        .with_size(egui::vec2(1100.0, 520.0))
        .with_pixels_per_point(1.0)
        .build_state(
            |ctx, app: &mut VastgridApp| app.ui(ctx),
            VastgridApp::new(AppOptions {
                args: Args {
                    file: Some(path.to_path_buf()),
                    demo: None,
                },
                ..AppOptions::default()
            }),
        );
    let mut ui = Ui { h };
    ui.settle();
    ui
}

fn csv() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("f.csv");
    let mut s = String::from("a,b,c,d,e,f,g,h,i,j,k,l,m,n,o,p,q,r,s,t\n");
    for i in 0..20 {
        s.push_str(&format!("{i},{},x{i},{}", i * 2, i * 3));
        s.push_str(&",x".repeat(16));
        s.push('\n');
    }
    std::fs::write(&p, s).unwrap();
    (dir, p)
}

impl Ui {
    fn settle(&mut self) {
        self.h.run_steps(4);
        let deadline = Instant::now() + T;
        loop {
            assert!(self.h.state().wait_for_fetch(T), "viewport fetch timed out");
            self.h.run_steps(4);
            let busy = self
                .h
                .state()
                .host()
                .is_some_and(|h| h.job_status().is_some());
            if !busy || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.h.run_steps(4);
    }

    fn range(&mut self, r0: u64, c0: Col, r1: u64, c1: Col) {
        self.h.state_mut().grid.sel = Selection {
            anchor: Cursor::new(r0, c0),
            active: Cursor::new(r1, c1),
            extra: Vec::new(),
            cursor: None,
        };
        self.h.run_steps(3);
    }

    fn cell(&mut self, r: u64, c: Col) {
        self.h.state_mut().grid.sel = Selection::cell(r, c);
        self.h.run_steps(3);
    }

    fn fmt(&self, r: u64, c: Col) -> vg_app::host::CellFormat {
        self.h.state().host().unwrap().cell_format(r, c)
    }

    fn press(&mut self, cmd: Command, key: Key) {
        let m = chord(key, cmd);
        self.h.press_key_modifiers(m, key);
        self.h.run_steps(4);
    }
}

#[test]
fn ctrl_b_i_u_5_format_the_selection_and_undo() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    ui.range(1, 0, 2, 1);
    ui.press(Command::Format(FormatCmd::Bold), Key::B);
    for (r, c) in [(1, 0), (1, 1), (2, 0), (2, 1)] {
        assert!(ui.fmt(r, c).xf.bold, "{r},{c}");
    }
    assert!(!ui.fmt(3, 0).xf.bold);
    ui.press(Command::Format(FormatCmd::Italic), Key::I);
    ui.press(Command::Format(FormatCmd::Underline), Key::U);
    ui.press(Command::Format(FormatCmd::Strikethrough), Key::Num5);
    let x = ui.fmt(2, 1).xf;
    assert!(x.bold && x.italic && x.strike);
    assert_eq!(x.underline, Underline::Single);
    // The toggle follows the active cell: a second press turns it off everywhere.
    ui.press(Command::Format(FormatCmd::Bold), Key::B);
    assert!(!ui.fmt(1, 0).xf.bold && !ui.fmt(2, 1).xf.bold);
    // Undo steps back one formatting operation at a time.
    ui.h.press_key_modifiers(Modifiers::COMMAND, Key::Z);
    ui.h.run_steps(4);
    assert!(ui.fmt(1, 0).xf.bold);
}

#[test]
fn number_format_shortcuts() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    ui.cell(2, 1);
    for (cmd, key, expect) in [
        (FormatCmd::Percent, Key::Num5, "0%"),
        (FormatCmd::Currency, Key::Num4, "\"$\"#,##0.00"),
        (FormatCmd::Number, Key::Num1, "#,##0.00"),
        (FormatCmd::Scientific, Key::Num6, "0.00E+00"),
        (FormatCmd::Date, Key::Num3, "m/d/yyyy"),
        (FormatCmd::Time, Key::Num2, "h:mm:ss AM/PM"),
    ] {
        ui.press(Command::Format(cmd), key);
        assert_eq!(ui.fmt(2, 1).numfmt.as_deref(), Some(expect), "{cmd:?}");
    }
    ui.press(Command::Format(FormatCmd::General), Key::Backtick);
    let n = ui.fmt(2, 1).numfmt;
    assert!(n.is_none() || n.as_deref() == Some("General"), "{n:?}");
}

#[test]
fn whole_column_selection_formats_the_column() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    ui.cell(0, 2);
    ui.h.press_key_modifiers(Modifiers::COMMAND, Key::Space);
    ui.h.run_steps(3);
    ui.press(Command::Format(FormatCmd::Bold), Key::B);
    assert!(ui.fmt(0, 2).xf.bold && ui.fmt(15, 2).xf.bold && ui.fmt(500, 2).xf.bold);
    assert!(!ui.fmt(5, 1).xf.bold);
}

#[test]
fn toolbar_buttons_format_and_show_state() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    ui.cell(3, 1);
    ui.h.get_by_label("Wrap").click();
    ui.h.run_steps(3);
    assert!(ui.fmt(3, 1).xf.wrap);
    ui.h.get_by_label("R").click();
    ui.h.run_steps(3);
    assert_eq!(ui.fmt(3, 1).xf.halign, vg_core::HAlign::Right);
    // Pressing it again goes back to General alignment.
    ui.h.get_by_label("R").click();
    ui.h.run_steps(3);
    assert_eq!(ui.fmt(3, 1).xf.halign, vg_core::HAlign::General);
    ui.h.get_by_label("Clear").click();
    ui.h.run_steps(3);
    assert!(!ui.fmt(3, 1).xf.wrap);
}

#[test]
fn borders_menu_draws_an_outline() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    ui.range(1, 0, 2, 1);
    ui.h.get_by_label("Borders").click();
    ui.h.run_steps(3);
    ui.h.get_by_label("Outline").click();
    ui.h.run_steps(3);
    assert!(!ui.fmt(1, 0).xf.borders.left.is_none());
    assert!(!ui.fmt(1, 0).xf.borders.top.is_none());
    assert!(ui.fmt(1, 0).xf.borders.right.is_none());
    assert!(!ui.fmt(2, 1).xf.borders.right.is_none());
}

#[test]
fn merge_menu_merges_and_selection_snaps() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    ui.range(1, 0, 2, 1);
    ui.h.get_by_label("Merge").click();
    ui.h.run_steps(3);
    ui.h.get_by_label("Merge Cells").click();
    ui.h.run_steps(4);
    ui.settle();
    assert!(ui.h.state().host().unwrap().is_merged(vg_core::CellRange {
        r0: 1,
        c0: 0,
        r1: 2,
        c1: 1
    }));
    // Clicking inside selects the merged cell (its top-left).
    ui.cell(2, 1);
    ui.h.run_steps(3);
    let a = ui.h.state().grid.sel.active_cell();
    assert_eq!((a.row, a.col), (1, 0));
    // Down from the merged cell lands below it, not inside it.
    ui.h.press_key(Key::ArrowDown);
    ui.h.run_steps(4);
    let a = ui.h.state().grid.sel.active_cell();
    assert_eq!((a.row, a.col), (3, 0));
}

#[test]
fn ctrl_1_opens_the_format_dialog_and_esc_closes_it() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    ui.cell(1, 1);
    ui.press(Command::Format(FormatCmd::FormatCells), Key::Num1);
    assert!(ui.h.state().format_dialog_open());
    ui.h.get_by_label("Alignment").click();
    ui.h.run_steps(3);
    ui.h.get_by_label("Wrap text").click();
    ui.h.run_steps(3);
    ui.h.get_by_label("OK").click();
    ui.h.run_steps(4);
    assert!(!ui.h.state().format_dialog_open());
    assert!(ui.fmt(1, 1).xf.wrap);
    assert!(!ui.fmt(1, 0).xf.wrap);
    ui.press(Command::Format(FormatCmd::FormatCells), Key::Num1);
    assert!(ui.h.state().format_dialog_open());
    ui.h.press_key(Key::Escape);
    ui.h.run_steps(4);
    assert!(!ui.h.state().format_dialog_open());
}

#[test]
fn custom_number_format_is_validated() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    ui.cell(1, 1);
    ui.h.get_all_by_role(egui::accesskit::Role::ComboBox)
        .next()
        .unwrap()
        .click();
    ui.h.run_steps(3);
    ui.h.get_by_label("Custom").click();
    ui.h.run_steps(3);
    assert!(ui.h.query_by_label("Custom format:").is_some());
    let host = ui.h.state().host().unwrap();
    assert!(host.check_number_format("0.00;[Red]-0.00").is_ok());
    assert!(host.check_number_format("[[").is_err());
}

#[test]
fn csv_save_warns_that_formatting_is_lost() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    let plain =
        ui.h.state()
            .host()
            .unwrap()
            .dropped_before_save(SaveKind::Csv);
    assert_eq!(
        plain,
        Some(Vec::new()),
        "an unformatted CSV saves without a warning"
    );
    ui.cell(1, 1);
    ui.press(Command::Format(FormatCmd::Bold), Key::B);
    let d =
        ui.h.state()
            .host()
            .unwrap()
            .dropped_before_save(SaveKind::Csv)
            .unwrap();
    assert!(
        d.iter()
            .any(|e| e.contains("formatting") && e.contains("CSV")),
        "{d:?}"
    );
}

#[test]
fn a_range_covering_all_the_data_is_not_a_whole_column() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    let shape = ui.h.state().service().unwrap().model().shape();
    ui.range(0, 0, shape.rows - 1, 1);
    ui.press(Command::Format(FormatCmd::Bold), Key::B);
    assert!(ui.fmt(3, 1).xf.bold);
    assert!(
        !ui.fmt(shape.rows + 50, 1).xf.bold,
        "below the data is untouched"
    );
    assert!(!ui.fmt(3, 3).xf.bold, "so are the other columns");
}

#[test]
fn rows_grow_for_wrapped_text_and_big_fonts_and_shrink_back() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    ui.cell(2, 2);
    let long = "a long sentence that needs several lines in a narrow column to be shown";
    ui.h.input_mut().events.push(egui::Event::Text(long.into()));
    ui.h.run_steps(3);
    ui.key(Key::Enter);
    ui.cell(2, 2);
    let rh = ui.h.state().grid.metrics.row_h;
    assert_eq!(ui.h.state().grid.metrics.row_height(2), rh);
    ui.h.get_by_label("Wrap").click();
    // The viewport refetches on its own thread; wait for the taller row to show up.
    let deadline = Instant::now() + T;
    while ui.h.state().grid.metrics.row_height(2) <= rh && Instant::now() < deadline {
        ui.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
    let m = &ui.h.state().grid.metrics;
    assert!(
        m.row_height(2) > rh * 1.8,
        "wrapped row is taller: {}",
        m.row_height(2)
    );
    assert_eq!(m.row_height(1), rh, "other rows keep the default height");
    assert_eq!(m.row_height(3), rh);
    // The rows below moved down by the extra height.
    let y2 = ui.h.state().grid.vp.row_top(m, 3) - ui.h.state().grid.vp.row_top(m, 2);
    assert!((y2 - m.row_height(2)).abs() < 0.01);
    // Un-wrapping (undo) restores the height.
    ui.h.press_key_modifiers(Modifiers::COMMAND, Key::Z);
    let deadline = Instant::now() + T;
    while ui.h.state().grid.metrics.row_height(2) != rh && Instant::now() < deadline {
        ui.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(ui.h.state().grid.metrics.row_height(2), rh);
}

impl Ui {
    fn key(&mut self, key: Key) {
        self.h.press_key(key);
        self.h.run_steps(4);
    }
}

#[test]
fn a_tall_row_stays_tall_when_its_wrapped_cell_scrolls_out_sideways() {
    let (_d, p) = csv();
    let mut ui = open(&p);
    let long = "a long sentence that needs several lines in a narrow column to be shown";
    ui.cell(2, 16);
    ui.h.input_mut().events.push(egui::Event::Text(long.into()));
    ui.h.run_steps(3);
    ui.key(Key::Enter);
    ui.cell(2, 16);
    ui.h.get_by_label("Wrap").click();
    // Bring the cell into view so it is measured.
    ui.h.state_mut().grid.vp.first_col = 12;
    let rh = ui.h.state().grid.metrics.row_h;
    let deadline = Instant::now() + T;
    while ui.h.state().grid.metrics.row_height(2) <= rh && Instant::now() < deadline {
        ui.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
    let tall = ui.h.state().grid.metrics.row_height(2);
    assert!(tall > rh * 1.8, "{tall}");
    // Scrolled back to the left, the wrapped cell is out of the window; the row keeps its height.
    ui.h.state_mut().grid.vp.first_col = 0;
    ui.settle();
    assert_eq!(ui.h.state().grid.metrics.row_height(2), tall);
}
