//! Paste Special, the fill handle and the open-time info bar, through the real app on a CSV
//! document (the demo host has none of them).
#![cfg(feature = "doc")]
use egui::{pos2, Event, Key, Modifiers, PointerButton};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use std::time::{Duration, Instant};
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
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        h.run_steps(4);
        h.state().wait_for_fetch(Duration::from_secs(5));
        let busy = h.state().host().is_some_and(|x| x.job_status().is_some());
        if !busy || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(30));
    h.run_steps(4);
}

fn text(h: &Harness<'static, VastgridApp>, r: u64, c: u32) -> String {
    h.state().service().unwrap().model().edit_text(r, c)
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
    h.press_key_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::V);
    h.run_steps(4);
    h.get_by_label("Paste Special");
    h.get_by_label("Formats");
    // Esc cancels without pasting.
    h.press_key(Key::Escape);
    h.run_steps(4);
    assert!(h.query_by_label("Formats").is_none());

    h.run_steps(2);
    h.press_key_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::V);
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
