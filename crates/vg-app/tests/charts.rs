//! Charts float over the grid: drawn from the sheet's values, selected by a click, deleted with
//! Delete (undoable), inserted from the selection with the Insert menu.
mod common;

use common::keys::chord;
use common::{check_snapshot, render, CpuRenderer, TexStore};
use egui::{pos2, Event, Key, Modifiers, PointerButton, Pos2};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use vg_app::args::Args;
use vg_app::chart_view::{series_color, ChartLayer};
use vg_app::keymap::Command;
use vg_app::settings::{Settings, ThemeChoice};
use vg_app::{AppOptions, VastgridApp};

struct Ui {
    h: Harness<'static, VastgridApp>,
    tex: Rc<RefCell<TexStore>>,
    _dir: tempfile::TempDir,
}

fn open_fixture() -> Ui {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("charts.xlsx");
    std::fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/charts.xlsx"),
        &path,
    )
    .unwrap();
    let tex = Rc::new(RefCell::new(TexStore::default()));
    let opts = AppOptions {
        args: Args {
            file: Some(path),
            demo: None,
        },
        settings: Settings {
            theme: ThemeChoice::Light,
            ..Settings::default()
        },
        settings_path: None,
    };
    let h = Harness::builder()
        .with_size(egui::vec2(1000.0, 720.0))
        .with_pixels_per_point(1.0)
        .renderer(CpuRenderer(tex.clone()))
        .build_state(
            |ctx, app: &mut VastgridApp| app.ui(ctx),
            VastgridApp::new(opts),
        );
    let mut ui = Ui { h, tex, _dir: dir };
    common::wait::settle(&mut ui.h);
    ui.charts_loaded(2);
    ui
}

impl Ui {
    fn charts_loaded(&mut self, n: usize) {
        common::wait::until(&mut self.h, "charts to load", |a: &VastgridApp| {
            a.charts.len() == n && a.charts.loaded()
        });
        self.h.run_steps(2);
    }

    fn chart_rect(&self, i: usize) -> egui::Rect {
        let a = self.h.state();
        let host = a.host().unwrap();
        let (_, c) = &host.charts()[i];
        ChartLayer::chart_rect(c, &a.grid.vp, &a.grid.metrics, a.grid.grid_rect)
    }

    fn click_at(&mut self, p: Pos2, modifiers: Modifiers) {
        let input = self.h.input_mut();
        input.modifiers = modifiers;
        input.events.push(Event::PointerMoved(p));
        input.events.push(Event::PointerButton {
            pos: p,
            button: PointerButton::Primary,
            pressed: true,
            modifiers,
        });
        self.h.step();
        self.h.input_mut().events.push(Event::PointerButton {
            pos: p,
            button: PointerButton::Primary,
            pressed: false,
            modifiers,
        });
        self.h.step();
        self.h.input_mut().modifiers = Modifiers::NONE;
        self.h.run_steps(4);
    }

    fn cell_pos(&self, row: u64, col: u32) -> Pos2 {
        let g = &self.h.state().grid;
        let x = g.grid_rect.min.x + g.vp.col_left(&g.metrics, col) + g.metrics.col_width(col) / 2.0;
        let y = g.grid_rect.min.y + g.vp.row_top(&g.metrics, row) + g.metrics.row_h / 2.0;
        pos2(x, y)
    }

    fn host_charts(&self) -> usize {
        self.h.state().host().unwrap().charts().len()
    }
}

#[test]
fn charts_are_drawn_over_the_grid_and_scroll_with_it() {
    let mut ui = open_fixture();
    let img = render(&ui.h, &ui.tex);
    // The column chart's first series is drawn in Office blue inside its rect.
    let r = ui.chart_rect(0);
    let blue = series_color(0);
    let mut n = 0;
    for y in r.min.y as usize..(r.max.y as usize).min(img.h) {
        for x in r.min.x as usize..(r.max.x as usize).min(img.w) {
            let p = img.px[y * img.w + x];
            if (p[0], p[1], p[2]) == (blue.r(), blue.g(), blue.b()) {
                n += 1;
            }
        }
    }
    assert!(n > 500, "{n} blue pixels in the column chart");
    check_snapshot("charts_sheet", &img);
    // Scrolling moves the chart with its cells.
    let before = ui.chart_rect(0);
    ui.h.input_mut()
        .events
        .push(Event::PointerMoved(pos2(300.0, 300.0)));
    ui.h.input_mut().events.push(Event::MouseWheel {
        unit: egui::MouseWheelUnit::Line,
        delta: egui::vec2(0.0, -3.0),
        modifiers: Modifiers::NONE,
    });
    ui.h.run_steps(4);
    let after = ui.chart_rect(0);
    assert!(after.min.y < before.min.y, "{before:?} -> {after:?}");
    assert_eq!(after.size(), before.size());
}

#[test]
fn a_chart_is_selected_by_a_click_and_deleted_with_delete() {
    let mut ui = open_fixture();
    let r = ui.chart_rect(1);
    ui.click_at(r.center(), Modifiers::NONE);
    assert!(ui.h.state().charts.selected_index().is_some());
    ui.h.press_key(Key::Delete);
    ui.h.run_steps(4);
    assert_eq!(ui.host_charts(), 1);
    // The cells under it were not cleared.
    assert!(ui.h.state().host().unwrap().is_dirty());
    ui.h.press_key_modifiers(chord(Key::Z, Command::Undo), Key::Z);
    ui.h.run_steps(4);
    assert_eq!(ui.host_charts(), 2);
    // A click on a cell deselects.
    ui.click_at(r.center(), Modifiers::NONE);
    let cell = ui.cell_pos(0, 0);
    ui.click_at(cell, Modifiers::NONE);
    assert!(ui.h.state().charts.selected_index().is_none());
}

#[test]
fn insert_menu_charts_the_selection() {
    let mut ui = open_fixture();
    let a1 = ui.cell_pos(0, 0);
    let c11 = ui.cell_pos(10, 2);
    ui.click_at(a1, Modifiers::NONE);
    ui.click_at(c11, Modifiers::SHIFT);
    ui.h.get_by_label("Insert").click();
    ui.h.run_steps(2);
    ui.h.get_by_label("Line Chart").click();
    ui.h.run_steps(4);
    assert_eq!(
        ui.host_charts(),
        3,
        "{:?} {:?}",
        ui.h.state().toast_texts(),
        ui.h.state().grid.sel
    );
    ui.charts_loaded(3);
    let (_, c) = &ui.h.state().host().unwrap().charts()[2];
    assert_eq!(c.kind, vg_core::ChartKind::Line);
    assert_eq!(c.series.len(), 2);
    // A single cell is not charted.
    ui.click_at(a1, Modifiers::NONE);
    ui.h.get_by_label("Insert").click();
    ui.h.run_steps(2);
    ui.h.get_by_label("Pie Chart").click();
    ui.h.run_steps(4);
    assert_eq!(ui.host_charts(), 3);
    assert!(ui
        .h
        .state()
        .toast_texts()
        .iter()
        .any(|t| t.contains("Select the cells")));
}
