//! Runs testdata/numfmt/datetime.toml. Verified cases must pass; unverified failures are
//! tolerated only when listed in testdata/numfmt/known-diffs.toml.
#[path = "support/minitoml.rs"]
mod minitoml;

use minitoml::TVal;
use vg_datetime::*;

fn render_civil(a: f64, sys: DateSystem) -> String {
    match serial_to_civil(a, sys) {
        None => "none".into(),
        Some((c, t)) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
            c.y, c.m, c.d, t.h, t.mi, t.s, t.ms
        ),
    }
}

fn run(case: &TVal) -> Result<(), String> {
    let f = case.str("f").ok_or("missing f")?;
    let a = case.num("a").ok_or("missing a")?;
    let sys = if case.str("sys") == Some("1904") {
        DateSystem::Y1904
    } else {
        DateSystem::Y1900
    };
    let n = case.num("n").unwrap_or(0.0);
    let got: TVal = match f {
        "civil" => TVal::Str(render_civil(a, sys)),
        "weekday" => TVal::Int(i64::from(weekday(a, sys))),
        "weeknum" => {
            week_num(a, n as u8, sys).map_or(TVal::Str("none".into()), |w| TVal::Int(i64::from(w)))
        }
        "isoweek" => iso_week(a, sys).map_or(TVal::Str("none".into()), |w| TVal::Int(i64::from(w))),
        "edate" => {
            add_months(a, n as i32, sys).map_or(TVal::Str("none".into()), |v| TVal::Int(v as i64))
        }
        "days360" => TVal::Int(days360(
            a,
            case.num("b").ok_or("missing b")?,
            case.bool("us").unwrap_or(true),
        ) as i64),
        "yearfrac" => yearfrac(a, case.num("b").ok_or("missing b")?, n as u8)
            .map_or(TVal::Str("none".into()), TVal::Float),
        _ => return Err(format!("unknown f {f}")),
    };
    let want = case.get("expected").ok_or("missing expected")?;
    let ok = match (&got, want) {
        (TVal::Float(g), TVal::Float(w)) => (g - w).abs() <= 1e-12 * w.abs().max(1.0),
        (TVal::Float(g), TVal::Int(w)) => (g - *w as f64).abs() <= 1e-12,
        _ => &got == want,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("got {}", got.render()))
    }
}

#[test]
fn datetime_golden() {
    let root = minitoml::workspace_root(env!("CARGO_MANIFEST_DIR"));
    let src = std::fs::read_to_string(root.join("testdata/numfmt/datetime.toml")).unwrap();
    let doc = minitoml::parse(&src).unwrap();
    let allow = minitoml::known_diffs(&root);
    let cases = doc.arr("case");
    assert!(cases.len() >= 150, "corpus too small");
    let mut hard = Vec::new();
    for (i, c) in cases.iter().enumerate() {
        if let Err(e) = run(c) {
            let id = format!("datetime.toml:{i}");
            let verified = c.str("status") == Some("verified");
            let line = format!("{id} {} -> {e}", c.render());
            if verified || !allow.contains(&id) {
                hard.push(line);
            } else {
                eprintln!("known diff: {line}");
            }
        }
    }
    assert!(hard.is_empty(), "golden failures:\n{}", hard.join("\n"));
}
