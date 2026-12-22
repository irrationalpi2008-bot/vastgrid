use super::*;

fn l() -> &'static Locale {
    Locale::en_us()
}
fn f(code: &str, x: f64) -> String {
    format_number(
        &Format::parse(code).unwrap(),
        x,
        DateSystem::Y1900,
        l(),
        None,
    )
    .text
}
fn fw(code: &str, x: f64, w: u32) -> Formatted {
    format_number(
        &Format::parse(code).unwrap(),
        x,
        DateSystem::Y1900,
        l(),
        Some(w),
    )
}

#[test]
fn smoke() {
    assert_eq!(f("0.00", 2.675), "2.68");
    assert_eq!(f("0", 0.5), "1");
    assert_eq!(f("#,##0", 1234567.0), "1,234,567");
    assert_eq!(f("General", 1.0 / 3.0), "0.333333333");
    assert_eq!(f("m/d/yyyy", 43831.0), "1/1/2020");
}

#[test]
fn parse_errors() {
    for bad in [
        "\"abc",
        "0;0;0;0;0",
        "[Foo]0",
        "[Color0]0",
        "[Color57]0",
        "[>abc]0",
        "0\\",
        "0_",
        "0*",
        "[Red",
    ] {
        assert!(Format::parse(bad).is_err(), "{bad:?} should be rejected");
    }
    for good in [
        "",
        "General",
        "0;;;@",
        "[$-409]0",
        "[DBNum1]0",
        "[h]:mm",
        "[Color 5]0",
        "\"a;b\"0",
        "0.00E+00",
        "# ??/??",
        ";;;",
    ] {
        assert!(Format::parse(good).is_ok(), "{good:?} should parse");
    }
    let e = Format::parse("[Foo]").unwrap_err();
    assert!(e.to_string().contains("invalid number format"));
}

#[test]
fn builtins() {
    assert_eq!(Format::builtin(0), Some("General"));
    assert_eq!(Format::builtin(14), Some("m/d/yyyy"));
    assert_eq!(Format::builtin(22), Some("m/d/yyyy h:mm"));
    assert_eq!(Format::builtin(23), None);
    assert_eq!(Format::builtin(36), None);
    assert_eq!(Format::builtin(49), Some("@"));
    assert_eq!(Format::builtin(50), None);
    assert_eq!(Format::builtin(u32::MAX), None);
    for id in 0..=49 {
        if let Some(c) = Format::builtin(id) {
            let fm = Format::parse(c).unwrap();
            assert_eq!(fm.code(), c);
            let date = matches!(id, 14..=22 | 45..=47);
            assert_eq!(fm.is_date_time(), date, "builtin {id}");
        }
    }
}

#[test]
fn date_detection() {
    for (c, d) in [
        ("yyyy-mm-dd", true),
        ("[h]:mm", true),
        ("0.00", false),
        ("\"yyyy\"0", false),
        ("\\d0", false),
        ("General", false),
        ("0;[Red]m/d", true),
        ("[$-F800]", true),
        ("@", false),
        ("0.0E+0", false),
        ("[Red]0", false),
    ] {
        assert_eq!(Format::parse(c).unwrap().is_date_time(), d, "{c}");
    }
}

#[test]
fn clone_is_shared() {
    let a = Format::parse("#,##0.00").unwrap();
    let b = a.clone();
    assert!(Arc::ptr_eq(&a.inner, &b.inner));
    assert_eq!(Format::general().code(), "General");
}

#[test]
fn month_minute_rule() {
    let x = 44927.0 + (13.0 * 3600.0 + 5.0 * 60.0 + 7.0) / 86400.0; // 2023-01-01 13:05:07
    assert_eq!(f("h:mm", x), "13:05");
    assert_eq!(f("mm:ss", x), "05:07");
    assert_eq!(f("m/d h:m", x), "1/1 13:5");
    assert_eq!(f("hh\"h\"mm", x), "13h05");
    assert_eq!(f("[h]:mm:ss", x), "1078261:05:07");
    assert_eq!(f("mmm h", x), "Jan 13");
    assert_eq!(f("m", x), "1");
    assert_eq!(f("yyyy mm dd", x), "2023 01 01");
    assert_eq!(f("h:mm AM/PM", x), "1:05 PM");
}

#[test]
fn widths() {
    let r = fw("0.00", 12345.678, 5);
    assert!(r.overflow_hashes);
    assert_eq!(r.text, "#####");
    let r = fw("0.00", 1.5, 4);
    assert!(!r.overflow_hashes);
    assert_eq!(r.text, "1.50");
    let r = fw("General", 123456789.0, 6);
    assert_eq!(r.text, "1E+08");
    assert_eq!(fw("General", -1.0 / 3.0, 6).text, "-0.333");
    assert!(fw("m/d/yyyy", 43831.0, 3).overflow_hashes);
    assert!(fw("m/d/yyyy", -5.0, 10).overflow_hashes);
    assert_eq!(fw("m/d/yyyy", -5.0, 10).text, "##########");
    // Without a width, an impossible date still reports overflow.
    let r = format_number(
        &Format::parse("yyyy").unwrap(),
        -1.0,
        DateSystem::Y1900,
        l(),
        None,
    );
    assert!(r.overflow_hashes);
    assert!(r.right_align);
}

#[test]
fn into_reuses_buffer() {
    let fm = Format::parse("#,##0.00").unwrap();
    let mut out = Formatted::default();
    format_number_into(&fm, 1234.5, DateSystem::Y1900, l(), None, &mut out);
    assert_eq!(out.text, "1,234.50");
    let cap = out.text.capacity();
    let ptr = out.text.as_ptr();
    format_number_into(&fm, 9.0, DateSystem::Y1900, l(), None, &mut out);
    assert_eq!(out.text, "9.00");
    assert_eq!((out.text.capacity(), out.text.as_ptr()), (cap, ptr));
    let red = Format::parse("[Red]0").unwrap();
    format_number_into(&red, 1.0, DateSystem::Y1900, l(), None, &mut out);
    assert_eq!(out.color, Some([255, 0, 0]));
    format_number_into(&fm, 1.0, DateSystem::Y1900, l(), Some(1), &mut out);
    assert!(out.overflow_hashes);
    format_number_into(&fm, 1.0, DateSystem::Y1900, l(), None, &mut out);
    assert!(!out.overflow_hashes);
    assert_eq!(out.color, None);
}

#[test]
fn non_finite() {
    assert_eq!(f("0.00", f64::NAN), "#NUM!");
    assert_eq!(f("General", f64::INFINITY), "#NUM!");
    assert_eq!(format_general(f64::NEG_INFINITY, 11), "#NUM!");
}

#[test]
fn general_fn() {
    assert_eq!(format_general(0.0, 11), "0");
    assert_eq!(format_general(-0.0, 11), "0");
    assert_eq!(format_general(1234.5, 11), "1234.5");
    assert_eq!(format_general(123456789012.0, 11), "1.23457E+11");
    assert_eq!(format_general(123456789012.0, 20), "123456789012");
    assert_eq!(format_general(1e-5, 11), "1E-05");
    assert_eq!(format_general(1.0 / 3.0, 5), "0.333");
    assert_eq!(format_general(9.9999999999e99, 11), "1E+100");
    assert_eq!(format_general(-2.5, 11), "-2.5");
    assert_eq!(format_general(1e300, 1), "1E+300");
}

#[test]
fn values() {
    let fm = Format::parse("0.00;-0.00;0.00;\"<\"@\">\"").unwrap();
    let s = DateSystem::Y1900;
    assert_eq!(format_value(&fm, &Value::Number(1.0), s, l()).text, "1.00");
    let t = format_value(&fm, &Value::Text("x".into()), s, l());
    assert_eq!((t.text.as_str(), t.right_align), ("<x>", false));
    assert_eq!(format_value(&fm, &Value::Bool(true), s, l()).text, "TRUE");
    assert_eq!(format_value(&fm, &Value::Bool(false), s, l()).text, "FALSE");
    assert_eq!(
        format_value(&fm, &Value::Error(ErrorKind::NA), s, l()).text,
        "#N/A"
    );
    assert_eq!(format_value(&fm, &Value::Empty, s, l()).text, "");
    let arr = Value::Array(Arc::new(vg_core::value::ArrayVal {
        rows: 1,
        cols: 1,
        data: vec![Value::Number(1.0)],
    }));
    assert_eq!(format_value(&fm, &arr, s, l()).text, "#VALUE!");
    assert!(format_value(&fm, &Value::Number(1.0), s, l()).right_align);
}

#[test]
fn text_function() {
    let s = DateSystem::Y1900;
    let t = |v: Value, c: &str| text_fn(&v, c, s, l());
    assert_eq!(
        t(Value::Number(1234.567), "$#,##0.00"),
        Value::Text("$1,234.57".into())
    );
    assert_eq!(
        t(Value::Number(-1.0), "yyyy"),
        Value::Error(ErrorKind::Value)
    );
    assert_eq!(
        t(Value::Number(1.0), "[Bad]"),
        Value::Error(ErrorKind::Value)
    );
    assert_eq!(
        t(Value::Error(ErrorKind::Ref), "0"),
        Value::Error(ErrorKind::Ref)
    );
    assert_eq!(
        t(Value::Text("1 1/2".into()), "0.00"),
        Value::Text("1.50".into())
    );
    assert_eq!(
        t(Value::Text("abc".into()), "@!"),
        Value::Text("abc!".into())
    );
    let arr = Value::Array(Arc::new(vg_core::value::ArrayVal {
        rows: 0,
        cols: 0,
        data: vec![],
    }));
    assert_eq!(t(arr, "0"), Value::Error(ErrorKind::Value));
    // The 1904 system shifts dates.
    assert_eq!(
        text_fn(&Value::Number(0.0), "yyyy-mm-dd", DateSystem::Y1904, l()),
        Value::Text("1904-01-01".into())
    );
}

#[test]
fn date_text() {
    let y = entry::current_year();
    let jan2 =
        vg_datetime::civil_to_serial(vg_datetime::Civil { y, m: 1, d: 2 }, DateSystem::Y1900)
            .unwrap();
    assert_eq!(parse_date_text("1/2", DateSystem::Y1900), Some(jan2));
    assert_eq!(
        parse_date_text(" 1/2/2020 ", DateSystem::Y1900),
        Some(43832.0)
    );
    assert_eq!(
        parse_date_text("1/2/2020", DateSystem::Y1904),
        Some(43832.0 - 1462.0)
    );
    assert_eq!(parse_date_text("1/2/1903", DateSystem::Y1904), None);
    assert_eq!(parse_date_text("12:00", DateSystem::Y1900), Some(0.5));
    assert_eq!(parse_date_text("6:00 PM", DateSystem::Y1900), Some(0.75));
    assert_eq!(
        parse_date_text("1/2/2020 6:00 PM", DateSystem::Y1900),
        Some(43832.75)
    );
    assert_eq!(parse_date_text("hello", DateSystem::Y1900), None);
    assert_eq!(parse_date_text("", DateSystem::Y1900), None);
    assert_eq!(parse_date_text("5", DateSystem::Y1900), None);
    match parse_entry("1/2", l(), DateSystem::Y1900) {
        Entry::Number(v, Some(fm)) => assert_eq!((v, fm.as_str()), (jan2, "d-mmm")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn entry_1904() {
    assert_eq!(
        parse_entry_at("1/2/2020", l(), DateSystem::Y1904, 2026),
        Entry::Number(43832.0 - 1462.0, Some("m/d/yyyy".into()))
    );
    assert_eq!(
        parse_entry_at("1/2/1903", l(), DateSystem::Y1904, 2026),
        Entry::Text("1/2/1903".into())
    );
    assert_eq!(
        parse_entry_at("12:00", l(), DateSystem::Y1904, 2026),
        Entry::Number(0.5, Some("h:mm".into()))
    );
}

#[test]
fn fractions_best_fit() {
    use render::best_fraction;
    assert_eq!(best_fraction(0.5, 9), (1, 2));
    assert_eq!(best_fraction(0.333, 9), (1, 3));
    assert_eq!(best_fraction(0.14159265, 99), (14, 99));
    assert_eq!(best_fraction(0.14159265, 999), (16, 113));
    assert_eq!(best_fraction(0.0, 9), (0, 1));
    assert_eq!(best_fraction(0.99, 9), (1, 1));
    assert_eq!(best_fraction(std::f64::consts::PI, 9), (22, 7));
    assert_eq!(best_fraction(0.001, 9), (0, 1));
}

#[test]
fn number_to_text_into_reuses_buffer_and_locale() {
    let en = l();
    let de = Locale {
        decimal: ',',
        thousands: '.',
        list_sep: ';',
        currency: en.currency,
        months: en.months,
        days: en.days,
    };
    let mut out = String::from("stale");
    number_to_text_into(1.0 / 3.0, &de, &mut out);
    assert_eq!(out, "0,333333333333333");
    number_to_text_into(-1234567890123456.0, &de, &mut out);
    assert_eq!(out, "-1,23456789012346E+15");
    number_to_text_into(f64::NAN, en, &mut out);
    assert_eq!(out, "0");
    assert_eq!(number_to_text(-0.0, en), "0");
    assert_eq!(number_to_text(1e-5, en), "0.00001");
    assert_eq!(number_to_text(123e300, en), "1.23E+302");
    assert_eq!(
        number_to_text(0.000_123_456_789_012_345_67, en),
        "0.000123456789012346"
    );
}
