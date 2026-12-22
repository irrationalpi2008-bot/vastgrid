//! F4 while editing a formula: cycle the reference under the cursor through Excel's four
//! anchoring modes `A1 -> $A$1 -> A$1 -> $A1 -> A1` (ranges toggle both ends together).

/// Toggles the cell reference (or `A1:B2` range) that contains or ends right before the char
/// index `cursor` in `text`. Returns the new text and the new cursor char index (placed after
/// the toggled reference), or `None` when there is no reference there. Text inside string
/// literals is ignored.
pub fn toggle_reference(_text: &str, _cursor: usize) -> Option<(String, usize)> {
    todo!()
}
