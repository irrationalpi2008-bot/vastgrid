//! The custom painted, virtualized grid widget.
//!
//! No `ScrollArea` or table widget: scroll state is a `vg_grid::Viewport` (u64 row + f32
//! sub-row offset), cells come from `ViewportService::latest()` (never from the model), the
//! background and gridlines are one batched mesh, text is drawn only for visible cells with a
//! per-column clip rect and a galley cache keyed by text.
use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, CursorIcon, Event, FontId, Galley, Id, ImeEvent,
    Key, Mesh, Modifiers, PointerButton, Pos2, Rect, Response, Sense, Shape as EShape, Stroke,
    StrokeKind, Ui, Vec2,
};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;
use vg_core::{
    BorderStyle, Borders, CellFlags, CellRange, CellRef, CellWindow, CellXf, Col, DisplayCell,
    Shape, Underline, VAlign,
};
use vg_grid::{
    autofit_from_window, fill_target, handle_bounds, handle_hit, toggle_reference, Cursor,
    GridMetrics, Hit, NavKey, ScrollbarGeom, Selection, Viewport, ViewportService,
};

use crate::clock;
use crate::insert_delete::InsDelOp;
use crate::keymap::{editor_command, grid_command, Command, EditorCommand};

/// Whether shortcuts follow macOS conventions (Cmd for Ctrl, Control+; for the date, ...).
pub const MAC: bool = cfg!(target_os = "macos");

/// Whether the modifiers held now make `key` a shortcut of its own rather than Cut / Paste.
fn clipboard_chord(ui: &Ui, key: Key) -> bool {
    grid_command(key, ui.input(|i| i.modifiers), MAC).is_some()
}

/// How far the fill handle may poke past the data area before it is clipped.
const HANDLE_OVERHANG: f32 = 4.0;

/// Scrollbar thickness in points.
pub const SCROLLBAR_W: f32 = 14.0;
const MIN_THUMB: f32 = 28.0;
const CELL_PAD: f32 = 5.0;
/// Tallest an auto-fit row grows beyond the default height, in px.
const MAX_FIT_EXTRA: f32 = 400.0;
/// Most auto-fit row heights kept (the rows nearest the viewport).
const MAX_FIT_ROWS: usize = 20_000;
const RESIZE_GRIP: f32 = 4.0;
const MENU_BTN_W: f32 = 18.0;
/// Rows scrolled per mouse-wheel notch (Excel's default).
const WHEEL_ROWS_PER_LINE: f32 = 3.0;
/// Points scrolled horizontally per wheel notch.
const WHEEL_COL_PX: f32 = 48.0;
/// Columns beyond which frozen columns are not fetched together with the scrolled ones.
const FROZEN_FETCH_LIMIT: Col = 256;

/// What the grid asks the application to do (the document layer applies data changes).
#[derive(Clone, Debug, PartialEq)]
pub enum GridAction {
    SetCell {
        row: u64,
        col: Col,
        text: String,
    },
    /// Clear all these ranges as one step.
    Clear(Vec<CellRange>),
    Copy,
    Cut,
    Paste {
        row: u64,
        col: Col,
        text: String,
    },
    Sort {
        col: Col,
        descending: bool,
    },
    OpenFilter(Col),
    ClearFilter,
    Stats(Col),
    /// Ctrl+Arrow (`extend` = Shift held): the app runs the data-edge search off the UI thread.
    Jump {
        key: NavKey,
        extend: bool,
    },
    /// A shortcut the application handles (undo, fill, find, insert/delete, ...).
    Command(Command),
    /// Insert or delete rows/columns (header menu).
    InsDel(InsDelOp),
    /// A fill-handle drag finished: extend `source` to `target` (`copy`: Ctrl was held).
    FillSeries {
        source: CellRange,
        target: CellRange,
        copy: bool,
    },
    /// The fill handle was double-clicked: fill `source` down to the end of the adjacent data
    /// (the app searches for it off the UI thread).
    FillDown {
        source: CellRange,
    },
}

/// A fill-handle drag in progress.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FillDrag {
    /// The selection the drag started on.
    pub source: CellRange,
    /// What the drag covers now (`source` itself while the pointer is inside it).
    pub target: CellRange,
    /// Ctrl is held: copy instead of continuing the series.
    pub copy: bool,
}

/// Every range of a (possibly Ctrl+click multi-range) selection, primary range last.
pub fn selected_ranges(sel: &Selection) -> Vec<CellRange> {
    sel.ranges()
        .map(|(a, b)| {
            CellRange::new(
                CellRef {
                    row: a.row,
                    col: a.col,
                },
                CellRef {
                    row: b.row,
                    col: b.col,
                },
            )
        })
        .collect()
}

/// In-cell / formula-bar editor state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Editor {
    pub row: u64,
    pub col: Col,
    pub text: String,
    /// Place the cursor at the end on the next frame (editing started by typing / F2).
    pub(crate) place_cursor: bool,
    /// Focus the in-cell editor on the next frame.
    pub(crate) focus: bool,
    /// The cell's own edit text when editing started from it (F2, double-click, formula bar);
    /// committing it unchanged is a no-op. `None` when typing replaced the content.
    pub initial: Option<String>,
    /// The edit began by typing over the cell (Excel's Enter mode: arrows commit and move)
    /// rather than with F2, a double-click or the formula bar (Edit mode).
    pub typed: bool,
}

impl Editor {
    pub fn new(row: u64, col: Col, text: String) -> Self {
        Editor {
            row,
            col,
            text,
            place_cursor: true,
            focus: true,
            initial: None,
            typed: true,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
enum Drag {
    None,
    Cells,
    Rows,
    Cols,
    /// Dragging the fill handle (see `fill_drag`).
    Fill,
    Resize {
        col: Col,
        start_x: f32,
        start_w: f32,
    },
    VThumb {
        grab: f32,
    },
    HThumb {
        grab: f32,
    },
}

/// Colours of the grid for the current theme.
#[derive(Copy, Clone, Debug)]
pub struct Palette {
    pub bg: Color32,
    pub line: Color32,
    pub header_bg: Color32,
    pub header_line: Color32,
    pub header_text: Color32,
    pub header_sel_bg: Color32,
    pub header_sel_text: Color32,
    pub text: Color32,
    pub weak: Color32,
    pub error: Color32,
    pub accent: Color32,
    pub sel_fill: Color32,
    pub track: Color32,
    pub thumb: Color32,
    pub thumb_hot: Color32,
    pub dark: bool,
}

impl Palette {
    pub fn new(dark: bool) -> Self {
        if dark {
            let accent = Color32::from_rgb(0x4C, 0xC3, 0x8A);
            Palette {
                bg: Color32::from_rgb(0x1E, 0x1F, 0x22),
                line: Color32::from_rgb(0x33, 0x35, 0x39),
                header_bg: Color32::from_rgb(0x27, 0x29, 0x2D),
                header_line: Color32::from_rgb(0x3C, 0x3F, 0x44),
                header_text: Color32::from_rgb(0xB4, 0xB8, 0xBF),
                header_sel_bg: Color32::from_rgb(0x2B, 0x44, 0x37),
                header_sel_text: accent,
                text: Color32::from_rgb(0xE3, 0xE5, 0xE8),
                weak: Color32::from_rgb(0x7D, 0x82, 0x8A),
                error: Color32::from_rgb(0xFF, 0x7B, 0x72),
                accent,
                sel_fill: Color32::from_rgba_unmultiplied(0x4C, 0xC3, 0x8A, 40),
                track: Color32::from_rgb(0x23, 0x25, 0x28),
                thumb: Color32::from_rgb(0x4A, 0x4D, 0x53),
                thumb_hot: Color32::from_rgb(0x67, 0x6B, 0x73),
                dark,
            }
        } else {
            let accent = Color32::from_rgb(0x1A, 0x7F, 0x4B);
            Palette {
                bg: Color32::WHITE,
                line: Color32::from_rgb(0xE1, 0xE3, 0xE6),
                header_bg: Color32::from_rgb(0xF5, 0xF6, 0xF7),
                header_line: Color32::from_rgb(0xD2, 0xD5, 0xD9),
                header_text: Color32::from_rgb(0x4B, 0x50, 0x57),
                header_sel_bg: Color32::from_rgb(0xD9, 0xEE, 0xE1),
                header_sel_text: accent,
                text: Color32::from_rgb(0x1F, 0x23, 0x28),
                weak: Color32::from_rgb(0x8A, 0x90, 0x98),
                error: Color32::from_rgb(0xC0, 0x1C, 0x28),
                accent,
                sel_fill: Color32::from_rgba_unmultiplied(0x1A, 0x7F, 0x4B, 28),
                track: Color32::from_rgb(0xF3, 0xF4, 0xF5),
                thumb: Color32::from_rgb(0xC4, 0xC8, 0xCD),
                thumb_hot: Color32::from_rgb(0x9A, 0xA0, 0xA8),
                dark,
            }
        }
    }

    /// A model-supplied text colour, lightened on dark backgrounds so it stays readable.
    fn cell_color(&self, rgb: [u8; 3]) -> Color32 {
        let c = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
        if self.dark {
            lerp_color(c, Color32::WHITE, 0.35)
        } else {
            c
        }
    }
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

/// Galleys keyed by (text, font size), kept for two generations: a lookup takes the galley
/// from this frame's map, else moves it over from last frame's, else lays it out. At the end of
/// a frame last frame's map is cleared (keeping its capacity) and becomes the next frame's map,
/// so memory stays at about two screens of text and eviction costs at most one screen per frame
/// (no periodic bulk `retain` stalls while jumping through 100M rows).
#[derive(Default)]
struct GalleyCache {
    /// Colour emoji drawn over the galleys' empty emoji glyphs (see [`crate::emoji`]).
    emoji: crate::emoji::EmojiLayer,
    cur: HashMap<u64, Arc<Galley>>,
    old: HashMap<u64, Arc<Galley>>,
}

impl GalleyCache {
    fn key(text: &str, font: &FontId) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        font.size.to_bits().hash(&mut h);
        h.finish()
    }

    fn get(&mut self, ui: &Ui, text: &str, font: &FontId) -> Arc<Galley> {
        let key = Self::key(text, font);
        if let Some(g) = self.cur.get(&key) {
            if g.text() == text {
                return g.clone();
            }
        }
        if let Some(g) = self.old.remove(&key) {
            if g.text() == text {
                self.cur.insert(key, g.clone());
                return g;
            }
        }
        let g = ui.fonts(|f| f.layout_no_wrap(text.to_owned(), font.clone(), Color32::PLACEHOLDER));
        self.cur.insert(key, g.clone());
        g
    }

    /// A galley with the options of a formatted cell: italic, a wrap width, and the alignment
    /// of the wrapped rows (`0` left, `1` centre, `2` right).
    fn get_rich(
        &mut self,
        ui: &Ui,
        text: &str,
        font: &FontId,
        italic: bool,
        wrap: Option<(f32, u8)>,
    ) -> Arc<Galley> {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        font.size.to_bits().hash(&mut h);
        (font.family == egui::FontFamily::Monospace).hash(&mut h);
        italic.hash(&mut h);
        wrap.map(|(w, a)| (w.to_bits(), a)).hash(&mut h);
        1u8.hash(&mut h);
        let key = h.finish();
        if let Some(g) = self.cur.get(&key) {
            if g.text() == text {
                return g.clone();
            }
        }
        if let Some(g) = self.old.remove(&key) {
            if g.text() == text {
                self.cur.insert(key, g.clone());
                return g;
            }
        }
        let mut job = egui::text::LayoutJob::single_section(
            text.to_owned(),
            egui::TextFormat {
                font_id: font.clone(),
                color: Color32::PLACEHOLDER,
                italics: italic,
                ..Default::default()
            },
        );
        match wrap {
            Some((w, a)) => {
                job.wrap.max_width = w;
                job.halign = match a {
                    0 => egui::Align::LEFT,
                    1 => egui::Align::Center,
                    _ => egui::Align::RIGHT,
                };
            }
            None => job.wrap.max_width = f32::INFINITY,
        }
        let g = ui.fonts(|f| f.layout_job(job));
        self.cur.insert(key, g.clone());
        g
    }

    fn end_frame(&mut self) {
        std::mem::swap(&mut self.cur, &mut self.old);
        self.cur.clear();
    }

    fn clear(&mut self) {
        self.cur.clear();
        self.old.clear();
    }
}

/// 0 left, 1 centre, 2 right: from the cell's alignment flags (General aligns numbers right,
/// errors and booleans in the centre, text left).
fn align_of(f: CellFlags) -> u8 {
    if f.contains(CellFlags::LEFT) {
        0
    } else if f.contains(CellFlags::RIGHT) {
        2
    } else if f.contains(CellFlags::CENTER) || f.contains(CellFlags::ERROR) {
        1
    } else if f.contains(CellFlags::NUMBER) {
        2
    } else {
        0
    }
}

fn text_color(f: CellFlags, cell: &DisplayCell, pal: &Palette) -> Color32 {
    if f.contains(CellFlags::ERROR) {
        pal.error
    } else if let Some(c) = cell.color {
        pal.cell_color(c)
    } else if f.contains(CellFlags::PENDING) {
        pal.weak
    } else {
        pal.text
    }
}

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

/// Thickness in pixels of a border line.
fn border_px(s: BorderStyle) -> f32 {
    match s {
        BorderStyle::None => 0.0,
        BorderStyle::Medium => 2.0,
        BorderStyle::Thick | BorderStyle::Double => 3.0,
        _ => 1.0,
    }
}

/// Adds the borders of the cell rect `rc` to `mesh` (lines sit just inside the edges).
fn push_borders(mesh: &mut Mesh, rc: Rect, b: &Borders, auto: Color32, clip: Rect) {
    let edges = [(&b.left, 0u8), (&b.right, 1), (&b.top, 2), (&b.bottom, 3)];
    for (e, side) in edges {
        if e.is_none() {
            continue;
        }
        let w = border_px(e.style);
        let color = e.color.map_or(auto, rgb);
        let color = if e.style == BorderStyle::Hair {
            color.gamma_multiply(0.6)
        } else {
            color
        };
        // The line as a rect along the edge, `t` thick.
        let line = |off: f32, t: f32| -> Rect {
            match side {
                0 => Rect::from_min_size(pos2(rc.min.x + off, rc.min.y), vec2(t, rc.height())),
                1 => Rect::from_min_size(pos2(rc.max.x - off - t, rc.min.y), vec2(t, rc.height())),
                2 => Rect::from_min_size(pos2(rc.min.x, rc.min.y + off), vec2(rc.width(), t)),
                _ => Rect::from_min_size(pos2(rc.min.x, rc.max.y - off - t), vec2(rc.width(), t)),
            }
        };
        let mut add = |r: Rect| {
            let r = r.intersect(clip);
            if r.is_positive() {
                mesh.add_colored_rect(r, color);
            }
        };
        match e.style {
            BorderStyle::Double => {
                add(line(0.0, 1.0));
                add(line(2.0, 1.0));
            }
            BorderStyle::Dashed | BorderStyle::Dotted => {
                let (on, off) = if e.style == BorderStyle::Dashed {
                    (4.0_f32, 2.0_f32)
                } else {
                    (1.0_f32, 1.0_f32)
                };
                let full = line(0.0, w);
                let (len, horizontal) = if side < 2 {
                    (full.height(), false)
                } else {
                    (full.width(), true)
                };
                let mut at = 0.0;
                while at < len {
                    let n = on.min(len - at);
                    let seg = if horizontal {
                        Rect::from_min_size(
                            pos2(full.min.x + at, full.min.y),
                            vec2(n, full.height()),
                        )
                    } else {
                        Rect::from_min_size(
                            pos2(full.min.x, full.min.y + at),
                            vec2(full.width(), n),
                        )
                    };
                    add(seg);
                    at += on + off;
                }
            }
            _ => add(line(0.0, w)),
        }
    }
}

/// Lays out a formatted cell's text for a cell `width` px wide: the galley, whether it wraps
/// and the indent in px. `None` when there is nothing to draw. Shared by painting and by the
/// row auto-fit so both see the same text height.
#[allow(clippy::too_many_arguments)]
fn rich_layout(
    galleys: &mut GalleyCache,
    ui: &Ui,
    width: f32,
    text: &str,
    flags: CellFlags,
    xf: Option<&CellXf>,
    base: &FontId,
    align: u8,
) -> Option<(Arc<Galley>, bool, f32)> {
    let size_pt = xf.map_or(11.0, CellXf::size_pt);
    let mut font = FontId::new(base.size * size_pt / 11.0, base.family.clone());
    if let Some(n) = xf.and_then(|x| x.font_name.as_deref()) {
        let n = n.to_ascii_lowercase();
        if ["mono", "courier", "consolas", "menlo", "code"]
            .iter()
            .any(|k| n.contains(k))
        {
            font.family = egui::FontFamily::Monospace;
        }
    }
    let wrap = xf.is_some_and(|x| x.wrap);
    let indent = xf.map_or(0.0, |x| x.indent as f32 * 9.0);
    let avail = (width - 2.0 * CELL_PAD - indent).max(1.0);
    let text = if wrap {
        text
    } else {
        text.split('\n').next().unwrap_or_default()
    };
    if text.is_empty() {
        return None;
    }
    let italic = flags.contains(CellFlags::ITALIC);
    let g = galleys.get_rich(ui, text, &font, italic, wrap.then_some((avail, align)));
    Some((g, wrap, indent))
}

/// Draws the text of a cell with its format: font size and family, bold (drawn twice,
/// the bundled fonts have no bold face), italic, wrapping, vertical alignment, indent,
/// underline and strikethrough. `align`: 0 left, 1 centre, 2 right. `painter` is clipped to
/// the cell.
#[allow(clippy::too_many_arguments)]
fn paint_rich_text(
    galleys: &mut GalleyCache,
    ui: &Ui,
    painter: &egui::Painter,
    rect: Rect,
    text: &str,
    flags: CellFlags,
    xf: Option<&CellXf>,
    base: &FontId,
    color: Color32,
    align: u8,
    snap: &dyn Fn(f32) -> f32,
) {
    let Some((g, wrap, indent)) =
        rich_layout(galleys, ui, rect.width(), text, flags, xf, base, align)
    else {
        return;
    };
    let (w, h) = (g.size().x, g.size().y);
    let x = if wrap {
        rect.min.x + CELL_PAD + if align == 2 { 0.0 } else { indent }
    } else {
        match align {
            0 => rect.min.x + CELL_PAD + indent,
            1 => rect.center().x - w / 2.0,
            _ => rect.max.x - CELL_PAD - w,
        }
    };
    let valign = xf.map_or(VAlign::Bottom, |x| x.valign);
    let y = match valign {
        VAlign::Top => rect.min.y + 2.0,
        VAlign::Center => rect.center().y - h / 2.0,
        VAlign::Bottom if wrap => rect.max.y - 2.0 - h,
        VAlign::Bottom => rect.center().y - h / 2.0,
    };
    let pos = pos2(snap(x), snap(y));
    painter.galley(pos, g.clone(), color);
    if flags.contains(CellFlags::BOLD) {
        painter.galley(pos + vec2(0.7, 0.0), g.clone(), color);
    }
    galleys.emoji.paint(painter, &g, pos);
    let underline = xf.map_or(Underline::None, |x| x.underline);
    let strike = xf.is_some_and(|x| x.strike);
    if underline != Underline::None || strike {
        let stroke = Stroke::new(1.0_f32, color);
        for row in &g.rows {
            let rr = row.rect.translate(pos.to_vec2());
            if rr.width() <= 0.0 {
                continue;
            }
            if underline != Underline::None {
                let y = (rr.max.y - 1.5).round() + 0.5;
                painter.hline(rr.x_range(), y, stroke);
                if underline == Underline::Double {
                    painter.hline(rr.x_range(), y + 2.0, stroke);
                }
            }
            if strike {
                painter.hline(rr.x_range(), (rr.center().y + 1.0).round() + 0.5, stroke);
            }
        }
    }
}

/// Up to two screen rects of one range: its frozen-pane part and its scrolled part.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
struct PaneRects([Option<Rect>; 2]);

impl IntoIterator for PaneRects {
    type Item = Rect;
    type IntoIter = std::iter::Flatten<std::array::IntoIter<Option<Rect>, 2>>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter().flatten()
    }
}

/// What a header-style selection covers.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Whole {
    Cols,
    Rows,
    /// Select All: every column.
    All,
}

/// A column as laid out this frame.
#[derive(Copy, Clone, Debug)]
struct ColSeg {
    col: Col,
    left: f32,
    width: f32,
    clip: Rect,
}

/// The grid widget's persistent state.
pub struct GridView {
    pub vp: Viewport,
    pub metrics: GridMetrics,
    pub sel: Selection,
    pub editor: Option<Editor>,
    /// Sorted column and direction, for the header arrow.
    pub sort_mark: Option<(Col, bool)>,
    /// Column insert/delete history for moving custom widths (see `crate::col_widths`).
    pub col_log: crate::col_widths::ColWidthLog,
    /// Columns with an active filter, for the header funnel.
    pub filter_mark: bool,
    /// The document can fill series: the fill handle is drawn (set by the app every frame).
    pub fill_enabled: bool,
    fill_drag: Option<FillDrag>,
    drag: Drag,
    menu: Option<(Col, Pos2, bool)>,
    galleys: GalleyCache,
    headers: Vec<Option<String>>,
    /// Formula of the active cell for screen readers (set by the app).
    active_formula: Option<(Cursor, String)>,
    segs: Vec<ColSeg>,
    num_buf: String,
    last_shape: Shape,
    digit_w: f32,
    /// Row shown in the label next to the scrollbar thumb while dragging.
    pub drag_row_label: Option<u64>,
    font: FontId,
    header_font: FontId,
    /// Paint statistics of the last frame (cells drawn), for perf tests.
    pub cells_drawn: usize,
    /// Merged ranges in the last painted window (view coordinates).
    pub merges: Vec<CellRange>,
    /// The selection was made with a column or row header, Ctrl+Space, Shift+Space or Select
    /// All (and has not changed since): it means whole columns / rows, not just the data.
    whole: Option<(Whole, Selection)>,
    /// Auto-fit extra heights of rows (row -> px over the default), see `fit_rows`.
    fit: std::collections::BTreeMap<u64, f32>,
    /// The model epoch the measurements in `fit` belong to.
    fit_epoch: u64,
    /// Screen rect of the grid (header and gutter included, scrollbars excluded) last frame.
    pub grid_rect: Rect,
    /// Generation returned by the last `ViewportService::request`.
    pub last_gen: u64,
    autofit_pending: Option<Col>,
    /// F2 / double-click waiting for the cell's edit text from the viewport worker.
    pending_edit: Option<Cursor>,
    /// Ticket of the edit-text request made for `pending_edit`.
    pending_ticket: Option<u64>,
    /// Text typed while `pending_edit` waits; appended to the cell text once it arrives.
    pending_typed: String,
    /// Fractional mouse-wheel lines not yet scrolled.
    wheel_lines: f32,
    /// The grid ignores the keyboard this frame (a dialog has key priority).
    pub keys_blocked: bool,
    /// Rows and columns the sheet can be scrolled to past its data (the floating charts
    /// reach that far; set by the app every frame).
    pub extent: (u64, Col),
    /// The user moved the selection or started editing: a pending Ctrl+Arrow jump is stale.
    cancel_jump: bool,
    /// An IME composition (non-empty preedit) is in progress in the editor: Enter, Tab,
    /// arrows and Esc belong to the IME, not to the editor's commit / cancel shortcuts.
    ime_composing: bool,
}

impl Default for GridView {
    fn default() -> Self {
        Self::new()
    }
}

impl GridView {
    pub fn new() -> Self {
        GridView {
            vp: Viewport::default(),
            metrics: GridMetrics {
                row_h: 22.0,
                extras: Default::default(),
                header_h: 26.0,
                gutter_w: 64.0,
                col_w: Vec::new(),
                default_col_w: 104.0,
                frozen_cols: 0,
            },
            sel: Selection::default(),
            editor: None,
            sort_mark: None,
            col_log: Default::default(),
            filter_mark: false,
            fill_enabled: false,
            fill_drag: None,
            drag: Drag::None,
            menu: None,
            galleys: GalleyCache::default(),
            headers: Vec::new(),
            active_formula: None,
            segs: Vec::with_capacity(64),
            num_buf: String::with_capacity(32),
            last_shape: Shape::default(),
            digit_w: 7.5,
            drag_row_label: None,
            font: FontId::proportional(13.0),
            header_font: FontId::proportional(12.5),
            cells_drawn: 0,
            merges: Vec::new(),
            whole: None,
            fit: Default::default(),
            fit_epoch: 0,
            grid_rect: Rect::NOTHING,
            last_gen: 0,
            autofit_pending: None,
            pending_edit: None,
            pending_ticket: None,
            pending_typed: String::new(),
            wheel_lines: 0.0,
            keys_blocked: false,
            extent: (0, 0),
            cancel_jump: false,
            ime_composing: false,
        }
    }

    /// Forget per-document state (new file opened).
    pub fn reset(&mut self) {
        let fresh = GridView::new();
        *self = GridView {
            digit_w: self.digit_w,
            ..fresh
        };
    }

    /// Drops cached header names (the model's headers changed).
    pub fn clear_header_cache(&mut self) {
        self.headers.clear();
        self.galleys.clear();
    }

    /// The id of the grid widget (for focus).
    pub fn id() -> Id {
        Id::new("vastgrid-grid")
    }

    /// The id of the in-cell editor's text field.
    pub fn editor_id() -> Id {
        Id::new("vastgrid-cell-editor")
    }

    /// The id of the formula bar's text field.
    pub fn formula_bar_id() -> Id {
        Id::new("vastgrid-formula-bar")
    }

    /// True once after the user moved the selection, clicked a cell or started editing, so the
    /// app cancels a pending Ctrl+Arrow jump.
    pub fn take_cancel_jump(&mut self) -> bool {
        std::mem::take(&mut self.cancel_jump)
    }

    /// Scrolls the `active` corner of the selection into view (the end keyboard moves follow).
    pub fn reveal_corner(&mut self, shape: Shape) {
        let c = self.sel.active;
        self.vp.ensure_visible(&self.metrics, shape, c.row, c.col);
    }

    /// Scrolls the active cell into view.
    pub fn reveal_active(&mut self, shape: Shape) {
        let c = self.sel.active_cell();
        self.vp.ensure_visible(&self.metrics, shape, c.row, c.col);
    }

    fn header_name<'a>(
        headers: &'a mut Vec<Option<String>>,
        svc: &ViewportService,
        col: Col,
    ) -> &'a str {
        let i = col as usize;
        if headers.len() <= i {
            headers.resize(i + 1, None);
        }
        headers[i].get_or_insert_with(|| svc.model().col_header(col))
    }

    /// Selects the cell and scrolls it into view (a pending Ctrl+Arrow jump is dropped).
    pub fn go_to(&mut self, row: u64, col: Col, shape: Shape) {
        self.cancel_jump = true;
        self.sel = Selection::cell(
            row.min(shape.rows.saturating_sub(1)),
            col.min(shape.cols.saturating_sub(1)),
        );
        self.vp.ensure_visible(
            &self.metrics,
            shape,
            self.sel.active.row,
            self.sel.active.col,
        );
    }

    /// Starts editing the active cell with typed `text` that replaces its content.
    pub fn begin_edit(&mut self, text: String, focus_cell: bool) {
        let at = self.sel.active_cell();
        let mut ed = Editor::new(at.row, at.col, text);
        ed.focus = focus_cell;
        self.cancel_jump = true;
        self.editor = Some(ed);
        self.pending_edit = None;
        self.pending_ticket = None;
        self.pending_typed.clear();
    }

    /// Starts editing the active cell from its current edit text (formula bar click); an
    /// unchanged commit then leaves the cell alone.
    pub fn edit_existing(&mut self, text: String, focus_cell: bool) {
        self.begin_edit(text.clone(), focus_cell);
        if let Some(ed) = &mut self.editor {
            ed.initial = Some(text);
            ed.typed = false;
        }
    }

    /// Starts editing the active cell once the viewport worker has its edit text (F2,
    /// double-click). The UI thread never asks the model directly.
    pub fn request_edit(&mut self) {
        self.editor = None;
        self.cancel_jump = true;
        self.pending_edit = Some(self.sel.active_cell());
        self.pending_ticket = None;
        self.pending_typed.clear();
    }

    /// An F2 / double-click edit is waiting for the cell's text.
    pub fn edit_pending(&self) -> bool {
        self.pending_edit.is_some()
    }

    fn resolve_pending_edit(&mut self, svc: &ViewportService) {
        let Some(at) = self.pending_edit else {
            return;
        };
        if self.sel.active_cell() != at {
            self.cancel_edit();
            return;
        }
        let ticket = *self
            .pending_ticket
            .get_or_insert_with(|| svc.request_edit_text(at.row, at.col));
        if let Some(t) = svc.edit_text(at.row, at.col, ticket) {
            let typed = std::mem::take(&mut self.pending_typed);
            self.edit_existing(t.to_string(), true);
            if let Some(ed) = &mut self.editor {
                // Keys typed before the text arrived extend it, as F2 does in Excel.
                ed.text.push_str(&typed);
            }
        }
    }

    /// Commits the editor, emitting `SetCell` unless the text is unchanged, then advances by
    /// (`drow`, `dcol`) like Enter / Tab: inside a multi-cell selection the active cell walks
    /// within it, otherwise it moves and the selection collapses.
    pub fn commit_edit(
        &mut self,
        drow: i64,
        dcol: i64,
        shape: Shape,
        actions: &mut Vec<GridAction>,
    ) {
        if let Some(ed) = self.editor.take() {
            self.ime_composing = false;
            if ed.initial.as_deref() != Some(ed.text.as_str()) {
                actions.push(GridAction::SetCell {
                    row: ed.row,
                    col: ed.col,
                    text: ed.text,
                });
            }
            if (drow, dcol) != (0, 0) && shape.rows > 0 && shape.cols > 0 {
                self.sel.advance(drow, dcol, shape);
                self.reveal_active(shape);
            }
        }
    }

    /// Drops the editor without applying it (Esc, or the rows under it moved).
    pub fn cancel_edit(&mut self) {
        self.ime_composing = false;
        self.editor = None;
        self.pending_edit = None;
        self.pending_ticket = None;
        self.pending_typed.clear();
    }

    fn move_active(&mut self, drow: i64, dcol: i64, shape: Shape) {
        if shape.rows == 0 || shape.cols == 0 {
            return;
        }
        let a = self.sel.active_cell();
        let r = (a.row as i128 + drow as i128).clamp(0, shape.rows as i128 - 1) as u64;
        let c = (a.col as i64 + dcol).clamp(0, shape.cols as i64 - 1) as Col;
        self.go_to(r, c, shape);
    }

    /// Draws the grid in `rect` and handles its input. Ctrl+Arrow jumps are emitted as
    /// [`GridAction::Jump`]; edit texts come from the viewport worker.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        svc: &ViewportService,
        pal: &Palette,
        actions: &mut Vec<GridAction>,
    ) -> Response {
        let shape = svc.model().shape();
        if let Some(c) = self.autofit_pending.take() {
            self.autofit(svc, c);
        }
        if self.digit_w <= 0.0 || self.last_shape.rows == 0 {
            self.digit_w = ui.fonts(|f| f.glyph_width(&self.font, '0')).max(4.0);
        }
        self.metrics.gutter_w =
            GridMetrics::gutter_for_rows(shape.rows.max(1000), self.digit_w).max(52.0);
        if shape != self.last_shape {
            self.sel.clamp(shape);
            self.last_shape = shape;
        }

        let grid_rect = Rect::from_min_max(
            rect.min,
            pos2(rect.max.x - SCROLLBAR_W, rect.max.y - SCROLLBAR_W),
        );
        self.grid_rect = grid_rect;
        self.vp.size_px = (grid_rect.width().max(0.0), grid_rect.height().max(0.0));
        // Scrolling reaches past the data as far as the charts do.
        let scroll = Shape {
            rows: shape.rows.max(self.extent.0),
            cols: shape.cols.max(self.extent.1),
            ..shape
        };
        self.vp.clamp(&self.metrics, scroll);

        let id = Self::id();
        let response = ui.interact(grid_rect, id, Sense::click_and_drag());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Other, true, "Spreadsheet grid")
        });
        if response.has_focus() {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                )
            });
        }

        self.handle_scroll_input(ui, grid_rect, scroll);
        self.handle_pointer(ui, grid_rect, &response, svc, shape, actions);
        let vbar = Rect::from_min_max(
            pos2(grid_rect.max.x, rect.min.y + self.metrics.header_h),
            pos2(rect.max.x, grid_rect.max.y),
        );
        let hbar = Rect::from_min_max(
            pos2(rect.min.x + self.metrics.gutter_w, grid_rect.max.y),
            pos2(grid_rect.max.x, rect.max.y),
        );
        self.scrollbars(ui, vbar, hbar, svc, scroll, pal);
        if response.has_focus() && self.editor.is_none() && !self.keys_blocked {
            self.handle_keys(ui, shape, actions);
        }
        self.resolve_pending_edit(svc);

        // Ask for the visible block (plus frozen columns) and draw whatever is ready.
        let rows = self.vp.visible_rows(&self.metrics, shape);
        let cols = self.vp.visible_cols(&self.metrics, shape);
        let req_cols = if self.metrics.frozen_cols > 0 && cols.end <= FROZEN_FETCH_LIMIT {
            0..cols.end.max(self.metrics.frozen_cols.min(shape.cols))
        } else {
            cols.clone()
        };
        self.last_gen = svc.request(rows.clone(), req_cols);
        let win = svc.latest();

        self.layout_cols(grid_rect, shape);
        self.paint(ui, grid_rect, &win, svc, shape, rows.clone(), pal);
        self.publish_accessibility(ui, grid_rect, &win, svc, shape, rows.clone());
        if self.fit_rows(ui, &win, rows, win.epoch) {
            ui.ctx().request_repaint();
        }
        self.paint_corner_and_bars(ui, rect, grid_rect, pal);
        self.show_editor(ui, grid_rect, shape, actions);
        self.show_header_menu(ui, actions);
        self.galleys.end_frame();
        response
    }

    /// Tells the app the formula of the active cell (announced by screen readers). Only
    /// reallocates when the text changes.
    pub fn set_active_formula(&mut self, cell: Cursor, text: &str) {
        match &mut self.active_formula {
            Some((c, t)) if *c == cell => {
                if t != text {
                    t.clear();
                    t.push_str(text);
                }
            }
            slot => *slot = Some((cell, text.to_owned())),
        }
    }

    /// Publishes the visible cells to AccessKit: O(visible rows x columns), and only while a
    /// screen reader is connected (see [`crate::a11y`]).
    fn publish_accessibility(
        &mut self,
        ui: &Ui,
        grid_rect: Rect,
        win: &CellWindow,
        svc: &ViewportService,
        shape: Shape,
        rows: Range<u64>,
    ) {
        let ctx = ui.ctx();
        let act = self.sel.active_cell();
        let segs: Vec<ColSeg> = self.segs.clone();
        // A merge is published as one cell at its anchor. When the anchor is scrolled off (above
        // or to the left) the cell is published at the first visible position of the merge instead,
        // so the merge stays reachable; its row/column index and address still name the anchor.
        let anchor_visible = |mg: &vg_core::MergedDisplay| {
            rows.contains(&mg.range.r0) && segs.iter().any(|s| s.col == mg.range.c0)
        };
        let first_visible_col = |mg: &vg_core::MergedDisplay| {
            segs.iter()
                .map(|s| s.col)
                .find(|c| (mg.range.c0..=mg.range.c1).contains(c))
        };
        let merge_shown = |mg: &vg_core::MergedDisplay| {
            let rows_in = mg.range.r0.max(rows.start)
                <= mg.range.r1.min(rows.end.saturating_sub(1))
                && !rows.is_empty();
            rows_in && first_visible_col(mg).is_some()
        };
        let act_visible = shape.rows > 0
            && ((rows.contains(&act.row) && segs.iter().any(|s| s.col == act.col))
                || win
                    .merges
                    .iter()
                    .any(|mg| (mg.range.r0, mg.range.c0) == (act.row, act.col) && merge_shown(mg)));
        let tree = crate::a11y::GridTree {
            grid: Self::id(),
            label: "Spreadsheet grid",
            row_count: shape.rows,
            col_count: shape.cols as u64,
            active: act_visible.then_some((act.row, act.col)),
        };
        if !tree.open(ctx) {
            return;
        }
        let m = &self.metrics;
        let header_h = m.header_h;
        let gutter_w = m.gutter_w;
        let top = grid_rect.min.y;
        // Fill the header-name cache first so the names can be borrowed while publishing.
        for s in &segs {
            Self::header_name(&mut self.headers, svc, s.col);
        }
        let headers = &self.headers;
        tree.within(ctx, || {
            tree.column_headers(
                ctx,
                segs.iter().map(|s| {
                    let name = headers
                        .get(s.col as usize)
                        .and_then(|h| h.as_deref())
                        .unwrap_or("");
                    let r = Rect::from_min_size(pos2(s.left, top), vec2(s.width, header_h));
                    (s.col, name, r.intersect(grid_rect))
                }),
            );
            let formula = self
                .active_formula
                .as_ref()
                .filter(|(c, t)| *c == act && t.starts_with('='))
                .map(|(_, t)| t.as_str());
            let mut addr = String::new();
            for r in rows.clone() {
                let y = grid_rect.min.y + self.vp.row_top(m, r);
                let h = m.row_height(r);
                let hdr = Rect::from_min_size(pos2(grid_rect.min.x, y), vec2(gutter_w, h));
                tree.row(ctx, r, hdr.intersect(grid_rect), || {
                    for s in &segs {
                        // (row, col, text, span) of the cell to publish for this position.
                        let (cr, cc, text, span) = match win.merge_at(r, s.col) {
                            Some(mg) => {
                                let first_pos = if anchor_visible(mg) {
                                    (r, s.col) == (mg.range.r0, mg.range.c0)
                                } else {
                                    r == mg.range.r0.max(rows.start)
                                        && Some(s.col) == first_visible_col(mg)
                                };
                                if !first_pos {
                                    continue; // covered by a merge published elsewhere
                                }
                                (
                                    mg.range.r0,
                                    mg.range.c0,
                                    mg.text.as_str(),
                                    (
                                        (mg.range.r1 - mg.range.r0 + 1) as usize,
                                        (mg.range.c1 - mg.range.c0 + 1) as usize,
                                    ),
                                )
                            }
                            None => (r, s.col, win.get(r, s.col).map_or("", |(t, _)| t), (1, 1)),
                        };
                        addr.clear();
                        crate::a11y::write_a1(&mut addr, cr, cc);
                        let rect = Rect::from_min_size(pos2(s.left, y), vec2(s.width, h));
                        crate::a11y::cell(
                            ctx,
                            tree.grid,
                            &crate::a11y::CellInfo {
                                row: cr,
                                col: cc,
                                address: &addr,
                                text,
                                formula: (cr == act.row && cc == act.col)
                                    .then_some(formula)
                                    .flatten(),
                                selected: self.sel.contains(cr, cc),
                                bounds: rect.intersect(s.clip.intersect(grid_rect)),
                                span,
                            },
                        );
                    }
                });
            }
        });
    }

    fn handle_scroll_input(&mut self, ui: &Ui, grid_rect: Rect, shape: Shape) {
        let hovered = ui.rect_contains_pointer(grid_rect.expand2(vec2(SCROLLBAR_W, SCROLLBAR_W)));
        if !hovered {
            return;
        }
        // Raw wheel events rather than egui's smoothed delta: a mouse wheel notch (`Line`)
        // moves whole rows like Excel, trackpads (`Point`) scroll by pixels.
        let (mut points, mut lines, mut pages) = (Vec2::ZERO, Vec2::ZERO, Vec2::ZERO);
        ui.input(|i| {
            for ev in &i.events {
                if let Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                } = ev
                {
                    if modifiers.command {
                        continue; // zoom
                    }
                    let d = if modifiers.shift && delta.x == 0.0 {
                        vec2(delta.y, 0.0)
                    } else {
                        *delta
                    };
                    match unit {
                        egui::MouseWheelUnit::Point => points += d,
                        egui::MouseWheelUnit::Line => lines += d,
                        egui::MouseWheelUnit::Page => pages += d,
                    }
                }
            }
        });
        let m = &self.metrics;
        let page_h = self.vp.page_rows(m) as f32 * m.row_h;
        let dx = -points.x - lines.x * WHEEL_COL_PX - pages.x * self.vp.size_px.0 * 0.8;
        let dy = -points.y - pages.y * page_h;
        if dx != 0.0 || dy != 0.0 {
            self.vp.scroll_by(dx, dy, &self.metrics, shape);
        }
        if lines.y != 0.0 {
            self.wheel_lines += -lines.y * WHEEL_ROWS_PER_LINE;
            let whole = self.wheel_lines.trunc();
            self.wheel_lines -= whole;
            if whole != 0.0 {
                let target = (self.vp.first_row as i128 + whole as i128).max(0) as u64;
                self.vp.jump_to_row(&self.metrics, shape, target);
            }
        }
    }

    /// The fill drag in progress, for the app's tooltip.
    pub fn fill_drag(&self) -> Option<FillDrag> {
        self.fill_drag
    }

    /// Screen position of the selection's bottom-right corner, where the fill handle sits;
    /// `None` when there is no handle: filling is off, a cell is being edited, the selection
    /// has several ranges or covers the whole table, or the corner is scrolled out of view.
    fn fill_corner(&self, grid_rect: Rect, shape: Shape) -> Option<(f32, f32)> {
        if !self.fill_enabled
            || self.editor.is_some()
            || !self.sel.extra.is_empty()
            || shape.rows == 0
            || shape.cols == 0
        {
            return None;
        }
        let (a, b) = self.sel.bounds();
        let full_rows = a.col == 0 && b.col + 1 >= shape.cols;
        let full_cols = a.row == 0 && b.row + 1 >= shape.rows;
        if full_rows && full_cols {
            return None; // the whole table: nothing to extend into
        }
        let m = &self.metrics;
        let x = grid_rect.min.x + self.vp.col_left(m, b.col) + m.col_width(b.col);
        let y = grid_rect.min.y + self.vp.row_top(m, b.row) + m.row_height(b.row);
        let data_min = grid_rect.min + vec2(m.gutter_w, m.header_h);
        let frozen_right = data_min.x + m.frozen_width();
        let hidden_under_frozen = b.col >= m.frozen_cols && x <= frozen_right;
        (x <= grid_rect.max.x && y <= grid_rect.max.y && x > data_min.x && y > data_min.y)
            .then_some((x, y))
            .filter(|_| !hidden_under_frozen)
    }

    fn local(grid_rect: Rect, p: Pos2) -> (f32, f32) {
        (p.x - grid_rect.min.x, p.y - grid_rect.min.y)
    }

    fn handle_pointer(
        &mut self,
        ui: &Ui,
        grid_rect: Rect,
        response: &Response,
        svc: &ViewportService,
        shape: Shape,
        actions: &mut Vec<GridAction>,
    ) {
        let (pressed, down, released, double, primary_click, secondary, pos, mods) =
            ui.input(|i| {
                (
                    i.pointer.primary_pressed(),
                    i.pointer.primary_down(),
                    i.pointer.primary_released(),
                    i.pointer.button_double_clicked(PointerButton::Primary),
                    i.pointer.button_clicked(PointerButton::Primary),
                    i.pointer.button_clicked(PointerButton::Secondary),
                    i.pointer.interact_pos(),
                    i.modifiers,
                )
            });
        let Some(pos) = pos else {
            return;
        };
        // The pointer's state says nothing about whose press it is. Only one egui gave to the
        // grid counts: not one on a chart, a window or a menu over the cells. (A press and
        // release within a frame is a click at once.)
        let pressed = pressed && (response.is_pointer_button_down_on() || response.clicked());
        let double = double && response.double_clicked();
        let primary_click = primary_click && response.clicked();
        let secondary = secondary && response.secondary_clicked();
        let (x, y) = Self::local(grid_rect, pos);
        let inside = grid_rect.contains(pos);
        let m = &self.metrics;
        let in_header = inside && y < m.header_h;
        let edge_col = if in_header && x > m.gutter_w {
            self.vp.col_edge_at(m, shape, x, RESIZE_GRIP)
        } else {
            None
        };
        let hovered = response.hovered();
        if hovered && self.drag == Drag::None && edge_col.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeColumn);
        }
        if matches!(self.drag, Drag::Resize { .. }) {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeColumn);
        }
        let on_handle = inside
            && self.drag == Drag::None
            && self
                .fill_corner(grid_rect, shape)
                .is_some_and(|c| handle_hit(c, (pos.x, pos.y)));
        if on_handle && hovered || self.drag == Drag::Fill {
            ui.ctx().set_cursor_icon(CursorIcon::Crosshair);
        }

        // Menus open on click (release), so the click does not immediately close them again.
        if in_header && (secondary || primary_click) {
            if let Hit::ColHeader(c) = self.vp.hit_zone(m, shape, x, y) {
                let right = self.vp.col_left(m, c) + m.col_width(c);
                let on_button = x >= right - MENU_BTN_W && x < right - RESIZE_GRIP;
                if secondary || on_button {
                    self.menu = Some((c, pos, true));
                    return;
                }
            }
        }

        if double && inside {
            self.fill_drag = None;
            if on_handle {
                // Fill down to the end of the adjacent data. The scan could mean walking
                // millions of rows, so the app runs it off the UI thread.
                self.drag = Drag::None;
                actions.push(GridAction::FillDown {
                    source: self.sel.range(),
                });
                return;
            }
            if let Some(c) = edge_col {
                self.autofit(svc, c);
                self.drag = Drag::None;
                return;
            }
            if let Hit::Cell(r, c) = self.vp.hit_zone(&self.metrics, shape, x, y) {
                self.sel = Selection::cell(r, c);
                self.request_edit();
                self.drag = Drag::None;
                return;
            }
        }

        if pressed && inside {
            response.request_focus();
            self.cancel_jump = true;
            if on_handle {
                let source = self.sel.range();
                self.fill_drag = Some(FillDrag {
                    source,
                    target: source,
                    copy: mods.ctrl,
                });
                self.drag = Drag::Fill;
                return;
            }
            if let Some(c) = edge_col {
                self.drag = Drag::Resize {
                    col: c,
                    start_x: pos.x,
                    start_w: self.metrics.col_width(c),
                };
                return;
            }
            let add = mods.command;
            let extend = mods.shift;
            let hit = self.vp.hit_zone(&self.metrics, shape, x, y);
            if self.editor.is_some() && hit != Hit::Outside {
                // Clicking away keeps the typed value, like Excel (also on headers and the
                // corner, before the selection changes under the editor).
                self.commit_edit(0, 0, shape, actions);
            }
            match hit {
                Hit::Cell(r, c) => {
                    self.sel.click(r, c, extend, add && !extend);
                    self.drag = Drag::Cells;
                }
                Hit::ColHeader(c) => {
                    let left = self.vp.col_left(&self.metrics, c);
                    let right = left + self.metrics.col_width(c);
                    if x >= right - MENU_BTN_W && x < right - RESIZE_GRIP {
                        return; // the menu button opens on click, see above
                    }
                    let c0 = if extend { self.sel.anchor.col } else { c };
                    self.sel.select_cols(c0.min(c), c0.max(c), shape);
                    self.sel.anchor.col = c0;
                    self.sel.active.col = c;
                    self.drag = Drag::Cols;
                    self.mark_whole(Whole::Cols);
                }
                Hit::RowHeader(r) => {
                    let r0 = if extend { self.sel.anchor.row } else { r };
                    self.sel.select_rows(r0, r, shape);
                    self.drag = Drag::Rows;
                    self.mark_whole(Whole::Rows);
                }
                Hit::Corner => {
                    self.sel.select_all(shape);
                    self.mark_whole(Whole::All);
                }
                Hit::Outside => {}
            }
        } else if down {
            match self.drag {
                Drag::Resize {
                    col,
                    start_x,
                    start_w,
                } => {
                    self.metrics.set_col_width(col, start_w + (pos.x - start_x));
                }
                Drag::Cells | Drag::Rows | Drag::Cols | Drag::Fill => {
                    // Auto-scroll when dragging past the data area.
                    let data = Rect::from_min_max(
                        grid_rect.min + vec2(self.metrics.gutter_w, self.metrics.header_h),
                        grid_rect.max,
                    );
                    let mut dy = 0.0;
                    let mut dx = 0.0;
                    if pos.y > data.max.y {
                        dy = (pos.y - data.max.y).min(200.0);
                    } else if pos.y < data.min.y && self.drag != Drag::Cols {
                        dy = -(data.min.y - pos.y).min(200.0);
                    }
                    if pos.x > data.max.x {
                        dx = (pos.x - data.max.x).min(200.0);
                    } else if pos.x < data.min.x && self.drag != Drag::Rows {
                        dx = -(data.min.x - pos.x).min(200.0);
                    }
                    if dx != 0.0 || dy != 0.0 {
                        self.vp.scroll_by(dx * 0.5, dy * 0.5, &self.metrics, shape);
                        ui.ctx().request_repaint();
                    }
                    // Not `clamp`: the grid can be narrower than the gutter (min > max).
                    let cx = x
                        .min(grid_rect.width() - 1.0)
                        .max(self.metrics.gutter_w + 1.0);
                    let cy = y
                        .min(grid_rect.height() - 1.0)
                        .max(self.metrics.header_h + 1.0);
                    if let Some((r, c)) = self.vp.hit_test(&self.metrics, cx, cy) {
                        let r = r.min(shape.rows.saturating_sub(1));
                        let c = c.min(shape.cols.saturating_sub(1));
                        match self.drag {
                            Drag::Cells => self.sel.click(r, c, true, false),
                            Drag::Fill => {
                                if let Some(f) = &mut self.fill_drag {
                                    f.target = fill_target(f.source, (r, c), shape);
                                    f.copy = mods.ctrl;
                                }
                            }
                            Drag::Rows => {
                                let r0 = self.sel.anchor.row;
                                self.sel.select_rows(r0, r, shape);
                                self.mark_whole(Whole::Rows);
                            }
                            _ => {
                                let c0 = self.sel.anchor.col;
                                self.sel.select_cols(c0.min(c), c0.max(c), shape);
                                self.sel.anchor.col = c0;
                                self.sel.active.col = c;
                                self.mark_whole(Whole::Cols);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if (released || !down) && !matches!(self.drag, Drag::VThumb { .. } | Drag::HThumb { .. }) {
            if self.drag == Drag::Fill {
                if let Some(f) = self.fill_drag.take() {
                    if f.target != f.source && released {
                        // Excel selects what it filled.
                        self.sel = Selection::cell(f.target.r0, f.target.c0);
                        self.sel.click(f.target.r1, f.target.c1, true, false);
                        actions.push(GridAction::FillSeries {
                            source: f.source,
                            target: f.target,
                            copy: f.copy,
                        });
                    }
                }
            }
            self.fill_drag = None;
            self.drag = Drag::None;
        }
    }

    fn handle_keys(&mut self, ui: &Ui, shape: Shape, actions: &mut Vec<GridAction>) {
        let n = ui.input(|i| i.events.len());
        if n == 0 || shape.rows == 0 || shape.cols == 0 {
            return;
        }
        let page = self.vp.page_rows(&self.metrics);
        // An editor opened by typing this frame receives the rest of the frame's input: the
        // TextEdit only takes over from the next frame.
        let mut typing = false;
        // Shift+Space / Ctrl+Space also arrive as a " " text event that must not start an edit
        // (a plain Space is no command: its " " starts editing like any typed character).
        let mut skip_space = false;
        for idx in 0..n {
            // Clone one event at a time (key events own no heap data).
            let Some(ev) = ui.input(|i| i.events.get(idx).cloned()) else {
                break;
            };
            if typing {
                self.typed_event(ev, shape, actions, &mut typing);
                continue;
            }
            if self.pending_edit.is_some() {
                // F2 is waiting for the cell text: buffer typing, Esc cancels.
                match ev {
                    Event::Text(t) | Event::Paste(t) => self.pending_typed.push_str(&t),
                    Event::Key {
                        key: Key::Escape,
                        pressed: true,
                        ..
                    } => self.cancel_edit(),
                    _ => {}
                }
                continue;
            }
            match ev {
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    skip_space = key == Key::Space && grid_command(key, modifiers, MAC).is_some();
                    self.key(key, modifiers, shape, page, actions);
                    // Backspace / Ctrl+; opened an editor: the rest of the frame types into it.
                    typing = self.editor.is_some();
                }
                Event::Text(t) | Event::Ime(ImeEvent::Commit(t)) => {
                    if std::mem::take(&mut skip_space) && t == " " {
                        continue;
                    }
                    if !t.is_empty() && !t.chars().all(char::is_control) {
                        self.begin_edit(t, true);
                        typing = true;
                    }
                }
                Event::Copy => actions.push(GridAction::Copy),
                // egui-winit reports every Ctrl/Cmd chord with X or V as Cut or Paste and drops
                // the key press, so chords with extra modifiers (Strikethrough's Cmd+Shift+X on
                // macOS, Paste Special) have to be recognised here.
                Event::Cut if clipboard_chord(ui, Key::X) => {
                    let mods = ui.input(|i| i.modifiers);
                    self.key(Key::X, mods, shape, page, actions);
                }
                Event::Paste(_) if clipboard_chord(ui, Key::V) => {
                    let mods = ui.input(|i| i.modifiers);
                    self.key(Key::V, mods, shape, page, actions);
                }
                Event::Cut => actions.push(GridAction::Cut),
                Event::Paste(text) => {
                    let (a, _) = self.sel.bounds();
                    actions.push(GridAction::Paste {
                        row: a.row,
                        col: a.col,
                        text,
                    });
                }
                _ => {}
            }
        }
    }

    /// Input that arrives in the same frame after typing opened the editor.
    fn typed_event(
        &mut self,
        ev: Event,
        shape: Shape,
        actions: &mut Vec<GridAction>,
        typing: &mut bool,
    ) {
        let Some(ed) = &mut self.editor else {
            *typing = false;
            return;
        };
        match ev {
            Event::Text(t) | Event::Paste(t) | Event::Ime(ImeEvent::Commit(t)) => {
                ed.text.push_str(&t)
            }
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                if key == Key::Backspace && modifiers.is_none() {
                    ed.text.pop();
                    return;
                }
                let Some(cmd) = editor_command(key, modifiers, MAC, ed.typed) else {
                    return;
                };
                let end = ed.text.chars().count();
                match cmd {
                    EditorCommand::Newline => ed.text.push('\n'),
                    EditorCommand::InsertDate => ed.text.push_str(&clock::date_text(clock::now())),
                    EditorCommand::InsertTime => ed.text.push_str(&clock::time_text(clock::now())),
                    EditorCommand::ToggleReference => {
                        if let Some((t, _)) = toggle_reference(&ed.text, end) {
                            ed.text = t;
                        }
                    }
                    EditorCommand::Cancel | EditorCommand::Commit { .. } => {
                        self.finish_edit(cmd, key, shape, actions);
                        *typing = false;
                    }
                }
            }
            _ => {}
        }
    }

    /// Ends the edit for an editor `Commit` (pressed with `key`) or `Cancel`.
    fn finish_edit(
        &mut self,
        cmd: EditorCommand,
        key: Key,
        shape: Shape,
        actions: &mut Vec<GridAction>,
    ) {
        match cmd {
            EditorCommand::Cancel => self.cancel_edit(),
            EditorCommand::Commit { drow, dcol } => {
                if matches!(key, Key::Enter | Key::Tab) {
                    self.commit_edit(drow as i64, dcol as i64, shape, actions);
                } else {
                    // Arrows in Enter mode commit, collapse the selection and move.
                    self.commit_edit(0, 0, shape, actions);
                    self.move_active(drow as i64, dcol as i64, shape);
                }
            }
            _ => {}
        }
    }

    /// Editor shortcuts for the text field `id` (the in-cell editor or the formula bar):
    /// Enter/Tab (and arrows in Enter mode) commit, Esc cancels, Alt+Enter inserts a newline,
    /// F4 toggles `$` anchoring of the reference at the caret, Ctrl+; / Ctrl+Shift+; insert the
    /// date / time. Their key events are consumed here, so call this before showing the field.
    /// Moves keyboard focus back to the grid when the edit ends.
    pub fn editor_keys(
        &mut self,
        ctx: &egui::Context,
        id: Id,
        shape: Shape,
        actions: &mut Vec<GridAction>,
    ) {
        let Some(typed) = self.editor.as_ref().map(|e| e.typed) else {
            return;
        };
        let relevant = ctx.input(|i| {
            i.events
                .iter()
                .any(|e| matches!(e, Event::Key { pressed: true, .. } | Event::Ime(_)))
        });
        if !relevant {
            return;
        }
        let mut composing = self.ime_composing;
        let cmds: Vec<(EditorCommand, Key)> = ctx.input_mut(|i| {
            let mut out = Vec::new();
            i.events.retain(|e| match e {
                Event::Ime(ImeEvent::Preedit(t)) => {
                    composing = !t.is_empty();
                    true
                }
                Event::Ime(ImeEvent::Commit(_) | ImeEvent::Disabled) => {
                    composing = false;
                    true
                }
                // While composing, Enter / Tab / arrows / Esc drive the IME candidate window.
                Event::Key { .. } if composing => true,
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => match editor_command(*key, *modifiers, MAC, typed) {
                    Some(c) => {
                        out.push((c, *key));
                        false
                    }
                    None => true,
                },
                _ => true,
            });
            out
        });
        self.ime_composing = composing;
        for (cmd, key) in cmds {
            let Some(ed) = &mut self.editor else {
                break;
            };
            match cmd {
                EditorCommand::Newline => insert_at_caret(ctx, id, &mut ed.text, "\n"),
                EditorCommand::InsertDate => {
                    insert_at_caret(ctx, id, &mut ed.text, &clock::date_text(clock::now()))
                }
                EditorCommand::InsertTime => {
                    insert_at_caret(ctx, id, &mut ed.text, &clock::time_text(clock::now()))
                }
                EditorCommand::ToggleReference => {
                    let (lo, _) = caret(ctx, id, &ed.text);
                    if let Some((t, c)) = toggle_reference(&ed.text, lo) {
                        ed.text = t;
                        set_caret(ctx, id, c);
                    }
                }
                EditorCommand::Cancel | EditorCommand::Commit { .. } => {
                    self.finish_edit(cmd, key, shape, actions);
                    ctx.memory_mut(|m| m.request_focus(Self::id()));
                }
            }
        }
    }

    fn key(
        &mut self,
        key: Key,
        mods: Modifiers,
        shape: Shape,
        page: u64,
        actions: &mut Vec<GridAction>,
    ) {
        let Some(cmd) = grid_command(key, mods, MAC) else {
            return;
        };
        match cmd {
            Command::Nav {
                key: k @ (NavKey::CtrlUp | NavKey::CtrlDown | NavKey::CtrlLeft | NavKey::CtrlRight),
                extend,
            } => actions.push(GridAction::Jump { key: k, extend }),
            Command::Nav { key: k, extend } => {
                self.cancel_jump = true;
                if !extend {
                    self.leave_merge(k == NavKey::Down, k == NavKey::Right);
                }
                self.sel.handle_key(k, extend, shape, page, &|c, _| c);
                if matches!(k, NavKey::PageUp | NavKey::PageDown) {
                    let dy = page as f32 * self.metrics.row_h;
                    let dy = if k == NavKey::PageUp { -dy } else { dy };
                    self.vp.scroll_by(0.0, dy, &self.metrics, shape);
                }
                self.reveal_corner(shape);
            }
            Command::SelectColumns => {
                self.cancel_jump = true;
                self.sel.select_entire_cols(shape);
                self.mark_whole(Whole::Cols);
            }
            Command::SelectRows => {
                self.cancel_jump = true;
                self.sel.select_entire_rows(shape);
                self.mark_whole(Whole::Rows);
            }
            Command::SelectAll => {
                self.cancel_jump = true;
                self.sel.select_all(shape);
                self.mark_whole(Whole::All);
            }
            Command::Advance { drow, dcol } => {
                self.cancel_jump = true;
                if self.sel.is_single() {
                    self.leave_merge(drow > 0, dcol > 0);
                }
                self.sel.advance(drow as i64, dcol as i64, shape);
                self.reveal_active(shape);
            }
            Command::EditCell => self.request_edit(),
            Command::EditEmpty => self.begin_edit(String::new(), true),
            Command::ClearContents => actions.push(GridAction::Clear(selected_ranges(&self.sel))),
            Command::Cancel => {
                // Like Excel, Esc keeps the selection: it only drops a pending Ctrl+Arrow jump
                // and (in the app) the marquee of a pending cut.
                self.cancel_jump = true;
                actions.push(GridAction::Command(Command::Cancel));
            }
            Command::InsertDate => self.begin_edit(clock::date_text(clock::now()), true),
            Command::InsertTime => self.begin_edit(clock::time_text(clock::now()), true),
            other => actions.push(GridAction::Command(other)),
        }
    }

    /// Row auto-fit: rows holding a larger font or wrapped text grow to show it. A row's height
    /// is the tallest such cell the window has shown in it, measured with the painter's own
    /// layout; it only grows while the data stays as it is (scrolling sideways cannot shrink
    /// a row), and every measurement is dropped when the model's epoch changes (an edit, a
    /// format, an insert or delete, a sort or filter: the rows are keyed by view row). At most
    /// `MAX_FIT_ROWS` rows are kept, those nearest the viewport. Returns whether any row
    /// height changed (the next frame lays out with the new heights).
    fn fit_rows(&mut self, ui: &Ui, win: &CellWindow, rows: Range<u64>, epoch: u64) -> bool {
        let mut changed = false;
        // After a change of the data the visible rows are measured afresh (they can shrink)
        // and the rest is forgotten; until then a row only grows.
        let fresh = epoch != self.fit_epoch;
        let before = fresh.then(|| self.fit.clone());
        if fresh {
            self.fit_epoch = epoch;
            self.fit.clear();
        }
        let rh = self.metrics.row_h;
        if win.xfs.len() > 1 {
            let font = self.font.clone();
            for r in rows {
                let mut need = 0.0f32;
                for i in 0..self.segs.len() {
                    let seg = self.segs[i];
                    let Some((text, cell)) = win.get(r, seg.col) else {
                        continue;
                    };
                    let Some(xf) = win.xf(cell) else { continue };
                    if !(xf.wrap || xf.font_size != 0) || text.is_empty() {
                        continue;
                    }
                    if win.merge_at(r, seg.col).is_some() {
                        continue;
                    }
                    let align = align_of(cell.flags);
                    if let Some((g, _, _)) = rich_layout(
                        &mut self.galleys,
                        ui,
                        seg.width,
                        text,
                        cell.flags,
                        Some(xf),
                        &font,
                        align,
                    ) {
                        need = need.max(g.size().y + 4.0);
                    }
                }
                let extra = (need - rh).clamp(0.0, MAX_FIT_EXTRA).ceil();
                if extra > self.fit.get(&r).copied().unwrap_or(0.0) {
                    self.fit.insert(r, extra);
                    changed = true;
                }
            }
        }
        if let Some(before) = before {
            let visible = self.fit.clone();
            // Rows the old layout had tall and the new measurement does not are changes too.
            changed |= before != visible;
        }
        if self.fit.len() > MAX_FIT_ROWS {
            // Keep the rows nearest the viewport.
            let first = self.vp.first_row;
            let mut by_dist: Vec<u64> = self.fit.keys().copied().collect();
            by_dist.sort_by_key(|r| r.abs_diff(first));
            for r in &by_dist[MAX_FIT_ROWS..] {
                self.fit.remove(r);
            }
            changed = true;
        }
        if changed {
            self.metrics.extras = Arc::new(vg_grid::RowExtras::new(
                self.fit.iter().map(|(r, e)| (*r, *e)).collect(),
            ));
        }
        changed
    }

    fn mark_whole(&mut self, w: Whole) {
        self.whole = Some((w, self.sel.clone()));
    }

    /// Whether the current selection is a header / Select All selection (see `whole`).
    pub fn whole_axis(&self) -> Option<Whole> {
        self.whole
            .as_ref()
            .filter(|(_, s)| *s == self.sel)
            .map(|(w, _)| *w)
    }

    /// Before a step down or right out of a merged cell: start from its far edge, so the step
    /// lands on the cell after the merge instead of inside it.
    fn leave_merge(&mut self, down: bool, right: bool) {
        if !(down || right) {
            return;
        }
        let a = self.sel.active_cell();
        let Some(m) = self
            .merges
            .iter()
            .find(|m| (m.r0..=m.r1).contains(&a.row) && (m.c0..=m.c1).contains(&a.col))
        else {
            return;
        };
        let (row, col) = if down { (m.r1, a.col) } else { (a.row, m.c1) };
        self.sel = Selection::cell(row, col);
    }

    fn scrollbars(
        &mut self,
        ui: &Ui,
        vbar: Rect,
        hbar: Rect,
        svc: &ViewportService,
        shape: Shape,
        pal: &Palette,
    ) {
        let painter = ui.painter();
        // Vertical.
        let track = vbar.height();
        let g = self.vp.v_scrollbar(&self.metrics, shape, track, MIN_THUMB);
        let thumb = Rect::from_min_size(
            pos2(vbar.min.x + 3.0, vbar.min.y + g.thumb_start),
            vec2(vbar.width() - 6.0, g.thumb_len),
        );
        let vr = ui.interact(vbar, Id::new("vastgrid-vbar"), Sense::click_and_drag());
        let (pointer, pressed_at) = ui.input(|i| {
            (
                i.pointer.interact_pos(),
                i.pointer
                    .primary_pressed()
                    .then(|| i.pointer.press_origin())
                    .flatten(),
            )
        });
        // As in `handle_pointer`: a window may be over the scrollbar.
        let mine = |r: &Response| r.is_pointer_button_down_on() || r.clicked();
        let hr = ui.interact(hbar, Id::new("vastgrid-hbar"), Sense::click_and_drag());
        let pressed_at = pressed_at.filter(|_| mine(&vr) || mine(&hr));
        self.drag_row_label = None;
        // Scrollbars are part of the grid: keyboard navigation keeps working after using them.
        if pressed_at.is_some_and(|p| vbar.contains(p) || hbar.contains(p)) && self.editor.is_none()
        {
            ui.memory_mut(|m| m.request_focus(Self::id()));
        }
        if let Some(p) = pressed_at.filter(|p| vbar.contains(*p)) {
            if thumb.contains(p) {
                self.drag = Drag::VThumb {
                    grab: p.y - thumb.min.y,
                };
            } else {
                // Track click pages towards the pointer, like native scrollbars.
                let page = self.vp.page_rows(&self.metrics) as f32 * self.metrics.row_h;
                let dy = if p.y < thumb.min.y { -page } else { page };
                self.vp.scroll_by(0.0, dy, &self.metrics, shape);
            }
        }
        if let (Drag::VThumb { grab }, Some(p)) = (self.drag, pointer) {
            if vr.dragged() || ui.input(|i| i.pointer.primary_down()) {
                let start = p.y - vbar.min.y - grab;
                let geom = ScrollbarGeom {
                    thumb_start: start,
                    thumb_len: g.thumb_len,
                };
                let f = self.vp.drag_fraction(&self.metrics, shape, geom, track);
                let row = svc.model().row_at_fraction(f);
                self.vp.jump_to_row(&self.metrics, shape, row);
                self.drag_row_label = Some(self.vp.first_row);
            } else {
                self.drag = Drag::None;
            }
        }
        let hot = vr.hovered() || matches!(self.drag, Drag::VThumb { .. });
        let g = self.vp.v_scrollbar(&self.metrics, shape, track, MIN_THUMB);
        let thumb = Rect::from_min_size(
            pos2(vbar.min.x + 3.0, vbar.min.y + g.thumb_start),
            vec2(vbar.width() - 6.0, g.thumb_len),
        );
        painter.rect_filled(vbar, 0.0, pal.track);
        if g.thumb_len < track - 0.5 {
            painter.rect_filled(
                thumb,
                CornerRadius::same(4),
                if hot { pal.thumb_hot } else { pal.thumb },
            );
        }

        // Horizontal.
        let htrack = hbar.width();
        let hg = self.vp.h_scrollbar(&self.metrics, shape, htrack, MIN_THUMB);
        let hthumb = Rect::from_min_size(
            pos2(hbar.min.x + hg.thumb_start, hbar.min.y + 3.0),
            vec2(hg.thumb_len, hbar.height() - 6.0),
        );
        if let Some(p) = pressed_at.filter(|p| hbar.contains(*p)) {
            if hthumb.contains(p) {
                self.drag = Drag::HThumb {
                    grab: p.x - hthumb.min.x,
                };
            } else {
                let page = (hbar.width() * 0.8).max(40.0);
                let dx = if p.x < hthumb.min.x { -page } else { page };
                self.vp.scroll_by(dx, 0.0, &self.metrics, shape);
            }
        }
        if let (Drag::HThumb { grab }, Some(p)) = (self.drag, pointer) {
            if hr.dragged() || ui.input(|i| i.pointer.primary_down()) {
                let start = p.x - hbar.min.x - grab;
                self.vp
                    .set_h_from_thumb(&self.metrics, shape, start, hg.thumb_len, htrack);
            } else {
                self.drag = Drag::None;
            }
        }
        let hhot = hr.hovered() || matches!(self.drag, Drag::HThumb { .. });
        let hg = self.vp.h_scrollbar(&self.metrics, shape, htrack, MIN_THUMB);
        painter.rect_filled(hbar, 0.0, pal.track);
        if hg.thumb_len < htrack - 0.5 {
            painter.rect_filled(
                Rect::from_min_size(
                    pos2(hbar.min.x + hg.thumb_start, hbar.min.y + 3.0),
                    vec2(hg.thumb_len, hbar.height() - 6.0),
                ),
                CornerRadius::same(4),
                if hhot { pal.thumb_hot } else { pal.thumb },
            );
        }
        // Row tooltip while dragging the thumb (Excel-style "Row: N").
        if let Some(row) = self.drag_row_label {
            let label = format!("Row {}", crate::fmt::group_digits(row + 1));
            egui::Area::new(Id::new("vastgrid-thumb-label"))
                .order(egui::Order::Tooltip)
                .fixed_pos(pos2(
                    vbar.min.x - 150.0,
                    (vbar.min.y + g.thumb_start).max(vbar.min.y),
                ))
                .interactable(false)
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.label(label);
                    });
                });
        }
    }

    fn layout_cols(&mut self, grid_rect: Rect, shape: Shape) {
        self.segs.clear();
        let m = &self.metrics;
        let frozen = m.frozen_cols.min(shape.cols);
        let frozen_right = grid_rect.min.x + m.gutter_w + m.frozen_width();
        let data_top = grid_rect.min.y;
        for c in 0..frozen {
            let left = grid_rect.min.x + self.vp.col_left(m, c);
            let width = m.col_width(c);
            let clip = Rect::from_min_max(
                pos2(left, data_top),
                pos2((left + width).min(grid_rect.max.x), grid_rect.max.y),
            );
            self.segs.push(ColSeg {
                col: c,
                left,
                width,
                clip,
            });
        }
        let cols = self.vp.visible_cols(m, shape);
        let mut left = grid_rect.min.x + self.vp.col_left(m, cols.start);
        for c in cols {
            let width = m.col_width(c);
            let clip = Rect::from_min_max(
                pos2(left.max(frozen_right), data_top),
                pos2((left + width).min(grid_rect.max.x), grid_rect.max.y),
            );
            if clip.width() > 0.0 {
                self.segs.push(ColSeg {
                    col: c,
                    left,
                    width,
                    clip,
                });
            }
            left += width;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint(
        &mut self,
        ui: &Ui,
        grid_rect: Rect,
        win: &CellWindow,
        svc: &ViewportService,
        shape: Shape,
        rows: std::ops::Range<u64>,
        pal: &Palette,
    ) {
        let ppp = ui.ctx().pixels_per_point();
        let px = 1.0 / ppp;
        let snap = |v: f32| (v * ppp).round() / ppp;
        let m = &self.metrics;
        let painter = ui.painter_at(grid_rect);
        let data_rect =
            Rect::from_min_max(grid_rect.min + vec2(m.gutter_w, m.header_h), grid_rect.max);
        let right_edge = self
            .segs
            .last()
            .map_or(data_rect.min.x, |s| (s.left + s.width).min(grid_rect.max.x));
        let bottom_edge = if rows.is_empty() {
            data_rect.min.y
        } else {
            (grid_rect.min.y + self.vp.row_top(m, rows.end - 1) + m.row_height(rows.end - 1))
                .min(grid_rect.max.y)
        };

        // 1. Background, cell fills, gridlines, merged cells, selection fill and borders: one
        // mesh.
        let mut mesh = Mesh::default();
        mesh.reserve_triangles(2 * (self.segs.len() + (rows.end - rows.start) as usize + 16));
        mesh.reserve_vertices(4 * (self.segs.len() + (rows.end - rows.start) as usize + 16));
        mesh.add_colored_rect(data_rect, pal.bg);
        let has_merges = !win.merges.is_empty();
        self.merges.clear();
        self.merges.extend(win.merges.iter().map(|m| m.range));
        self.sel.fit_merges(&self.merges);
        let covered = |r: u64, c: Col| has_merges && win.merge_at(r, c).is_some();
        // (cell rect, its borders, clip) of cells with borders, drawn after the fills.
        let mut bordered: Vec<(Rect, Borders, Rect)> = Vec::new();
        for seg in &self.segs {
            for r in rows.clone() {
                if let Some((_, cell)) = win.get(r, seg.col) {
                    if cell.fill.is_none() && cell.xf == 0 {
                        continue;
                    }
                    if covered(r, seg.col) {
                        continue;
                    }
                    let top = grid_rect.min.y + self.vp.row_top(m, r);
                    let full =
                        Rect::from_min_size(pos2(seg.left, top), vec2(seg.width, m.row_height(r)));
                    let clip = seg.clip.intersect(data_rect);
                    if let Some(fill) = cell.fill {
                        let rc = full.intersect(clip);
                        mesh.add_colored_rect(rc, Color32::from_rgb(fill[0], fill[1], fill[2]));
                    }
                    if let Some(xf) = win.xf(cell) {
                        if !xf.borders.is_none() {
                            bordered.push((full, xf.borders, clip));
                        }
                    }
                }
            }
        }
        for r in rows.clone() {
            let y = snap(grid_rect.min.y + self.vp.row_top(m, r) + m.row_height(r)) - px;
            if y >= data_rect.min.y && y <= grid_rect.max.y {
                mesh.add_colored_rect(
                    Rect::from_min_max(pos2(data_rect.min.x, y), pos2(right_edge, y + px)),
                    pal.line,
                );
            }
        }
        for seg in &self.segs {
            let x = snap(seg.left + seg.width) - px;
            if x >= seg.clip.min.x - px && x <= grid_rect.max.x {
                mesh.add_colored_rect(
                    Rect::from_min_max(pos2(x, data_rect.min.y), pos2(x + px, bottom_edge)),
                    pal.line,
                );
            }
        }
        // Merged cells cover the gridlines inside them (not the outer right/bottom line).
        for mg in &win.merges {
            let (a, b) = (
                Cursor::new(mg.range.r0, mg.range.c0),
                Cursor::new(mg.range.r1, mg.range.c1),
            );
            let fill = mg.cell.fill.map_or(pal.bg, rgb);
            for rc in self.range_rects(grid_rect, data_rect, a, b) {
                let rc = rc.intersect(data_rect);
                if rc.width() <= px || rc.height() <= px {
                    continue;
                }
                mesh.add_colored_rect(Rect::from_min_max(rc.min, rc.max - vec2(px, px)), fill);
                if let Some(xf) = win.xf(&mg.cell) {
                    if !xf.borders.is_none() {
                        bordered.push((rc, xf.borders, data_rect));
                    }
                }
            }
        }
        for (a, b) in self.sel.ranges() {
            for rc in self.range_rects(grid_rect, data_rect, a, b) {
                mesh.add_colored_rect(rc, pal.sel_fill);
            }
        }
        // The active cell (all of a merged cell) stays unfilled, as in desktop spreadsheets.
        let act = self.sel.active_cell();
        let (act_a, act_b, act_fill) = match win.merge_at(act.row, act.col) {
            Some(mg) => (
                Cursor::new(mg.range.r0, mg.range.c0),
                Cursor::new(mg.range.r1, mg.range.c1),
                mg.cell.fill,
            ),
            None => (
                act,
                act,
                win.get(act.row, act.col).and_then(|(_, c)| c.fill),
            ),
        };
        for rc in self.range_rects(grid_rect, data_rect, act_a, act_b) {
            mesh.add_colored_rect(rc.intersect(data_rect), act_fill.map_or(pal.bg, rgb));
        }
        for (rc, b, clip) in &bordered {
            push_borders(&mut mesh, *rc, b, pal.text, *clip);
        }
        painter.add(EShape::mesh(mesh));

        // 2. Cell text, clipped per column.
        let mut drawn = 0;
        let font = self.font.clone();
        for i in 0..self.segs.len() {
            let seg = self.segs[i];
            let clip = seg.clip.intersect(data_rect);
            if clip.width() <= 0.0 {
                continue;
            }
            let cp = painter.with_clip_rect(clip);
            for r in rows.clone() {
                let top = grid_rect.min.y + self.vp.row_top(m, r);
                let cell_rect =
                    Rect::from_min_size(pos2(seg.left, top), vec2(seg.width, m.row_height(r)));
                match win.get(r, seg.col) {
                    Some((text, cell)) => {
                        if covered(r, seg.col) {
                            continue;
                        }
                        if cell.flags.contains(CellFlags::EDITED) {
                            // Corner mark as a stack of 1-point rects (shape lists of rects do
                            // not allocate, unlike polygons).
                            let c = cell_rect.min + vec2(px, px);
                            for i in 0..6 {
                                let y = c.y + i as f32;
                                cp.rect_filled(
                                    Rect::from_min_max(
                                        pos2(c.x, y),
                                        pos2(c.x + (6 - i) as f32, y + 1.0),
                                    ),
                                    0.0,
                                    pal.accent,
                                );
                            }
                        }
                        let f = cell.flags;
                        let xf = win.xf(cell);
                        let rich = xf.is_some()
                            || f.contains(CellFlags::BOLD)
                            || f.contains(CellFlags::ITALIC);
                        if text.is_empty() {
                            continue;
                        }
                        let align = align_of(f);
                        let color = text_color(f, cell, pal);
                        if rich {
                            // Formatted cells clip to their own rect (a taller font or wrapped
                            // text must not spill into the rows around it).
                            let one = cp.with_clip_rect(cell_rect.intersect(clip));
                            paint_rich_text(
                                &mut self.galleys,
                                ui,
                                &one,
                                cell_rect,
                                text,
                                f,
                                xf,
                                &font,
                                color,
                                align,
                                &snap,
                            );
                            drawn += 1;
                            continue;
                        }
                        // Rows have a fixed height: a multi-line value shows its first line.
                        let text = text.split('\n').next().unwrap_or_default();
                        if text.is_empty() {
                            continue;
                        }
                        let g = self.galleys.get(ui, text, &font);
                        let w = g.size().x;
                        let x = match align {
                            0 => cell_rect.min.x + CELL_PAD,
                            1 => cell_rect.center().x - w / 2.0,
                            _ => cell_rect.max.x - CELL_PAD - w,
                        };
                        let y = cell_rect.center().y - g.size().y / 2.0;
                        let at = pos2(snap(x), snap(y));
                        cp.galley(at, g.clone(), color);
                        self.galleys.emoji.paint(&cp, &g, at);
                        drawn += 1;
                    }
                    None => {
                        if !win.rows.contains(&r) || !win.cols.contains(&seg.col) {
                            let g = self.galleys.get(ui, "…", &font);
                            let p = pos2(
                                cell_rect.min.x + CELL_PAD,
                                cell_rect.center().y - g.size().y / 2.0,
                            );
                            cp.galley(p, g, pal.weak);
                        }
                    }
                }
            }
        }
        // Merged cells: the top-left cell's text over the whole range.
        for mg in &win.merges {
            let (a, b) = (
                Cursor::new(mg.range.r0, mg.range.c0),
                Cursor::new(mg.range.r1, mg.range.c1),
            );
            if mg.text.is_empty() {
                continue;
            }
            for rc in self.range_rects(grid_rect, data_rect, a, b) {
                let one = painter.with_clip_rect(rc.intersect(data_rect));
                paint_rich_text(
                    &mut self.galleys,
                    ui,
                    &one,
                    rc,
                    &mg.text,
                    mg.cell.flags,
                    win.xf(&mg.cell),
                    &font,
                    text_color(mg.cell.flags, &mg.cell, pal),
                    align_of(mg.cell.flags),
                    &snap,
                );
                drawn += 1;
            }
        }
        self.cells_drawn = drawn;

        // 3. Selection outline and active cell.
        let (a, b) = self.sel.bounds();
        let outline = Stroke::new(1.0_f32, pal.accent);
        if a != b || !self.sel.extra.is_empty() {
            for rc in self.range_rects(grid_rect, data_rect, a, b) {
                painter
                    .with_clip_rect(data_rect)
                    .rect_stroke(rc, 0.0, outline, StrokeKind::Inside);
            }
        }
        let act = self.sel.active_cell();
        if let Some(rc) = self
            .range_rects(grid_rect, data_rect, act, act)
            .into_iter()
            .next()
        {
            painter.with_clip_rect(data_rect).rect_stroke(
                rc.expand(0.5),
                0.0,
                Stroke::new(2.0_f32, pal.accent),
                StrokeKind::Inside,
            );
        }

        // 3b. Fill handle, and the dashed outline of a fill drag in progress.
        if let Some(corner) = self.fill_corner(grid_rect, shape) {
            let [x0, y0, x1, y1] = handle_bounds(corner);
            let hp = painter.with_clip_rect(data_rect.expand(HANDLE_OVERHANG));
            let rc = Rect::from_min_max(pos2(x0, y0), pos2(x1, y1));
            hp.rect_filled(rc, 0.0, pal.accent);
            hp.rect_stroke(rc, 0.0, Stroke::new(1.0_f32, pal.bg), StrokeKind::Outside);
        }
        if let Some(f) = self.fill_drag.filter(|f| f.target != f.source) {
            let dash = Stroke::new(1.5_f32, pal.accent);
            let t = f.target;
            let (a, b) = (Cursor::new(t.r0, t.c0), Cursor::new(t.r1, t.c1));
            for rc in self.range_rects(grid_rect, data_rect, a, b) {
                let pts = [
                    rc.left_top(),
                    rc.right_top(),
                    rc.right_bottom(),
                    rc.left_bottom(),
                    rc.left_top(),
                ];
                painter
                    .with_clip_rect(data_rect)
                    .extend(EShape::dashed_line(&pts, dash, 5.0, 3.0));
            }
        }

        // 4. Column headers.
        let header_rect = Rect::from_min_max(
            pos2(grid_rect.min.x + m.gutter_w, grid_rect.min.y),
            pos2(grid_rect.max.x, grid_rect.min.y + m.header_h),
        );
        painter.rect_filled(header_rect, 0.0, pal.header_bg);
        let hover = ui.input(|i| i.pointer.hover_pos());
        let header_font = self.header_font.clone();
        for i in 0..self.segs.len() {
            let seg = self.segs[i];
            let rc =
                Rect::from_min_size(pos2(seg.left, grid_rect.min.y), vec2(seg.width, m.header_h));
            let clip = Rect::from_min_max(
                pos2(seg.clip.min.x, grid_rect.min.y),
                pos2(seg.clip.max.x, grid_rect.min.y + m.header_h),
            );
            let hp = painter.with_clip_rect(clip);
            let full = self.sel.is_full_col(seg.col, shape);
            let touched = self.sel.touches_col(seg.col);
            if full || touched {
                hp.rect_filled(rc, 0.0, pal.header_sel_bg);
            }
            if touched {
                hp.rect_filled(
                    Rect::from_min_max(pos2(rc.min.x, rc.max.y - 2.0), rc.max),
                    0.0,
                    pal.accent,
                );
            }
            let name = Self::header_name(&mut self.headers, svc, seg.col);
            let g = self.galleys.get(ui, name, &header_font);
            let tc = if touched {
                pal.header_sel_text
            } else {
                pal.header_text
            };
            let hovered = hover.is_some_and(|p| rc.contains(p));
            let menu_open = self.menu.is_some_and(|(c, _, _)| c == seg.col);
            let mark = self.sort_mark.filter(|(c, _)| *c == seg.col);
            let reserve = if hovered || menu_open || mark.is_some() {
                MENU_BTN_W
            } else {
                0.0
            };
            let tx = (rc.center().x - g.size().x / 2.0)
                .max(rc.min.x + CELL_PAD)
                .min(rc.max.x - reserve - CELL_PAD - g.size().x)
                .max(rc.min.x + CELL_PAD);
            hp.galley(
                pos2(snap(tx), snap(rc.center().y - g.size().y / 2.0)),
                g,
                tc,
            );
            if reserve > 0.0 {
                let btn = Rect::from_min_max(
                    pos2(rc.max.x - MENU_BTN_W, rc.min.y + 4.0),
                    pos2(rc.max.x - 3.0, rc.max.y - 4.0),
                );
                if menu_open || hover.is_some_and(|p| btn.contains(p)) {
                    hp.rect_filled(btn, CornerRadius::same(3), pal.header_line);
                }
                let glyph = match mark {
                    Some((_, true)) => "▼",
                    Some((_, false)) => "▲",
                    None => "⏷",
                };
                hp.text(
                    btn.center(),
                    Align2::CENTER_CENTER,
                    glyph,
                    FontId::proportional(10.0),
                    if mark.is_some() {
                        pal.accent
                    } else {
                        pal.header_text
                    },
                );
            }
            let x = snap(rc.max.x) - px;
            hp.rect_filled(
                Rect::from_min_max(pos2(x, rc.min.y + 4.0), pos2(x + px, rc.max.y - 4.0)),
                0.0,
                pal.header_line,
            );
        }
        painter.rect_filled(
            Rect::from_min_max(
                pos2(grid_rect.min.x, snap(header_rect.max.y) - px),
                pos2(grid_rect.max.x, snap(header_rect.max.y)),
            ),
            0.0,
            pal.header_line,
        );

        // 5. Row-number gutter ('~' prefix while the row count is an estimate).
        let gutter = Rect::from_min_max(
            pos2(grid_rect.min.x, grid_rect.min.y + m.header_h),
            pos2(grid_rect.min.x + m.gutter_w, grid_rect.max.y),
        );
        painter.rect_filled(gutter, 0.0, pal.header_bg);
        let gp = painter.with_clip_rect(gutter);
        for r in rows.clone() {
            let top = grid_rect.min.y + self.vp.row_top(m, r);
            let rc =
                Rect::from_min_size(pos2(gutter.min.x, top), vec2(m.gutter_w, m.row_height(r)));
            let touched = self.sel.touches_row(r);
            if touched {
                gp.rect_filled(rc, 0.0, pal.header_sel_bg);
                gp.rect_filled(
                    Rect::from_min_max(pos2(rc.max.x - 2.0, rc.min.y), rc.max),
                    0.0,
                    pal.accent,
                );
            }
            self.num_buf.clear();
            if !shape.rows_exact {
                self.num_buf.push('~');
            }
            use std::fmt::Write as _;
            let _ = write!(self.num_buf, "{}", r + 1);
            let text = std::mem::take(&mut self.num_buf);
            let g = self.galleys.get(ui, &text, &header_font);
            self.num_buf = text;
            let tc = if touched {
                pal.header_sel_text
            } else {
                pal.header_text
            };
            gp.galley(
                pos2(
                    snap(rc.max.x - CELL_PAD - 3.0 - g.size().x),
                    snap(rc.center().y - g.size().y / 2.0),
                ),
                g,
                tc,
            );
            let y = snap(rc.max.y) - px;
            gp.rect_filled(
                Rect::from_min_max(pos2(rc.min.x, y), pos2(rc.max.x, y + px)),
                0.0,
                pal.line,
            );
        }
        let gx = snap(gutter.max.x) - px;
        painter.rect_filled(
            Rect::from_min_max(pos2(gx, grid_rect.min.y), pos2(gx + px, grid_rect.max.y)),
            0.0,
            pal.header_line,
        );
        // Frozen-pane divider.
        if m.frozen_cols > 0 {
            let x = snap(grid_rect.min.x + m.gutter_w + m.frozen_width()) - px;
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(x, grid_rect.min.y),
                    pos2(x + 2.0 * px, grid_rect.max.y),
                ),
                0.0,
                pal.header_line,
            );
        }
        // Empty table hint.
        if shape.rows == 0 || shape.cols == 0 {
            painter.text(
                data_rect.center(),
                Align2::CENTER_CENTER,
                "No rows",
                FontId::proportional(14.0),
                pal.weak,
            );
        }
    }

    /// Screen rects of the range `a..=b` split into the frozen and scrolled panes, clipped.
    fn range_rects(&self, grid_rect: Rect, data_rect: Rect, a: Cursor, b: Cursor) -> PaneRects {
        let m = &self.metrics;
        let (a, b) = (
            Cursor::new(a.row.min(b.row), a.col.min(b.col)),
            Cursor::new(a.row.max(b.row), a.col.max(b.col)),
        );
        let top = grid_rect.min.y + self.vp.row_top(m, a.row);
        let bottom = grid_rect.min.y + self.vp.row_top(m, b.row) + m.row_height(b.row);
        let top = top.max(data_rect.min.y - 4.0);
        let bottom = bottom.min(data_rect.max.y + 4.0);
        let mut out = PaneRects::default();
        if bottom <= top {
            return out;
        }
        let frozen_right = data_rect.min.x + m.frozen_width();
        if a.col < m.frozen_cols {
            let left = grid_rect.min.x + self.vp.col_left(m, a.col);
            let last = b.col.min(m.frozen_cols - 1);
            let right = grid_rect.min.x + self.vp.col_left(m, last) + m.col_width(last);
            out.0[0] = Some(Rect::from_min_max(pos2(left, top), pos2(right, bottom)));
        }
        if b.col >= m.frozen_cols {
            let c0 = a.col.max(m.frozen_cols);
            let first_vis = self.vp.first_col.max(m.frozen_cols);
            // Avoid summing widths of far-away columns: clamp to just outside the view.
            let left = if c0 + 1 < first_vis {
                data_rect.min.x - 4.0
            } else {
                grid_rect.min.x + self.vp.col_left(m, c0)
            };
            let vis_end = self.segs.last().map_or(first_vis, |s| s.col);
            let right = if b.col > vis_end + 1 {
                data_rect.max.x + 4.0
            } else {
                grid_rect.min.x + self.vp.col_left(m, b.col) + m.col_width(b.col)
            };
            let left = left.max(frozen_right - if a.col < m.frozen_cols { 0.0 } else { 4.0 });
            if right > left {
                out.0[1] = Some(Rect::from_min_max(pos2(left, top), pos2(right, bottom)));
            }
        }
        out
    }

    fn paint_corner_and_bars(&self, ui: &Ui, rect: Rect, grid_rect: Rect, pal: &Palette) {
        let p = ui.painter();
        let m = &self.metrics;
        let corner = Rect::from_min_size(grid_rect.min, vec2(m.gutter_w, m.header_h));
        p.rect_filled(corner, 0.0, pal.header_bg);
        // Small "select all" triangle like desktop spreadsheets.
        let c = corner.max - vec2(5.0, 5.0);
        for i in 0..9 {
            let y = c.y - 1.0 - i as f32;
            p.rect_filled(
                Rect::from_min_max(pos2(c.x - (9 - i) as f32, y), pos2(c.x, y + 1.0)),
                0.0,
                pal.header_line,
            );
        }
        let sq = Rect::from_min_max(pos2(grid_rect.max.x, grid_rect.max.y), rect.max);
        p.rect_filled(sq, 0.0, pal.track);
        p.rect_filled(
            Rect::from_min_max(
                pos2(grid_rect.max.x, rect.min.y),
                pos2(rect.max.x, rect.min.y + m.header_h),
            ),
            0.0,
            pal.header_bg,
        );
    }

    fn show_editor(
        &mut self,
        ui: &mut Ui,
        grid_rect: Rect,
        shape: Shape,
        actions: &mut Vec<GridAction>,
    ) {
        if self.editor.is_none() {
            return;
        }
        let id = Self::editor_id();
        let focused = ui.memory(|m| m.focused());
        if focused.is_none() || focused == Some(id) {
            // The formula bar handles its own keys while it has focus.
            self.editor_keys(ui.ctx(), id, shape, actions);
        }
        let line_h = ui.fonts(|f| f.row_height(&self.font));
        let Some(ed) = &mut self.editor else {
            return;
        };
        let m = &self.metrics;
        let top = grid_rect.min.y + self.vp.row_top(m, ed.row);
        let left = grid_rect.min.x + self.vp.col_left(m, ed.col);
        let w = m.col_width(ed.col).max(120.0);
        // Rows keep their height; a multi-line value grows the editor downwards.
        let lines = ed.text.split('\n').count().max(1);
        let h = m.row_height(ed.row) + (lines - 1) as f32 * line_h;
        let rect = Rect::from_min_size(pos2(left, top), vec2(w, h)).expand(1.0);
        let data_rect =
            Rect::from_min_max(grid_rect.min + vec2(m.gutter_w, m.header_h), grid_rect.max);
        // A TextEdit that is not shown loses keyboard focus, so when the edited cell scrolls
        // out of view the editor stays pinned to the nearest edge of the data area and keeps
        // typing working; it snaps back onto the cell when that returns.
        let rect = if data_rect.contains_rect(rect.shrink(1.0)) || data_rect.width() < w {
            rect
        } else {
            let x = rect
                .min
                .x
                .min(data_rect.max.x - rect.width())
                .max(data_rect.min.x);
            let y = rect
                .min
                .y
                .min(data_rect.max.y - rect.height())
                .max(data_rect.min.y);
            Rect::from_min_size(pos2(x, y), rect.size())
        };
        let visible = data_rect.width() > 0.0 && data_rect.height() > 0.0;
        if ed.place_cursor {
            set_caret(ui.ctx(), id, ed.text.chars().count());
            ed.place_cursor = false;
        }
        let mut lost = false;
        if visible {
            // `ui.put`, spelled out so the galley is at hand for the colour emoji overlay.
            let out = ui
                .allocate_new_ui(
                    egui::UiBuilder::new().max_rect(rect).layout(
                        egui::Layout::centered_and_justified(egui::Direction::TopDown),
                    ),
                    |ui| {
                        egui::TextEdit::multiline(&mut ed.text)
                            .id(id)
                            .font(self.font.clone())
                            .margin(vec2(CELL_PAD - 1.0, 3.0))
                            .desired_width(w)
                            .desired_rows(1)
                            // Plain Enter commits (see `editor_keys`); Alt+Enter inserts the newline.
                            .return_key(None)
                            .lock_focus(true)
                            .show(ui)
                    },
                )
                .inner;
            self.galleys
                .emoji
                .paint(ui.painter(), &out.galley, out.galley_pos);
            let resp = out.response;
            if ed.focus {
                resp.request_focus();
                ed.focus = false;
            }
            lock_editor_keys(ui.ctx(), id);
            lost = resp.lost_focus();
        }
        if lost && ui.memory(|mem| mem.focused().is_none()) {
            // Focus went nowhere (a click on empty space): keep the value, like Excel.
            self.commit_edit(0, 0, shape, actions);
            ui.memory_mut(|mem| mem.request_focus(Self::id()));
        }
    }

    fn show_header_menu(&mut self, ui: &Ui, actions: &mut Vec<GridAction>) {
        let Some((col, pos, just_opened)) = self.menu else {
            return;
        };
        fn item(ui: &mut Ui, label: &str) -> bool {
            ui.add(
                egui::Button::new(label)
                    .frame(false)
                    .min_size(vec2(190.0, 22.0)),
            )
            .clicked()
        }
        let frozen = self.metrics.frozen_cols;
        let mut chosen: Option<GridAction> = None;
        let mut autofit = false;
        let mut toggle_freeze = false;
        let area = egui::Area::new(Id::new("vastgrid-header-menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos + vec2(0.0, 6.0))
            .show(ui.ctx(), |ui| {
                egui::Frame::menu(ui.style()).show(ui, |ui| {
                    ui.set_min_width(190.0);
                    if item(ui, "Sort ascending (A → Z)") {
                        chosen = Some(GridAction::Sort {
                            col,
                            descending: false,
                        });
                    }
                    if item(ui, "Sort descending (Z → A)") {
                        chosen = Some(GridAction::Sort {
                            col,
                            descending: true,
                        });
                    }
                    ui.separator();
                    if item(ui, "Filter…") {
                        chosen = Some(GridAction::OpenFilter(col));
                    }
                    if item(ui, "Clear sort & filter") {
                        chosen = Some(GridAction::ClearFilter);
                    }
                    ui.separator();
                    if item(ui, "Insert column") {
                        chosen = Some(GridAction::InsDel(InsDelOp::InsertCols {
                            at: col,
                            count: 1,
                        }));
                    }
                    if item(ui, "Delete column") {
                        chosen = Some(GridAction::InsDel(InsDelOp::DeleteCols {
                            at: col,
                            count: 1,
                        }));
                    }
                    ui.separator();
                    if item(ui, "Column statistics") {
                        chosen = Some(GridAction::Stats(col));
                    }
                    if item(ui, "Auto-fit width") {
                        autofit = true;
                    }
                    let label = if frozen == col + 1 {
                        "Unfreeze columns"
                    } else {
                        "Freeze up to this column"
                    };
                    if item(ui, label) {
                        toggle_freeze = true;
                    }
                });
            });
        let close = chosen.is_some() || autofit || toggle_freeze;
        if let Some(a) = chosen {
            actions.push(a);
        }
        if autofit {
            self.autofit_pending = Some(col);
        }
        if toggle_freeze {
            self.metrics.frozen_cols = if frozen == col + 1 { 0 } else { col + 1 };
            self.vp.first_col = self.vp.first_col.max(self.metrics.frozen_cols);
            self.vp.x_off = 0.0;
        }
        if just_opened {
            self.menu = Some((col, pos, false));
        } else if close
            || area.response.clicked_elsewhere()
            || ui.input(|i| i.key_pressed(Key::Escape))
        {
            self.menu = None;
        }
    }

    /// Commits the editor when keyboard focus moved to a widget other than the editor, the
    /// formula bar or the grid (the name box, the Find panel, a dialog field, ...), as Excel
    /// keeps the typed value when you click away. Call once per frame before the grid.
    pub fn commit_if_focus_left(
        &mut self,
        ctx: &egui::Context,
        shape: Shape,
        actions: &mut Vec<GridAction>,
    ) {
        if self.editor.is_none() {
            return;
        }
        let Some(f) = ctx.memory(|m| m.focused()) else {
            return; // handled by the editor itself (focus went nowhere)
        };
        if f != Self::editor_id() && f != Self::formula_bar_id() && f != Self::id() {
            self.commit_edit(0, 0, shape, actions);
        }
    }

    /// Auto-fits column `col` from the cells currently fetched (never touches the model).
    pub fn autofit(&mut self, svc: &ViewportService, col: Col) {
        let header = Self::header_name(&mut self.headers, svc, col).to_owned();
        let win = svc.latest();
        let w = autofit_from_window(&win, col, &header, self.digit_w * 1.05).max(40.0);
        self.metrics.set_col_width(col, w);
    }

    /// Whether the header menu is open (and for which column).
    pub fn menu_col(&self) -> Option<Col> {
        self.menu.map(|m| m.0)
    }
}

/// Keeps Tab, arrows and Esc inside the editor text field `id` (egui would otherwise move or
/// drop focus before the editor's own shortcuts run).
pub fn lock_editor_keys(ctx: &egui::Context, id: Id) {
    ctx.memory_mut(|m| {
        m.set_focus_lock_filter(
            id,
            egui::EventFilter {
                tab: true,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: true,
            },
        )
    });
}

/// The caret / selection of the text field `id` as sorted char indices into `text`.
fn caret(ctx: &egui::Context, id: Id, text: &str) -> (usize, usize) {
    let n = text.chars().count();
    egui::text_edit::TextEditState::load(ctx, id)
        .and_then(|s| s.cursor.char_range())
        .map_or((n, n), |r| {
            let (a, b) = (r.primary.index.min(n), r.secondary.index.min(n));
            (a.min(b), a.max(b))
        })
}

/// Places the caret of the text field `id` at char index `at`.
fn set_caret(ctx: &egui::Context, id: Id, at: usize) {
    let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::one(
            egui::text::CCursor::new(at),
        )));
    state.store(ctx, id);
}

/// Replaces the selection (or inserts at the caret) of the text field `id` with `ins`.
fn insert_at_caret(ctx: &egui::Context, id: Id, text: &mut String, ins: &str) {
    let (lo, hi) = caret(ctx, id, text);
    let byte = |i: usize| text.char_indices().nth(i).map_or(text.len(), |(b, _)| b);
    let (b0, b1) = (byte(lo), byte(hi));
    text.replace_range(b0..b1, ins);
    set_caret(ctx, id, lo + ins.chars().count());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use vg_core::NoopNotifier;
    use vg_grid::DemoModel;

    struct CountingAlloc;
    thread_local! {
        static ALLOCS: Cell<u64> = const { Cell::new(0) };
    }
    // SAFETY: forwards to the system allocator; only bumps a thread-local counter.
    unsafe impl GlobalAlloc for CountingAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
            // SAFETY: same contract as the caller's.
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: same contract as the caller's.
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
            // SAFETY: same contract as the caller's.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }
    #[global_allocator]
    static GLOBAL: CountingAlloc = CountingAlloc;

    /// The grid's own per-frame work (column layout, header lookup, selection geometry) does
    /// not allocate once warm, even with resized and frozen columns and a multi-range selection.
    /// (egui's painting and tessellation still allocate; see the crate docs.)
    #[test]
    fn grid_frame_work_does_not_allocate() {
        let model = Arc::new(DemoModel::new(100_000_000, 30));
        let svc = ViewportService::new(model, Arc::new(NoopNotifier));
        let shape = svc.model().shape();
        let mut g = GridView::new();
        g.metrics.set_col_width(3, 180.0);
        g.metrics.frozen_cols = 1;
        g.vp.first_row = 40_000_000;
        g.vp.first_col = 2;
        g.vp.size_px = (1400.0, 900.0);
        g.sel = Selection {
            active: Cursor::new(40_000_010, 5),
            anchor: Cursor::new(40_000_002, 0),
            extra: vec![(Cursor::new(39_999_990, 4), Cursor::new(40_000_020, 8))],
            cursor: Some(Cursor::new(40_000_005, 3)),
        };
        let grid_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1400.0, 900.0));
        let data_rect =
            Rect::from_min_max(pos2(g.metrics.gutter_w, g.metrics.header_h), grid_rect.max);
        let frame = |g: &mut GridView| {
            g.layout_cols(grid_rect, shape);
            let mut acc = 0.0;
            for i in 0..g.segs.len() {
                let col = g.segs[i].col;
                acc += GridView::header_name(&mut g.headers, &svc, col).len() as f32;
            }
            for (a, b) in g.sel.ranges() {
                for rc in g.range_rects(grid_rect, data_rect, a, b) {
                    acc += rc.width();
                }
            }
            let act = g.sel.active_cell();
            for rc in g.range_rects(grid_rect, data_rect, act, act) {
                acc += rc.height();
            }
            acc
        };
        let warm = frame(&mut g);
        assert!(warm > 0.0);
        assert!(g.segs.len() > 10);
        let before = ALLOCS.with(Cell::get);
        let mut sum = 0.0;
        for _ in 0..200 {
            sum += frame(&mut g);
        }
        let allocated = ALLOCS.with(Cell::get) - before;
        assert!(sum > 0.0);
        assert_eq!(allocated, 0, "grid frame work allocated {allocated} times");
    }
}
