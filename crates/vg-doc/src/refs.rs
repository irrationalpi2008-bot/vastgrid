//! Thin call site for [`vg_formula::adjust_refs`]: Excel reference rewriting for structural edits
//! (insert/delete rows/columns) and cut-paste moves.
use vg_core::SheetId;
use vg_formula::{adjust_name_refs, adjust_refs, ParseCtx};

pub(crate) use vg_formula::RefEdit;

/// Where the formula lives and which sheet the edit happened on.
pub(crate) struct RefCtx<'a> {
    /// Sheet of the formula cell (references without a sheet prefix point here).
    pub formula_sheet: SheetId,
    /// Sheet the structural edit applies to.
    pub target_sheet: SheetId,
    /// All sheet names, indexed by `SheetId`.
    pub sheet_names: &'a [String],
}

/// Rewrites `src` (formula text WITHOUT the leading '=') for `edit`. Returns `Ok(None)` when no
/// reference changes, `Ok(Some(text))` otherwise. References that Excel invalidates become
/// `#REF!`.
pub(crate) fn adjust_formula(
    src: &str,
    ctx: &RefCtx<'_>,
    edit: &RefEdit,
) -> Result<Option<String>, String> {
    let pctx = ParseCtx {
        sheet: ctx.formula_sheet,
        sheet_names: ctx.sheet_names.to_vec(),
    };
    adjust_refs(src, &pctx, ctx.target_sheet, edit).map_err(|e| e.to_string())
}

/// [`adjust_formula`] for the definition of a defined name: only absolute (`$`) axes follow the
/// edit (see [`vg_formula::adjust_name_refs`]).
pub(crate) fn adjust_name_formula(
    src: &str,
    ctx: &RefCtx<'_>,
    edit: &RefEdit,
) -> Result<Option<String>, String> {
    let pctx = ParseCtx {
        sheet: ctx.formula_sheet,
        sheet_names: ctx.sheet_names.to_vec(),
    };
    adjust_name_refs(src, &pctx, ctx.target_sheet, edit).map_err(|e| e.to_string())
}
