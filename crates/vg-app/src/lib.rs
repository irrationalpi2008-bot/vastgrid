//! vastgrid desktop application (egui/eframe): presentation and wiring only, no data logic.
//!
//! - [`app::VastgridApp`]: menu bar, formula bar, Find & Replace panel, grid, stats panel,
//!   status bar, dialogs and toasts.
//! - [`grid_view::GridView`]: the custom painted, virtualized grid widget.
//! - [`host::DocumentHost`]: the only door to data, with a demo implementation over
//!   `vg_grid::DemoModel` and (feature `doc`) one over `vg_doc::Document`, which supports every
//!   editing operation (fill, find/replace, insert/delete, native cut/copy/paste).
//!
//! # Running
//!
//! `vastgrid [FILE] [--demo [ROWS] [COLS]]`, for example `vastgrid --demo 100000000 30`.
//! Files are opened through the vg-doc document layer (default cargo feature `doc`); `--demo`
//! opens the procedural table instead, which is all a `--no-default-features` build offers.
//!
//! # Known gaps
//!
//! - CJK and emoji glyphs come from system fonts found at startup ([`fonts`]); they render as
//!   boxes where none is installed, emoji are in colour only with a system colour-bitmap font
//!   ([`emoji`]; not Windows) and sequences are drawn as their parts, and right-to-left
//!   shaping is not supported.
//! - No IME composition in the cell editor beyond what egui's `TextEdit` offers.
//! - The menu is drawn inside the window on Windows and Linux; on macOS it is the native menu
//!   bar ([`native_menu`]), which has had no testing on a real Mac yet.
//! - Partial accessibility: the grid is exposed as one widget, not as individual cells.
//! - egui's painting allocates every frame (shape lists, tessellated meshes, labels), and so
//!   does the "Row N" label while the scrollbar thumb is dragged. The grid's own per-frame path
//!   is allocation-free: scroll math and `ViewportService::request/latest` are covered by
//!   `vg-grid`'s `frame_budget` test, column layout, header lookup and selection geometry by
//!   `grid_view::tests::grid_frame_work_does_not_allocate`.
//! - Under the `doc` feature a multi-range Delete is one undo step per range. Cut+paste is one
//!   undo step there (vg-doc moves the cells), but only on the sheet and without a sort/filter
//!   view, and a cut is cancelled by any later edit; the `--demo` table still cuts as two
//!   undo steps (clear source, paste).
//! - Copy and cut through vg-doc snapshot the range on the UI thread only up to
//!   [`host::SNAPSHOT_LIMIT`] (100,000) cells; larger copies (up to [`host::COPY_LIMIT`], 10
//!   million) build plain TSV on a worker, keep no formulas or formats for an internal paste,
//!   and cannot be cut. The demo table copies up to [`host::COPY_LIMIT`] cells.
//! - Whether a paste is "ours" compares the clipboard text with our own last copy (there is no
//!   cross-platform clipboard ownership API), so identical text copied elsewhere pastes our
//!   snapshot. A cut cancelled by a later edit pastes its text as plain values. After a cut was
//!   pasted once, Excel empties the clipboard whereas we paste the values again on a second
//!   paste (`unverified`).
//! - Find uses Excel wildcards (`*`, `?`, `~`) for documents opened through vg-doc, and
//!   inserting or deleting rows/columns is refused (with vg-doc's message) while the sheet is
//!   sorted or filtered, a job is running, or the file is still loading.
pub mod a11y;
pub mod app;
pub mod args;
pub mod chart_panel;
pub mod chart_place;
pub mod chart_view;
pub mod clipboard;
pub mod clock;
pub mod col_widths;
pub mod emoji;
pub mod filter;
pub mod find_replace;
pub mod fmt;
pub mod fonts;
pub mod format_ui;
pub mod grid_view;
pub mod host;
pub mod insert_delete;
pub mod keymap;
pub mod links_dialog;
pub mod native_menu;
pub mod notifier;
pub mod paste_special;
pub mod pivot_panel;
pub mod save_guard;
pub mod settings;
pub mod sheet_tabs;
pub mod sort_dialog;
pub mod stats_panel;

pub use app::{AppOptions, VastgridApp};
