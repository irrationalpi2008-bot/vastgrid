//! `vg-bench suite`: generates (or reuses) one file per format and size, then runs every
//! scenario in a fresh child process (`current_exe() scenario ...`) so each scenario reports
//! its own peak RSS, and collects everything into one JSON result file.
//!
//! Time bounds: the child cancels its job when the scenario deadline passes and reports
//! `timeout`; if it does not exit within a grace period the parent kills it.
use crate::json::Json;
use crate::plan::{plan_file, FilePlan, Format, Size, SUITE_PROFILE};
use crate::scenario::{Outcome, Scenario, Status};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Schema tag written into result files.
pub const SCHEMA: &str = "vg-bench-suite/1";
/// Extra time a child gets after its own deadline before it is killed.
pub const KILL_GRACE: Duration = Duration::from_secs(30);

/// Everything `vg-bench suite` needs.
#[derive(Clone, Debug)]
pub struct SuiteOptions {
    /// Byte targets (CSV-equivalent payload, see [`crate::plan`]).
    pub sizes: Vec<Size>,
    /// Formats to test.
    pub formats: Vec<Format>,
    /// Scenarios to run (file scenarios run per format and size, the others once).
    pub scenarios: Vec<Scenario>,
    /// Where generated files live (reused across runs) and save output goes.
    pub dir: PathBuf,
    /// Generator seed.
    pub seed: u64,
    /// Per-scenario deadline.
    pub timeout: Duration,
    /// Formula cells for the recalc scenarios.
    pub recalc_cells: u64,
    /// XLSX feasibility budget in MB (None = no check).
    pub mem_budget_mb: Option<f64>,
    /// Delete each generated file after its scenarios ran.
    pub clean: bool,
    /// Drop the OS page cache before every file scenario (Linux, needs root).
    pub cold: bool,
    /// Executable to re-invoke for child scenarios (normally `current_exe()`).
    pub exe: PathBuf,
}

/// One generated (or reused) data file.
#[derive(Clone, Debug, PartialEq)]
pub struct FileInfo {
    /// The plan it was made from.
    pub plan: FilePlan,
    /// Path on disk.
    pub path: PathBuf,
    /// Size on disk.
    pub bytes: u64,
    /// Uncompressed sheet XML (XLSX only).
    pub sheet_xml_bytes: Option<u64>,
    /// Generation time (None when reused).
    pub gen_s: Option<f64>,
}

/// One row of the result file.
#[derive(Clone, Debug, PartialEq)]
pub struct ResultRow {
    /// Scenario id.
    pub scenario: String,
    /// `csv`, `xlsx`, or `-` for size-independent scenarios.
    pub format: String,
    /// Size label, or `-`.
    pub size: String,
    /// What happened.
    pub outcome: Outcome,
}

impl ResultRow {
    /// JSON object form.
    pub fn to_json(&self) -> Json {
        let mut o = vec![
            ("scenario".to_string(), Json::str(self.scenario.clone())),
            ("format".to_string(), Json::str(self.format.clone())),
            ("size".to_string(), Json::str(self.size.clone())),
        ];
        if let Json::Obj(m) = self.outcome.to_json() {
            o.extend(m);
        }
        Json::Obj(o)
    }
    /// Inverse of [`ResultRow::to_json`].
    pub fn from_json(j: &Json) -> Result<ResultRow, String> {
        let s = |k: &str| {
            j.get(k)
                .and_then(Json::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("result entry without {k}"))
        };
        Ok(ResultRow {
            scenario: s("scenario")?,
            format: s("format")?,
            size: s("size")?,
            outcome: Outcome::from_json(j)?,
        })
    }
}

/// A whole result file.
#[derive(Clone, Debug, PartialEq)]
pub struct SuiteResults {
    /// Machine description (os, cpu, memory ...).
    pub machine: Vec<(String, Json)>,
    /// `warm` or `cold` page cache.
    pub cache: String,
    /// Size labels in the order they were requested (column order of reports).
    pub sizes: Vec<String>,
    /// Generated files.
    pub files: Vec<Json>,
    /// Scenario results.
    pub results: Vec<ResultRow>,
}

impl SuiteResults {
    /// JSON document form.
    pub fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("schema".into(), Json::str(SCHEMA)),
            ("machine".into(), Json::Obj(self.machine.clone())),
            ("cache".into(), Json::str(self.cache.clone())),
            (
                "sizes".into(),
                Json::Arr(self.sizes.iter().map(|s| Json::str(s.clone())).collect()),
            ),
            ("files".into(), Json::Arr(self.files.clone())),
            (
                "results".into(),
                Json::Arr(self.results.iter().map(ResultRow::to_json).collect()),
            ),
        ])
    }
    /// Parses a result file.
    pub fn from_json(j: &Json) -> Result<SuiteResults, String> {
        if j.get("schema").and_then(Json::as_str) != Some(SCHEMA) {
            return Err(format!("not a {SCHEMA} result file"));
        }
        let results = j
            .get("results")
            .and_then(Json::as_arr)
            .ok_or("missing results")?
            .iter()
            .map(ResultRow::from_json)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SuiteResults {
            machine: j
                .get("machine")
                .and_then(Json::as_obj)
                .map(<[_]>::to_vec)
                .unwrap_or_default(),
            cache: j
                .get("cache")
                .and_then(Json::as_str)
                .unwrap_or("warm")
                .to_string(),
            sizes: j
                .get("sizes")
                .and_then(Json::as_arr)
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            files: j
                .get("files")
                .and_then(Json::as_arr)
                .map(<[_]>::to_vec)
                .unwrap_or_default(),
            results,
        })
    }
    /// Reads and parses a result file.
    pub fn load(path: &Path) -> Result<SuiteResults, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let j = Json::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        SuiteResults::from_json(&j).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// Description of the machine running the suite.
pub fn machine_info() -> Vec<(String, Json)> {
    let mut m = vec![
        ("os".to_string(), Json::str(std::env::consts::OS)),
        ("arch".to_string(), Json::str(std::env::consts::ARCH)),
        (
            "cpus".to_string(),
            Json::Num(
                std::thread::available_parallelism()
                    .map(|n| n.get() as f64)
                    .unwrap_or(0.0),
            ),
        ),
    ];
    if let Some(c) = crate::mem::cpu_model() {
        m.push(("cpu_model".into(), Json::str(c)));
    }
    if let Some(t) = crate::mem::total_mb() {
        m.push(("mem_total_mb".into(), Json::Num(t.round())));
    }
    if let Ok(k) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
        m.push(("kernel".into(), Json::str(k.trim())));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as f64)
        .unwrap_or(0.0);
    m.push(("unix_time".into(), Json::Num(now)));
    m
}

/// Reads a file once sequentially so later scenarios see a warm page cache.
fn warm_file(path: &Path) -> std::io::Result<()> {
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; 1 << 20];
    while f.read(&mut buf)? > 0 {}
    Ok(())
}

/// Drops the Linux page cache (root only). Returns an error description otherwise.
fn drop_caches() -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("cold cache is only supported on Linux".into());
    }
    let _ = Command::new("sync").status();
    std::fs::write("/proc/sys/vm/drop_caches", "3")
        .map_err(|e| format!("cannot drop caches (needs root): {e}"))
}

/// Generates the planned file unless an identical one (same name => same content) exists.
pub fn ensure_file(plan: &FilePlan, dir: &Path) -> Result<FileInfo, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(&plan.file_name);
    let mut gen_s = None;
    if !path.is_file() {
        let t = Instant::now();
        match plan.format {
            Format::Csv => {
                // Written under a temporary name so an interrupted run never leaves a short
                // file that a later run would reuse.
                let part = dir.join(format!("{}.part", plan.file_name));
                crate::generate(SUITE_PROFILE, plan.rows, plan.cols, plan.seed, &part)
                    .map_err(|e| format!("{}: {e}", part.display()))?;
                std::fs::rename(&part, &path).map_err(|e| format!("{}: {e}", path.display()))?;
            }
            Format::Xlsx => {
                // The XLSX writer itself writes `<out>.tmp` and renames.
                crate::xlsxgen::generate_xlsx(
                    SUITE_PROFILE,
                    plan.rows,
                    plan.cols,
                    plan.seed,
                    &path,
                )
                .map_err(|e| format!("{}: {e}", path.display()))?;
            }
        }
        gen_s = Some(t.elapsed().as_secs_f64());
    }
    let bytes = std::fs::metadata(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .len();
    let sheet_xml_bytes = match plan.format {
        Format::Xlsx => crate::xlsxgen::sheet_xml_bytes(&path),
        Format::Csv => None,
    };
    Ok(FileInfo {
        plan: plan.clone(),
        path,
        bytes,
        sheet_xml_bytes,
        gen_s,
    })
}

fn file_json(f: &FileInfo) -> Json {
    Json::Obj(vec![
        ("format".into(), Json::str(f.plan.format.name())),
        ("size".into(), Json::str(f.plan.size.label.clone())),
        ("target_bytes".into(), Json::Num(f.plan.size.bytes as f64)),
        ("path".into(), Json::str(f.path.display().to_string())),
        ("rows".into(), Json::Num(f.plan.rows as f64)),
        ("cols".into(), Json::Num(f.plan.cols as f64)),
        ("bytes".into(), Json::Num(f.bytes as f64)),
        (
            "csv_equiv_bytes".into(),
            Json::Num(f.plan.csv_equiv_bytes as f64),
        ),
        (
            "sheet_xml_bytes".into(),
            Json::opt_num(f.sheet_xml_bytes.map(|b| b as f64)),
        ),
        ("gen_s".into(), Json::opt_num(f.gen_s)),
    ])
}

/// Deletes save output left in `scratch` by the child `pid` (None: by any earlier run).
/// Save scenarios write `vgb-save-<pid>.<ext>` (plus the writers' `<name>.tmp`).
pub fn remove_save_leftovers(scratch: &Path, pid: Option<u32>) {
    let prefix = match pid {
        Some(p) => format!("vgb-save-{p}."),
        None => "vgb-save-".to_string(),
    };
    let Ok(rd) = std::fs::read_dir(scratch) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let stale_result = pid.is_none() && name.starts_with("vgb-result-");
        if name.starts_with(&prefix) || stale_result {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Runs one scenario in a child process with a deadline; kills it after [`KILL_GRACE`].
pub fn run_child(
    exe: &Path,
    sc: Scenario,
    file: Option<&Path>,
    scratch: &Path,
    timeout: Duration,
    recalc_cells: u64,
) -> Outcome {
    if let Err(e) = std::fs::create_dir_all(scratch) {
        return Outcome::other(Status::Failed, format!("{}: {e}", scratch.display()));
    }
    let out = scratch.join(format!(
        "vgb-result-{}-{}.json",
        std::process::id(),
        sc.name()
    ));
    let _ = std::fs::remove_file(&out);
    let mut cmd = Command::new(exe);
    cmd.arg("scenario")
        .arg("--name")
        .arg(sc.name())
        .arg("--scratch")
        .arg(scratch)
        .arg("--timeout")
        .arg(timeout.as_secs_f64().to_string())
        .arg("--recalc-cells")
        .arg(recalc_cells.to_string())
        .arg("--out")
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(f) = file {
        cmd.arg("--file").arg(f);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::other(Status::Failed, format!("spawn {}: {e}", exe.display())),
    };
    let pid = child.id();
    let kill_at = Instant::now() + timeout.saturating_add(KILL_GRACE);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(Some(s)),
            Ok(None) if Instant::now() > kill_at => {
                let _ = child.kill();
                let _ = child.wait();
                break Ok(None);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                // Never leave an unsupervised child running.
                let _ = child.kill();
                let _ = child.wait();
                break Err(e);
            }
        }
    };
    // A killed or crashed save leaves its output (and the writer's temp file) behind.
    remove_save_leftovers(scratch, Some(pid));
    let status = match status {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_file(&out);
            return Outcome::other(Status::Failed, format!("wait: {e}"));
        }
    };
    let Some(status) = status else {
        let _ = std::fs::remove_file(&out);
        return Outcome::other(
            Status::Timeout,
            format!("killed after {:.0} s", (timeout + KILL_GRACE).as_secs_f64()),
        );
    };
    let parsed = std::fs::read_to_string(&out)
        .map_err(|e| e.to_string())
        .and_then(|t| Json::parse(&t))
        .and_then(|j| Outcome::from_json(&j));
    let _ = std::fs::remove_file(&out);
    match parsed {
        Ok(o) => o,
        Err(e) => Outcome::other(
            Status::Failed,
            format!("child exited with {status} without a result ({e})"),
        ),
    }
}

/// Runs the suite. `log` receives one line per step (progress on stderr in the CLI).
pub fn run_suite(opts: &SuiteOptions, log: &mut dyn FnMut(&str)) -> Result<SuiteResults, String> {
    if opts.cold {
        // Fail up front rather than label warm numbers "cold".
        drop_caches().map_err(|e| format!("--cold: {e}"))?;
    }
    let mut res = SuiteResults {
        machine: machine_info(),
        cache: if opts.cold { "cold" } else { "warm" }.into(),
        sizes: opts.sizes.iter().map(|s| s.label.clone()).collect(),
        files: Vec::new(),
        results: Vec::new(),
    };
    let scratch = opts.dir.join("scratch");
    // Output of earlier runs that were killed or crashed mid-save.
    remove_save_leftovers(&scratch, None);
    let mut drop_failed = false;
    let file_scenarios: Vec<Scenario> = opts
        .scenarios
        .iter()
        .copied()
        .filter(|s| s.needs_file())
        .collect();
    for size in &opts.sizes {
        for &format in &opts.formats {
            if file_scenarios.is_empty() {
                continue;
            }
            let row = |sc: Scenario, outcome: Outcome| ResultRow {
                scenario: sc.name().into(),
                format: format.name().into(),
                size: size.label.clone(),
                outcome,
            };
            let plan = match plan_file(format, size, opts.seed, opts.mem_budget_mb) {
                Ok(p) => p,
                Err(reason) => {
                    log(&format!(
                        "{} {}: skipped: {reason}",
                        format.name(),
                        size.label
                    ));
                    for &sc in &file_scenarios {
                        res.results
                            .push(row(sc, Outcome::other(Status::Skipped, reason.clone())));
                    }
                    continue;
                }
            };
            log(&format!(
                "{} {}: {} rows x {} cols ({})",
                format.name(),
                size.label,
                plan.rows,
                plan.cols,
                plan.file_name
            ));
            let info = match ensure_file(&plan, &opts.dir) {
                Ok(i) => i,
                Err(e) => {
                    log(&format!("  generation failed: {e}"));
                    for &sc in &file_scenarios {
                        res.results.push(row(
                            sc,
                            Outcome::other(Status::Failed, format!("generation failed: {e}")),
                        ));
                    }
                    continue;
                }
            };
            match info.gen_s {
                Some(s) => log(&format!(
                    "  generated {:.1} MB in {s:.1} s",
                    info.bytes as f64 / 1e6
                )),
                None => log(&format!("  reusing {:.1} MB", info.bytes as f64 / 1e6)),
            }
            res.files.push(file_json(&info));
            for &sc in &file_scenarios {
                let mut cache_note = None;
                if opts.cold {
                    if let Err(e) = drop_caches() {
                        drop_failed = true;
                        cache_note = Some(format!("page cache NOT dropped: {e}"));
                    }
                } else if let Err(e) = warm_file(&info.path) {
                    cache_note = Some(format!("warm-up read failed: {e}"));
                }
                let mut o = run_child(
                    &opts.exe,
                    sc,
                    Some(&info.path),
                    &scratch,
                    opts.timeout,
                    opts.recalc_cells,
                );
                if let Some(n) = cache_note {
                    o.note = if o.note.is_empty() {
                        n
                    } else {
                        format!("{}; {n}", o.note)
                    };
                }
                log(&format!("  {:<13} {}", sc.name(), crate::report::brief(&o)));
                res.results.push(row(sc, o));
            }
            if opts.clean {
                let _ = std::fs::remove_file(&info.path);
            }
        }
    }
    for sc in opts.scenarios.iter().copied().filter(|s| !s.needs_file()) {
        let o = run_child(
            &opts.exe,
            sc,
            None,
            &scratch,
            opts.timeout,
            opts.recalc_cells,
        );
        log(&format!("{:<15} {}", sc.name(), crate::report::brief(&o)));
        res.results.push(ResultRow {
            scenario: sc.name().into(),
            format: "-".into(),
            size: "-".into(),
            outcome: o,
        });
    }
    if drop_failed {
        res.cache = "warm (cold requested, drop failed)".into();
    }
    let _ = std::fs::remove_dir(&scratch);
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_roundtrip() {
        let r = SuiteResults {
            machine: machine_info(),
            cache: "warm".into(),
            sizes: vec!["1M".into()],
            files: vec![Json::Obj(vec![("rows".into(), Json::Num(3.0))])],
            results: vec![ResultRow {
                scenario: "sort".into(),
                format: "csv".into(),
                size: "1M".into(),
                outcome: Outcome::other(Status::Skipped, "why"),
            }],
        };
        let text = r.to_json().to_pretty();
        let back = SuiteResults::from_json(&Json::parse(&text).unwrap()).unwrap();
        assert_eq!(back, r);
        assert!(SuiteResults::from_json(&Json::Obj(vec![])).is_err());
    }

    #[test]
    fn ensure_file_reuses() {
        let dir = tempfile::tempdir().unwrap();
        let size = crate::plan::parse_size("200K").unwrap();
        for f in [Format::Csv, Format::Xlsx] {
            let plan = plan_file(f, &size, 1, None).unwrap();
            let a = ensure_file(&plan, dir.path()).unwrap();
            assert!(a.gen_s.is_some());
            let b = ensure_file(&plan, dir.path()).unwrap();
            assert!(b.gen_s.is_none());
            assert_eq!(a.bytes, b.bytes);
            assert_eq!(f == Format::Xlsx, a.sheet_xml_bytes.is_some());
        }
        // No temporary files left behind.
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[test]
    fn save_leftovers_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        for n in [
            "vgb-save-12.csv",
            "vgb-save-12.csv.tmp",
            "vgb-save-34.xlsx",
            "vgb-result-1-load.json",
            "keep.txt",
        ] {
            std::fs::write(dir.path().join(n), b"x").unwrap();
        }
        let names = || {
            let mut v: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        remove_save_leftovers(dir.path(), Some(12));
        assert_eq!(
            names(),
            ["keep.txt", "vgb-result-1-load.json", "vgb-save-34.xlsx"]
        );
        remove_save_leftovers(dir.path(), None);
        assert_eq!(names(), ["keep.txt"]);
    }

    #[test]
    fn child_spawn_failure_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let o = run_child(
            Path::new("/no/such/vg-bench"),
            Scenario::Load,
            None,
            dir.path(),
            Duration::from_secs(1),
            10,
        );
        assert_eq!(o.status, Status::Failed);
        assert!(o.note.contains("spawn"));
    }
}
