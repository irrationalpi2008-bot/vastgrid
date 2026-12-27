//! Insert > PivotTable: the field list opens for the selection, Create computes the pivot in
//! the background and writes it on a new sheet; Data > Refresh PivotTable recomputes it.
mod common;

use common::keys::chord;
use common::{CpuRenderer, TexStore};
use egui::{pos2, Event, Key, Modifiers, PointerButton, Pos2};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use vg_app::args::Args;
use vg_app::keymap::Command;
use vg_app::pivot_panel::Area;
use vg_app::settings::{Settings, ThemeChoice};
use vg_app::{AppOptions, VastgridApp};
use vg_core::CellRef;

struct Ui {
    h: Harness<'static, VastgridApp>,
    _dir: tempfile::TempDir,
}

fn open_fixture() -> Ui {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pivots.xlsx");
    std::fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/pivots.xlsx"),
        &path,
    )
    .unwrap();
    let tex = Rc::new(RefCell::new(TexStore::default()));
    let opts = AppOptions {
        args: Args {
            file: Some(path),
            demo: None,
        },
        settings: Settings {
            theme: ThemeChoice::Light,
            ..Settings::default()
        },
        settings_path: None,
    };
    let h = Harness::builder()
        .with_size(egui::vec2(1100.0, 760.0))
        .with_pixels_per_point(1.0)
        .renderer(CpuRenderer(tex))
        .build_state(
            |ctx, app: &mut VastgridApp| app.ui(ctx),
            VastgridApp::new(opts),
        );
    let mut ui = Ui { h, _dir: dir };
    common::wait::settle(&mut ui.h);
    ui
}

impl Ui {
    fn click_at(&mut self, p: Pos2) {
        let input = self.h.input_mut();
        input.events.push(Event::PointerMoved(p));
        input.events.push(Event::PointerButton {
            pos: p,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        });
        self.h.step();
        self.h.input_mut().events.push(Event::PointerButton {
            pos: p,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        });
        self.h.step();
        self.h.run_steps(4);
    }

    fn cell_pos(&self, row: u64, col: u32) -> Pos2 {
        let g = &self.h.state().grid;
        let x = g.grid_rect.min.x + g.vp.col_left(&g.metrics, col) + g.metrics.col_width(col) / 2.0;
        let y = g.grid_rect.min.y + g.vp.row_top(&g.metrics, row) + g.metrics.row_h / 2.0;
        pos2(x, y)
    }

    fn menu(&mut self, menu: &str, item: &str) {
        // The first match is the menu bar's (a sheet tab can have the same name).
        self.h.get_all_by_label(menu).next().expect("menu").click();
        self.h.run_steps(2);
        self.h.get_by_label(item).click();
        self.h.run_steps(4);
    }
}

#[test]
fn insert_pivot_on_a_new_sheet_and_refresh_it() {
    let mut ui = open_fixture();
    let a1 = ui.cell_pos(0, 0);
    ui.click_at(a1);
    ui.menu("Insert", "PivotTable…");
    {
        let a = ui.h.state_mut();
        let p = a.pivot.as_mut().expect("the field list is open");
        assert_eq!(p.draft.fields, ["Region", "Product", "Sales"]);
        assert_eq!(p.draft.source_text, "Data!$A$1:$C$6");
        p.set_area(0, Area::Rows);
        p.set_area(1, Area::Columns);
        p.set_value(2, true);
    }
    ui.h.run_steps(2);
    ui.h.get_by_label("Create").click();
    common::wait::until(&mut ui.h, "the pivot to be written", |a: &VastgridApp| {
        a.host().is_some_and(|h| h.active_sheet() == 2)
    });
    common::wait::settle(&mut ui.h);
    let a = ui.h.state();
    assert!(a.toast_texts().is_empty(), "{:?}", a.toast_texts());
    let host = a.host().unwrap();
    assert_eq!(host.sheets().len(), 3);
    assert!(host.pivot_at(CellRef { row: 3, col: 0 }).is_some());
    let p = a.pivot.as_ref().unwrap();
    assert!(p.draft.existing.is_some());
    assert_eq!(p.items[&0], ["East", "North", "West"]);
    // The field list stays open: a filter on Product hides B.
    {
        let p = ui.h.state_mut().pivot.as_mut().unwrap();
        p.set_area(1, Area::Filters);
        p.spec.filters[0].hidden.push("B".into());
    }
    ui.h.run_steps(2);
    ui.h.get_by_label("Apply").click();
    common::wait::settle(&mut ui.h);
    ui.h.run_steps(4);
    let a = ui.h.state();
    assert!(a.toast_texts().is_empty(), "{:?}", a.toast_texts());
    assert!(a.pivot.as_ref().unwrap().error.is_none());
    // Close it; refresh from the Data menu with the active cell in the pivot.
    ui.h.get_by_label("Close").click();
    ui.h.run_steps(2);
    assert!(ui.h.state().pivot.is_none());
    let c = ui.cell_pos(4, 0);
    ui.click_at(c);
    ui.menu("Data", "Refresh PivotTable");
    common::wait::settle(&mut ui.h);
    ui.h.run_steps(4);
    assert!(
        ui.h.state().toast_texts().is_empty(),
        "{:?}",
        ui.h.state().toast_texts()
    );
    assert!(ui.h.state().host().unwrap().is_dirty());
}

#[test]
fn undo_of_a_pivot_on_a_new_sheet_returns_to_a_sheet_that_exists() {
    let mut ui = open_fixture();
    let a1 = ui.cell_pos(0, 0);
    ui.click_at(a1);
    ui.menu("Insert", "PivotTable…");
    {
        let p = ui.h.state_mut().pivot.as_mut().unwrap();
        p.set_area(0, Area::Rows);
        p.set_value(2, true);
    }
    ui.h.run_steps(2);
    ui.h.get_by_label("Create").click();
    common::wait::until(&mut ui.h, "the pivot on a new sheet", |a: &VastgridApp| {
        a.host().is_some_and(|h| h.active_sheet() == 2)
    });
    ui.h.get_by_label("Close").click();
    ui.h.run_steps(2);
    // Ctrl+Z (Cmd+Z) on the grid.
    let c = ui.cell_pos(1, 1);
    ui.click_at(c);
    ui.h.press_key_modifiers(chord(Key::Z, Command::Undo), Key::Z);
    common::wait::until(&mut ui.h, "a sheet that exists", |a: &VastgridApp| {
        a.host()
            .is_some_and(|h| h.sheets().len() == 2 && h.active_sheet() == 0)
    });
}

/// A new pivot is laid out like Excel's (compact), and the field list reaches the layout,
/// sorting and Show Values As settings.
#[test]
fn field_list_changes_the_layout() {
    let mut ui = open_fixture();
    let a1 = ui.cell_pos(0, 0);
    ui.click_at(a1);
    ui.menu("Insert", "PivotTable…");
    {
        let p = ui.h.state_mut().pivot.as_mut().unwrap();
        assert_eq!(p.spec.form, vg_core::PivotForm::Compact);
        p.set_area(0, Area::Rows);
        p.set_area(1, Area::Rows);
        p.set_value(2, true);
    }
    ui.h.run_steps(2);
    ui.h.get_by_label("Create").click();
    common::wait::until(&mut ui.h, "the pivot on a new sheet", |a: &VastgridApp| {
        a.host().is_some_and(|h| h.active_sheet() == 2)
    });
    common::wait::settle(&mut ui.h);
    // Through the controls: no grand total line, subtotals below their group.
    ui.h.get_by_label("for columns").click();
    ui.h.run_steps(2);
    ui.h.get_by_label("Subtotals below").click();
    ui.h.run_steps(2);
    {
        let p = ui.h.state().pivot.as_ref().unwrap();
        assert!(p.spec.hide_col_totals && p.spec.subtotals_below);
        assert!(p.spec.option(0).subtotal);
    }
    ui.h.get_by_label("Apply").click();
    common::wait::settle(&mut ui.h);
    ui.h.run_steps(4);
    let a = ui.h.state();
    assert!(a.pivot.as_ref().unwrap().error.is_none());
    // Row Labels, 3 regions with their products and subtotals: no line after the last one.
    let host = a.host().unwrap();
    let last = (3..40)
        .take_while(|&row| host.pivot_at(CellRef { row, col: 0 }).is_some())
        .last();
    assert_eq!(last, Some(13));
}

/// The open field list belongs to its pivot, also when an earlier one goes with its sheet.
#[test]
fn deleting_a_sheet_with_another_pivot_leaves_the_field_list_on_its_own() {
    let mut ui = open_fixture();
    for sheet in [2, 3] {
        // The sheet tab is after the menu of the same name.
        ui.h.get_all_by_label("Data").last().expect("tab").click();
        ui.h.run_steps(4);
        let a1 = ui.cell_pos(0, 0);
        ui.click_at(a1);
        ui.menu("Insert", "PivotTable…");
        {
            let p = ui.h.state_mut().pivot.as_mut().unwrap();
            p.set_area(0, Area::Rows);
            p.set_value(2, true);
        }
        ui.h.run_steps(2);
        ui.h.get_by_label("Create").click();
        common::wait::until(&mut ui.h, "the pivot on a new sheet", |a: &VastgridApp| {
            a.host().is_some_and(|h| h.active_sheet() == sheet)
        });
        common::wait::settle(&mut ui.h);
        if sheet == 2 {
            ui.h.get_by_label("Close").click();
            ui.h.run_steps(2);
        }
    }
    let host = ui.h.state_mut().host_mut().unwrap();
    host.sheet_op(vg_app::host::SheetOp::Delete(2)).unwrap();
    {
        let p = ui.h.state_mut().pivot.as_mut().unwrap();
        p.set_area(1, Area::Rows);
    }
    ui.h.run_steps(2);
    let rows = |ui: &Ui| {
        let h = ui.h.state().host().unwrap();
        (3..40)
            .take_while(|&row| h.pivot_at(CellRef { row, col: 0 }).is_some())
            .count()
    };
    let before = rows(&ui);
    ui.h.get_by_label("Apply").click();
    common::wait::settle(&mut ui.h);
    ui.h.run_steps(4);
    let p = ui.h.state().pivot.as_ref().unwrap();
    assert!(p.error.is_none(), "{:?}", p.error);
    assert!(rows(&ui) > before, "the second field shows");
}
