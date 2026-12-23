//! 3D references (`Sheet1:Sheet3!A1`): parsing, printing, shifting, precedents, structural
//! adjustment and the unsupported-construct check.
use vg_core::{ErrorKind, SheetId};
use vg_formula::*;

const SHEETS: [&str; 4] = ["Sheet1", "Sheet2", "Sheet3", "Jan 2024"];

fn ctx(sheet: u32) -> ParseCtx {
    ParseCtx {
        sheet: SheetId(sheet),
        sheet_names: SHEETS.iter().map(|s| s.to_string()).collect(),
    }
}
fn p(s: &str) -> Expr {
    parse(s, &ctx(0)).unwrap_or_else(|e| panic!("{s}: {e}"))
}
fn rt(s: &str) -> String {
    print(&p(s))
}
fn ax(idx: u64) -> Axis {
    Axis { idx, abs: false }
}
fn r3(first: &str, last: &str, kind: RefKind) -> Expr {
    Expr::Ref(RefExpr {
        sheet: Some(first.into()),
        sheet_end: Some(last.into()),
        kind,
    })
}

#[test]
fn parses_unquoted_and_quoted_3d_references() {
    let a1 = RefKind::Cell {
        row: ax(0),
        col: ax(0),
    };
    assert_eq!(p("Sheet1:Sheet3!A1"), r3("Sheet1", "Sheet3", a1.clone()));
    assert_eq!(
        p("Sheet1:Sheet3!A1:B5"),
        r3(
            "Sheet1",
            "Sheet3",
            RefKind::Range {
                r0: ax(0),
                c0: ax(0),
                r1: ax(4),
                c1: ax(1)
            }
        )
    );
    assert_eq!(
        p("'Jan 2024:Mar 2024'!B2"),
        r3(
            "Jan 2024",
            "Mar 2024",
            RefKind::Cell {
                row: ax(1),
                col: ax(1)
            }
        )
    );
    assert_eq!(p("'it''s:b'!A1"), r3("it's", "b", a1.clone()));
    assert_eq!(
        p("Jan:Feb!A:C"),
        r3(
            "Jan",
            "Feb",
            RefKind::Cols {
                c0: ax(0),
                c1: ax(2)
            }
        )
    );
    assert_eq!(
        p("SUM(Sheet1:Sheet3!A1,2)"),
        Expr::Call {
            name: "SUM".into(),
            args: vec![r3("Sheet1", "Sheet3", a1), Expr::Num(2.0)]
        }
    );
    assert_eq!(p("Sheet1:Sheet3!#REF!"), Expr::Err(ErrorKind::Ref));
    match p("Sheet1:Sheet3!A1") {
        Expr::Ref(r) => assert!(r.is_3d()),
        e => panic!("{e:?}"),
    }
    match p("Sheet1!A1") {
        Expr::Ref(r) => assert!(!r.is_3d()),
        e => panic!("{e:?}"),
    }
}

#[test]
fn names_that_need_quotes_are_not_3d_prefixes() {
    // A cell reference before the colon: a range between a cell and a sheet-qualified cell.
    assert!(matches!(
        p("A1:Sheet2!B2"),
        Expr::Binary(BinOp::Range, _, _)
    ));
    assert_eq!(rt("A1:Sheet2!B2"), "A1:Sheet2!B2");
    // A spaced colon is the range operator.
    assert!(matches!(
        p("x :Sheet2!B2"),
        Expr::Binary(BinOp::Range, _, _)
    ));
    // A quoted prefix with an empty side or two colons is an error.
    // An external reference's quoted prefix is a 3D reference into the other workbook (see
    // tests/external.rs), never a sheet of this one named "[1]A:B".
    match parse("'[1]A:B'!X1", &ctx(0)).unwrap() {
        Expr::External(x) => assert_eq!(x.sheet_end.as_deref(), Some("B")),
        other => panic!("{other:?}"),
    }
    for bad in [
        "':Sheet2'!A1",
        "'Sheet1:'!A1",
        "'a:b:c'!A1",
        "Sheet1:Sheet2!",
    ] {
        assert!(parse(bad, &ctx(0)).is_err(), "{bad}");
    }
}

#[test]
fn prints_3d_references_back() {
    for (src, want) in [
        ("Sheet1:Sheet3!A1", "Sheet1:Sheet3!A1"),
        ("sum(Sheet1:Sheet3!$A$1:B5)", "SUM(Sheet1:Sheet3!$A$1:B5)"),
        ("'Sheet1:Sheet3'!A1", "Sheet1:Sheet3!A1"),
        ("'Jan 2024:Mar 2024'!B2", "'Jan 2024:Mar 2024'!B2"),
        ("'Jan:Mar 2024'!B2", "'Jan:Mar 2024'!B2"),
        ("'A1:Sheet2'!B2", "'A1:Sheet2'!B2"),
        ("'it''s:b'!A1", "'it''s:b'!A1"),
        ("Jan:Feb!1:3", "Jan:Feb!1:3"),
        // `S1` reads as a cell: the prefix is quoted.
        ("'S1:S2'!A1", "'S1:S2'!A1"),
        ("SUM(Sheet1:Sheet2!A:A)/2", "SUM(Sheet1:Sheet2!A:A)/2"),
    ] {
        assert_eq!(rt(src), want, "{src}");
        assert_eq!(rt(want), want, "{want} is canonical");
    }
}

#[test]
fn shifting_moves_the_cells_and_keeps_the_sheets() {
    assert_eq!(
        shift_formula("SUM(Sheet1:Sheet3!A1:B$5)", 2, 1).unwrap(),
        "SUM(Sheet1:Sheet3!B3:C$5)"
    );
    assert_eq!(
        shift_formula("SUM('Jan 2024:Mar 2024'!B2) + 1", 1, 0).unwrap(),
        "SUM('Jan 2024:Mar 2024'!B3) + 1"
    );
    assert_eq!(
        shift_formula("SUM(Sheet1:Sheet3!A1)", -1, 0).unwrap(),
        "SUM(Sheet1:Sheet3!#REF!)"
    );
    // ... which reads as `#REF!`, as `Sheet2!#REF!` does.
    assert_eq!(rt("SUM(Sheet1:Sheet3!#REF!)"), "SUM(#REF!)");
    assert_eq!(
        print(&shift_expr(&p("SUM(Sheet1:Sheet3!A1)"), 1, 1)),
        "SUM(Sheet1:Sheet3!B2)"
    );
    assert_eq!(
        print(&shift_expr(&p("SUM(Sheet1:Sheet3!A1)"), 0, -1)),
        "SUM(#REF!)"
    );
}

#[test]
fn precedents_keep_the_sheet_span() {
    let pr = precedents(&p("SUM(Sheet1:Sheet3!A1,B2)"));
    assert_eq!(pr.len(), 2);
    assert_eq!(pr[0].sheet.as_deref(), Some("Sheet1"));
    assert_eq!(pr[0].sheet_end.as_deref(), Some("Sheet3"));
    assert_eq!(pr[1].sheet_end, None);
}

fn adj(src: &str, formula_sheet: u32, target: u32, edit: RefEdit) -> Option<String> {
    adjust_refs(src, &ctx(formula_sheet), SheetId(target), &edit).unwrap()
}

#[test]
fn structural_edits_on_one_covered_sheet_leave_3d_references_alone() {
    let ins = RefEdit::InsertRows { at: 0, n: 2 };
    let del = RefEdit::DeleteCols { at: 0, n: 1 };
    for target in 0..3 {
        // Inserting rows on Sheet1, Sheet2 or Sheet3 does not move `Sheet1:Sheet3!A1`
        // (formula on any sheet).
        assert_eq!(adj("SUM(Sheet1:Sheet3!A1)", 3, target, ins.clone()), None);
        assert_eq!(
            adj("SUM(Sheet1:Sheet3!A1)", target, target, ins.clone()),
            None
        );
        // Deleting its column on one sheet does not make it #REF! either.
        assert_eq!(
            adj("SUM(Sheet1:Sheet3!A1:B2)", 3, target, del.clone()),
            None
        );
    }
    // Sheet-qualified and local references next to it still follow the edit.
    assert_eq!(
        adj("SUM(Sheet1:Sheet3!A1)+Sheet2!A1", 3, 1, ins.clone()).as_deref(),
        Some("SUM(Sheet1:Sheet3!A1)+Sheet2!A3")
    );
    assert_eq!(
        adj("SUM(Sheet1:Sheet3!A1)+A1", 1, 1, ins.clone()).as_deref(),
        Some("SUM(Sheet1:Sheet3!A1)+A3")
    );
    // A span of the edited sheet alone is an ordinary reference to it.
    assert_eq!(
        adj("SUM(Sheet2:Sheet2!A1)", 0, 1, ins.clone()).as_deref(),
        Some("SUM(Sheet2:Sheet2!A3)")
    );
    assert_eq!(
        adj("SUM(Sheet2:Sheet2!A1)", 0, 1, del).as_deref(),
        Some("SUM(#REF!)")
    );
    assert_eq!(adj("SUM(Sheet2:Sheet2!A1)", 0, 2, ins), None);
    // Name definitions follow the same rule.
    assert_eq!(
        adjust_name_refs(
            "Sheet1:Sheet3!$A$1",
            &ctx(0),
            SheetId(1),
            &RefEdit::InsertRows { at: 0, n: 1 }
        )
        .unwrap(),
        None
    );
}
