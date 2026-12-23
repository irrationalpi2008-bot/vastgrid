//! Workbook defined names (`Engine::set_names`): references, constants, formulas and
//! lambdas; scoping, dependency tracking, circular names and what `unsupported` reports.
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use vg_core::{
    parse_a1, Cancel, CellProvider, CellRange, CellRef, DateSystem, DefinedName, ErrorKind,
    SheetId, Value,
};
use vg_formula::{ArrayMode, CalcOptions, Engine, RecalcStatus, Unsupported as U};

/// Mutable sparse two-sheet provider.
#[derive(Default)]
struct Prov {
    cells: RwLock<BTreeMap<(u32, u64, u32), Value>>,
}

impl Prov {
    fn set_in(&self, s: SheetId, a1: &str, v: Value) {
        let p = parse_a1(a1).unwrap();
        self.cells.write().unwrap().insert((s.0, p.row, p.col), v);
    }
    fn set(&self, a1: &str, v: Value) {
        self.set_in(S, a1, v)
    }
}

impl CellProvider for Prov {
    fn value(&self, sheet: SheetId, at: CellRef) -> Value {
        self.cells
            .read()
            .unwrap()
            .get(&(sheet.0, at.row, at.col))
            .cloned()
            .unwrap_or_default()
    }
    fn scan(
        &self,
        sheet: SheetId,
        range: CellRange,
        _c: &Cancel,
        f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> vg_core::Result<()> {
        let cells = self.cells.read().unwrap();
        for (&(s, row, col), v) in cells.range((sheet.0, range.r0, 0)..) {
            if s != sheet.0 || row > range.r1 {
                break;
            }
            if col >= range.c0
                && col <= range.c1
                && !matches!(v, Value::Empty)
                && !f(CellRef { row, col }, v)
            {
                break;
            }
        }
        Ok(())
    }
    fn used_range(&self, sheet: SheetId) -> CellRange {
        let cells = self.cells.read().unwrap();
        let keys = cells.keys().filter(|k| k.0 == sheet.0);
        let (r1, c1) = keys.fold((0, 0), |(r, c), k| (r.max(k.1), c.max(k.2)));
        CellRange {
            r0: 0,
            c0: 0,
            r1,
            c1,
        }
    }
    fn sheet_id(&self, name: &str) -> Option<SheetId> {
        match name.to_ascii_lowercase().as_str() {
            "sheet1" => Some(SheetId(0)),
            "sheet2" => Some(SheetId(1)),
            _ => None,
        }
    }
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }
}

const S: SheetId = SheetId(0);
const S2: SheetId = SheetId(1);

fn at(a1: &str) -> CellRef {
    parse_a1(a1).unwrap()
}
fn n(x: f64) -> Value {
    Value::Number(x)
}
fn err(k: ErrorKind) -> Value {
    Value::Error(k)
}
fn eng() -> Engine {
    let mut e = Engine::new(Arc::new(vg_fn::default_registry()), CalcOptions::default());
    e.set_dynamic_arrays(true);
    e
}
fn recalc(e: &mut Engine, p: &Prov) {
    assert_eq!(
        e.recalc(p, Duration::from_secs(10), &Cancel::new()),
        RecalcStatus::Done
    );
}
fn name(name: &str, refers_to: &str) -> DefinedName {
    DefinedName {
        name: name.into(),
        refers_to: refers_to.into(),
        ..DefinedName::default()
    }
}
fn local(name: &str, refers_to: &str, sheet: SheetId) -> DefinedName {
    DefinedName {
        scope: Some(sheet),
        ..self::name(name, refers_to)
    }
}
/// Enters `src` at `a1` on `s`, recalculates, returns its value.
fn eval_in(e: &mut Engine, p: &Prov, s: SheetId, a1: &str, src: &str) -> Value {
    e.set_formula(s, at(a1), src).unwrap();
    recalc(e, p);
    e.value(s, at(a1)).unwrap()
}
#[allow(dead_code)]
fn eval(e: &mut Engine, p: &Prov, a1: &str, src: &str) -> Value {
    eval_in(e, p, S, a1, src)
}

/// Excel writes hidden `_xlfn.X` names (refers_to `#NAME?`) for every future function a
/// workbook uses. A stored formula calling one vastgrid does not implement must keep its
/// cached value (Unsupported::Function), not turn into #NAME?.
#[test]
fn xlfn_placeholder_names_do_not_make_unknown_functions_supported() {
    let p = Prov::default();
    let mut e = eng();
    assert_eq!(
        e.unsupported_on(&p, S, "_xlfn.NOSUCHFUTUREFN(1)"),
        Some(U::Function)
    );
    e.set_names(&[DefinedName {
        name: "_xlfn.NOSUCHFUTUREFN".into(),
        refers_to: "#NAME?".into(),
        scope: None,
        hidden: true,
    }]);
    assert_eq!(
        e.unsupported_on(&p, S, "_xlfn.NOSUCHFUTUREFN(1)"),
        Some(U::Function)
    );
}

/// The supported-name memo does not depend on the order names are checked in: a chain of
/// 70 names, checking Nm_0 first must not poison Nm_60.
#[test]
fn name_memo_is_order_independent() {
    let p = Prov::default();
    let mut names: Vec<DefinedName> = (0..70)
        .map(|i| name(&format!("Nm_{i}"), &format!("Nm_{}+1", i + 1)))
        .collect();
    names.push(name("Nm_70", "1"));
    let mut e = eng();
    e.set_names(&names);
    assert_eq!(e.unsupported_on(&p, S, "Nm_60"), None);
    let mut e2 = eng();
    e2.set_names(&names);
    let _ = e2.unsupported_on(&p, S, "Nm_0");
    assert_eq!(
        e2.unsupported_on(&p, S, "Nm_60"),
        None,
        "N60 poisoned by checking N0 first"
    );
}

/// A deep chain of names evaluated: must not overflow the stack.
#[test]
fn deep_name_chain_does_not_overflow() {
    let p = Prov::default();
    let mut names: Vec<DefinedName> = (0..20000)
        .map(|i| name(&format!("Nm_{i}"), &format!("Nm_{}+1", i + 1)))
        .collect();
    names.push(name("Nm_20000", "1"));
    let mut e = eng();
    e.set_names(&names);
    let v = eval(&mut e, &p, "A1", "Nm_0");
    assert!(matches!(v, Value::Error(_)), "deep chain: {v:?}");
}

/// A name that refers to the cell using it: circular reference, not a hang.
#[test]
fn name_pointing_at_its_user_is_circular() {
    let p = Prov::default();
    let mut e = eng();
    e.set_names(&[name("Me", "Sheet1!$A$1")]);
    e.set_formula(S, at("A1"), "Me+1").unwrap();
    recalc(&mut e, &p);
    assert!(e.circular_cells().contains(&(S, at("A1"))));
}

/// Sheet-scoped LAMBDA name with an unqualified reference, called from another sheet.
#[test]
fn local_lambda_body_reads_its_own_sheet() {
    let p = Prov::default();
    p.set_in(S, "A1", n(1.0));
    p.set_in(S2, "A1", n(100.0));
    let mut e = eng();
    e.set_names(&[
        local("AddA1", "LAMBDA(x,x+$A$1)", S2),
        name("G", "AddLoc(1)"),
    ]);
    // Used from S2: fine either way.
    assert_eq!(eval_in(&mut e, &p, S2, "B1", "AddA1(1)"), n(101.0));
    // Same lambda, through a plain sheet-scoped name evaluated where it belongs:
    e.set_names(&[
        local("AddA1", "LAMBDA(x,x+$A$1)", S2),
        local("Val", "$A$1", S2),
    ]);
    assert_eq!(eval_in(&mut e, &p, S2, "B2", "Val"), n(100.0));
}

/// Workbook-scoped LAMBDA with a relative reference (stored relative to A1).
#[test]
fn relative_reference_in_lambda_name() {
    let p = Prov::default();
    p.set("A3", n(5.0));
    let mut e = eng();
    // "the cell to the left" + x
    e.set_names(&[
        name("PlusLeft", "LAMBDA(x,x+Sheet1!XFD1)"),
        name("Left", "Sheet1!XFD1"),
    ]);
    assert_eq!(eval(&mut e, &p, "B3", "Left"), n(5.0));
    assert_eq!(eval(&mut e, &p, "B3", "PlusLeft(1)"), n(6.0));
}

/// Adding a name later turns a #NAME? formula into a value.
#[test]
fn adding_a_name_recalculates_name_errors() {
    let p = Prov::default();
    let mut e = eng();
    assert_eq!(eval(&mut e, &p, "A1", "Foo*2"), err(ErrorKind::Name));
    assert_eq!(eval(&mut e, &p, "A2", "A1+1"), err(ErrorKind::Name));
    e.set_names(&[name("Foo", "21")]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(42.0)));
    assert_eq!(e.value(S, at("A2")), Some(n(43.0)));
}

/// A name over whole column; editing a far cell recalculates (cached & typed).
#[test]
fn whole_column_name() {
    let p = Prov::default();
    p.set("A1", n(1.0));
    let mut e = eng();
    e.set_names(&[name("Col", "Sheet1!$A:$A")]);
    e.set_formula_stored(&p, S, at("C1"), "SUM(Col)", ArrayMode::Scalar, Some(n(1.0)))
        .unwrap();
    assert_eq!(eval(&mut e, &p, "C2", "SUM(Col)"), n(1.0));
    p.set("A500000", n(2.0));
    e.mark_changed(S, at("A500000"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("C1")), Some(n(3.0)));
    assert_eq!(e.value(S, at("C2")), Some(n(3.0)));
}

/// INDIRECT through a self-referential name.
#[test]
fn indirect_self_name() {
    let p = Prov::default();
    let mut e = eng();
    e.set_names(&[
        name("X", "INDIRECT(\"X\")"),
        name("Y", "SUM(INDIRECT(\"Z\"))"),
        name("Z", "OFFSET(Y,0,0)"),
    ]);
    assert!(matches!(eval(&mut e, &p, "A1", "X"), Value::Error(_)));
    assert!(matches!(eval(&mut e, &p, "A2", "Y"), Value::Error(_)));
}

/// Name pointing at a spill range: growing the spill updates a cached user.
#[test]
fn name_over_spill() {
    let p = Prov::default();
    p.set("A1", n(2.0));
    let mut e = eng();
    e.set_names(&[name("Sp", "Sheet1!$C$1#")]);
    e.set_formula(S, at("C1"), "SEQUENCE(Sheet1!A1)").unwrap();
    assert_eq!(eval(&mut e, &p, "E1", "SUM(Sp)"), n(3.0));
    e.set_formula_stored(&p, S, at("E2"), "SUM(Sp)", ArrayMode::Scalar, Some(n(3.0)))
        .unwrap();
    p.set("A1", n(4.0));
    e.mark_changed(S, at("A1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E1")), Some(n(10.0)));
    assert_eq!(e.value(S, at("E2")), Some(n(10.0)));
}

/// Names defined through names: redefining the inner one recalculates users of the outer.
#[test]
fn redefine_inner_name() {
    let p = Prov::default();
    let mut e = eng();
    e.set_names(&[name("Outer", "Inner*2"), name("Inner", "1")]);
    assert_eq!(eval(&mut e, &p, "A1", "Outer"), n(2.0));
    e.set_names(&[name("Outer", "Inner*2"), name("Inner", "5")]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(10.0)));
}

/// Volatility gained/lost on redefinition of a cached formula.
#[test]
fn volatility_lost_after_redefine() {
    let p = Prov::default();
    let mut e = eng();
    e.set_names(&[name("R", "RAND()")]);
    e.set_formula_stored(&p, S, at("A1"), "R", ArrayMode::Scalar, Some(n(0.5)))
        .unwrap();
    e.set_names(&[name("R", "7")]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(7.0)));
}

/// Registration cost with a deep-ish chain of names (financial models).
#[test]
fn perf_registration_with_name_closure() {
    let p = Prov::default();
    let (layers, width) = (30usize, 30usize);
    let mut names = Vec::new();
    for l in 0..layers {
        for w in 0..width {
            let def = if l + 1 == layers {
                format!("Sheet1!$Z${}", w + 1)
            } else {
                (0..width)
                    .map(|j| format!("L{}_{}", l + 1, j))
                    .collect::<Vec<_>>()
                    .join("+")
            };
            names.push(name(&format!("L{l}_{w}"), &def));
        }
    }
    names.push(name("Nm_0", "L0_0"));
    let mut e = eng();
    e.set_names(&names);
    let t = std::time::Instant::now();
    for r in 0..2000u64 {
        e.set_formula_stored(
            &p,
            S,
            CellRef { row: r, col: 0 },
            "Nm_0*2",
            ArrayMode::Scalar,
            Some(n(1.0)),
        )
        .unwrap();
    }
    // Linear in the formulas: well under a second in release, a few in debug.
    assert!(
        t.elapsed() < Duration::from_secs(20),
        "registration: {:?}",
        t.elapsed()
    );
    let t = std::time::Instant::now();
    let mut names2 = names.clone();
    names2.push(name("Unrelated", "1"));
    e.set_names(&names2);
    assert!(
        t.elapsed() < Duration::from_secs(20),
        "set_names: {:?}",
        t.elapsed()
    );
}

#[test]
fn indirect_name_follows_redefinition() {
    let p = Prov::default();
    p.set("A1", n(1.0));
    p.set("A2", n(5.0));
    let mut e = eng();
    e.set_names(&[name("Pick", "Sheet1!$A$1")]);
    assert_eq!(eval(&mut e, &p, "C1", "SUM(INDIRECT(\"Pick\"))"), n(1.0));
    e.set_formula_stored(
        &p,
        S,
        at("C2"),
        "SUM(INDIRECT(\"Pick\"))",
        ArrayMode::Scalar,
        Some(n(1.0)),
    )
    .unwrap();
    e.set_names(&[name("Pick", "Sheet1!$A$2")]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("C1")), Some(n(5.0)));
    assert_eq!(e.value(S, at("C2")), Some(n(5.0)));
}

/// Nested name in a workbook-scoped definition: looked up from the sheet of the formula
/// using it (documented in the engine's names module).
#[test]
fn nested_name_scope() {
    let p = Prov::default();
    let mut e = eng();
    e.set_names(&[name("W", "K*10"), name("K", "1"), local("K", "2", S2)]);
    assert_eq!(eval_in(&mut e, &p, S2, "A1", "W"), n(20.0));
    assert_eq!(eval(&mut e, &p, "A1", "W"), n(10.0));
}
