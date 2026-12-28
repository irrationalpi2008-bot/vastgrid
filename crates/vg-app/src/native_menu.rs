//! The menu bar as data: one table that the native macOS menu (`muda`, macOS only) is built
//! from, and the dispatch targets it needs. Everything but the `muda` glue in [`mac`] is plain
//! Rust that compiles and is unit-tested on every platform; on Windows and Linux the in-window
//! menu of [`crate::app`] stays in use.
//!
//! A menu item is a [`MenuAction`]. [`crate::app::VastgridApp::run_menu_action`] performs it, the
//! same code the in-window menu runs, so both menus behave alike. Shortcuts that already have a
//! [`Command`] must spell the same chord as [`shortcut_label`] (checked by a test).
use crate::keymap::{Command, FormatCmd};
use crate::settings::ThemeChoice;
use crate::sheet_tabs::{SheetCmd, SheetsState};
use vg_core::ChartKind;

/// What a menu item does.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MenuAction {
    Open,
    /// File > Open Recent: the n-th entry of the recent list.
    OpenRecent(usize),
    ClearRecent,
    /// File > Open Demo: `true` for the 100,000,000-row table.
    OpenDemo(bool),
    SaveCsv,
    SaveXlsx,
    /// Quit, or close the window (asks to save first, like the window's close button).
    Quit,
    Cut,
    Copy,
    Paste,
    ClearContents,
    SelectAll,
    /// A keyboard command of the grid that the menu shares: Undo, Redo, Paste Special, Fill,
    /// Find, Replace, Go To, Insert/Delete cells and the cell formats.
    Cmd(Command),
    Sort,
    Filter,
    ClearSortFilter,
    /// Insert > chart of this kind over the selection.
    InsertChart(ChartKind),
    /// Insert > Edit Chart…: the window for the selected chart.
    EditChart,
    /// Insert > PivotTable…
    InsertPivot,
    /// Data > Refresh PivotTable.
    RefreshPivot,
    EditLinks,
    /// A command on the active sheet, or a new one.
    Sheet(SheetCmd),
    SetTheme(ThemeChoice),
    ToggleFreezeFirstColumn,
    ToggleColumnStats,
    ResetColumnWidths,
    About,
}

/// An item that the operating system provides (it needs no handler of ours).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Predefined {
    Services,
    Hide,
    HideOthers,
    ShowAll,
    Minimize,
    Zoom,
    BringAllToFront,
}

/// A menu item with a stable id, a label, and an optional accelerator in `muda` syntax.
#[derive(Copy, Clone, Debug)]
pub struct Item {
    pub id: &'static str,
    pub label: &'static str,
    pub action: MenuAction,
    /// A chord such as `Cmd+Shift+Z`. `None` where the key is not (or cannot be) a menu
    /// equivalent: the grid still handles it itself.
    pub accel: Option<&'static str>,
}

/// One entry of a menu.
#[derive(Clone, Debug)]
pub enum Entry {
    Item(Item),
    Separator,
    Predefined(Predefined),
    /// A submenu of plain items (Open Demo).
    Sub(&'static str, Vec<Item>),
    /// The Open Recent submenu, filled from the settings while the app runs.
    Recent,
}

/// A top-level menu.
#[derive(Clone, Debug)]
pub struct Menu {
    pub title: &'static str,
    pub entries: Vec<Entry>,
}

/// The state the enabled and checked marks of the items depend on.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MenuState {
    pub has_doc: bool,
    pub can_paste_special: bool,
    pub can_replace: bool,
    pub can_fill_down: bool,
    pub can_fill_right: bool,
    pub can_insert_delete: bool,
    pub can_format: bool,
    pub can_chart: bool,
    /// A chart is selected.
    pub can_edit_chart: bool,
    pub can_pivot: bool,
    /// The active cell is in a PivotTable and no refresh is running.
    pub can_refresh_pivot: bool,
    pub view_active: bool,
    pub theme: ThemeChoice,
    pub frozen_first_col: bool,
    pub stats_shown: bool,
    pub sheets: SheetsState,
}

impl MenuState {
    /// No document open: only Open, Quit, About and the settings stay enabled.
    pub const EMPTY: MenuState = MenuState {
        has_doc: false,
        can_paste_special: false,
        can_replace: false,
        can_fill_down: false,
        can_fill_right: false,
        can_insert_delete: false,
        can_format: false,
        can_chart: false,
        can_edit_chart: false,
        can_pivot: false,
        can_refresh_pivot: false,
        view_active: false,
        theme: ThemeChoice::System,
        frozen_first_col: false,
        stats_shown: false,
        sheets: SheetsState {
            editable: false,
            visible: 0,
            hidden: 0,
            at: 0,
        },
    };
}

/// Whether the item for `a` is enabled (the same conditions as the in-window menu).
pub fn enabled(a: MenuAction, s: &MenuState) -> bool {
    use MenuAction::*;
    match a {
        Open | OpenRecent(_) | ClearRecent | OpenDemo(_) | Quit | About | SetTheme(_) => true,
        SaveCsv
        | SaveXlsx
        | Cut
        | Copy
        | Paste
        | ClearContents
        | SelectAll
        | Sort
        | Filter
        | EditLinks
        | ToggleFreezeFirstColumn
        | ToggleColumnStats
        | ResetColumnWidths => s.has_doc,
        ClearSortFilter => s.view_active,
        InsertChart(_) => s.can_chart,
        EditChart => s.can_edit_chart,
        InsertPivot => s.can_pivot,
        RefreshPivot => s.can_refresh_pivot,
        Sheet(c) => c.enabled(&s.sheets),
        Cmd(c) => match c {
            Command::PasteSpecial => s.can_paste_special,
            Command::Replace => s.has_doc && s.can_replace,
            Command::FillDown => s.can_fill_down,
            Command::FillRight => s.can_fill_right,
            Command::InsertCells | Command::DeleteCells => s.can_insert_delete,
            Command::Format(_) => s.can_format,
            _ => s.has_doc,
        },
    }
}

/// The checkmark of a toggle item, `None` for items that are not toggles.
pub fn checked(a: MenuAction, s: &MenuState) -> Option<bool> {
    match a {
        MenuAction::SetTheme(t) => Some(s.theme == t),
        MenuAction::ToggleFreezeFirstColumn => Some(s.frozen_first_col),
        MenuAction::ToggleColumnStats => Some(s.stats_shown),
        _ => None,
    }
}

/// Which key to replay into a focused text field instead of running the grid action. A native
/// menu swallows Cmd+C and friends, so while a cell or the formula bar is being edited the
/// command has to reach the text field, not the selected cells.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TextKey {
    Cut,
    Copy,
    Paste,
    SelectAll,
    Undo,
    Redo,
}

/// The text-field equivalent of `a`, if it has one.
pub fn text_key(a: MenuAction) -> Option<TextKey> {
    Some(match a {
        MenuAction::Cut => TextKey::Cut,
        MenuAction::Copy => TextKey::Copy,
        MenuAction::Paste => TextKey::Paste,
        MenuAction::SelectAll => TextKey::SelectAll,
        MenuAction::Cmd(Command::Undo) => TextKey::Undo,
        MenuAction::Cmd(Command::Redo) => TextKey::Redo,
        _ => return None,
    })
}

/// What to do with an action chosen in the native menu.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Gate {
    /// Perform it with [`crate::app::VastgridApp::run_menu_action`].
    Run,
    /// Send the key to the focused text field instead.
    Replay(TextKey),
    /// Drop it: the keyboard belongs to a dialog or a text field.
    Ignore,
}

/// Gates a native menu action like the app's global shortcuts, because native accelerators
/// ignore focus and modals. A focused text field gets its own editing keys; under a modal
/// nothing else runs; in a text field only Open, Save, Find, Replace and Go To run. Quit always
/// runs, as the window's close button does.
pub fn gate(a: MenuAction, modal_open: bool, text_focused: bool) -> Gate {
    use MenuAction as A;
    if let Some(k) = text_key(a).filter(|_| text_focused) {
        return Gate::Replay(k);
    }
    let global = matches!(
        a,
        A::Open
            | A::OpenRecent(_)
            | A::OpenDemo(_)
            | A::SaveCsv
            | A::SaveXlsx
            | A::Cmd(Command::Find | Command::Replace | Command::GoTo)
    );
    match a {
        A::Quit => Gate::Run,
        _ if modal_open || (text_focused && !global) => Gate::Ignore,
        _ => Gate::Run,
    }
}

const fn item(
    id: &'static str,
    label: &'static str,
    action: MenuAction,
    accel: Option<&'static str>,
) -> Entry {
    Entry::Item(Item {
        id,
        label,
        action,
        accel,
    })
}

const fn plain(id: &'static str, label: &'static str, action: MenuAction) -> Item {
    Item {
        id,
        label,
        action,
        accel: None,
    }
}

fn fmt(id: &'static str, label: &'static str, f: FormatCmd, accel: Option<&'static str>) -> Entry {
    item(id, label, MenuAction::Cmd(Command::Format(f)), accel)
}

fn sheet(id: &'static str, c: SheetCmd) -> Entry {
    item(id, c.label(), MenuAction::Sheet(c), None)
}

/// The whole menu bar, in display order. The first menu is the application menu.
pub fn menus() -> Vec<Menu> {
    use Command as C;
    use MenuAction as A;
    use Predefined as P;
    let c = |cmd| A::Cmd(cmd);
    vec![
        Menu {
            title: "vastgrid",
            entries: vec![
                item("app.about", "About vastgrid", A::About, None),
                Entry::Separator,
                Entry::Predefined(P::Services),
                Entry::Separator,
                Entry::Predefined(P::Hide),
                Entry::Predefined(P::HideOthers),
                Entry::Predefined(P::ShowAll),
                Entry::Separator,
                item("app.quit", "Quit vastgrid", A::Quit, Some("Cmd+Q")),
            ],
        },
        Menu {
            title: "File",
            entries: vec![
                item("file.open", "Open…", A::Open, Some("Cmd+O")),
                Entry::Recent,
                Entry::Sub(
                    "Open Demo",
                    vec![
                        plain(
                            "file.demo_small",
                            "1,000,000 rows × 26 columns",
                            A::OpenDemo(false),
                        ),
                        plain(
                            "file.demo_big",
                            "100,000,000 rows × 30 columns",
                            A::OpenDemo(true),
                        ),
                    ],
                ),
                Entry::Separator,
                item("file.save_csv", "Save As CSV…", A::SaveCsv, Some("Cmd+S")),
                item(
                    "file.save_xlsx",
                    "Save As Excel Workbook…",
                    A::SaveXlsx,
                    None,
                ),
            ],
        },
        Menu {
            title: "Edit",
            entries: vec![
                item("edit.undo", "Undo", c(C::Undo), Some("Cmd+Z")),
                item("edit.redo", "Redo", c(C::Redo), Some("Cmd+Shift+Z")),
                Entry::Separator,
                item("edit.cut", "Cut", A::Cut, Some("Cmd+X")),
                item("edit.copy", "Copy", A::Copy, Some("Cmd+C")),
                item("edit.paste", "Paste", A::Paste, Some("Cmd+V")),
                item(
                    "edit.paste_special",
                    "Paste Special…",
                    c(C::PasteSpecial),
                    Some("Ctrl+Cmd+V"),
                ),
                item("edit.clear", "Clear Contents", A::ClearContents, None),
                Entry::Separator,
                item("edit.fill_down", "Fill Down", c(C::FillDown), Some("Cmd+D")),
                item(
                    "edit.fill_right",
                    "Fill Right",
                    c(C::FillRight),
                    Some("Cmd+R"),
                ),
                Entry::Separator,
                sheet("edit.delete_sheet", SheetCmd::Delete),
                Entry::Separator,
                item("edit.select_all", "Select All", A::SelectAll, Some("Cmd+A")),
                item("edit.find", "Find…", c(C::Find), Some("Cmd+F")),
                item(
                    "edit.replace",
                    "Replace…",
                    c(C::Replace),
                    Some("Cmd+Shift+H"),
                ),
                item("edit.goto", "Go To…", c(C::GoTo), Some("Ctrl+G")),
            ],
        },
        Menu {
            title: "View",
            entries: vec![
                item(
                    "view.theme_system",
                    "Theme: Follow system",
                    A::SetTheme(ThemeChoice::System),
                    None,
                ),
                item(
                    "view.theme_light",
                    "Theme: Light",
                    A::SetTheme(ThemeChoice::Light),
                    None,
                ),
                item(
                    "view.theme_dark",
                    "Theme: Dark",
                    A::SetTheme(ThemeChoice::Dark),
                    None,
                ),
                Entry::Separator,
                item(
                    "view.freeze",
                    "Freeze first column",
                    A::ToggleFreezeFirstColumn,
                    None,
                ),
                item(
                    "view.stats",
                    "Column statistics",
                    A::ToggleColumnStats,
                    None,
                ),
                item(
                    "view.reset_widths",
                    "Reset column widths",
                    A::ResetColumnWidths,
                    None,
                ),
            ],
        },
        Menu {
            title: "Insert",
            entries: vec![
                item(
                    "insert.cells",
                    "Insert Cells…",
                    c(C::InsertCells),
                    Some("Cmd+Shift+="),
                ),
                item(
                    "insert.delete",
                    "Delete Cells…",
                    c(C::DeleteCells),
                    Some("Cmd+-"),
                ),
                Entry::Separator,
                item(
                    "insert.chart_column",
                    "Column Chart",
                    A::InsertChart(ChartKind::Column),
                    None,
                ),
                item(
                    "insert.chart_bar",
                    "Bar Chart",
                    A::InsertChart(ChartKind::Bar),
                    None,
                ),
                item(
                    "insert.chart_line",
                    "Line Chart",
                    A::InsertChart(ChartKind::Line),
                    None,
                ),
                item(
                    "insert.chart_area",
                    "Area Chart",
                    A::InsertChart(ChartKind::Area),
                    None,
                ),
                item(
                    "insert.chart_pie",
                    "Pie Chart",
                    A::InsertChart(ChartKind::Pie),
                    None,
                ),
                item(
                    "insert.chart_scatter",
                    "Scatter Chart",
                    A::InsertChart(ChartKind::Scatter),
                    None,
                ),
                item("insert.edit_chart", "Edit Chart…", A::EditChart, None),
                Entry::Separator,
                item("insert.pivot", "PivotTable…", A::InsertPivot, None),
                Entry::Separator,
                sheet("insert.sheet", SheetCmd::Insert),
            ],
        },
        Menu {
            title: "Format",
            entries: vec![
                fmt(
                    "fmt.cells",
                    "Format Cells…",
                    FormatCmd::FormatCells,
                    Some("Cmd+1"),
                ),
                fmt("fmt.bold", "Bold", FormatCmd::Bold, Some("Cmd+B")),
                fmt("fmt.italic", "Italic", FormatCmd::Italic, Some("Cmd+I")),
                fmt(
                    "fmt.underline",
                    "Underline",
                    FormatCmd::Underline,
                    Some("Cmd+U"),
                ),
                fmt(
                    "fmt.strike",
                    "Strikethrough",
                    FormatCmd::Strikethrough,
                    Some("Cmd+Shift+X"),
                ),
                Entry::Separator,
                // Ctrl+Shift+symbol chords stay grid shortcuts: whether a menu equivalent can
                // spell them on every keyboard layout is not verified.
                fmt("fmt.general", "General", FormatCmd::General, None),
                fmt("fmt.number", "Number", FormatCmd::Number, None),
                fmt("fmt.currency", "Currency", FormatCmd::Currency, None),
                fmt("fmt.percent", "Percentage", FormatCmd::Percent, None),
                fmt("fmt.scientific", "Scientific", FormatCmd::Scientific, None),
                fmt("fmt.date", "Date", FormatCmd::Date, None),
                fmt("fmt.time", "Time", FormatCmd::Time, None),
                Entry::Separator,
                sheet("fmt.sheet_rename", SheetCmd::Rename),
                sheet("fmt.sheet_duplicate", SheetCmd::Duplicate),
                sheet("fmt.sheet_left", SheetCmd::MoveLeft),
                sheet("fmt.sheet_right", SheetCmd::MoveRight),
                sheet("fmt.sheet_hide", SheetCmd::Hide),
                sheet("fmt.sheet_unhide", SheetCmd::Unhide),
            ],
        },
        Menu {
            title: "Data",
            entries: vec![
                item("data.sort", "Sort…", A::Sort, None),
                item("data.filter", "Filter…", A::Filter, Some("Cmd+Shift+L")),
                item(
                    "data.clear_view",
                    "Clear sort/filter",
                    A::ClearSortFilter,
                    None,
                ),
                Entry::Separator,
                item(
                    "data.refresh_pivot",
                    "Refresh PivotTable",
                    A::RefreshPivot,
                    None,
                ),
                Entry::Separator,
                item("data.links", "Edit Links…", A::EditLinks, None),
            ],
        },
        Menu {
            title: "Window",
            entries: vec![
                Entry::Predefined(P::Minimize),
                Entry::Predefined(P::Zoom),
                Entry::Separator,
                Entry::Predefined(P::BringAllToFront),
            ],
        },
        Menu {
            title: "Help",
            entries: vec![item("help.about", "About vastgrid", A::About, None)],
        },
    ]
}

/// Every item of `menus` (submenus included), in display order.
pub fn items(menus: &[Menu]) -> Vec<Item> {
    let mut out = Vec::new();
    for m in menus {
        for e in &m.entries {
            match e {
                Entry::Item(i) => out.push(*i),
                Entry::Sub(_, v) => out.extend(v.iter().copied()),
                _ => {}
            }
        }
    }
    out
}

/// Id prefix of the dynamic Open Recent items (`recent:<index>`).
pub const RECENT_PREFIX: &str = "recent:";
/// Id of File > Open Recent > Clear recent files.
pub const CLEAR_RECENT_ID: &str = "recent.clear";

/// The action behind a menu item id, `None` for an id that is not ours.
pub fn action_for_id(id: &str) -> Option<MenuAction> {
    if id == CLEAR_RECENT_ID {
        return Some(MenuAction::ClearRecent);
    }
    if let Some(n) = id.strip_prefix(RECENT_PREFIX) {
        return n.parse().ok().map(MenuAction::OpenRecent);
    }
    items(&menus())
        .into_iter()
        .find(|i| i.id == id)
        .map(|i| i.action)
}

#[cfg(target_os = "macos")]
pub use mac::NativeMenu;

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use muda::accelerator::Accelerator;
    use muda::{
        CheckMenuItem, IsMenuItem, Menu as MudaMenu, MenuEvent, MenuId, MenuItem,
        PredefinedMenuItem, Submenu,
    };
    use std::path::PathBuf;
    use std::sync::mpsc::{channel, Receiver};

    enum Live {
        Plain(MenuItem),
        Check(CheckMenuItem),
    }

    /// The installed native menu bar. Dropping it does not remove the bar from the application.
    pub struct NativeMenu {
        _menu: MudaMenu,
        live: Vec<(MenuAction, Live)>,
        recent_menu: Option<Submenu>,
        recent_items: Vec<MenuItem>,
        recent_shown: Option<Vec<PathBuf>>,
        last_state: Option<MenuState>,
        rx: Receiver<MenuId>,
    }

    fn accel(s: Option<&str>) -> Option<Accelerator> {
        s.and_then(|s| s.parse().ok())
    }

    impl NativeMenu {
        /// Builds the menu bar and installs it as the application's. Call on the main thread
        /// after the event loop started; `ctx` is woken whenever an item is chosen.
        pub fn install(ctx: &egui::Context) -> Option<NativeMenu> {
            let (tx, rx) = channel();
            let wake = ctx.clone();
            MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
                let _ = tx.send(e.id);
                wake.request_repaint();
            }));
            let menu = MudaMenu::new();
            let mut live = Vec::new();
            let mut recent_menu = None;
            let mut window_menu = None;
            let mut help_menu = None;
            for m in menus() {
                let sub = Submenu::new(m.title, true);
                for e in &m.entries {
                    match e {
                        Entry::Separator => sub.append(&PredefinedMenuItem::separator()).ok()?,
                        Entry::Predefined(p) => {
                            let it = match p {
                                Predefined::Services => PredefinedMenuItem::services(None),
                                Predefined::Hide => PredefinedMenuItem::hide(None),
                                Predefined::HideOthers => PredefinedMenuItem::hide_others(None),
                                Predefined::ShowAll => PredefinedMenuItem::show_all(None),
                                Predefined::Minimize => PredefinedMenuItem::minimize(None),
                                Predefined::Zoom => PredefinedMenuItem::maximize(None),
                                Predefined::BringAllToFront => {
                                    PredefinedMenuItem::bring_all_to_front(None)
                                }
                            };
                            sub.append(&it).ok()?;
                        }
                        Entry::Item(i) => live.push(add_item(&sub, i)?),
                        Entry::Sub(title, items) => {
                            let inner = Submenu::new(*title, true);
                            for i in items {
                                live.push(add_item(&inner, i)?);
                            }
                            sub.append(&inner).ok()?;
                        }
                        Entry::Recent => {
                            let inner = Submenu::new("Open Recent", true);
                            sub.append(&inner).ok()?;
                            recent_menu = Some(inner);
                        }
                    }
                }
                menu.append(&sub).ok()?;
                match m.title {
                    "Window" => window_menu = Some(sub),
                    "Help" => help_menu = Some(sub),
                    _ => {}
                }
            }
            menu.init_for_nsapp();
            if let Some(w) = window_menu {
                w.set_as_windows_menu_for_nsapp();
            }
            if let Some(h) = help_menu {
                h.set_as_help_menu_for_nsapp();
            }
            Some(NativeMenu {
                _menu: menu,
                live,
                recent_menu,
                recent_items: Vec::new(),
                recent_shown: None,
                last_state: None,
                rx,
            })
        }

        /// The actions chosen since the last call.
        pub fn drain(&self) -> Vec<MenuAction> {
            self.rx
                .try_iter()
                .filter_map(|id| action_for_id(&id.0))
                .collect()
        }

        /// Brings enabled and checked marks and the Open Recent list up to date.
        pub fn sync(&mut self, state: &MenuState, recent: &[PathBuf]) {
            if self.last_state.as_ref() != Some(state) {
                self.last_state = Some(*state);
                for (a, it) in &self.live {
                    let on = enabled(*a, state);
                    match it {
                        Live::Plain(i) => i.set_enabled(on),
                        Live::Check(i) => {
                            i.set_enabled(on);
                            i.set_checked(checked(*a, state).unwrap_or(false));
                        }
                    }
                }
            }
            if self.recent_shown.as_deref() != Some(recent) {
                self.recent_shown = Some(recent.to_vec());
                self.rebuild_recent(recent);
            }
        }

        fn rebuild_recent(&mut self, recent: &[PathBuf]) {
            let Some(menu) = &self.recent_menu else {
                return;
            };
            self.recent_items.clear();
            while menu.remove_at(0).is_some() {}
            if recent.is_empty() {
                let none = MenuItem::new("No recent files", false, None);
                let _ = menu.append(&none);
                self.recent_items.push(none);
                return;
            }
            for (n, p) in recent.iter().enumerate() {
                let name = p.file_name().map_or_else(
                    || p.display().to_string(),
                    |s| s.to_string_lossy().into_owned(),
                );
                let it = MenuItem::with_id(format!("{RECENT_PREFIX}{n}"), name, true, None);
                let _ = menu.append(&it);
                self.recent_items.push(it);
            }
            let _ = menu.append(&PredefinedMenuItem::separator());
            let clear = MenuItem::with_id(CLEAR_RECENT_ID, "Clear recent files", true, None);
            let _ = menu.append(&clear);
            self.recent_items.push(clear);
        }
    }

    fn add_item(sub: &Submenu, i: &Item) -> Option<(MenuAction, Live)> {
        let toggle = matches!(
            i.action,
            MenuAction::SetTheme(_)
                | MenuAction::ToggleFreezeFirstColumn
                | MenuAction::ToggleColumnStats
        );
        let a = accel(i.accel);
        if toggle {
            let it = CheckMenuItem::with_id(i.id, i.label, true, false, a);
            sub.append(&it as &dyn IsMenuItem).ok()?;
            Some((i.action, Live::Check(it)))
        } else {
            let it = MenuItem::with_id(i.id, i.label, true, a);
            sub.append(&it).ok()?;
            Some((i.action, Live::Plain(it)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::shortcut_label;
    use std::collections::HashSet;

    #[test]
    fn ids_are_unique_and_map_back_to_their_action() {
        let all = items(&menus());
        let ids: HashSet<_> = all.iter().map(|i| i.id).collect();
        assert_eq!(ids.len(), all.len(), "duplicate menu id");
        for i in &all {
            assert_eq!(action_for_id(i.id), Some(i.action), "{}", i.id);
        }
        assert_eq!(action_for_id("nope"), None);
        assert_eq!(action_for_id("recent:3"), Some(MenuAction::OpenRecent(3)));
        assert_eq!(action_for_id("recent:x"), None);
        assert_eq!(
            action_for_id(CLEAR_RECENT_ID),
            Some(MenuAction::ClearRecent)
        );
    }

    #[test]
    fn the_bar_has_the_documented_menus_in_order() {
        let titles: Vec<_> = menus().iter().map(|m| m.title).collect();
        assert_eq!(
            titles,
            ["vastgrid", "File", "Edit", "View", "Insert", "Format", "Data", "Window", "Help"]
        );
        let app = &menus()[0];
        let labels: Vec<_> = items(std::slice::from_ref(app))
            .iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(labels, ["About vastgrid", "Quit vastgrid"]);
    }

    #[test]
    fn every_action_of_the_in_window_menu_is_reachable() {
        use MenuAction::*;
        let acts: Vec<_> = items(&menus()).iter().map(|i| i.action).collect();
        for want in [
            Open,
            SaveCsv,
            SaveXlsx,
            Quit,
            Cut,
            Copy,
            Paste,
            ClearContents,
            SelectAll,
            Sort,
            Filter,
            ClearSortFilter,
            InsertChart(ChartKind::Column),
            InsertChart(ChartKind::Bar),
            InsertChart(ChartKind::Line),
            InsertChart(ChartKind::Area),
            InsertChart(ChartKind::Pie),
            InsertChart(ChartKind::Scatter),
            EditChart,
            InsertPivot,
            RefreshPivot,
            EditLinks,
            ToggleFreezeFirstColumn,
            ToggleColumnStats,
            ResetColumnWidths,
            About,
            OpenDemo(false),
            OpenDemo(true),
            SetTheme(ThemeChoice::System),
            SetTheme(ThemeChoice::Light),
            SetTheme(ThemeChoice::Dark),
        ] {
            assert!(acts.contains(&want), "{want:?} missing");
        }
        for c in SheetCmd::ALL {
            assert!(acts.contains(&Sheet(c)), "{c:?} missing");
            assert!(!enabled(Sheet(c), &MenuState::EMPTY));
            let on = MenuState {
                sheets: SheetsState {
                    editable: true,
                    visible: 3,
                    hidden: 1,
                    at: 1,
                },
                ..MenuState::EMPTY
            };
            assert!(enabled(Sheet(c), &on), "{c:?}");
        }
        for c in [
            Command::Undo,
            Command::Redo,
            Command::PasteSpecial,
            Command::FillDown,
            Command::FillRight,
            Command::Find,
            Command::Replace,
            Command::GoTo,
            Command::InsertCells,
            Command::DeleteCells,
        ] {
            assert!(acts.contains(&Cmd(c)), "{c:?} missing");
        }
        for f in [
            FormatCmd::FormatCells,
            FormatCmd::Bold,
            FormatCmd::Italic,
            FormatCmd::Underline,
            FormatCmd::Strikethrough,
            FormatCmd::General,
            FormatCmd::Number,
            FormatCmd::Currency,
            FormatCmd::Percent,
            FormatCmd::Scientific,
            FormatCmd::Date,
            FormatCmd::Time,
        ] {
            assert!(acts.contains(&Cmd(Command::Format(f))), "{f:?} missing");
        }
    }

    /// A menu equivalent must spell the chord the grid's keymap documents for macOS.
    #[test]
    fn accelerators_match_the_keymap() {
        for i in items(&menus()) {
            let (Some(acc), MenuAction::Cmd(c)) = (i.accel, i.action) else {
                continue;
            };
            assert_eq!(Some(acc), shortcut_label(c, true), "{}", i.id);
        }
    }

    #[test]
    fn accelerators_are_unique_and_use_the_command_key() {
        let mut seen = HashSet::new();
        for i in items(&menus()) {
            if let Some(a) = i.accel {
                assert!(seen.insert(a), "{a} is used twice");
                // Go To is Control+G: Cmd+G is Excel's Find Next.
                assert!(a.contains("Cmd") || a == "Ctrl+G", "{a} should use Cmd");
            }
        }
        // The clipboard chords the keymap does not cover.
        let acc = |id: &str| {
            items(&menus())
                .into_iter()
                .find(|i| i.id == id)
                .and_then(|i| i.accel)
        };
        assert_eq!(acc("edit.cut"), Some("Cmd+X"));
        assert_eq!(acc("edit.copy"), Some("Cmd+C"));
        assert_eq!(acc("edit.paste"), Some("Cmd+V"));
        assert_eq!(acc("app.quit"), Some("Cmd+Q"));
    }

    /// Runs on macOS only (muda is not built elsewhere): every chord must parse.
    #[cfg(target_os = "macos")]
    #[test]
    fn accelerators_parse_with_muda() {
        for i in items(&menus()) {
            if let Some(a) = i.accel {
                assert!(a.parse::<muda::accelerator::Accelerator>().is_ok(), "{a}");
            }
        }
    }

    #[test]
    fn enabled_follows_the_state() {
        let none = MenuState::EMPTY;
        assert!(enabled(MenuAction::Open, &none));
        assert!(enabled(MenuAction::Quit, &none));
        assert!(enabled(MenuAction::SetTheme(ThemeChoice::Dark), &none));
        assert!(!enabled(MenuAction::SaveCsv, &none));
        assert!(!enabled(MenuAction::Cmd(Command::Undo), &none));
        let doc = MenuState {
            has_doc: true,
            ..none
        };
        assert!(enabled(MenuAction::SaveCsv, &doc));
        assert!(enabled(MenuAction::Cmd(Command::Undo), &doc));
        assert!(!enabled(MenuAction::Cmd(Command::Replace), &doc));
        assert!(!enabled(
            MenuAction::Cmd(Command::Format(FormatCmd::Bold)),
            &doc
        ));
        assert!(!enabled(MenuAction::ClearSortFilter, &doc));
        let full = MenuState {
            can_replace: true,
            can_format: true,
            view_active: true,
            ..doc
        };
        assert!(enabled(MenuAction::Cmd(Command::Replace), &full));
        assert!(enabled(
            MenuAction::Cmd(Command::Format(FormatCmd::Bold)),
            &full
        ));
        assert!(enabled(MenuAction::ClearSortFilter, &full));
        for (a, on) in [
            (
                MenuAction::InsertChart(ChartKind::Pie),
                MenuState {
                    can_chart: true,
                    ..doc
                },
            ),
            (
                MenuAction::EditChart,
                MenuState {
                    can_edit_chart: true,
                    ..doc
                },
            ),
            (
                MenuAction::InsertPivot,
                MenuState {
                    can_pivot: true,
                    ..doc
                },
            ),
            (
                MenuAction::RefreshPivot,
                MenuState {
                    can_refresh_pivot: true,
                    ..doc
                },
            ),
        ] {
            assert!(!enabled(a, &doc), "{a:?}");
            assert!(enabled(a, &on), "{a:?}");
        }
    }

    #[test]
    fn toggles_report_their_checkmark() {
        let s = MenuState {
            theme: ThemeChoice::Dark,
            frozen_first_col: true,
            ..MenuState::EMPTY
        };
        assert_eq!(
            checked(MenuAction::SetTheme(ThemeChoice::Dark), &s),
            Some(true)
        );
        assert_eq!(
            checked(MenuAction::SetTheme(ThemeChoice::Light), &s),
            Some(false)
        );
        assert_eq!(checked(MenuAction::ToggleFreezeFirstColumn, &s), Some(true));
        assert_eq!(checked(MenuAction::ToggleColumnStats, &s), Some(false));
        assert_eq!(checked(MenuAction::Open, &s), None);
    }

    #[test]
    fn clipboard_and_undo_go_to_a_focused_text_field() {
        assert_eq!(text_key(MenuAction::Copy), Some(TextKey::Copy));
        assert_eq!(
            text_key(MenuAction::Cmd(Command::Undo)),
            Some(TextKey::Undo)
        );
        assert_eq!(text_key(MenuAction::SelectAll), Some(TextKey::SelectAll));
        assert_eq!(text_key(MenuAction::Cmd(Command::Find)), None);
        assert_eq!(text_key(MenuAction::Open), None);
    }

    const FORMAT_CELLS: MenuAction = MenuAction::Cmd(Command::Format(FormatCmd::FormatCells));
    const GLOBAL: [MenuAction; 9] = [
        MenuAction::Open,
        MenuAction::OpenRecent(0),
        MenuAction::OpenDemo(false),
        MenuAction::SaveCsv,
        MenuAction::SaveXlsx,
        MenuAction::Cmd(Command::Find),
        MenuAction::Cmd(Command::Replace),
        MenuAction::Cmd(Command::GoTo),
        MenuAction::Quit,
    ];
    const GRID_ONLY: [MenuAction; 6] = [
        MenuAction::Cmd(Command::FillDown),
        MenuAction::Cmd(Command::FillRight),
        MenuAction::Cmd(Command::Format(FormatCmd::Bold)),
        FORMAT_CELLS,
        MenuAction::ClearContents,
        MenuAction::Sort,
    ];

    #[test]
    fn cell_editing_runs_only_global_actions_and_replays_text_keys() {
        for a in GLOBAL {
            assert_eq!(gate(a, false, true), Gate::Run, "{a:?}");
        }
        for a in GRID_ONLY {
            assert_eq!(gate(a, false, true), Gate::Ignore, "{a:?}");
        }
        assert_eq!(
            gate(MenuAction::Cmd(Command::Undo), false, true),
            Gate::Replay(TextKey::Undo)
        );
    }

    #[test]
    fn an_open_modal_runs_nothing_but_quit() {
        for text_focused in [false, true] {
            for i in items(&menus()) {
                let got = gate(i.action, true, text_focused);
                match text_key(i.action).filter(|_| text_focused) {
                    Some(k) => assert_eq!(got, Gate::Replay(k), "{}", i.id),
                    None if i.action == MenuAction::Quit => assert_eq!(got, Gate::Run),
                    None => assert_eq!(got, Gate::Ignore, "{}", i.id),
                }
            }
        }
    }

    #[test]
    fn grid_focus_runs_every_action() {
        for i in items(&menus()) {
            assert_eq!(gate(i.action, false, false), Gate::Run, "{}", i.id);
        }
    }
}
