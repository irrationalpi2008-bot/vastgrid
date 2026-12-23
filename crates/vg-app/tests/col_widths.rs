//! Custom column widths follow column insert/delete and come back with undo/redo, through the
//! real app on a CSV document.
#![cfg(feature = "doc")]
use egui::{Key, Modifiers};
use egui_kittest::Harness;
use std::time::{Duration, Instant};
use vg_app::args::Args;
use vg_app::{AppOptions, VastgridApp};

type H = Harness<'static, VastgridApp>;

fn open() -> (tempfile::TempDir, H) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.csv");
    std::fs::write(&path, "a,b,c,d\n1,2,3,4\n5,6,7,8\n").unwrap();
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

fn settle(h: &mut H) {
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

fn key(h: &mut H, key: Key) {
    h.press_key_modifiers(Modifiers::COMMAND, key);
    settle(h);
}

fn widths(h: &H, n: u32) -> Vec<f32> {
    (0..n)
        .map(|c| h.state().grid.metrics.col_width(c))
        .collect()
}

fn select_col(h: &mut H, c: u32) {
    let shape = h.state().service().unwrap().model().shape();
    h.state_mut().grid.sel.select_cols(c, c, shape);
    h.run_steps(2);
}

fn cols(h: &H) -> u32 {
    h.state().service().unwrap().model().shape().cols
}

#[test]
fn delete_and_insert_columns_move_widths_and_undo_redo_restore_them() {
    let (_d, mut h) = open();
    for (c, w) in [(0, 60.0), (1, 70.0), (2, 80.0), (3, 90.0)] {
        h.state_mut().grid.metrics.set_col_width(c, w);
    }
    let d = h.state().grid.metrics.default_col_w;
    let orig = widths(&h, 4);
    assert_eq!(cols(&h), 4);

    // Delete column B: its width is dropped and the rest move left.
    select_col(&mut h, 1);
    key(&mut h, Key::Minus);
    assert_eq!(cols(&h), 3);
    assert_eq!(widths(&h, 3), [60.0, 80.0, 90.0]);
    let after_delete = widths(&h, 3);

    // Insert a column at A: default width, the rest move right.
    select_col(&mut h, 0);
    key(&mut h, Key::Plus);
    assert_eq!(cols(&h), 4);
    assert_eq!(widths(&h, 4), [d, 60.0, 80.0, 90.0]);
    let after_insert = widths(&h, 4);

    key(&mut h, Key::Z); // undo insert
    assert_eq!(widths(&h, 3), after_delete);
    key(&mut h, Key::Z); // undo delete
    assert_eq!(widths(&h, 4), orig);
    key(&mut h, Key::Y); // redo delete
    assert_eq!(widths(&h, 3), after_delete);
    key(&mut h, Key::Y); // redo insert
    assert_eq!(widths(&h, 4), after_insert);
}

#[test]
fn deleting_the_first_column_and_undoing_it_restores_a_later_custom_width() {
    let (_d, mut h) = open();
    let d = h.state().grid.metrics.default_col_w;
    h.state_mut().grid.metrics.set_col_width(2, 123.0);
    select_col(&mut h, 0);
    key(&mut h, Key::Minus);
    assert_eq!(h.state().grid.metrics.col_width(1), 123.0);
    key(&mut h, Key::Z);
    assert_eq!(h.state().grid.metrics.col_width(2), 123.0);
    assert_eq!(h.state().grid.metrics.col_width(1), d);
}
