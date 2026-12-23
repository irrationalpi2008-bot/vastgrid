//! External workbook references (`[1]Sheet1!A1`): parsing, printing, display names,
//! evaluation from the cached cells of the link, recalculation and structural edits.
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use vg_core::{
    parse_a1, Cancel, CellProvider, CellRange, CellRef, DateSystem, ErrorKind, ExternalBook,
    ExternalName, ExternalSheet, SheetId, Value,
};
use vg_formula::{
    adjust_refs, display_external, parse, print, resolve_external_books, shift_formula, ArrayMode,
    Axis, CalcOptions, Engine, Expr, ExtBook, ExtRef, ExtTarget, ParseCtx, RecalcStatus, RefEdit,
    RefKind, Unsupported,
};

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

fn at(a1: &str) -> CellRef {
    parse_a1(a1).unwrap()
}
fn n(x: f64) -> Value {
    Value::Number(x)
}
fn t(s: &str) -> Value {
    Value::Text(s.into())
}
fn ctx() -> ParseCtx {
    ParseCtx {
        sheet: S,
        sheet_names: vec!["Sheet1".into(), "Sheet2".into()],
    }
}
fn rt(s: &str) -> String {
    print(&parse(s, &ctx()).unwrap_or_else(|e| panic!("{s}: {e}")))
}
fn ax(idx: u64, abs: bool) -> Axis {
    Axis { idx, abs }
}

fn book(target: &str) -> ExternalBook {
    let cell = |a1: &str, v: Value| {
        let c = at(a1);
        (c.row, c.col, v)
    };
    ExternalBook {
        target: target.into(),
        sheets: vec![
            ExternalSheet {
                name: "Sheet1".into(),
                cells: vec![
                    cell("A1", n(10.0)),
                    cell("A2", n(20.0)),
                    cell("B1", t("x")),
                    cell("B2", n(5.0)),
                ],
            },
            ExternalSheet {
                name: "My Sheet".into(),
                cells: vec![cell("A1", n(7.0))],
            },
        ],
        names: vec![
            ExternalName {
                name: "Rate".into(),
                sheet: None,
                refers_to: "Sheet1!$A$1".into(),
            },
            ExternalName {
                name: "Tax".into(),
                sheet: None,
                refers_to: "0.25".into(),
            },
        ],
    }
}

fn eng(books: &[ExternalBook]) -> Engine {
    let mut e = Engine::new(Arc::new(vg_fn::default_registry()), CalcOptions::default());
    e.set_dynamic_arrays(true);
    e.set_externals(books);
    e
}
fn recalc(e: &mut Engine, p: &Prov) {
    assert_eq!(
        e.recalc(p, Duration::from_secs(10), &Cancel::new()),
        RecalcStatus::Done
    );
}
fn eval(e: &mut Engine, p: &Prov, a1: &str, src: &str) -> Value {
    e.set_formula(S, at(a1), src).unwrap();
    recalc(e, p);
    e.value(S, at(a1)).unwrap()
}

#[test]
fn parses_into_a_dedicated_node() {
    let Expr::External(x) = parse("[1]Sheet1!A1", &ctx()).unwrap() else {
        panic!("not external")
    };
    assert_eq!(
        *x,
        ExtRef {
            book: ExtBook::Index(1),
            sheet: Some("Sheet1".into()),
            sheet_end: None,
            target: ExtTarget::Ref(RefKind::Cell {
                row: ax(0, false),
                col: ax(0, false)
            }),
        }
    );
    let Expr::External(x) = parse("'[12]My Sheet'!$B$2:C3", &ctx()).unwrap() else {
        panic!("not external")
    };
    assert_eq!(x.book, ExtBook::Index(12));
    assert_eq!(x.sheet.as_deref(), Some("My Sheet"));
    assert!(matches!(x.target, ExtTarget::Ref(RefKind::Range { .. })));
    let Expr::External(x) = parse("[2]!Rate", &ctx()).unwrap() else {
        panic!("not external")
    };
    assert_eq!((x.sheet, x.target), (None, ExtTarget::Name("Rate".into())));
}

#[test]
fn print_round_trips() {
    for s in [
        "[1]Sheet1!A1",
        "[1]Sheet1!$A$1:B2",
        "[1]Sheet1!A:C",
        "[1]Sheet1!2:4",
        "'[1]My Sheet'!A1",
        "[1]!Rate",
        "[3]Sheet1!Local",
        "[1]Sheet1!A1*2+SUM([1]Sheet1!A1:B2)",
        "[Book2.xlsx]Sheet1!A1",
        "'[My Book.xlsx]Sheet1'!A1",
        "'C:\\data\\[Book2.xlsx]Sheet1'!A1",
        "'C:\\my data\\[Book2.xlsx]My Sheet'!A1:B2",
    ] {
        assert_eq!(rt(s), s, "{s}");
    }
    // Quotes are added only when needed, and the spelling of a prefix is normalised.
    assert_eq!(rt("'[1]Sheet1'!A1"), "[1]Sheet1!A1");
}

#[test]
fn does_not_disturb_structured_references() {
    for s in [
        "Table1[Col]",
        "[@Col]",
        "Table1[[#This Row],[Col]]",
        "SUM(Table1[a])",
    ] {
        assert!(
            !matches!(parse(s, &ctx()), Ok(Expr::External(_))),
            "{s} is not external"
        );
        assert_eq!(rt(s), s);
    }
    assert!(parse("[1]", &ctx()).is_ok_and(|e| !matches!(e, Expr::External(_))));
    assert!(parse("[1]Sheet1!", &ctx()).is_err());
    assert!(parse("[1]!", &ctx()).is_err());
}

#[test]
fn copy_and_fill_move_relative_parts() {
    assert_eq!(
        shift_formula("[1]Sheet1!A1+[1]Sheet1!$A$1", 1, 1).unwrap(),
        "[1]Sheet1!B2+[1]Sheet1!$A$1"
    );
    assert_eq!(
        shift_formula("'[1]My Sheet'!A1:B2", 2, 0).unwrap(),
        "'[1]My Sheet'!A3:B4"
    );
    assert_eq!(
        shift_formula("[1]Sheet1!A1", -1, 0).unwrap(),
        "[1]Sheet1!#REF!"
    );
}

#[test]
fn structural_edits_leave_external_references_alone() {
    let ctx = ctx();
    let f = "[1]Sheet1!A5+Sheet1!A5+[1]Sheet1!B1:B9";
    for edit in [
        RefEdit::InsertRows { at: 0, n: 3 },
        RefEdit::DeleteRows { at: 0, n: 7 },
        RefEdit::InsertCols { at: 0, n: 2 },
        RefEdit::DeleteCols { at: 0, n: 1 },
    ] {
        let out = adjust_refs(f, &ctx, S, &edit).unwrap().unwrap();
        assert!(out.starts_with("[1]Sheet1!A5+"), "{edit:?}: {out}");
        assert!(out.ends_with("+[1]Sheet1!B1:B9"), "{edit:?}: {out}");
        assert!(
            !out.contains("+Sheet1!A5+"),
            "the local reference moved: {out}"
        );
    }
    // Only external references: nothing to rewrite.
    assert_eq!(
        adjust_refs(
            "[1]Sheet1!A5",
            &ctx,
            S,
            &RefEdit::InsertRows { at: 0, n: 3 }
        )
        .unwrap(),
        None
    );
    assert_eq!(
        adjust_refs(
            "[1]Sheet1!A5",
            &ctx,
            S,
            &RefEdit::Move {
                from: CellRange {
                    r0: 0,
                    c0: 0,
                    r1: 9,
                    c1: 9
                },
                to: at("D4")
            }
        )
        .unwrap(),
        None
    );
}

#[test]
fn display_and_typed_names() {
    let books = [book("file:///C:\\data\\Book2.xlsx"), book("Other.xlsx")];
    assert_eq!(
        display_external("[1]Sheet1!A1*2", &books),
        "'C:\\data\\[Book2.xlsx]Sheet1'!A1*2"
    );
    assert_eq!(
        display_external("SUM('[2]My Sheet'!A1, [2]!Rate)+Sheet1!A1", &books),
        "SUM('[Other.xlsx]My Sheet'!A1, [Other.xlsx]!Rate)+Sheet1!A1"
    );
    // A link the workbook does not have is left as it is.
    assert_eq!(display_external("[9]Sheet1!A1", &books), "[9]Sheet1!A1");
    assert_eq!(display_external("1+2", &books), "1+2");
    for f in [
        "[1]Sheet1!A1*2",
        "SUM('[2]My Sheet'!A1, [2]!Rate)+Sheet1!A1",
        "1+[2]Sheet1!B1:B2",
    ] {
        assert_eq!(
            resolve_external_books(&display_external(f, &books), &books).unwrap(),
            f
        );
    }
    // Typed by file name, with or without the folder, any case.
    assert_eq!(
        resolve_external_books("[book2.XLSX]Sheet1!A1", &books).unwrap(),
        "[1]Sheet1!A1"
    );
    assert_eq!(
        resolve_external_books("'c:\\DATA\\[Book2.xlsx]Sheet1'!A1", &books).unwrap(),
        "[1]Sheet1!A1"
    );
    // Typing never creates a link.
    assert!(resolve_external_books("[Nope.xlsx]Sheet1!A1", &books).is_err());
    assert!(resolve_external_books("'D:\\x\\[Book2.xlsx]Sheet1'!A1", &books).is_err());
}

#[test]
fn evaluates_from_the_cache() {
    let p = Prov::default();
    let mut e = eng(&[book("Book2.xlsx")]);
    assert_eq!(eval(&mut e, &p, "A1", "[1]Sheet1!A1*2"), n(20.0));
    assert_eq!(eval(&mut e, &p, "A2", "[1]Sheet1!B1&\"!\""), t("x!"));
    assert_eq!(eval(&mut e, &p, "A3", "SUM([1]Sheet1!A1:B2)"), n(35.0));
    assert_eq!(eval(&mut e, &p, "A4", "ROWS([1]Sheet1!A1:C5)"), n(5.0));
    assert_eq!(eval(&mut e, &p, "A5", "'[1]My Sheet'!A1+1"), n(8.0));
    assert_eq!(eval(&mut e, &p, "A6", "[1]!Rate+[1]!Tax"), n(10.25));
    assert_eq!(eval(&mut e, &p, "A7", "SUM([1]Sheet1!A:A)"), n(30.0));
    // A cell the cache does not hold is empty.
    assert_eq!(eval(&mut e, &p, "A8", "[1]Sheet1!Z99+1"), n(1.0));
    // Unknown book, sheet or name.
    for f in [
        "[2]Sheet1!A1",
        "[1]Nope!A1",
        "[1]!Nope",
        "[Book2.xlsx]Sheet1!A1",
    ] {
        assert_eq!(
            eval(&mut e, &p, "B1", f),
            Value::Error(ErrorKind::Ref),
            "{f}"
        );
    }
    // Mixed with local cells.
    p.set("C1", n(3.0));
    assert_eq!(eval(&mut e, &p, "B2", "C1+[1]Sheet1!A2"), n(23.0));
}

#[test]
fn recalculates_when_the_cache_changes() {
    let p = Prov::default();
    let mut e = eng(&[book("Book2.xlsx")]);
    assert_eq!(eval(&mut e, &p, "A1", "[1]Sheet1!A1*2"), n(20.0));
    let mut b = book("Book2.xlsx");
    b.sheets[0].cells[0].2 = n(50.0);
    e.set_externals(&[b]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(100.0)));
    // The link going away turns the reader into #REF!.
    e.set_externals(&[]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(Value::Error(ErrorKind::Ref)));
}

#[test]
fn local_edits_do_not_touch_external_readers_and_vice_versa() {
    let p = Prov::default();
    p.set("C1", n(1.0));
    let mut e = eng(&[book("Book2.xlsx")]);
    assert_eq!(eval(&mut e, &p, "A1", "C1+[1]Sheet1!A1"), n(11.0));
    p.set("C1", n(5.0));
    e.mark_changed(S, at("C1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(15.0)));
}

#[test]
fn stored_formulas_and_unsupported() {
    let p = Prov::default();
    let mut e = eng(&[book("Book2.xlsx")]);
    assert_eq!(e.unsupported(&p, "[1]Sheet1!A1+1"), None);
    // A link the workbook does not have cannot be calculated: the cached value stays.
    assert_eq!(
        e.unsupported(&p, "[2]Sheet1!A1+1"),
        Some(Unsupported::Reference)
    );
    e.set_formula_stored(
        &p,
        S,
        at("A1"),
        "[1]Sheet1!A1+1",
        ArrayMode::Scalar,
        Some(n(11.0)),
    )
    .unwrap();
    assert_eq!(e.value(S, at("A1")), Some(n(11.0)));
    assert_eq!(
        e.formula_text(S, at("A1")).as_deref(),
        Some("[1]Sheet1!A1+1")
    );
}

#[test]
fn workbook_names_may_point_into_a_link() {
    let p = Prov::default();
    let mut e = eng(&[book("Book2.xlsx")]);
    let ext = vg_core::DefinedName {
        name: "Ext".into(),
        refers_to: "[1]Sheet1!$A$1:$A$2".into(),
        ..Default::default()
    };
    e.set_names(&[ext]);
    assert_eq!(e.unsupported(&p, "SUM(Ext)"), None);
    assert_eq!(eval(&mut e, &p, "A1", "SUM(Ext)*2"), n(60.0));
    // Without the link the name cannot be calculated.
    e.set_externals(&[]);
    assert_eq!(e.unsupported(&p, "SUM(Ext)"), Some(Unsupported::Reference));
}

#[test]
fn names_in_a_linked_file_display_the_way_excel_does_and_read_back() {
    let books = [book("file:///C:\\data\\Book2.xlsx"), book("Other.xlsx")];
    let shown = display_external("[1]!Rate*2+[2]!Rate", &books);
    assert_eq!(shown, "'C:\\data\\Book2.xlsx'!Rate*2+[Other.xlsx]!Rate");
    // The shown text parses, prints as it came, and resolves back to the stored form.
    assert_eq!(rt(&shown), shown);
    assert_eq!(
        resolve_external_books(&shown, &books).unwrap(),
        "[1]!Rate*2+[2]!Rate"
    );
    // A sheet-scoped name in the linked book.
    let shown = display_external("[1]Sheet1!Loc", &books);
    assert_eq!(rt(&shown), shown);
    assert_eq!(
        resolve_external_books(&shown, &books).unwrap(),
        "[1]Sheet1!Loc"
    );
}

#[test]
fn names_reached_through_a_defined_name_recalculate_when_the_cache_changes() {
    let p = Prov::default();
    let mut e = eng(&[book("Book2.xlsx")]);
    let ext = vg_core::DefinedName {
        name: "Ext".into(),
        refers_to: "[1]Sheet1!$A$1".into(),
        ..Default::default()
    };
    e.set_names(&[ext]);
    assert_eq!(eval(&mut e, &p, "A1", "Ext*2"), n(20.0));
    let mut b = book("Book2.xlsx");
    b.sheets[0].cells[0].2 = n(50.0);
    e.set_externals(&[b]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(100.0)));
}

#[test]
fn whole_column_reads_of_a_hostile_cache_are_bounded_and_reused() {
    let p = Prov::default();
    let mut b = book("Book2.xlsx");
    // One cell at the very last row of the sheet.
    b.sheets[0].cells.push((1_048_575, 0, n(1.0)));
    let mut e = eng(&[b]);
    let start = std::time::Instant::now();
    for i in 0..20 {
        let a1 = format!("C{}", i + 1);
        let v = eval(&mut e, &p, &a1, "SUM([1]Sheet1!A:D)");
        assert_eq!(v, Value::Error(ErrorKind::Ref), "refused, not computed");
    }
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    // A normal cache: read, reused, and as long as the cached cells reach.
    let mut e = eng(&[book("Book2.xlsx")]);
    for i in 0..20 {
        assert_eq!(
            eval(&mut e, &p, &format!("C{}", i + 1), "SUM([1]Sheet1!A:B)"),
            n(35.0)
        );
    }
    assert_eq!(eval(&mut e, &p, "D1", "SUM([1]Sheet1!A1:C3)"), n(35.0));
    assert_eq!(eval(&mut e, &p, "D2", "SUM([1]Sheet1!1:2)"), n(35.0));
}

#[test]
fn sheet_ranges_into_another_workbook_parse_and_round_trip() {
    for f in [
        "[1]Sheet1:Sheet3!A1",
        "[1]Sheet1:Sheet3!A1:B2",
        "'[1]Jan 2024:Mar 2024'!A1",
        "'[1]A:B'!X1",
        "SUM('[1]Sheet1:Sheet3'!A1:B2)",
        "'C:\\d\\[Book2.xlsx]Sheet1:Sheet3'!A1:B2",
        "[Book2.xlsx]Sheet1:Sheet3!A1",
    ] {
        let e = parse(f, &ctx()).unwrap_or_else(|m| panic!("{f}: {m:?}"));
        let Expr::External(x) = &e else {
            // Inside a call.
            assert!(!vg_formula::external_refs(&e).is_empty(), "{f}");
            continue;
        };
        assert!(x.sheet_end.is_some(), "{f}");
    }
    assert_eq!(rt("[1]Sheet1:Sheet3!$A$1:B2"), "[1]Sheet1:Sheet3!$A$1:B2");
    assert_eq!(rt("'[1]Jan 2024:Mar 2024'!A1"), "'[1]Jan 2024:Mar 2024'!A1");
    assert_eq!(rt("'[1]Jan 2024:Mar'!A1"), "'[1]Jan 2024:Mar'!A1");
    let Expr::External(x) = parse("'[1]Jan 2024:Mar 2024'!A1", &ctx()).unwrap() else {
        panic!("not external")
    };
    assert_eq!(x.sheet.as_deref(), Some("Jan 2024"));
    assert_eq!(x.sheet_end.as_deref(), Some("Mar 2024"));
    // A broken range of sheets is still a syntax error.
    for f in ["'[1]:B'!A1", "'[1]A:'!A1", "'[1]A:B:C'!A1"] {
        assert!(parse(f, &ctx()).is_err(), "{f}");
    }
    // A name given by file shows as the file; the 3D prefix keeps both sheets.
    let books = [book("Book2.xlsx")];
    assert_eq!(
        vg_formula::display_external("SUM('[1]Sheet1:My Sheet'!A1)", &books),
        "SUM('[Book2.xlsx]Sheet1:My Sheet'!A1)"
    );
    assert_eq!(
        vg_formula::resolve_external_books("SUM('[Book2.xlsx]Sheet1:My Sheet'!A1)", &books)
            .unwrap(),
        "SUM('[1]Sheet1:My Sheet'!A1)"
    );
}

#[test]
fn sheet_ranges_into_another_workbook_evaluate_from_the_cache() {
    let p = Prov::default();
    let mut e = eng(&[book("Book2.xlsx")]);
    // Sheet1: A1 = 10, A2 = 20, B1 = "x", B2 = 5; 'My Sheet'!A1 = 7.
    let mut ev = |a1: &str, f: &str| eval(&mut e, &p, a1, f);
    assert_eq!(ev("C1", "SUM('[1]Sheet1:My Sheet'!A1)"), n(17.0));
    // Either way round.
    assert_eq!(ev("C2", "SUM('[1]My Sheet:Sheet1'!A1)"), n(17.0));
    assert_eq!(ev("C3", "SUM('[1]Sheet1:My Sheet'!A1:B2)"), n(42.0));
    assert_eq!(ev("C4", "COUNT('[1]Sheet1:My Sheet'!A1:B2)"), n(4.0));
    assert_eq!(ev("C5", "MAX('[1]Sheet1:My Sheet'!A1:B2)"), n(20.0));
    // A one-sheet span is the sheet; text in a range is ignored as in any range.
    assert_eq!(ev("C6", "SUM('[1]Sheet1:Sheet1'!A1:B1)"), n(10.0));
    // Mixed with ordinary arguments.
    assert_eq!(ev("C7", "SUM('[1]Sheet1:My Sheet'!A1,1)"), n(18.0));
    // Unknown sheet or book, and functions that do not take 3D references.
    assert_eq!(
        ev("C8", "SUM('[1]Sheet1:Nope'!A1)"),
        Value::Error(ErrorKind::Ref)
    );
    assert_eq!(
        ev("C9", "SUM('[2]Sheet1:My Sheet'!A1)"),
        Value::Error(ErrorKind::Ref)
    );
    assert_eq!(
        ev("C10", "'[1]Sheet1:My Sheet'!A1+1"),
        Value::Error(ErrorKind::Value)
    );
    assert_eq!(
        ev("C11", "ROWS('[1]Sheet1:My Sheet'!A1:B2)"),
        Value::Error(ErrorKind::Value)
    );
}

#[test]
fn sheet_ranges_into_another_workbook_follow_a_refreshed_cache() {
    let p = Prov::default();
    let mut e = eng(&[book("Book2.xlsx")]);
    assert_eq!(
        eval(&mut e, &p, "C1", "SUM('[1]Sheet1:My Sheet'!A1)"),
        n(17.0)
    );
    let mut b = book("Book2.xlsx");
    b.sheets[1].cells = vec![(0, 0, n(100.0))];
    e.set_externals(&[b]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("C1")).unwrap(), n(110.0));
}

#[test]
fn sheet_ranges_into_another_workbook_are_supported_by_the_engine() {
    let p = Prov::default();
    let e = eng(&[book("Book2.xlsx")]);
    assert_eq!(e.unsupported(&p, "SUM('[1]Sheet1:My Sheet'!A1)"), None);
    // A book the file does not have is still unsupported.
    assert_eq!(
        e.unsupported(&p, "SUM('[3]Sheet1:My Sheet'!A1)"),
        Some(Unsupported::Reference)
    );
    // Local 3D references and external references around them are unaffected.
    for (f, three_d) in [
        ("Sheet1:Sheet2!A1", true),
        ("'Sheet1:Sheet2'!A1:B2", true),
        ("[1]Sheet1!A1", false),
        ("'[1]My Sheet'!A1:B2", false),
    ] {
        match parse(f, &ctx()).unwrap() {
            Expr::Ref(r) => assert_eq!(r.is_3d(), three_d, "{f}"),
            Expr::External(_) => assert!(!three_d, "{f}"),
            other => panic!("{f}: {other:?}"),
        }
    }
    assert_eq!(
        rt("SUM(Sheet1:Sheet2!A1)+[1]Sheet1!A1"),
        "SUM(Sheet1:Sheet2!A1)+[1]Sheet1!A1"
    );
}

#[test]
fn spoofing_characters_in_paths_are_refused_or_hidden() {
    for f in [
        "'C:\\d\\[Bo\u{202E}ok.xlsx]Sheet1'!A1",
        "'C:\\d\u{0007}\\[Book.xlsx]Sheet1'!A1",
        "'[Bo\u{2066}ok.xlsx]Sheet1'!A1",
        "'C:\\d\u{202E}\\Book.xlsx'!Rate",
    ] {
        assert!(parse(f, &ctx()).is_err(), "{f:?}");
    }
    // A link whose stored path has such characters is shown as `[n]`.
    let evil = [book("file:///C:\\da\u{202E}ta\\Boo\u{0001}k.xlsx")];
    assert_eq!(display_external("[1]Sheet1!A1", &evil), "[1]Sheet1!A1");
    // And typed text naming such a path is an error, not a lookup.
    assert!(resolve_external_books("'C:\\d\u{202E}\\[Book.xlsx]Sheet1'!A1", &evil).is_err());
}

#[test]
fn reference_questions_use_the_address_not_the_cache() {
    let p = Prov::default();
    let mut e = eng(&[book("Book2.xlsx")]);
    assert_eq!(
        eval(&mut e, &p, "A1", "ROWS([1]Sheet1!A:A)"),
        n(1_048_576.0)
    );
    assert_eq!(
        eval(&mut e, &p, "A2", "COLUMNS([1]Sheet1!1:1)"),
        n(16_384.0)
    );
    assert_eq!(eval(&mut e, &p, "A3", "ROWS([1]Sheet1!A2:B9)"), n(8.0));
    assert_eq!(eval(&mut e, &p, "A4", "COLUMNS([1]Sheet1!A1)"), n(1.0));
    assert_eq!(
        eval(&mut e, &p, "A5", "ISREF([1]Sheet1!A1)"),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&mut e, &p, "A6", "ISREF([1]Nope!A1)"),
        Value::Bool(false)
    );
    assert_eq!(
        eval(&mut e, &p, "A7", "ROWS([1]Nope!A1)"),
        Value::Error(ErrorKind::Ref)
    );
    // An unknown sheet never falls back to a workbook-level name of the same name.
    assert_eq!(
        eval(&mut e, &p, "A8", "[1]Nope!Rate"),
        Value::Error(ErrorKind::Ref)
    );
    assert_eq!(eval(&mut e, &p, "A9", "[1]!Rate"), n(10.0));
}

#[test]
fn local_sheets_named_like_files_stay_local_sheets() {
    let ctx = ParseCtx {
        sheet: S,
        sheet_names: vec![
            "data.xlsx".into(),
            "Jan.csv".into(),
            "Mar.csv".into(),
            "a.xls".into(),
        ],
    };
    for f in [
        "'data.xlsx'!A1",
        "data.xlsx!A1",
        "'Jan.csv:Mar.csv'!A1",
        "Jan.csv:Mar.csv!A1:B2",
        "SUM('data.xlsx'!A1:B2)+a.xls!C3",
    ] {
        let e = parse(f, &ctx).unwrap_or_else(|e| panic!("{f}: {e}"));
        assert!(!format!("{e:?}").contains("External"), "{f}: {e:?}");
    }
    // A path with a folder is a file, however the name ends.
    assert!(matches!(
        parse("'C:\\d\\Book2.xlsx'!Rate", &ctx).unwrap(),
        Expr::External(_)
    ));
    // The name of a relative link is shown with brackets, which no sheet name can contain.
    let books = [book("Other.xlsx")];
    let shown = display_external("[1]!Rate", &books);
    assert_eq!(shown, "[Other.xlsx]!Rate");
    assert_eq!(resolve_external_books(&shown, &books).unwrap(), "[1]!Rate");
}

#[test]
fn whole_axis_reads_of_a_big_cache_do_not_rescan_it_per_evaluation() {
    let p = Prov::default();
    let mut b = book("Book2.xlsx");
    b.sheets[0].cells = (0..250_000u64)
        .flat_map(|r| [(r, 0u32, n(1.0)), (r, 1u32, n(2.0))])
        .collect();
    let mut e = eng(&[b]);
    let start = std::time::Instant::now();
    for i in 0..100 {
        let a1 = format!("C{}", i + 1);
        e.set_formula(S, at(&a1), "ROWS([1]Sheet1!A:B)+COUNT([1]Sheet1!A:B)")
            .unwrap();
    }
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("C1")), Some(n(1_048_576.0 + 500_000.0)));
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}",
        start.elapsed()
    );
    // Rows too.
    assert_eq!(eval(&mut e, &p, "D1", "SUM([1]Sheet1!1:3)"), n(9.0));
}

#[test]
fn stacking_functions_take_every_sheet_of_an_external_3d_reference() {
    let p = Prov::default();
    let mut e = eng(&[book("Book2.xlsx")]);
    // Sheet1!A1 = 10 and 'My Sheet'!A1 = 7: two rows, as for a local 3D reference.
    assert_eq!(
        eval(&mut e, &p, "C1", "ROWS(VSTACK('[1]Sheet1:My Sheet'!A1))"),
        n(2.0)
    );
    assert_eq!(
        eval(&mut e, &p, "C2", "SUM(VSTACK('[1]Sheet1:My Sheet'!A1))"),
        n(17.0)
    );
    assert_eq!(
        eval(&mut e, &p, "C3", "COLUMNS(HSTACK('[1]Sheet1:My Sheet'!A1))"),
        n(2.0)
    );
}

#[test]
fn a_spilling_vstack_of_an_external_3d_reference_stacks_every_sheet() {
    let p = Prov::default();
    let mut e = eng(&[book("Book2.xlsx")]);
    assert_eq!(
        eval(&mut e, &p, "E1", "VSTACK('[1]Sheet1:My Sheet'!A1)"),
        n(10.0)
    );
    assert_eq!(e.value(S, at("E2")).unwrap(), n(7.0));
    assert_eq!(
        eval(&mut e, &p, "G1", "HSTACK('[1]Sheet1:My Sheet'!A1:A2)"),
        n(10.0)
    );
    assert_eq!(e.value(S, at("H1")).unwrap(), n(7.0));
}
