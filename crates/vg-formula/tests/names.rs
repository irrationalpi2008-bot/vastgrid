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
fn eval(e: &mut Engine, p: &Prov, a1: &str, src: &str) -> Value {
    eval_in(e, p, S, a1, src)
}

fn sales() -> (Engine, Prov) {
    let p = Prov::default();
    for (i, v) in [10.0, 20.0, 30.0].iter().enumerate() {
        p.set(&format!("A{}", i + 1), n(*v));
    }
    p.set("B1", n(100.0));
    p.set("C1", n(0.5));
    p.set_in(S2, "A1", n(7.0));
    let mut e = eng();
    e.set_names(&[
        name("Rate", "Sheet1!$C$1"),
        name("Sales", "=Sheet1!$A$1:$A$3"),
        name("Tax", "0.25"),
        name("Twice", "Sheet1!$B$1*2"),
        name("Other", "Sheet2!$A$1"),
        name("Words", "\"a\"&\"b\""),
    ]);
    (e, p)
}

#[test]
fn references_constants_and_formulas() {
    let (mut e, p) = sales();
    assert_eq!(eval(&mut e, &p, "E1", "B1*Rate"), n(50.0));
    assert_eq!(eval(&mut e, &p, "E2", "SUM(Sales)"), n(60.0));
    assert_eq!(eval(&mut e, &p, "E3", "ROWS(Sales)"), n(3.0));
    assert_eq!(eval(&mut e, &p, "E4", "B1*tax"), n(25.0));
    assert_eq!(eval(&mut e, &p, "E5", "TWICE+1"), n(201.0));
    assert_eq!(eval(&mut e, &p, "E6", "Other"), n(7.0));
    assert_eq!(eval(&mut e, &p, "E7", "Words"), Value::Text("ab".into()));
    assert_eq!(eval(&mut e, &p, "E8", "INDEX(Sales,2)"), n(20.0));
    assert_eq!(eval(&mut e, &p, "E9", "SUM(INDIRECT(\"Sales\"))"), n(60.0));
    // A range name in a scalar context intersects implicitly (row 2 of A1:A3).
    e.set_formula_dynamic(S, at("F2"), "Sales", false).unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("F2")), Some(n(20.0)));
    // ...and spills in a dynamic-array formula.
    assert_eq!(eval(&mut e, &p, "G1", "Sales*2"), n(20.0));
    assert_eq!(e.value(S, at("G3")), Some(n(60.0)));
    // From another sheet: the definition's sheet-qualified references still apply.
    assert_eq!(eval_in(&mut e, &p, S2, "B1", "SUM(Sales)+Other"), n(67.0));
}

#[test]
fn unknown_names_are_name_errors() {
    let (mut e, p) = sales();
    assert_eq!(eval(&mut e, &p, "E1", "B1*Nope"), err(ErrorKind::Name));
    assert_eq!(eval(&mut e, &p, "E2", "Nope(1)"), err(ErrorKind::Name));
    // Calling a name that is not a lambda.
    assert_eq!(eval(&mut e, &p, "E3", "Tax(1)"), err(ErrorKind::Value));
}

#[test]
fn sheet_scoped_names_shadow_workbook_names() {
    let (mut e, p) = sales();
    let mut names = vec![
        name("Rate", "Sheet1!$C$1"),
        local("rate", "0.25", S2),
        local("Mine", "$A$1", S2),
    ];
    e.set_names(&names);
    assert_eq!(eval(&mut e, &p, "E1", "Rate"), n(0.5));
    assert_eq!(eval_in(&mut e, &p, S2, "E1", "RATE"), n(0.25));
    // A local name's unqualified references are on its own sheet.
    assert_eq!(eval_in(&mut e, &p, S2, "E2", "Mine"), n(7.0));
    // ...and it is invisible from other sheets.
    assert_eq!(eval(&mut e, &p, "E2", "Mine"), err(ErrorKind::Name));
    // Workbook names with unqualified references read the formula's sheet.
    names.push(name("Here", "$A$1"));
    e.set_names(&names);
    assert_eq!(eval(&mut e, &p, "E3", "Here"), n(10.0));
    assert_eq!(eval_in(&mut e, &p, S2, "E3", "Here"), n(7.0));
}

#[test]
fn let_and_lambda_names_shadow_defined_names() {
    let (mut e, p) = sales();
    assert_eq!(eval(&mut e, &p, "E1", "LET(Rate,2,B1*Rate)"), n(200.0));
    assert_eq!(eval(&mut e, &p, "E2", "LAMBDA(tax,tax*2)(5)"), n(10.0));
    // A defined name does not see the LET names of the formula using it.
    e.set_names(&[name("UsesX", "x+1")]);
    assert_eq!(
        eval(&mut e, &p, "E3", "LET(x,1,UsesX)"),
        err(ErrorKind::Name)
    );
}

#[test]
fn lambda_names_can_be_called_and_recurse() {
    let (mut e, p) = sales();
    e.set_names(&[
        name("Double", "LAMBDA(x,x*2)"),
        name(
            "Fact",
            "_xlfn.LAMBDA(_xlpm.n,IF(_xlpm.n<2,1,_xlpm.n*Fact(_xlpm.n-1)))",
        ),
    ]);
    assert_eq!(eval(&mut e, &p, "E1", "Double(B1)"), n(200.0));
    assert_eq!(eval(&mut e, &p, "E2", "Fact(5)"), n(120.0));
    assert_eq!(eval(&mut e, &p, "E3", "MAP(A1:A3,Double)"), n(20.0));
    assert_eq!(e.value(S, at("E5")), Some(n(60.0)));
    // A lambda as a cell value.
    assert_eq!(eval(&mut e, &p, "E7", "Double"), err(ErrorKind::Calc));
    assert_eq!(e.unsupported_on(&p, S, "Double(2)+Fact(3)"), None);
}

#[test]
fn circular_names_do_not_loop() {
    let (mut e, p) = sales();
    e.set_names(&[
        name("A_", "B_+1"),
        name("B_", "A_+1"),
        name("Self", "Self"),
        name("Ok", "1"),
    ]);
    assert_eq!(eval(&mut e, &p, "E1", "A_"), err(ErrorKind::Name));
    assert_eq!(eval(&mut e, &p, "E2", "Self*2"), err(ErrorKind::Name));
    assert_eq!(eval(&mut e, &p, "E3", "IFERROR(Self,Ok)"), n(1.0));
    assert_eq!(e.unsupported_on(&p, S, "A_+1"), Some(U::DefinedName));
    assert_eq!(e.unsupported_on(&p, S, "B_"), Some(U::DefinedName));
    assert_eq!(e.unsupported_on(&p, S, "Ok+1"), None);
}

#[test]
fn editing_what_a_name_reads_recalculates_its_users() {
    let (mut e, p) = sales();
    assert_eq!(eval(&mut e, &p, "E1", "B1*Rate"), n(50.0));
    assert_eq!(eval(&mut e, &p, "E2", "SUM(Sales)"), n(60.0));
    assert_eq!(eval(&mut e, &p, "E3", "Twice"), n(200.0));
    assert_eq!(eval(&mut e, &p, "E4", "E3+1"), n(201.0));
    p.set("C1", n(0.1));
    e.mark_changed(S, at("C1"));
    p.set("A2", n(25.0));
    e.mark_changed(S, at("A2"));
    p.set("B1", n(1.0));
    e.mark_changed(S, at("B1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E1")), Some(n(0.1)));
    assert_eq!(e.value(S, at("E2")), Some(n(65.0)));
    assert_eq!(e.value(S, at("E3")), Some(n(2.0)));
    assert_eq!(e.value(S, at("E4")), Some(n(3.0)));
    // A formula cell a name points to.
    e.set_formula(S, at("C1"), "1/4").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E1")), Some(n(0.25)));
}

#[test]
fn redefining_names_recalculates_their_users() {
    let (mut e, p) = sales();
    assert_eq!(eval(&mut e, &p, "E1", "B1*Rate"), n(50.0));
    assert_eq!(eval(&mut e, &p, "E2", "B1*2"), n(200.0));
    e.drain_changed();
    e.set_names(&[name("Rate", "Sheet1!$A$1")]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E1")), Some(n(1000.0)));
    // The new target is a precedent now; the old one is not.
    p.set("A1", n(1.0));
    e.mark_changed(S, at("A1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E1")), Some(n(100.0)));
    // Removing the name: #NAME?.
    e.set_names(&[]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E1")), Some(err(ErrorKind::Name)));
    assert_eq!(e.value(S, at("E2")), Some(n(200.0)));
}

#[test]
fn relative_references_are_relative_to_the_cell_using_the_name() {
    let p = Prov::default();
    p.set("A1", n(1.0));
    p.set("A2", n(2.0));
    p.set("A3", n(3.0));
    let mut e = eng();
    // Stored relative to A1: "the cell to the left" used from B is A; "one row up" wraps.
    e.set_names(&[
        name("Left", "Sheet1!XFD1"),
        name("Above", "Sheet1!A1048576"),
        name("Mixed", "Sheet1!$A1"),
    ]);
    assert_eq!(eval(&mut e, &p, "B2", "Left"), n(2.0));
    assert_eq!(eval(&mut e, &p, "B3", "Left*10"), n(30.0));
    assert_eq!(eval(&mut e, &p, "A4", "Above"), n(3.0));
    assert_eq!(eval(&mut e, &p, "D3", "Mixed"), n(3.0));
    p.set("A3", n(5.0));
    e.mark_changed(S, at("A3"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("B3")), Some(n(50.0)));
    assert_eq!(e.value(S, at("A4")), Some(n(5.0)));
    assert_eq!(e.value(S, at("B2")), Some(n(2.0)));
}

#[test]
fn cached_formulas_using_names_track_the_names_references() {
    let (mut e, p) = sales();
    // Registered with (deliberately wrong) cached values: nothing is evaluated.
    for (a1, src) in [("E1", "B1*Rate"), ("E2", "SUM(Sales)"), ("E3", "Twice")] {
        e.set_formula_stored(&p, S, at(a1), src, ArrayMode::Scalar, Some(n(-1.0)))
            .unwrap();
    }
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E1")), Some(n(-1.0)));
    p.set("C1", n(2.0));
    e.mark_changed(S, at("C1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E1")), Some(n(200.0)));
    assert_eq!(e.value(S, at("E2")), Some(n(-1.0)));
    p.set("A3", n(0.0));
    e.mark_changed(S, at("A3"));
    p.set("B1", n(5.0));
    e.mark_changed(S, at("B1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E2")), Some(n(30.0)));
    assert_eq!(e.value(S, at("E3")), Some(n(10.0)));
}

#[test]
fn names_through_names_and_relative_cached_formulas() {
    let p = Prov::default();
    p.set("A5", n(4.0));
    p.set("C1", n(3.0));
    let mut e = eng();
    e.set_names(&[
        name("Base", "Sheet1!$C$1"),
        name("Scaled", "Base*10"),
        name("Left", "Sheet1!XFD1"),
    ]);
    e.set_formula_stored(
        &p,
        S,
        at("B5"),
        "Scaled+Left",
        ArrayMode::Scalar,
        Some(n(0.0)),
    )
    .unwrap();
    p.set("C1", n(1.0));
    e.mark_changed(S, at("C1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("B5")), Some(n(14.0)));
    p.set("A5", n(6.0));
    e.mark_changed(S, at("A5"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("B5")), Some(n(16.0)));
}

#[test]
fn volatile_names_make_their_users_volatile() {
    let p = Prov::default();
    p.set("A1", n(1.0));
    p.set("A2", n(2.0));
    let mut e = eng();
    e.set_names(&[name("Dyn", "OFFSET(Sheet1!$A$1,0,0,COUNT(Sheet1!$A:$A),1)")]);
    e.set_formula_stored(&p, S, at("C1"), "SUM(Dyn)", ArrayMode::Scalar, Some(n(3.0)))
        .unwrap();
    // A cell OFFSET reaches only through its computed height.
    p.set("A3", n(4.0));
    e.mark_changed(S, at("A3"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("C1")), Some(n(7.0)));
}

#[test]
fn formula_blocks_use_names() {
    let p = Prov::default();
    for r in 1..=4 {
        p.set(&format!("A{r}"), n(r as f64));
    }
    p.set("D1", n(10.0));
    let mut e = eng();
    e.set_names(&[name("K", "Sheet1!$D$1"), name("Left", "Sheet1!XFD1")]);
    let block = CellRange::new(at("B1"), at("B4"));
    e.set_formula_block(S, block, "A1*K").unwrap();
    e.set_formula_block(S, CellRange::new(at("C1"), at("C4")), "Left+K")
        .unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.ensure(&p, S, at("B3")), n(30.0));
    assert_eq!(e.ensure(&p, S, at("C4")), n(50.0));
    p.set("D1", n(2.0));
    e.mark_changed(S, at("D1"));
    recalc(&mut e, &p);
    assert_eq!(e.ensure(&p, S, at("B3")), n(6.0));
    assert_eq!(e.ensure(&p, S, at("C4")), n(10.0));
    e.set_names(&[name("K", "1"), name("Left", "Sheet1!XFD1")]);
    recalc(&mut e, &p);
    assert_eq!(e.ensure(&p, S, at("B4")), n(4.0));
}

#[test]
fn unsupported_follows_name_definitions() {
    let (mut e, p) = sales();
    e.set_names(&[
        name("Rate", "Sheet1!$C$1"),
        name("Web", "WEBSERVICE(\"x\")"),
        name("Ext", "[1]Sheet1!$A$1"),
        name("Gone", "Missing!$A$1"),
        name("Broken", "Sheet1!#REF!"),
        name("ViaWeb", "Web&\"\""),
        local("Loc", "1", S2),
    ]);
    let cases: &[(&str, Option<U>)] = &[
        ("B1*Rate", None),
        ("B1*rate+LET(x,1,x)", None),
        ("B1*Undefined", Some(U::DefinedName)),
        ("Web", Some(U::Function)),
        ("ViaWeb", Some(U::Function)),
        ("Ext+1", Some(U::Reference)),
        ("Gone+1", Some(U::Reference)),
        ("Broken+1", None),
        ("Loc", Some(U::DefinedName)),
    ];
    for (src, want) in cases {
        assert_eq!(e.unsupported_on(&p, S, src), *want, "{src}");
    }
    assert_eq!(e.unsupported_on(&p, S2, "Loc*2"), None);
    // A stored formula using a supported name is registered.
    assert_eq!(
        e.set_formula_stored(&p, S, at("E1"), "B1*Rate", ArrayMode::Scalar, Some(n(50.0))),
        Ok(())
    );
    assert_eq!(
        e.set_formula_stored(&p, S, at("E2"), "Web", ArrayMode::Scalar, Some(n(1.0))),
        Err(U::Function)
    );
    assert_eq!(eval(&mut e, &p, "E3", "Broken"), err(ErrorKind::Ref));
}
