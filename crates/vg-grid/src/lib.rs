//! Headless grid logic (no egui): virtualization math with u64 rows, selection, column widths,
//! the background ViewportService, clipboard TSV. Owned by WP6. Testable and benchmarkable in CI.
//!
//! - [`Viewport`] / [`GridMetrics`]: scroll position as `(u64 first_row, f32 y_off)` so 100M+
//!   rows scroll pixel-exactly, frozen columns, hit testing, scrollbar geometry.
//! - [`Selection`] / [`NavKey`]: Excel-style keyboard and mouse selection.
//! - [`ViewportService`]: the only caller of `GridModel::fetch`, on its own thread.
//! - [`DemoModel`]: a procedural `GridModel` used by the app's `--demo` mode, tests and benches.
//! - [`EdgeSeeker`] / [`scan_edge`]: Ctrl+Arrow data-edge jumps on a background thread.
//! - [`fill_target`] / [`handle_hit`]: fill-handle hit testing and drag-to-target-range math.
//! - [`toggle_reference`]: F4 reference anchoring while editing a formula.
//! - [`selection_to_tsv`] / [`parse_tsv`] / [`autofit_width`]: clipboard and auto-fit helpers.
//! - [`chart`]: chart data loading (folding series of millions of points into buckets) and
//!   layout into paint primitives.
pub mod chart;
mod demo;
mod edge;
mod fill;
mod refs;
mod selection;
mod service;
mod tsv;
mod viewport;

pub use demo::{format_number, parse_input, wildcard_match, DemoModel, DEMO_QUERY_MAX_ROWS};
pub use edge::{scan_edge, scan_fill_end, EdgeFn, EdgeMove, EdgeSeeker};
pub use fill::{
    fill_added, fill_dir, fill_target, handle_bounds, handle_hit, FillDir, HANDLE_SIZE, HANDLE_SLOP,
};
pub use refs::toggle_reference;
pub use selection::{Cursor, NavKey, Selection};
pub use service::{widen, ViewportService};
pub use tsv::{
    autofit_from_window, autofit_width, parse_tsv, push_tsv_field, selection_to_tsv,
    width_for_chars,
};
pub use viewport::{GridMetrics, Hit, RowExtras, ScrollbarGeom, Viewport, MAX_COL_W, MIN_COL_W};
