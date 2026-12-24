//! Platform-aware shortcut chords for UI tests: Excel's "Ctrl+X" is not always Cmd+X on macOS
//! (Replace is Cmd+Shift+H or Control+H, Go To is Control+G, the date is Control+;).
#![allow(dead_code)]
use egui::{Key, Modifiers};
use vg_app::grid_view::MAC;
use vg_app::keymap::{grid_command, Command, FormatCmd};

/// The physical Control key alone (on macOS; elsewhere `ctrl` also means `command`).
fn control() -> Modifiers {
    Modifiers {
        ctrl: true,
        command: !MAC,
        ..Modifiers::NONE
    }
}

/// The key of the Strikethrough shortcut: Ctrl+5, but Cmd+Shift+X on macOS (as in Excel).
pub const STRIKE_KEY: Key = if MAC { Key::X } else { Key::Num5 };

/// The modifiers that make `key` run `want` on this platform, found with the app's own keymap
/// (Cmd / Ctrl first, then with Shift, then the macOS Control key).
pub fn chord(key: Key, want: Command) -> Modifiers {
    let candidates = [
        Modifiers::COMMAND,
        Modifiers::COMMAND | Modifiers::SHIFT,
        control(),
        control() | Modifiers::SHIFT,
        Modifiers::NONE,
        Modifiers::SHIFT,
    ];
    candidates
        .into_iter()
        .find(|m| grid_command(key, *m, MAC) == Some(want))
        .unwrap_or_else(|| panic!("no chord with {key:?} runs {want:?} (mac: {MAC})"))
}

#[test]
fn chords_follow_the_platform_keymap() {
    for mac in [false, true] {
        // The candidates resolve the platform-specific shortcuts on both platforms.
        let pick = |key, want| {
            [
                Modifiers::COMMAND,
                Modifiers::COMMAND | Modifiers::SHIFT,
                Modifiers {
                    ctrl: true,
                    command: !mac,
                    ..Modifiers::NONE
                },
            ]
            .into_iter()
            .find(|m| grid_command(key, *m, mac) == Some(want))
        };
        assert!(pick(Key::H, Command::Replace).is_some(), "mac={mac}");
        let strike = if mac { Key::X } else { Key::Num5 };
        let want = Command::Format(FormatCmd::Strikethrough);
        assert!(pick(strike, want).is_some(), "mac={mac}");
        assert!(pick(Key::G, Command::GoTo).is_some(), "mac={mac}");
        assert!(
            pick(Key::Semicolon, Command::InsertDate).is_some(),
            "mac={mac}"
        );
        assert!(
            pick(Key::Semicolon, Command::InsertTime).is_some(),
            "mac={mac}"
        );
    }
    assert_eq!(chord(Key::Z, Command::Undo), Modifiers::COMMAND);
}
