//! End-to-end: the real binary runs the whole suite at a tiny size (child process per
//! scenario), then `report` renders the result file, alone and against itself.
use std::process::Command;

const EXE: &str = env!("CARGO_BIN_EXE_vg-bench");

#[test]
fn suite_runs_end_to_end_at_a_tiny_size() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let res = dir.path().join("results.json");
    let md = dir.path().join("results.md");
    let out = Command::new(EXE)
        .args([
            "suite",
            "--sizes",
            "300K",
            "--recalc-cells",
            "5000",
            "--timeout",
            "120",
        ])
        .arg("--dir")
        .arg(&data)
        .arg("--out")
        .arg(&res)
        .arg("--md")
        .arg(&md)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(std::fs::read_to_string(&md).unwrap(), stdout);

    let r = vg_bench::suite::SuiteResults::load(&res).unwrap();
    // 6 file scenarios x 2 formats + 2 size-independent ones, all measured.
    assert_eq!(r.results.len(), 14, "{stdout}");
    for x in &r.results {
        assert_eq!(
            x.outcome.status,
            vg_bench::scenario::Status::Ok,
            "{} {}: {}",
            x.scenario,
            x.format,
            x.outcome.note
        );
        assert!(x.outcome.time_s.is_some_and(|t| t >= 0.0));
        assert!(!x.outcome.note.contains("WARNING"), "{}", x.outcome.note);
        if cfg!(target_os = "linux") {
            assert!(x.outcome.peak_rss_mb.is_some_and(|m| m > 0.0));
        }
    }
    assert_eq!(r.files.len(), 2);
    assert!(stdout.contains("| scenario | format | 300K |"), "{stdout}");
    assert!(stdout.contains("| sort | csv |"), "{stdout}");
    assert!(stdout.contains("| recalc-chain | 5000 |"), "{stdout}");
    // Data files are kept for reuse; scratch output is gone.
    let names: Vec<String> = std::fs::read_dir(&data)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");

    // A second run reuses the files; the report compares the runs.
    let res2 = dir.path().join("results2.json");
    let out = Command::new(EXE)
        .args(["suite", "--sizes", "300K", "--formats", "csv"])
        .args(["--scenarios", "load,stats", "--clean"])
        .arg("--dir")
        .arg(&data)
        .arg("--out")
        .arg(&res2)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("reusing"));
    let out = Command::new(EXE)
        .arg("report")
        .arg(&res2)
        .arg("--base")
        .arg(&res)
        .output()
        .unwrap();
    assert!(out.status.success());
    let cmp = String::from_utf8_lossy(&out.stdout);
    assert!(cmp.contains("change against the base run"), "{cmp}");
    assert!(cmp.contains("| load | csv |"), "{cmp}");
    assert!(cmp.contains('%'), "{cmp}");
    // --clean removed the CSV after its scenarios.
    assert!(!std::fs::read_dir(&data).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".csv")));
}

#[test]
fn infeasible_xlsx_is_reported_as_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let res = dir.path().join("r.json");
    // A 5 GB XLSX cannot fit a 100 MB budget: nothing is generated, everything is skipped.
    let out = Command::new(EXE)
        .args([
            "suite",
            "--sizes",
            "5G",
            "--formats",
            "xlsx",
            "--mem-budget-mb",
            "100",
        ])
        .args(["--scenarios", "load,sort"])
        .arg("--dir")
        .arg(dir.path())
        .arg("--out")
        .arg(&res)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = vg_bench::suite::SuiteResults::load(&res).unwrap();
    assert_eq!(r.results.len(), 2);
    assert!(r
        .results
        .iter()
        .all(|x| x.outcome.status == vg_bench::scenario::Status::Skipped));
    assert!(r.files.is_empty());
    let md = String::from_utf8_lossy(&out.stdout);
    assert!(md.contains("skipped[^1]"), "{md}");
    assert!(md.contains("memory budget"), "{md}");
}

#[test]
fn cli_rejects_bad_arguments() {
    for args in [
        vec!["suite"],
        vec!["suite", "--dir", "x", "--sizes", "abc"],
        vec!["suite", "--dir", "x", "--formats", "ods"],
        vec!["suite", "--dir", "x", "--scenarios", "nope"],
        vec!["suite", "--dir", "x", "--timeout", "inf"],
        vec!["suite", "--dir", "x", "--timeout", "0"],
        vec![
            "scenario",
            "--name",
            "load",
            "--timeout",
            "NaN",
            "--out",
            "x",
        ],
        vec!["report"],
        vec!["report", "/no/such/results.json"],
        vec!["scenario", "--name", "nope", "--out", "x"],
        vec![
            "gen-xlsx",
            "--rows",
            "10",
            "--profile",
            "quoted",
            "--out",
            "/tmp/x.xlsx",
        ],
        vec!["bogus"],
    ] {
        let out = Command::new(EXE).args(&args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
    }
}

#[test]
fn gen_xlsx_cli() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("g.xlsx");
    let out = Command::new(EXE)
        .args(["gen-xlsx", "--rows", "100", "--cols", "5", "--seed", "2"])
        .arg("--out")
        .arg(&f)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(std::fs::read(&f).unwrap().starts_with(b"PK\x03\x04"));
}
