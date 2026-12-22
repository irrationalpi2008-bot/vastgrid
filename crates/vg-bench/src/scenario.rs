//! Scenario bodies. Each runs inside its own `vg-bench scenario ...` child process (see
//! [`crate::suite`]) so the peak RSS it reports belongs to that scenario alone.
//!
//! File scenarios go through `vg_doc::Document`, the integration layer the app uses: open
//! (CSV is memory-mapped and indexed in the background; XLSX streams into a columnar store),
//! then the operation via the same job API the UI drives, polled the way the UI polls it.
//! Every wait is bounded by the scenario deadline; running jobs are cancelled when it passes.
use crate::json::Json;
use crate::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellProvider, CellRange, CellRef, CellWindow, CmpOp, Col, DateSystem, GridModel, Pred,
    SheetId, SortKey, Value,
};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

/// Column sorted by the sort scenario (`c3`: two-decimal numbers in the numeric profile).
pub const SORT_COL: Col = 2;
/// Column the filter scenario tests (`c2`: integers 0..100000).
pub const FILTER_COL: Col = 1;
/// The filter keeps rows whose [`FILTER_COL`] value is greater than this (about half).
pub const FILTER_THRESHOLD: f64 = 50_000.0;
/// Column summarised by the stats scenario.
pub const STATS_COL: Col = 2;
/// Formula cells in the recalc scenarios unless overridden.
pub const DEFAULT_RECALC_CELLS: u64 = 1_000_000;

/// One measured operation.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scenario {
    /// `Document::open` until the first 50 x 30 window has text (first paint).
    FirstRows,
    /// `Document::open` until the whole file is indexed/loaded (`rows_exact`).
    Load,
    /// Full-table ascending sort on one numeric column (vg-query external sort via vg-doc).
    Sort,
    /// Filter `c2 > 50000` over the whole table (roaring-bitmap view via vg-doc).
    Filter,
    /// Column statistics of one numeric column (one parallel pass).
    Stats,
    /// Edit one cell, then save the whole sheet in the source's format (new file).
    Save,
    /// Full recalculation of N independent formulas `=A{n}*2+B{n}` (vg-formula Engine).
    Recalc,
    /// Full recalculation of an N-long dependency chain `=D{n-1}+A{n}` (vg-formula Engine).
    RecalcChain,
}

impl Scenario {
    /// Every scenario, in report order.
    pub const ALL: [Scenario; 8] = [
        Scenario::FirstRows,
        Scenario::Load,
        Scenario::Sort,
        Scenario::Filter,
        Scenario::Stats,
        Scenario::Save,
        Scenario::Recalc,
        Scenario::RecalcChain,
    ];
    /// Stable id used on the command line and in result files.
    pub fn name(self) -> &'static str {
        match self {
            Scenario::FirstRows => "first-rows",
            Scenario::Load => "load",
            Scenario::Sort => "sort",
            Scenario::Filter => "filter",
            Scenario::Stats => "stats",
            Scenario::Save => "save",
            Scenario::Recalc => "recalc",
            Scenario::RecalcChain => "recalc-chain",
        }
    }
    /// Inverse of [`Scenario::name`].
    pub fn parse(s: &str) -> Option<Scenario> {
        Scenario::ALL.into_iter().find(|x| x.name() == s)
    }
    /// Whether the scenario reads a generated file (false: in-memory, size independent).
    pub fn needs_file(self) -> bool {
        !matches!(self, Scenario::Recalc | Scenario::RecalcChain)
    }
}

/// How a scenario ended.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Measured.
    Ok,
    /// Not run, with a reason (infeasible size, filtered out).
    Skipped,
    /// An error (message in the note).
    Failed,
    /// Hit the deadline (cancelled or killed).
    Timeout,
}

impl Status {
    /// `ok` / `skipped` / `failed` / `timeout`.
    pub fn name(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Skipped => "skipped",
            Status::Failed => "failed",
            Status::Timeout => "timeout",
        }
    }
    /// Inverse of [`Status::name`].
    pub fn parse(s: &str) -> Option<Status> {
        [Status::Ok, Status::Skipped, Status::Failed, Status::Timeout]
            .into_iter()
            .find(|x| x.name() == s)
    }
}

/// Result of one scenario run.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// How it ended.
    pub status: Status,
    /// Headline time of the measured operation in seconds (None unless `Ok`).
    pub time_s: Option<f64>,
    /// Peak resident set of the process (MB; mapped file pages included). None = n/a.
    pub peak_rss_mb: Option<f64>,
    /// Anonymous resident memory at the end (heap + stacks, MB). None = n/a.
    pub rss_anon_mb: Option<f64>,
    /// Secondary numbers (load time before the operation, rows, throughput ...).
    pub metrics: Vec<(String, f64)>,
    /// Free text: failure message, skip reason or sanity warnings.
    pub note: String,
}

impl Outcome {
    /// A non-`Ok` outcome with a note.
    pub fn other(status: Status, note: impl Into<String>) -> Outcome {
        Outcome {
            status,
            time_s: None,
            peak_rss_mb: None,
            rss_anon_mb: None,
            metrics: Vec::new(),
            note: note.into(),
        }
    }
    /// Value of a secondary metric.
    pub fn metric(&self, name: &str) -> Option<f64> {
        self.metrics
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| *v)
    }
    /// JSON object form (the child process writes this).
    pub fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("status".into(), Json::str(self.status.name())),
            ("time_s".into(), Json::opt_num(self.time_s)),
            ("peak_rss_mb".into(), Json::opt_num(self.peak_rss_mb)),
            ("rss_anon_mb".into(), Json::opt_num(self.rss_anon_mb)),
            (
                "metrics".into(),
                Json::Obj(
                    self.metrics
                        .iter()
                        .map(|(k, v)| (k.clone(), Json::Num(*v)))
                        .collect(),
                ),
            ),
            ("note".into(), Json::str(self.note.clone())),
        ])
    }
    /// Reads [`Outcome::to_json`] output back (also accepts suite result entries).
    pub fn from_json(j: &Json) -> Result<Outcome, String> {
        let status = j
            .get("status")
            .and_then(Json::as_str)
            .and_then(Status::parse)
            .ok_or("missing or bad status")?;
        let num = |k: &str| j.get(k).and_then(Json::as_f64);
        let metrics = j
            .get("metrics")
            .and_then(Json::as_obj)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_f64().map(|v| (k.clone(), v)))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Outcome {
            status,
            time_s: num("time_s"),
            peak_rss_mb: num("peak_rss_mb"),
            rss_anon_mb: num("rss_anon_mb"),
            metrics,
            note: j
                .get("note")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string(),
        })
    }
}

/// Inputs of one scenario run.
#[derive(Clone, Debug)]
pub struct ScenarioArgs {
    /// Data file (file scenarios).
    pub file: Option<PathBuf>,
    /// Directory for save output (removed again afterwards).
    pub scratch: PathBuf,
    /// Deadline for the whole scenario, load included.
    pub timeout: Duration,
    /// Formula cells of the recalc scenarios.
    pub recalc_cells: u64,
}

/// Why a scenario stopped early.
enum Stop {
    Timeout(String),
    Error(String),
}

impl Stop {
    fn into_outcome(self) -> Outcome {
        match self {
            Stop::Timeout(s) => Outcome::other(Status::Timeout, s),
            Stop::Error(s) => Outcome::other(Status::Failed, s),
        }
    }
}

/// Runs `sc` in this process and returns its outcome (errors become `Failed`, never panics on
/// bad input). Peak RSS is read at the end.
pub fn run_scenario(sc: Scenario, args: &ScenarioArgs) -> Outcome {
    let deadline = Instant::now() + args.timeout;
    let r = match sc {
        Scenario::Recalc => recalc(args.recalc_cells, false, deadline),
        Scenario::RecalcChain => recalc(args.recalc_cells, true, deadline),
        _ => match &args.file {
            Some(f) => doc_scenario(sc, f, &args.scratch, deadline),
            None => Err(Stop::Error(format!("{} needs a file", sc.name()))),
        },
    };
    let mut out = match r {
        Ok(o) => o,
        Err(s) => s.into_outcome(),
    };
    // VmHWM is a high-water mark, so reading it after teardown is exact. Anonymous memory is
    // sampled by the scenario itself while its data is still alive; this is only a fallback.
    out.peak_rss_mb = mem::peak_rss_mb();
    if out.rss_anon_mb.is_none() {
        out.rss_anon_mb = mem::rss_anon_mb();
    }
    out
}

/// Notifier that lets the benchmark thread sleep until the document has news.
#[derive(Default)]
struct Waker {
    flag: Mutex<bool>,
    cv: Condvar,
}

impl vg_core::Notifier for Waker {
    fn wake(&self) {
        if let Ok(mut f) = self.flag.lock() {
            *f = true;
        }
        self.cv.notify_all();
    }
}

impl Waker {
    /// Waits for a wake-up (or `d`), then clears the flag.
    fn wait(&self, d: Duration) {
        let Ok(g) = self.flag.lock() else { return };
        let mut g = if *g {
            g
        } else {
            match self.cv.wait_timeout(g, d) {
                Ok((g, _)) => g,
                Err(_) => return,
            }
        };
        *g = false;
    }
}

fn check(deadline: Instant, what: &str) -> Result<(), Stop> {
    if Instant::now() > deadline {
        Err(Stop::Timeout(format!("deadline passed during {what}")))
    } else {
        Ok(())
    }
}

/// An open document plus the timings of getting there.
struct Opened {
    doc: Document,
    waker: Arc<Waker>,
    grid: Arc<dyn GridModel>,
    t0: Instant,
    first_rows: Duration,
}

const SHEET: SheetId = SheetId(0);

/// Fetches a window and returns its text (empty when nothing is readable yet).
fn window_text(
    grid: &dyn GridModel,
    rows: std::ops::Range<u64>,
    cols: std::ops::Range<Col>,
) -> (String, Vec<String>) {
    let mut w = CellWindow::new(rows.clone(), cols.clone());
    grid.fetch(rows, cols, &mut w);
    let cells = w
        .cells
        .iter()
        .map(|c| {
            let s = c.text_start as usize;
            w.text
                .get(s..s + c.text_len as usize)
                .unwrap_or("")
                .to_string()
        })
        .collect();
    (w.text, cells)
}

fn open_doc(path: &Path, deadline: Instant) -> Result<Opened, Stop> {
    let waker = Arc::new(Waker::default());
    let t0 = Instant::now();
    let doc = Document::open(path, waker.clone())
        .map_err(|e| Stop::Error(format!("open {}: {e}", path.display())))?;
    let grid = doc.grid(SHEET);
    loop {
        let shape = grid.shape();
        if shape.rows > 0 && shape.cols > 0 {
            let (text, _) = window_text(&*grid, 0..shape.rows.min(50), 0..shape.cols.min(30));
            if !text.is_empty() {
                break;
            }
        }
        check(deadline, "open")?;
        waker.wait(Duration::from_millis(1));
    }
    let first_rows = t0.elapsed();
    Ok(Opened {
        doc,
        waker,
        grid,
        t0,
        first_rows,
    })
}

/// Polls until the source is fully indexed/loaded.
fn wait_loaded(o: &mut Opened, deadline: Instant) -> Result<Duration, Stop> {
    loop {
        let _ = o.doc.poll();
        if o.grid.shape().rows_exact {
            return Ok(o.t0.elapsed());
        }
        check(deadline, "load")?;
        o.waker.wait(Duration::from_millis(20));
    }
}

/// Polls until job `id` reports `JobDone`; cancels it at the deadline.
fn wait_job(o: &mut Opened, id: JobId, deadline: Instant, what: &str) -> Result<JobResult, Stop> {
    loop {
        for ev in o.doc.poll() {
            if let DocEvent::JobDone { id: done, result } = ev {
                if done == id {
                    return match result {
                        JobResult::Failed(e) => Err(Stop::Error(format!("{what}: {e}"))),
                        JobResult::Cancelled => Err(Stop::Error(format!("{what}: cancelled"))),
                        r => Ok(r),
                    };
                }
            }
        }
        if Instant::now() > deadline {
            o.doc.cancel(id);
            return Err(Stop::Timeout(format!("deadline passed during {what}")));
        }
        o.waker.wait(Duration::from_millis(20));
    }
}

fn ok(time: Duration, metrics: Vec<(String, f64)>, note: String) -> Outcome {
    Outcome {
        status: Status::Ok,
        time_s: Some(time.as_secs_f64()),
        peak_rss_mb: None,
        rss_anon_mb: None,
        metrics,
        note,
    }
}

fn doc_scenario(
    sc: Scenario,
    path: &Path,
    scratch: &Path,
    deadline: Instant,
) -> Result<Outcome, Stop> {
    let bytes = std::fs::metadata(path)
        .map_err(|e| Stop::Error(format!("{}: {e}", path.display())))?
        .len();
    let mut o = open_doc(path, deadline)?;
    let first = o.first_rows;
    if sc == Scenario::FirstRows {
        let mut out = ok(
            first,
            vec![("file_bytes".into(), bytes as f64)],
            String::new(),
        );
        out.rss_anon_mb = mem::rss_anon_mb();
        return Ok(out);
    }
    let load = wait_loaded(&mut o, deadline)?;
    let shape = o.grid.shape();
    let mut metrics = vec![
        ("first_rows_s".to_string(), first.as_secs_f64()),
        ("load_s".to_string(), load.as_secs_f64()),
        ("rows".to_string(), shape.rows as f64),
        ("cols".to_string(), shape.cols as f64),
    ];
    let mbps = |d: Duration| bytes as f64 / 1e6 / d.as_secs_f64().max(1e-9);
    let mut note = String::new();
    let t = Instant::now();
    let time = match sc {
        Scenario::FirstRows => first,
        Scenario::Load => {
            metrics.push(("mb_per_s".into(), mbps(load)));
            load
        }
        Scenario::Sort => {
            let id = o.doc.sort(
                SHEET,
                vec![SortKey {
                    col: SORT_COL,
                    descending: false,
                    kind: Default::default(),
                }],
            );
            wait_job(&mut o, id, deadline, "sort")?;
            let d = t.elapsed();
            // Sanity: the first screen of the view is ascending in the key column.
            let (_, cells) = window_text(
                &*o.grid,
                0..o.grid.shape().rows.min(50),
                SORT_COL..SORT_COL + 1,
            );
            let nums: Vec<f64> = cells.iter().filter_map(|s| s.parse().ok()).collect();
            let sorted = nums.windows(2).all(|w| w[0] <= w[1]);
            if !sorted || nums.is_empty() {
                note =
                    format!("WARNING: first rows of the sorted view are not ascending: {cells:?}");
            }
            metrics.push((
                "sorted_ok".into(),
                (sorted && !nums.is_empty()) as u8 as f64,
            ));
            d
        }
        Scenario::Filter => {
            let id = o.doc.filter(
                SHEET,
                Pred::Cmp(FILTER_COL, CmpOp::Gt, Value::Number(FILTER_THRESHOLD)),
            );
            wait_job(&mut o, id, deadline, "filter")?;
            let d = t.elapsed();
            let after = o.grid.shape().rows as f64;
            metrics.push(("rows_after".into(), after));
            // c2 is uniform in 0..100000, so about half the rows pass.
            let frac = after / (shape.rows as f64).max(1.0);
            if shape.rows >= 1000 && !(0.4..=0.6).contains(&frac) {
                note = format!(
                    "WARNING: filter kept {after} of {} rows ({:.1}%), expected ~50%",
                    shape.rows,
                    frac * 100.0
                );
            }
            d
        }
        Scenario::Stats => {
            let id = o.doc.column_stats(SHEET, STATS_COL);
            let r = wait_job(&mut o, id, deadline, "stats")?;
            let d = t.elapsed();
            if let JobResult::Stats(s) = r {
                metrics.push(("count".into(), s.count as f64));
                metrics.push(("numeric".into(), s.numeric as f64));
                if let Some(m) = s.mean {
                    metrics.push(("mean".into(), m));
                }
                metrics.push(("distinct".into(), s.distinct as f64));
                // Every data row of c3 is a number (an XLSX header row adds one text cell).
                if s.numeric == 0 || (s.numeric as f64) < shape.rows as f64 * 0.99 {
                    note = format!(
                        "WARNING: stats saw {} numeric cells in {} rows",
                        s.numeric, shape.rows
                    );
                }
            } else {
                note = "WARNING: stats job returned no statistics".into();
            }
            d
        }
        Scenario::Save => {
            let xlsx = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("xlsx"));
            let (ext, format) = if xlsx {
                ("xlsx", SaveFormat::Xlsx)
            } else {
                (
                    "csv",
                    SaveFormat::Csv {
                        delimiter: b',',
                        bom: false,
                    },
                )
            };
            std::fs::create_dir_all(scratch).map_err(|e| Stop::Error(e.to_string()))?;
            let out = scratch.join(format!("vgb-save-{}.{ext}", std::process::id()));
            // One edit makes the document dirty, so the save streams every row instead of
            // taking the unchanged-file copy fast path.
            o.doc
                .set_cell(SHEET, 0, 1, "12345")
                .map_err(|e| Stop::Error(format!("edit: {e}")))?;
            let t = Instant::now();
            let id = o.doc.save(&out, format, SaveScope::WholeSheet);
            let r = wait_job(&mut o, id, deadline, "save");
            let d = t.elapsed();
            let out_bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            let anon = mem::rss_anon_mb();
            drop(o);
            let _ = std::fs::remove_file(&out);
            r?;
            metrics.push(("out_bytes".into(), out_bytes as f64));
            metrics.push((
                "out_mb_per_s".into(),
                out_bytes as f64 / 1e6 / d.as_secs_f64().max(1e-9),
            ));
            let mut out = ok(d, metrics, note);
            out.rss_anon_mb = anon;
            return Ok(out);
        }
        Scenario::Recalc | Scenario::RecalcChain => {
            return Err(Stop::Error("not a file scenario".into()))
        }
    };
    let mut out = ok(time, metrics, note);
    out.rss_anon_mb = mem::rss_anon_mb();
    Ok(out)
}

/// Columns A and B as plain numbers: the inputs of the recalc scenarios.
struct Inputs {
    a: Vec<f64>,
    b: Vec<f64>,
}

impl Inputs {
    fn get(&self, at: CellRef) -> Option<f64> {
        let v = match at.col {
            0 => &self.a,
            1 => &self.b,
            _ => return None,
        };
        v.get(at.row as usize).copied()
    }
}

impl CellProvider for Inputs {
    fn value(&self, _s: SheetId, at: CellRef) -> Value {
        self.get(at).map_or(Value::Empty, Value::Number)
    }
    fn scan(
        &self,
        _s: SheetId,
        range: CellRange,
        cancel: &Cancel,
        f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> vg_core::Result<()> {
        let r1 = range.r1.min(self.a.len().saturating_sub(1) as u64);
        for row in range.r0..=r1 {
            if row % 65_536 == 0 && cancel.is_cancelled() {
                return Err(vg_core::CoreError::Cancelled);
            }
            for col in range.c0..=range.c1.min(1) {
                let at = CellRef { row, col };
                if let Some(v) = self.get(at) {
                    if !f(at, &Value::Number(v)) {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
    fn used_range(&self, _s: SheetId) -> CellRange {
        CellRange {
            r0: 0,
            c0: 0,
            r1: self.a.len().saturating_sub(1) as u64,
            c1: 1,
        }
    }
    fn sheet_id(&self, _name: &str) -> Option<SheetId> {
        Some(SheetId(0))
    }
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }
}

/// Runs recalc slices until done; cancels at the deadline.
fn recalc_all(
    eng: &mut vg_formula::Engine,
    p: &Inputs,
    deadline: Instant,
) -> Result<Duration, Stop> {
    let cancel = Cancel::new();
    let t = Instant::now();
    loop {
        match eng.recalc(p, Duration::from_millis(250), &cancel) {
            vg_formula::RecalcStatus::Done => return Ok(t.elapsed()),
            vg_formula::RecalcStatus::Cancelled => {
                return Err(Stop::Timeout("recalc cancelled".into()))
            }
            vg_formula::RecalcStatus::Partial { .. } => {
                if Instant::now() > deadline {
                    cancel.cancel();
                    return Err(Stop::Timeout("deadline passed during recalc".into()));
                }
            }
        }
    }
}

/// Expected value of formula row `i` for the current inputs.
fn expected(p: &Inputs, chain: bool, i: usize, prefix: &mut Vec<f64>) -> f64 {
    if chain {
        if prefix.len() != p.a.len() {
            prefix.clear();
            let mut acc = 0.0;
            for v in &p.a {
                acc += v;
                prefix.push(acc);
            }
        }
        prefix[i]
    } else {
        p.a[i] * 2.0 + p.b[i]
    }
}

/// Compares a spread of formula cells (first, last, middle and 13 pseudo-random rows) with
/// their expected values; returns a WARNING text for the first mismatch.
fn verify(
    eng: &vg_formula::Engine,
    p: &Inputs,
    chain: bool,
    col: Col,
    when: &str,
) -> Option<String> {
    let n = p.a.len();
    let mut rows = vec![0, n - 1, n / 2];
    let mut rng = crate::Rng::new(n as u64);
    rows.extend((0..13).map(|_| rng.below(n as u64) as usize));
    let mut prefix = Vec::new();
    for i in rows {
        let want = expected(p, chain, i, &mut prefix);
        let got = eng.value(SHEET, CellRef { row: i as u64, col });
        if got != Some(Value::Number(want)) {
            return Some(format!(
                "WARNING: {when}: row {} = {got:?}, expected {want}",
                i + 1
            ));
        }
    }
    None
}

fn recalc(n: u64, chain: bool, deadline: Instant) -> Result<Outcome, Stop> {
    let n = n.max(2);
    let mut p = Inputs {
        a: (0..n).map(|i| (i % 1000) as f64).collect(),
        b: (0..n).map(|i| i as f64 * 0.5).collect(),
    };
    let mut eng = vg_formula::Engine::new(
        Arc::new(vg_fn::default_registry()),
        vg_formula::CalcOptions::default(),
    );
    // Formulas live in column C (independent) or D (chain).
    let col: Col = if chain { 3 } else { 2 };
    let t = Instant::now();
    for i in 0..n {
        if i % 65_536 == 0 {
            check(deadline, "formula entry")?;
        }
        let src = if !chain {
            format!("A{r}*2+B{r}", r = i + 1)
        } else if i == 0 {
            "A1".to_string()
        } else {
            format!("D{}+A{}", i, i + 1)
        };
        eng.set_formula(SHEET, CellRef { row: i, col }, &src)
            .map_err(|e| Stop::Error(format!("set_formula {src}: {e}")))?;
    }
    let setup = t.elapsed();
    let full = recalc_all(&mut eng, &p, deadline)?;
    let mut notes: Vec<String> = verify(&eng, &p, chain, col, "full recalc")
        .into_iter()
        .collect();
    // Edit: A1 gets a new value (one dependent, or the whole chain). Timed from the edit
    // notification (dirty propagation) until every dependent value is recomputed.
    p.a[0] = 5000.0;
    let t = Instant::now();
    eng.mark_changed(SHEET, CellRef { row: 0, col: 0 });
    let propagate = t.elapsed();
    recalc_all(&mut eng, &p, deadline)?;
    let edit = t.elapsed();
    notes.extend(verify(&eng, &p, chain, col, "after editing A1"));
    let anon = mem::rss_anon_mb();
    let mut o = ok(
        full,
        vec![
            ("cells".into(), n as f64),
            ("setup_s".into(), setup.as_secs_f64()),
            ("edit_recalc_s".into(), edit.as_secs_f64()),
            ("edit_propagate_s".into(), propagate.as_secs_f64()),
            (
                "cells_per_s".into(),
                n as f64 / full.as_secs_f64().max(1e-9),
            ),
        ],
        notes.join("; "),
    );
    o.rss_anon_mb = anon;
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_roundtrip() {
        for s in Scenario::ALL {
            assert_eq!(Scenario::parse(s.name()), Some(s));
        }
        assert_eq!(Scenario::parse("nope"), None);
        assert!(!Scenario::Recalc.needs_file());
        assert!(Scenario::Sort.needs_file());
        for s in [Status::Ok, Status::Skipped, Status::Failed, Status::Timeout] {
            assert_eq!(Status::parse(s.name()), Some(s));
        }
    }

    #[test]
    fn outcome_json_roundtrip() {
        let o = Outcome {
            status: Status::Ok,
            time_s: Some(1.25),
            peak_rss_mb: Some(100.5),
            rss_anon_mb: None,
            metrics: vec![("rows".into(), 10.0)],
            note: "x".into(),
        };
        let back = Outcome::from_json(&Json::parse(&o.to_json().to_string()).unwrap()).unwrap();
        assert_eq!(back, o);
        assert_eq!(back.metric("rows"), Some(10.0));
        assert!(Outcome::from_json(&Json::Null).is_err());
    }

    #[test]
    fn recalc_small() {
        for chain in [false, true] {
            let sc = if chain {
                Scenario::RecalcChain
            } else {
                Scenario::Recalc
            };
            let o = run_scenario(
                sc,
                &ScenarioArgs {
                    file: None,
                    scratch: std::env::temp_dir(),
                    timeout: Duration::from_secs(120),
                    recalc_cells: 3000,
                },
            );
            assert_eq!(o.status, Status::Ok, "{o:?}");
            assert!(o.note.is_empty(), "{}", o.note);
            assert_eq!(o.metric("cells"), Some(3000.0));
        }
    }

    #[test]
    fn doc_scenarios_small() {
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("t.csv");
        crate::generate(crate::Profile::Numeric, 3000, 12, 3, &csv).unwrap();
        let xlsx = dir.path().join("t.xlsx");
        crate::xlsxgen::generate_xlsx(crate::Profile::Numeric, 3000, 12, 3, &xlsx).unwrap();
        for f in [&csv, &xlsx] {
            for sc in Scenario::ALL.into_iter().filter(|s| s.needs_file()) {
                let o = run_scenario(
                    sc,
                    &ScenarioArgs {
                        file: Some(f.clone()),
                        scratch: dir.path().join("scratch"),
                        timeout: Duration::from_secs(120),
                        recalc_cells: 0,
                    },
                );
                assert_eq!(o.status, Status::Ok, "{} {}: {o:?}", f.display(), sc.name());
                assert!(o.time_s.is_some());
                assert!(
                    !o.note.contains("WARNING"),
                    "{} {}: {}",
                    f.display(),
                    sc.name(),
                    o.note
                );
                if sc == Scenario::Filter {
                    let after = o.metric("rows_after").unwrap();
                    let rows = o.metric("rows").unwrap();
                    assert!(
                        after > rows * 0.3 && after < rows * 0.7,
                        "{after} of {rows}"
                    );
                }
                if sc == Scenario::Stats {
                    assert!(o.metric("numeric").unwrap() >= 3000.0);
                }
                if sc == Scenario::Save {
                    assert!(o.metric("out_bytes").unwrap() > 1000.0);
                }
            }
        }
        // Save output is cleaned up.
        let left = std::fs::read_dir(dir.path().join("scratch"))
            .unwrap()
            .count();
        assert_eq!(left, 0);
    }

    #[test]
    fn missing_file_fails_cleanly() {
        let o = run_scenario(
            Scenario::Load,
            &ScenarioArgs {
                file: Some(PathBuf::from("/definitely/not/here.csv")),
                scratch: std::env::temp_dir(),
                timeout: Duration::from_secs(5),
                recalc_cells: 0,
            },
        );
        assert_eq!(o.status, Status::Failed);
        let o = run_scenario(
            Scenario::Sort,
            &ScenarioArgs {
                file: None,
                scratch: std::env::temp_dir(),
                timeout: Duration::from_secs(5),
                recalc_cells: 0,
            },
        );
        assert_eq!(o.status, Status::Failed);
    }
}
