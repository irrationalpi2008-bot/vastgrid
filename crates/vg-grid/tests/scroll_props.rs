//! Property tests of the scroll math at 100M+ rows.
use proptest::prelude::*;
use std::ops::Range;
use vg_core::{CellWindow, Col, GridModel, Shape};
use vg_grid::{GridMetrics, Viewport};

/// Minimal model so `GridModel::row_at_fraction`'s default implementation can be exercised.
struct Rows(u64);
impl GridModel for Rows {
    fn shape(&self) -> Shape {
        Shape {
            rows: self.0,
            cols: 1,
            rows_exact: true,
        }
    }
    fn col_header(&self, _c: Col) -> String {
        String::new()
    }
    fn epoch(&self) -> u64 {
        0
    }
    fn fetch(&self, _r: Range<u64>, _c: Range<Col>, _o: &mut CellWindow) {}
    fn edit_text(&self, _r: u64, _c: Col) -> String {
        String::new()
    }
}

fn metrics(row_h: f32) -> GridMetrics {
    GridMetrics {
        row_h,
        header_h: 24.0,
        gutter_w: 60.0,
        ..GridMetrics::default()
    }
}

fn shape(rows: u64) -> Shape {
    Shape {
        rows,
        cols: 30,
        rows_exact: true,
    }
}

fn pos_px(v: &Viewport, row_h: f32) -> f64 {
    v.first_row as f64 * row_h as f64 + v.y_off as f64
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Integer pixel deltas land exactly where an exact i128 model says, including clamping.
    #[test]
    fn scroll_sequences_land_on_exact_rows(
        rows in 1u64..300_000_000,
        row_h in 10u32..40,
        data_h in 50u32..2000,
        start_frac in 0.0f64..1.0,
        deltas in prop::collection::vec(-100_000i64..100_000, 1..60),
    ) {
        let m = metrics(row_h as f32);
        let s = shape(rows);
        let mut v = Viewport { size_px: (1200.0, data_h as f32 + m.header_h), ..Viewport::default() };
        let max = (rows as i128 * row_h as i128 - data_h as i128).max(0);
        let mut exact = (max as f64 * start_frac) as i128;
        v.first_row = (exact / row_h as i128) as u64;
        v.y_off = (exact % row_h as i128) as f32;
        v.clamp(&m, s);
        exact = exact.clamp(0, max);
        for d in deltas {
            v.scroll_by(0.0, d as f32, &m, s);
            exact = (exact + d as i128).clamp(0, max);
            prop_assert_eq!(v.first_row as i128 * row_h as i128 + v.y_off as i128, exact);
            prop_assert!(v.y_off >= 0.0 && v.y_off < row_h as f32);
            prop_assert_eq!(v.y_off.fract(), 0.0);
            let vis = v.visible_rows(&m, s);
            prop_assert!(vis.end <= rows && vis.start == v.first_row);
        }
    }

    /// thumb_fraction -> row_at_fraction returns the same row for any table size.
    #[test]
    fn thumb_row_round_trip(rows in 1u64..(1u64 << 40), pick in 0.0f64..1.0) {
        let row = ((rows - 1) as f64 * pick) as u64;
        let v = Viewport { first_row: row, ..Viewport::default() };
        let f = v.thumb_fraction(shape(rows));
        prop_assert!((0.0..=1.0).contains(&f));
        prop_assert_eq!(Rows(rows).row_at_fraction(f), row);
    }

    /// Dragging the thumb to where it is drawn maps back to (almost) the same row: the error
    /// is bounded by how many rows one f32 track pixel spans.
    #[test]
    fn scrollbar_drag_round_trip(rows in 100u64..200_000_000, pick in 0.0f64..1.0, track in 200.0f32..1500.0) {
        let m = metrics(20.0);
        let s = shape(rows);
        let mut v = Viewport { size_px: (1000.0, 600.0), ..Viewport::default() };
        let (max_row, _) = v.max_row_pos(&m, s);
        v.first_row = (max_row as f64 * pick) as u64;
        let g = v.v_scrollbar(&m, s, track, 20.0);
        let f = v.drag_fraction(&m, s, g, track);
        let back = Rows(rows).row_at_fraction(f);
        let per_px = max_row as f64 / (track - g.thumb_len).max(1.0) as f64;
        let tol = (per_px * 0.01).ceil() as u64 + 1;
        prop_assert!(back.abs_diff(v.first_row) <= tol, "{} vs {} (tol {})", back, v.first_row, tol);
    }
}

/// 1M fractional wheel/trackpad events at 100M rows do not drift the position.
#[test]
fn no_drift_after_1m_wheel_events() {
    let m = metrics(20.0);
    let s = shape(100_000_000);
    let mut v = Viewport {
        first_row: 50_000_000,
        size_px: (1200.0, 824.0),
        ..Viewport::default()
    };
    let start = pos_px(&v, 20.0);
    let mut expected = start;
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut deltas = Vec::with_capacity(1_000_000);
    for _ in 0..1_000_000 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        // Trackpad-like deltas in -60..60 px with fractional parts.
        let d = ((seed >> 40) as f64 / (1u64 << 24) as f64 * 120.0 - 60.0) as f32;
        deltas.push(d);
        v.scroll_by(0.0, d, &m, s);
        expected += d as f64;
    }
    let err = (pos_px(&v, 20.0) - expected).abs();
    assert!(err < 0.5, "drifted {err} px");
    // Undo every event: back to the exact start row.
    for d in deltas.iter().rev() {
        v.scroll_by(0.0, -d, &m, s);
    }
    assert_eq!(v.first_row, 50_000_000);
    assert!(v.y_off < 0.5 || v.y_off > 19.5, "y_off {}", v.y_off);
    // Integer wheel steps are exact both ways.
    let before = v;
    for _ in 0..100_000 {
        v.scroll_by(0.0, 53.0, &m, s);
    }
    for _ in 0..100_000 {
        v.scroll_by(0.0, -53.0, &m, s);
    }
    assert_eq!(v, before);
}
