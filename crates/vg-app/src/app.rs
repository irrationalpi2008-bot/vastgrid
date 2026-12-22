//! The application shell: menu bar, formula bar, find bar, grid, stats panel, status bar,
//! dialogs and toasts. Presentation and wiring only; all data work goes through
//! [`DocumentHost`] and [`ViewportService`].
use crate::args::Args;
use crate::filter::{FilterDialog, FilterOutcome};
use crate::fmt::{group_digits, short_number};
use crate::grid_view::{selected_ranges, GridAction, GridView, Palette};
use crate::host::{DemoHost, DocumentHost, HostEvent, SaveKind};
use crate::notifier::EguiNotifier;
use crate::settings::{Settings, ThemeChoice};
use egui::{vec2, Color32, Context, Key, KeyboardShortcut, Modifiers, RichText};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{a1, parse_a1, CellRange, CellRef, Col, ColumnStats, RangeSummary, SearchQuery};
use vg_core::{Notifier, SortKey, SortKind};
use vg_grid::{Cursor, ViewportService};

const SC_OPEN: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::O);
const SC_SAVE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::S);
const SC_FIND: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::F);
const SC_GOTO: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::G);
const SC_UNDO: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Z);
const SC_REDO: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Y);
const SC_REDO2: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::Z);
const TOAST_TIME: Duration = Duration::from_secs(5);
/// Demo sizes offered in the UI.
pub const DEMO_BIG: (u64, Col) = (100_000_000, 30);
pub const DEMO_SMALL: (u64, Col) = (1_000_000, 26);

/// Startup configuration.
#[derive(Clone, Debug, Default)]
pub struct AppOptions {
    pub args: Args,
    pub settings: Settings,
    /// Where settings are saved on exit (`None` in tests).
    pub settings_path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
enum OpenReq {
    Demo(u64, Col),
    File(PathBuf),
}

/// A pending cut: the clipboard copy is being built, or is on the clipboard and the next paste
/// of that text moves the cells.
#[derive(Clone, Debug)]
enum Cut {
    Copying(CellRange),
    Ready { range: CellRange, text: String },
}

/// Whether pasted text is the text we put on the clipboard (platforms may rewrite line ends).
fn same_clipboard(ours: &str, pasted: &str) -> bool {
    let norm = |s: &str| s.replace("\r\n", "\n").trim_end_matches('\n').to_owned();
    norm(ours) == norm(pasted)
}

#[derive(Clone, Debug)]
struct Toast {
    text: String,
    error: bool,
    until: Instant,
}

/// Find bar state (Ctrl+F).
#[derive(Default)]
pub struct FindBar {
    pub open: bool,
    pub text: String,
    pub case_sensitive: bool,
    pub whole_cell: bool,
    pub hits: Vec<CellRef>,
    pub current: Option<usize>,
    pub searching: bool,
    searched: Option<(String, bool, bool)>,
    focus: bool,
}

struct StatsView {
    col: Col,
    name: String,
    stats: Option<Box<ColumnStats>>,
}

/// The vastgrid application.
pub struct VastgridApp {
    pub grid: GridView,
    host: Option<Box<dyn DocumentHost>>,
    svc: Option<ViewportService>,
    notifier: Option<Arc<EguiNotifier>>,
    pending_open: Option<OpenReq>,
    pub settings: Settings,
    settings_path: Option<PathBuf>,
    pub find: FindBar,
    goto: Option<(String, bool)>,
    filter: Option<FilterDialog>,
    stats: Option<StatsView>,
    summary: Option<RangeSummary>,
    /// Hash of the selected ranges and model epoch the current summary answers.
    summary_for: Option<u64>,
    toasts: Vec<Toast>,
    actions: Vec<GridAction>,
    /// Formula-bar text: (cell, ticket it answered, text). Kept while a refresh for the same
    /// cell is pending, cleared when the app itself changes data.
    formula: Option<(Cursor, u64, String)>,
    /// Outstanding edit-text request: (cell, model epoch, ticket).
    formula_req: Option<(Cursor, u64, u64)>,
    name_box: String,
    cut: Option<Cut>,
    title: String,
    applied_theme: Option<ThemeChoice>,
    index_progress: Option<f32>,
    show_about: bool,
    confirm_close: bool,
    allow_close: bool,
}

impl VastgridApp {
    pub fn new(opts: AppOptions) -> Self {
        let pending_open = match (&opts.args.file, opts.args.demo) {
            (Some(p), _) => Some(OpenReq::File(p.clone())),
            (None, Some((r, c))) => Some(OpenReq::Demo(r, c)),
            (None, None) => None,
        };
        VastgridApp {
            grid: GridView::new(),
            host: None,
            svc: None,
            notifier: None,
            pending_open,
            settings: opts.settings,
            settings_path: opts.settings_path,
            find: FindBar::default(),
            goto: None,
            filter: None,
            stats: None,
            summary: None,
            summary_for: None,
            toasts: Vec::new(),
            actions: Vec::new(),
            formula: None,
            formula_req: None,
            name_box: String::new(),
            cut: None,
            title: String::new(),
            applied_theme: None,
            index_progress: None,
            show_about: false,
            confirm_close: false,
            allow_close: false,
        }
    }

    /// The open document, if any.
    pub fn host(&self) -> Option<&dyn DocumentHost> {
        self.host.as_deref()
    }

    /// The viewport service of the open document, if any.
    pub fn service(&self) -> Option<&ViewportService> {
        self.svc.as_ref()
    }

    /// Blocks until the viewport service has answered the latest request (tests and headless
    /// screenshots only; the UI never waits).
    pub fn wait_for_fetch(&self, timeout: Duration) -> bool {
        match &self.svc {
            Some(s) => s.wait_for(self.grid.last_gen, timeout),
            None => true,
        }
    }

    /// Queues opening the demo table.
    pub fn open_demo(&mut self, rows: u64, cols: Col) {
        self.pending_open = Some(OpenReq::Demo(rows, cols));
    }

    /// Queues opening a file.
    pub fn open_path(&mut self, path: PathBuf) {
        self.pending_open = Some(OpenReq::File(path));
    }

    /// Recent toast texts (tests).
    pub fn toast_texts(&self) -> Vec<&str> {
        self.toasts.iter().map(|t| t.text.as_str()).collect()
    }

    fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toasts.push(Toast {
            text: text.into(),
            error,
            until: Instant::now() + TOAST_TIME,
        });
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    fn notifier(&mut self, ctx: &Context) -> Arc<EguiNotifier> {
        self.notifier
            .get_or_insert_with(|| Arc::new(EguiNotifier::new(ctx.clone())))
            .clone()
    }

    fn install(&mut self, host: Box<dyn DocumentHost>, ctx: &Context) {
        let notify: Arc<dyn Notifier> = self.notifier(ctx);
        self.svc = None; // detaches the old worker (it exits once its fetch returns)
        self.svc = Some(ViewportService::new(host.grid(), notify));
        self.host = Some(host);
        self.grid.reset();
        self.find.hits.clear();
        self.find.current = None;
        self.find.searched = None;
        self.stats = None;
        self.summary = None;
        self.summary_for = None;
        self.formula = None;
        self.formula_req = None;
        self.cut = None;
        self.index_progress = None;
        ctx.memory_mut(|m| m.request_focus(GridView::id()));
    }

    /// The rows under view coordinates moved (sort, filter, clear): anything that remembers a
    /// view row is now stale.
    fn view_changed(&mut self) {
        let shape = self.shape();
        self.grid.sel.clamp(shape);
        self.grid.vp.clamp(&self.grid.metrics, shape);
        self.formula = None;
        self.formula_req = None;
        self.summary_for = None;
        self.find.hits.clear();
        self.find.current = None;
        self.find.searched = None;
        self.cut = None;
        if self.grid.editor.is_some() {
            self.grid.cancel_edit();
            self.toast(
                "The rows changed order while you were editing; the edit was not applied.",
                true,
            );
        }
    }

    fn process_open(&mut self, ctx: &Context) {
        let Some(req) = self.pending_open.take() else {
            return;
        };
        match req {
            OpenReq::Demo(rows, cols) => {
                let host = DemoHost::new(rows, cols, self.notifier(ctx));
                self.install(Box::new(host), ctx);
            }
            OpenReq::File(path) => self.open_file(&path, ctx),
        }
    }

    #[cfg(feature = "doc")]
    fn open_file(&mut self, path: &Path, ctx: &Context) {
        match crate::host::doc::DocHost::open(path, self.notifier(ctx)) {
            Ok(h) => {
                self.install(Box::new(h), ctx);
                self.settings.add_recent(path);
                self.save_settings();
            }
            Err(e) => self.toast(format!("Could not open {}: {e}", path.display()), true),
        }
    }

    #[cfg(not(feature = "doc"))]
    fn open_file(&mut self, path: &Path, _ctx: &Context) {
        self.toast(
            format!(
                "Can't open {}: this build has no file support (built without the `doc` \
                 feature). Try the demo table instead.",
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into()
                ),
            ),
            true,
        );
    }

    fn save_settings(&self) {
        if let Some(p) = &self.settings_path {
            let _ = self.settings.save(p);
        }
    }

    fn apply_theme(&mut self, ctx: &Context) {
        if self.applied_theme == Some(self.settings.theme) {
            return;
        }
        self.applied_theme = Some(self.settings.theme);
        ctx.set_theme(match self.settings.theme {
            ThemeChoice::System => egui::ThemePreference::System,
            ThemeChoice::Light => egui::ThemePreference::Light,
            ThemeChoice::Dark => egui::ThemePreference::Dark,
        });
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let accent = Palette::new(theme == egui::Theme::Dark).accent;
            ctx.style_mut_of(theme, |s| {
                s.spacing.item_spacing = vec2(8.0, 5.0);
                s.spacing.button_padding = vec2(8.0, 3.0);
                s.visuals.selection.bg_fill = accent.gamma_multiply(0.35);
                s.visuals.selection.stroke.color = accent;
                s.visuals.hyperlink_color = accent;
                s.visuals.window_corner_radius = egui::CornerRadius::same(8);
                s.visuals.menu_corner_radius = egui::CornerRadius::same(6);
                s.visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(4);
                s.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(4);
                s.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(4);
                s.visuals.widgets.active.corner_radius = egui::CornerRadius::same(4);
            });
        }
    }

    fn shape(&self) -> vg_core::Shape {
        self.svc
            .as_ref()
            .map(|s| s.model().shape())
            .unwrap_or_default()
    }

    /// Runs one frame of the UI (called by eframe and by the UI tests).
    pub fn ui(&mut self, ctx: &Context) {
        self.notifier(ctx);
        self.apply_theme(ctx);
        self.process_open(ctx);
        self.poll(ctx);
        self.global_shortcuts(ctx);
        self.dropped_files(ctx);
        self.close_guard(ctx);
        let pal = Palette::new(ctx.style().visuals.dark_mode);

        self.menu_bar(ctx);
        if self.host.is_some() {
            self.formula_bar(ctx);
            if self.find.open {
                self.find_bar(ctx);
            }
        }
        self.status_bar(ctx, &pal);
        if self.stats.is_some() {
            self.stats_panel(ctx, &pal);
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(pal.bg))
            .show(ctx, |ui| {
                if let (Some(svc), Some(host)) = (&self.svc, &self.host) {
                    let rect = ui.available_rect_before_wrap();
                    let edge = |c: Cursor, k| host.data_edge(c, k);
                    self.grid
                        .show(ui, rect, svc, &edge, &pal, &mut self.actions);
                } else {
                    self.empty_state(ui);
                }
            });
        self.dialogs(ctx);
        self.show_toasts(ctx);
        self.apply_actions(ctx);
        self.request_summary(ctx);
        self.update_title(ctx);
        self.track_window(ctx);
        let busy = self.host.as_ref().is_some_and(|h| h.job_status().is_some());
        if busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn poll(&mut self, ctx: &Context) {
        let Some(host) = &mut self.host else {
            return;
        };
        let mut pending_view = false;
        for ev in host.poll() {
            match ev {
                HostEvent::ViewChanged => pending_view = true,
                HostEvent::Stats { col, stats } => {
                    if let Some(sv) = &mut self.stats {
                        if sv.col == col {
                            sv.stats = Some(stats);
                        }
                    }
                }
                HostEvent::Summary(s) => self.summary = Some(s),
                HostEvent::SearchHits { hits, done } => {
                    self.find.hits.extend(hits);
                    self.find.searching = !done;
                    if self.find.current.is_none() && !self.find.hits.is_empty() {
                        self.find.current = Some(0);
                        let h = self.find.hits[0];
                        let shape = self.shape();
                        self.grid.go_to(h.row, h.col, shape);
                    }
                }
                HostEvent::Copied(text) => {
                    let cells = text.matches('\t').count() + text.matches('\n').count();
                    if let Some(Cut::Copying(range)) = self.cut.take() {
                        // Excel semantics: the source is cleared when the cut is pasted.
                        self.cut = Some(Cut::Ready {
                            range,
                            text: text.clone(),
                        });
                        self.toast("Cut: paste to move the cells", false);
                    } else if cells > 1000 {
                        self.toast("Copied to the clipboard", false);
                    }
                    ctx.copy_text(text);
                }
                HostEvent::Replaced(n) => {
                    self.toast(format!("Replaced {n} cells"), false);
                }
                HostEvent::Saved(p) => {
                    self.toast(format!("Saved {}", p.display()), false);
                }
                HostEvent::IndexProgress(f) => {
                    self.index_progress = (f < 1.0).then_some(f);
                }
                HostEvent::Error(e) => {
                    // A failed copy job cannot complete a pending cut.
                    if matches!(self.cut, Some(Cut::Copying(_))) {
                        self.cut = None;
                    }
                    self.toasts.push(Toast {
                        text: e,
                        error: true,
                        until: Instant::now() + TOAST_TIME,
                    });
                }
            }
        }
        if pending_view {
            self.view_changed();
        }
    }

    fn text_focus(ctx: &Context) -> bool {
        ctx.memory(|m| m.focused())
            .is_some_and(|id| id != GridView::id())
    }

    fn global_shortcuts(&mut self, ctx: &Context) {
        if ctx.input_mut(|i| i.consume_shortcut(&SC_OPEN)) {
            self.open_dialog();
        }
        if ctx.input_mut(|i| i.consume_shortcut(&SC_SAVE)) {
            self.save_dialog(SaveKind::Csv);
        }
        if self.host.is_none() {
            return;
        }
        if ctx.input_mut(|i| i.consume_shortcut(&SC_FIND)) {
            self.find.open = true;
            self.find.focus = true;
        }
        if ctx.input_mut(|i| i.consume_shortcut(&SC_GOTO)) {
            self.goto = Some((String::new(), true));
        }
        if Self::text_focus(ctx) {
            return; // text fields have their own undo
        }
        if ctx.input_mut(|i| i.consume_shortcut(&SC_REDO2) || i.consume_shortcut(&SC_REDO)) {
            self.redo();
        } else if ctx.input_mut(|i| i.consume_shortcut(&SC_UNDO)) {
            self.undo();
        }
    }

    fn undo(&mut self) {
        if let Some(h) = &mut self.host {
            if !h.undo() {
                self.toast("Nothing to undo", false);
            }
            self.formula = None;
            self.cut = None;
        }
    }

    fn redo(&mut self) {
        if let Some(h) = &mut self.host {
            if !h.redo() {
                self.toast("Nothing to redo", false);
            }
            self.formula = None;
            self.cut = None;
        }
    }

    fn open_dialog(&mut self) {
        if let Some(p) = rfd::FileDialog::new()
            .add_filter("Spreadsheets", &["csv", "tsv", "txt", "xlsx"])
            .add_filter("All files", &["*"])
            .pick_file()
        {
            self.pending_open = Some(OpenReq::File(p));
        }
    }

    fn save_dialog(&mut self, kind: SaveKind) {
        let Some(host) = &mut self.host else {
            return;
        };
        let (name, ext) = match kind {
            SaveKind::Csv => ("CSV", "csv"),
            SaveKind::Xlsx => ("Excel workbook", "xlsx"),
        };
        let stem = host
            .path()
            .and_then(|p| p.file_stem())
            .map_or_else(|| "vastgrid".to_string(), |s| s.to_string_lossy().into());
        if let Some(p) = rfd::FileDialog::new()
            .add_filter(name, &[ext])
            .set_file_name(format!("{stem}.{ext}"))
            .save_file()
        {
            host.save(&p, kind);
        }
    }

    fn dropped_files(&mut self, ctx: &Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()));
        if let Some(p) = dropped {
            self.pending_open = Some(OpenReq::File(p));
            ctx.request_repaint();
        }
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if hovering {
            let screen = ctx.screen_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("drop-overlay"),
            ));
            painter.rect_filled(screen, 0.0, Color32::from_black_alpha(140));
            painter.text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                "Drop to open",
                egui::FontId::proportional(28.0),
                Color32::WHITE,
            );
        }
    }

    fn close_guard(&mut self, ctx: &Context) {
        let requested = ctx.input(|i| i.viewport().close_requested());
        if requested && !self.allow_close && self.host.as_ref().is_some_and(|h| h.is_dirty()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm_close = true;
        }
    }

    fn menu_bar(&mut self, ctx: &Context) {
        egui::TopBottomPanel::top("menu").show(ctx, |ui| {
            egui::menu::bar(ui, |ui| {
                let has_doc = self.host.is_some();
                ui.menu_button("File", |ui| {
                    if ui
                        .add(
                            egui::Button::new("Open…").shortcut_text(ctx.format_shortcut(&SC_OPEN)),
                        )
                        .clicked()
                    {
                        ui.close_menu();
                        self.open_dialog();
                    }
                    ui.menu_button("Open Recent", |ui| {
                        if self.settings.recent.is_empty() {
                            ui.weak("No recent files");
                        }
                        let mut chosen = None;
                        for p in &self.settings.recent {
                            let name = p.file_name().map_or_else(
                                || p.display().to_string(),
                                |n| n.to_string_lossy().into(),
                            );
                            if ui
                                .button(name)
                                .on_hover_text(p.display().to_string())
                                .clicked()
                            {
                                chosen = Some(p.clone());
                            }
                        }
                        if !self.settings.recent.is_empty() {
                            ui.separator();
                            if ui.button("Clear recent files").clicked() {
                                self.settings.recent.clear();
                                self.save_settings();
                                ui.close_menu();
                            }
                        }
                        if let Some(p) = chosen {
                            ui.close_menu();
                            self.pending_open = Some(OpenReq::File(p));
                        }
                    });
                    ui.menu_button("Open Demo", |ui| {
                        if ui.button("1,000,000 rows × 26 columns").clicked() {
                            ui.close_menu();
                            self.open_demo(DEMO_SMALL.0, DEMO_SMALL.1);
                        }
                        if ui.button("100,000,000 rows × 30 columns").clicked() {
                            ui.close_menu();
                            self.open_demo(DEMO_BIG.0, DEMO_BIG.1);
                        }
                    });
                    ui.separator();
                    if ui
                        .add_enabled(
                            has_doc,
                            egui::Button::new("Save As CSV…")
                                .shortcut_text(ctx.format_shortcut(&SC_SAVE)),
                        )
                        .clicked()
                    {
                        ui.close_menu();
                        self.save_dialog(SaveKind::Csv);
                    }
                    if ui
                        .add_enabled(has_doc, egui::Button::new("Save As Excel Workbook…"))
                        .clicked()
                    {
                        ui.close_menu();
                        self.save_dialog(SaveKind::Xlsx);
                    }
                    ui.separator();
                    if ui.button("Exit").clicked() {
                        ui.close_menu();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
                ui.menu_button("Edit", |ui| {
                    ui.add_enabled_ui(has_doc, |ui| {
                        if ui
                            .add(
                                egui::Button::new("Undo")
                                    .shortcut_text(ctx.format_shortcut(&SC_UNDO)),
                            )
                            .clicked()
                        {
                            ui.close_menu();
                            self.undo();
                        }
                        if ui
                            .add(
                                egui::Button::new("Redo")
                                    .shortcut_text(ctx.format_shortcut(&SC_REDO)),
                            )
                            .clicked()
                        {
                            ui.close_menu();
                            self.redo();
                        }
                        ui.separator();
                        if ui.button("Cut").clicked() {
                            ui.close_menu();
                            self.actions.push(GridAction::Cut);
                        }
                        if ui.button("Copy").clicked() {
                            ui.close_menu();
                            self.actions.push(GridAction::Copy);
                        }
                        if ui.button("Paste").clicked() {
                            ui.close_menu();
                            ctx.memory_mut(|m| m.request_focus(GridView::id()));
                            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                        }
                        if ui.button("Clear Contents").clicked() {
                            ui.close_menu();
                            self.actions
                                .push(GridAction::Clear(selected_ranges(&self.grid.sel)));
                        }
                        ui.separator();
                        if ui.button("Select All").clicked() {
                            ui.close_menu();
                            let shape = self.shape();
                            self.grid.sel.select_all(shape);
                        }
                        if ui
                            .add(
                                egui::Button::new("Find…")
                                    .shortcut_text(ctx.format_shortcut(&SC_FIND)),
                            )
                            .clicked()
                        {
                            ui.close_menu();
                            self.find.open = true;
                            self.find.focus = true;
                        }
                        if ui
                            .add(
                                egui::Button::new("Go To…")
                                    .shortcut_text(ctx.format_shortcut(&SC_GOTO)),
                            )
                            .clicked()
                        {
                            ui.close_menu();
                            self.goto = Some((String::new(), true));
                        }
                    });
                });
                ui.menu_button("View", |ui| {
                    ui.label(RichText::new("Theme").weak());
                    let mut theme = self.settings.theme;
                    ui.radio_value(&mut theme, ThemeChoice::System, "Follow system");
                    ui.radio_value(&mut theme, ThemeChoice::Light, "Light");
                    ui.radio_value(&mut theme, ThemeChoice::Dark, "Dark");
                    if theme != self.settings.theme {
                        self.settings.theme = theme;
                        self.save_settings();
                    }
                    ui.separator();
                    ui.add_enabled_ui(has_doc, |ui| {
                        let mut frozen = self.grid.metrics.frozen_cols > 0;
                        if ui.checkbox(&mut frozen, "Freeze first column").changed() {
                            self.grid.metrics.frozen_cols = u32::from(frozen);
                            let f = self.grid.metrics.frozen_cols;
                            self.grid.vp.first_col = self.grid.vp.first_col.max(f);
                        }
                        let mut show = self.stats.is_some();
                        if ui.checkbox(&mut show, "Column statistics").changed() {
                            if show {
                                let col = self.grid.sel.active.col;
                                self.actions.push(GridAction::Stats(col));
                            } else {
                                self.stats = None;
                            }
                        }
                        if ui.button("Reset column widths").clicked() {
                            self.grid.metrics.col_w.clear();
                            ui.close_menu();
                        }
                    });
                });
                ui.menu_button("Help", |ui| {
                    if ui.button("About vastgrid").clicked() {
                        ui.close_menu();
                        self.show_about = true;
                    }
                });
            });
        });
    }

    fn formula_bar(&mut self, ctx: &Context) {
        let shape = self.shape();
        let active = self.grid.sel.active;
        // The viewport worker answers edit-text requests: the UI thread never reads the model.
        // Ask again when the cell or the model's epoch changes; keep showing the last answer
        // for the same cell meanwhile (a file still indexing changes its epoch constantly).
        if let (Some(svc), true) = (&self.svc, shape.rows > 0) {
            let epoch = svc.model().epoch();
            if self
                .formula_req
                .is_none_or(|(c, e, _)| (c, e) != (active, epoch))
            {
                let ticket = svc.request_edit_text(active.row, active.col);
                self.formula_req = Some((active, epoch, ticket));
            }
            if let Some((c, _, ticket)) = self.formula_req {
                let have = self
                    .formula
                    .as_ref()
                    .is_some_and(|f| (f.0, f.1) == (c, ticket));
                if !have {
                    if let Some(t) = svc.edit_text(c.row, c.col, ticket) {
                        self.formula = Some((c, ticket, t.to_string()));
                    }
                }
            }
        }
        let fresh_formula = self
            .formula
            .as_ref()
            .filter(|(c, _, _)| *c == active)
            .map(|f| f.2.clone());
        let name_id = egui::Id::new("vastgrid-name-box");
        let bar_id = egui::Id::new("vastgrid-formula-bar");
        egui::TopBottomPanel::top("formula").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                if !ctx.memory(|m| m.has_focus(name_id)) {
                    let (a, b) = self.grid.sel.bounds();
                    self.name_box = if a == b || shape.rows == 0 {
                        a1(active.row, active.col)
                    } else {
                        format!("{}:{}", a1(a.row, a.col), a1(b.row, b.col))
                    };
                }
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.name_box)
                        .id(name_id)
                        .desired_width(110.0)
                        .font(egui::TextStyle::Monospace),
                );
                r.clone()
                    .on_hover_text("Name box: type a cell like B12 and press Enter");
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    let target = self.name_box.trim().to_string();
                    self.go_to_text(&target);
                    ctx.memory_mut(|m| m.request_focus(GridView::id()));
                }
                ui.separator();
                ui.label(RichText::new("fx").italics().weak());
                let width = ui.available_width();
                let resp = match &mut self.grid.editor {
                    Some(ed) => ui.add(
                        egui::TextEdit::singleline(&mut ed.text)
                            .id(bar_id)
                            .desired_width(width),
                    ),
                    None => {
                        // Until the worker has answered for this cell the bar is read-only, so
                        // an edit can never start from a blank stand-in for the real text.
                        let ready = fresh_formula.is_some();
                        let original = fresh_formula.unwrap_or_default();
                        let mut text = original.clone();
                        let r = ui.add_enabled(
                            ready,
                            egui::TextEdit::singleline(&mut text)
                                .id(bar_id)
                                .desired_width(width),
                        );
                        if r.gained_focus() || r.changed() {
                            self.grid.begin_edit(text, false);
                            if let Some(ed) = &mut self.grid.editor {
                                ed.initial = Some(original);
                            }
                        }
                        r
                    }
                };
                if resp.lost_focus() && self.grid.editor.is_some() {
                    let (enter, esc, tab) = ui.input(|i| {
                        (
                            i.key_pressed(Key::Enter),
                            i.key_pressed(Key::Escape),
                            i.key_pressed(Key::Tab),
                        )
                    });
                    if esc {
                        self.grid.cancel_edit();
                    } else if enter || tab {
                        let (dr, dc) = if tab { (0, 1) } else { (1, 0) };
                        self.grid.commit_edit(dr, dc, shape, &mut self.actions);
                    }
                    if self.grid.editor.is_none() {
                        ctx.memory_mut(|m| m.request_focus(GridView::id()));
                    }
                }
            });
            ui.add_space(2.0);
        });
    }

    /// Go to "B12", "B12:C20" (selects the range) or a row number.
    fn go_to_text(&mut self, text: &str) {
        let shape = self.shape();
        let t = text.trim();
        if let Some((a, b)) = t.split_once(':') {
            if let (Some(a), Some(b)) = (parse_a1(a), parse_a1(b)) {
                self.grid.go_to(a.row, a.col, shape);
                self.grid.sel.active = Cursor::new(
                    b.row.min(shape.rows.saturating_sub(1)),
                    b.col.min(shape.cols.saturating_sub(1)),
                );
                return;
            }
        }
        if let Some(r) = parse_a1(t) {
            self.grid.go_to(r.row, r.col, shape);
            return;
        }
        let digits: String = t.chars().filter(|c| *c != ',' && *c != '_').collect();
        if let Ok(n) = digits.parse::<u64>() {
            if n >= 1 {
                let col = self.grid.sel.active.col;
                self.grid.go_to(n - 1, col, shape);
                return;
            }
        }
        self.toast(format!("“{t}” is not a cell reference or row number"), true);
    }

    fn find_bar(&mut self, ctx: &Context) {
        egui::TopBottomPanel::top("find").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label("Find");
                let id = egui::Id::new("vastgrid-find");
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.find.text)
                        .id(id)
                        .hint_text("Search all cells")
                        .desired_width(240.0),
                );
                if self.find.focus {
                    r.request_focus();
                    self.find.focus = false;
                }
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                let shift = ui.input(|i| i.modifiers.shift);
                ui.checkbox(&mut self.find.case_sensitive, "Match case");
                ui.checkbox(&mut self.find.whole_cell, "Whole cell");
                let key = (
                    self.find.text.clone(),
                    self.find.case_sensitive,
                    self.find.whole_cell,
                );
                let fresh = self.find.searched.as_ref() == Some(&key);
                let prev = ui
                    .button("▲")
                    .on_hover_text("Previous match (Shift+Enter)")
                    .clicked();
                let next = ui.button("▼").on_hover_text("Next match (Enter)").clicked();
                if (enter || next || prev) && !fresh && !self.find.text.is_empty() {
                    self.find.hits.clear();
                    self.find.current = None;
                    self.find.searching = true;
                    self.find.searched = Some(key);
                    if let Some(h) = &mut self.host {
                        h.search(SearchQuery {
                            needle: self.find.text.clone(),
                            case_sensitive: self.find.case_sensitive,
                            whole_cell: self.find.whole_cell,
                            col: None,
                        });
                    }
                } else if (enter || next || prev) && fresh && !self.find.hits.is_empty() {
                    let n = self.find.hits.len();
                    let back = prev || (enter && shift);
                    let cur = self.find.current.unwrap_or(0);
                    let i = if back {
                        (cur + n - 1) % n
                    } else {
                        (cur + 1) % n
                    };
                    self.find.current = Some(i);
                    let h = self.find.hits[i];
                    let shape = self.shape();
                    self.grid.go_to(h.row, h.col, shape);
                    if enter {
                        r.request_focus();
                    }
                }
                if self.find.searching {
                    ui.spinner();
                    ui.weak("Searching…");
                } else if self.find.searched.is_some() {
                    let n = self.find.hits.len();
                    let more = if n >= crate::host::DEMO_SEARCH_LIMIT {
                        "+"
                    } else {
                        ""
                    };
                    if n == 0 {
                        ui.weak("No results");
                    } else {
                        ui.weak(format!(
                            "{} of {}{more}",
                            self.find.current.map_or(0, |c| c + 1),
                            group_digits(n as u64)
                        ));
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("✕").on_hover_text("Close (Esc)").clicked()
                        || (ctx.memory(|m| m.has_focus(id))
                            && ui.input(|i| i.key_pressed(Key::Escape)))
                    {
                        self.find.open = false;
                        ctx.memory_mut(|m| m.request_focus(GridView::id()));
                    }
                });
            });
            ui.add_space(2.0);
        });
    }

    fn status_bar(&mut self, ctx: &Context, pal: &Palette) {
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let Some(svc) = &self.svc else {
                    ui.weak("Ready");
                    return;
                };
                let shape = svc.model().shape();
                let approx = if shape.rows_exact { "" } else { "~" };
                ui.label(format!(
                    "{approx}{} rows × {} columns",
                    group_digits(shape.rows),
                    group_digits(shape.cols as u64)
                ));
                if self.host.as_ref().is_some_and(|h| h.view_active()) {
                    ui.label(RichText::new("sorted / filtered").color(pal.accent));
                }
                if let Some(f) = self.index_progress {
                    ui.add(
                        egui::ProgressBar::new(f)
                            .desired_width(120.0)
                            .text(format!("Indexing {:.0}%", f * 100.0)),
                    );
                }
                let status = self.host.as_ref().and_then(|h| h.job_status());
                if let Some(js) = status {
                    ui.separator();
                    ui.spinner();
                    match js.fraction {
                        Some(f) => {
                            ui.add(egui::ProgressBar::new(f).desired_width(140.0).text(format!(
                                "{} {:.0}%",
                                js.label,
                                f * 100.0
                            )));
                        }
                        None => {
                            ui.label(js.label);
                        }
                    }
                    if ui.small_button("Cancel").clicked() {
                        if let Some(h) = &mut self.host {
                            h.cancel_jobs();
                        }
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.grid.sel.cell_count() > 1 {
                        if let Some(s) = &self.summary {
                            let pre = if s.approximate { "≈ " } else { "" };
                            if s.numeric > 0 {
                                ui.label(format!("{pre}Sum: {}", short_number(s.sum)));
                                ui.label(format!(
                                    "{pre}Average: {}",
                                    short_number(s.sum / s.numeric as f64)
                                ));
                            }
                            ui.label(format!("{pre}Count: {}", group_digits(s.count)));
                        }
                    }
                });
            });
        });
    }

    fn stats_panel(&mut self, ctx: &Context, pal: &Palette) {
        let mut close = false;
        egui::SidePanel::right("stats")
            .default_width(290.0)
            .min_width(220.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.strong("Column statistics");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("✕").clicked() {
                            close = true;
                        }
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if let Some(sv) = &self.stats {
                        crate::stats_panel::show(ui, &sv.name, sv.stats.as_deref(), pal.accent);
                    }
                });
            });
        if close {
            self.stats = None;
        }
    }

    fn empty_state(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.22).max(16.0));
            ui.label(RichText::new("vastgrid").size(34.0).strong());
            ui.label(
                RichText::new("Open huge CSV and Excel files instantly")
                    .size(15.0)
                    .weak(),
            );
            ui.add_space(18.0);
            let w = 260.0;
            if ui
                .add_sized(
                    [w, 32.0],
                    egui::Button::new(RichText::new("Open file…").size(14.0)),
                )
                .clicked()
            {
                self.open_dialog();
            }
            ui.add_space(4.0);
            if ui
                .add_sized([w, 30.0], egui::Button::new("Open demo: 100,000,000 rows"))
                .clicked()
            {
                self.open_demo(DEMO_BIG.0, DEMO_BIG.1);
            }
            ui.add_space(4.0);
            if ui
                .add_sized([w, 30.0], egui::Button::new("Open demo: 1,000,000 rows"))
                .clicked()
            {
                self.open_demo(DEMO_SMALL.0, DEMO_SMALL.1);
            }
            ui.add_space(14.0);
            ui.weak("or drop a CSV, TSV or XLSX file here");
            if !self.settings.recent.is_empty() {
                ui.add_space(18.0);
                ui.label(RichText::new("Recent").strong());
                let mut chosen = None;
                for p in self.settings.recent.iter().take(6) {
                    let name = p
                        .file_name()
                        .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into());
                    if ui
                        .link(name)
                        .on_hover_text(p.display().to_string())
                        .clicked()
                    {
                        chosen = Some(p.clone());
                    }
                }
                if let Some(p) = chosen {
                    self.pending_open = Some(OpenReq::File(p));
                }
            }
        });
    }

    fn dialogs(&mut self, ctx: &Context) {
        if let Some((text, focus)) = &mut self.goto {
            let mut open = true;
            let mut go = false;
            egui::Window::new("Go To")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 80.0))
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label("Cell reference (B12), range (A1:C9) or row number:");
                    let r = ui.add(egui::TextEdit::singleline(text).desired_width(240.0));
                    if *focus {
                        // Repeat until it sticks: a new window is invisible for one frame.
                        r.request_focus();
                        *focus = !r.has_focus();
                    }
                    if (r.lost_focus() || r.has_focus()) && ui.input(|i| i.key_pressed(Key::Enter))
                    {
                        go = true;
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Go").clicked() {
                            go = true;
                        }
                    });
                });
            let esc = ctx.input(|i| i.key_pressed(Key::Escape));
            if go {
                let t = text.clone();
                self.goto = None;
                self.go_to_text(&t);
                ctx.memory_mut(|m| m.request_focus(GridView::id()));
            } else if !open || esc {
                self.goto = None;
                ctx.memory_mut(|m| m.request_focus(GridView::id()));
            }
        }
        if let Some(dlg) = &mut self.filter {
            let mut open = true;
            let mut outcome = FilterOutcome::Open;
            egui::Window::new("Filter")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 80.0))
                .open(&mut open)
                .show(ctx, |ui| outcome = dlg.ui(ui));
            match outcome {
                FilterOutcome::Apply(pred) => {
                    self.filter = None;
                    if let Some(h) = &mut self.host {
                        h.filter(pred);
                        self.grid.filter_mark = true;
                    }
                }
                FilterOutcome::Cancel => self.filter = None,
                FilterOutcome::Open if !open => self.filter = None,
                FilterOutcome::Open => {}
            }
        }
        if self.show_about {
            egui::Window::new("About vastgrid")
                .collapsible(false)
                .resizable(false)
                .open(&mut self.show_about)
                .show(ctx, |ui| {
                    ui.label(format!("vastgrid {}", env!("CARGO_PKG_VERSION")));
                    ui.label("A fast desktop spreadsheet for huge CSV and XLSX files.");
                    ui.weak("MIT OR Apache-2.0");
                });
        }
        if self.confirm_close {
            egui::Modal::new(egui::Id::new("confirm-close")).show(ctx, |ui| {
                ui.set_width(320.0);
                ui.heading("Discard unsaved changes?");
                ui.label("Your edits have not been saved.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Discard and quit").clicked() {
                        self.allow_close = true;
                        self.confirm_close = false;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_close = false;
                    }
                });
            });
        }
    }

    fn show_toasts(&mut self, ctx: &Context) {
        let now = Instant::now();
        self.toasts.retain(|t| t.until > now);
        if self.toasts.is_empty() {
            return;
        }
        let next = self.toasts.iter().map(|t| t.until).min().unwrap_or(now);
        ctx.request_repaint_after(next.saturating_duration_since(now));
        let mut dismiss = None;
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, vec2(-16.0, -40.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                for (i, t) in self.toasts.iter().enumerate() {
                    let fill = if t.error {
                        ui.visuals().error_fg_color.gamma_multiply(0.18)
                    } else {
                        ui.visuals().extreme_bg_color
                    };
                    egui::Frame::popup(ui.style()).fill(fill).show(ui, |ui| {
                        ui.set_max_width(380.0);
                        ui.horizontal(|ui| {
                            if t.error {
                                ui.colored_label(ui.visuals().error_fg_color, "⚠");
                            }
                            ui.label(&t.text);
                            if ui.small_button("✕").clicked() {
                                dismiss = Some(i);
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
            });
        if let Some(i) = dismiss {
            self.toasts.remove(i);
        }
    }

    fn apply_actions(&mut self, ctx: &Context) {
        if self.actions.is_empty() {
            return;
        }
        let actions = std::mem::take(&mut self.actions);
        let shape = self.shape();
        if actions.iter().any(|a| {
            matches!(
                a,
                GridAction::SetCell { .. } | GridAction::Clear(_) | GridAction::Paste { .. }
            )
        }) {
            // The formula bar must not offer the pre-edit text as the cell's content.
            self.formula = None;
        }
        for a in actions {
            let Some(host) = &mut self.host else {
                continue;
            };
            let result = match a {
                GridAction::SetCell { row, col, text } => {
                    self.cut = None;
                    host.set_cell(row, col, &text)
                }
                GridAction::Clear(ranges) => {
                    self.cut = None;
                    host.clear_ranges(&ranges)
                }
                GridAction::Copy => {
                    self.cut = None;
                    host.copy(&self.grid.sel);
                    Ok(())
                }
                GridAction::Cut => {
                    self.cut = Some(Cut::Copying(self.grid.sel.range()));
                    host.copy(&self.grid.sel);
                    Ok(())
                }
                GridAction::Paste { row, col, text } => match self.cut.take() {
                    // Pasting the text of a pending cut moves the cells: clear the source
                    // first so an overlapping destination keeps the pasted values.
                    Some(Cut::Ready { range, text: cut }) if same_clipboard(&cut, &text) => {
                        // Like Excel, refuse a move that would not fit instead of clearing
                        // the source and dropping the overflow.
                        let rows = range.rows();
                        let cols = range.cols() as u64;
                        if row.saturating_add(rows) > shape.rows
                            || (col as u64).saturating_add(cols) > shape.cols as u64
                        {
                            self.cut = Some(Cut::Ready { range, text: cut });
                            Err("The cut cells don't fit here: paste them closer to the \
                                 top-left of the table."
                                .to_string())
                        } else {
                            host.clear_ranges(&[range])
                                .and_then(|()| host.paste_tsv((row, col), &text))
                        }
                    }
                    _ => host.paste_tsv((row, col), &text),
                },
                GridAction::Sort { col, descending } => {
                    host.sort(vec![SortKey {
                        col,
                        descending,
                        kind: SortKind::Auto,
                    }]);
                    self.grid.sort_mark = Some((col, descending));
                    Ok(())
                }
                GridAction::OpenFilter(col) => {
                    let name = self
                        .svc
                        .as_ref()
                        .map_or_else(String::new, |s| s.model().col_header(col));
                    self.filter = Some(FilterDialog::new(col, name));
                    Ok(())
                }
                GridAction::ClearFilter => {
                    host.clear_view();
                    self.grid.sort_mark = None;
                    self.grid.filter_mark = false;
                    self.view_changed();
                    Ok(())
                }
                GridAction::Stats(col) => {
                    host.column_stats(col);
                    let name = self
                        .svc
                        .as_ref()
                        .map_or_else(String::new, |s| s.model().col_header(col));
                    self.stats = Some(StatsView {
                        col,
                        name,
                        stats: None,
                    });
                    Ok(())
                }
            };
            if let Err(e) = result {
                self.toast(e, true);
            }
        }
        self.grid.sel.clamp(shape);
        ctx.request_repaint();
    }

    fn request_summary(&mut self, ctx: &Context) {
        let Some(host) = &mut self.host else {
            return;
        };
        if ctx.input(|i| i.pointer.primary_down()) {
            return; // wait until a drag selection is finished
        }
        if self.grid.sel.cell_count() <= 1 {
            self.summary = None;
            self.summary_for = None;
            return;
        }
        // Recompute when any selected range or the data (epoch) changes; hashing avoids
        // building the range list every frame.
        let epoch = self.svc.as_ref().map_or(0, |s| s.model().epoch());
        let mut h = std::collections::hash_map::DefaultHasher::new();
        epoch.hash(&mut h);
        for (a, b) in self.grid.sel.ranges() {
            (a.row, a.col, b.row, b.col).hash(&mut h);
        }
        let key = h.finish();
        if self.summary_for != Some(key) {
            self.summary_for = Some(key);
            self.summary = None;
            host.selection_summary(&selected_ranges(&self.grid.sel));
        }
    }

    fn update_title(&mut self, ctx: &Context) {
        let title = match &self.host {
            Some(h) => format!(
                "{}{} — vastgrid",
                h.title(),
                if h.is_dirty() { " •" } else { "" }
            ),
            None => "vastgrid".to_string(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    fn track_window(&mut self, ctx: &Context) {
        let (outer, inner, maximized) = ctx.input(|i| {
            let v = i.viewport();
            (v.outer_rect, v.inner_rect, v.maximized)
        });
        if let Some(m) = maximized {
            self.settings.maximized = m;
        }
        if let (Some(o), Some(i), Some(false)) = (outer, inner, maximized) {
            self.settings.window = Some([o.min.x, o.min.y, i.width(), i.height()]);
        }
    }

    /// Persist settings (called by eframe on exit).
    pub fn on_exit(&mut self) {
        if let Some(h) = &mut self.host {
            h.cancel_jobs();
        }
        self.save_settings();
    }

    /// Sets the open filter dialog's first condition (UI tests drive the dialog this way
    /// because combo boxes are awkward to click headlessly).
    pub fn set_filter_fields(&mut self, op: crate::filter::FilterOp, value: &str) {
        if let Some(d) = &mut self.filter {
            d.op = op;
            d.value = value.to_string();
        }
    }

    /// Queues a grid action as if the grid had emitted it (menus, tests).
    pub fn grid_action(&mut self, action: GridAction) {
        self.actions.push(action);
    }

    /// Window title as last sent to the platform (tests).
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Selection summary shown in the status bar (tests).
    pub fn summary(&self) -> Option<&RangeSummary> {
        self.summary.as_ref()
    }

    /// Statistics shown in the side panel (tests).
    pub fn stats(&self) -> Option<(Col, Option<&ColumnStats>)> {
        self.stats.as_ref().map(|s| (s.col, s.stats.as_deref()))
    }
}

impl eframe::App for VastgridApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.ui(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        VastgridApp::on_exit(self);
    }
}
