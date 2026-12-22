//! `vg-bench gen --rows N --cols M --profile numeric|wide|quoted|ragged --seed S --out FILE`
//! `vg-bench run FILE --json OUT.json`  (open-to-first-row, index, scroll fetch p99, scan,
//! search, peak RSS; output format: github-action-benchmark "customSmallerIsBetter").
//! `vg-bench gen-xlsx ...`, `vg-bench suite ...`, `vg-bench report ...`: see `USAGE`.
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use vg_bench::plan::{default_mem_budget_mb, parse_sizes, Format};
use vg_bench::report::markdown;
use vg_bench::scenario::{run_scenario, Scenario, ScenarioArgs, DEFAULT_RECALC_CELLS};
use vg_bench::suite::{run_suite, SuiteOptions, SuiteResults};
use vg_bench::{generate, run_csv, to_json, Profile};

const USAGE: &str = "usage:
  vg-bench gen --rows N --cols M --profile numeric|wide|quoted|ragged --seed S --out FILE
  vg-bench gen-xlsx --rows N --cols M --profile numeric|wide --seed S --out FILE.xlsx
  vg-bench run FILE --json OUT.json
  vg-bench suite --dir DIR [--sizes 100M,1G,5G] [--formats csv,xlsx]
                 [--scenarios first-rows,load,sort,filter,stats,save,recalc,recalc-chain]
                 [--out results.json] [--md results.md] [--seed 1] [--timeout SECS]
                 [--recalc-cells N] [--mem-budget-mb MB] [--clean] [--cold] [--plan-only]
  vg-bench report results.json [--base before.json]
  vg-bench scenario --name NAME [--file FILE] --scratch DIR --timeout SECS --out R.json
                    (internal: one scenario in this process; used by `suite`)";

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

fn gen_xlsx(args: &[String]) -> Result<(), String> {
    let rows: u64 = num(args, "--rows", None)?;
    let cols: u32 = num(args, "--cols", Some(12))?;
    let seed: u64 = num(args, "--seed", Some(1))?;
    let profile = flag(args, "--profile").unwrap_or("numeric");
    let profile = Profile::parse(profile).ok_or_else(|| format!("unknown profile {profile}"))?;
    let out = PathBuf::from(flag(args, "--out").ok_or("missing --out")?);
    let t = std::time::Instant::now();
    let r = vg_bench::xlsxgen::generate_xlsx(profile, rows, cols, seed, &out)
        .map_err(|e| format!("{}: {e}", out.display()))?;
    eprintln!(
        "wrote {} ({:.1} MB, sheet XML {}, {rows} rows x {cols} cols) in {:.1}s",
        out.display(),
        r.bytes as f64 / 1e6,
        r.sheet_xml_bytes
            .map_or("?".to_string(), |b| format!("{:.1} MB", b as f64 / 1e6)),
        t.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Comma-separated list of names parsed with `parse`.
fn list<T>(
    args: &[String],
    key: &str,
    default: &str,
    parse: fn(&str) -> Option<T>,
) -> Result<Vec<T>, String> {
    flag(args, key)
        .unwrap_or(default)
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| parse(s.trim()).ok_or_else(|| format!("{key}: unknown value {s}")))
        .collect()
}

fn suite(args: &[String]) -> Result<(), String> {
    let dir = PathBuf::from(flag(args, "--dir").ok_or("missing --dir")?);
    let sizes = parse_sizes(flag(args, "--sizes").unwrap_or("100M"))?;
    let formats = list(args, "--formats", "csv,xlsx", Format::parse)?;
    let all: Vec<&str> = Scenario::ALL.iter().map(|s| s.name()).collect();
    let scenarios = list(args, "--scenarios", &all.join(","), Scenario::parse)?;
    let timeout: f64 = num(args, "--timeout", Some(1800.0))?;
    let budget = match flag(args, "--mem-budget-mb") {
        Some(_) => Some(num::<f64>(args, "--mem-budget-mb", None)?),
        None => default_mem_budget_mb(),
    };
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let opts = SuiteOptions {
        sizes,
        formats,
        scenarios,
        dir: dir.clone(),
        seed: num(args, "--seed", Some(1))?,
        timeout: Duration::from_secs_f64(timeout.max(1.0)),
        recalc_cells: num(args, "--recalc-cells", Some(DEFAULT_RECALC_CELLS))?,
        mem_budget_mb: budget,
        clean: args.iter().any(|a| a == "--clean"),
        cold: args.iter().any(|a| a == "--cold"),
        exe,
    };
    if args.iter().any(|a| a == "--plan-only") {
        for size in &opts.sizes {
            for &f in &opts.formats {
                match vg_bench::plan::plan_file(f, size, opts.seed, opts.mem_budget_mb) {
                    Ok(p) => println!(
                        "{} {}: {} rows x {} cols, ~{:.1} MB as CSV -> {}",
                        f.name(),
                        size.label,
                        p.rows,
                        p.cols,
                        p.csv_equiv_bytes as f64 / 1e6,
                        opts.dir.join(&p.file_name).display()
                    ),
                    Err(reason) => println!("{} {}: skipped: {reason}", f.name(), size.label),
                }
            }
        }
        return Ok(());
    }
    let res = run_suite(&opts, &mut |l| eprintln!("{l}"))?;
    let out = flag(args, "--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("results.json"));
    std::fs::write(&out, res.to_json().to_pretty())
        .map_err(|e| format!("{}: {e}", out.display()))?;
    let md = markdown(&res, None);
    if let Some(p) = flag(args, "--md") {
        std::fs::write(p, &md).map_err(|e| format!("{p}: {e}"))?;
    }
    eprintln!("results: {}", out.display());
    print!("{md}");
    Ok(())
}

fn report(args: &[String]) -> Result<(), String> {
    let base_flag = flag(args, "--base");
    let file = args
        .iter()
        .find(|a| !a.starts_with("--") && Some(a.as_str()) != base_flag)
        .ok_or("missing results.json")?;
    let r = SuiteResults::load(Path::new(file))?;
    let base = match base_flag {
        Some(b) => Some(SuiteResults::load(Path::new(b))?),
        None => None,
    };
    print!("{}", markdown(&r, base.as_ref()));
    Ok(())
}

fn scenario(args: &[String]) -> Result<(), String> {
    let name = flag(args, "--name").ok_or("missing --name")?;
    let sc = Scenario::parse(name).ok_or_else(|| format!("unknown scenario {name}"))?;
    let out = PathBuf::from(flag(args, "--out").ok_or("missing --out")?);
    let timeout: f64 = num(args, "--timeout", Some(1800.0))?;
    let a = ScenarioArgs {
        file: flag(args, "--file").map(PathBuf::from),
        scratch: flag(args, "--scratch")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir),
        timeout: Duration::from_secs_f64(timeout.max(0.001)),
        recalc_cells: num(args, "--recalc-cells", Some(DEFAULT_RECALC_CELLS))?,
    };
    let o = run_scenario(sc, &a);
    std::fs::write(&out, o.to_json().to_string()).map_err(|e| format!("{}: {e}", out.display()))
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
        Some("gen-xlsx") => gen_xlsx(&args[1..]),
        Some("run") => run(&args[1..]),
        Some("suite") => suite(&args[1..]),
        Some("report") => report(&args[1..]),
        Some("scenario") => scenario(&args[1..]),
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
