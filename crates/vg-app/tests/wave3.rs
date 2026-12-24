//! Paste Special, the fill handle and the open-time info bar, through the real app on a CSV
//! document (the demo host has none of them).
#![cfg(feature = "doc")]
#[path = "common/wait.rs"]
mod wait;
use egui::{pos2, Event, Key, Modifiers, PointerButton};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use vg_app::args::Args;
use vg_app::{AppOptions, VastgridApp};
use vg_grid::Selection;

fn open(body: &str) -> (tempfile::TempDir, Harness<'static, VastgridApp>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.csv");
    std::fs::write(&path, body).unwrap();
    let mut h = Harness::builder()
        .with_size(egui::vec2(900.0, 520.0))
        .with_pixels_per_point(1.0)
        .build_state(
            |ctx, app: &mut VastgridApp| app.ui(ctx),
            VastgridApp::new(AppOptions {
                args: Args {
                    file: Some(path),
                    demo: None,
                },
                ..AppOptions::default()
            }),
        );
    settle(&mut h);
    (dir, h)
}

fn settle(h: &mut Harness<'static, VastgridApp>) {
    wait::settle(h);
}

fn text(h: &Harness<'static, VastgridApp>, r: u64, c: u32) -> String {
    h.state().service().unwrap().model().edit_text(r, c)
}

/// Ctrl+Alt+V; on macOS the app (like Excel for Mac) uses Control+Cmd+V.
fn paste_special_mods() -> Modifiers {
    if cfg!(target_os = "macos") {
        Modifiers::MAC_CMD | Modifiers::CTRL
    } else {
        Modifiers::COMMAND | Modifiers::ALT
    }
}

#[test]
fn ctrl_alt_v_opens_paste_special_and_values_pastes() {
    let (_d, mut h) = open("a,b\n1,2\n3,4\n");
    h.state_mut().grid.sel = Selection::cell(1, 0);
    h.run_steps(2);
    h.get_by_label("Edit").click();
    h.run_steps(2);
    h.get_by_label_contains("Paste Special");
    h.press_key(Key::Escape);
    h.run_steps(2);
    h.state_mut().grid.sel = Selection::cell(1, 0);
    h.run_steps(2);
    h.press_key_modifiers(paste_special_mods(), Key::V);
    h.run_steps(4);
    h.get_by_label("Paste Special");
    h.get_by_label("Formats");
    // Esc cancels without pasting.
    h.press_key(Key::Escape);
    h.run_steps(4);
    assert!(h.query_by_label("Formats").is_none());

    h.run_steps(2);
    h.press_key_modifiers(paste_special_mods(), Key::V);
    h.run_steps(4);
    h.get_by_label("Values").click();
    h.run_steps(2);
    h.get_by_label("OK").click();
    h.run_steps(4);
    assert!(h.query_by_label("Formats").is_none());
    // The system answers the paste request with the clipboard text.
    h.input_mut().events.push(Event::Paste("99".into()));
    settle(&mut h);
    assert_eq!(text(&h, 1, 0), "99", "{:?}", h.state().toast_texts());
}

/// The real window (egui-winit) turns any Ctrl/Cmd chord with V into a Paste event without a key
/// press; with Paste Special's modifiers held it must open the dialog, not paste.
#[test]
fn a_paste_event_with_the_paste_special_modifiers_opens_the_dialog() {
    let (_d, mut h) = open("a,b\n1,2\n3,4\n");
    h.state_mut().grid.sel = Selection::cell(1, 0);
    h.run_steps(2);
    let before = text(&h, 1, 0);
    h.input_mut().modifiers = paste_special_mods();
    h.input_mut().events.push(Event::Paste("99".into()));
    h.step();
    h.input_mut().modifiers = Modifiers::NONE;
    settle(&mut h);
    h.get_by_label("Formats");
    assert_eq!(text(&h, 1, 0), before);
    // The plain chord still pastes.
    h.press_key(Key::Escape);
    h.run_steps(4);
    h.input_mut().modifiers = Modifiers::COMMAND;
    h.input_mut().events.push(Event::Paste("99".into()));
    h.step();
    h.input_mut().modifiers = Modifiers::NONE;
    settle(&mut h);
    assert_eq!(text(&h, 1, 0), "99");
}

#[test]
fn dragging_the_fill_handle_fills_the_series_and_selects_it() {
    let (_d, mut h) = open("n\n1\n2\n\n\n\n\n");
    // The header row is not data: the cells are rows 0 and 1 (1 and 2).
    h.state_mut().grid.sel = Selection::cell(0, 0);
    h.state_mut().grid.sel.click(1, 0, true, false);
    h.run_steps(3);
    let g = &h.state().grid;
    let right = g.grid_rect.min.x + g.vp.col_left(&g.metrics, 0) + g.metrics.col_width(0);
    let bottom = |row: u64| g.grid_rect.min.y + g.vp.row_top(&g.metrics, row) + g.metrics.row_h;
    let start = pos2(right, bottom(1));
    let end = pos2(right - 10.0, bottom(5) - 5.0);
    let pointer = |h: &mut Harness<'static, VastgridApp>, p, pressed: Option<bool>| {
        h.input_mut().events.push(Event::PointerMoved(p));
        if let Some(pressed) = pressed {
            h.input_mut().events.push(Event::PointerButton {
                pos: p,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            });
        }
        h.step();
    };
    pointer(&mut h, start, None);
    pointer(&mut h, start, Some(true));
    pointer(&mut h, end, None);
    assert!(h.state().grid.fill_drag().is_some());
    pointer(&mut h, end, Some(false));
    h.run_steps(2);
    settle(&mut h);
    for (r, want) in [(2, "3"), (3, "4"), (4, "5"), (5, "6")] {
        assert_eq!(text(&h, r, 0), want, "row {r}");
    }
    assert_eq!(h.state().grid.sel.range().r1, 5);
}

/// Double-clicks the fill handle at the bottom-right corner of the selected rows `0..=last` of
/// column `col`.
fn double_click_handle(h: &mut Harness<'static, VastgridApp>, col: u32, last: u64) {
    h.run_steps(3);
    let g = &h.state().grid;
    let right = g.grid_rect.min.x + g.vp.col_left(&g.metrics, col) + g.metrics.col_width(col);
    let y = g.grid_rect.min.y + g.vp.row_top(&g.metrics, last) + g.metrics.row_h;
    let p = pos2(right - 1.0, y - 1.0);
    h.input_mut().events.push(Event::PointerMoved(p));
    h.step();
    // Both clicks in one frame: the harness's frame time would otherwise exceed egui's
    // double-click interval.
    for pressed in [true, false, true, false] {
        h.input_mut().events.push(Event::PointerButton {
            pos: p,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
    }
    h.step();
    // `settle` waits for the fill-handle search and any jump too.
    settle(h);
}

fn select_rows(h: &mut Harness<'static, VastgridApp>, col: u32, r0: u64, r1: u64) {
    h.state_mut().grid.sel = Selection::cell(r0, col);
    h.state_mut().grid.sel.click(r1, col, true, false);
}

#[test]
fn double_clicking_the_fill_handle_fills_down_to_the_adjacent_data() {
    // Column B has data in rows 0..=4 (then a gap and more data that must not count).
    let (_d, mut h) = open("a,b\n1,x\n2,y\n,z\n,w\n,v\n,\n,late\n");
    select_rows(&mut h, 0, 0, 1);
    double_click_handle(&mut h, 0, 1);
    for (r, want) in [(2, "3"), (3, "4"), (4, "5"), (5, ""), (6, "")] {
        assert_eq!(text(&h, r, 0), want, "row {r}");
    }
    let r = h.state().grid.sel.range();
    assert_eq!((r.r0, r.r1), (0, 4));
}

#[test]
fn fill_handle_double_click_prefers_the_left_column() {
    // Left column has 3 rows, right column 5: the left one decides.
    let (_d, mut h) = open("l,m,r\nx,1,p\ny,2,q\nz,,r\n,,s\n,,t\n");
    select_rows(&mut h, 1, 0, 1);
    double_click_handle(&mut h, 1, 1);
    assert_eq!(text(&h, 2, 1), "3");
    assert_eq!(text(&h, 3, 1), "");
    // With the left cell blank the right column is used.
    let (_d2, mut h2) = open("l,m,r\n,1,p\n,2,q\n,,r\n,,s\n,,t\n");
    select_rows(&mut h2, 1, 0, 1);
    double_click_handle(&mut h2, 1, 1);
    for (r, want) in [(2, "3"), (3, "4"), (4, "5")] {
        assert_eq!(text(&h2, r, 1), want, "row {r}");
    }
}

#[test]
fn fill_handle_double_click_does_nothing_without_adjacent_data_or_at_the_end() {
    let (_d, mut h) = open("a,b\n1,\n2,\n,\n");
    select_rows(&mut h, 0, 0, 1);
    double_click_handle(&mut h, 0, 1);
    assert_eq!(text(&h, 2, 0), "");
    // Selection already as long as the adjacent data.
    let (_d2, mut h2) = open("a,b\n1,x\n2,y\n,\n,\n");
    select_rows(&mut h2, 0, 0, 1);
    double_click_handle(&mut h2, 0, 1);
    assert_eq!(text(&h2, 2, 0), "");
    assert_eq!(h2.state().grid.sel.range().r1, 1);
}
