//! The `_xlpm.` prefix Excel writes on LET and LAMBDA parameter names.
//!
//! Files hold `_xlfn.LET(_xlpm.x,1,_xlpm.x+1)`; the document keeps what the user types
//! (`LET(x,1,x+1)`). [`strip_params`] removes the prefix on load and [`prefix_params`] puts it
//! back on save, by scope: a LET name is visible in the values after it and in the result, a
//! LAMBDA parameter in its body (so it also covers lambdas given to MAP, REDUCE, SCAN, BYROW,
//! BYCOL, MAKEARRAY, GROUPBY and PIVOTBY). Work is linear in the formula for a bounded nesting depth; formulas
//! beyond the caps below are written unchanged rather than slowly.
use crate::shift::skip_bracket;
use std::borrow::Cow;

const PREFIX: &str = "_xlpm.";
/// Formulas longer than this are not scanned (Excel's own limit is 8,192 characters).
const MAX_LEN: usize = 64 << 10;
/// Nested LET/LAMBDA calls followed.
const MAX_DEPTH: usize = 64;
/// Names in scope at once.
const MAX_NAMES: usize = 256;

/// A name in scope; `lambda` when it is bound to a LAMBDA (or is a LAMBDA parameter, which
/// may hold one), so that `name(…)` calls it.
#[derive(Clone)]
struct Bound {
    name: String,
    lambda: bool,
}

/// Whether `upper` (upper case) is a built-in function.
fn is_builtin(upper: &str) -> bool {
    /// Forms the evaluator handles itself (they are not in the function registry).
    const SPECIAL_FORMS: &[&str] = &[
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
    SPECIAL_FORMS.contains(&upper)
        || crate::shift::xlfn_prefix(upper).is_some()
        || is_worksheet_fn(upper)
}

/// Whether `upper` (upper case) is a worksheet function of the registry (one a formula can
/// pass by name as a lambda: `BYROW(A1:B2, SUM)`).
pub(crate) fn is_worksheet_fn(upper: &str) -> bool {
    static REG: std::sync::OnceLock<vg_core::Registry> = std::sync::OnceLock::new();
    REG.get_or_init(vg_fn::default_registry)
        .get(upper)
        .is_some()
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'$' | b'\\') || c >= 0x80
}

fn starts_with_ci(s: &str, p: &str) -> bool {
    s.len() >= p.len() && s.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes())
}

/// Skips a quoted run (`"…"` or `'…'`, doubled quote = escaped) starting at `i`.
fn skip_quoted(b: &[u8], mut i: usize) -> usize {
    let q = b[i];
    i += 1;
    while i < b.len() {
        if b[i] == q {
            if b.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    b.len()
}

/// Removes `_xlpm.` from parameter names outside strings, quoted names and structured
/// references; the optional-parameter form `[_xlpm.y]` becomes `[y]`.
pub(crate) fn strip_params(f: &str) -> Cow<'_, str> {
    if !f.to_ascii_lowercase().contains(PREFIX) {
        return Cow::Borrowed(f);
    }
    let b = f.as_bytes();
    let mut out = String::with_capacity(f.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let j = skip_quoted(b, i);
                out.push_str(&f[i..j]);
                i = j;
            }
            b'[' => {
                let j = skip_bracket(b, i).min(b.len());
                let group = &f[i..j];
                let inner = group.get(1..group.len().saturating_sub(1)).unwrap_or("");
                let lone = i == 0 || !is_ident_byte(b[i - 1]);
                if lone
                    && group.ends_with(']')
                    && starts_with_ci(inner, PREFIX)
                    && inner.len() > PREFIX.len()
                    && inner.bytes().all(is_ident_byte)
                {
                    out.push('[');
                    out.push_str(&inner[PREFIX.len()..]);
                    out.push(']');
                } else {
                    out.push_str(group);
                }
                i = j;
            }
            c if is_ident_byte(c) => {
                let mut j = i;
                while j < b.len() && is_ident_byte(b[j]) {
                    j += 1;
                }
                let word = &f[i..j];
                if starts_with_ci(word, PREFIX) && word.len() > PREFIX.len() {
                    out.push_str(&word[PREFIX.len()..]);
                } else {
                    out.push_str(word);
                }
                i = j;
            }
            _ => {
                let len = f[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&f[i..i + len]);
                i += len;
            }
        }
    }
    Cow::Owned(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ident,
    Open,
    Close,
    Comma,
    Bracket,
    Space,
    Other,
}

struct Tok {
    kind: Kind,
    start: usize,
    end: usize,
}

fn tokenize(f: &str) -> Vec<Tok> {
    let b = f.as_bytes();
    let mut v = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let (kind, j) = match b[i] {
            b'"' | b'\'' => (Kind::Other, skip_quoted(b, i)),
            b'[' => (Kind::Bracket, skip_bracket(b, i).min(b.len())),
            b'(' => (Kind::Open, i + 1),
            b')' => (Kind::Close, i + 1),
            b',' => (Kind::Comma, i + 1),
            c if c.is_ascii_whitespace() => {
                let mut j = i;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                (Kind::Space, j)
            }
            c if is_ident_byte(c) => {
                let mut j = i;
                while j < b.len() && is_ident_byte(b[j]) {
                    j += 1;
                }
                (Kind::Ident, j)
            }
            _ => (
                Kind::Other,
                i + f[i..].chars().next().map_or(1, char::len_utf8),
            ),
        };
        v.push(Tok {
            kind,
            start: i,
            end: j,
        });
        i = j;
    }
    v
}

struct Ctx<'a> {
    f: &'a str,
    toks: Vec<Tok>,
    /// For an `Open` token, the index of its `Close` (usize::MAX when unbalanced).
    close: Vec<usize>,
    out: String,
}

/// The name `word` without its `_xlpm.` prefix.
fn bare(word: &str) -> &str {
    if starts_with_ci(word, PREFIX) {
        &word[PREFIX.len()..]
    } else {
        word
    }
}

/// `_xlfn.`-less, upper-cased function name of `word`.
fn fn_name(word: &str) -> String {
    let mut w = word;
    while starts_with_ci(w, "_xlfn.") {
        w = &w[6..];
    }
    w.to_ascii_uppercase()
}

impl Ctx<'_> {
    fn text(&self, k: usize) -> &str {
        &self.f[self.toks[k].start..self.toks[k].end]
    }

    fn next_sig(&self, mut k: usize, hi: usize) -> Option<usize> {
        while k < hi {
            if self.toks[k].kind != Kind::Space {
                return Some(k);
            }
            k += 1;
        }
        None
    }

    /// Top-level argument ranges (token indexes) of the call whose arguments span `lo..hi`.
    fn split_args(&self, lo: usize, hi: usize) -> Vec<(usize, usize)> {
        let mut args = Vec::new();
        let mut start = lo;
        let mut k = lo;
        while k < hi {
            match self.toks[k].kind {
                Kind::Open => {
                    let c = self.close[k];
                    k = if c < hi { c } else { hi };
                }
                Kind::Comma => {
                    args.push((start, k));
                    start = k + 1;
                }
                _ => {}
            }
            k += 1;
        }
        args.push((start, hi));
        args
    }

    /// The single identifier of a name argument, as (token index, is `[optional]`).
    fn name_arg(&self, (lo, hi): (usize, usize), optional_ok: bool) -> Option<usize> {
        let k = self.next_sig(lo, hi)?;
        if self.next_sig(k + 1, hi).is_some() {
            return None;
        }
        let t = &self.toks[k];
        match t.kind {
            Kind::Ident => self
                .text(k)
                .starts_with(|c: char| !c.is_ascii_digit())
                .then_some(k),
            Kind::Bracket if optional_ok => {
                let g = self.text(k);
                let inner = g.get(1..g.len().saturating_sub(1))?;
                (g.ends_with(']') && !inner.is_empty() && inner.bytes().all(is_ident_byte))
                    .then_some(k)
            }
            _ => None,
        }
    }

    /// Whether the argument `lo..hi` is a `LAMBDA(…)` expression.
    fn is_lambda_value(&self, lo: usize, hi: usize, env: &[Bound]) -> bool {
        let Some(k) = self.next_sig(lo, hi) else {
            return false;
        };
        // Another name bound to a LAMBDA: `LET(g,LAMBDA(x,x),h,g,h(1))`.
        if self.toks[k].kind == Kind::Ident && self.next_sig(k + 1, hi).is_none() {
            let b = bare(self.text(k));
            return env
                .iter()
                .rev()
                .find(|e| e.name.eq_ignore_ascii_case(b))
                .is_some_and(|e| e.lambda);
        }
        self.toks[k].kind == Kind::Ident
            && fn_name(self.text(k)) == "LAMBDA"
            && self.next_sig(k + 1, hi).map(|n| self.toks[n].kind) == Some(Kind::Open)
    }

    /// Emits the tokens `lo..hi`, prefixing names in `env`; `params` makes the argument a
    /// parameter list entry (so `[y]` is an optional parameter, not a structured reference).
    fn emit(&mut self, lo: usize, hi: usize, env: &mut Vec<Bound>, depth: usize, params: bool) {
        let mut k = lo;
        while k < hi {
            let t = &self.toks[k];
            let (kind, start, end) = (t.kind, t.start, t.end);
            let f = self.f;
            match kind {
                Kind::Ident => {
                    let word = &f[start..end];
                    let next = self.next_sig(k + 1, hi).map(|n| self.toks[n].kind);
                    if depth < MAX_DEPTH && next == Some(Kind::Open) {
                        let n = self.next_sig(k + 1, hi).unwrap_or(k + 1);
                        let name = fn_name(word);
                        if (name == "LET" || name == "LAMBDA")
                            && n == k + 1
                            && self.close[n] < hi
                            && self.call(k, n, &name, env, depth)
                        {
                            k = self.close[n] + 1;
                            continue;
                        }
                    }
                    let qualified = (k > lo && self.toks[k - 1].text_is(f, "!"))
                        || self.toks.get(k + 1).is_some_and(|n| n.text_is(f, "!"));
                    let b = bare(word);
                    // `name(` calls a bound LAMBDA; for a name that is also a built-in function
                    // and is not bound to a LAMBDA it still is the function.
                    let in_scope = !qualified
                        && env.iter().any(|e| {
                            e.name.eq_ignore_ascii_case(b)
                                && (next != Some(Kind::Open)
                                    || e.lambda
                                    || !is_builtin(&b.to_ascii_uppercase()))
                        });
                    if in_scope && !starts_with_ci(word, PREFIX) {
                        self.out.push_str(PREFIX);
                    }
                    self.out.push_str(word);
                }
                Kind::Bracket if params => {
                    let g = &f[start..end];
                    let inner = g.get(1..g.len().saturating_sub(1)).unwrap_or("");
                    if g.ends_with(']')
                        && !inner.is_empty()
                        && inner.bytes().all(is_ident_byte)
                        && !starts_with_ci(inner, PREFIX)
                    {
                        self.out.push('[');
                        self.out.push_str(PREFIX);
                        self.out.push_str(inner);
                        self.out.push(']');
                    } else {
                        self.out.push_str(g);
                    }
                }
                _ => self.out.push_str(&f[start..end]),
            }
            k += 1;
        }
    }

    /// Emits a `LET(` / `LAMBDA(` call whose function name is token `k` and `(` token `open`.
    /// Returns false (nothing emitted) when the call is not well formed.
    fn call(
        &mut self,
        k: usize,
        open: usize,
        name: &str,
        env: &mut Vec<Bound>,
        depth: usize,
    ) -> bool {
        let close = self.close[open];
        let args = self.split_args(open + 1, close);
        let lambda = name == "LAMBDA";
        let n = args.len();
        let ok = if lambda { n >= 1 } else { n >= 3 && n % 2 == 1 };
        if !ok {
            return false;
        }
        let name_count = n - 1;
        let mut names = Vec::new();
        for (a, &arg) in args.iter().enumerate().take(name_count) {
            if !lambda && a % 2 == 1 {
                continue;
            }
            let Some(t) = self.name_arg(arg, lambda) else {
                return false;
            };
            let word = self.text(t);
            let inner = word
                .strip_prefix('[')
                .and_then(|w| w.strip_suffix(']'))
                .unwrap_or(word);
            names.push((a, bare(inner).to_string()));
        }
        if env.len() + names.len() > MAX_NAMES {
            return false;
        }
        // Function name and `(`.
        self.out
            .push_str(&self.f[self.toks[k].start..self.toks[open].end]);
        let mark = env.len();
        let mut pending: Option<String> = None;
        let mut lambda_value = false;
        for (a, &(lo, hi)) in args.iter().enumerate() {
            if a > 0 {
                self.out.push(',');
            }
            let is_name = a < name_count && (lambda || a % 2 == 0);
            if is_name {
                let nm = names.iter().find(|(i, _)| *i == a).map(|(_, s)| s.clone());
                // The name itself is written with its prefix.
                let mut local: Vec<Bound> = nm
                    .iter()
                    .map(|n| Bound {
                        name: n.clone(),
                        lambda: false,
                    })
                    .collect();
                self.emit(lo, hi, &mut local, depth + 1, lambda);
                if lambda {
                    // A LAMBDA parameter is visible in the body.
                    env.extend(nm.map(|name| Bound { name, lambda: true }));
                } else {
                    pending = nm;
                }
            } else {
                if !lambda {
                    lambda_value = self.is_lambda_value(lo, hi, env);
                }
                self.emit(lo, hi, env, depth + 1, false);
                // A LET name is visible after its own value, not in it.
                env.extend(pending.take().map(|name| Bound {
                    name,
                    lambda: lambda_value,
                }));
            }
        }
        env.truncate(mark);
        self.out.push(')');
        true
    }
}

impl Tok {
    fn text_is(&self, f: &str, s: &str) -> bool {
        &f[self.start..self.end] == s
    }
}

/// Writes the `_xlpm.` prefix on LET names and LAMBDA parameters and on their uses in scope.
/// Already-prefixed names are left as they are.
pub(crate) fn prefix_params(f: &str) -> Cow<'_, str> {
    let lower = f.to_ascii_lowercase();
    if f.len() > MAX_LEN || !(lower.contains("let") || lower.contains("lambda")) {
        return Cow::Borrowed(f);
    }
    let toks = tokenize(f);
    // Matching parentheses (only `Open`/`Close` tokens count; quoted text is one token).
    let mut close = vec![usize::MAX; toks.len()];
    let mut stack = Vec::new();
    for (k, t) in toks.iter().enumerate() {
        match t.kind {
            Kind::Open => stack.push(k),
            Kind::Close => {
                if let Some(o) = stack.pop() {
                    close[o] = k;
                }
            }
            _ => {}
        }
    }
    let mut cx = Ctx {
        f,
        toks,
        close,
        out: String::with_capacity(f.len() + 32),
    };
    let n = cx.toks.len();
    cx.emit(0, n, &mut Vec::new(), 0, false);
    Cow::Owned(cx.out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(f: &str) -> String {
        prefix_params(f).into_owned()
    }

    #[test]
    fn let_names_are_prefixed_by_scope() {
        assert_eq!(p("LET(x,1,x+1)"), "LET(_xlpm.x,1,_xlpm.x+1)");
        // A name is not visible in its own value, but is in later ones.
        assert_eq!(
            p("LET(x,x+1,y,x*2,x+y)"),
            "LET(_xlpm.x,x+1,_xlpm.y,_xlpm.x*2,_xlpm.x+_xlpm.y)"
        );
        // Out of scope: after the call.
        assert_eq!(p("LET(x,1,x)+x"), "LET(_xlpm.x,1,_xlpm.x)+x");
        assert_eq!(p("let(X, 1, x)"), "let(_xlpm.X, 1, _xlpm.x)");
    }

    #[test]
    fn lambda_params_and_helper_lambdas() {
        assert_eq!(
            p("LAMBDA(a,b,a+b)(1,2)"),
            "LAMBDA(_xlpm.a,_xlpm.b,_xlpm.a+_xlpm.b)(1,2)"
        );
        assert_eq!(
            p("LAMBDA(a,[b],a+b)"),
            "LAMBDA(_xlpm.a,[_xlpm.b],_xlpm.a+_xlpm.b)"
        );
        for helper in ["MAP", "SCAN", "BYROW", "BYCOL"] {
            assert_eq!(
                p(&format!("{helper}(A1:A3,LAMBDA(v,v*2))")),
                format!("{helper}(A1:A3,LAMBDA(_xlpm.v,_xlpm.v*2))")
            );
        }
        assert_eq!(
            p("REDUCE(0,A1:A3,LAMBDA(acc,v,acc+v))"),
            "REDUCE(0,A1:A3,LAMBDA(_xlpm.acc,_xlpm.v,_xlpm.acc+_xlpm.v))"
        );
        assert_eq!(
            p("MAKEARRAY(2,2,LAMBDA(r,c,r*c))"),
            "MAKEARRAY(2,2,LAMBDA(_xlpm.r,_xlpm.c,_xlpm.r*_xlpm.c))"
        );
    }

    #[test]
    fn nesting_calls_of_bound_names_and_shadowing() {
        assert_eq!(
            p("LET(f,LAMBDA(x,x+1),f(2))"),
            "LET(_xlpm.f,LAMBDA(_xlpm.x,_xlpm.x+1),_xlpm.f(2))"
        );
        // The inner x shadows nothing outside its lambda.
        assert_eq!(
            p("LET(x,1,MAP(A1:A2,LAMBDA(y,x+y))+x)"),
            "LET(_xlpm.x,1,MAP(A1:A2,LAMBDA(_xlpm.y,_xlpm.x+_xlpm.y))+_xlpm.x)"
        );
        assert_eq!(
            p("LET(a,1,LET(b,a,a+b))"),
            "LET(_xlpm.a,1,LET(_xlpm.b,_xlpm.a,_xlpm.a+_xlpm.b))"
        );
    }

    #[test]
    fn evaluator_forms_and_future_functions_are_builtins_too() {
        assert_eq!(
            p("LET(if,1,IF(A1,2,3)+if)"),
            "LET(_xlpm.if,1,IF(A1,2,3)+_xlpm.if)"
        );
        for f in [
            "CHOOSE",
            "SWITCH",
            "MAP",
            "REDUCE",
            "BYROW",
            "ISOMITTED",
            "XLOOKUP",
            "SUM",
        ] {
            let src = format!("LET({f},1,{f}(A1)+{f})");
            assert_eq!(
                p(&src),
                format!("LET(_xlpm.{f},1,{f}(A1)+_xlpm.{f})"),
                "{f}"
            );
        }
    }

    #[test]
    fn lambda_bound_through_another_name_counts_as_a_lambda() {
        assert_eq!(
            p("LET(g,LAMBDA(x,x*2),sum,g,sum(3))"),
            "LET(_xlpm.g,LAMBDA(_xlpm.x,_xlpm.x*2),_xlpm.sum,_xlpm.g,_xlpm.sum(3))"
        );
        // Not a lambda: stays the function.
        assert_eq!(
            p("LET(g,5,sum,g,sum(3))"),
            "LET(_xlpm.g,5,_xlpm.sum,_xlpm.g,sum(3))"
        );
    }

    #[test]
    fn excels_nesting_depth_of_64_is_followed() {
        let n = 64;
        let mut f = String::new();
        for i in 0..n {
            f.push_str(&format!("LET(v{i},1,"));
        }
        f.push_str(&format!("v{}", n - 1));
        f.push_str(&")".repeat(n));
        let out = p(&f);
        assert!(out.contains(&format!("_xlpm.v{}", n - 1)));
        assert!(!out.contains(&format!(",v{}", n - 1)), "{out}");
    }

    #[test]
    fn a_name_equal_to_a_builtin_is_only_a_call_when_bound_to_a_lambda() {
        // A value named like a function: SUM(...) is still the function.
        assert_eq!(
            p("LET(sum,1,SUM(A1)+sum)"),
            "LET(_xlpm.sum,1,SUM(A1)+_xlpm.sum)"
        );
        // Bound to a LAMBDA, `sum(...)` calls it (Excel does).
        assert_eq!(
            p("LET(sum,LAMBDA(x,x+1),sum(2))"),
            "LET(_xlpm.sum,LAMBDA(_xlpm.x,_xlpm.x+1),_xlpm.sum(2))"
        );
        // A lambda passed in as a parameter may be called, even under a function's name.
        assert_eq!(p("LAMBDA(sum,sum(1))"), "LAMBDA(_xlpm.sum,_xlpm.sum(1))");
        // A name that is not a function is prefixed when called.
        assert_eq!(
            p("LET(f,MAKER(1),f(2))"),
            "LET(_xlpm.f,MAKER(1),_xlpm.f(2))"
        );
    }

    #[test]
    fn strings_sheet_names_and_references_are_left_alone() {
        assert_eq!(
            p("LET(x,\"x\",x&'x'!A1&Sheet1!x&x!B2)"),
            "LET(_xlpm.x,\"x\",_xlpm.x&'x'!A1&Sheet1!x&x!B2)"
        );
        assert_eq!(
            p("LET(Col,1,Table1[Col]+Col)"),
            "LET(_xlpm.Col,1,Table1[Col]+_xlpm.Col)"
        );
    }

    #[test]
    fn idempotent_and_malformed_input_is_unchanged() {
        let done = "LET(_xlpm.x,1,_xlpm.x+1)";
        assert_eq!(p(done), done);
        assert_eq!(p(&p("LET(x,1,x+1)")), done);
        for bad in [
            "LET(x,1)",
            "LET(1,2,3)",
            "LET(x,1,x",
            "LAMBDA()",
            "LETTER+1",
            "LET",
        ] {
            assert_eq!(p(bad), bad, "{bad}");
        }
    }

    #[test]
    fn strip_removes_the_prefix_only_where_it_is_a_name() {
        assert_eq!(strip_params("LET(_xlpm.x,1,_xlpm.x+1)"), "LET(x,1,x+1)");
        assert_eq!(
            strip_params("LAMBDA(_xlpm.a,[_xlpm.b],_xlpm.a)"),
            "LAMBDA(a,[b],a)"
        );
        assert_eq!(
            strip_params("\"_xlpm.x\"&'_xlpm.s'!A1"),
            "\"_xlpm.x\"&'_xlpm.s'!A1"
        );
        assert_eq!(strip_params("T[_xlpm.x]"), "T[_xlpm.x]");
        assert_eq!(strip_params("SUM(A1)"), "SUM(A1)");
        assert_eq!(strip_params("_XLPM.f(2)"), "f(2)");
    }

    #[test]
    fn deep_nesting_and_huge_input_stay_bounded() {
        let mut f = String::new();
        for _ in 0..500 {
            f.push_str("LET(x,1,");
        }
        f.push('x');
        for _ in 0..500 {
            f.push(')');
        }
        let t = std::time::Instant::now();
        let out = p(&f);
        assert!(out.len() >= f.len());
        assert!(t.elapsed().as_secs() < 5);
        let big = format!("LET(x,1,{})", "x+".repeat(MAX_LEN));
        assert_eq!(prefix_params(&big), big.as_str());
    }
}
