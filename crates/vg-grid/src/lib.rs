//! Headless grid logic (no egui): virtualization math with u64 rows, selection, column widths,
//! the background ViewportService, clipboard TSV. Owned by WP6. Testable and benchmarkable in CI.
//!
//! - [`Viewport`] / [`GridMetrics`]: scroll position as `(u64 first_row, f32 y_off)` so 100M+
//!   rows scroll pixel-exactly, frozen columns, hit testing, scrollbar geometry.
//! - [`Selection`] / [`NavKey`]: Excel-style keyboard and mouse selection.
//! - [`ViewportService`]: the only caller of `GridModel::fetch`, on its own thread.
//! - [`DemoModel`]: a procedural `GridModel` used by the app's `--demo` mode, tests and benches.
//! - [`selection_to_tsv`] / [`parse_tsv`] / [`autofit_width`]: clipboard and auto-fit helpers.
mod demo;
mod selection;
mod service;
mod tsv;
mod viewport;

pub use demo::{format_number, parse_input, wildcard_match, DemoModel, DEMO_QUERY_MAX_ROWS};
pub use selection::{Cursor, NavKey, Selection};
pub use service::{widen, ViewportService};
pub use tsv::{
    autofit_from_window, autofit_width, parse_tsv, push_tsv_field, selection_to_tsv,
    width_for_chars,
};
pub use viewport::{GridMetrics, Hit, ScrollbarGeom, Viewport, MAX_COL_W, MIN_COL_W};
