//! egui_kittest interaction tests for the Find & Replace panel, the Sort dialog and the
//! Insert/Delete dialog (headless: accessibility tree + input events, no rendering).
use egui::accesskit::Role;
use egui::{Key, Modifiers};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use vg_app::find_replace::{FindOutcome, FindReplace};
use vg_app::insert_delete::{InsDelDialog, InsDelKind, InsDelOp, InsDelOutcome};
use vg_app::sort_dialog::{SortDialog, SortOutcome};
use vg_core::{CellRange, CellRef, SearchQuery, SortKey, SortKind};

/// A widget under test plus every non-trivial outcome it returned.
struct St<W, O> {
    w: W,
    out: Vec<O>,
}

fn harness<W: 'static, O: PartialEq + 'static>(
    w: W,
    none: O,
    mut f: impl FnMut(&mut W, &mut egui::Ui) -> O + 'static,
) -> Harness<'static, St<W, O>> {
    let mut h = Harness::builder()
        .with_size(egui::vec2(900.0, 400.0))
        .build_ui_state(
            move |ui, s: &mut St<W, O>| {
                let o = f(&mut s.w, ui);
                if o != none {
                    s.out.push(o);
                }
            },
            St { w, out: Vec::new() },
        );
    h.run_steps(2);
    h
}

fn take<W, O>(h: &mut Harness<'static, St<W, O>>) -> Vec<O> {
    std::mem::take(&mut h.state_mut().out)
}

fn q(needle: &str, case: bool) -> SearchQuery {
    SearchQuery {
        needle: needle.into(),
        case_sensitive: case,
        whole_cell: false,
        col: None,
    }
}

fn find_harness(replace: bool) -> Harness<'static, St<FindReplace, FindOutcome>> {
    let mut f = FindReplace::default();
    f.show(replace);
    harness(f, FindOutcome::None, |w, ui| w.ui(ui))
}

#[test]
fn find_typing_searches_and_enter_walks_hits() {
    let mut h = find_harness(false);
    assert!(!h.state().w.focus, "focus request consumed");
    assert!(h.query_by_label("Replace with").is_none());

    h.get_by_label("Find").type_text("abc");
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![FindOutcome::Search(q("abc", false))]);

    // The field kept focus: Enter -> Next, Shift+Enter -> Prev.
    h.press_key(Key::Enter);
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![FindOutcome::Next]);
    h.press_key_modifiers(Modifiers::SHIFT, Key::Enter);
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![FindOutcome::Prev]);

    h.get_by_label("Next").click();
    h.run_steps(2);
    h.get_by_label("Prev").click();
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![FindOutcome::Next, FindOutcome::Prev]);

    h.get_by_label("Match case").click();
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![FindOutcome::Search(q("abc", true))]);

    // The app reports progress through `status`.
    h.state_mut().w.status = "3 of 1,204".into();
    h.run_steps(2);
    h.get_by_label("3 of 1,204");
}

#[test]
fn enter_after_reopen_searches_first_and_esc_closes() {
    let mut f = FindReplace {
        find: "x".into(),
        ..FindReplace::default()
    };
    f.show(false);
    let mut h = harness(f, FindOutcome::None, |w, ui| w.ui(ui));
    h.press_key(Key::Enter);
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![FindOutcome::Search(q("x", false))]);
    h.press_key(Key::Enter);
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![FindOutcome::Next]);

    h.press_key(Key::Escape);
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![FindOutcome::Close]);
}

#[test]
fn close_button_and_empty_query() {
    let mut h = find_harness(true);
    // Empty find text: the buttons are disabled and nothing is asked for.
    h.get_by_label("Next").click();
    h.get_by_label("Replace all").click();
    h.run_steps(2);
    assert!(take(&mut h).is_empty());
    h.get_by_label("✕").click();
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![FindOutcome::Close]);
}

#[test]
fn replace_one_and_all() {
    let mut h = find_harness(true);
    h.get_by_label("Find").type_text("cat");
    h.run_steps(2);
    h.get_by_label("Replace with").focus();
    h.run_steps(1);
    h.get_by_label("Replace with").type_text("dog");
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![FindOutcome::Search(q("cat", false))]);
    h.get_by_label("Replace").click();
    h.run_steps(2);
    h.get_by_label("Replace all").click();
    h.run_steps(2);
    assert_eq!(
        take(&mut h),
        vec![
            FindOutcome::ReplaceOne {
                query: q("cat", false),
                with: "dog".into()
            },
            FindOutcome::ReplaceAll {
                query: q("cat", false),
                with: "dog".into()
            }
        ]
    );
    // Toggle hides the replace row.
    h.get_by_label("Replace mode").click();
    h.run_steps(2);
    assert!(!h.state().w.replace_mode);
    assert!(h.query_by_label("Replace with").is_none());
}

fn sort_harness() -> Harness<'static, St<SortDialog, SortOutcome>> {
    let d = SortDialog::new(0, vec!["Name".into(), "Age".into(), "City".into()]);
    harness(d, SortOutcome::None, |w, ui| w.ui(ui))
}

/// Chooses `item` in the `combo`-th picker. Accessibility clicks are not pointer clicks, so a
/// popup stays open after choosing; the item is clicked directly when it is still shown.
fn pick(h: &mut Harness<'static, St<SortDialog, SortOutcome>>, combo: usize, item: &str) {
    if h.query_by_label(item).is_none() {
        h.get_all_by_role(Role::ComboBox)
            .nth(combo)
            .expect("combo box")
            .click();
        h.run_steps(2);
    }
    h.get_by_label(item).click();
    h.run_steps(2);
}

#[test]
fn sort_levels_and_ok() {
    let mut h = sort_harness();
    pick(&mut h, 0, "Age");
    pick(&mut h, 1, "Descending");
    pick(&mut h, 2, "Number");
    h.get_by_label("Add level").click();
    h.run_steps(2);
    assert_eq!(h.state().w.levels().len(), 2);
    h.get_by_label("Then by");
    h.get_by_label("OK").click();
    h.run_steps(2);
    assert_eq!(
        take(&mut h),
        vec![SortOutcome::Apply(vec![
            SortKey {
                col: 1,
                descending: true,
                kind: SortKind::Number
            },
            SortKey {
                col: 0,
                descending: false,
                kind: SortKind::Auto
            }
        ])]
    );
}

#[test]
fn sort_duplicate_blocks_ok_and_move_delete() {
    let mut h = sort_harness();
    h.get_by_label("Add level").click();
    h.run_steps(2);
    // Second level is on "Age"; set it to "Name" too.
    pick(&mut h, 3, "Name");
    h.get_by_label("Name is sorted more than once.");
    h.get_by_label("OK").click();
    h.run_steps(2);
    assert!(take(&mut h).is_empty());
    pick(&mut h, 3, "City");
    assert!(h.query_by_label("Name is sorted more than once.").is_none());
    h.get_by_label("Move up").click();
    h.run_steps(2);
    let cols: Vec<_> = h.state().w.levels().iter().map(|k| k.col).collect();
    assert_eq!(cols, vec![2, 0]);
    h.get_by_label("Delete level").click();
    h.run_steps(2);
    let cols: Vec<_> = h.state().w.levels().iter().map(|k| k.col).collect();
    assert_eq!(cols, vec![0]);
    h.get_by_label("Cancel").click();
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![SortOutcome::Cancel]);
}

#[test]
fn sort_esc_in_open_picker_only_closes_it() {
    let mut h = sort_harness();
    h.get_all_by_role(Role::ComboBox)
        .next()
        .expect("combo box")
        .click();
    h.run_steps(2);
    assert!(h.query_by_label("City").is_some(), "picker open");
    h.press_key(Key::Escape);
    h.run_steps(2);
    assert!(
        take(&mut h).is_empty(),
        "Esc closed the picker, not the dialog"
    );
    assert!(h.query_by_label("City").is_none(), "picker closed");
    // With no picker open, Esc cancels.
    h.press_key(Key::Escape);
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![SortOutcome::Cancel]);
}

#[test]
fn sort_enter_in_open_picker_only_picks() {
    let mut h = sort_harness();
    h.get_all_by_role(Role::ComboBox)
        .next()
        .expect("combo box")
        .click();
    h.run_steps(2);
    h.get_by_label("City").focus();
    h.run_steps(1);
    h.press_key(Key::Enter);
    h.run_steps(2);
    assert!(
        take(&mut h).is_empty(),
        "Enter picked an item, it did not apply"
    );
    assert_eq!(h.state().w.levels()[0].col, 2);
}

#[test]
fn sort_enter_on_focused_button_only_presses_it() {
    let mut h = sort_harness();
    h.get_by_label("Add level").focus();
    h.run_steps(1);
    h.press_key(Key::Enter);
    h.run_steps(2);
    assert!(
        take(&mut h).is_empty(),
        "Enter pressed Add level, it did not apply"
    );
    assert_eq!(h.state().w.levels().len(), 2);

    // A focused (closed) picker: Enter opens it rather than applying.
    let mut h = sort_harness();
    h.get_all_by_role(Role::ComboBox)
        .next()
        .expect("combo box")
        .focus();
    h.run_steps(1);
    h.press_key(Key::Enter);
    h.run_steps(2);
    assert!(take(&mut h).is_empty());
}

#[test]
fn sort_enter_without_focus_applies() {
    let mut h = sort_harness();
    h.press_key(Key::Enter);
    h.run_steps(2);
    assert_eq!(
        take(&mut h),
        vec![SortOutcome::Apply(vec![SortKey {
            col: 0,
            descending: false,
            kind: SortKind::Auto
        }])]
    );
}

fn insdel_harness(kind: InsDelKind) -> Harness<'static, St<InsDelDialog, InsDelOutcome>> {
    let range = CellRange::new(CellRef { row: 3, col: 1 }, CellRef { row: 4, col: 3 });
    harness(
        InsDelDialog::new(kind, range),
        InsDelOutcome::None,
        |w, ui| w.ui(ui),
    )
}

#[test]
fn insert_entire_column() {
    let mut h = insdel_harness(InsDelKind::Insert);
    h.get_by_label("Entire column").click();
    h.run_steps(2);
    h.get_by_label("OK").click();
    h.run_steps(2);
    assert_eq!(
        take(&mut h),
        vec![InsDelOutcome::Apply(InsDelOp::InsertCols {
            at: 1,
            count: 3
        })]
    );
}

#[test]
fn delete_needs_explicit_choice() {
    let mut h = insdel_harness(InsDelKind::Delete);
    // Ctrl+- then Enter must not delete entire rows by default.
    h.press_key(Key::Enter);
    h.run_steps(2);
    h.get_by_label("OK").click();
    h.run_steps(2);
    assert!(take(&mut h).is_empty(), "nothing applied before a choice");
    assert!(!h.state().w.chosen);

    // Keyboard choice: Enter on the focused radio picks it but does not apply yet.
    h.get_by_label("Entire column").focus();
    h.run_steps(1);
    h.press_key(Key::Enter);
    h.run_steps(2);
    assert!(take(&mut h).is_empty());
    assert!(h.state().w.chosen && !h.state().w.rows);
}

#[test]
fn delete_rows_with_enter_and_cancel_with_esc() {
    let mut h = insdel_harness(InsDelKind::Delete);
    h.get_by_label("Entire row").click();
    h.run_steps(2);
    h.press_key(Key::Enter);
    h.run_steps(2);
    assert_eq!(
        take(&mut h),
        vec![InsDelOutcome::Apply(InsDelOp::DeleteRows {
            at: 3,
            count: 2
        })]
    );
    h.press_key(Key::Escape);
    h.run_steps(2);
    assert_eq!(take(&mut h), vec![InsDelOutcome::Cancel]);
}

#[test]
fn insert_defaults_to_rows_on_enter() {
    let mut h = insdel_harness(InsDelKind::Insert);
    h.press_key(Key::Enter);
    h.run_steps(2);
    assert_eq!(
        take(&mut h),
        vec![InsDelOutcome::Apply(InsDelOp::InsertRows {
            at: 3,
            count: 2
        })]
    );
}
