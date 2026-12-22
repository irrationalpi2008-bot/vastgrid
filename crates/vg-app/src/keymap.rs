//! Excel keyboard shortcuts as data: pure functions from a key press to a [`Command`] (grid
//! mode) or an [`EditorCommand`] (while a cell or the formula bar is being edited).
//!
//! "Ctrl" means `Modifiers::command`, which is Cmd on macOS. Clipboard shortcuts arrive as
//! `egui::Event::{Copy, Cut, Paste}` and are not mapped here.
use egui::{Key, Modifiers};
use vg_grid::NavKey;

/// A grid-mode shortcut.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Arrows, Page Up/Down, Home/End and their Ctrl variants; `extend` = Shift held.
    Nav {
        key: NavKey,
        extend: bool,
    },
    /// Ctrl+Space: select the entire column(s) of the selection.
    SelectColumns,
    /// Shift+Space: select the entire row(s) of the selection.
    SelectRows,
    /// Ctrl+A / Ctrl+Shift+Space.
    SelectAll,
    /// Enter / Shift+Enter / Tab / Shift+Tab: move the active cell (inside a multi-cell
    /// selection it cycles within the selection, like Excel).
    Advance {
        drow: i8,
        dcol: i8,
    },
    /// F2.
    EditCell,
    /// Backspace: clear the active cell and start editing it.
    EditEmpty,
    /// Delete.
    ClearContents,
    /// Esc: collapse the selection / cancel a running jump.
    Cancel,
    Undo,
    Redo,
    /// Ctrl+D.
    FillDown,
    /// Ctrl+R.
    FillRight,
    /// Ctrl+; : start editing with today's date.
    InsertDate,
    /// Ctrl+Shift+; : start editing with the current time.
    InsertTime,
    /// Ctrl+Shift+= (Ctrl++).
    InsertCells,
    /// Ctrl+-.
    DeleteCells,
    /// Ctrl+F.
    Find,
    /// Ctrl+H.
    Replace,
    /// Ctrl+G / F5.
    GoTo,
    /// Ctrl+Shift+L.
    ToggleFilter,
    /// Ctrl+O.
    Open,
    /// Ctrl+S.
    Save,
}

/// A shortcut inside the cell editor / formula bar.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum EditorCommand {
    /// Enter, Tab, Shift+Enter, Shift+Tab (and arrows when the edit started by typing):
    /// commit and move.
    Commit { drow: i8, dcol: i8 },
    /// Esc.
    Cancel,
    /// Alt+Enter (Ctrl+Option+Enter / Cmd+Option+Enter on macOS): newline in the cell.
    Newline,
    /// F4 (also Cmd+T on macOS): cycle `$` anchoring of the reference at the cursor.
    ToggleReference,
    /// Ctrl+; inserts today's date at the cursor.
    InsertDate,
    /// Ctrl+Shift+; inserts the current time at the cursor.
    InsertTime,
}

/// Grid-mode command for a pressed key. `mac` selects macOS conventions (Cmd+Shift+Z redo,
/// Cmd+Y unused, Ctrl+Shift+L vs Cmd+Shift+F filter, ...).
pub fn grid_command(_key: Key, _mods: Modifiers, _mac: bool) -> Option<Command> {
    todo!()
}

/// Editor command for a pressed key. `typed` is true when the edit began by typing over the
/// cell (Excel's Enter mode: arrows commit and move) rather than F2/double-click (Edit mode:
/// arrows move the text cursor and are not mapped).
pub fn editor_command(
    _key: Key,
    _mods: Modifiers,
    _mac: bool,
    _typed: bool,
) -> Option<EditorCommand> {
    todo!()
}

/// Human-readable shortcut text for menus ("Ctrl+D", "⌘D").
pub fn shortcut_label(_cmd: Command, _mac: bool) -> Option<&'static str> {
    todo!()
}
