//! Test double for unit tests of the function families: an in-memory `EvalCtx` plus helpers
//! to build arguments and call registered functions by name.
#![allow(dead_code)]
use std::collections::BTreeMap;
use std::sync::Arc;
use vg_core::{
    parse_a1, Arg, ArrayVal, CallCtx, CellRange, CellRef, DateSystem, ErrorKind, EvalCtx, Locale,
    SheetId, SheetRange, Value,
};

/// In-memory sheet(s). `cur` is the cell being evaluated (default Sheet 0, J100... set by tests).
pub struct Mock {
    pub cells: BTreeMap<(u32, u64, u32), Value>,
    pub cur: (SheetId, CellRef),
    pub now: f64,
    /// Formula text (without `=`) of cells on sheet 0, as `(row, col)`.
    pub formulas: BTreeMap<(u64, u32), String>,
}

impl Default for Mock {
    fn default() -> Self {
        Mock {
            cells: BTreeMap::new(),
            cur: (SheetId(0), CellRef { row: 99, col: 9 }),
            // 2024-03-15 12:00:00
            now: 45366.5,
            formulas: BTreeMap::new(),
        }
    }
}

impl Mock {
    pub fn new() -> Self {
        Self::default()
    }
    /// Sets "A1" (sheet 0) to `v`.
    pub fn set(&mut self, a1: &str, v: Value) -> &mut Self {
        let p = parse_a1(a1).expect("bad A1");
        self.cells.insert((0, p.row, p.col), v);
        self
    }
    /// Marks "A1" (sheet 0) as holding the formula `text` (no leading `=`).
    pub fn formula(&mut self, a1: &str, text: &str) -> &mut Self {
        let p = parse_a1(a1).expect("bad A1");
        self.formulas.insert((p.row, p.col), text.to_string());
        self
    }
    /// Fills a column starting at `a1` downwards.
    pub fn col(&mut self, a1: &str, vals: Vec<Value>) -> &mut Self {
        let p = parse_a1(a1).expect("bad A1");
        for (i, v) in vals.into_iter().enumerate() {
            self.cells.insert((0, p.row + i as u64, p.col), v);
        }
        self
    }
    /// Fills a row starting at `a1` to the right.
    pub fn row(&mut self, a1: &str, vals: Vec<Value>) -> &mut Self {
        let p = parse_a1(a1).expect("bad A1");
        for (i, v) in vals.into_iter().enumerate() {
            self.cells.insert((0, p.row, p.col + i as u32), v);
        }
        self
    }
    /// Calls the registered function `name` with `args`.
    pub fn call(&self, name: &str, args: &[Arg]) -> Value {
        let reg = crate::default_registry();
        let spec = reg
            .get(name)
            .unwrap_or_else(|| panic!("{name} not registered"));
        assert!(
            args.len() >= spec.min_args as usize
                && (spec.max_args == 255 || args.len() <= spec.max_args as usize),
            "{name}: bad arg count {}",
            args.len()
        );
        (spec.imp)(&CallCtx { ctx: self }, args)
    }
}

impl EvalCtx for Mock {
    fn now_serial(&self) -> f64 {
        self.now
    }
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }
    fn locale(&self) -> &Locale {
        Locale::en_us()
    }
    fn current(&self) -> (SheetId, CellRef) {
        self.cur
    }
    fn value(&self, sheet: SheetId, at: CellRef) -> Value {
        self.cells
            .get(&(sheet.0, at.row, at.col))
            .cloned()
            .unwrap_or(Value::Empty)
    }
    fn scan(&self, range: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool) {
        let r = range.range;
        for (&(s, row, col), v) in self.cells.range((range.sheet.0, r.r0, 0)..) {
            if s != range.sheet.0 || row > r.r1 {
                break;
            }
            if col < r.c0 || col > r.c1 || matches!(v, Value::Empty) {
                continue;
            }
            if !f(CellRef { row, col }, v) {
                return;
            }
        }
    }
    fn used_range(&self, sheet: SheetId) -> CellRange {
        let mut it = self.cells.keys().filter(|k| k.0 == sheet.0);
        let Some(&(_, r, c)) = it.next() else {
            return CellRange {
                r0: 0,
                c0: 0,
                r1: 0,
                c1: 0,
            };
        };
        let (mut r0, mut r1, mut c0, mut c1) = (r, r, c, c);
        for &(_, r, c) in it {
            r0 = r0.min(r);
            r1 = r1.max(r);
            c0 = c0.min(c);
            c1 = c1.max(c);
        }
        CellRange { r0, c0, r1, c1 }
    }
    fn rand(&self) -> f64 {
        0.5
    }
    fn cancelled(&self) -> bool {
        false
    }
    fn formula_text(&self, sheet: SheetId, at: CellRef) -> Option<String> {
        if sheet.0 == 0 {
            self.formulas.get(&(at.row, at.col)).cloned()
        } else {
            None
        }
    }
}

pub fn n(x: f64) -> Arg {
    Arg::Val(Value::Number(x))
}
pub fn t(s: &str) -> Arg {
    Arg::Val(Value::Text(Arc::from(s)))
}
pub fn b(x: bool) -> Arg {
    Arg::Val(Value::Bool(x))
}
pub fn e(k: ErrorKind) -> Arg {
    Arg::Val(Value::Error(k))
}
pub fn vn(x: f64) -> Value {
    Value::Number(x)
}
pub fn vt(s: &str) -> Value {
    Value::Text(Arc::from(s))
}
pub fn ve(k: ErrorKind) -> Value {
    Value::Error(k)
}
/// Reference argument on sheet 0: "A1:B3", "A1", "A:A" (whole column => rows 0..=1048575).
pub fn r(spec: &str) -> Arg {
    let (a, b) = spec.split_once(':').unwrap_or((spec, spec));
    let range = if a.chars().all(|c| c.is_ascii_alphabetic()) {
        let c0 = vg_core::parse_col_name(a).expect("col");
        let c1 = vg_core::parse_col_name(b).expect("col");
        CellRange {
            r0: 0,
            c0,
            r1: 1_048_575,
            c1,
        }
    } else {
        CellRange::new(parse_a1(a).expect("a1"), parse_a1(b).expect("a1"))
    };
    Arg::Ref(SheetRange {
        sheet: SheetId(0),
        range,
    })
}
/// Inline array argument, rows of values.
pub fn arr(rows: Vec<Vec<Value>>) -> Arg {
    Arg::Val(arrv(rows))
}
pub fn arrv(rows: Vec<Vec<Value>>) -> Value {
    let r = rows.len() as u32;
    let c = rows.first().map_or(0, Vec::len) as u32;
    Value::Array(Arc::new(ArrayVal {
        rows: r,
        cols: c,
        data: rows.into_iter().flatten().collect(),
    }))
}
/// Asserts a numeric result within 1e-9 relative.
#[track_caller]
pub fn assert_num(v: Value, want: f64) {
    match v {
        Value::Number(x) => assert!(
            (x - want).abs() <= 1e-9 * want.abs().max(1.0),
            "got {x}, want {want}"
        ),
        other => panic!("got {other:?}, want {want}"),
    }
}
