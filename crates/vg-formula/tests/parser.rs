//! Parser, printer, shifting, precedents and volatility unit tests.
use vg_core::{ErrorKind, SheetId};
use vg_formula::*;

fn ctx() -> ParseCtx {
    ParseCtx {
        sheet: SheetId(0),
        sheet_names: vec!["Sheet1".into()],
    }
}
fn p(s: &str) -> Expr {
    parse(s, &ctx()).unwrap_or_else(|e| panic!("{s}: {e}"))
}
fn pe(s: &str) -> ParseError {
    parse(s, &ctx()).expect_err(s)
}
fn rt(s: &str) -> String {
    print(&p(s))
}
fn ax(idx: u64, abs: bool) -> Axis {
    Axis { idx, abs }
}

#[test]
fn literals() {
    assert_eq!(p("1.5E-3"), Expr::Num(0.0015));
    assert_eq!(p(".5"), Expr::Num(0.5));
    assert_eq!(p("5."), Expr::Num(5.0));
    assert_eq!(p("\"a\"\"b\""), Expr::Str("a\"b".into()));
    assert_eq!(p("true"), Expr::Bool(true));
    assert_eq!(p("#DIV/0!"), Expr::Err(ErrorKind::Div0));
    assert_eq!(p("#n/a"), Expr::Err(ErrorKind::NA));
    assert_eq!(p("#GETTING_DATA"), Expr::Err(ErrorKind::GettingData));
    assert_eq!(p("my_name"), Expr::Name("my_name".into()));
}

#[test]
fn references() {
    assert_eq!(
        p("$B$7"),
        Expr::Ref(RefExpr {
            sheet: None,
            sheet_end: None,
            kind: RefKind::Cell {
                row: ax(6, true),
                col: ax(1, true)
            }
        })
    );
    assert_eq!(
        p("'My Sheet'!A1:B$2"),
        Expr::Ref(RefExpr {
            sheet: Some("My Sheet".into()),
            sheet_end: None,
            kind: RefKind::Range {
                r0: ax(0, false),
                c0: ax(0, false),
                r1: ax(1, true),
                c1: ax(1, false)
            }
        })
    );
    assert_eq!(
        p("'it''s'!A1"),
        Expr::Ref(RefExpr {
            sheet: Some("it's".into()),
            sheet_end: None,
            kind: RefKind::Cell {
                row: ax(0, false),
                col: ax(0, false)
            }
        })
    );
    assert_eq!(
        p("A:$C"),
        Expr::Ref(RefExpr {
            sheet: None,
            sheet_end: None,
            kind: RefKind::Cols {
                c0: ax(0, false),
                c1: ax(2, true)
            }
        })
    );
    assert_eq!(
        p("Sheet2!1:$3"),
        Expr::Ref(RefExpr {
            sheet: Some("Sheet2".into()),
            sheet_end: None,
            kind: RefKind::Rows {
                r0: ax(0, false),
                r1: ax(2, true)
            }
        })
    );
    assert!(matches!(p("XFD1"), Expr::Ref(_)));
    assert!(
        matches!(p("XFE1"), Expr::Name(_)),
        "beyond column XFD is a name"
    );
    assert!(matches!(p("A0"), Expr::Name(_)));
    assert!(
        matches!(p("A2000000"), Expr::Ref(_)),
        "rows beyond Excel's grid"
    );
    assert_eq!(p("Sheet1!#REF!"), Expr::Err(ErrorKind::Ref));
}

#[test]
fn precedence() {
    assert_eq!(rt("-2^2"), "-2^2");
    assert_eq!(
        p("-2^2"),
        Expr::Binary(
            BinOp::Pow,
            Box::new(Expr::Unary(UnOp::Neg, Box::new(Expr::Num(2.0)))),
            Box::new(Expr::Num(2.0))
        )
    );
    // Left-associative ^.
    assert_eq!(p("2^3^2"), p("(2^3)^2"));
    assert_eq!(rt("2^(3^2)"), "2^(3^2)");
    assert_eq!(rt("1+2*3"), "1+2*3");
    assert_eq!(rt("(1+2)*3"), "(1+2)*3");
    assert_eq!(rt("1-(2-3)"), "1-(2-3)");
    assert_eq!(rt("(1-2)-3"), "1-2-3");
    assert_eq!(rt("1&2+3"), "1&2+3");
    assert_eq!(rt("(1&2)+3"), "(1&2)+3");
    assert_eq!(rt("1=2&3"), "1=2&3");
    assert_eq!(rt("-5%"), "-5%");
    assert_eq!(rt("-(5%)"), "-(5%)");
    assert_eq!(rt("2^50%"), "2^50%");
    assert_eq!(rt("--A1"), "--A1");
    assert_eq!(rt("A1 B1:C2"), "A1 B1:C2");
    assert_eq!(rt("SUM((A1,B1),C1)"), "SUM((A1,B1),C1)");
    assert_eq!(rt("SUM((A1,(B1,C1)))"), "SUM((A1,(B1,C1)))");
    assert_eq!(rt("1<=2"), "1<=2");
    assert_eq!(rt("1<>2"), "1<>2");
    assert_eq!(rt(" SUM ( 1 , 2 ) ".trim()), "SUM(1,2)");
}

#[test]
fn calls_and_arrays() {
    assert_eq!(
        p("if(A1,,2)"),
        Expr::Call {
            name: "IF".into(),
            args: vec![p("A1"), Expr::Missing, Expr::Num(2.0)]
        }
    );
    assert_eq!(rt("IF(A1,,2)"), "IF(A1,,2)");
    assert_eq!(rt("F(,)"), "F(,)");
    assert_eq!(rt("PI()"), "PI()");
    assert_eq!(rt("_xlfn.XLOOKUP(1,A:A,B:B)"), "XLOOKUP(1,A:A,B:B)");
    assert_eq!(rt("stdev.s(A1:A3)"), "STDEV.S(A1:A3)");
    assert_eq!(rt("{1,-2.5;\"a\",TRUE}"), "{1,-2.5;\"a\",TRUE}");
    assert_eq!(rt("{#N/A}"), "{#N/A}");
    assert_eq!(rt("LOG10(100)"), "LOG10(100)");
    assert_eq!(rt("@A1:A3"), "SINGLE(A1:A3)");
    assert_eq!(rt("1E+300*2"), "1E+300*2");
    assert_eq!(rt("0.000000001"), "0.000000001");
    assert_eq!(rt("0.0000000001"), "1E-10");
}

#[test]
fn errors_and_limits() {
    for bad in [
        "", "1+", "(1", "1)", "SUM(1", "\"abc", "{1,2;3}", "{A1}", "1 2", "#FOO!", "'x'A1", "A1!",
        "$A", "SUM(1;2)", "1 +* 2", "=1",
    ] {
        pe(bad);
    }
    // Length limit 8,192 characters.
    let long = format!("\"{}\"", "a".repeat(8190));
    assert!(parse(&long, &ctx()).is_ok());
    let too_long = format!("\"{}\"", "a".repeat(8191));
    assert!(parse(&too_long, &ctx()).is_err());
    // 255 arguments.
    let args = |n: usize| format!("SUM({})", vec!["1"; n].join(","));
    assert!(parse(&args(255), &ctx()).is_ok());
    assert!(parse(&args(256), &ctx()).is_err());
    // 64 nesting levels.
    let nest = |n: usize| format!("{}1{}", "ABS(".repeat(n), ")".repeat(n));
    assert!(parse(&nest(64), &ctx()).is_ok());
    assert!(parse(&nest(65), &ctx()).is_err());
    // Deep unary chains and long operator chains do not overflow the stack.
    assert!(parse(&format!("{}1", "-".repeat(8000)), &ctx()).is_err());
    assert!(parse(&vec!["1"; 1000].join("+"), &ctx()).is_ok());
}

#[test]
fn shifting_text() {
    assert_eq!(shift_formula("A1+$B$2", 1, 1).as_deref(), Ok("B2+$B$2"));
    assert_eq!(
        shift_formula("SUM( A1:B2 , \"A1\" ) + A$1*$A1", 2, 3).as_deref(),
        Ok("SUM( D3:E4 , \"A1\" ) + D$1*$A3")
    );
    assert_eq!(shift_formula("Sheet2!A1", 1, 0).as_deref(), Ok("Sheet2!A2"));
    assert_eq!(
        shift_formula("'My Sheet'!B2:C3", -1, -1).as_deref(),
        Ok("'My Sheet'!A1:B2")
    );
    assert_eq!(shift_formula("A1+1", -1, 0).as_deref(), Ok("#REF!+1"));
    assert_eq!(
        shift_formula("SUM(A1:B5)", 0, -1).as_deref(),
        Ok("SUM(#REF!)")
    );
    assert_eq!(shift_formula("SUM(A:A)", 5, 1).as_deref(), Ok("SUM(B:B)"));
    assert_eq!(shift_formula("SUM(2:3)", 1, 5).as_deref(), Ok("SUM(3:4)"));
    assert_eq!(shift_formula("SUM($2:3)", 1, 5).as_deref(), Ok("SUM($2:4)"));
    assert_eq!(shift_formula("LOG10(A1)", 1, 0).as_deref(), Ok("LOG10(A2)"));
    assert_eq!(shift_formula("XFD1", 0, 1).as_deref(), Ok("#REF!"));
    assert!(shift_formula("1+", 1, 1).is_err());
}

#[test]
fn shifting_expr() {
    assert_eq!(shift_expr(&p("A1+$A$1"), 1, 1), p("B2+$A$1"));
    assert_eq!(shift_expr(&p("A1"), -1, 0), Expr::Err(ErrorKind::Ref));
    assert_eq!(shift_expr(&p("SUM(A:B)"), 3, 1), p("SUM(B:C)"));
    assert_eq!(shift_expr(&p("\"A1\"&A1"), 1, 0), p("\"A1\"&A2"));
}

#[test]
fn precedents_and_volatility() {
    let pr = precedents(&p("SUM(A1:B2)+Sheet2!C3*IF(D4,E5)"));
    assert_eq!(pr.len(), 4);
    assert_eq!(pr[0].sheet, None);
    assert_eq!(pr[1].sheet.as_deref(), Some("Sheet2"));
    assert!(precedents(&p("1+2")).is_empty());
    let reg = vg_fn::default_registry();
    assert!(is_volatile(&p("1+NOW()"), &reg));
    assert!(is_volatile(&p("SUM(OFFSET(A1,1,1))"), &reg));
    assert!(is_volatile(&p("RANDBETWEEN(1,2)"), &Default::default()));
    assert!(!is_volatile(&p("SUM(A1)"), &reg));
}

#[test]
fn space_before_paren_after_cell_is_intersection() {
    assert_eq!(
        p("A1 (B1)"),
        Expr::Binary(BinOp::Intersect, Box::new(p("A1")), Box::new(p("B1")))
    );
    assert_eq!(
        p("A1:B2 (B1:C3)"),
        Expr::Binary(BinOp::Intersect, Box::new(p("A1:B2")), Box::new(p("B1:C3")))
    );
    assert_eq!(rt("A1 (B1)"), "A1 B1");
    // Without whitespace, or for a non-reference word, '(' still opens a call.
    assert!(matches!(p("LOG10(100)"), Expr::Call { .. }));
    assert!(matches!(p("SUM (1,2)"), Expr::Call { .. }));
}

#[test]
fn xlfn_prefix_kept_for_unknown_functions() {
    for s in ["_xlfn.IMAGE(A1:A9,B1:B9)", "_xlfn._xlws.PY(A1:A9)"] {
        assert_eq!(rt(s), s);
    }
    assert_eq!(rt("_XLFN.image(A1)"), "_xlfn.IMAGE(A1)");
    assert_eq!(rt("_xlfn._xlws.FILTER(A1:A9,B1:B9)"), "FILTER(A1:A9,B1:B9)");
    assert_eq!(rt("_xlfn.XLOOKUP(1,A:A,B:B)"), "XLOOKUP(1,A:A,B:B)");
    assert_eq!(rt("_xlfn.IFS(TRUE,1)"), "IFS(TRUE,1)");
    assert_eq!(rt("_xlfn.SINGLE(A1:A3)"), "SINGLE(A1:A3)");
    assert!(parse("_xlfn.()", &ctx()).is_err());
}

#[test]
fn xlfn_prefix_stripped_for_every_registered_file_name() {
    let reg = vg_fn::default_registry();
    for s in reg.iter() {
        let Some(f) = s.file_name else { continue };
        assert_eq!(rt(&format!("{f}(1)")), format!("{}(1)", s.name), "{f}");
    }
}

#[test]
fn lambda_forms_lose_the_xlfn_prefix() {
    assert_eq!(
        rt("_xlfn.LET(_xlpm.x,1,_xlpm.x+1)"),
        "LET(_xlpm.x,1,_xlpm.x+1)"
    );
    assert_eq!(rt("_xlfn.LAMBDA(1)"), "LAMBDA(1)");
    for f in [
        "LET",
        "LAMBDA",
        "MAP",
        "REDUCE",
        "SCAN",
        "BYROW",
        "BYCOL",
        "MAKEARRAY",
        "ISOMITTED",
        "GROUPBY",
        "PIVOTBY",
    ] {
        assert_eq!(rt(&format!("_xlfn.{f}(1)")), format!("{f}(1)"));
        assert_eq!(
            rt(&format!("_XLFN._xlws.{}(1)", f.to_lowercase())),
            format!("{f}(1)")
        );
    }
    // A call of a bound name keeps its parameter prefix in canonical lower case.
    assert_eq!(rt("_XLPM.f(2)"), "_xlpm.F(2)");
    assert_eq!(rt("_xlpm.ifs(2)"), "_xlpm.IFS(2)");
    assert!(parse("_xlpm.()", &ctx()).is_err());
    assert_eq!(
        p("LET(x,1,x)"),
        Expr::Call {
            name: "LET".into(),
            args: vec![
                Expr::Name("x".into()),
                Expr::Num(1.0),
                Expr::Name("x".into())
            ],
        }
    );
}

#[test]
fn invocation() {
    let inv = p("LAMBDA(x,x+1)(5)");
    let Expr::Invoke(f, args) = &inv else {
        panic!("{inv:?}")
    };
    assert!(matches!(&**f, Expr::Call { name, .. } if name == "LAMBDA"));
    assert_eq!(args, &vec![Expr::Num(5.0)]);
    for s in [
        "LAMBDA(x,x+1)(5)",
        "LAMBDA(x,LAMBDA(y,x+y))(1)(2)",
        "F(1)(2,,3)",
        "F(1)()",
        "LAMBDA(a,b,a+b)(1,)",
        "-LAMBDA(x,x)(1)%",
        "1+LAMBDA(x,x)(2)*3",
        "(x)(1)",
        "(A1:B2)(1)",
        "((A1,B1))(1)",
        "(1+2)(3)",
        "SUM(LAMBDA(x,x)(A1:A3))",
    ] {
        assert_eq!(rt(s), s);
    }
    assert_eq!(rt("(LAMBDA(x,x))(1)"), "LAMBDA(x,x)(1)");
    // Precedence: the invocation binds tighter than the unary minus and percent.
    assert!(matches!(p("-F(1)(2)"), Expr::Unary(_, ref x) if matches!(**x, Expr::Invoke(..))));
    // Whitespace before '(' is the intersection operator / an error, never an invocation.
    assert_eq!(rt("(A1) (B1)"), "A1 B1");
    assert!(parse("F(1) (2)", &ctx()).is_err());
    // Only calls and parenthesised expressions can be invoked.
    assert!(parse("1(2)", &ctx()).is_err());
    assert!(parse("\"a\"(2)", &ctx()).is_err());
    assert!(parse("F(1)(2", &ctx()).is_err());
    // Long invocation chains are limited by the tree depth.
    let deep = format!("F(1){}", "(1)".repeat(2000));
    assert!(parse(&deep, &ctx()).is_err());
}

#[test]
fn invocation_shift_precedents_volatile() {
    let e = p("LAMBDA(x,x+A1)(B2)");
    assert_eq!(print(&shift_expr(&e, 1, 1)), "LAMBDA(x,x+B2)(C3)");
    assert_eq!(
        shift_formula("LAMBDA(x,x+A1)(B2)", 1, 1).unwrap(),
        "LAMBDA(x,x+B2)(C3)"
    );
    let pr: Vec<String> = precedents(&e)
        .iter()
        .map(|r| print(&Expr::Ref(r.clone())))
        .collect();
    assert_eq!(pr, vec!["A1".to_string(), "B2".to_string()]);
    let reg = vg_fn::default_registry();
    assert!(is_volatile(&p("LAMBDA(x,x)(RAND())"), &reg));
    assert!(is_volatile(&p("LAMBDA(x,NOW())(1)"), &reg));
    assert!(!is_volatile(&p("LAMBDA(x,x)(1)"), &reg));
}

#[test]
fn spill_range_operator() {
    for (src, want) in [
        ("A1#", "ANCHORARRAY(A1)"),
        ("SUM($B$2#)", "SUM(ANCHORARRAY($B$2))"),
        ("-Sheet2!A1#*2", "-ANCHORARRAY(Sheet2!A1)*2"),
        ("_xlfn.ANCHORARRAY(C3)", "ANCHORARRAY(C3)"),
    ] {
        assert_eq!(rt(src), want, "{src}");
    }
    for bad in ["A1:B2#", "1#", "A1 #", "#", "SUM(A1)#"] {
        assert!(vg_formula::parse(bad, &ctx()).is_err(), "{bad}");
    }
    assert!(matches!(p("#N/A"), Expr::Err(_)));
}

#[test]
fn optional_lambda_parameters() {
    assert_eq!(
        p("LAMBDA(x,[y],x)"),
        Expr::Call {
            name: "LAMBDA".into(),
            args: vec![
                Expr::Name("x".into()),
                Expr::Name("[y]".into()),
                Expr::Name("x".into())
            ],
        }
    );
    for s in [
        "LAMBDA(x,[y],IF(ISOMITTED(y),x,x+y))",
        "LAMBDA([_xlpm.y],1)",
        "LAMBDA(x,[y],[z],x)(1)",
    ] {
        assert_eq!(rt(s), s);
    }
    assert_eq!(rt("LAMBDA(x, [y] , x)"), "LAMBDA(x,[y],x)");
    for bad in ["[", "[]", "[y", "[y](1)", "LAMBDA([y)"] {
        assert!(parse(bad, &ctx()).is_err(), "{bad}");
    }
    // Outside the parameters (or not a plain word) a bracketed name is a structured
    // reference to a column of the table holding the formula.
    for s in ["[a b]", "[$A]", "LAMBDA([a b],1)"] {
        assert_eq!(rt(s), s);
    }
    assert!(matches!(p("[a b]"), Expr::Table(_)));
    assert!(matches!(p("x+[y]"), Expr::Binary(_, _, b) if matches!(*b, Expr::Table(_))));
    // Shifting leaves bracketed names alone.
    assert_eq!(
        shift_formula("LAMBDA([A1],A1)", 1, 1).unwrap(),
        "LAMBDA([A1],B2)"
    );
}

#[test]
fn reference_like_table_names_are_rejected() {
    // R1C1 notation (and A1-looking names) never parse as table names, as in Excel.
    for bad in [
        "RC[2]",
        "SUM(C[1])",
        "R2C[3]",
        "R[1]C[1]",
        "r[-1]",
        "A1[x]",
        "XFD9[Col]",
        "TBL1[x]",
        "R1048576[x]",
        "C16384[x]",
    ] {
        assert!(parse(bad, &ctx()).is_err(), "{bad}");
    }
    for ok in [
        "Rate[x]",
        "Col[x]",
        "RCX[x]",
        "Table1[x]",
        "ABCD1[x]",
        "R2D2[x]",
        // Outside Excel's grid (columns past XFD, rows past 1048576): not references.
        "XYZ1[x]",
        "A9999999[x]",
        "XFE1[x]",
        "A1048577[x]",
        "R1048577[x]",
        "A0[x]",
        "R_data[x]",
        "RC_x[x]",
    ] {
        assert!(matches!(p(ok), Expr::Table(_)), "{ok}");
    }
}

#[test]
fn structured_references_round_trip() {
    for s in [
        "Table1[Col]",
        "Table1[[#Headers],[Col]]",
        "Table1[[#Data],[Col1]:[Col3]]",
        "Table1[#All]",
        "Table1[#Totals]",
        "Table1[]",
        "[@Col]",
        "Table1[@Col]",
        "Table1[@[Unit Price]]",
        "Table1[[#This Row],[Col]]",
        "Table1[[#Headers],[#Data],[Col]]",
        "Table1[[#Data], [#Totals], [A]:[B]]",
        "Table1[Price '[USD']]",
        "Table1[[It''s '#1]]",
        "[Col]*2",
        "SUM(Sales[Qty])/COUNT(Sales[[#Data],[Qty]])",
        "Sales[Qty]:Sales[Unit Price]",
        "SINGLE(Sales[Qty])",
        "IF([@Qty]>0,[@Qty]*[@[Unit Price]],\"\")",
        "Tbl.2025[Ω col]",
    ] {
        assert_eq!(rt(s), s);
        // Copy/fill never changes a structured reference.
        assert_eq!(shift_formula(s, 3, 2).unwrap(), s);
    }
    match p("Table1[[#Data],[Col1]:[Col3]]") {
        Expr::Table(t) => {
            assert_eq!(t.table.as_deref(), Some("Table1"));
            assert_eq!(t.area, TableArea::Data);
            assert_eq!(t.cols, Some(("Col1".into(), "Col3".into())));
        }
        e => panic!("{e:?}"),
    }
    match p("[@[Unit Price]]") {
        Expr::Table(t) => {
            assert_eq!(t.table, None);
            assert_eq!(t.area, TableArea::ThisRow);
            assert_eq!(t.cols, Some(("Unit Price".into(), "Unit Price".into())));
        }
        e => panic!("{e:?}"),
    }
    // An intersection of two structured references.
    assert!(matches!(
        p("Sales[Qty] Sales[@]"),
        Expr::Binary(BinOp::Intersect, _, _)
    ));
    for bad in [
        "Table1[",
        "Table1[[#Headers],[#Totals]]",
        "Table1[[#Bogus]]",
        "Table1[[A],[B]]",
        "Table1[Col",
        "Table1[Col]]",
        "Table1[[A]:[B]:[C]]",
    ] {
        assert!(parse(bad, &ctx()).is_err(), "{bad}");
    }
    // Precedents (the dependency graph's static view) hold no A1 reference for them.
    assert!(precedents(&p("SUM(Sales[Qty])+A1")).len() == 1);
}

#[test]
fn renamed_and_deleted_table_columns_rewrite_references() {
    let ed = |c: &str, to: Option<&str>| ColumnEdit {
        table: "Sales".into(),
        column: c.into(),
        to: to.map(String::from),
    };
    let rename = [ed("qty", Some("Quantity")), ed("Price", Some("Unit Price"))];
    let adj = |s: &str, home: Option<&str>, e: &[ColumnEdit]| {
        adjust_table_columns(s, &ctx(), home, e).unwrap()
    };
    for (src, want) in [
        ("SUM(Sales[Qty])", "SUM(Sales[Quantity])"),
        ("SALES[@Qty]*2", "SALES[@Quantity]*2"),
        (
            "Sales[[#Headers],[Qty]:[Price]]",
            "Sales[[#Headers],[Quantity]:[Unit Price]]",
        ),
        ("Sales[Price]", "Sales[Unit Price]"),
        ("Sales[[#This Row],[Price]]", "Sales[@[Unit Price]]"),
    ] {
        assert_eq!(adj(src, None, &rename).as_deref(), Some(want), "{src}");
    }
    // Unqualified references are to the table holding the formula.
    assert_eq!(
        adj("[@Qty]+1", Some("Sales"), &rename).as_deref(),
        Some("[@Quantity]+1")
    );
    assert_eq!(adj("[@Qty]+1", Some("Other"), &rename), None);
    assert_eq!(adj("[@Qty]+1", None, &rename), None);
    // Other tables, other columns and whole-table references are left alone.
    for src in [
        "Other[Qty]",
        "Sales[Item]",
        "Sales[#All]",
        "ROWS(Sales)",
        "\"Sales[Qty]\"",
    ] {
        assert_eq!(adj(src, None, &rename), None, "{src}");
    }
    // Names needing escapes.
    let odd = [ed("Qty", Some("Q #1"))];
    assert_eq!(
        adj("Sales[@Qty]", None, &odd).as_deref(),
        Some("Sales[@[Q '#1]]")
    );
    assert_eq!(
        adj("Sales[Qty]", None, &odd).as_deref(),
        Some("Sales[[Q '#1]]")
    );
    // A deleted column (either end of a range) is #REF!.
    let del = [ed("Price", None)];
    assert_eq!(
        adj("SUM(Sales[Price])+1", None, &del).as_deref(),
        Some("SUM(#REF!)+1")
    );
    assert_eq!(
        adj("SUM(Sales[[Qty]:[Price]])", None, &del).as_deref(),
        Some("SUM(#REF!)")
    );
    // What a rewrite produces parses back to the same reference.
    for t in [
        "Sales[@[Q '#1]]",
        "Sales[[Q '#1]]",
        "Sales[[#Headers],[Quantity]:[Unit Price]]",
    ] {
        assert_eq!(rt(t), t);
    }
}

#[test]
fn column_rename_rewrites_only_structured_references() {
    let e = [ColumnEdit {
        table: "Sales".into(),
        column: "Qty".into(),
        to: Some("Quantity".into()),
    }];
    let run = |src: &str, home: Option<&str>| adjust_table_columns(src, &ctx(), home, &e);
    for (src, home, want) in [
        ("SUM(Sales[Qty])", None, Some("SUM(Sales[Quantity])")),
        (
            "LEN(\"Sales[Qty]\")+SUM(Sales[Qty])",
            None,
            Some("LEN(\"Sales[Qty]\")+SUM(Sales[Quantity])"),
        ),
        ("SUM(Other[Qty])", None, None),
        ("[@Qty]*2", Some("Sales"), Some("[@Quantity]*2")),
        ("[@Qty]*2", Some("Other"), None),
        ("Sales[[#This Row],[Qty]]", None, Some("Sales[@Quantity]")),
        (
            "SUM(Sales[[#Headers],[Qty]:[Price]])",
            None,
            Some("SUM(Sales[[#Headers],[Quantity]:[Price]])"),
        ),
        ("SUM(sales[qty])", None, Some("SUM(sales[Quantity])")),
        (
            "sum( Sales[Qty] ) + 1",
            None,
            Some("SUM(Sales[Quantity])+1"),
        ),
        (
            "SUM(Sales[Qty]) + '[Book.xlsx]Sheet1'!A1",
            None,
            // Re-printed canonically: the quotes are not needed.
            Some("SUM(Sales[Quantity])+[Book.xlsx]Sheet1!A1"),
        ),
        (
            "LAMBDA(x,[y],x)(1)+SUM(Sales[Qty])",
            None,
            Some("LAMBDA(x,[y],x)(1)+SUM(Sales[Quantity])"),
        ),
        (
            "LET(t,Sales,ROWS(t))+SUM(Sales[Qty])",
            None,
            Some("LET(t,Sales,ROWS(t))+SUM(Sales[Quantity])"),
        ),
    ] {
        assert_eq!(run(src, home).unwrap().as_deref(), want, "{src}");
    }
    // Text that does not parse: the caller keeps it as it is.
    assert!(run("SUM(Sales[Qty]) + [1]Sheet1!", None).is_err());
    // An external reference parses and is carried through untouched.
    assert_eq!(
        run("SUM(Sales[Qty]) + [1]Sheet1!A1", None)
            .unwrap()
            .as_deref(),
        Some("SUM(Sales[Quantity])+[1]Sheet1!A1")
    );
    // Any new name prints so that it parses back to itself.
    for to in [
        "Unit Price",
        "a#b",
        "x'y",
        "[z]",
        "Q 1",
        " lead",
        "2024",
        "@x",
        "a,b",
    ] {
        let e = [ColumnEdit {
            table: "Sales".into(),
            column: "Qty".into(),
            to: Some(to.into()),
        }];
        let out = adjust_table_columns("SUM(Sales[Qty])+[@Qty]", &ctx(), Some("Sales"), &e)
            .unwrap()
            .unwrap();
        assert_eq!(rt(&out), out, "{to:?}");
        let refs: Vec<_> = match p(&out) {
            Expr::Binary(_, a, b) => vec![*a, *b],
            other => panic!("{other:?}"),
        };
        let Expr::Call { args, .. } = &refs[0] else {
            panic!("{out}")
        };
        for t in [&args[0], &refs[1]] {
            let Expr::Table(t) = t else { panic!("{out}") };
            assert_eq!(t.cols, Some((to.to_string(), to.to_string())), "{out}");
        }
    }
}

#[test]
fn display_print_uses_user_spelling() {
    let show = |s: &str| vg_formula::print_display(&parse(s, &ctx()).unwrap());
    assert_eq!(show("sum(a1#)"), "SUM(A1#)");
    assert_eq!(show("@A1:A3"), "@A1:A3");
    assert_eq!(
        show("1E+20+1.5E-7+123456789012345678"),
        "1E+20+1.5E-07+1.23456789012346E+17"
    );
    assert_eq!(show("0.1+100000000000"), "0.1+100000000000");
    // The stored spelling used by the XLSX path is unchanged.
    let plain = |s: &str| vg_formula::print(&parse(s, &ctx()).unwrap());
    assert_eq!(plain("A1#"), "ANCHORARRAY(A1)");
    assert_eq!(plain("@A1:A3"), "SINGLE(A1:A3)");
    assert_eq!(plain("1E+20"), "100000000000000000000");
}

/// Spaces around ':' mean nothing (the `parse_eval` fuzz target found `z: D:XX` printed as `z:D:XX`
/// and read back as something else).
#[test]
fn spaces_around_a_colon_mean_nothing() {
    for (src, want) in [
        ("SUM(A : B)", "SUM(A:B)"),
        ("SUM($A :B)", "SUM($A:B)"),
        ("SUM(1 : 3)", "SUM(1:3)"),
        ("SUM(1: $3)", "SUM(1:$3)"),
        ("Sheet2!A : B", "Sheet2!A:B"),
        ("[1]Sheet1!A : B", "[1]Sheet1!A:B"),
        ("A1 : B2", "A1:B2"),
        ("z:\n D:xx", "Z:D:xx"),
        ("rate:z: d", "rate:Z:D"),
        ("A:B (B1:C3)", "A:B B1:C3"),
    ] {
        assert_eq!(rt(src), want, "{src:?}");
        assert_eq!(p(src), p(want), "{src:?}");
    }
}

/// The operands of a range operator must not run together into another reference when printed.
#[test]
fn printed_range_operands_do_not_fuse() {
    for (src, want) in [
        ("(z):(d)", "z:(d)"),
        ("(z):D:XX", "z:(D:XX)"),
        ("(1):(2)", "1:(2)"),
        // `Foo:Bar!A1` is a 3D reference.
        ("Foo: Bar!A1", "Foo:(Bar!A1)"),
        ("A:B: Bar!A1", "A:B:(Bar!A1)"),
        // Nothing to fuse: no parentheses.
        ("z:IF(1,A1)", "z:IF(1,A1)"),
        ("A:B:C:D", "A:B:C:D"),
        ("Rate:d", "Rate:d"),
        ("Rate:B5", "Rate:B5"),
        ("A1:Bar!B2", "A1:Bar!B2"),
        ("A1:INDEX(B:B,3)", "A1:INDEX(B:B,3)"),
    ] {
        let e = p(src);
        assert_eq!(print(&e), want, "{src:?}");
        assert_eq!(p(want), e, "{src:?}");
    }
}

/// `@` binds looser than the reference operators, so as an operand it needs parentheses.
#[test]
fn at_operands_of_reference_operators_keep_their_parentheses() {
    for (src, want) in [
        ("(@A1):B2", "(@A1):B2"),
        ("(@A1:A3) B2", "(@A1:A3) B2"),
        ("B2 (@A1)", "B2 (@A1)"),
        ("@A1:B2", "@A1:B2"),
        ("@A1*2", "@A1*2"),
        ("-@A1", "-@A1"),
    ] {
        let e = p(src);
        assert_eq!(print_with_at(&e), want, "{src:?}");
        assert_eq!(p(want), e, "{src:?}");
        assert_eq!(p(&print(&e)), e, "{src:?}");
    }
}

/// Found by the `parse_eval` fuzz target: the reference check of a table name overflowed while
/// reading a long run of letters as a column number.
#[test]
fn long_table_names_do_not_overflow_the_reference_check() {
    for n in [3, 4, 14, 15, 80, 255] {
        let src = format!("{}[Qty]", "Z".repeat(n));
        assert_eq!(rt(&src), src);
    }
    pe("XFD1[Qty]");
}

/// Found by the `parse_eval` fuzz target: only a reference can follow the space of an
/// intersection, and a name before `(` is a call.
#[test]
fn printed_intersections_parse_back() {
    for (src, want) in [
        ("AA: 2 (21)", "AA:2 (21)"),
        ("(AA) (21)", "(AA) (21)"),
        ("[1]!z 1:B", "[1]!z 1:B"),
        ("([1]!z) (21)", "([1]!z) (21)"),
        ("A1 (21)", "A1 (21)"),
        ("A1 (\"x\")", "A1 (\"x\")"),
        ("A1:B2 (B:B)", "A1:B2 B:B"),
        ("A1:B2 (1:3)", "A1:B2 1:3"),
        ("Rate B:B", "Rate B:B"),
    ] {
        let e = p(src);
        assert_eq!(print(&e), want, "{src:?}");
        assert_eq!(p(want), e, "{src:?}");
    }
}

/// Spaces and parentheses around the `:` of two cells do not make a different range.
#[test]
fn spaced_cell_ranges_are_plain_ranges() {
    for src in ["A2 :A5", "A2: A5", "(A2):A5", "A2:(A5)"] {
        assert_eq!(p(src), p("A2:A5"), "{src:?}");
    }
    assert_eq!(rt("Sheet2!A2 : A5"), "Sheet2!A2:A5");
    assert_eq!(rt("(12,A2 :A5)"), "(12,A2:A5)");
    assert_eq!(rt("A1: Sheet2!A5"), "A1:Sheet2!A5");
}

/// Found by the `parse_eval` fuzz target: `@` prints as `SINGLE(...)`, so a chain of them has the
/// nesting limit of calls.
#[test]
fn chained_at_operators_count_as_nesting() {
    let ok = format!("{}A1", "@".repeat(60));
    assert_eq!(p(&rt(&ok)), p(&ok));
    assert!(pe(&format!("{}A1", "@".repeat(100)))
        .msg
        .contains("nesting"));
}

/// Found by the `parse_eval` fuzz target: `a\\b!A1` printed as `'a\\b'!A1`, which is a workbook path.
#[test]
fn unquoted_sheet_names_cannot_hold_a_backslash() {
    pe(r"a\b!A1");
    pe(r"\b!A1");
}
