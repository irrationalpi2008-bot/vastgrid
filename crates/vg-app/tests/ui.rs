//! egui_kittest UI tests: interaction through real input events plus snapshot images rendered
//! by a CPU rasterizer (see `common`), so they need no GPU and behave the same on every OS.
mod common;

use common::keys::chord;
use common::{check_snapshot, render, CpuRenderer, TexStore};
use egui::{pos2, Event, Key, Modifiers, PointerButton, Pos2};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use vg_app::args::Args;
use vg_app::keymap::Command;
use vg_app::settings::{Settings, ThemeChoice};
use vg_app::{AppOptions, VastgridApp};
use vg_core::{Col, Value};

const W: f32 = 760.0;
const H: f32 = 460.0;
const T: Duration = Duration::from_secs(10);

struct Ui {
    h: Harness<'static, VastgridApp>,
    tex: Rc<RefCell<TexStore>>,
}

fn app(demo: Option<(u64, Col)>, theme: ThemeChoice) -> Ui {
    let tex = Rc::new(RefCell::new(TexStore::default()));
    let opts = AppOptions {
        args: Args { file: None, demo },
        settings: Settings {
            theme,
            ..Settings::default()
        },
        settings_path: None,
    };
    let h = Harness::builder()
        .with_size(egui::vec2(W, H))
        .with_pixels_per_point(1.0)
        .renderer(CpuRenderer(tex.clone()))
        .build_state(
            |ctx, app: &mut VastgridApp| app.ui(ctx),
            VastgridApp::new(opts),
        );
    let mut ui = Ui { h, tex };
    ui.settle();
    ui
}

impl Ui {
    /// Runs frames until the viewport fetch, host jobs (selection summaries included) and
    /// Ctrl+Arrow jumps are done; fails the test if they take longer than `wait::TIMEOUT`.
    fn settle(&mut self) {
        common::wait::settle(&mut self.h);
    }

    fn app(&self) -> &VastgridApp {
        self.h.state()
    }

    fn snapshot(&mut self, name: &str) {
        let img = render(&self.h, &self.tex);
        check_snapshot(name, &img);
    }

    /// Screen position of the centre of cell (row, col); the cell must be visible.
    fn cell_pos(&self, row: u64, col: Col) -> Pos2 {
        let g = &self.app().grid;
        let x = g.grid_rect.min.x + g.vp.col_left(&g.metrics, col) + g.metrics.col_width(col) / 2.0;
        let y = g.grid_rect.min.y + g.vp.row_top(&g.metrics, row) + g.metrics.row_h / 2.0;
        pos2(x, y)
    }

    fn click_at(&mut self, p: Pos2, modifiers: Modifiers) {
        let input = self.h.input_mut();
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
        self.h.run_steps(4);
    }

    fn key(&mut self, key: Key) {
        self.h.press_key(key);
        self.h.run_steps(4);
    }

    fn key_mod(&mut self, m: Modifiers, key: Key) {
        self.h.press_key_modifiers(m, key);
        self.h.run_steps(4);
        self.wait_jumps();
    }

    /// Ctrl+Arrow jumps land on a later frame (the UI never waits for the seeker): step until
    /// none is pending.
    fn wait_jumps(&mut self) {
        let deadline = Instant::now() + T;
        while self.h.state().jump_pending() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
            self.h.run_steps(1);
        }
        assert!(!self.h.state().jump_pending(), "Ctrl+Arrow jump timed out");
        self.h.run_steps(1);
    }

    fn type_text(&mut self, text: &str) {
        self.h.input_mut().events.push(Event::Text(text.into()));
        self.h.run_steps(4);
    }

    fn value(&self, row: u64, col: Col) -> Value {
        // Read through the public GridModel API: the editor text parsed like typed input.
        let svc = self.app().service().expect("document open");
        vg_grid::parse_input(&svc.model().edit_text(row, col))
    }
}

#[test]
fn empty_state() {
    let mut ui = app(None, ThemeChoice::Light);
    ui.h.get_by_label("Open file…");
    ui.h.get_by_label("Open demo: 100,000,000 rows");
    ui.h.get_by_label("Ready");
    assert!(ui.app().host().is_none());
    ui.snapshot("empty_state");
    // Opening the demo from the empty state.
    ui.h.get_by_label("Open demo: 1,000,000 rows").click();
    ui.settle();
    assert!(ui.app().host().is_some());
    ui.h.get_by_label("1,000,000 rows × 26 columns");
}

#[test]
fn demo_first_screen() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    ui.h.get_by_label("1,000 rows × 12 columns");
    assert!(
        ui.app().grid.cells_drawn > 50,
        "{}",
        ui.app().grid.cells_drawn
    );
    assert_eq!(ui.app().title(), "Demo 1,000 x 12 — vastgrid");
    ui.snapshot("demo_first_screen");
}

/// `background_work` (what `settle` waits on) names a queued open and covers the selection
/// summary, which the status bar's job display leaves out: whenever a multi-cell selection has
/// no summary yet, the app still reports work to wait for.
#[test]
fn background_work_covers_opening_and_the_selection_summary() {
    let fresh = VastgridApp::new(AppOptions {
        args: Args {
            file: None,
            demo: Some((1000, 12)),
        },
        ..AppOptions::default()
    });
    assert_eq!(fresh.background_work(), Some("opening a document"));
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    assert_eq!(ui.app().background_work(), None);
    for key in [Key::ArrowDown, Key::ArrowRight, Key::ArrowDown] {
        ui.h.press_key_modifiers(Modifiers::SHIFT, key);
        for _ in 0..3 {
            ui.h.step();
            let a = ui.app();
            if a.grid.sel.cell_count() > 1 && a.summary().is_none() {
                assert!(a.background_work().is_some(), "summary pending");
            }
        }
    }
    ui.settle();
    assert_eq!(ui.app().background_work(), None);
    assert_eq!(ui.app().grid.sel.cell_count(), 6);
    assert!(ui.app().summary().is_some(), "summary delivered");
}

#[test]
fn selection_and_editing() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    // Click B3.
    let p = ui.cell_pos(2, 1);
    ui.click_at(p, Modifiers::NONE);
    let sel = &ui.app().grid.sel;
    assert_eq!((sel.active.row, sel.active.col), (2, 1));
    assert!(ui.h.get_all_by_value("B3").count() >= 1);
    // Typing starts the editor; Enter commits and moves down.
    ui.type_text("4");
    ui.type_text("2");
    assert!(ui.app().grid.editor.is_some());
    ui.key(Key::Enter);
    ui.settle();
    assert!(ui.app().grid.editor.is_none());
    assert_eq!(ui.value(2, 1), Value::Number(42.0));
    assert_eq!(ui.app().grid.sel.active.row, 3);
    assert!(ui.app().title().ends_with("• — vastgrid"));
    // F2 edits the existing text; Escape cancels.
    ui.key(Key::ArrowUp);
    ui.key(Key::F2);
    // The edit text comes from the viewport worker, a frame or two later.
    ui.settle();
    assert_eq!(
        ui.app().grid.editor.as_ref().map(|e| e.text.as_str()),
        Some("42")
    );
    ui.key(Key::Escape);
    assert!(ui.app().grid.editor.is_none());
    // Shift+arrows extend; the status bar shows the Excel-style summary.
    ui.key_mod(Modifiers::SHIFT, Key::ArrowDown);
    ui.key_mod(Modifiers::SHIFT, Key::ArrowRight);
    ui.settle();
    assert_eq!(ui.app().grid.sel.cell_count(), 4);
    let s = ui.app().summary().expect("selection summary").clone();
    assert_eq!(s.count, 4);
    ui.h.get_by_label_contains("Sum:");
    assert!(ui.h.get_all_by_value("B3:C4").count() >= 1);
    ui.snapshot("selection_editing");
    // Undo restores the original value.
    ui.key_mod(Modifiers::COMMAND, Key::Z);
    ui.settle();
    assert_eq!(ui.value(2, 1), Value::Number(6.25));
    ui.key_mod(Modifiers::COMMAND, Key::Y);
    ui.settle();
    assert_eq!(ui.value(2, 1), Value::Number(42.0));
    // Delete clears the selection; paste writes TSV at the selection.
    ui.key(Key::Delete);
    ui.settle();
    assert_eq!(ui.value(3, 2), Value::Empty);
    ui.h.input_mut()
        .events
        .push(Event::Paste("x\ty\r\n1\t2\r\n".into()));
    ui.settle();
    assert_eq!(ui.value(2, 1), Value::Text("x".into()));
    assert_eq!(ui.value(3, 2), Value::Number(2.0));
}

#[test]
fn keyboard_navigation_and_goto() {
    let mut ui = app(Some((100_000, 8)), ThemeChoice::Light);
    ui.key(Key::ArrowDown);
    ui.key(Key::ArrowRight);
    assert_eq!(ui.app().grid.sel.active.row, 1);
    ui.key_mod(Modifiers::COMMAND, Key::ArrowDown);
    // Column B (index 1) is blank every 11 rows: from row 1 the data edge is row 9.
    assert_eq!(ui.app().grid.sel.active.row, 9);
    ui.key_mod(Modifiers::COMMAND, Key::End);
    assert_eq!(ui.app().grid.sel.active.row, 99_999);
    assert_eq!(ui.app().grid.sel.active.col, 7);
    let vis = ui.app().grid.vp.visible_rows(
        &ui.app().grid.metrics,
        ui.app().service().unwrap().model().shape(),
    );
    assert!(vis.contains(&99_999));
    ui.key_mod(Modifiers::COMMAND, Key::Home);
    assert_eq!(ui.app().grid.sel.active.row, 0);
    ui.key(Key::PageDown);
    assert!(ui.app().grid.sel.active.row > 5);
    // Ctrl+G go to.
    ui.key_mod(chord(Key::G, Command::GoTo), Key::G);
    ui.h.get_by_label("Go To");
    ui.type_text("D5000");
    ui.key(Key::Enter);
    ui.settle();
    let a = ui.app().grid.sel.active;
    assert_eq!((a.row, a.col), (4999, 3));
    assert!(ui.h.query_by_label("Go To").is_none());
}

#[test]
fn scrollbar_drag_to_middle_of_100m_rows() {
    let mut ui = app(Some((100_000_000, 30)), ThemeChoice::Light);
    ui.h.get_by_label("100,000,000 rows × 30 columns");
    let g = &ui.app().grid;
    let shape = ui.app().service().unwrap().model().shape();
    let track_top = g.grid_rect.min.y + g.metrics.header_h;
    let track = g.grid_rect.max.y - track_top;
    let geom = g.vp.v_scrollbar(&g.metrics, shape, track, 28.0);
    let x = g.grid_rect.max.x + 7.0;
    let start = pos2(x, track_top + geom.thumb_start + geom.thumb_len / 2.0);
    let free = track - geom.thumb_len;
    let target = pos2(x, start.y + free / 2.0);
    let (max_row, _) = g.vp.max_row_pos(&g.metrics, shape);
    let expected = (max_row as f64 * 0.5).round() as u64;

    let input = ui.h.input_mut();
    input.events.push(Event::PointerMoved(start));
    input.events.push(Event::PointerButton {
        pos: start,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    ui.h.step();
    for i in 1..=10 {
        let y = start.y + (target.y - start.y) * i as f32 / 10.0;
        ui.h.input_mut()
            .events
            .push(Event::PointerMoved(pos2(x, y)));
        ui.h.step();
    }
    let first = ui.app().grid.vp.first_row;
    assert_eq!(first, expected, "thumb at the middle shows row {first}");
    // The drag label shows the exact row.
    let label = format!("Row {}", vg_app::fmt::group_digits(expected + 1));
    ui.h.get_by_label(&label);
    ui.h.input_mut().events.push(Event::PointerButton {
        pos: target,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    ui.settle();
    assert_eq!(ui.app().grid.vp.first_row, expected);
    assert!(ui.app().grid.cells_drawn > 100);
    // Wheel scrolling by one pixel moves exactly one pixel at row 50M.
    let before = ui.app().grid.vp;
    let center = ui.cell_pos(expected + 3, 2);
    ui.h.input_mut().events.push(Event::PointerMoved(center));
    ui.h.input_mut().events.push(Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -1.0),
        modifiers: Modifiers::NONE,
    });
    ui.h.run_steps(4);
    let after = ui.app().grid.vp;
    let moved = (after.first_row as f64 * 22.0 + after.y_off as f64)
        - (before.first_row as f64 * 22.0 + before.y_off as f64);
    assert!(moved > 0.0 && moved <= 1.0 + 1e-3, "moved {moved}");
    ui.settle();
    ui.snapshot("scroll_middle_100m");
}

#[test]
fn dark_theme() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Dark);
    assert!(ui.h.ctx.style().visuals.dark_mode);
    let p = ui.cell_pos(4, 3);
    ui.click_at(p, Modifiers::NONE);
    ui.settle();
    ui.snapshot("dark_theme");
}

#[test]
fn sort_filter_find_and_stats() {
    let mut ui = app(Some((1000, 6)), ThemeChoice::Light);
    // Open the header menu with a right click on column A's header.
    let g = &ui.app().grid;
    let hdr = pos2(
        g.grid_rect.min.x + g.metrics.gutter_w + 30.0,
        g.grid_rect.min.y + 10.0,
    );
    ui.h.input_mut().events.push(Event::PointerMoved(hdr));
    ui.h.input_mut().events.push(Event::PointerButton {
        pos: hdr,
        button: PointerButton::Secondary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    ui.h.step();
    ui.h.input_mut().events.push(Event::PointerButton {
        pos: hdr,
        button: PointerButton::Secondary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    ui.h.run_steps(4);
    assert_eq!(ui.app().grid.menu_col(), Some(0));
    ui.h.get_by_label("Sort descending (Z → A)").click();
    ui.settle();
    assert_eq!(ui.value(0, 0), Value::Number(999.0 * 6.0 / 4.0));
    ui.h.get_by_label("sorted / filtered");

    // Filter dialog via the header menu.
    ui.h.input_mut().events.push(Event::PointerMoved(hdr));
    for pressed in [true, false] {
        ui.h.input_mut().events.push(Event::PointerButton {
            pos: hdr,
            button: PointerButton::Secondary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        ui.h.step();
    }
    ui.h.run_steps(4);
    assert_eq!(ui.app().grid.menu_col(), Some(0));
    ui.h.get_by_label("Filter…").click();
    ui.h.run_steps(4);
    ui.h.get_by_label("Filter");
    ui.h.get_by_label("Show rows where Col1 …");
    ui.app_mut_filter("1000", vg_app::filter::FilterOp::Greater);
    ui.h.get_by_label("Apply").click();
    ui.settle();
    // Col1 = r * 6 / 4 > 1000  <=>  r >= 667, minus blanks.
    let rows = ui.app().service().unwrap().model().shape().rows;
    assert!(rows > 300 && rows < 333, "{rows}");

    // Find bar.
    ui.key_mod(Modifiers::COMMAND, Key::F);
    ui.h.get_by_label("Match case");
    ui.type_text("row 700 col 3");
    ui.key(Key::Enter);
    ui.settle();
    assert_eq!(ui.app().find.hits.len(), 1);
    ui.h.get_by_label("1 of 1");
    let a = ui.app().grid.sel.active;
    assert_eq!(a.col, 3);

    // Column statistics panel.
    ui.h.get_by_label("View").click();
    ui.h.run_steps(4);
    ui.h.get_by_label("Column statistics").click();
    ui.settle();
    let (col, stats) = ui.app().stats().expect("stats panel");
    assert_eq!(col, 3);
    assert!(stats.is_some());
    ui.h.get_by_label("Most frequent");

    // Clearing restores the full view.
    ui.key(Key::Escape);
    ui.app_clear_view();
    ui.settle();
    assert_eq!(ui.app().service().unwrap().model().shape().rows, 1000);
}

impl Ui {
    fn app_mut_filter(&mut self, value: &str, op: vg_app::filter::FilterOp) {
        self.h.state_mut().set_filter_fields(op, value);
        self.h.run_steps(4);
    }

    fn app_clear_view(&mut self) {
        self.h
            .state_mut()
            .grid_action(vg_app::grid_view::GridAction::ClearFilter);
        self.h.run_steps(4);
    }
}

// ---- Regression tests for review findings -------------------------------------------------

impl Ui {
    fn press(&mut self, p: Pos2) {
        let input = self.h.input_mut();
        input.events.push(Event::PointerMoved(p));
        input.events.push(Event::PointerButton {
            pos: p,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        });
        self.h.step();
    }

    fn move_to(&mut self, p: Pos2) {
        self.h.input_mut().events.push(Event::PointerMoved(p));
        self.h.step();
    }

    fn release(&mut self, p: Pos2) {
        self.h.input_mut().events.push(Event::PointerButton {
            pos: p,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        });
        self.h.run_steps(4);
    }

    fn wheel(&mut self, unit: egui::MouseWheelUnit, dy: f32) {
        let p = self.app().grid.grid_rect.center();
        self.h.input_mut().events.push(Event::PointerMoved(p));
        self.h.input_mut().events.push(Event::MouseWheel {
            unit,
            delta: egui::vec2(0.0, dy),
            modifiers: Modifiers::NONE,
        });
        self.h.run_steps(4);
    }

    fn dirty(&self) -> bool {
        self.app().host().is_some_and(|h| h.is_dirty())
    }

    fn select(&mut self, sel: vg_grid::Selection) {
        self.h.state_mut().grid.sel = sel;
        self.h.run_steps(4);
    }
}

/// F2 + Enter on a cell whose display is rounded must not change it (full-precision edit text).
#[test]
fn unchanged_edit_is_a_no_op() {
    let mut ui = app(Some((100_000_000, 30)), ThemeChoice::Light);
    let shape = ui.app().service().unwrap().model().shape();
    ui.h.state_mut().grid.go_to(40_000_000, 1, shape);
    ui.settle();
    assert_eq!(ui.value(40_000_000, 1), Value::Number(300_000_000.25));
    ui.key(Key::F2);
    ui.settle();
    assert_eq!(
        ui.app().grid.editor.as_ref().map(|e| e.text.as_str()),
        Some("300000000.25")
    );
    ui.key(Key::Enter);
    ui.settle();
    assert!(ui.app().grid.editor.is_none());
    assert_eq!(ui.value(40_000_000, 1), Value::Number(300_000_000.25));
    assert!(
        !ui.dirty(),
        "an unchanged commit must not dirty the document"
    );
}

/// A cut is cleared by pasting it, not by a later unrelated copy.
#[test]
fn cut_moves_on_paste_and_copy_cancels_it() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    let src = vg_grid::Selection {
        active: vg_grid::Cursor::new(2, 1),
        anchor: vg_grid::Cursor::new(1, 0),
        extra: Vec::new(),
        cursor: None,
    };
    ui.select(src.clone());
    ui.h.input_mut().events.push(Event::Cut);
    ui.settle();
    // Cutting alone leaves the cells in place (Excel clears them on paste).
    assert_eq!(ui.value(1, 0), Value::Number(3.0));
    // A plain copy elsewhere cancels the pending cut.
    ui.select(vg_grid::Selection::cell(20, 4));
    ui.h.input_mut().events.push(Event::Copy);
    ui.settle();
    let model = ui.app().service().unwrap().model().clone();
    let cut_text = vg_grid::selection_to_tsv(&*model, &src);
    ui.select(vg_grid::Selection::cell(30, 6));
    ui.h.input_mut().events.push(Event::Paste(cut_text.clone()));
    ui.settle();
    assert_eq!(
        ui.value(1, 0),
        Value::Number(3.0),
        "copy must cancel the cut"
    );
    // Cut then paste moves the cells.
    ui.select(src);
    ui.h.input_mut().events.push(Event::Cut);
    ui.settle();
    ui.select(vg_grid::Selection::cell(40, 6));
    ui.h.input_mut().events.push(Event::Paste(cut_text));
    ui.settle();
    assert_eq!(ui.value(1, 0), Value::Empty);
    assert_eq!(ui.value(2, 1), Value::Empty);
    assert_eq!(ui.value(40, 6), Value::Number(3.0));
    assert_eq!(ui.value(41, 7), Value::Number(6.25));
}

/// Dragging over the row gutter in a grid narrower than the gutter must not panic.
#[test]
fn drag_in_grid_narrower_than_gutter() {
    let mut ui = app(Some((100_000_000, 30)), ThemeChoice::Light);
    ui.h.set_size(egui::vec2(60.0, 300.0));
    ui.h.run_steps(4);
    let g = &ui.app().grid;
    assert!(g.grid_rect.width() < g.metrics.gutter_w);
    let p = g.grid_rect.min + egui::vec2(8.0, g.metrics.header_h + 30.0);
    ui.press(p);
    ui.move_to(p + egui::vec2(0.0, 25.0));
    ui.move_to(p + egui::vec2(0.0, 300.0));
    ui.release(p + egui::vec2(0.0, 300.0));
    assert!(ui
        .app()
        .grid
        .sel
        .is_full_row(1, ui.app().service().unwrap().model().shape()));
}

/// Typing keeps working when the edited cell scrolls out of view.
#[test]
fn editor_keeps_focus_when_scrolled_away() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    let p = ui.cell_pos(2, 1);
    ui.click_at(p, Modifiers::NONE);
    ui.type_text("7");
    assert!(ui.app().grid.editor.is_some());
    ui.wheel(egui::MouseWheelUnit::Line, -30.0);
    assert!(ui.app().grid.vp.first_row > 50);
    ui.type_text("8");
    ui.key(Key::Enter);
    ui.settle();
    assert!(ui.app().grid.editor.is_none());
    assert_eq!(ui.value(2, 1), Value::Number(78.0));
}

/// Find hits are dropped when the view changes; sort/filter cancels an open edit safely.
#[test]
fn view_change_resets_find_and_editor() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    ui.key_mod(Modifiers::COMMAND, Key::F);
    ui.type_text("row 5 col 3");
    ui.key(Key::Enter);
    ui.settle();
    assert_eq!(ui.app().find.hits.len(), 1);
    // Start editing, then let a sort finish underneath the editor.
    let p = ui.cell_pos(4, 0);
    ui.click_at(p, Modifiers::NONE);
    ui.type_text("999");
    assert!(ui.app().grid.editor.is_some());
    ui.h.state_mut()
        .grid_action(vg_app::grid_view::GridAction::Sort {
            col: 0,
            descending: true,
        });
    ui.settle();
    assert!(ui.app().find.hits.is_empty());
    assert!(ui.app().find.current.is_none());
    assert!(ui.app().grid.editor.is_none());
    assert!(!ui.dirty(), "the edit must not land on another record");
    assert!(ui
        .app()
        .toast_texts()
        .iter()
        .any(|t| t.contains("not applied")));
}

/// The status-bar summary follows edits, and covers every range of a multi-range selection;
/// Delete clears all of them.
#[test]
fn summary_tracks_edits_and_multi_range_delete() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    // B2:B3 = 3.25 + 6.25.
    ui.select(vg_grid::Selection {
        active: vg_grid::Cursor::new(2, 1),
        anchor: vg_grid::Cursor::new(1, 1),
        extra: Vec::new(),
        cursor: None,
    });
    ui.settle();
    assert_eq!(ui.app().summary().map(|s| s.sum), Some(9.5));
    ui.h.state_mut()
        .grid_action(vg_app::grid_view::GridAction::SetCell {
            row: 2,
            col: 1,
            text: "100".into(),
        });
    ui.settle();
    assert_eq!(ui.app().summary().map(|s| s.sum), Some(103.25));
    // Add E6:E7 (= 16.0 + 19.0) as a second range.
    ui.select(vg_grid::Selection {
        active: vg_grid::Cursor::new(6, 4),
        anchor: vg_grid::Cursor::new(5, 4),
        extra: vec![(vg_grid::Cursor::new(1, 1), vg_grid::Cursor::new(2, 1))],
        cursor: None,
    });
    ui.settle();
    let s = ui.app().summary().expect("summary").clone();
    assert_eq!(s.count, 4);
    assert_eq!(s.sum, 103.25 + 16.0 + 19.0);
    ui.key(Key::Delete);
    ui.settle();
    for (r, c) in [(1, 1), (2, 1), (5, 4), (6, 4)] {
        assert_eq!(ui.value(r, c), Value::Empty, "({r}, {c})");
    }
}

/// Several characters and Enter in one frame all reach the editor.
#[test]
fn typing_burst_in_one_frame() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    let p = ui.cell_pos(0, 0);
    ui.click_at(p, Modifiers::NONE);
    let input = ui.h.input_mut();
    input.events.push(Event::Text("a".into()));
    input.events.push(Event::Text("b".into()));
    input.events.push(Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    ui.h.run_steps(4);
    ui.settle();
    assert!(ui.app().grid.editor.is_none());
    assert_eq!(ui.value(0, 0), Value::Text("ab".into()));
    assert_eq!(ui.app().grid.sel.active.row, 1);
}

/// Dragging the thumb to the bottom reaches the true table end; a wheel notch moves whole rows.
#[test]
fn thumb_to_bottom_and_wheel_rows() {
    let mut ui = app(Some((100_000_000, 30)), ThemeChoice::Light);
    let g = &ui.app().grid;
    let x = g.grid_rect.max.x + 7.0;
    let top = g.grid_rect.min.y + g.metrics.header_h + 5.0;
    let bottom = g.grid_rect.max.y + 200.0;
    ui.press(pos2(x, top));
    for y in [top + 50.0, top + 150.0, bottom] {
        ui.move_to(pos2(x, y));
    }
    ui.release(pos2(x, bottom));
    let g = &ui.app().grid;
    let shape = ui.app().service().unwrap().model().shape();
    let end = g.vp.max_row_pos(&g.metrics, shape);
    assert_eq!((g.vp.first_row, g.vp.y_off), end);
    // Back to the top, then one wheel notch = 3 whole rows.
    ui.key_mod(Modifiers::COMMAND, Key::Home);
    ui.wheel(egui::MouseWheelUnit::Line, -1.0);
    let vp = ui.app().grid.vp;
    assert_eq!((vp.first_row, vp.y_off), (3, 0.0));
    ui.wheel(egui::MouseWheelUnit::Line, 1.0);
    assert_eq!(ui.app().grid.vp.first_row, 0);
}

fn key_event(key: Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

/// A cut that would not fit at the paste position is refused and the source kept.
#[test]
fn cut_paste_that_does_not_fit_is_refused() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    let src = vg_grid::Selection {
        active: vg_grid::Cursor::new(2, 2),
        anchor: vg_grid::Cursor::new(1, 1),
        extra: Vec::new(),
        cursor: None,
    };
    ui.select(src.clone());
    ui.h.input_mut().events.push(Event::Cut);
    ui.settle();
    let model = ui.app().service().unwrap().model().clone();
    let text = vg_grid::selection_to_tsv(&*model, &src);
    ui.select(vg_grid::Selection::cell(40, 11));
    ui.h.input_mut().events.push(Event::Paste(text));
    ui.settle();
    assert_eq!(ui.value(1, 1), Value::Number(3.25));
    assert_eq!(ui.value(40, 11), Value::Text("row 40 col 11".into()));
    assert!(!ui.dirty());
    assert!(ui
        .app()
        .toast_texts()
        .iter()
        .any(|t| t.contains("don't fit")));
}

/// Keys typed after F2 but before the cell text arrives extend that text.
#[test]
fn typing_while_f2_text_is_pending() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    let p = ui.cell_pos(2, 1);
    ui.click_at(p, Modifiers::NONE);
    // Nothing is fetched before a frame runs.
    ui.h.state_mut().grid.request_edit();
    assert!(ui.app().grid.edit_pending());
    ui.h.state_mut().grid.cancel_edit();
    assert!(!ui.app().grid.edit_pending());
    // F2 and a key in the same frame: the key arrives before the cell text can.
    let input = ui.h.input_mut();
    input.events.push(key_event(Key::F2));
    input.events.push(Event::Text("9".into()));
    ui.h.step();
    ui.settle();
    assert!(!ui.app().grid.edit_pending());
    assert_eq!(
        ui.app().grid.editor.as_ref().map(|e| e.text.as_str()),
        Some("6.259")
    );
    ui.key(Key::Enter);
    ui.settle();
    assert_eq!(ui.value(2, 1), Value::Number(6.259));
}

/// Backspace then text in one frame types into the emptied cell; an arrow commits and moves.
#[test]
fn backspace_then_text_and_arrow_commit() {
    let mut ui = app(Some((1000, 12)), ThemeChoice::Light);
    let p = ui.cell_pos(2, 1);
    ui.click_at(p, Modifiers::NONE);
    let input = ui.h.input_mut();
    input.events.push(key_event(Key::Backspace));
    input.events.push(Event::Text("x".into()));
    input.events.push(key_event(Key::ArrowRight));
    ui.h.run_steps(4);
    ui.settle();
    assert!(ui.app().grid.editor.is_none());
    assert_eq!(ui.value(2, 1), Value::Text("x".into()));
    let a = ui.app().grid.sel.active;
    assert_eq!((a.row, a.col), (2, 2));
}
