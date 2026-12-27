//! Contracts between the formula engine (vg-formula), the function library (vg-fn) and the
//! document layer (vg-doc).
use crate::addr::{CellRange, CellRef, SheetId, SheetRange};
use crate::error::Result;
use crate::job::Cancel;
use crate::value::Value;
use std::collections::HashMap;
use vg_datetime::DateSystem;

/// en-US only in v1; the struct exists so a locale hook can be added without API breaks.
#[derive(Debug)]
pub struct Locale {
    pub decimal: char,
    pub thousands: char,
    pub list_sep: char,
    pub currency: &'static str,
    pub months: [&'static str; 12],
    /// Index 0 = Sunday.
    pub days: [&'static str; 7],
}

static EN_US: Locale = Locale {
    decimal: '.',
    thousands: ',',
    list_sep: ',',
    currency: "$",
    months: [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ],
    days: [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ],
};

impl Locale {
    pub fn en_us() -> &'static Locale {
        &EN_US
    }
}

/// Cell values as seen by formulas: source cells + edit overlay (+ cached formula results).
/// Implemented by vg-doc; tests use MemTable-backed mocks.
pub trait CellProvider: Send + Sync {
    fn value(&self, sheet: SheetId, at: CellRef) -> Value;
    /// Visits NON-EMPTY cells of `range` in row-major order; stop early when `f` returns false.
    /// Implementations may use parallel typed column scans internally. Whole-column ranges are
    /// clamped to `used_range` by the caller.
    fn scan(
        &self,
        sheet: SheetId,
        range: CellRange,
        cancel: &Cancel,
        f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> Result<()>;
    /// Bounding box of non-empty data (rows may be an estimate while a CSV is indexing).
    fn used_range(&self, sheet: SheetId) -> CellRange;
    fn sheet_id(&self, name: &str) -> Option<SheetId>;
    /// The sheets from `a` to `b` (either way round), both included, first to last in tab
    /// order: what a 3D reference covers. Providers whose tab order is not `SheetId` order
    /// override this.
    fn sheets_between(&self, a: SheetId, b: SheetId) -> Vec<SheetId> {
        (a.0.min(b.0)..=a.0.max(b.0)).map(SheetId).collect()
    }
    fn date_system(&self) -> DateSystem;
}

/// Evaluation context handed to worksheet functions. Implemented by vg-formula's evaluator.
pub trait EvalCtx {
    fn now_serial(&self) -> f64;
    fn date_system(&self) -> DateSystem;
    fn locale(&self) -> &Locale;
    /// Sheet and cell currently being evaluated (ROW(), COLUMN() without args).
    fn current(&self) -> (SheetId, CellRef);
    fn value(&self, sheet: SheetId, at: CellRef) -> Value;
    /// Non-empty cells of a range, row-major; return false from `f` to stop.
    fn scan(&self, range: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool);
    fn used_range(&self, sheet: SheetId) -> CellRange;
    fn rand(&self) -> f64;
    fn cancelled(&self) -> bool;
    /// Formula stored in a cell, without the leading `=` (ISFORMULA, FORMULATEXT); `None` when
    /// the cell holds no formula. Contexts that do not track formulas keep this default.
    fn formula_text(&self, _sheet: SheetId, _at: CellRef) -> Option<String> {
        None
    }
}

/// A function argument after evaluation. Reference expressions arrive as `Ref` (so ROW, COLUMN,
/// ISREF, INDEX, OFFSET and aggregates can see addresses); everything else as `Val`.
#[derive(Clone, Debug)]
pub enum Arg {
    Val(Value),
    Ref(SheetRange),
    /// Omitted argument, e.g. IF(A1,,2).
    Missing,
}

pub struct CallCtx<'a> {
    pub ctx: &'a dyn EvalCtx,
}

pub type FnImpl = fn(&CallCtx<'_>, &[Arg]) -> Value;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FnFlags(pub u8);
impl FnFlags {
    pub const NONE: FnFlags = FnFlags(0);
    /// Re-evaluated on every recalc (NOW, TODAY, RAND, RANDBETWEEN, OFFSET, INDIRECT).
    pub const VOLATILE: FnFlags = FnFlags(1);
    /// May return Value::Array.
    pub const ARRAY_NATIVE: FnFlags = FnFlags(2);
    pub fn contains(self, o: FnFlags) -> bool {
        self.0 & o.0 == o.0
    }
}

#[derive(Copy, Clone)]
pub struct FnSpec {
    /// Canonical upper-case name, e.g. "XLOOKUP".
    pub name: &'static str,
    pub min_args: u8,
    /// 255 = variadic.
    pub max_args: u8,
    pub flags: FnFlags,
    /// Name as stored in XLSX files when it differs ("_xlfn.XLOOKUP"); None = same as `name`.
    pub file_name: Option<&'static str>,
    pub imp: FnImpl,
}

/// Special forms (IF, IFS, IFERROR, IFNA, CHOOSE, SWITCH: lazy evaluation) are implemented inside
/// vg-formula's evaluator because they need lazy arguments; vg-fn must not register those names.
#[derive(Default)]
pub struct Registry {
    map: HashMap<&'static str, FnSpec>,
}

impl Registry {
    pub fn register(&mut self, spec: FnSpec) {
        self.map.insert(spec.name, spec);
    }
    /// `upper_name` must already be upper-case.
    pub fn get(&self, upper_name: &str) -> Option<&FnSpec> {
        self.map.get(upper_name)
    }
    pub fn iter(&self) -> impl Iterator<Item = &FnSpec> {
        self.map.values()
    }
}
