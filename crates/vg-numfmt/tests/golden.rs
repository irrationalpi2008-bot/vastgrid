//! Runs the golden corpora in testdata/numfmt. Verified cases must pass; an unverified case
//! may fail only when listed in testdata/numfmt/known-diffs.toml.
#[path = "../../vg-datetime/tests/support/minitoml.rs"]
mod minitoml;

use minitoml::TVal;
use std::path::PathBuf;
use vg_core::{DateSystem, ErrorKind, Locale, Value};
use vg_numfmt::*;

const FORMAT_FILES: [&str; 8] = [
    "numbers.toml",
    "conditions.toml",
    "general.toml",
    "fractions.toml",
    "text.toml",
    "builtin.toml",
    "dates.toml",
    "textfn.toml",
];

fn root() -> PathBuf {
    minitoml::workspace_root(env!("CARGO_MANIFEST_DIR"))
}

fn load(file: &str) -> Vec<TVal> {
    let src = std::fs::read_to_string(root().join("testdata/numfmt").join(file))
        .unwrap_or_else(|e| panic!("{file}: {e}"));
    let doc = minitoml::parse(&src).unwrap_or_else(|e| panic!("{file}: {e}"));
    doc.arr("case").to_vec()
}

fn hex(c: [u8; 3]) -> String {
    format!("{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

fn run_format(case: &TVal) -> Result<(), String> {
    let loc = Locale::en_us();
    let code = case.str("code").ok_or("missing code")?;
    let want = case.str("expected").ok_or("missing expected")?;
    let sys = if case.str("sys") == Some("1904") {
        DateSystem::Y1904
    } else {
        DateSystem::Y1900
    };
    if let Some(id) = case.num("builtin") {
        let b = Format::builtin(id as u32);
        if want == "none" {
            return match b {
                None => Ok(()),
                Some(c) => Err(format!("builtin {id} = {c:?}, want none")),
            };
        }
        if b != Some(code) {
            return Err(format!("builtin {id} = {b:?}"));
        }
    }
    if case.str("fn") == Some("to_text") {
        let got = number_to_text(case.num("value").ok_or("missing value")?, loc);
        return if got == want {
            Ok(())
        } else {
            Err(format!("got {got:?}"))
        };
    }
    if case.str("fn") == Some("text") {
        let v = match (case.str("vtype"), case.get("value")) {
            (Some("bool"), Some(TVal::Bool(b))) => Value::Bool(*b),
            (Some("empty"), _) => Value::Empty,
            (Some("error"), Some(TVal::Str(s))) => {
                Value::Error(ErrorKind::parse(s).ok_or("bad error literal")?)
            }
            (_, Some(TVal::Str(s))) => Value::Text(s.as_str().into()),
            _ => Value::Number(case.num("value").ok_or("missing value")?),
        };
        let got = match text_fn(&v, code, sys, loc) {
            Value::Text(s) => s.to_string(),
            Value::Error(e) => e.as_str().to_string(),
            other => format!("{other:?}"),
        };
        return if got == want {
            Ok(())
        } else {
            Err(format!("got {got:?}"))
        };
    }
    let f = Format::parse(code).map_err(|e| format!("parse error: {e}"))?;
    let width = case.num("width").map(|w| w as u32);
    let r = match case.get("value") {
        Some(TVal::Str(s)) => format_text(&f, s, loc),
        _ => format_number(
            &f,
            case.num("value").ok_or("missing value")?,
            sys,
            loc,
            width,
        ),
    };
    let text_ok = if width.is_none() && want.chars().all(|c| c == '#') && !want.is_empty() {
        r.overflow_hashes
    } else {
        r.text == want && (r.overflow_hashes == want.starts_with('#') || want.len() < 2)
    };
    let color_ok = match case.str("color") {
        Some(c) => r.color.map(hex).as_deref() == Some(c),
        None => r.color.is_none(),
    };
    if text_ok && color_ok {
        Ok(())
    } else {
        Err(format!(
            "got {:?} color {:?} hashes {}",
            r.text,
            r.color.map(hex),
            r.overflow_hashes
        ))
    }
}

fn run_entry(case: &TVal) -> Result<(), String> {
    let input = case.str("input").ok_or("missing input")?;
    let got = parse_entry_at(input, Locale::en_us(), DateSystem::Y1900, 2026);
    let kind = case.str("kind").ok_or("missing kind")?;
    let ok = match (kind, &got) {
        ("number", Entry::Number(v, f)) => {
            let want = case.num("value").ok_or("missing value")?;
            (v - want).abs() <= 1e-9 * want.abs().max(1.0)
                && f.as_deref() == case.str("format")
                && !(v.is_sign_negative() && *v == 0.0)
        }
        ("text", Entry::Text(s)) => Some(s.as_str()) == case.str("value"),
        ("formula", Entry::Formula(s)) => Some(s.as_str()) == case.str("value"),
        ("bool", Entry::Bool(b)) => Some(*b) == case.bool("value"),
        ("error", Entry::Error(e)) => Some(e.as_str()) == case.str("value"),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("got {got:?}"))
    }
}

fn check(file: &str, runner: fn(&TVal) -> Result<(), String>) -> (usize, Vec<String>) {
    let allow = minitoml::known_diffs(&root());
    let cases = load(file);
    let mut hard = Vec::new();
    for (i, c) in cases.iter().enumerate() {
        if let Err(e) = runner(c) {
            let id = format!("{file}:{i}");
            let line = format!("{id} {} -> {e}", c.render());
            if c.str("status") == Some("verified") || !allow.contains(&id) {
                hard.push(line);
            } else {
                eprintln!("known diff: {line}");
            }
        }
        let st = c.str("status");
        assert!(
            matches!(st, Some("verified" | "unverified")),
            "{file}:{i} has bad status"
        );
    }
    (cases.len(), hard)
}

#[test]
fn numfmt_golden() {
    let mut total = 0;
    let mut hard = Vec::new();
    for f in FORMAT_FILES {
        let (n, h) = check(f, run_format);
        total += n;
        hard.extend(h);
    }
    assert!(total >= 600, "corpus has only {total} cases");
    assert!(
        hard.is_empty(),
        "{} golden failures:\n{}",
        hard.len(),
        hard.join("\n")
    );
}

#[test]
fn entry_golden() {
    let (n, hard) = check("entry.toml", run_entry);
    assert!(n >= 100);
    assert!(
        hard.is_empty(),
        "{} golden failures:\n{}",
        hard.len(),
        hard.join("\n")
    );
}

#[test]
fn known_diffs_are_unverified_and_exist() {
    for id in minitoml::known_diffs(&root()) {
        let (file, idx) = id.split_once(':').expect("file:index");
        if file == "datetime.toml" {
            continue;
        }
        let cases = load(file);
        let c = cases
            .get(idx.parse::<usize>().expect("index"))
            .unwrap_or_else(|| panic!("{id} does not exist"));
        assert_eq!(c.str("status"), Some("unverified"), "{id} is verified");
    }
}
