//! `vg-bench gen --rows N --cols M --profile numeric|wide|quoted|ragged --seed S --out FILE`
//! `vg-bench run FILE --json OUT.json`  (open-to-first-row, index, scroll fetch p99, sort, filter,
//! search, stats, peak RSS; output format: github-action-benchmark "customSmallerIsBetter").
use std::path::PathBuf;
use std::process::ExitCode;
use vg_bench::{generate, run_csv, to_json, Profile};

const USAGE: &str = "usage:
  vg-bench gen --rows N --cols M --profile numeric|wide|quoted|ragged --seed S --out FILE
  vg-bench run FILE --json OUT.json";

/// `--key value` lookup.
fn flag<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == key)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn num<T: std::str::FromStr>(args: &[String], key: &str, default: Option<T>) -> Result<T, String> {
    match flag(args, key) {
        Some(v) => v.parse().map_err(|_| format!("{key}: not a number: {v}")),
        None => default.ok_or_else(|| format!("missing {key}")),
    }
}

fn gen(args: &[String]) -> Result<(), String> {
    let rows: u64 = num(args, "--rows", None)?;
    let cols: u32 = num(args, "--cols", Some(12))?;
    let seed: u64 = num(args, "--seed", Some(1))?;
    let profile = flag(args, "--profile").unwrap_or("numeric");
    let profile = Profile::parse(profile).ok_or_else(|| format!("unknown profile {profile}"))?;
    let out = PathBuf::from(flag(args, "--out").ok_or("missing --out")?);
    let t = std::time::Instant::now();
    generate(profile, rows, cols, seed, &out).map_err(|e| format!("{}: {e}", out.display()))?;
    let len = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    eprintln!(
        "wrote {} ({:.1} MB, {rows} rows x {cols} cols) in {:.1}s",
        out.display(),
        len as f64 / 1e6,
        t.elapsed().as_secs_f64()
    );
    Ok(())
}

fn run(args: &[String]) -> Result<(), String> {
    let file = args
        .iter()
        .find(|a| !a.starts_with("--") && Some(a.as_str()) != flag(args, "--json"))
        .ok_or("missing FILE")?;
    let metrics = run_csv(std::path::Path::new(file)).map_err(|e| format!("{file}: {e}"))?;
    for m in &metrics {
        eprintln!(
            "{:<24} {:>12.3} {:<3} {}",
            m.name,
            m.value,
            m.unit,
            m.extra.as_deref().unwrap_or("")
        );
    }
    let json = to_json(&metrics);
    match flag(args, "--json") {
        Some(p) => std::fs::write(p, json).map_err(|e| format!("{p}: {e}"))?,
        None => print!("{json}"),
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("gen") => gen(&args[1..]),
        Some("run") => run(&args[1..]),
        _ => Err(USAGE.to_string()),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vg-bench: {e}");
            ExitCode::FAILURE
        }
    }
}
