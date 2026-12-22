//! Markdown reports of suite result files (`vg-bench report results.json [--base old.json]`).
//!
//! Main table: one row per (scenario, format), one column per size; each cell is
//! `time · peak RSS`. With a base file every number gets a `(+x%)` delta against the base.
//! Size-independent scenarios (recalc) get a second table. Skip/failure reasons become
//! numbered footnotes.
use crate::json::Json;
use crate::scenario::{Outcome, Scenario, Status};
use crate::suite::{ResultRow, SuiteResults};
use std::fmt::Write as _;

/// Human-friendly duration: `0.42 ms`, `123 ms`, `12.3 s`, `734 s`.
pub fn fmt_time(s: f64) -> String {
    if !s.is_finite() {
        "n/a".into()
    } else if s < 0.001 {
        format!("{:.2} ms", s * 1e3)
    } else if s < 1.0 {
        format!("{:.0} ms", s * 1e3)
    } else if s < 100.0 {
        format!("{s:.1} s")
    } else {
        format!("{s:.0} s")
    }
}

/// Decimal megabytes: `0.3 MB`, `456 MB`, `1.23 GB`, or `n/a`.
pub fn fmt_mb(mb: Option<f64>) -> String {
    match mb {
        Some(m) if m >= 1000.0 => format!("{:.2} GB", m / 1000.0),
        Some(m) if m < 10.0 => format!("{m:.1} MB"),
        Some(m) => format!("{m:.0} MB"),
        None => "n/a".into(),
    }
}

/// Signed percentage change from `base` to `new` (`+12%`, `-3.5%`), None if undefined.
pub fn delta(base: Option<f64>, new: Option<f64>) -> Option<String> {
    let (b, n) = (base?, new?);
    if !(b.is_finite() && n.is_finite()) || b == 0.0 {
        return None;
    }
    let p = (n - b) / b * 100.0;
    Some(if p.abs() < 10.0 {
        format!("{p:+.1}%")
    } else {
        format!("{p:+.0}%")
    })
}

/// One-line summary of an outcome (progress output).
pub fn brief(o: &Outcome) -> String {
    match o.status {
        Status::Ok => {
            let mut s = format!(
                "{} (peak RSS {})",
                fmt_time(o.time_s.unwrap_or(f64::NAN)),
                fmt_mb(o.peak_rss_mb)
            );
            if !o.note.is_empty() {
                let _ = write!(s, " - {}", o.note);
            }
            s
        }
        st => format!("{}: {}", st.name(), o.note),
    }
}

/// Collects footnotes, numbering each distinct text once.
#[derive(Default)]
struct Notes(Vec<String>);

impl Notes {
    fn mark(&mut self, text: &str) -> String {
        let i = match self.0.iter().position(|t| t == text) {
            Some(i) => i,
            None => {
                self.0.push(text.to_string());
                self.0.len() - 1
            }
        };
        format!("[^{}]", i + 1)
    }
}

fn cell(o: &Outcome, base: Option<&Outcome>, notes: &mut Notes) -> String {
    match o.status {
        Status::Ok => {
            let t = o.time_s.unwrap_or(f64::NAN);
            let mut s = fmt_time(t);
            let b_ok = base.filter(|b| b.status == Status::Ok);
            if let Some(d) = b_ok.and_then(|b| delta(b.time_s, o.time_s)) {
                let _ = write!(s, " ({d})");
            }
            let _ = write!(s, " · {}", fmt_mb(o.peak_rss_mb));
            if let Some(d) = b_ok.and_then(|b| delta(b.peak_rss_mb, o.peak_rss_mb)) {
                let _ = write!(s, " ({d})");
            }
            if o.note.contains("WARNING") {
                s.push_str(&notes.mark(&o.note));
            }
            s
        }
        st => format!("{}{}", st.name(), notes.mark(&o.note)),
    }
}

fn find<'a>(r: &'a SuiteResults, sc: &str, format: &str, size: &str) -> Option<&'a ResultRow> {
    r.results
        .iter()
        .find(|x| x.scenario == sc && x.format == format && x.size == size)
}

/// Scenario ids in report order: known scenarios first, then any others as they appear.
fn scenario_order(r: &SuiteResults) -> Vec<String> {
    let mut v: Vec<String> = Scenario::ALL.iter().map(|s| s.name().to_string()).collect();
    for x in &r.results {
        if !v.contains(&x.scenario) {
            v.push(x.scenario.clone());
        }
    }
    v
}

fn file_table(r: &SuiteResults, out: &mut String) {
    if r.files.is_empty() {
        return;
    }
    out.push_str(
        "\n| file | rows x cols | on disk | CSV-equivalent | sheet XML | generated in |\n",
    );
    out.push_str("|---|---|---|---|---|---|\n");
    let mb = |j: &Json, k: &str| j.get(k).and_then(Json::as_f64).map(|b| b / 1e6);
    for f in &r.files {
        let s = |k: &str| f.get(k).and_then(Json::as_str).unwrap_or("?").to_string();
        let n = |k: &str| f.get(k).and_then(Json::as_f64).unwrap_or(0.0);
        let _ = writeln!(
            out,
            "| {} {} | {} x {} | {} | {} | {} | {} |",
            s("format"),
            s("size"),
            n("rows") as u64,
            n("cols") as u64,
            fmt_mb(mb(f, "bytes")),
            fmt_mb(mb(f, "csv_equiv_bytes")),
            mb(f, "sheet_xml_bytes").map_or("-".to_string(), |m| fmt_mb(Some(m))),
            f.get("gen_s")
                .and_then(Json::as_f64)
                .map_or("reused".to_string(), fmt_time),
        );
    }
}

/// One-sentence machine statement from a result file's `machine` object, e.g.
/// `Machine: Intel Xeon @ 2.10GHz, 4 logical CPUs, 16.5 GB RAM, linux 6.18 x86_64.`
pub fn machine_line(r: &SuiteResults) -> Option<String> {
    if r.machine.is_empty() {
        return None;
    }
    let get = |k: &str| r.machine.iter().find(|(n, _)| n == k).map(|(_, v)| v);
    let s = |k: &str| get(k).and_then(Json::as_str).map(str::to_string);
    let n = |k: &str| get(k).and_then(Json::as_f64);
    let mut parts = Vec::new();
    parts.push(s("cpu_model").unwrap_or_else(|| "unknown CPU".into()));
    if let Some(c) = n("cpus") {
        parts.push(format!("{c:.0} logical CPUs"));
    }
    if let Some(m) = n("mem_total_mb") {
        parts.push(format!("{} RAM", fmt_mb(Some(m))));
    }
    let os = [s("os"), s("kernel"), s("arch")]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    if !os.is_empty() {
        parts.push(os);
    }
    Some(format!("Machine: {}.", parts.join(", ")))
}

/// Markdown comparison table(s) for `r`, with deltas against `base` when given.
pub fn markdown(r: &SuiteResults, base: Option<&SuiteResults>) -> String {
    let mut out = String::new();
    let mut notes = Notes::default();
    let mut sizes = r.sizes.clone();
    for x in &r.results {
        if x.size != "-" && !sizes.contains(&x.size) {
            sizes.push(x.size.clone());
        }
    }
    let mut formats: Vec<String> = Vec::new();
    for x in &r.results {
        if x.format != "-" && !formats.contains(&x.format) {
            formats.push(x.format.clone());
        }
    }
    formats.sort();
    let order = scenario_order(r);
    if let Some(m) = machine_line(r) {
        let _ = writeln!(out, "{m}\n");
    }
    let _ = writeln!(
        out,
        "Cells: time of the measured operation · peak RSS of its process (decimal MB/GB; {} page cache){}.",
        r.cache,
        if base.is_some() {
            "; (±%) = change against the base run"
        } else {
            ""
        }
    );
    if !sizes.is_empty() && !formats.is_empty() {
        out.push_str("\n| scenario | format |");
        for s in &sizes {
            let _ = write!(out, " {s} |");
        }
        out.push_str("\n|---|---|");
        for _ in &sizes {
            out.push_str("---|");
        }
        out.push('\n');
        for sc in &order {
            for f in &formats {
                if !sizes.iter().any(|s| find(r, sc, f, s).is_some()) {
                    continue;
                }
                let _ = write!(out, "| {sc} | {f} |");
                for s in &sizes {
                    let c = match find(r, sc, f, s) {
                        Some(x) => {
                            let b = base.and_then(|b| find(b, sc, f, s)).map(|b| &b.outcome);
                            cell(&x.outcome, b, &mut notes)
                        }
                        None => "-".into(),
                    };
                    let _ = write!(out, " {c} |");
                }
                out.push('\n');
            }
        }
    }
    let others: Vec<&ResultRow> = r.results.iter().filter(|x| x.size == "-").collect();
    if !others.is_empty() {
        out.push_str("\n| scenario | cells | full recalc | after editing A1 | setup (enter formulas) | peak RSS |\n");
        out.push_str("|---|---|---|---|---|---|\n");
        for x in others {
            let b = base
                .and_then(|b| find(b, &x.scenario, "-", "-"))
                .map(|b| &b.outcome);
            let o = &x.outcome;
            if o.status != Status::Ok {
                let _ = writeln!(
                    out,
                    "| {} | - | {}{} | - | - | - |",
                    x.scenario,
                    o.status.name(),
                    notes.mark(&o.note)
                );
                continue;
            }
            let with_delta = |v: Option<f64>, bv: Option<f64>, f: &dyn Fn(f64) -> String| {
                let mut s = v.map_or("n/a".to_string(), f);
                if let Some(d) = delta(bv, v) {
                    let _ = write!(s, " ({d})");
                }
                s
            };
            let bm = |k: &str| b.and_then(|b| b.metric(k));
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} |",
                x.scenario,
                o.metric("cells").map_or("?".into(), |c| format!("{c:.0}")),
                with_delta(o.time_s, b.and_then(|b| b.time_s), &fmt_time),
                with_delta(o.metric("edit_recalc_s"), bm("edit_recalc_s"), &fmt_time),
                with_delta(o.metric("setup_s"), bm("setup_s"), &fmt_time),
                with_delta(o.peak_rss_mb, b.and_then(|b| b.peak_rss_mb), &|m| {
                    fmt_mb(Some(m))
                }),
            );
        }
    }
    file_table(r, &mut out);
    if !notes.0.is_empty() {
        out.push('\n');
        for (i, n) in notes.0.iter().enumerate() {
            let text = if n.is_empty() { "(no details)" } else { n };
            let _ = writeln!(out, "[^{}]: {}", i + 1, text.replace('\n', " "));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(t: f64, rss: f64) -> Outcome {
        Outcome {
            status: Status::Ok,
            time_s: Some(t),
            peak_rss_mb: Some(rss),
            rss_anon_mb: None,
            metrics: vec![("edit_recalc_s".into(), 0.001), ("cells".into(), 1e6)],
            note: String::new(),
        }
    }

    fn row(sc: &str, f: &str, s: &str, o: Outcome) -> ResultRow {
        ResultRow {
            scenario: sc.into(),
            format: f.into(),
            size: s.into(),
            outcome: o,
        }
    }

    fn sample(scale: f64) -> SuiteResults {
        SuiteResults {
            machine: Vec::new(),
            cache: "warm".into(),
            sizes: vec!["100M".into(), "5G".into()],
            files: vec![Json::Obj(vec![
                ("format".into(), Json::str("csv")),
                ("size".into(), Json::str("100M")),
                ("rows".into(), Json::Num(10.0)),
                ("cols".into(), Json::Num(12.0)),
                ("bytes".into(), Json::Num(1e8)),
                ("csv_equiv_bytes".into(), Json::Num(1e8)),
                ("sheet_xml_bytes".into(), Json::Null),
                ("gen_s".into(), Json::Num(2.0)),
            ])],
            results: vec![
                row("sort", "csv", "100M", ok(2.0 * scale, 300.0)),
                row("sort", "csv", "5G", ok(120.0, 900.0)),
                row("sort", "xlsx", "100M", ok(0.5, 1500.0)),
                row(
                    "sort",
                    "xlsx",
                    "5G",
                    Outcome::other(Status::Skipped, "too big"),
                ),
                row(
                    "load",
                    "xlsx",
                    "5G",
                    Outcome::other(Status::Skipped, "too big"),
                ),
                row("recalc", "-", "-", ok(0.8 * scale, 700.0)),
            ],
        }
    }

    #[test]
    fn formatting() {
        assert_eq!(fmt_time(0.0004), "0.40 ms");
        assert_eq!(fmt_time(0.1234), "123 ms");
        assert_eq!(fmt_time(12.34), "12.3 s");
        assert_eq!(fmt_time(734.4), "734 s");
        assert_eq!(fmt_time(f64::NAN), "n/a");
        assert_eq!(fmt_mb(Some(456.4)), "456 MB");
        assert_eq!(fmt_mb(Some(1234.0)), "1.23 GB");
        assert_eq!(fmt_mb(Some(0.31)), "0.3 MB");
        assert_eq!(fmt_mb(None), "n/a");
        assert_eq!(delta(Some(2.0), Some(1.0)).unwrap(), "-50%");
        assert_eq!(delta(Some(100.0), Some(103.0)).unwrap(), "+3.0%");
        assert_eq!(delta(Some(0.0), Some(1.0)), None);
        assert_eq!(delta(None, Some(1.0)), None);
    }

    #[test]
    fn table_layout() {
        let md = markdown(&sample(1.0), None);
        let lines: Vec<&str> = md.lines().collect();
        assert!(lines.contains(&"| scenario | format | 100M | 5G |"), "{md}");
        assert!(
            lines.contains(&"| sort | csv | 2.0 s · 300 MB | 120 s · 900 MB |"),
            "{md}"
        );
        assert!(
            lines.contains(&"| sort | xlsx | 500 ms · 1.50 GB | skipped[^1] |"),
            "{md}"
        );
        // Same reason => same footnote.
        assert!(lines.contains(&"| load | xlsx | - | skipped[^1] |"), "{md}");
        assert!(lines.contains(&"[^1]: too big"), "{md}");
        assert!(
            md.contains("| recalc | 1000000 | 800 ms | 1 ms | n/a | 700 MB |"),
            "{md}"
        );
        assert!(
            md.contains("| csv 100M | 10 x 12 | 100 MB | 100 MB | - | 2.0 s |"),
            "{md}"
        );
        // `load` rows come before `sort` rows (scenario order).
        let load = md.find("| load |").unwrap();
        let sort = md.find("| sort |").unwrap();
        assert!(load < sort);
    }

    #[test]
    fn comparison() {
        let base = sample(1.0);
        let new = sample(0.5);
        let md = markdown(&new, Some(&base));
        assert!(
            md.contains("| sort | csv | 1.0 s (-50%) · 300 MB (+0.0%) | 120 s (+0.0%)"),
            "{md}"
        );
        assert!(md.contains("| recalc | 1000000 | 400 ms (-50%) |"), "{md}");
        assert!(md.contains("change against the base run"));
    }

    #[test]
    fn machine_statement() {
        let mut r = sample(1.0);
        assert_eq!(machine_line(&r), None);
        assert!(!markdown(&r, None).contains("Machine:"));
        r.machine = vec![
            ("os".into(), Json::str("linux")),
            ("arch".into(), Json::str("x86_64")),
            ("cpus".into(), Json::Num(4.0)),
            ("cpu_model".into(), Json::str("Xeon")),
            ("mem_total_mb".into(), Json::Num(16473.0)),
            ("kernel".into(), Json::str("6.18")),
        ];
        let line = "Machine: Xeon, 4 logical CPUs, 16.47 GB RAM, linux 6.18 x86_64.";
        assert_eq!(machine_line(&r).unwrap(), line);
        assert!(markdown(&r, None).starts_with(line));
    }

    #[test]
    fn brief_lines() {
        assert_eq!(brief(&ok(1.5, 10.0)), "1.5 s (peak RSS 10 MB)");
        assert_eq!(
            brief(&Outcome::other(Status::Timeout, "slow")),
            "timeout: slow"
        );
    }
}
