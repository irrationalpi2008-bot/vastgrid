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
    /// Ctrl+G / F5 (Control+G / F5 on macOS, where Cmd+G is Excel's Find Next).
    GoTo,
    /// Ctrl+Shift+L.
    ToggleFilter,
    /// Ctrl+Alt+V (Ctrl+Cmd+V on macOS): Paste Special.
    PasteSpecial,
    /// Ctrl+O.
    Open,
    /// Ctrl+S.
    Save,
    /// Cell formatting: Ctrl+B / I / U / 5, Ctrl+1, Ctrl+Shift+$ % # @ ! ~ ^.
    Format(FormatCmd),
}

/// A formatting shortcut.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FormatCmd {
    /// Ctrl+B.
    Bold,
    /// Ctrl+I.
    Italic,
    /// Ctrl+U.
    Underline,
    /// Ctrl+5.
    Strikethrough,
    /// Ctrl+1: the Format Cells dialog.
    FormatCells,
    /// Ctrl+Shift+~: General.
    General,
    /// Ctrl+Shift+!: Number, two decimals with thousands separator.
    Number,
    /// Ctrl+Shift+$: Currency.
    Currency,
    /// Ctrl+Shift+%: Percentage, no decimals.
    Percent,
    /// Ctrl+Shift+^: Scientific.
    Scientific,
    /// Ctrl+Shift+#: Date.
    Date,
    /// Ctrl+Shift+@: Time.
    Time,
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

/// The modifier keys that matter for shortcut matching, normalised across platforms.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Chord {
    /// "Ctrl" in Excel's docs: Ctrl elsewhere, Cmd on macOS.
    cmd: bool,
    shift: bool,
    /// Alt / Option.
    alt: bool,
    /// The physical Control key on macOS (always false elsewhere, where it is `cmd`).
    mac_ctrl: bool,
}

impl Chord {
    fn new(mods: Modifiers, mac: bool) -> Self {
        if mac {
            Chord {
                cmd: mods.command || mods.mac_cmd,
                shift: mods.shift,
                alt: mods.alt,
                mac_ctrl: mods.ctrl,
            }
        } else {
            Chord {
                cmd: mods.command || mods.ctrl,
                shift: mods.shift,
                alt: mods.alt,
                mac_ctrl: false,
            }
        }
    }

    /// No modifiers at all.
    fn none(self) -> bool {
        !self.cmd && !self.shift && !self.alt && !self.mac_ctrl
    }

    /// Exactly Shift, or nothing.
    fn at_most_shift(self) -> bool {
        !self.cmd && !self.alt && !self.mac_ctrl
    }

    /// Exactly Ctrl/Cmd (no Shift).
    fn cmd_only(self) -> bool {
        self.cmd && !self.shift && !self.alt && !self.mac_ctrl
    }

    /// Exactly Ctrl/Cmd+Shift.
    fn cmd_shift(self) -> bool {
        self.cmd && self.shift && !self.alt && !self.mac_ctrl
    }

    /// Exactly the macOS Control key, optionally with Shift.
    fn mac_ctrl_only(self) -> bool {
        self.mac_ctrl && !self.cmd && !self.alt && !self.shift
    }
}

/// Which of Ctrl+; (date) / Ctrl+Shift+; (time) a chord is, shared by grid and editor.
///
/// Windows/Linux: Ctrl+; is the date, Ctrl+Shift+; (reported as `Semicolon`+Shift or as
/// `Colon`, with or without Shift) is the time. macOS follows Excel for Mac: Control+; is the
/// date and Cmd+; (also Cmd+Shift+; / Cmd+:) is the time.
fn date_time(key: Key, c: Chord, mac: bool) -> Option<bool> {
    const DATE: bool = true;
    const TIME: bool = false;
    if mac {
        match key {
            Key::Semicolon if c.mac_ctrl_only() => Some(DATE),
            Key::Semicolon | Key::Colon if c.cmd && !c.alt && !c.mac_ctrl => Some(TIME),
            _ => None,
        }
    } else {
        match key {
            Key::Semicolon if c.cmd_only() => Some(DATE),
            Key::Semicolon if c.cmd_shift() => Some(TIME),
            Key::Colon if c.cmd && !c.alt => Some(TIME),
            _ => None,
        }
    }
}

/// Grid-mode command for a pressed key. `mac` selects macOS conventions (Cmd+Shift+Z / Cmd+Y
/// redo, Cmd+Shift+H replace since Cmd+H hides the app, Cmd+Shift+F as an extra filter
/// toggle, Control+U to edit, Control+G / F5 for Go To, Control+; date vs Cmd+; time).
///
/// A chord with modifiers beyond the ones listed for a shortcut never matches (Ctrl+Alt+D is
/// not Fill Down), and plain text keys return `None` so typing can start an edit.
pub fn grid_command(key: Key, mods: Modifiers, mac: bool) -> Option<Command> {
    use Command::*;
    let c = Chord::new(mods, mac);
    if let Some(nav) = nav_key(key, c.cmd) {
        // Ctrl+PageUp/PageDown switch sheets in Excel; Alt+PageUp/PageDown scroll sideways.
        if c.alt || c.mac_ctrl || (c.cmd && matches!(key, Key::PageUp | Key::PageDown)) {
            return None;
        }
        return Some(Nav {
            key: nav,
            extend: c.shift,
        });
    }
    if let Some(date) = date_time(key, c, mac) {
        return Some(if date { InsertDate } else { InsertTime });
    }
    // On macOS Control+Space is Excel's column select (Cmd+Space belongs to Spotlight).
    let space_ctrl = c.cmd || c.mac_ctrl;
    let cmd = c.cmd_only();
    let cmd_shift = c.cmd_shift();
    Some(match key {
        Key::Space if c.alt => return None,
        Key::Space if space_ctrl && c.shift && !(c.cmd && c.mac_ctrl) => SelectAll,
        Key::Space if space_ctrl && !c.shift && !(c.cmd && c.mac_ctrl) => SelectColumns,
        Key::Space if c.shift && !space_ctrl => SelectRows,
        Key::A if cmd => SelectAll,
        Key::Enter if c.at_most_shift() => Advance {
            drow: if c.shift { -1 } else { 1 },
            dcol: 0,
        },
        Key::Tab if c.at_most_shift() => Advance {
            drow: 0,
            dcol: if c.shift { -1 } else { 1 },
        },
        Key::F2 if c.none() => EditCell,
        Key::U if mac && c.mac_ctrl_only() => EditCell,
        Key::Backspace if c.none() => EditEmpty,
        Key::Delete if c.none() => ClearContents,
        Key::Escape if c.none() => Cancel,
        Key::Z if cmd => Undo,
        Key::Z if cmd_shift => Redo,
        Key::Y if cmd => Redo,
        Key::D if cmd => FillDown,
        Key::R if cmd => FillRight,
        Key::Plus if c.cmd && !c.alt && !c.mac_ctrl => InsertCells,
        Key::Equals if cmd_shift => InsertCells,
        Key::Minus if cmd => DeleteCells,
        Key::F if cmd => Find,
        Key::F if mac && cmd_shift => ToggleFilter,
        Key::H if !mac && cmd => Replace,
        Key::H if mac && (cmd_shift || c.mac_ctrl_only()) => Replace,
        Key::G if !mac && cmd => GoTo,
        // Excel for Mac: Control+G is Go To; Cmd+G is Find Next, which has no command here.
        Key::G if mac && c.mac_ctrl_only() => GoTo,
        Key::F5 if c.none() => GoTo,
        Key::L if cmd_shift => ToggleFilter,
        Key::O if cmd => Open,
        Key::S if cmd => Save,
        Key::B if cmd => Format(FormatCmd::Bold),
        Key::I if cmd => Format(FormatCmd::Italic),
        Key::U if cmd && !(mac && c.mac_ctrl) => Format(FormatCmd::Underline),
        // Strikethrough: Ctrl+5 (Excel for Mac: Cmd+Shift+X, Cmd+Shift+5 is a screenshot).
        Key::Num5 if !mac && cmd => Format(FormatCmd::Strikethrough),
        Key::X if mac && cmd_shift => Format(FormatCmd::Strikethrough),
        Key::Num1 if cmd => Format(FormatCmd::FormatCells),
        // Number formats: Ctrl+Shift+<symbol> (the symbol is Shift+digit on a US keyboard;
        // egui reports the digit key, or the symbol's own key on some platforms). Excel for Mac
        // uses the Control key (Cmd+Shift+3/4/5/6 are system screenshots).
        k if numfmt_chord(c, mac) => match k {
            Key::Backtick => Format(FormatCmd::General),
            Key::Num1 | Key::Exclamationmark => Format(FormatCmd::Number),
            Key::Num2 => Format(FormatCmd::Time),
            Key::Num3 => Format(FormatCmd::Date),
            Key::Num4 => Format(FormatCmd::Currency),
            Key::Num5 => Format(FormatCmd::Percent),
            Key::Num6 => Format(FormatCmd::Scientific),
            _ => return None,
        },
        // Excel: Ctrl+Alt+V; Excel for Mac: Control+Cmd+V.
        Key::V if !mac && c.cmd && c.alt && !c.shift => PasteSpecial,
        Key::V if mac && c.cmd && c.mac_ctrl && !c.alt && !c.shift => PasteSpecial,
        _ => return None,
    })
}

/// The navigation key for an arrow / paging key, Ctrl variants when `ctrl` is held.
fn nav_key(key: Key, ctrl: bool) -> Option<NavKey> {
    Some(match (key, ctrl) {
        (Key::ArrowUp, false) => NavKey::Up,
        (Key::ArrowDown, false) => NavKey::Down,
        (Key::ArrowLeft, false) => NavKey::Left,
        (Key::ArrowRight, false) => NavKey::Right,
        (Key::ArrowUp, true) => NavKey::CtrlUp,
        (Key::ArrowDown, true) => NavKey::CtrlDown,
        (Key::ArrowLeft, true) => NavKey::CtrlLeft,
        (Key::ArrowRight, true) => NavKey::CtrlRight,
        (Key::Home, false) => NavKey::Home,
        (Key::End, false) => NavKey::End,
        (Key::Home, true) => NavKey::CtrlHome,
        (Key::End, true) => NavKey::CtrlEnd,
        (Key::PageUp, _) => NavKey::PageUp,
        (Key::PageDown, _) => NavKey::PageDown,
        _ => return None,
    })
}

/// The modifiers of the number-format shortcuts: Ctrl+Shift, on macOS Control+Shift (not Cmd).
fn numfmt_chord(c: Chord, mac: bool) -> bool {
    c.shift && !c.alt && if mac { c.mac_ctrl && !c.cmd } else { c.cmd }
}

/// Editor command for a pressed key. `typed` is true when the edit began by typing over the
/// cell (Excel's Enter mode: arrows commit and move) rather than F2/double-click (Edit mode:
/// arrows move the text cursor and are not mapped).
///
/// Alt+Enter is a newline, never a commit; on macOS Option+Return, Control+Option+Return and
/// Cmd+Option+Return all insert a newline, and Cmd+T toggles reference anchoring like F4.
pub fn editor_command(key: Key, mods: Modifiers, mac: bool, typed: bool) -> Option<EditorCommand> {
    use EditorCommand::*;
    let c = Chord::new(mods, mac);
    if let Some(date) = date_time(key, c, mac) {
        return Some(if date { InsertDate } else { InsertTime });
    }
    Some(match key {
        Key::Enter if c.alt && !c.shift && !c.cmd && !c.mac_ctrl => Newline,
        Key::Enter if mac && c.alt && !c.shift && (c.cmd != c.mac_ctrl) => Newline,
        Key::Enter if c.at_most_shift() => Commit {
            drow: if c.shift { -1 } else { 1 },
            dcol: 0,
        },
        Key::Tab if c.at_most_shift() => Commit {
            drow: 0,
            dcol: if c.shift { -1 } else { 1 },
        },
        Key::ArrowUp if typed && c.none() => Commit { drow: -1, dcol: 0 },
        Key::ArrowDown if typed && c.none() => Commit { drow: 1, dcol: 0 },
        Key::ArrowLeft if typed && c.none() => Commit { drow: 0, dcol: -1 },
        Key::ArrowRight if typed && c.none() => Commit { drow: 0, dcol: 1 },
        Key::Escape if c.none() => Cancel,
        Key::F4 if c.none() => ToggleReference,
        Key::T if mac && c.cmd_only() => ToggleReference,
        _ => return None,
    })
}

/// Human-readable shortcut text for menus ("Ctrl+D", "Cmd+D").
///
/// macOS labels spell out "Cmd+" because egui's default fonts have no ⌘ glyph. `None` for
/// commands without a single menu-worthy shortcut (`Nav`, `Advance`).
pub fn shortcut_label(cmd: Command, mac: bool) -> Option<&'static str> {
    use Command::*;
    let (win, mac_label) = match cmd {
        Nav { .. } | Advance { .. } => return None,
        SelectColumns => ("Ctrl+Space", "Ctrl+Space"),
        SelectRows => ("Shift+Space", "Shift+Space"),
        SelectAll => ("Ctrl+A", "Cmd+A"),
        EditCell => ("F2", "F2"),
        EditEmpty => ("Backspace", "Delete"),
        ClearContents => ("Delete", "Fn+Delete"),
        Cancel => ("Esc", "Esc"),
        Undo => ("Ctrl+Z", "Cmd+Z"),
        Redo => ("Ctrl+Y", "Cmd+Shift+Z"),
        FillDown => ("Ctrl+D", "Cmd+D"),
        FillRight => ("Ctrl+R", "Cmd+R"),
        InsertDate => ("Ctrl+;", "Ctrl+;"),
        InsertTime => ("Ctrl+Shift+;", "Cmd+;"),
        InsertCells => ("Ctrl+Shift+=", "Cmd+Shift+="),
        DeleteCells => ("Ctrl+-", "Cmd+-"),
        Find => ("Ctrl+F", "Cmd+F"),
        Replace => ("Ctrl+H", "Cmd+Shift+H"),
        GoTo => ("Ctrl+G", "Ctrl+G"),
        ToggleFilter => ("Ctrl+Shift+L", "Cmd+Shift+L"),
        PasteSpecial => ("Ctrl+Alt+V", "Ctrl+Cmd+V"),
        Open => ("Ctrl+O", "Cmd+O"),
        Save => ("Ctrl+S", "Cmd+S"),
        Format(f) => match f {
            FormatCmd::Bold => ("Ctrl+B", "Cmd+B"),
            FormatCmd::Italic => ("Ctrl+I", "Cmd+I"),
            FormatCmd::Underline => ("Ctrl+U", "Cmd+U"),
            FormatCmd::Strikethrough => ("Ctrl+5", "Cmd+Shift+X"),
            FormatCmd::FormatCells => ("Ctrl+1", "Cmd+1"),
            FormatCmd::General => ("Ctrl+Shift+~", "Ctrl+Shift+~"),
            FormatCmd::Number => ("Ctrl+Shift+!", "Ctrl+Shift+!"),
            FormatCmd::Currency => ("Ctrl+Shift+$", "Ctrl+Shift+$"),
            FormatCmd::Percent => ("Ctrl+Shift+%", "Ctrl+Shift+%"),
            FormatCmd::Scientific => ("Ctrl+Shift+^", "Ctrl+Shift+^"),
            FormatCmd::Date => ("Ctrl+Shift+#", "Ctrl+Shift+#"),
            FormatCmd::Time => ("Ctrl+Shift+@", "Ctrl+Shift+@"),
        },
    };
    Some(if mac { mac_label } else { win })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Command::*;

    /// Modifiers as egui-winit reports them: `command` mirrors Ctrl elsewhere and Cmd on macOS.
    fn m(mac: bool, ctrl: bool, cmd: bool, shift: bool, alt: bool) -> Modifiers {
        Modifiers {
            alt,
            ctrl,
            shift,
            mac_cmd: mac && cmd,
            command: if mac { cmd } else { ctrl },
        }
    }

    const NONE: u8 = 0;
    const CTRL: u8 = 1;
    const CMD: u8 = 2;
    const SHIFT: u8 = 4;
    const ALT: u8 = 8;

    fn mods(mac: bool, bits: u8) -> Modifiers {
        m(
            mac,
            bits & CTRL != 0,
            bits & CMD != 0,
            bits & SHIFT != 0,
            bits & ALT != 0,
        )
    }

    /// The "Ctrl" of a portable shortcut on each platform.
    fn primary(mac: bool) -> u8 {
        if mac {
            CMD
        } else {
            CTRL
        }
    }

    fn nav(key: NavKey, extend: bool) -> Option<Command> {
        Some(Nav { key, extend })
    }

    /// Shortcuts that behave the same on both platforms (`P` = Ctrl / Cmd).
    #[test]
    fn grid_portable_table() {
        for mac in [false, true] {
            let p = primary(mac);
            let table: &[(Key, u8, Option<Command>)] = &[
                (Key::ArrowUp, NONE, nav(NavKey::Up, false)),
                (Key::ArrowDown, NONE, nav(NavKey::Down, false)),
                (Key::ArrowLeft, SHIFT, nav(NavKey::Left, true)),
                (Key::ArrowRight, NONE, nav(NavKey::Right, false)),
                (Key::PageUp, NONE, nav(NavKey::PageUp, false)),
                (Key::PageDown, SHIFT, nav(NavKey::PageDown, true)),
                (Key::Home, NONE, nav(NavKey::Home, false)),
                (Key::End, SHIFT, nav(NavKey::End, true)),
                (Key::ArrowUp, p, nav(NavKey::CtrlUp, false)),
                (Key::ArrowDown, p | SHIFT, nav(NavKey::CtrlDown, true)),
                (Key::ArrowLeft, p, nav(NavKey::CtrlLeft, false)),
                (Key::ArrowRight, p | SHIFT, nav(NavKey::CtrlRight, true)),
                (Key::Home, p, nav(NavKey::CtrlHome, false)),
                (Key::End, p, nav(NavKey::CtrlEnd, false)),
                (Key::End, p | SHIFT, nav(NavKey::CtrlEnd, true)),
                (Key::PageUp, ALT, None),
                (Key::PageDown, ALT, None),
                (Key::PageUp, p, None),
                (Key::ArrowUp, ALT, None),
                (Key::Space, SHIFT, Some(SelectRows)),
                (Key::Space, p | SHIFT, Some(SelectAll)),
                (Key::Space, NONE, None),
                (Key::A, p, Some(SelectAll)),
                (Key::A, NONE, None),
                (Key::A, SHIFT, None),
                (Key::Enter, NONE, Some(Advance { drow: 1, dcol: 0 })),
                (Key::Enter, SHIFT, Some(Advance { drow: -1, dcol: 0 })),
                (Key::Tab, NONE, Some(Advance { drow: 0, dcol: 1 })),
                (Key::Tab, SHIFT, Some(Advance { drow: 0, dcol: -1 })),
                (Key::Enter, ALT, None),
                (Key::F2, NONE, Some(EditCell)),
                (Key::F2, SHIFT, None),
                (Key::Backspace, NONE, Some(EditEmpty)),
                (Key::Delete, NONE, Some(ClearContents)),
                (Key::Delete, SHIFT, None),
                (Key::Escape, NONE, Some(Cancel)),
                (Key::Z, p, Some(Undo)),
                (Key::Z, p | SHIFT, Some(Redo)),
                (Key::Y, p, Some(Redo)),
                (Key::Z, NONE, None),
                (Key::D, p, Some(FillDown)),
                (Key::D, p | ALT, None),
                (Key::D, p | SHIFT, None),
                (Key::R, p, Some(FillRight)),
                (Key::Plus, p, Some(InsertCells)),
                (Key::Plus, p | SHIFT, Some(InsertCells)),
                (Key::Equals, p | SHIFT, Some(InsertCells)),
                (Key::Equals, p, None),
                (Key::Minus, p, Some(DeleteCells)),
                (Key::Minus, NONE, None),
                (Key::F, p, Some(Find)),
                (Key::F5, NONE, Some(GoTo)),
                (Key::L, p | SHIFT, Some(ToggleFilter)),
                (Key::L, p, None),
                (Key::O, p, Some(Open)),
                (Key::S, p, Some(Save)),
                (Key::S, p | ALT, None),
                (Key::Num1, NONE, None),
                (Key::Q, NONE, None),
            ];
            for &(key, bits, want) in table {
                assert_eq!(
                    grid_command(key, mods(mac, bits), mac),
                    want,
                    "mac={mac} key={key:?} bits={bits}"
                );
            }
        }
    }

    #[test]
    fn grid_windows_table() {
        let table: &[(Key, u8, Option<Command>)] = &[
            (Key::Space, CTRL, Some(SelectColumns)),
            (Key::G, CTRL, Some(GoTo)),
            (Key::G, CTRL | SHIFT, None),
            (Key::H, CTRL, Some(Replace)),
            (Key::H, CTRL | SHIFT, None),
            (Key::F, CTRL | SHIFT, None),
            (Key::U, CTRL, Some(Format(FormatCmd::Underline))),
            (Key::B, CTRL, Some(Format(FormatCmd::Bold))),
            (Key::I, CTRL, Some(Format(FormatCmd::Italic))),
            (Key::Num5, CTRL, Some(Format(FormatCmd::Strikethrough))),
            (Key::Num1, CTRL, Some(Format(FormatCmd::FormatCells))),
            (Key::Num4, CTRL | SHIFT, Some(Format(FormatCmd::Currency))),
            (Key::Num5, CTRL | SHIFT, Some(Format(FormatCmd::Percent))),
            (Key::Num3, CTRL | SHIFT, Some(Format(FormatCmd::Date))),
            (Key::Num2, CTRL | SHIFT, Some(Format(FormatCmd::Time))),
            (Key::Num1, CTRL | SHIFT, Some(Format(FormatCmd::Number))),
            (
                Key::Backtick,
                CTRL | SHIFT,
                Some(Format(FormatCmd::General)),
            ),
            (Key::B, CTRL | SHIFT, None),
            (Key::B, CTRL | ALT, None),
            (Key::T, CTRL, None),
            (Key::Semicolon, CTRL, Some(InsertDate)),
            (Key::Semicolon, CTRL | SHIFT, Some(InsertTime)),
            (Key::Colon, CTRL, Some(InsertTime)),
            (Key::Colon, CTRL | SHIFT, Some(InsertTime)),
            (Key::Semicolon, CTRL | ALT, None),
            (Key::Semicolon, NONE, None),
            (Key::V, CTRL | ALT, Some(PasteSpecial)),
            (Key::V, CTRL | ALT | SHIFT, None),
            (Key::V, CTRL, None),
            (Key::V, ALT, None),
        ];
        for &(key, bits, want) in table {
            assert_eq!(
                grid_command(key, mods(false, bits), false),
                want,
                "key={key:?} bits={bits}"
            );
        }
    }

    #[test]
    fn grid_mac_table() {
        let table: &[(Key, u8, Option<Command>)] = &[
            (Key::Space, CTRL, Some(SelectColumns)),
            (Key::Space, CMD, Some(SelectColumns)),
            (Key::Space, CTRL | SHIFT, Some(SelectAll)),
            (Key::H, CMD, None),
            (Key::H, CMD | SHIFT, Some(Replace)),
            // Excel for Mac: Control+G / F5 = Go To; Cmd+G is Find Next (unmapped).
            (Key::G, CTRL, Some(GoTo)),
            (Key::G, CMD, None),
            (Key::G, CTRL | SHIFT, None),
            (Key::G, CTRL | CMD, None),
            (Key::H, CTRL, Some(Replace)),
            (Key::F, CMD | SHIFT, Some(ToggleFilter)),
            (Key::U, CTRL, Some(EditCell)),
            (Key::U, CMD, Some(Format(FormatCmd::Underline))),
            (Key::B, CMD, Some(Format(FormatCmd::Bold))),
            (Key::Num1, CMD, Some(Format(FormatCmd::FormatCells))),
            (Key::Num4, CTRL | SHIFT, Some(Format(FormatCmd::Currency))),
            (Key::Num4, CMD | SHIFT, None),
            (Key::Num5, CMD | SHIFT, None),
            (Key::Num5, CMD, None),
            (Key::X, CMD | SHIFT, Some(Format(FormatCmd::Strikethrough))),
            (Key::Y, CMD, Some(Redo)),
            (Key::Semicolon, CTRL, Some(InsertDate)),
            (Key::Semicolon, CMD, Some(InsertTime)),
            (Key::Semicolon, CMD | SHIFT, Some(InsertTime)),
            (Key::Colon, CMD, Some(InsertTime)),
            (Key::Semicolon, CTRL | CMD, None),
            (Key::Semicolon, CTRL | SHIFT, None),
            (Key::V, CTRL | CMD, Some(PasteSpecial)),
            (Key::V, CMD, None),
            (Key::V, CMD | ALT, None),
            (Key::D, CTRL, None),
            (Key::ArrowUp, CTRL, None),
            (Key::Z, CTRL, None),
        ];
        for &(key, bits, want) in table {
            assert_eq!(
                grid_command(key, mods(true, bits), true),
                want,
                "key={key:?} bits={bits}"
            );
        }
    }

    #[test]
    fn editor_table() {
        use EditorCommand::*;
        for mac in [false, true] {
            let p = primary(mac);
            let table: &[(Key, u8, bool, Option<EditorCommand>)] = &[
                (Key::Enter, NONE, false, Some(Commit { drow: 1, dcol: 0 })),
                (Key::Enter, SHIFT, false, Some(Commit { drow: -1, dcol: 0 })),
                (Key::Tab, NONE, true, Some(Commit { drow: 0, dcol: 1 })),
                (Key::Tab, SHIFT, true, Some(Commit { drow: 0, dcol: -1 })),
                (Key::ArrowUp, NONE, true, Some(Commit { drow: -1, dcol: 0 })),
                (
                    Key::ArrowDown,
                    NONE,
                    true,
                    Some(Commit { drow: 1, dcol: 0 }),
                ),
                (
                    Key::ArrowLeft,
                    NONE,
                    true,
                    Some(Commit { drow: 0, dcol: -1 }),
                ),
                (
                    Key::ArrowRight,
                    NONE,
                    true,
                    Some(Commit { drow: 0, dcol: 1 }),
                ),
                (Key::ArrowUp, NONE, false, None),
                (Key::ArrowRight, NONE, false, None),
                (Key::ArrowLeft, SHIFT, true, None),
                (Key::ArrowLeft, p, true, None),
                (Key::Escape, NONE, false, Some(Cancel)),
                (Key::Enter, ALT, false, Some(Newline)),
                (Key::Enter, ALT, true, Some(Newline)),
                (Key::Enter, ALT | SHIFT, false, None),
                (Key::Enter, p, false, None),
                (Key::F4, NONE, false, Some(ToggleReference)),
                (Key::F4, SHIFT, false, None),
                (Key::A, NONE, true, None),
                (Key::Space, NONE, true, None),
                (Key::Backspace, NONE, true, None),
            ];
            for &(key, bits, typed, want) in table {
                assert_eq!(
                    editor_command(key, mods(mac, bits), mac, typed),
                    want,
                    "mac={mac} key={key:?} bits={bits} typed={typed}"
                );
            }
        }
        let win: &[(Key, u8, Option<EditorCommand>)] = &[
            (Key::Semicolon, CTRL, Some(InsertDate)),
            (Key::Semicolon, CTRL | SHIFT, Some(InsertTime)),
            (Key::Colon, CTRL, Some(InsertTime)),
            (Key::T, CTRL, None),
            (Key::Enter, CTRL | ALT, None),
        ];
        for &(key, bits, want) in win {
            assert_eq!(editor_command(key, mods(false, bits), false, true), want);
        }
        let mac: &[(Key, u8, Option<EditorCommand>)] = &[
            (Key::Semicolon, CTRL, Some(InsertDate)),
            (Key::Semicolon, CMD, Some(InsertTime)),
            (Key::T, CMD, Some(ToggleReference)),
            (Key::T, CMD | SHIFT, None),
            (Key::Enter, CTRL | ALT, Some(Newline)),
            (Key::Enter, CMD | ALT, Some(Newline)),
            (Key::Enter, CTRL | CMD | ALT, None),
            (Key::Enter, CTRL, None),
        ];
        for &(key, bits, want) in mac {
            assert_eq!(
                editor_command(key, mods(true, bits), true, true),
                want,
                "key={key:?} bits={bits}"
            );
        }
    }

    /// Plain (unmodified) text keys never map in the grid: typing starts an edit instead.
    #[test]
    fn plain_text_keys_are_unmapped() {
        for mac in [false, true] {
            for &key in Key::ALL {
                let name = key.name();
                let is_text = name.len() == 1 && name.chars().all(|c| c.is_ascii_alphanumeric());
                if is_text {
                    assert_eq!(grid_command(key, Modifiers::NONE, mac), None, "{key:?}");
                    assert_eq!(grid_command(key, Modifiers::SHIFT, mac), None, "{key:?}");
                }
            }
        }
    }

    /// Exhaustive sweep: Alt never combines with a grid shortcut (Paste Special's Ctrl+Alt+V
    /// is the one exception), and every result is stable
    /// whether `ctrl` arrives as `Modifiers::CTRL` or `Modifiers::COMMAND` off macOS.
    #[test]
    fn exhaustive_modifier_sweep() {
        for mac in [false, true] {
            for &key in Key::ALL {
                for bits in 0..16u8 {
                    let md = mods(mac, bits);
                    let got = grid_command(key, md, mac);
                    if bits & ALT != 0 {
                        let paste_special = key == Key::V && got == Some(Command::PasteSpecial);
                        assert!(
                            got.is_none() || paste_special,
                            "mac={mac} {key:?} bits={bits}"
                        );
                    }
                    let _ = editor_command(key, md, mac, true);
                    let _ = editor_command(key, md, mac, false);
                }
                if !mac {
                    let a = grid_command(key, Modifiers::CTRL, false);
                    let b = grid_command(key, Modifiers::COMMAND, false);
                    assert_eq!(a, b, "{key:?}");
                }
            }
        }
    }

    /// Parses a menu label back into a key chord.
    fn parse_label(label: &str, mac: bool) -> (Key, Modifiers) {
        let mut bits = NONE;
        let mut fn_key = false;
        let parts: Vec<&str> = label.split('+').collect();
        let (key_name, mod_names) = parts.split_last().expect("label");
        for name in mod_names {
            match *name {
                "Ctrl" => bits |= CTRL,
                "Cmd" => bits |= CMD,
                "Shift" => bits |= SHIFT,
                "Fn" => fn_key = true,
                other => panic!("unknown modifier {other}"),
            }
        }
        let key = match *key_name {
            "Space" => Key::Space,
            "Esc" => Key::Escape,
            // A Mac's "delete" key is Backspace; Fn+delete is forward Delete.
            "Delete" if mac && !fn_key => Key::Backspace,
            "Delete" => Key::Delete,
            "Backspace" => Key::Backspace,
            ";" => Key::Semicolon,
            "=" => Key::Equals,
            "-" => Key::Minus,
            other => Key::from_name(other).unwrap_or_else(|| panic!("key {other}")),
        };
        (key, mods(mac, bits))
    }

    /// Every menu label, typed back in, triggers its command.
    #[test]
    fn labels_round_trip() {
        let all = [
            SelectColumns,
            SelectRows,
            SelectAll,
            EditCell,
            EditEmpty,
            ClearContents,
            Cancel,
            Undo,
            Redo,
            FillDown,
            FillRight,
            InsertDate,
            InsertTime,
            InsertCells,
            DeleteCells,
            Find,
            Replace,
            GoTo,
            ToggleFilter,
            Open,
            Save,
        ];
        for mac in [false, true] {
            for cmd in all {
                let label = shortcut_label(cmd, mac).expect("label");
                assert!(label.is_ascii(), "{label}");
                let (key, md) = parse_label(label, mac);
                assert_eq!(grid_command(key, md, mac), Some(cmd), "mac={mac} {label}");
            }
            let n = Nav {
                key: NavKey::Up,
                extend: false,
            };
            assert_eq!(shortcut_label(n, mac), None);
            assert_eq!(shortcut_label(Advance { drow: 1, dcol: 0 }, mac), None);
        }
        assert_eq!(shortcut_label(FillDown, false), Some("Ctrl+D"));
        assert_eq!(shortcut_label(FillDown, true), Some("Cmd+D"));
        assert_eq!(shortcut_label(ToggleFilter, false), Some("Ctrl+Shift+L"));
        assert_eq!(shortcut_label(InsertDate, false), Some("Ctrl+;"));
        assert_eq!(shortcut_label(GoTo, false), Some("Ctrl+G"));
        // Excel for Mac uses Control+G (Cmd+G is Find Next there).
        assert_eq!(shortcut_label(GoTo, true), Some("Ctrl+G"));
    }
}
