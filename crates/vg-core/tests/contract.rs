use std::sync::Arc;
use vg_core::*;

#[test]
fn a1_roundtrip() {
    assert_eq!(col_name(0), "A");
    assert_eq!(col_name(26), "AA");
    assert_eq!(col_name(16_383), "XFD");
    assert_eq!(parse_col_name("xfd"), Some(16_383));
    assert_eq!(parse_a1("$B$7"), Some(CellRef { row: 6, col: 1 }));
    assert_eq!(a1(6, 1), "B7");
    assert_eq!(parse_a1("A0"), None);
}

#[test]
fn memtable_reads_and_clamps() {
    let t = MemTable::synthetic(10, 4);
    assert_eq!(t.info().rows, 10);
    let mut seen = 0;
    t.read(8..20, 0..6, &mut |_, cells| {
        assert_eq!(cells.len(), 6);
        assert_eq!(cells[5], Raw::Empty);
        seen += 1;
    })
    .unwrap();
    assert_eq!(seen, 2);
    let parts = t.partition(3);
    assert_eq!(parts.last().map(|r| r.end), Some(10));
}

#[test]
fn scan_honours_cancel() {
    let t = MemTable::synthetic(10_000, 2);
    let c = Cancel::new();
    c.cancel();
    assert!(matches!(
        t.scan_col(0, 0..10_000, &c, &mut |_, _| {}),
        Err(CoreError::Cancelled)
    ));
}

#[test]
fn rowmap_identity_and_job() {
    let m = RowMap::Identity(5);
    assert_eq!((m.len(), m.get(3), m.position(9)), (5, 3, None));
    let h = JobHandle::spawn("t", Arc::new(NoopNotifier), |_| Ok(21 * 2));
    assert_eq!(h.wait().unwrap(), 42);
}

#[test]
fn registry_and_window() {
    let mut r = Registry::default();
    r.register(FnSpec {
        name: "ONE",
        min_args: 0,
        max_args: 0,
        flags: FnFlags::NONE,
        file_name: None,
        imp: |_, _| Value::Number(1.0),
    });
    assert!(r.get("ONE").is_some());
    let mut w = CellWindow::new(5..7, 0..2);
    for t in ["a", "b", "c", "d"] {
        w.push(t, CellFlags::default());
    }
    assert_eq!(w.get(6, 0).map(|x| x.0), Some("c"));
    assert!(w.get(7, 0).is_none());
}

#[test]
fn coerce_basics() {
    use vg_core::coerce::*;
    let l = Locale::en_us();
    assert_eq!(to_number(&Value::Text("1,234.5".into()), l), Ok(1234.5));
    assert_eq!(
        to_number(&Value::Text("abc".into()), l),
        Err(ErrorKind::Value)
    );
    assert!(num_eq15(0.1 + 0.2, 0.3));
    assert_eq!(
        cmp_values(&Value::Number(9.0), &Value::Text("a".into())),
        std::cmp::Ordering::Less
    );
}
