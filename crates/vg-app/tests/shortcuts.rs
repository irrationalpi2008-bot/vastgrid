//! egui_kittest tests of the Excel keyboard shortcuts, the background Ctrl+Arrow seeker, the
//! cell editor's editing keys, Find & Replace, Fill, Insert/Delete, the Sort dialog, the
//! clipboard adapter and the File menu (headless: accessibility tree + input events).
use egui::{Event, Key, Modifiers};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};
use vg_app::args::Args;
use vg_app::clipboard::SystemClipboard;
use vg_app::host::{DemoHost, DocumentHost, HostEvent, JobStatus, SaveKind};
use vg_app::settings::Settings;
use vg_app::{AppOptions, VastgridApp};
use vg_core::{
    CellRange, CellWindow, Col, GridModel, NoopNotifier, Pred, SearchQuery, Shape, SortKey, Value,
};
use vg_grid::{Cursor, DemoModel, NavKey, Selection};

const T: Duration = Duration::from_secs(10);

struct Ui {
    h: Harness<'static, VastgridApp>,
}

fn harness(opts: AppOptions) -> Ui {
    let h = Harness::builder()
        .with_size(egui::vec2(900.0, 520.0))
        .with_pixels_per_point(1.0)
        .build_state(
            |ctx, app: &mut VastgridApp| app.ui(ctx),
            VastgridApp::new(opts),
        );
    let mut ui = Ui { h };
    ui.settle();
    ui
}

fn app(demo: Option<(u64, Col)>) -> Ui {
    harness(AppOptions {
        args: Args { file: None, demo },
        ..AppOptions::default()
    })
}

fn cmd() -> Modifiers {
    Modifiers::COMMAND
}

fn cmd_shift() -> Modifiers {
    Modifiers::COMMAND | Modifiers::SHIFT
}

impl Ui {
    fn settle(&mut self) {
        self.h.run_steps(4);
        let deadline = Instant::now() + T;
        loop {
            assert!(self.h.state().wait_for_fetch(T), "viewport fetch timed out");
            self.h.run_steps(4);
            let busy = self
                .h
                .state()
                .host()
                .is_some_and(|h| h.job_status().is_some())
                || self.h.state().jump_pending();
            let fetched = self
                .h
                .state()
                .service()
                .is_none_or(|s| s.generation() >= self.h.state().grid.last_gen);
            if (!busy && fetched) || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(20));
        self.h.run_steps(4);
    }

    fn app(&self) -> &VastgridApp {
        self.h.state()
    }

    fn key(&mut self, key: Key) {
        self.h.press_key(key);
        self.h.run_steps(4);
    }

    fn key_mod(&mut self, m: Modifiers, key: Key) {
        self.h.press_key_modifiers(m, key);
        self.h.run_steps(4);
    }

    fn type_text(&mut self, text: &str) {
        self.h.input_mut().events.push(Event::Text(text.into()));
        self.h.run_steps(4);
    }

    fn select(&mut self, sel: Selection) {
        self.h.state_mut().grid.sel = sel;
        self.h.run_steps(2);
    }

    fn select_cell(&mut self, row: u64, col: Col) {
        self.select(Selection::cell(row, col));
    }

    fn range(&mut self, r0: u64, c0: Col, r1: u64, c1: Col) {
        self.select(Selection {
            anchor: Cursor::new(r0, c0),
            active: Cursor::new(r1, c1),
            extra: Vec::new(),
            cursor: None,
        });
    }

    fn model(&self) -> Arc<dyn GridModel> {
        self.app().service().expect("document open").model().clone()
    }

    fn shape(&self) -> Shape {
        self.model().shape()
    }

    fn edit_text(&self, row: u64, col: Col) -> String {
        self.model().edit_text(row, col)
    }

    fn value(&self, row: u64, col: Col) -> Value {
        vg_grid::parse_input(&self.edit_text(row, col))
    }

    fn active(&self) -> (u64, Col) {
        let a = self.app().grid.sel.active_cell();
        (a.row, a.col)
    }

    fn editor_text(&self) -> Option<String> {
        self.app().grid.editor.as_ref().map(|e| e.text.clone())
    }
}

// ---- A host whose model is slow and records which threads read it --------------------------

/// `DemoModel` behind a configurable delay per `fetch`, remembering every calling thread.
struct SlowModel {
    inner: Arc<DemoModel>,
    delay_ms: AtomicU64,
    callers: Mutex<Vec<ThreadId>>,
}

impl GridModel for SlowModel {
    fn shape(&self) -> Shape {
        self.inner.shape()
    }
    fn col_header(&self, col: Col) -> String {
        self.inner.col_header(col)
    }
    fn epoch(&self) -> u64 {
        self.inner.epoch()
    }
    fn fetch(&self, rows: std::ops::Range<u64>, cols: std::ops::Range<Col>, out: &mut CellWindow) {
        {
            let mut c = self.callers.lock().unwrap();
            let me = std::thread::current().id();
            if !c.contains(&me) {
                c.push(me);
            }
        }
        let d = self.delay_ms.load(Ordering::Relaxed);
        if d > 0 {
            std::thread::sleep(Duration::from_millis(d));
        }
        self.inner.fetch(rows, cols, out);
    }
    fn edit_text(&self, row: u64, col: Col) -> String {
        self.inner.edit_text(row, col)
    }
}

/// `DemoHost` whose grid is a [`SlowModel`] and that offers no fast edge search, so Ctrl+Arrow
/// runs the generic `scan_edge` over the slow model.
struct SlowHost {
    inner: DemoHost,
    model: Arc<SlowModel>,
}

impl SlowHost {
    fn new(rows: u64, cols: Col) -> (Self, Arc<SlowModel>) {
        let inner = DemoHost::new(rows, cols, Arc::new(NoopNotifier));
        let model = Arc::new(SlowModel {
            inner: inner.model().clone(),
            delay_ms: AtomicU64::new(0),
            callers: Mutex::new(Vec::new()),
        });
        (
            SlowHost {
                inner,
                model: model.clone(),
            },
            model,
        )
    }
}

impl DocumentHost for SlowHost {
    fn title(&self) -> String {
        "slow".into()
    }
    fn path(&self) -> Option<&Path> {
        None
    }
    fn grid(&self) -> Arc<dyn GridModel> {
        self.model.clone()
    }
    fn set_cell(&mut self, row: u64, col: Col, input: &str) -> Result<(), String> {
        self.inner.set_cell(row, col, input)
    }
    fn paste_tsv(&mut self, at: (u64, Col), tsv: &str) -> Result<(), String> {
        self.inner.paste_tsv(at, tsv)
    }
    fn clear_ranges(&mut self, ranges: &[CellRange]) -> Result<(), String> {
        self.inner.clear_ranges(ranges)
    }
    fn undo(&mut self) -> bool {
        self.inner.undo()
    }
    fn redo(&mut self) -> bool {
        self.inner.redo()
    }
    fn is_dirty(&self) -> bool {
        self.inner.is_dirty()
    }
    fn sort(&mut self, keys: Vec<SortKey>) {
        self.inner.sort(keys)
    }
    fn filter(&mut self, pred: Pred) {
        self.inner.filter(pred)
    }
    fn clear_view(&mut self) {
        self.inner.clear_view()
    }
    fn view_active(&self) -> bool {
        self.inner.view_active()
    }
    fn search(&mut self, q: SearchQuery) {
        self.inner.search(q)
    }
    fn column_stats(&mut self, col: Col) {
        self.inner.column_stats(col)
    }
    fn selection_summary(&mut self, ranges: &[CellRange]) {
        self.inner.selection_summary(ranges)
    }
    fn copy(&mut self, sel: &Selection) {
        self.inner.copy(sel)
    }
    fn save(&mut self, path: &Path, kind: SaveKind) {
        self.inner.save(path, kind)
    }
    fn job_status(&self) -> Option<JobStatus> {
        self.inner.job_status()
    }
    fn cancel_jobs(&mut self) {
        self.inner.cancel_jobs()
    }
    fn poll(&mut self) -> Vec<HostEvent> {
        self.inner.poll()
    }
}

fn slow_app(rows: u64, cols: Col) -> (Ui, Arc<SlowModel>) {
    let mut ui = app(None);
    let (host, model) = SlowHost::new(rows, cols);
    ui.h.state_mut().open_host(Box::new(host));
    ui.settle();
    assert!(ui.app().host().is_some());
    (ui, model)
}

// ---- Ctrl+Arrow off the UI thread ------------------------------------------------------------

#[test]
fn ctrl_down_runs_on_the_seeker_and_frames_stay_responsive() {
    let (mut ui, model) = slow_app(100_000, 8);
    // Column B (index 1) is blank every 11 rows: from row 1 the data edge is row 9.
    let want = vg_grid::scan_edge(
        &*model.inner,
        Cursor::new(1, 1),
        NavKey::CtrlDown,
        &vg_core::Cancel::new(),
    )
    .expect("not cancelled");
    assert_eq!(want, Cursor::new(9, 1));
    ui.select_cell(1, 1);
    model.delay_ms.store(250, Ordering::Relaxed);
    let ui_thread = std::thread::current().id();

    ui.h.press_key_modifiers(cmd(), Key::ArrowDown);
    let t = Instant::now();
    ui.h.step();
    assert!(
        t.elapsed() < Duration::from_millis(150),
        "{:?}",
        t.elapsed()
    );
    assert!(
        ui.app().jump_pending(),
        "a 250 ms scan cannot land in one frame"
    );
    assert_eq!(ui.active(), (1, 1));

    // Frames keep running while the seeker scans; the status bar explains the wait.
    let deadline = Instant::now() + T;
    let mut slowest = Duration::ZERO;
    let mut saw_notice = false;
    while ui.app().jump_pending() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        let t = Instant::now();
        ui.h.step();
        slowest = slowest.max(t.elapsed());
        saw_notice |= ui.h.query_by_label("Searching for data edge…").is_some();
    }
    ui.h.run_steps(2);
    assert!(!ui.app().jump_pending());
    assert!(saw_notice, "busy notice after 150 ms");
    assert!(
        slowest < Duration::from_millis(150),
        "slowest frame {slowest:?}"
    );
    assert_eq!(ui.active(), (want.row, want.col));
    model.delay_ms.store(0, Ordering::Relaxed);
    assert!(
        !model.callers.lock().unwrap().contains(&ui_thread),
        "the UI thread must never fetch"
    );
}

#[test]
fn escape_cancels_a_pending_edge_jump() {
    let (mut ui, model) = slow_app(100_000, 8);
    ui.select_cell(1, 1);
    model.delay_ms.store(300, Ordering::Relaxed);
    ui.h.press_key_modifiers(cmd(), Key::ArrowDown);
    ui.h.step();
    assert!(ui.app().jump_pending());
    ui.h.press_key(Key::Escape);
    ui.h.step();
    assert!(!ui.app().jump_pending());
    std::thread::sleep(Duration::from_millis(400));
    ui.h.run_steps(4);
    assert_eq!(ui.active(), (1, 1), "a cancelled jump must not land");
    // A click cancels too.
    ui.h.press_key_modifiers(cmd(), Key::ArrowDown);
    ui.h.step();
    assert!(ui.app().jump_pending());
    let g = &ui.app().grid;
    let p = egui::pos2(
        g.grid_rect.min.x + g.vp.col_left(&g.metrics, 2) + 10.0,
        g.grid_rect.min.y + g.vp.row_top(&g.metrics, 3) + 5.0,
    );
    for pressed in [true, false] {
        ui.h.input_mut().events.push(Event::PointerMoved(p));
        ui.h.input_mut().events.push(Event::PointerButton {
            pos: p,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        ui.h.step();
    }
    assert!(!ui.app().jump_pending());
    model.delay_ms.store(0, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(400));
    ui.h.run_steps(4);
    assert_eq!(ui.active(), (3, 2));
}

#[test]
fn ctrl_arrows_on_the_demo() {
    let mut ui = app(Some((100_000, 8)));
    ui.select_cell(1, 1);
    ui.key_mod(cmd(), Key::ArrowDown);
    ui.settle();
    assert_eq!(ui.active(), (9, 1));
    // Repeated Ctrl+Down walks block by block.
    // Row 10 is blank: from the end of a block, Ctrl+Down seeks the next filled cell.
    ui.key_mod(cmd(), Key::ArrowDown);
    ui.settle();
    assert_eq!(ui.active(), (11, 1));
    // Ctrl+Shift+Down extends from the corner and keeps the anchor.
    ui.select_cell(1, 1);
    ui.key_mod(cmd_shift(), Key::ArrowDown);
    ui.settle();
    let s = &ui.app().grid.sel;
    assert_eq!(s.anchor, Cursor::new(1, 1));
    assert_eq!(s.active, Cursor::new(9, 1));
    assert_eq!(s.cell_count(), 9);
    // Ctrl+Shift+End / Ctrl+Shift+Home.
    ui.select_cell(5, 2);
    ui.key_mod(cmd_shift(), Key::End);
    let s = &ui.app().grid.sel;
    assert_eq!(
        s.bounds(),
        (Cursor::new(5, 2), Cursor::new(99_999, 7)),
        "Ctrl+Shift+End"
    );
    ui.key_mod(cmd_shift(), Key::Home);
    assert_eq!(
        ui.app().grid.sel.bounds(),
        (Cursor::new(0, 0), Cursor::new(5, 2))
    );
}

// ---- Selection shortcuts -------------------------------------------------------------------

#[test]
fn ctrl_space_and_shift_space() {
    let mut ui = app(Some((1000, 12)));
    let shape = ui.shape();
    ui.select_cell(3, 2);
    ui.key_mod(cmd(), Key::Space);
    assert!(ui.app().grid.sel.is_full_col(2, shape));
    assert!(!ui.app().grid.sel.is_full_col(3, shape));
    assert_eq!(ui.active(), (3, 2), "the active cell stays put");
    // Shift+Space also arrives as a " " text event: it must not start editing.
    ui.select_cell(4, 5);
    let input = ui.h.input_mut();
    input.events.push(Event::Key {
        key: Key::Space,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::SHIFT,
    });
    input.events.push(Event::Text(" ".into()));
    ui.h.run_steps(4);
    assert!(ui.app().grid.editor.is_none());
    assert!(ui.app().grid.sel.is_full_row(4, shape));
    assert_eq!(ui.active(), (4, 5));
    // Ctrl+Space on top: the whole table.
    ui.key_mod(cmd(), Key::Space);
    assert_eq!(ui.app().grid.sel.cell_count(), 12_000);
    assert_eq!(ui.active(), (4, 5));
    // Ctrl+A keeps the active cell too, Esc collapses to it.
    ui.select_cell(7, 7);
    ui.key_mod(cmd(), Key::A);
    assert_eq!(ui.app().grid.sel.cell_count(), 12_000);
    assert_eq!(ui.active(), (7, 7));
    ui.key(Key::Escape);
    assert_eq!(ui.app().grid.sel, Selection::cell(7, 7));
}

#[test]
fn enter_and_tab_cycle_inside_a_selection() {
    let mut ui = app(Some((1000, 12)));
    ui.range(1, 1, 2, 2);
    let mut seen = Vec::new();
    for _ in 0..4 {
        ui.key(Key::Enter);
        seen.push(ui.active());
        assert_eq!(
            ui.app().grid.sel.cell_count(),
            4,
            "the range stays selected"
        );
    }
    // Starting on the bottom-right corner: column-major, wrapping to the top-left.
    assert_eq!(seen, [(1, 1), (2, 1), (1, 2), (2, 2)]);
    ui.key(Key::Tab);
    assert_eq!(ui.active(), (1, 1));
    ui.key_mod(Modifiers::SHIFT, Key::Tab);
    assert_eq!(ui.active(), (2, 2));
    // Typing edits the active cell inside the range; Enter commits and keeps walking.
    ui.key(Key::Enter);
    assert_eq!(ui.active(), (1, 1));
    ui.type_text("5");
    ui.key(Key::Enter);
    ui.settle();
    assert_eq!(ui.value(1, 1), Value::Number(5.0));
    assert_eq!(ui.active(), (2, 1));
    assert_eq!(ui.app().grid.sel.cell_count(), 4);
    // A single cell: Enter just moves down.
    ui.select_cell(5, 5);
    ui.key(Key::Enter);
    assert_eq!(ui.app().grid.sel, Selection::cell(6, 5));
}

// ---- Fill, insert/delete, undo ---------------------------------------------------------------

#[test]
fn fill_down_and_right() {
    let mut ui = app(Some((1000, 12)));
    // Single row: Ctrl+D copies the row above.
    let above = ui.edit_text(4, 2);
    assert_ne!(above, ui.edit_text(5, 2));
    ui.select_cell(5, 2);
    ui.key_mod(cmd(), Key::D);
    ui.settle();
    assert_eq!(ui.edit_text(5, 2), above);
    // Several rows: the top row fills the rest.
    let top = ui.edit_text(10, 1);
    ui.range(10, 1, 12, 3);
    ui.key_mod(cmd(), Key::D);
    ui.settle();
    assert_eq!(ui.edit_text(11, 1), top);
    assert_eq!(ui.edit_text(12, 1), top);
    assert_eq!(ui.edit_text(12, 3), ui.edit_text(10, 3));
    // Ctrl+R: the left column fills to the right; a single column copies from its left.
    let left = ui.edit_text(20, 1);
    ui.range(20, 1, 20, 4);
    ui.key_mod(cmd(), Key::R);
    ui.settle();
    for c in 2..=4 {
        assert_eq!(ui.edit_text(20, c), left);
    }
    let left = ui.edit_text(30, 4);
    ui.select_cell(30, 5);
    ui.key_mod(cmd(), Key::R);
    ui.settle();
    assert_eq!(ui.edit_text(30, 5), left);
    // One undo step per fill.
    ui.key_mod(cmd(), Key::Z);
    ui.settle();
    assert_ne!(ui.edit_text(30, 5), left);
}

#[test]
fn ctrl_minus_deletes_whole_rows_and_undo_restores() {
    let mut ui = app(Some((1000, 12)));
    let row3 = ui.edit_text(3, 0);
    let row4 = ui.edit_text(4, 0);
    ui.select_cell(3, 0);
    ui.key_mod(Modifiers::SHIFT, Key::Space);
    ui.key_mod(cmd(), Key::Minus);
    ui.settle();
    assert_eq!(ui.shape().rows, 999);
    assert_eq!(ui.edit_text(3, 0), row4);
    assert!(ui.app().grid.sel.is_full_row(3, ui.shape()));
    ui.key_mod(cmd(), Key::Z);
    ui.settle();
    assert_eq!(ui.shape().rows, 1000);
    assert_eq!(ui.edit_text(3, 0), row3);
    // A partial selection asks first; the dialog's Enter applies (and does not reach the grid).
    ui.range(2, 1, 3, 2);
    ui.key_mod(cmd_shift(), Key::Equals);
    ui.h.get_by_label("Entire column").click();
    ui.h.run_steps(2);
    ui.key(Key::Enter);
    ui.settle();
    assert_eq!(ui.shape().cols, 14);
    assert_eq!(ui.value(5, 1), Value::Empty);
    assert_eq!(ui.active(), (3, 2), "Enter went to the dialog only");
    assert!(ui.h.query_by_label("Entire row").is_none());
}

// ---- Editor keys -----------------------------------------------------------------------------

#[test]
fn ctrl_semicolon_starts_editing_with_the_date() {
    let mut ui = app(Some((1000, 12)));
    ui.select_cell(2, 3);
    ui.key_mod(cmd(), Key::Semicolon);
    let text = ui.editor_text().expect("editing");
    let parts: Vec<&str> = text.split('/').collect();
    assert_eq!(parts.len(), 3, "{text}");
    let (m, d, y): (u32, u32, u32) = (
        parts[0].parse().unwrap(),
        parts[1].parse().unwrap(),
        parts[2].parse().unwrap(),
    );
    assert!(
        (1..=12).contains(&m) && (1..=31).contains(&d) && y >= 2024,
        "{text}"
    );
    assert!(
        !parts[0].starts_with('0') && parts[2].len() == 4,
        "m/d/yyyy: {text}"
    );
    // Ctrl+Shift+; inside the editor appends the time at the caret.
    ui.key(Key::Space);
    ui.type_text(" ");
    ui.key_mod(cmd_shift(), Key::Semicolon);
    let text = ui.editor_text().expect("editing");
    assert!(text.ends_with(" AM") || text.ends_with(" PM"), "{text}");
    ui.key(Key::Enter);
    ui.settle();
    assert!(ui.app().grid.editor.is_none());
    assert_eq!(ui.edit_text(2, 3), text);
}

#[test]
fn f4_toggles_reference_anchoring() {
    let mut ui = app(Some((1000, 12)));
    ui.select_cell(4, 4);
    ui.type_text("=A1+B2");
    ui.h.run_steps(2);
    ui.key(Key::F4);
    assert_eq!(ui.editor_text().as_deref(), Some("=A1+$B$2"));
    ui.key(Key::F4);
    assert_eq!(ui.editor_text().as_deref(), Some("=A1+B$2"));
    ui.key(Key::F4);
    ui.key(Key::F4);
    assert_eq!(ui.editor_text().as_deref(), Some("=A1+B2"));
    ui.key(Key::Escape);
    assert!(ui.app().grid.editor.is_none());
    assert_eq!(ui.active(), (4, 4));
}

#[test]
fn alt_enter_inserts_a_newline_and_enter_commits() {
    let mut ui = app(Some((1000, 12)));
    ui.select_cell(6, 3);
    ui.type_text("first");
    ui.h.run_steps(2);
    ui.key_mod(Modifiers::ALT, Key::Enter);
    ui.type_text("second");
    assert_eq!(ui.editor_text().as_deref(), Some("first\nsecond"));
    ui.key(Key::Enter);
    ui.settle();
    assert!(ui.app().grid.editor.is_none());
    assert_eq!(ui.edit_text(6, 3), "first\nsecond");
    assert_eq!(ui.active(), (7, 3));
    // Typed mode: an arrow commits and moves.
    ui.type_text("x");
    ui.h.run_steps(2);
    ui.key(Key::ArrowRight);
    ui.settle();
    assert_eq!(ui.edit_text(7, 3), "x");
    assert_eq!(ui.active(), (7, 4));
}

// ---- Find & Replace ------------------------------------------------------------------------

#[test]
fn ctrl_h_replace_all_and_replace_one() {
    let mut ui = app(Some((1000, 12)));
    ui.key_mod(cmd(), Key::H);
    ui.h.get_by_label("Replace with");
    ui.type_text("row 5 col");
    ui.settle();
    // Text cells are in columns 3, 7 and 11.
    assert_eq!(ui.app().find.hits.len(), 3);
    ui.h.get_by_label("1 of 3");
    ui.h.get_by_label("Replace with").type_text("R5");
    ui.h.run_steps(2);
    ui.h.get_by_label("Replace all").click();
    ui.settle();
    assert_eq!(ui.edit_text(5, 3), "R5 3");
    assert_eq!(ui.edit_text(5, 11), "R5 11");
    assert!(ui.h.get_all_by_label("Replaced 3 cells").count() >= 1);
    assert!(ui.app().toast_texts().contains(&"Replaced 3 cells"));
    // Undo is one step.
    let shape = ui.shape();
    ui.h.state_mut().grid.go_to(0, 0, shape);
    ui.h.state_mut().find.panel.open = false;
    ui.h.run_steps(2);
    ui.key_mod(cmd(), Key::Z);
    ui.settle();
    assert_eq!(ui.edit_text(5, 3), "row 5 col 3");

    // Replace one at a time: the current hit, then on to the next.
    ui.key_mod(cmd(), Key::H);
    ui.h.run_steps(2);
    ui.key(Key::Enter);
    ui.settle();
    assert_eq!(ui.active(), (5, 3));
    ui.h.get_by_label("Replace").click();
    ui.settle();
    assert_eq!(ui.edit_text(5, 3), "R5 3");
    assert_eq!(ui.edit_text(5, 7), "row 5 col 7");
    assert_eq!(ui.active(), (5, 7));
    ui.h.get_by_label("1 of 2");
    // No match at all.
    ui.h.state_mut().find.panel.find = "no such text".into();
    ui.h.run_steps(2);
    ui.h.get_by_label("Next").click();
    ui.settle();
    ui.h.get_by_label("No matches");
}

// ---- Sort dialog -----------------------------------------------------------------------------

#[test]
fn sort_dialog_applies_two_keys() {
    let mut ui = app(Some((1000, 12)));
    ui.h.get_by_label("Data").click();
    ui.h.run_steps(2);
    ui.h.get_by_label("Sort…").click();
    ui.h.run_steps(4);
    ui.h.get_by_label("Sort by");
    ui.h.get_by_label("Add level").click();
    ui.h.run_steps(2);
    ui.h.get_by_label("Then by");
    // First level descending: the pickers are (column, order, kind) per level.
    let combos: Vec<_> =
        ui.h.get_all_by_role(egui::accesskit::Role::ComboBox)
            .collect();
    assert_eq!(combos.len(), 6);
    combos[1].click();
    ui.h.run_steps(2);
    ui.h.get_by_label("Descending").click();
    ui.h.run_steps(2);
    ui.h.get_by_label("OK").click();
    ui.settle();
    assert!(ui.h.query_by_label("Then by").is_none());
    assert!(ui.app().host().unwrap().view_active());
    assert_eq!(ui.app().grid.sort_mark, Some((0, true)));
    // Column A descending: 999 * 12 / 4 first; blanks last, ordered by column B among them.
    assert_eq!(ui.value(0, 0), Value::Number(2997.0));
    let n = ui.shape().rows;
    assert_eq!(ui.value(n - 1, 0), Value::Empty);
    let b = |ui: &Ui, r| match ui.value(r, 1) {
        Value::Number(x) => x,
        v => panic!("{v:?}"),
    };
    let blanks = (0..1000u64).filter(|r| r % 11 == 0).count() as u64;
    let first_blank = n - blanks;
    assert_eq!(ui.value(first_blank, 0), Value::Empty);
    assert!(b(&ui, first_blank) < b(&ui, first_blank + 1));
}

// ---- Clipboard -------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct FakeClip(Arc<Mutex<ClipState>>);

/// (every `(tsv, html)` put, the HTML-as-TSV the next paste returns)
type ClipState = (Vec<(String, String)>, Option<String>);

impl SystemClipboard for FakeClip {
    fn put(&mut self, _ctx: &egui::Context, tsv: &str, html: &str) {
        self.0.lock().unwrap().0.push((tsv.into(), html.into()));
    }
    fn paste_html_as_tsv(&mut self) -> Option<String> {
        self.0.lock().unwrap().1.clone()
    }
}

#[test]
fn clipboard_puts_html_and_prefers_html_on_paste() {
    let mut ui = app(Some((1000, 12)));
    let clip = FakeClip::default();
    ui.h.state_mut().set_clipboard(Box::new(clip.clone()));
    ui.range(1, 3, 2, 3);
    ui.h.input_mut().events.push(Event::Copy);
    ui.settle();
    {
        let st = clip.0.lock().unwrap();
        let (tsv, html) = st.0.last().expect("copied");
        assert_eq!(tsv, "row 1 col 3\r\nrow 2 col 3\r\n");
        assert!(
            html.contains("<table") && html.contains("row 2 col 3"),
            "{html}"
        );
    }
    clip.0.lock().unwrap().1 = Some("from\thtml\r\n".into());
    ui.select_cell(40, 0);
    ui.h.input_mut().events.push(Event::Paste("plain".into()));
    ui.settle();
    assert_eq!(ui.edit_text(40, 0), "from");
    assert_eq!(ui.edit_text(40, 1), "html");
}

// ---- File menu and drag-and-drop -----------------------------------------------------------

#[test]
fn open_recent_prunes_missing_files() {
    let dir = tempfile::tempdir().unwrap();
    let kept = dir.path().join("kept.csv");
    std::fs::write(&kept, "a,b\n1,2\n").unwrap();
    let gone: PathBuf = dir.path().join("gone.csv");
    let mut ui = harness(AppOptions {
        settings: Settings {
            recent: vec![gone, kept.clone()],
            ..Settings::default()
        },
        ..AppOptions::default()
    });
    ui.h.get_by_label("File").click();
    ui.h.run_steps(2);
    ui.h.get_by_label("Open Recent").hover();
    ui.h.run_steps(2);
    ui.h.get_by_label("Open Recent").click();
    ui.h.run_steps(2);
    assert_eq!(ui.app().settings.recent, vec![kept]);
    assert!(ui.h.get_all_by_label("kept.csv").count() >= 1);
    ui.h.get_by_label("Clear recent files");
}

#[test]
fn dropping_several_files_opens_the_first() {
    let mut ui = app(None);
    let dir = tempfile::tempdir().unwrap();
    for name in ["one.csv", "two.csv"] {
        ui.h.input_mut().dropped_files.push(egui::DroppedFile {
            path: Some(dir.path().join(name)),
            ..Default::default()
        });
    }
    ui.h.run_steps(3);
    let toasts = ui.app().toast_texts().join(" | ");
    assert!(toasts.contains("only the first (one.csv)"), "{toasts}");
    assert!(!toasts.contains("two.csv"), "{toasts}");
}

// ---- Menus -----------------------------------------------------------------------------------

#[test]
fn edit_menu_shows_shortcuts_and_runs_commands() {
    let mut ui = app(Some((1000, 12)));
    ui.select_cell(5, 2);
    ui.h.get_by_label("Edit").click();
    ui.h.run_steps(2);
    for item in [
        "Undo",
        "Redo",
        "Cut",
        "Copy",
        "Paste",
        "Fill Down",
        "Fill Right",
        "Find…",
        "Replace…",
        "Go To…",
        "Insert…",
        "Delete…",
    ] {
        ui.h.get_by_label_contains(item);
    }
    let above = ui.edit_text(4, 2);
    ui.h.get_by_label_contains("Fill Down").click();
    ui.settle();
    assert_eq!(ui.edit_text(5, 2), above);
    // Ctrl+Shift+L toggles the filter: opens the dialog, and clears an active sort/filter.
    ui.key_mod(cmd_shift(), Key::L);
    ui.h.get_by_label("Filter");
    ui.key(Key::Escape);
    ui.h.state_mut()
        .grid_action(vg_app::grid_view::GridAction::Sort {
            col: 0,
            descending: true,
        });
    ui.settle();
    assert!(ui.app().host().unwrap().view_active());
    ui.key_mod(cmd_shift(), Key::L);
    ui.settle();
    assert!(!ui.app().host().unwrap().view_active());
}
