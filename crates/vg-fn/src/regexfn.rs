//! Regular-expression functions: REGEXTEST, REGEXEXTRACT, REGEXREPLACE.
//!
//! Excel evaluates these with PCRE2; vastgrid uses the `regex` crate (linear-time matching, so a
//! pathological pattern cannot hang a recalculation). Differences from Excel:
//! - Backreferences (`\1`), lookahead / lookbehind, atomic groups and possessive quantifiers are
//!   not supported by `regex`; such patterns fail to compile and the function returns #VALUE!.
//! - `\d`, `\w`, `\s` and `\b` are Unicode-aware (PCRE2 in Excel is ASCII unless told otherwise).
//! - `$` matches only at the very end of the text (PCRE2 also matches before a final newline).
//! - Patterns longer than [`MAX_PATTERN`] characters or whose compiled size exceeds the limits
//!   below give #VALUE!, as do `REGEXEXTRACT` results with more than [`MAX_MATCHES`] matches.
//! - Replacement text: `$1`..`$99` insert capture groups (an absent group inserts nothing), `$0`
//!   the whole match, `$$` a literal `$`; any other `$` is literal. Unverified against Excel.
//! - REGEXEXTRACT with `return_mode` 1 gives the matches as a column and with 2 the capture
//!   groups of the first match as a row. Unverified against Excel.
use crate::try_v;
use crate::util::{lift, scalar, spec, text, to_int, to_text, R};
use regex::{Regex, RegexBuilder};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use vg_core::{Arg, ArrayVal, CallCtx, ErrorKind, FnFlags, FnSpec, Registry, Value};

use ErrorKind::{Value as VErr, NA};

/// Longest accepted pattern, in characters.
pub const MAX_PATTERN: usize = 4096;
/// Most matches REGEXEXTRACT returns in "all matches" mode.
pub const MAX_MATCHES: usize = 100_000;
/// Compiled-program size limit handed to the regex builder.
const SIZE_LIMIT: usize = 1 << 20;
/// Lazy-DFA cache limit handed to the regex builder.
const DFA_LIMIT: usize = 4 << 20;

/// Registers this family.
pub fn register(r: &mut Registry) {
    r.register(FnSpec {
        file_name: Some("_xlfn.REGEXTEST"),
        ..spec("REGEXTEST", 2, 3, f_test)
    });
    r.register(FnSpec {
        file_name: Some("_xlfn.REGEXEXTRACT"),
        flags: FnFlags::ARRAY_NATIVE,
        ..spec("REGEXEXTRACT", 2, 4, f_extract)
    });
    r.register(FnSpec {
        file_name: Some("_xlfn.REGEXREPLACE"),
        ..spec("REGEXREPLACE", 3, 5, f_replace)
    });
}

thread_local! {
    /// Compiled patterns by (pattern, case-insensitive); cleared when it grows too large.
    static CACHE: RefCell<HashMap<(String, bool), Rc<Regex>>> = RefCell::new(HashMap::new());
}

/// Compiles (or fetches) a pattern; unsupported syntax and oversized patterns => #VALUE!.
fn compile(pattern: &str, insensitive: bool) -> R<Rc<Regex>> {
    if pattern.chars().count() > MAX_PATTERN {
        return Err(VErr);
    }
    CACHE.with(|c| {
        let key = (pattern.to_string(), insensitive);
        if let Some(re) = c.borrow().get(&key) {
            return Ok(re.clone());
        }
        let re = RegexBuilder::new(pattern)
            .case_insensitive(insensitive)
            .size_limit(SIZE_LIMIT)
            .dfa_size_limit(DFA_LIMIT)
            .nest_limit(64)
            .build()
            .map_err(|_| VErr)?;
        let re = Rc::new(re);
        let mut m = c.borrow_mut();
        if m.len() >= 64 {
            m.clear();
        }
        m.insert(key, re.clone());
        Ok(re)
    })
}

/// `case_sensitivity` argument: 0 (default) sensitive, 1 insensitive, else #VALUE!.
fn case_flag(v: Option<&Value>) -> R<bool> {
    match v {
        None | Some(Value::Empty) => Ok(false),
        Some(Value::Bool(_)) => Err(VErr),
        Some(x) => match to_int(crate::util::to_num(x)?)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(VErr),
        },
    }
}

/// Integer option argument (`None` when absent or empty).
fn int_opt(v: Option<&Value>) -> R<Option<i64>> {
    match v {
        None | Some(Value::Empty) => Ok(None),
        Some(Value::Bool(_)) => Err(VErr),
        Some(x) => Ok(Some(to_int(crate::util::to_num(x)?)?)),
    }
}

fn err_val(e: ErrorKind) -> Value {
    Value::Error(e)
}

fn f_test(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b111, &|v| {
        let go = || -> R<Value> {
            let (t, p) = (to_text(&v[0])?, to_text(&v[1])?);
            let re = compile(&p, case_flag(v.get(2))?)?;
            Ok(Value::Bool(re.is_match(&t)))
        };
        go().unwrap_or_else(err_val)
    })
}

/// One REGEXEXTRACT evaluation on scalar arguments.
fn extract(v: &[Value]) -> R<Value> {
    let (t, p) = (to_text(&v[0])?, to_text(&v[1])?);
    let mode = int_opt(v.get(2))?.unwrap_or(0);
    let re = compile(&p, case_flag(v.get(3))?)?;
    match mode {
        0 => match re.find(&t) {
            Some(m) => Ok(text(m.as_str())),
            None => Err(NA),
        },
        1 => {
            let mut out = Vec::new();
            for m in re.find_iter(&t) {
                if out.len() >= MAX_MATCHES {
                    return Err(VErr);
                }
                out.push(text(m.as_str()));
            }
            if out.is_empty() {
                return Err(NA);
            }
            Ok(column(out))
        }
        2 => {
            let groups = re.captures_len() - 1;
            if groups == 0 {
                return Err(VErr);
            }
            let caps = re.captures(&t).ok_or(NA)?;
            let row: Vec<Value> = (1..=groups)
                .map(|i| text(caps.get(i).map_or("", |m| m.as_str())))
                .collect();
            Ok(Value::Array(Arc::new(ArrayVal {
                rows: 1,
                cols: groups as u32,
                data: row,
            })))
        }
        _ => Err(VErr),
    }
}

fn column(v: Vec<Value>) -> Value {
    Value::Array(Arc::new(ArrayVal {
        rows: v.len() as u32,
        cols: 1,
        data: v,
    }))
}

fn f_extract(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let mode = match a.get(2) {
        Some(x) => try_v!(int_opt(Some(&scalar(c, x)))).unwrap_or(0),
        None => 0,
    };
    if mode == 0 {
        // Text, pattern and case flag lift over arrays; the mode must be a scalar.
        lift(c, a, 0b1011, &|v| extract(v).unwrap_or_else(err_val))
    } else {
        let vals: Vec<Value> = a.iter().map(|x| scalar(c, x)).collect();
        extract(&vals).unwrap_or_else(err_val)
    }
}

/// Expands `$n` / `$$` in `rep` for one match.
fn expand(rep: &str, caps: &regex::Captures<'_>, out: &mut String) {
    let b = rep.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' {
            if b.get(i + 1) == Some(&b'$') {
                out.push('$');
                i += 2;
                continue;
            }
            let digits = b[i + 1..]
                .iter()
                .take(2)
                .take_while(|d| d.is_ascii_digit())
                .count();
            if digits > 0 {
                let n: usize = rep[i + 1..i + 1 + digits].parse().unwrap_or(usize::MAX);
                out.push_str(caps.get(n).map_or("", |m| m.as_str()));
                i += 1 + digits;
                continue;
            }
        }
        // Copy one (possibly multi-byte) character.
        let ch = rep[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8().max(1);
    }
}

fn f_replace(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11111, &|v| {
        let go = || -> R<Value> {
            let (t, p, rep) = (to_text(&v[0])?, to_text(&v[1])?, to_text(&v[2])?);
            let occ = int_opt(v.get(3))?.unwrap_or(0);
            let re = compile(&p, case_flag(v.get(4))?)?;
            let all: Vec<regex::Captures<'_>> = re.captures_iter(&t).collect();
            let chosen: Vec<usize> = match occ {
                0 => (0..all.len()).collect(),
                n if n > 0 => {
                    if (n as usize) <= all.len() {
                        vec![n as usize - 1]
                    } else {
                        vec![]
                    }
                }
                n => {
                    let k = n.unsigned_abs() as usize;
                    if k <= all.len() {
                        vec![all.len() - k]
                    } else {
                        vec![]
                    }
                }
            };
            let mut out = String::with_capacity(t.len());
            let mut last = 0;
            for i in chosen {
                let whole = all[i].get(0).ok_or(VErr)?;
                out.push_str(&t[last..whole.start()]);
                expand(&rep, &all[i], &mut out);
                last = whole.end();
            }
            out.push_str(&t[last..]);
            Ok(text(out))
        };
        go().unwrap_or_else(err_val)
    })
}

#[cfg(test)]
mod tests {
    use crate::testutil::*;
    use vg_core::ErrorKind::{Value as ErrKind, NA};
    use vg_core::Value;

    fn s(v: Value) -> String {
        match v {
            Value::Text(t) => t.to_string(),
            o => panic!("not text: {o:?}"),
        }
    }

    #[test]
    fn regextest() {
        let m = Mock::new();
        assert_eq!(
            m.call("REGEXTEST", &[t("Hello 42"), t(r"\d+")]),
            Value::Bool(true)
        );
        assert_eq!(
            m.call("REGEXTEST", &[t("Hello"), t(r"\d+")]),
            Value::Bool(false)
        );
        // Case sensitive by default; 1 = insensitive.
        assert_eq!(
            m.call("REGEXTEST", &[t("ABC"), t("abc")]),
            Value::Bool(false)
        );
        assert_eq!(
            m.call("REGEXTEST", &[t("ABC"), t("abc"), n(1.0)]),
            Value::Bool(true)
        );
        assert_eq!(
            m.call("REGEXTEST", &[n(123.0), t(r"^\d{3}$")]),
            Value::Bool(true)
        );
        assert_eq!(m.call("REGEXTEST", &[t("a"), t("a"), n(2.0)]), ve(ErrKind));
        assert_eq!(m.call("REGEXTEST", &[e(NA), t("a")]), ve(NA));
    }

    #[test]
    fn unsupported_or_bad_patterns_are_value_errors() {
        let m = Mock::new();
        for p in [
            r"(a)\1",
            r"(?=a)a",
            r"(?<!a)b",
            "(",
            "[",
            r"a{1000000}",
            "(?>a)",
        ] {
            assert_eq!(m.call("REGEXTEST", &[t("aa"), t(p)]), ve(ErrKind), "{p}");
        }
        let long = "a".repeat(super::MAX_PATTERN + 1);
        assert_eq!(m.call("REGEXTEST", &[t("a"), t(&long)]), ve(ErrKind));
        // Linear-time matching: a classic catastrophic pattern returns at once.
        let text = "a".repeat(5000) + "!";
        assert_eq!(
            m.call("REGEXTEST", &[t(&text), t("^(a+)+$")]),
            Value::Bool(false)
        );
    }

    #[test]
    fn regexextract() {
        let m = Mock::new();
        assert_eq!(
            s(m.call("REGEXEXTRACT", &[t("ab 12 cd 345"), t(r"\d+")])),
            "12"
        );
        assert_eq!(m.call("REGEXEXTRACT", &[t("abc"), t(r"\d+")]), ve(NA));
        let v = m.call("REGEXEXTRACT", &[t("ab 12 cd 345"), t(r"\d+"), n(1.0)]);
        assert_eq!(v, arrv(vec![vec![vt("12")], vec![vt("345")]]));
        let v = m.call(
            "REGEXEXTRACT",
            &[t("John Smith"), t(r"(\w+) (\w+)"), n(2.0)],
        );
        assert_eq!(v, arrv(vec![vec![vt("John"), vt("Smith")]]));
        assert_eq!(
            m.call("REGEXEXTRACT", &[t("abc"), t("b"), n(2.0)]),
            ve(ErrKind)
        );
        assert_eq!(
            m.call("REGEXEXTRACT", &[t("abc"), t("b"), n(3.0)]),
            ve(ErrKind)
        );
        assert_eq!(
            s(m.call("REGEXEXTRACT", &[t("ABC"), t("b"), n(0.0), n(1.0)])),
            "B"
        );
        // Lifts over a column of texts in mode 0.
        let v = m.call(
            "REGEXEXTRACT",
            &[arr(vec![vec![vt("a1")], vec![vt("b22")]]), t(r"\d+")],
        );
        assert_eq!(v, arrv(vec![vec![vt("1")], vec![vt("22")]]));
    }

    #[test]
    fn regexreplace() {
        let m = Mock::new();
        assert_eq!(
            s(m.call("REGEXREPLACE", &[t("a1b22"), t(r"\d+"), t("#")])),
            "a#b#"
        );
        // Occurrence: 1 = first, 2 = second, -1 = last, beyond the count = unchanged.
        let f = |occ: f64| s(m.call("REGEXREPLACE", &[t("a1b22c3"), t(r"\d+"), t("#"), n(occ)]));
        assert_eq!(f(1.0), "a#b22c3");
        assert_eq!(f(2.0), "a1b#c3");
        assert_eq!(f(-1.0), "a1b22c#");
        assert_eq!(f(-2.0), "a1b#c3");
        assert_eq!(f(4.0), "a1b22c3");
        // Capture groups, $$ and a missing group.
        assert_eq!(
            s(m.call(
                "REGEXREPLACE",
                &[t("John Smith"), t(r"(\w+) (\w+)"), t("$2, $1")]
            )),
            "Smith, John"
        );
        assert_eq!(
            s(m.call("REGEXREPLACE", &[t("a"), t("a"), t("$$1$9x$")])),
            "$1x$"
        );
        assert_eq!(
            s(m.call("REGEXREPLACE", &[t("é1"), t(r"\d"), t("€")])),
            "é€"
        );
        assert_eq!(
            s(m.call("REGEXREPLACE", &[t("AbC"), t("b"), t("-"), n(0.0), n(1.0)])),
            "A-C"
        );
        assert_eq!(
            m.call("REGEXREPLACE", &[t("a"), t("(a)\\1"), t("x")]),
            ve(ErrKind)
        );
    }
}
