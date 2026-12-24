//! Parser + printer + shifter + evaluator must never panic on arbitrary input, and printing a
//! parsed formula must re-parse to the same tree.
#![no_main]
use libfuzzer_sys::fuzz_target;
use vg_core::{CellRef, MemTable, SheetId, Value};
use vg_formula::{eval_with, parse, print, print_with_at, shift_formula, EvalEnv, ParseCtx};

struct P(MemTable);

impl vg_core::CellProvider for P {
    fn value(&self, _s: SheetId, at: CellRef) -> Value {
        let mut out = Value::Empty;
        let _ = vg_core::TableSource::read(
            &self.0,
            at.row..at.row + 1,
            at.col..at.col + 1,
            &mut |_, c| {
                out = c[0].to_value();
            },
        );
        out
    }
    fn scan(
        &self,
        s: SheetId,
        r: vg_core::CellRange,
        _c: &vg_core::Cancel,
        f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> vg_core::Result<()> {
        for row in r.r0..=r.r1.min(19) {
            for col in r.c0..=r.c1.min(5) {
                let v = self.value(s, CellRef { row, col });
                if !matches!(v, Value::Empty) && !f(CellRef { row, col }, &v) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
    fn used_range(&self, _s: SheetId) -> vg_core::CellRange {
        vg_core::CellRange {
            r0: 0,
            c0: 0,
            r1: 19,
            c1: 5,
        }
    }
    fn sheet_id(&self, n: &str) -> Option<SheetId> {
        n.eq_ignore_ascii_case("Sheet1").then_some(SheetId(0))
    }
    fn date_system(&self) -> vg_core::DateSystem {
        vg_core::DateSystem::Y1900
    }
}

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    let ctx = ParseCtx {
        sheet: SheetId(0),
        sheet_names: Vec::new(),
    };
    if let Ok(e) = parse(s, &ctx) {
        let printed = print(&e);
        let again = parse(&printed, &ctx).expect("printed formula must parse");
        assert_eq!(print(&again), printed);
        // The user's spelling (`@x` for `SINGLE(x)`) must mean the same formula.
        let at = print_with_at(&e);
        let again = parse(&at, &ctx).expect("formula printed with @ must parse");
        assert_eq!(print(&again), printed, "{at:?}");
    }
    let _ = shift_formula(s, 7, -3);
    let reg = vg_fn::default_registry();
    let p = P(MemTable::synthetic(20, 6));
    let env = EvalEnv {
        sheet: SheetId(0),
        at: CellRef { row: 3, col: 2 },
        now: Some(45000.0),
        rand: Some(0.5),
    };
    if let Value::Number(n) = eval_with(s, &p, &reg, &env) {
        assert!(n.is_finite());
    }
});
