//! Screen-reader support through egui's AccessKit integration.
//!
//! The grid is painted, not built from widgets, so it publishes its own accessibility subtree:
//! a `Grid` node (row and column counts of the whole sheet, the active cell as
//! `active_descendant`) with one `Row` per *visible* row holding a `RowHeader` and the visible
//! `Cell`s, plus one row of `ColumnHeader`s. Nothing is created for rows and columns that are
//! off screen, so the work (and the tree) is O(visible cells) however large the file is.
//!
//! Every function here is a no-op, apart from one hash lookup, while no assistive technology is
//! connected (egui then keeps no AccessKit state).
use egui::accesskit::{Node, Role};
use egui::{Context, Id};

/// Sets the accessible name of an existing widget (text fields, whose egui node has no label).
pub fn set_label(ctx: &Context, id: Id, label: &str) {
    ctx.accesskit_node_builder(id, |n| n.set_label(label));
}

/// Marks a container as a tab list and each of its tabs as a tab, one of them selected.
pub fn set_tab_list(ctx: &Context, id: Id, label: &str) {
    ctx.accesskit_node_builder(id, |n| {
        n.set_role(Role::TabList);
        n.set_label(label);
    });
}

/// Turns a button-like widget into a selectable tab.
pub fn set_tab(ctx: &Context, id: Id, selected: bool) {
    ctx.accesskit_node_builder(id, |n| {
        n.set_role(Role::Tab);
        n.set_selected(selected);
    });
}

/// What one visible cell tells a screen reader.
pub struct CellInfo<'a> {
    pub row: u64,
    pub col: u32,
    /// A1-style address, also the accessible name ("B12").
    pub address: &'a str,
    /// The formatted text the cell shows.
    pub text: &'a str,
    /// The formula (`=A1+1`), for the active cell only.
    pub formula: Option<&'a str>,
    pub selected: bool,
    pub bounds: egui::Rect,
    /// Rows and columns covered (merged cells), at least 1 each.
    pub span: (usize, usize),
}

fn bounds(r: egui::Rect) -> egui::accesskit::Rect {
    egui::accesskit::Rect {
        x0: r.min.x as f64,
        y0: r.min.y as f64,
        x1: r.max.x as f64,
        y1: r.max.y as f64,
    }
}

/// ARIA/UIA row index of sheet row `row`: index 0 is the column-header row, so data rows start at 1
/// and every row of the grid has a unique index.
fn aria_row(row: u64) -> usize {
    row as usize + 1
}

/// Writes the A1-style address of a cell into `out` without allocating.
pub fn write_a1(out: &mut String, row: u64, col: u32) {
    use std::fmt::Write;
    let mut letters = [0u8; 8];
    let (mut n, mut i) = (col as u64 + 1, letters.len());
    while n > 0 {
        n -= 1;
        i -= 1;
        letters[i] = b'A' + (n % 26) as u8;
        n /= 26;
    }
    out.push_str(std::str::from_utf8(&letters[i..]).unwrap_or(""));
    let _ = write!(out, "{}", row + 1);
}

/// Id of the node of a data cell.
pub fn cell_id(grid: Id, row: u64, col: u32) -> Id {
    grid.with(("cell", row, col))
}

fn row_id(grid: Id, row: u64) -> Id {
    grid.with(("row", row))
}

/// Publishes one cell as a child of the row at the top of the parent stack.
pub fn cell(ctx: &Context, grid: Id, c: &CellInfo) {
    ctx.accesskit_node_builder(cell_id(grid, c.row, c.col), |n| {
        n.set_role(Role::Cell);
        n.set_row_index(aria_row(c.row));
        n.set_column_index(c.col as usize);
        n.set_label(c.address);
        if !c.text.is_empty() {
            n.set_value(c.text);
        }
        if let Some(f) = c.formula {
            n.set_description(format!("Formula {f}"));
        }
        n.set_selected(c.selected);
        n.set_bounds(bounds(c.bounds));
        if c.span.0 > 1 {
            n.set_row_span(c.span.0);
        }
        if c.span.1 > 1 {
            n.set_column_span(c.span.1);
        }
    });
}

/// Builds the grid subtree. `headers` yields `(column, name, bounds)` of the visible columns
/// (frozen ones included); `rows` lists the visible rows as `(row, header bounds)`; `fill_row`
/// publishes the cells of one row with [`cell`].
pub struct GridTree<'a> {
    pub grid: Id,
    pub label: &'a str,
    /// Rows of the sheet; the column-header row is added on top of this.
    pub row_count: u64,
    pub col_count: u64,
    pub active: Option<(u64, u32)>,
}

impl GridTree<'_> {
    /// Marks the grid node itself (created by the widget's own `widget_info`).
    pub fn open(&self, ctx: &Context) -> bool {
        ctx.accesskit_node_builder(self.grid, |n: &mut Node| {
            n.set_role(Role::Grid);
            n.set_label(self.label);
            n.set_row_count(aria_row(self.row_count));
            n.set_column_count(self.col_count as usize);
            if let Some((r, c)) = self.active {
                n.set_active_descendant(egui::accesskit::NodeId(cell_id(self.grid, r, c).value()));
            }
        })
        .is_some()
    }

    /// The row of column headers.
    pub fn column_headers<'b>(
        &self,
        ctx: &Context,
        cols: impl Iterator<Item = (u32, &'b str, egui::Rect)>,
    ) {
        let id = self.grid.with("col-headers");
        ctx.accesskit_node_builder(id, |n| {
            n.set_role(Role::Row);
            n.set_row_index(0);
            n.set_label("Column headers");
        });
        ctx.with_accessibility_parent(id, || {
            for (col, name, rect) in cols {
                ctx.accesskit_node_builder(self.grid.with(("col-header", col)), |n| {
                    n.set_role(Role::ColumnHeader);
                    n.set_column_index(col as usize);
                    n.set_label(name);
                    n.set_bounds(bounds(rect));
                });
            }
        });
    }

    /// One data row: its header, then whatever `cells` publishes.
    pub fn row(&self, ctx: &Context, row: u64, header: egui::Rect, cells: impl FnOnce()) {
        let id = row_id(self.grid, row);
        ctx.accesskit_node_builder(id, |n| {
            n.set_role(Role::Row);
            n.set_row_index(aria_row(row));
        });
        ctx.with_accessibility_parent(id, || {
            ctx.accesskit_node_builder(self.grid.with(("row-header", row)), |n| {
                n.set_role(Role::RowHeader);
                n.set_row_index(aria_row(row));
                n.set_label(format!("Row {}", row + 1));
                n.set_bounds(bounds(header));
            });
            cells();
        });
    }

    /// Runs `body` with the grid node as the parent of the nodes it creates.
    pub fn within(&self, ctx: &Context, body: impl FnOnce()) {
        ctx.with_accessibility_parent(self.grid, body);
    }
}
