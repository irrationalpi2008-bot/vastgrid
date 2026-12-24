//! Charts float over the grid: drawn from the sheet's values, selected by a click, deleted with
//! Delete (undoable), inserted from the selection with the Insert menu, moved and resized with
//! the mouse, edited in the Edit Chart window, and drawn on the rows a filter leaves.
mod common;

use common::keys::chord;
use common::{check_snapshot, render, CpuRenderer, TexStore};
use egui::{pos2, vec2, Event, Key, Modifiers, PointerButton, Pos2};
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
    open_file("charts.xlsx")
}

fn open_file(name: &str) -> Ui {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    std::fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/xlsx")
            .join(name),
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

    fn button(&mut self, p: Pos2, pressed: bool) {
        self.h.input_mut().events.push(Event::PointerButton {
            pos: p,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        self.h.step();
    }

    fn move_to(&mut self, p: Pos2) {
        self.h.input_mut().events.push(Event::PointerMoved(p));
        self.h.step();
    }

    /// Presses at `from` and moves to `to` in a few steps; the button stays down.
    fn drag_part(&mut self, from: Pos2, to: Pos2) {
        self.move_to(from);
        self.button(from, true);
        for i in 1..=4 {
            self.move_to(from + (to - from) * (i as f32 / 4.0));
        }
    }

    fn drag(&mut self, from: Pos2, to: Pos2) {
        self.drag_part(from, to);
        self.button(to, false);
        self.h.run_steps(3);
    }

    fn chart(&self, i: usize) -> vg_core::Chart {
        self.h.state().host().unwrap().charts()[i].1.clone()
    }

    /// The rect chart `i` was painted in.
    fn painted(&self, i: usize) -> egui::Rect {
        let r = self.h.state().charts.shown_rects();
        r.iter().find(|r| r.0 == i).expect("chart in view").1
    }

    fn undo(&mut self) {
        self.h
            .press_key_modifiers(chord(Key::Z, Command::Undo), Key::Z);
        self.h.run_steps(4);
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

fn near(a: egui::Rect, b: egui::Rect) {
    assert!(
        (a.min - b.min).length() < 0.6 && (a.max - b.max).length() < 0.6,
        "{a:?} != {b:?}"
    );
}

#[test]
fn a_chart_is_moved_with_the_mouse() {
    let mut ui = open_fixture();
    let r = ui.chart_rect(0);
    let before = ui.chart(0).anchor;
    let by = vec2(-61.0, 37.0);
    ui.drag_part(r.center(), r.center() + by);
    // Drawn under the pointer while it is dragged; the document waits for the button.
    near(ui.painted(0), r.translate(by));
    assert_eq!(ui.chart(0).anchor, before);
    ui.button(r.center() + by, false);
    near(ui.painted(0), r.translate(by));
    ui.h.run_steps(3);
    let after = ui.chart(0).anchor;
    assert_ne!(after, before);
    near(ui.chart_rect(0), r.translate(by));
    near(ui.painted(0), r.translate(by));
    assert_eq!(ui.h.state().charts.selected_index(), Some(0));
    assert!(ui.h.state().charts.loaded(), "a move reads no data again");
    ui.undo();
    assert_eq!(ui.chart(0).anchor, before);
    // Esc during a drag leaves it where it was, still selected.
    ui.drag_part(r.center(), r.center() + by);
    ui.h.press_key(Key::Escape);
    ui.h.run_steps(2);
    ui.button(r.center() + by, false);
    ui.h.run_steps(3);
    assert_eq!(ui.chart(0).anchor, before);
    assert_eq!(ui.h.state().charts.selected_index(), Some(0));
    // A click alone moves nothing.
    ui.click_at(r.center(), Modifiers::NONE);
    assert_eq!(ui.chart(0).anchor, before);
}

#[test]
fn a_chart_is_resized_by_its_handles() {
    let mut ui = open_fixture();
    let r = ui.chart_rect(0);
    let before = ui.chart(0).anchor;
    // Not selected: its corner is part of the chart, and dragging it would move it.
    ui.click_at(r.center(), Modifiers::NONE);
    ui.drag(r.left_bottom(), r.left_bottom() + vec2(40.0, -50.0));
    let want = egui::Rect::from_min_max(
        pos2(r.left() + 40.0, r.top()),
        pos2(r.right(), r.bottom() - 50.0),
    );
    near(ui.chart_rect(0), want);
    let after = ui.chart(0).anchor;
    assert_eq!(after.from.row, before.from.row);
    assert_eq!(after.to.unwrap().col, before.to.unwrap().col);
    // One edge, grabbed from just outside the chart.
    let grab = want.center_top() - vec2(0.0, 3.0);
    ui.drag(grab, grab + vec2(25.0, 30.0));
    let want = egui::Rect::from_min_max(want.min + vec2(0.0, 30.0), want.max);
    near(ui.chart_rect(0), want);
    ui.undo();
    ui.undo();
    assert_eq!(ui.chart(0).anchor, before);
}

#[test]
fn the_edit_window_changes_a_chart_in_one_step() {
    let mut ui = open_fixture();
    let before = ui.chart(0);
    let c = ui.chart_rect(0).center();
    // A double click opens it.
    ui.move_to(c);
    for pressed in [true, false, true, false] {
        ui.h.input_mut().events.push(Event::PointerButton {
            pos: c,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
    }
    ui.h.run_steps(3);
    {
        let p = ui.h.state_mut().chart_panel.as_mut().expect("window open");
        assert_eq!(p.title, "Sales & costs");
        p.title = "Edited".into();
        p.kind = Some(vg_core::ChartKind::Line);
        p.series[1].val = "nonsense".into();
    }
    ui.h.run_steps(2);
    ui.h.get_by_label("Apply").click();
    ui.h.run_steps(3);
    assert_eq!(ui.chart(0), before, "refused");
    assert!(ui.h.state().chart_panel.as_ref().unwrap().error.is_some());
    ui.h.state_mut().chart_panel.as_mut().unwrap().series[1].val = "C2:C6".into();
    ui.h.run_steps(2);
    ui.h.get_by_label("Apply").click();
    ui.h.run_steps(3);
    let now = ui.chart(0);
    assert_eq!(now.kind, vg_core::ChartKind::Line);
    assert_eq!(now.title, Some(vg_core::ChartSource::text("Edited")));
    let f = now.series[1].val.as_ref().unwrap().formula.clone();
    assert_eq!(f.as_deref(), Some("Data!$C$2:$C$6"));
    ui.charts_loaded(2);
    // Undone from the grid: the window shows the chart as it is again.
    let cell = ui.cell_pos(0, 0);
    ui.click_at(cell, Modifiers::NONE);
    ui.undo();
    assert_eq!(ui.chart(0), before);
    assert_eq!(
        ui.h.state().chart_panel.as_ref().unwrap().title,
        "Sales & costs"
    );
    ui.h.get_by_label("Close").click();
    ui.h.run_steps(2);
    assert!(ui.h.state().chart_panel.is_none());
    // The menu opens it for the selected chart.
    let r = ui.chart_rect(1);
    ui.click_at(r.center(), Modifiers::NONE);
    ui.h.get_by_label("Insert").click();
    ui.h.run_steps(2);
    ui.h.get_by_label("Edit Chart…").click();
    ui.h.run_steps(3);
    assert_eq!(ui.h.state().chart_panel.as_ref().unwrap().index, 1);
    // Deleting the chart before it renumbers it; deleting the chart itself closes the window.
    for left in [Some(0), None] {
        let r = ui.painted(0);
        // A place on the chart that the window leaves free.
        let ctx = ui.h.ctx.clone();
        let window = ctx
            .memory(|m| m.area_rect(egui::Id::new("Edit Chart")))
            .expect("window shown");
        let p = pos2(r.left() + 30.0, (window.bottom() + 8.0).max(r.top() + 40.0));
        assert!(r.contains(p) && !window.contains(p), "{r:?} {window:?}");
        ui.click_at(p, Modifiers::NONE);
        ui.h.press_key(Key::Delete);
        ui.h.run_steps(4);
        let p = ui.h.state().chart_panel.as_ref();
        assert_eq!(p.map(|p| p.index), left);
    }
}

#[test]
fn combination_charts_are_drawn_with_the_files_colours() {
    let mut ui = open_file("charts_combo.xlsx");
    // All of it in view.
    let to = vg_core::ChartAnchor::cells(11, 0, 13, 8);
    let host = ui.h.state_mut().host_mut().unwrap();
    host.set_chart_anchor(0, to).unwrap();
    ui.h.run_steps(3);
    let img = render(&ui.h, &ui.tex);
    let r = ui.painted(0);
    let count = |c: [u8; 3]| {
        let mut n = 0;
        for y in r.min.y as usize..(r.max.y as usize).min(img.h) {
            for x in r.min.x as usize..(r.max.x as usize).min(img.w) {
                let p = img.px[y * img.w + x];
                n += usize::from([p[0], p[1], p[2]] == c);
            }
        }
        n
    };
    assert!(
        count([0x15, 0x60, 0x82]) > 500,
        "bars in the theme's accent"
    );
    assert!(count([0xC0, 0, 0]) > 50, "one bar in its own colour");
    let vg_core::SeriesFill::Rgb(line) = ui.chart(0).series[1].fill else {
        panic!("the line has a colour");
    };
    assert!(count(line) > 50, "the line");
    check_snapshot("charts_combo", &img);
    // The window over it.
    let c = r.center();
    ui.click_at(c, Modifiers::NONE);
    ui.h.get_by_label("Insert").click();
    ui.h.run_steps(2);
    ui.h.get_by_label("Edit Chart…").click();
    ui.h.run_steps(4);
    let img = render(&ui.h, &ui.tex);
    check_snapshot("charts_edit", &img);
}

#[test]
fn charts_stay_while_the_sheet_is_filtered_and_sorted() {
    let mut ui = open_file("charts_combo.xlsx");
    let (r0, r1) = (ui.painted(0), ui.painted(1));
    let row_h = ui.h.state().grid.metrics.row_h;
    let host = |ui: &mut Ui, f: &mut dyn FnMut(&mut dyn vg_app::host::DocumentHost)| {
        f(ui.h.state_mut().host_mut().unwrap());
        common::wait::settle(&mut ui.h);
        ui.charts_loaded(2);
    };
    // Rows 7, 8, 9 and 11 are left.
    host(&mut ui, &mut |h| {
        h.filter(vg_core::Pred::Cmp(
            1,
            vg_core::CmpOp::Ge,
            vg_core::Value::Number(180.0),
        ))
    });
    let r = ui.painted(0);
    assert_eq!(r.left(), r0.left());
    assert!(
        (r0.height() - r.height() - 6.0 * row_h).abs() < 1.0,
        "{r:?} {r0:?}"
    );
    // The second chart starts below the data: it moves up whole.
    let s = ui.painted(1);
    assert!((s.height() - r1.height()).abs() < 0.5 && s.top() < r1.top());
    let img = render(&ui.h, &ui.tex);
    check_snapshot("charts_filtered", &img);
    // Moved while filtered, it lands on rows that are shown.
    let before = ui.chart(0).anchor;
    ui.drag(r.center(), r.center() + vec2(0.0, 2.0 * row_h));
    near(ui.painted(0), r.translate(vec2(0.0, 2.0 * row_h)));
    assert_eq!(ui.chart(0).anchor.from.row, 8);
    ui.undo();
    assert_eq!(ui.chart(0).anchor, before);
    // Sorted: the charts are where they were without the filter.
    host(&mut ui, &mut |h| {
        h.clear_view();
        h.sort(vec![vg_core::SortKey {
            col: 1,
            descending: true,
            kind: Default::default(),
        }])
    });
    near(ui.painted(0), r0);
    near(ui.painted(1), r1);
}
