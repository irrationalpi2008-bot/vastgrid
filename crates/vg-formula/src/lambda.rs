//! LET, LAMBDA and the lambda helper functions (MAP, REDUCE, SCAN, BYROW, BYCOL, MAKEARRAY,
//! ISOMITTED; GROUPBY and PIVOTBY are in `groupby.rs`). These are special forms: their arguments are evaluated lazily with name bindings
//! in scope, so they live in the evaluator rather than in vg-fn.
//!
//! `vg_core::Value` has no lambda variant, so a lambda never flows through ordinary evaluation:
//! it only exists as a [`Bound::Fn`] in a binding position (a LET value, a lambda argument, the
//! lambda argument of a helper, the callee of an invocation). [`Ev::eval_any`] evaluates an
//! expression in such a position. Anywhere else a lambda evaluates to `#CALC!` (Excel shows
//! `#CALC!` for a cell whose result is a lambda).
use crate::eval::{first_of, Ev, R};
use crate::parse::{looks_r1c1, parse_cell_word};
use crate::Expr;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use vg_core::coerce::to_number;
use vg_core::{ArrayVal, ErrorKind, Locale, Value};

/// What a name is bound to.
#[derive(Clone, Debug)]
pub(crate) enum Bound {
    /// An evaluated value or reference (references stay references: `ROWS(x)`, `SUM(x)`).
    Val(R),
    /// A lambda.
    Fn(Rc<Closure>),
    /// A LAMBDA parameter whose argument the caller omitted (`ISOMITTED` is TRUE); reads as
    /// an empty value.
    Omitted,
}

/// One name bound by LET or a LAMBDA parameter.
#[derive(Clone, Debug)]
pub(crate) struct Binding {
    /// Upper-case name without the `_xlpm.` file prefix.
    pub name: String,
    pub val: Bound,
}

/// A lambda value.
#[derive(Debug)]
pub(crate) enum Closure {
    /// `LAMBDA(params..., body)` with the bindings in scope where it was created. The first
    /// `required` parameters must be passed; the rest were written `[name]` and may be left out.
    Lambda {
        params: Vec<String>,
        required: usize,
        body: Expr,
        env: Vec<Binding>,
        /// Where the LAMBDA was written (a defined name's sheet and using cell): its body's
        /// references resolve there wherever it is called.
        home: crate::names::Home,
    },
    /// A worksheet function used as a lambda by name (`BYROW(A1:C3, SUM)`); any arity.
    Builtin(String),
}

impl Closure {
    /// Can the closure be called with `n` arguments?
    pub(crate) fn accepts(&self, n: usize) -> bool {
        match self {
            Closure::Lambda {
                params, required, ..
            } => (*required..=params.len()).contains(&n),
            Closure::Builtin(_) => true,
        }
    }
}

/// Names the evaluator handles itself (not in the vg-fn registry).
const SPECIAL_FORMS: [&str; 21] = [
    "IF",
    "IFS",
    "IFERROR",
    "IFNA",
    "CHOOSE",
    "SWITCH",
    "SINGLE",
    "OFFSET",
    "INDIRECT",
    "ANCHORARRAY",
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
];

/// Maximum number of nested lambda invocations (recursion through a lambda passed to itself).
const MAX_DEPTH: u32 = 1000;
/// Maximum stack used by nested lambda invocations, measured from the outermost one (about 60
/// levels of simple recursion in debug builds, several hundred in release builds; leaves room
/// on a 2 MiB thread stack).
const STACK_BUDGET: usize = 1024 * 1024;
/// Largest MAKEARRAY / helper result (cells).
pub(crate) const MAX_CELLS: u64 = 10_000_000;

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    static BASE: Cell<usize> = const { Cell::new(0) };
}

/// Active lambda invocation (or defined-name evaluation); decrements the depth when dropped.
pub(crate) struct DepthGuard;

impl DepthGuard {
    /// None when the recursion limit or the stack budget is exhausted.
    pub(crate) fn enter() -> Option<DepthGuard> {
        let marker = 0u8;
        let addr = std::hint::black_box(&marker) as *const u8 as usize;
        DEPTH.with(|d| {
            let n = d.get();
            if n == 0 {
                BASE.with(|b| b.set(addr));
            }
            let used = BASE.with(|b| b.get()).saturating_sub(addr);
            if n >= MAX_DEPTH || used > STACK_BUDGET {
                return None;
            }
            d.set(n + 1);
            Some(DepthGuard)
        })
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

fn err(k: ErrorKind) -> Value {
    Value::Error(k)
}

fn verr(k: ErrorKind) -> Bound {
    Bound::Val(R::V(Value::Error(k)))
}

/// True for a worksheet function of `reg` or an evaluator special form.
pub(crate) fn is_function_name(name: &str, reg: &vg_core::Registry) -> bool {
    // Call names are upper-case already (the parser upper-cases them): no allocation then.
    if reg.get(name).is_some() || SPECIAL_FORMS.contains(&name) {
        return true;
    }
    let up = bare(name).to_ascii_uppercase();
    reg.get(&up).is_some() || SPECIAL_FORMS.contains(&up.as_str())
}

/// Strips one ASCII-case-insensitive prefix.
fn strip_ci<'s>(s: &'s str, p: &str) -> Option<&'s str> {
    (s.len() > p.len() && s.is_char_boundary(p.len()) && s[..p.len()].eq_ignore_ascii_case(p))
        .then(|| &s[p.len()..])
}

/// Name without its file prefixes (`_xlpm.x`, `_xlfn.LAMBDA`, `_xleta.SUM`).
pub(crate) fn bare(name: &str) -> &str {
    let mut n = name;
    loop {
        match ["_xlpm.", "_xlfn.", "_xlws.", "_xleta."]
            .iter()
            .find_map(|p| strip_ci(n, p))
        {
            Some(r) => n = r,
            None => return n,
        }
    }
}

/// Does the stored key match the name as written?
fn key_eq(stored: &str, name: &str) -> bool {
    let b = bare(name);
    if b.is_ascii() {
        stored.eq_ignore_ascii_case(b)
    } else {
        stored == b.to_uppercase()
    }
}

/// Key of a valid LET name / LAMBDA parameter, None when `e` is not one. Valid names start with
/// a letter, `_` or `\`, continue with letters, digits, `_` and `.`, and do not read as a cell
/// reference, an R1C1 reference with digits (`R1C1`, `R2`; bare `r` and `c` are allowed, as in
/// Microsoft's `MAKEARRAY(3,3,LAMBDA(r,c,r*c))`) or a boolean.
fn param_name(e: &Expr) -> Option<String> {
    let Expr::Name(n) = e else { return None };
    if n.starts_with('[') {
        return None;
    }
    let b = bare(n);
    let mut chars = b.chars();
    let first = chars.next()?;
    if !(first.is_alphabetic() || first == '_' || first == '\\') {
        return None;
    }
    if !chars.all(|c| c.is_alphanumeric() || c == '_' || c == '.') {
        return None;
    }
    if parse_cell_word(b).is_some()
        || (looks_r1c1(b) && b.bytes().any(|c| c.is_ascii_digit()))
        || b.eq_ignore_ascii_case("TRUE")
        || b.eq_ignore_ascii_case("FALSE")
    {
        return None;
    }
    Some(b.to_uppercase())
}

/// A LAMBDA parameter: its key and whether it is optional (written `[name]`).
fn lambda_param(e: &Expr) -> Option<(String, bool)> {
    match e {
        Expr::Name(n) if n.starts_with('[') => {
            let inner = n.strip_prefix('[')?.strip_suffix(']')?;
            param_name(&Expr::Name(inner.to_string())).map(|k| (k, true))
        }
        e => param_name(e).map(|k| (k, false)),
    }
}

/// Element (r, c) of an array with broadcasting (1-wide axes repeat, else #N/A).
fn elem(a: &ArrayVal, r: u32, c: u32) -> Value {
    let rr = if a.rows == 1 { 0 } else { r };
    let cc = if a.cols == 1 { 0 } else { c };
    if rr < a.rows && cc < a.cols {
        a.data
            .get(rr as usize * a.cols as usize + cc as usize)
            .cloned()
            .unwrap_or(err(ErrorKind::NA))
    } else {
        err(ErrorKind::NA)
    }
}

fn array(rows: u32, cols: u32, data: Vec<Value>) -> R {
    R::V(Value::Array(Arc::new(ArrayVal { rows, cols, data })))
}

pub(crate) fn one(v: Value) -> Bound {
    Bound::Val(R::V(v))
}

impl Ev<'_> {
    /// The binding of `name` in scope (innermost wins).
    fn lookup(&self, name: &str) -> Option<Bound> {
        let scope = self.scope.borrow();
        if scope.is_empty() {
            return None;
        }
        scope
            .iter()
            .rev()
            .find(|b| key_eq(&b.name, name))
            .map(|b| b.val.clone())
    }

    /// Value of a bare name: a LET/LAMBDA binding in scope, else a workbook defined name,
    /// else the data body of the table of that name, else #NAME?. A name bound to a lambda is
    /// `#CALC!` when used as a value.
    pub(crate) fn name_value(&self, name: &str, sc: bool) -> R {
        match self.lookup(name).or_else(|| self.defined_name(name, sc)) {
            Some(b) => to_r(b),
            None => self.table_name(name).unwrap_or(R::V(err(ErrorKind::Name))),
        }
    }

    /// A call of a name that is neither bound nor a function: a defined name whose value is
    /// a lambda (`Double(3)` with `Double` defined as `LAMBDA(x, x*2)`). Unknown names are
    /// #NAME?; calling a name that is not a lambda is its error, else #VALUE!.
    pub(crate) fn call_defined(&self, name: &str, args: &[Expr], sc: bool) -> R {
        match self.defined_name(name, false) {
            None => R::V(err(ErrorKind::Name)),
            Some(Bound::Fn(c)) => to_r(self.apply_exprs(&c, args, sc)),
            Some(Bound::Val(R::V(Value::Error(k)))) => R::V(err(k)),
            Some(_) => R::V(err(ErrorKind::Value)),
        }
    }

    /// A call whose name is bound to a lambda in scope (`LET(f, LAMBDA(x, x+1), f(2))`); None
    /// when the name is not bound or names a worksheet function shadowed by a value binding
    /// (`LET(sum, 1, SUM(sum, 2))`). Calling any other value is its error, else #VALUE!.
    pub(crate) fn call_bound(&self, name: &str, args: &[Expr], sc: bool) -> Option<R> {
        match self.lookup(name)? {
            Bound::Fn(c) => Some(to_r(self.apply_exprs(&c, args, sc))),
            _ if self.is_function(name) => None,
            Bound::Val(R::V(Value::Error(k))) => Some(R::V(err(k))),
            _ => Some(R::V(err(ErrorKind::Value))),
        }
    }

    /// True for a worksheet function or an evaluator special form.
    fn is_function(&self, name: &str) -> bool {
        is_function_name(name, self.reg)
    }

    /// `callee(args)`: invocation of the lambda an expression evaluates to.
    pub(crate) fn invoke(&self, f: &Expr, args: &[Expr], sc: bool) -> R {
        to_r(self.invoke_any(f, args, sc))
    }

    fn invoke_any(&self, f: &Expr, args: &[Expr], sc: bool) -> Bound {
        match self.eval_any(f, false) {
            Bound::Fn(c) => self.apply_exprs(&c, args, sc),
            Bound::Val(R::V(Value::Error(k))) => verr(k),
            _ => verr(ErrorKind::Value),
        }
    }

    /// LET, LAMBDA, MAP, REDUCE, SCAN, BYROW, BYCOL, MAKEARRAY, ISOMITTED, GROUPBY, PIVOTBY.
    pub(crate) fn lambda_form(&self, name: &str, args: &[Expr], sc: bool) -> R {
        match name {
            "LET" => to_r(self.let_any(args, sc)),
            "LAMBDA" => to_r(self.make_lambda(args)),
            "ISOMITTED" => R::V(self.f_isomitted(args)),
            "MAP" => self.f_map(args),
            "REDUCE" => to_r(self.f_reduce(args)),
            "SCAN" => self.f_scan(args),
            "BYROW" => self.f_by(args, true),
            "BYCOL" => self.f_by(args, false),
            "MAKEARRAY" => self.f_makearray(args),
            "GROUPBY" => self.f_groupby(args),
            "PIVOTBY" => self.f_pivotby(args),
            _ => R::V(err(ErrorKind::Name)),
        }
    }

    /// Evaluates an expression that may produce a lambda (a binding position).
    pub(crate) fn eval_any(&self, e: &Expr, sc: bool) -> Bound {
        match e {
            Expr::Name(n) => match self.lookup(n).or_else(|| self.defined_name(n, sc)) {
                Some(b) => b,
                None => {
                    // A bare table name: its data body (`LET(x, Sales, ROWS(x))`).
                    if let Some(r) = self.table_name(n) {
                        return Bound::Val(r);
                    }
                    // Eta-reduced worksheet function: `BYROW(A1:C3, SUM)`.
                    let up = bare(n).to_ascii_uppercase();
                    if self.reg.get(&up).is_some() {
                        Bound::Fn(Rc::new(Closure::Builtin(up)))
                    } else {
                        verr(ErrorKind::Name)
                    }
                }
            },
            Expr::Call { name, args } => {
                if let Some(Bound::Fn(c)) = self.lookup(name) {
                    return self.apply_exprs(&c, args, sc);
                }
                let up = bare(name).to_ascii_uppercase();
                let picked = match up.as_str() {
                    "LAMBDA" => return self.make_lambda(args),
                    "LET" => return self.let_any(args, sc),
                    "IF" => self.pick_if(args),
                    "IFS" => self.pick_ifs(args),
                    "CHOOSE" => self.pick_choose(args),
                    "SWITCH" => self.pick_switch(args),
                    _ => None,
                };
                match picked {
                    Some(Ok(Some(branch))) => self.eval_any(branch, sc),
                    Some(Ok(None)) => Bound::Val(self.eval(e, sc, false)),
                    Some(Err(v)) => one(v),
                    None => Bound::Val(self.eval(e, sc, false)),
                }
            }
            Expr::Invoke(f, args) => self.invoke_any(f, args, sc),
            _ => Bound::Val(self.eval(e, sc, false)),
        }
    }

    /// A scalar value of an expression (first element of an array or multi-cell reference);
    /// None for an array or multi-cell value, which a conditional form lifts elementwise.
    fn single(&self, e: &Expr) -> Option<Value> {
        match self.eval(e, false, false) {
            R::V(Value::Array(a)) => {
                (a.rows == 1 && a.cols == 1).then(|| first_of(Value::Array(a)))
            }
            R::V(v) => Some(v),
            R::Ref(sr) if sr.range.r0 == sr.range.r1 && sr.range.c0 == sr.range.c1 => {
                Some(self.ref_array_full(&sr))
            }
            R::Ref(_) => None,
            R::Union(_) | R::Cube(_) | R::ExtCube(_) => Some(err(ErrorKind::Value)),
        }
    }

    /// The branch of IF(condition, then, [else]) a lambda may come from: Ok(Some(branch)),
    /// Ok(None) when the ordinary evaluation must handle it (array condition, missing branch),
    /// Err(value) for an error or the value of an absent branch.
    fn pick_if<'e>(&self, args: &'e [Expr]) -> Option<Result<Option<&'e Expr>, Value>> {
        if args.is_empty() || args.len() > 3 {
            return None;
        }
        let Some(c) = self.single(&args[0]) else {
            return Some(Ok(None));
        };
        let b = match vg_core::coerce::to_bool(&c) {
            Ok(b) => b,
            Err(k) => return Some(Err(err(k))),
        };
        Some(match args.get(if b { 1 } else { 2 }) {
            None => Err(Value::Bool(false)),
            Some(Expr::Missing) => Err(Value::Number(0.0)),
            Some(x) => Ok(Some(x)),
        })
    }

    /// The selected value expression of IFS(condition1, value1, ...).
    fn pick_ifs<'e>(&self, args: &'e [Expr]) -> Option<Result<Option<&'e Expr>, Value>> {
        if args.len() < 2 || args.len() % 2 != 0 {
            return None;
        }
        for pair in args.chunks(2) {
            let Some(c) = self.single(&pair[0]) else {
                return Some(Ok(None));
            };
            match vg_core::coerce::to_bool(&c) {
                Err(k) => return Some(Err(err(k))),
                Ok(true) => return Some(Ok(Some(&pair[1]))),
                Ok(false) => {}
            }
        }
        Some(Err(err(ErrorKind::NA)))
    }

    /// The selected value expression of CHOOSE(index, value1, ...).
    fn pick_choose<'e>(&self, args: &'e [Expr]) -> Option<Result<Option<&'e Expr>, Value>> {
        if args.len() < 2 {
            return None;
        }
        let Some(i) = self.single(&args[0]) else {
            return Some(Ok(None));
        };
        let i = match to_number(&i, Locale::en_us()) {
            Ok(i) => i.trunc(),
            Err(k) => return Some(Err(err(k))),
        };
        if i < 1.0 || i >= args.len() as f64 {
            return Some(Err(err(ErrorKind::Value)));
        }
        Some(match &args[i as usize] {
            Expr::Missing => Err(Value::Number(0.0)),
            x => Ok(Some(x)),
        })
    }

    /// The selected result expression of SWITCH(expression, value1, result1, ..., [default]).
    fn pick_switch<'e>(&self, args: &'e [Expr]) -> Option<Result<Option<&'e Expr>, Value>> {
        if args.len() < 3 {
            return None;
        }
        let Some(x) = self.single(&args[0]) else {
            return Some(Ok(None));
        };
        if let Value::Error(k) = x {
            return Some(Err(err(k)));
        }
        let rest = &args[1..];
        for k in 0..rest.len() / 2 {
            let Some(v) = self.single(&rest[2 * k]) else {
                return Some(Ok(None));
            };
            if let Value::Error(e) = v {
                return Some(Err(err(e)));
            }
            if crate::eval::compare(&x, &v) == Ok(std::cmp::Ordering::Equal)
                && !matches!(v, Value::Empty)
            {
                return Some(Ok(Some(&rest[2 * k + 1])));
            }
        }
        if rest.len() % 2 == 1 {
            return Some(Ok(rest.last()));
        }
        Some(Err(err(ErrorKind::NA)))
    }

    /// LET(name1, value1, [name2, value2, ...], calculation).
    fn let_any(&self, args: &[Expr], sc: bool) -> Bound {
        if args.len() < 3 || args.len() % 2 == 0 {
            return verr(ErrorKind::Value);
        }
        let n = args.len() / 2;
        let mut names: Vec<String> = Vec::with_capacity(n);
        for i in 0..n {
            match param_name(&args[2 * i]) {
                Some(k) if !names.contains(&k) => names.push(k),
                _ => return verr(ErrorKind::Value),
            }
        }
        let base = self.scope.borrow().len();
        for (i, name) in names.into_iter().enumerate() {
            let val = match &args[2 * i + 1] {
                Expr::Missing => one(Value::Empty),
                e => self.eval_any(e, false),
            };
            self.scope.borrow_mut().push(Binding { name, val });
        }
        let r = self.eval_any(&args[args.len() - 1], sc);
        self.scope.borrow_mut().truncate(base);
        r
    }

    /// LAMBDA(params..., body): a closure over the bindings in scope.
    fn make_lambda(&self, args: &[Expr]) -> Bound {
        let Some((body, ps)) = args.split_last() else {
            return verr(ErrorKind::Value);
        };
        let mut params: Vec<String> = Vec::with_capacity(ps.len());
        let mut required = 0;
        for p in ps {
            match lambda_param(p) {
                // Optional parameters come after the required ones.
                Some((k, opt)) if !params.contains(&k) && (opt || required == params.len()) => {
                    if !opt {
                        required += 1;
                    }
                    params.push(k);
                }
                _ => return verr(ErrorKind::Value),
            }
        }
        Bound::Fn(Rc::new(Closure::Lambda {
            params,
            required,
            body: body.clone(),
            env: self.scope.borrow().clone(),
            home: self.home(),
        }))
    }

    /// Invokes `c` with argument expressions evaluated in the current scope; an omitted
    /// argument binds as [`Bound::Omitted`].
    fn apply_exprs(&self, c: &Closure, args: &[Expr], sc: bool) -> Bound {
        if !c.accepts(args.len()) {
            return verr(ErrorKind::Value);
        }
        let vals = args
            .iter()
            .map(|a| match a {
                Expr::Missing => Bound::Omitted,
                a => self.eval_any(a, false),
            })
            .collect();
        self.apply(c, vals, sc)
    }

    /// Invokes a closure. Fewer arguments than required parameters or more than all parameters
    /// => #VALUE!; too deep recursion => #NUM!.
    pub(crate) fn apply(&self, c: &Closure, vals: Vec<Bound>, sc: bool) -> Bound {
        if !c.accepts(vals.len()) {
            return verr(ErrorKind::Value);
        }
        let Some(_guard) = DepthGuard::enter() else {
            return verr(ErrorKind::Num);
        };
        match c {
            Closure::Lambda {
                params,
                body,
                env,
                home,
                ..
            } => {
                let mut scope = Vec::with_capacity(env.len() + params.len());
                scope.extend(env.iter().cloned());
                // Trailing optional parameters the caller left out are omitted.
                let vals = vals.into_iter().chain(std::iter::repeat(Bound::Omitted));
                scope.extend(params.iter().zip(vals).map(|(p, v)| Binding {
                    name: p.clone(),
                    val: v,
                }));
                if *home != self.home() {
                    // Created by a defined name evaluated elsewhere: run the body there.
                    let sub = self.nested(*home);
                    *sub.scope.borrow_mut() = scope;
                    let r = sub.eval_any(body, sc);
                    self.absorb(&sub);
                    return r;
                }
                let saved = std::mem::replace(&mut *self.scope.borrow_mut(), scope);
                let r = self.eval_any(body, sc);
                *self.scope.borrow_mut() = saved;
                r
            }
            Closure::Builtin(name) => {
                // Bind the values to names no formula can spell and call the function on them.
                let base = self.scope.borrow().len();
                let mut args = Vec::with_capacity(vals.len());
                for (i, v) in vals.into_iter().enumerate() {
                    if let Bound::Omitted = v {
                        args.push(Expr::Missing);
                        continue;
                    }
                    let name = format!("\u{1}{i}");
                    args.push(Expr::Name(name.clone()));
                    self.scope.borrow_mut().push(Binding { name, val: v });
                }
                let call = Expr::Call {
                    name: name.clone(),
                    args,
                };
                let r = self.eval(&call, sc, false);
                self.scope.borrow_mut().truncate(base);
                Bound::Val(r)
            }
        }
    }

    /// The lambda argument of a helper function.
    fn fn_arg(&self, e: &Expr, arity: usize) -> Result<Rc<Closure>, ErrorKind> {
        match self.eval_any(e, false) {
            Bound::Fn(c) if c.accepts(arity) => Ok(c),
            Bound::Val(R::V(Value::Error(k))) => Err(k),
            _ => Err(ErrorKind::Value),
        }
    }

    /// An array argument of a helper function (a scalar is a 1x1 array).
    pub(crate) fn array_arg(&self, e: &Expr) -> Result<Arc<ArrayVal>, ErrorKind> {
        let v = match self.eval_any(e, false) {
            Bound::Val(R::V(v)) => v,
            Bound::Val(R::Ref(sr)) => self.ref_array_full(&sr),
            Bound::Val(R::Union(_) | R::Cube(_) | R::ExtCube(_)) | Bound::Fn(_) => {
                return Err(ErrorKind::Value)
            }
            Bound::Omitted => Value::Empty,
        };
        let a = match v {
            Value::Array(a) => a,
            v => Arc::new(ArrayVal {
                rows: 1,
                cols: 1,
                data: vec![v],
            }),
        };
        if a.rows == 0 || a.cols == 0 || a.data.len() != a.rows as usize * a.cols as usize {
            return Err(ErrorKind::Calc);
        }
        Ok(a)
    }

    /// A single value computed by a lambda for one cell of a helper's result: a 1x1 result is
    /// its element. A larger array or a lambda makes the whole helper #CALC! (nested arrays are
    /// not supported).
    pub(crate) fn cell_of(&self, b: Bound) -> Result<Value, ErrorKind> {
        let v = match b {
            Bound::Val(R::V(v)) => v,
            Bound::Val(R::Ref(sr)) => self.ref_array_full(&sr),
            Bound::Val(R::Union(_) | R::Cube(_) | R::ExtCube(_)) => {
                return Ok(err(ErrorKind::Value))
            }
            Bound::Fn(_) => return Err(ErrorKind::Calc),
            Bound::Omitted => Value::Empty,
        };
        match v {
            Value::Array(a) if a.rows == 1 && a.cols == 1 => {
                Ok(a.data.first().cloned().unwrap_or(Value::Empty))
            }
            Value::Array(_) => Err(ErrorKind::Calc),
            v => Ok(v),
        }
    }

    /// A whole-number scalar argument (MAKEARRAY's rows/cols).
    pub(crate) fn count_arg(&self, e: &Expr) -> Result<f64, ErrorKind> {
        let v = match self.eval_any(e, false) {
            Bound::Val(R::V(v)) => first_of(v),
            Bound::Val(R::Ref(sr)) => first_of(self.ref_array_full(&sr)),
            Bound::Val(R::Union(_) | R::Cube(_) | R::ExtCube(_)) | Bound::Fn(_) => {
                return Err(ErrorKind::Value)
            }
            Bound::Omitted => Value::Empty,
        };
        to_number(&v, Locale::en_us()).map(f64::trunc)
    }

    /// ISOMITTED(param): TRUE when the argument of a LAMBDA parameter was omitted.
    fn f_isomitted(&self, args: &[Expr]) -> Value {
        match args {
            [Expr::Name(n)] => match self.lookup(n) {
                Some(Bound::Omitted) => Value::Bool(true),
                Some(_) => Value::Bool(false),
                None => err(ErrorKind::Name),
            },
            [Expr::Missing] => Value::Bool(true),
            [_] => Value::Bool(false),
            _ => err(ErrorKind::Value),
        }
    }

    /// MAP(array1, [array2, ...], lambda): elementwise; arrays of different sizes broadcast
    /// like operators (1-wide axes repeat, missing elements are #N/A).
    fn f_map(&self, args: &[Expr]) -> R {
        let Some((f, arrs)) = args.split_last() else {
            return R::V(err(ErrorKind::Value));
        };
        if arrs.is_empty() {
            return R::V(err(ErrorKind::Value));
        }
        let res = (|| -> Result<R, ErrorKind> {
            let mut arrays = Vec::with_capacity(arrs.len());
            for a in arrs {
                arrays.push(self.array_arg(a)?);
            }
            let c = self.fn_arg(f, arrays.len())?;
            let rows = arrays.iter().map(|a| a.rows).max().unwrap_or(1);
            let cols = arrays.iter().map(|a| a.cols).max().unwrap_or(1);
            if rows as u64 * cols as u64 > MAX_CELLS {
                return Err(ErrorKind::Num);
            }
            let mut data = Vec::with_capacity(rows as usize * cols as usize);
            for r in 0..rows {
                for col in 0..cols {
                    let vals = arrays.iter().map(|a| one(elem(a, r, col))).collect();
                    data.push(self.cell_of(self.apply(&c, vals, false))?);
                }
            }
            Ok(array(rows, cols, data))
        })();
        res.unwrap_or_else(|k| R::V(err(k)))
    }

    /// Initial accumulator, array and lambda of REDUCE / SCAN (`[initial], array, lambda`).
    fn fold_args(&self, args: &[Expr]) -> Result<(Bound, Arc<ArrayVal>, Rc<Closure>), ErrorKind> {
        let (init, arr, f) = match args {
            [arr, f] => (None, arr, f),
            [init, arr, f] => (Some(init), arr, f),
            _ => return Err(ErrorKind::Value),
        };
        // An omitted initial value is an omitted argument: ISOMITTED(acc) is TRUE on the first
        // call and it reads as empty (0 in arithmetic).
        let acc = match init {
            None | Some(Expr::Missing) => Bound::Omitted,
            Some(e) => self.eval_any(e, false),
        };
        let a = self.array_arg(arr)?;
        let c = self.fn_arg(f, 2)?;
        Ok((acc, a, c))
    }

    /// REDUCE([initial], array, lambda(accumulator, value)): the final accumulator.
    fn f_reduce(&self, args: &[Expr]) -> Bound {
        let (mut acc, a, c) = match self.fold_args(args) {
            Ok(x) => x,
            Err(k) => return verr(k),
        };
        for v in a.data.iter() {
            acc = self.apply(&c, vec![acc, one(v.clone())], false);
        }
        acc
    }

    /// SCAN([initial], array, lambda(accumulator, value)): every intermediate accumulator, in
    /// the shape of `array`.
    fn f_scan(&self, args: &[Expr]) -> R {
        let (mut acc, a, c) = match self.fold_args(args) {
            Ok(x) => x,
            Err(k) => return R::V(err(k)),
        };
        let mut data = Vec::with_capacity(a.data.len());
        for v in a.data.iter() {
            acc = self.apply(&c, vec![acc, one(v.clone())], false);
            match self.cell_of(acc.clone()) {
                Ok(v) => data.push(v),
                Err(k) => return R::V(err(k)),
            }
        }
        array(a.rows, a.cols, data)
    }

    /// BYROW(array, lambda(row)) / BYCOL(array, lambda(column)): one value per row (column).
    fn f_by(&self, args: &[Expr], by_row: bool) -> R {
        let [arr, f] = args else {
            return R::V(err(ErrorKind::Value));
        };
        let res = (|| -> Result<R, ErrorKind> {
            let a = self.array_arg(arr)?;
            let c = self.fn_arg(f, 1)?;
            let (n, len) = if by_row {
                (a.rows, a.cols)
            } else {
                (a.cols, a.rows)
            };
            let mut data = Vec::with_capacity(n as usize);
            for i in 0..n {
                let slice: Vec<Value> = (0..len)
                    .map(|j| {
                        if by_row {
                            elem(&a, i, j)
                        } else {
                            elem(&a, j, i)
                        }
                    })
                    .collect();
                let (rows, cols) = if by_row { (1, len) } else { (len, 1) };
                let part = Value::Array(Arc::new(ArrayVal {
                    rows,
                    cols,
                    data: slice,
                }));
                data.push(self.cell_of(self.apply(&c, vec![one(part)], false))?);
            }
            Ok(if by_row {
                array(n, 1, data)
            } else {
                array(1, n, data)
            })
        })();
        res.unwrap_or_else(|k| R::V(err(k)))
    }

    /// MAKEARRAY(rows, cols, lambda(row, col)) with 1-based indices.
    fn f_makearray(&self, args: &[Expr]) -> R {
        let [re, ce, f] = args else {
            return R::V(err(ErrorKind::Value));
        };
        let res = (|| -> Result<R, ErrorKind> {
            let rows = self.count_arg(re)?;
            let cols = self.count_arg(ce)?;
            if rows < 1.0 || cols < 1.0 {
                return Err(ErrorKind::Value);
            }
            if rows * cols > MAX_CELLS as f64 {
                return Err(ErrorKind::Num);
            }
            let c = self.fn_arg(f, 2)?;
            let (rows, cols) = (rows as u32, cols as u32);
            let mut data = Vec::with_capacity(rows as usize * cols as usize);
            for r in 1..=rows {
                for col in 1..=cols {
                    let vals = vec![one(Value::Number(r as f64)), one(Value::Number(col as f64))];
                    data.push(self.cell_of(self.apply(&c, vals, false))?);
                }
            }
            Ok(array(rows, cols, data))
        })();
        res.unwrap_or_else(|k| R::V(err(k)))
    }
}

/// A binding as an evaluation result: a lambda is #CALC!, an omitted argument is empty.
fn to_r(b: Bound) -> R {
    match b {
        Bound::Val(r) => r,
        Bound::Fn(_) => R::V(err(ErrorKind::Calc)),
        Bound::Omitted => R::V(Value::Empty),
    }
}

/// How a name no LET/LAMBDA binds fares as a workbook defined name: None when there is no
/// such defined name, else whether the engine can calculate its definition.
pub(crate) type DefinedCheck<'a> = &'a dyn Fn(&str) -> Option<Result<(), crate::Unsupported>>;

/// The first construct of `e` the evaluator cannot calculate (see [`crate::Unsupported`]):
/// a name that no LET/LAMBDA of the formula binds and that is not a defined name `defined`
/// accepts, a function that is neither registered, nor a special form, nor a defined name
/// (add-in, cube, web and pivot functions), a range between references on different sheets,
/// or a reference operator (range, intersection, union) applied to a 3D reference. Scoping is
/// approximated: a name bound anywhere in the formula counts as bound.
pub(crate) fn unsupported_in(
    e: &Expr,
    reg: &vg_core::Registry,
    defined: DefinedCheck<'_>,
) -> Option<crate::Unsupported> {
    let mut bound: Vec<String> = Vec::new();
    collect_bindings(e, &mut bound);
    let mut out = None;
    check(e, reg, &bound, defined, &mut out);
    out
}

/// Names of `e` that may be workbook defined names: bare names and calls of names that are
/// neither functions nor special forms (LET/LAMBDA names included: a superset).
pub(crate) fn names_in<'e>(e: &'e Expr, reg: &vg_core::Registry, out: &mut Vec<&'e str>) {
    let mut st = vec![e];
    while let Some(e) = st.pop() {
        match e {
            Expr::Name(n) => out.push(n),
            Expr::Call { name, args } => {
                if !is_function_name(name, reg) {
                    out.push(name);
                }
                st.extend(args.iter());
            }
            Expr::Unary(_, x) | Expr::Percent(x) => st.push(x),
            Expr::Binary(_, a, b) => {
                st.push(a);
                st.push(b);
            }
            Expr::Array(rows) => st.extend(rows.iter().flatten()),
            Expr::Invoke(f, args) => {
                st.push(f);
                st.extend(args.iter());
            }
            _ => {}
        }
    }
}

/// Names the LETs and LAMBDAs of `e` bind.
fn collect_bindings(e: &Expr, out: &mut Vec<String>) {
    match e {
        Expr::Call { name, args } => {
            match bare(name).to_ascii_uppercase().as_str() {
                // LET(name1, value1, ..., calculation)
                "LET" => {
                    for (i, a) in args.iter().enumerate() {
                        if i % 2 == 0 && i + 1 < args.len() {
                            out.extend(param_name(a));
                        }
                    }
                }
                // LAMBDA(param1, ..., calculation)
                "LAMBDA" => {
                    for a in args.iter().take(args.len().saturating_sub(1)) {
                        out.extend(lambda_param(a).map(|p| p.0));
                    }
                }
                _ => {}
            }
            args.iter().for_each(|a| collect_bindings(a, out));
        }
        Expr::Unary(_, a) | Expr::Percent(a) => collect_bindings(a, out),
        Expr::Binary(_, a, b) => {
            collect_bindings(a, out);
            collect_bindings(b, out);
        }
        Expr::Array(rows) => rows.iter().flatten().for_each(|a| collect_bindings(a, out)),
        Expr::Invoke(f, args) => {
            collect_bindings(f, out);
            args.iter().for_each(|a| collect_bindings(a, out));
        }
        _ => {}
    }
}

/// Checks the arguments of a call of `name`. A worksheet function passed by name where a
/// lambda is expected (`BYROW(A1:B2, SUM)`, `GROUPBY(A2:A9, B2:B9, HSTACK(SUM, MAX))`) is
/// calculable unless a LET/LAMBDA or defined name of that name shadows it. `in_agg` is set for
/// HSTACK/VSTACK in the function position of GROUPBY or PIVOTBY.
fn check_args(
    name: &str,
    args: &[Expr],
    in_agg: bool,
    reg: &vg_core::Registry,
    bound: &[String],
    defined: DefinedCheck<'_>,
    out: &mut Option<crate::Unsupported>,
) {
    let up = bare(name).to_ascii_uppercase();
    let takes = in_agg
        || matches!(
            up.as_str(),
            "MAP" | "REDUCE" | "SCAN" | "BYROW" | "BYCOL" | "MAKEARRAY" | "GROUPBY" | "PIVOTBY"
        );
    for a in args {
        if out.is_some() {
            return;
        }
        match a {
            Expr::Name(n)
                if takes
                    && !bound.iter().any(|b| key_eq(b, n))
                    && defined(n).is_none()
                    && reg.get(&bare(n).to_ascii_uppercase()).is_some() => {}
            Expr::Call {
                name: inner,
                args: inner_args,
            } if matches!(up.as_str(), "GROUPBY" | "PIVOTBY")
                && matches!(
                    bare(inner).to_ascii_uppercase().as_str(),
                    "HSTACK" | "VSTACK"
                ) =>
            {
                check_args(inner, inner_args, true, reg, bound, defined, out)
            }
            a => check(a, reg, bound, defined, out),
        }
    }
}

fn check(
    e: &Expr,
    reg: &vg_core::Registry,
    bound: &[String],
    defined: DefinedCheck<'_>,
    out: &mut Option<crate::Unsupported>,
) {
    if out.is_some() {
        return;
    }
    let is_bound = |n: &str| {
        let n = n
            .strip_prefix('[')
            .and_then(|x| x.strip_suffix(']'))
            .unwrap_or(n);
        bound.iter().any(|b| key_eq(b, n))
    };
    match e {
        Expr::Name(n) => {
            if !is_bound(n) {
                match defined(n) {
                    None => *out = Some(crate::Unsupported::DefinedName),
                    Some(Err(u)) => *out = Some(u),
                    Some(Ok(())) => {}
                }
            }
        }
        Expr::Call { name, args } => {
            if !(is_bound(name) || is_function_name(name, reg)) {
                match defined(name) {
                    None => {
                        *out = Some(crate::Unsupported::Function);
                        return;
                    }
                    Some(Err(u)) => {
                        *out = Some(u);
                        return;
                    }
                    Some(Ok(())) => {}
                }
            }
            check_args(name, args, false, reg, bound, defined, out);
        }
        Expr::Unary(_, a) | Expr::Percent(a) => check(a, reg, bound, defined, out),
        Expr::Binary(op, a, b) => {
            let is_3d = |e: &Expr| matches!(e, Expr::Ref(r) if r.is_3d());
            let ref_op = matches!(
                op,
                crate::BinOp::Range | crate::BinOp::Intersect | crate::BinOp::Union
            );
            if ref_op && (is_3d(a) || is_3d(b)) {
                // A reference operator applied to a 3D reference.
                *out = Some(crate::Unsupported::Reference);
                return;
            }
            match (op, &**a, &**b) {
                // `S1!A1:S2!B2`, and `x:S2!A1` (the name x, a range, S2!A1).
                (crate::BinOp::Range, Expr::Ref(x), Expr::Ref(y)) if x.sheet != y.sheet => {
                    *out = Some(crate::Unsupported::Reference);
                    return;
                }
                (crate::BinOp::Range, Expr::Name(n), Expr::Ref(y))
                    if y.sheet.is_some() && !is_bound(n) =>
                {
                    *out = Some(crate::Unsupported::Reference);
                    return;
                }
                _ => {}
            }
            check(a, reg, bound, defined, out);
            check(b, reg, bound, defined, out);
        }
        Expr::Array(rows) => rows
            .iter()
            .flatten()
            .for_each(|a| check(a, reg, bound, defined, out)),
        Expr::Invoke(f, args) => {
            check(f, reg, bound, defined, out);
            args.iter().for_each(|a| check(a, reg, bound, defined, out));
        }
        _ => {}
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use vg_core::{Cancel, CellProvider, CellRange, CellRef, DateSystem, SheetId};

    /// A sheet whose cells A1:A3 hold 1, 2, 3.
    pub(crate) struct Col;

    impl CellProvider for Col {
        fn value(&self, _s: SheetId, at: CellRef) -> Value {
            if at.col == 0 && at.row < 3 {
                Value::Number(at.row as f64 + 1.0)
            } else {
                Value::Empty
            }
        }
        fn scan(
            &self,
            s: SheetId,
            r: CellRange,
            _c: &Cancel,
            f: &mut dyn FnMut(CellRef, &Value) -> bool,
        ) -> vg_core::Result<()> {
            if r.c0 == 0 {
                for row in r.r0..=r.r1.min(2) {
                    let at = CellRef { row, col: 0 };
                    if !f(at, &self.value(s, at)) {
                        break;
                    }
                }
            }
            Ok(())
        }
        fn used_range(&self, _s: SheetId) -> CellRange {
            CellRange {
                r0: 0,
                c0: 0,
                r1: 2,
                c1: 0,
            }
        }
        fn sheet_id(&self, _name: &str) -> Option<SheetId> {
            None
        }
        fn date_system(&self) -> DateSystem {
            DateSystem::Y1900
        }
    }

    fn ev(src: &str) -> Value {
        let reg = vg_fn::default_registry();
        crate::eval_standalone(src, &Col, &reg)
    }

    fn dynamic(src: &str) -> Value {
        let reg = vg_fn::default_registry();
        let env = crate::EvalEnv {
            sheet: SheetId(0),
            at: CellRef { row: 9, col: 9 },
            now: Some(45000.0),
            rand: Some(0.5),
        };
        crate::eval_dynamic(src, &Col, &reg, &env)
    }

    fn n(x: f64) -> Value {
        Value::Number(x)
    }

    fn e(k: ErrorKind) -> Value {
        Value::Error(k)
    }

    #[test]
    fn names() {
        assert_eq!(bare("_xlpm.x"), "x");
        assert_eq!(bare("_XLFN._XLWS.SORT"), "SORT");
        assert_eq!(bare("_xleta.SUM"), "SUM");
        assert_eq!(bare("_xlpm."), "_xlpm.");
        assert!(key_eq("ÄB", "äb"));
        assert!(key_eq("X", "_xlpm.x"));
        let name = |s: &str| param_name(&Expr::Name(s.into()));
        assert_eq!(name("total_x"), Some("TOTAL_X".into()));
        assert_eq!(name("_xlpm.rate"), Some("RATE".into()));
        assert_eq!(name("r"), Some("R".into()));
        assert_eq!(name("XFD1"), None);
        assert_eq!(name("R2C3"), None);
        assert_eq!(name("true"), None);
        assert_eq!(name("a?"), None);
        assert_eq!(name("1a"), None);
        assert_eq!(param_name(&Expr::Num(1.0)), None);
    }

    #[test]
    fn let_and_lambda() {
        assert_eq!(ev("LET(x,2,y,x+1,x*y)"), n(6.0));
        assert_eq!(ev("LET(x,A1:A3,SUM(x))"), n(6.0));
        assert_eq!(ev("LET(x,A1:A3,ROWS(x)+COLUMNS(x))"), n(4.0));
        assert_eq!(ev("LET(f,LAMBDA(x,y,x*y),f(3,4))"), n(12.0));
        assert_eq!(ev("LAMBDA(x,x+1)(5)"), n(6.0));
        assert_eq!(ev("LAMBDA(x,LAMBDA(y,x-y))(10)(3)"), n(7.0));
        assert_eq!(ev("LET(f,LAMBDA(x,LAMBDA(y,x-y)),g,f(10),g(4))"), n(6.0));
        assert_eq!(ev("LAMBDA(5)()"), n(5.0));
        assert_eq!(ev("LET(x,1,LAMBDA(x))"), e(ErrorKind::Calc));
        assert_eq!(ev("LAMBDA(x,x)()"), e(ErrorKind::Value));
        assert_eq!(ev("LAMBDA(x,x,x)(1,2)"), e(ErrorKind::Value));
        assert_eq!(ev("LAMBDA()"), e(ErrorKind::Value));
        assert_eq!(ev("(1)(2)"), e(ErrorKind::Value));
        assert_eq!(ev("(#N/A)(2)"), e(ErrorKind::NA));
        assert_eq!(ev("LET(x,5,x(1))"), e(ErrorKind::Value));
        assert_eq!(ev("LET(x,#N/A,x(1))"), e(ErrorKind::NA));
        assert_eq!(ev("LET(if,1,IF(if,2,3))"), n(2.0));
        // A LET name shadows nothing when it is not a lambda: SUM stays the function.
        assert_eq!(ev("LET(sum,1,SUM(sum,2))"), n(3.0));
        assert_eq!(ev("LET(x,1,x+LET(x,10,x)+x)"), n(12.0));
        // Bindings never leak out of their LET or lambda.
        assert_eq!(ev("LET(x,1,x)+IFERROR(x,100)"), n(101.0));
        assert_eq!(ev("LAMBDA(q,q)(1)+IFERROR(q,100)"), n(101.0));
    }

    #[test]
    fn optional_parameters() {
        let f = "LAMBDA(x,[y],[z],IF(ISOMITTED(y),0,y)+IF(ISOMITTED(z),0,z)+x)";
        assert_eq!(ev(&format!("{f}(1)")), n(1.0));
        assert_eq!(ev(&format!("{f}(1,2)")), n(3.0));
        assert_eq!(ev(&format!("{f}(1,,3)")), n(4.0));
        assert_eq!(ev(&format!("{f}(1,2,3)")), n(6.0));
        assert_eq!(ev(&format!("{f}()")), e(ErrorKind::Value));
        assert_eq!(ev(&format!("{f}(1,2,3,4)")), e(ErrorKind::Value));
        assert_eq!(ev("LAMBDA([x],x,1)(1,2)"), e(ErrorKind::Value));
        assert_eq!(ev("LAMBDA([A1],1)()"), e(ErrorKind::Value));
        assert_eq!(ev("LAMBDA([x],[_xlpm.x],1)()"), e(ErrorKind::Value));
        assert_eq!(ev("LET([x],1,2)"), e(ErrorKind::Value));
        // Outside a LAMBDA's parameters `[x]` is a structured reference (here outside every
        // table).
        assert_eq!(ev("[x]"), e(ErrorKind::Ref));
        // Helpers accept a lambda whose extra parameters are optional.
        assert_eq!(ev("REDUCE(0,A1:A3,LAMBDA(a,b,[c],a+b))"), n(6.0));
        assert_eq!(ev("MAKEARRAY(1,1,LAMBDA(r,[c],[d],r))"), n(1.0));
        assert_eq!(ev("MAP(A1:A3,LAMBDA(a,b,a))"), e(ErrorKind::Value));
    }

    #[test]
    fn lambdas_through_conditionals() {
        assert_eq!(ev("LET(f,IF(A1=1,LAMBDA(x,x),LAMBDA(x,-x)),f(5))"), n(5.0));
        // An array condition is evaluated elementwise, which cannot yield a lambda: f is a
        // value, and calling a value is #VALUE!.
        assert_eq!(
            ev("LET(f,IF(A1:A3>9,LAMBDA(x,x)),f(5))"),
            e(ErrorKind::Value)
        );
        assert_eq!(ev("LET(f,IF(FALSE,LAMBDA(x,x)),f)"), Value::Bool(false));
        assert_eq!(ev("LET(f,IF(FALSE,LAMBDA(x,x),),f)"), n(0.0));
        assert_eq!(ev("LET(f,IF(\"x\",LAMBDA(x,x)),f)"), e(ErrorKind::Value));
        assert_eq!(ev("IFS(FALSE,LAMBDA(x,x))(1)"), e(ErrorKind::NA));
        assert_eq!(
            ev("CHOOSE(3,LAMBDA(x,x),LAMBDA(x,x))(1)"),
            e(ErrorKind::Value)
        );
        assert_eq!(ev("CHOOSE(A1,LAMBDA(x,x+1))(1)"), n(2.0));
        assert_eq!(ev("SWITCH(2,1,LAMBDA(x,1),LAMBDA(x,9))(0)"), n(9.0));
        assert_eq!(ev("SWITCH(#N/A,1,LAMBDA(x,1))(0)"), e(ErrorKind::NA));
        assert_eq!(
            ev("SWITCH(3,1,LAMBDA(x,1),2,LAMBDA(x,2))(0)"),
            e(ErrorKind::NA)
        );
        // Non-lambda branches still evaluate normally.
        assert_eq!(ev("LET(v,IF(TRUE,A1:A3),SUM(v))"), n(6.0));
        assert_eq!(ev("LET(v,CHOOSE(2,1,A1:A3),ROWS(v))"), n(3.0));
    }

    #[test]
    fn omitted_and_eta() {
        assert_eq!(ev("LAMBDA(a,b,ISOMITTED(b))(1,)"), Value::Bool(true));
        assert_eq!(ev("LAMBDA(a,b,ISOMITTED(a))(1,)"), Value::Bool(false));
        assert_eq!(ev("ISOMITTED(1)"), Value::Bool(false));
        assert_eq!(ev("ISOMITTED(1,2)"), e(ErrorKind::Value));
        assert_eq!(ev("LET(f,SUM,f(1,2,3))"), n(6.0));
        assert_eq!(ev("REDUCE(0,A1:A3,MAX)"), n(3.0));
        assert_eq!(
            ev("REDUCE(,A1:A3,LAMBDA(a,b,IF(ISOMITTED(a),b*10,a+b)))"),
            n(15.0)
        );
        assert_eq!(ev("LET(f,NOSUCHFN,f(1))"), e(ErrorKind::Name));
    }

    #[test]
    fn helpers() {
        let arr = |rows, cols, data: Vec<f64>| {
            Value::Array(Arc::new(ArrayVal {
                rows,
                cols,
                data: data.into_iter().map(Value::Number).collect(),
            }))
        };
        assert_eq!(
            dynamic("MAP(A1:A3,LAMBDA(x,x*x))"),
            arr(3, 1, vec![1., 4., 9.])
        );
        assert_eq!(
            dynamic("SCAN(0,A1:A3,LAMBDA(a,b,a+b))"),
            arr(3, 1, vec![1., 3., 6.])
        );
        assert_eq!(dynamic("BYCOL(A1:A3,LAMBDA(c,SUM(c)))"), n(6.0));
        assert_eq!(
            dynamic("BYROW(A1:A3,LAMBDA(r,r+1))"),
            arr(3, 1, vec![2., 3., 4.])
        );
        assert_eq!(
            dynamic("MAKEARRAY(1,2,LAMBDA(r,c,c))"),
            arr(1, 2, vec![1., 2.])
        );
        assert_eq!(
            dynamic("MAKEARRAY(1,1,LAMBDA(r,c,LAMBDA(x,x)))"),
            e(ErrorKind::Calc)
        );
        assert_eq!(dynamic("MAP(A1:A3,A1:A3)"), e(ErrorKind::Value));
        assert_eq!(dynamic("MAP(LAMBDA(x,x))"), e(ErrorKind::Value));
        assert_eq!(dynamic("MAP((A1,A2),LAMBDA(x,x))"), e(ErrorKind::Value));
        assert_eq!(
            dynamic("REDUCE(0,{1,2},LAMBDA(a,b,LAMBDA(x,x)))"),
            e(ErrorKind::Calc)
        );
        // Legacy (non-spilling) evaluation keeps the first element.
        assert_eq!(ev("MAP({5,6},LAMBDA(x,x+1))"), n(6.0));
    }

    /// Unbounded recursion through a self-applied lambda ends in #NUM! instead of overflowing
    /// a 2 MiB thread stack (the default for spawned threads and tests), even in debug builds.
    #[test]
    fn deep_recursion_is_bounded() {
        let h = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(|| {
                let deep = ev("LET(f,LAMBDA(g,n,IF(n=0,0,1+g(g,n-1))),f(f,1000000))");
                let nested =
                    ev("LET(f,LAMBDA(g,n,IF(n=0,0,1+SUM(IF(TRUE,MAX(g(g,n-1)))))),f(f,1000000))");
                let ok = ev("LET(f,LAMBDA(g,n,IF(n=0,0,1+g(g,n-1))),f(f,20))");
                let map = ev("LET(f,LAMBDA(g,n,IF(n=0,0,MAP(n,LAMBDA(k,1+g(g,k-1))))),f(f,1E6))");
                (deep, nested, ok, map)
            })
            .expect("spawn");
        let (deep, nested, ok, map) = h.join().expect("no stack overflow");
        assert_eq!(deep, e(ErrorKind::Num));
        assert_eq!(nested, e(ErrorKind::Num));
        assert_eq!(ok, n(20.0));
        assert_eq!(map, e(ErrorKind::Num));
        assert_eq!(DEPTH.with(Cell::get), 0);
    }
}
