//! What an XLSX save that splits a sheet into several worksheets cannot keep right.
//!
//! The writer puts rows `0..cap` of a split sheet on its first worksheet, the next `cap` rows
//! on the second, and so on, each (after the first) starting again at row 1 (or 2, under a
//! repeated header). Everything that holds a cell address of the sheet then points somewhere
//! else for the rows past the first worksheet: the sheet's own formulas, formulas of other
//! sheets, defined names, Excel tables, comments, conditional formats, validations and
//! hyperlinks. Remapping each into the part it falls in (splitting what crosses a boundary)
//! is not attempted; what cannot stay right is left out of the file and listed, or, for
//! formulas, reported.
use crate::shared::Sheet;
use rustc_hash::FxHashSet;
use std::sync::Arc;
use vg_core::{Cancel, DefinedName, ListObject, SheetId};
use vg_formula::{Expr, ParseCtx, RefKind};

/// A sheet the save splits.
pub(crate) struct SplitSheet {
    pub id: SheetId,
    pub name: String,
    /// Rows the sheet holds (data rows when it has a header row).
    pub rows: u64,
    /// Rows of the sheet one worksheet holds.
    pub cap: u64,
    /// Worksheets it is saved as.
    pub parts: u64,
}

/// The splits of a save and what they take along.
#[derive(Default)]
pub(crate) struct Plan {
    pub sheets: Vec<SplitSheet>,
    /// Defined names (indexes into the names given to [`plan`]) that refer to a split sheet
    /// past its first worksheet: they are not saved.
    pub dropped_names: Vec<usize>,
    /// Tables (indexes into the tables given to [`plan`]) that do not fit the first
    /// worksheet of their split sheet: the writer cannot save them.
    pub unfit_tables: Vec<usize>,
}

impl Plan {
    pub fn is_split(&self, id: SheetId) -> bool {
        self.sheets.iter().any(|s| s.id == id)
    }
}

/// Sheets whose `(id, name, rows, header)` need more worksheets than one at `limit` rows
/// per worksheet, with the names and tables that cannot be kept.
pub(crate) fn plan(
    sheets: &[(SheetId, String, u64, bool)],
    limit: u64,
    names: &[DefinedName],
    tables: &[ListObject],
    sheet_names: &[String],
) -> Plan {
    let mut p = Plan::default();
    for (id, name, rows, header) in sheets {
        let cap = limit - *header as u64;
        if *rows > cap {
            p.sheets.push(SplitSheet {
                id: *id,
                name: name.clone(),
                rows: *rows,
                cap,
                parts: rows.div_ceil(cap),
            });
        }
    }
    if p.sheets.is_empty() {
        return p;
    }
    for (i, d) in names.iter().enumerate() {
        let ctx = ParseCtx {
            sheet: d.scope.unwrap_or(SheetId(0)),
            sheet_names: sheet_names.to_vec(),
        };
        let src = d.refers_to.strip_prefix('=').unwrap_or(&d.refers_to);
        if let Ok(e) = vg_formula::parse(src, &ctx) {
            if p.sheets.iter().any(|s| reaches_past(&e, ctx.sheet, s)) {
                p.dropped_names.push(i);
            }
        }
    }
    for (i, t) in tables.iter().enumerate() {
        let past = p
            .sheets
            .iter()
            .any(|s| s.id == t.sheet && t.range.r1 >= s.cap);
        if past {
            p.unfit_tables.push(i);
        }
    }
    p
}

/// Whether `e`, a formula on sheet `own`, refers to rows of the split sheet `s` that its first
/// worksheet does not hold (whole columns reach all of them).
pub(crate) fn reaches_past(e: &Expr, own: SheetId, s: &SplitSheet) -> bool {
    let mut found = false;
    walk(e, &mut |x| {
        if let Expr::Ref(r) = x {
            let on_it = match &r.sheet {
                None => own == s.id,
                Some(n) => n.eq_ignore_ascii_case(&s.name),
            };
            if on_it && kind_past(&r.kind, s.cap) {
                found = true;
            }
        }
    });
    found
}

fn kind_past(k: &RefKind, cap: u64) -> bool {
    match k {
        RefKind::Cell { row, .. } => row.idx >= cap,
        RefKind::Range { r0, r1, .. } | RefKind::Rows { r0, r1 } => r0.idx.max(r1.idx) >= cap,
        RefKind::Cols { .. } => true,
    }
}

/// Calls `f` on `e` and every expression inside it.
fn walk(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    match e {
        Expr::Unary(_, x) | Expr::Percent(x) => walk(x, f),
        Expr::Binary(_, a, b) => {
            walk(a, f);
            walk(b, f);
        }
        Expr::Call { args, .. } => args.iter().for_each(|a| walk(a, f)),
        Expr::Array(rows) => rows.iter().flatten().for_each(|a| walk(a, f)),
        Expr::Invoke(c, args) => {
            walk(c, f);
            args.iter().for_each(|a| walk(a, f));
        }
        _ => {}
    }
}

/// Calls `f` with the text (without '=') of every formula of `sheet`: typed or filled in, or
/// stored in its source. `f` returns true to stop.
fn each_formula(sheet: &Arc<Sheet>, f: &mut dyn FnMut(&str) -> bool) {
    let data = sheet.data();
    for e in data.overlay.cells.values().filter(|e| e.formula) {
        if f(e.input.strip_prefix('=').unwrap_or(&e.input)) {
            return;
        }
    }
    if let Ok(st) = sheet.state.read() {
        for b in &st.blocks {
            if f(&b.anchor) {
                return;
            }
        }
    }
    let cancel = Cancel::new();
    let stop = cancel.clone();
    let _ = data.src.for_each_formula(&cancel, &mut |_, _, t| {
        if f(t) {
            stop.cancel();
        }
    });
}

/// The warnings for formulas of the sheets that are not split that depend on what the split
/// takes away (see [`Plan`]).
pub(crate) fn dependants(
    plan: &Plan,
    sheets: &[Arc<Sheet>],
    sheet_names: &[String],
    names: &[DefinedName],
    tables: &[ListObject],
) -> Vec<String> {
    let dropped_names: FxHashSet<String> = plan
        .dropped_names
        .iter()
        .map(|&i| names[i].name.to_uppercase())
        .collect();
    let dropped_tables: FxHashSet<String> = plan
        .unfit_tables
        .iter()
        .map(|&i| tables[i].name.to_uppercase())
        .collect();
    // Text that has to be in a formula that can matter: a cheap filter before parsing.
    let needles: Vec<String> = plan
        .sheets
        .iter()
        .map(|s| s.name.to_lowercase())
        .chain(dropped_names.iter().map(|n| n.to_lowercase()))
        .chain(dropped_tables.iter().map(|n| n.to_lowercase()))
        .collect();
    let mut out: Vec<String> = Vec::new();
    for sh in sheets {
        if plan.is_split(sh.id) {
            continue;
        }
        let own = sheet_names
            .get(sh.id.0 as usize)
            .cloned()
            .unwrap_or_default();
        let ctx = ParseCtx {
            sheet: sh.id,
            sheet_names: sheet_names.to_vec(),
        };
        let mut note = |what: String| {
            let line = format!("{own}: formulas {what}");
            if !out.contains(&line) {
                out.push(line);
            }
        };
        each_formula(sh, &mut |text| {
            let low = text.to_lowercase();
            if !needles.iter().any(|n| low.contains(n.as_str())) {
                return false;
            }
            let Ok(e) = vg_formula::parse(text, &ctx) else {
                return false;
            };
            for s in &plan.sheets {
                if reaches_past(&e, sh.id, s) {
                    note(format!(
                        "refer to rows of {} past its first worksheet; they will be wrong",
                        s.name
                    ));
                }
            }
            walk(&e, &mut |x| match x {
                Expr::Name(n) if dropped_names.contains(&n.to_uppercase()) => {
                    note(format!(
                        "use the name {n}, which is not saved; they will show #NAME?"
                    ));
                }
                Expr::Table(t) => {
                    if let Some(n) = t
                        .table
                        .as_ref()
                        .filter(|n| dropped_tables.contains(&n.to_uppercase()))
                    {
                        note(format!(
                            "read the table {n}, which is not saved; they are saved as their values"
                        ));
                    }
                }
                _ => {}
            });
            false
        });
    }
    out
}
