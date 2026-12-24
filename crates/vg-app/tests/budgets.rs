//! Startup-time and frame-time budgets of the real app (ARCHITECTURE.md section 6, WP6 brief
//! "PERF BUDGETS"), driven headless through egui_kittest on a generated CSV and on the
//! 100M-row demo table.
//!
//! The release targets are first paint of a big CSV under 100 ms (warm) and frame CPU under
//! 4 ms while scrolling. Test builds run the workspace crates at opt-level 0 on shared CI
//! runners, so the enforced limits are the release targets times a generous multiplier; every
//! measured number is printed (`cargo test -p vg-app --test budgets -- --nocapture`).
//!
//! What a "frame" costs here: `ui` is `VastgridApp::ui` alone; `step` is the whole
//! `Harness::step` (egui pass plus kittest's AccessKit bookkeeping, which a real frame without a
//! screen reader does not pay); `tess` is tessellation of the frame's shapes (a real frame pays
//! it, the harness does not). The budget is enforced on `ui + tess`, the UI-thread CPU of a real
//! eframe frame minus GL submission.
//!
//! Environment: `VG_BUDGET_MB` (CSV size, default 1024), `VG_BUDGET_FRAMES` (frames per
//! scroll workload, default 300).
#![cfg(feature = "doc")]
#[path = "budgets/csvgen.rs"]
mod csvgen;

use csvgen::{Generated, Rng};
use egui::{pos2, Event, Key, Modifiers, PointerButton, Pos2};
use egui_kittest::Harness;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_app::args::Args;
use vg_app::settings::{Settings, ThemeChoice};
use vg_app::{AppOptions, VastgridApp};
use vg_core::NoopNotifier;

/// A full-HD window at 1 point per pixel: about 50 rows x 18 columns of cells.
const W: f32 = 1920.0;
const H: f32 = 1080.0;
/// Pause between frames, so the viewport worker gets CPU time as it would between vsyncs.
const PACE: Duration = Duration::from_millis(2);
const RELEASE_FRAME_MS: f64 = 4.0;
const RELEASE_FIRST_PAINT_MS: f64 = 100.0;
/// One frame at 60 Hz: slower frames are reported (not failed) in any build.
const VSYNC_MS: f64 = 16.7;

/// Multiplier on the release targets for this build.
fn slack() -> f64 {
    if cfg!(debug_assertions) {
        6.0
    } else {
        1.5
    }
}

/// A frame slower than this is a stall the user would notice. A few are tolerated (shared CI
/// runners get descheduled); see [`MAX_STALLS`].
fn stall_ms() -> f64 {
    if cfg!(debug_assertions) {
        100.0
    } else {
        33.0
    }
}

/// Stalls (frames over [`stall_ms`]) tolerated per workload before the run fails.
const MAX_STALLS: usize = 2;

/// Longest single frame tolerated at all, generous enough for one scheduler hiccup on a
/// loaded runner while still failing a multi-hundred-millisecond regression.
fn max_frame_cap_ms() -> f64 {
    if cfg!(debug_assertions) {
        400.0
    } else {
        150.0
    }
}

/// Open-to-first-text budget (first paint).
fn first_paint_cap_ms() -> f64 {
    if cfg!(debug_assertions) {
        1500.0
    } else {
        RELEASE_FIRST_PAINT_MS * 1.5
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(default)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

// ---- per-frame log ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct FrameRec {
    start: Instant,
    ui: Duration,
    /// Cells with fetched text painted this frame.
    cells: usize,
}

type Log = Rc<RefCell<Vec<FrameRec>>>;

struct Bench {
    h: Harness<'static, VastgridApp>,
    log: Log,
}

fn build(args: Args) -> (Bench, Instant) {
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let opts = AppOptions {
        args,
        settings: Settings {
            theme: ThemeChoice::Light,
            ..Settings::default()
        },
        settings_path: None,
    };
    let t0 = Instant::now();
    let app = VastgridApp::new(opts);
    let sink = log.clone();
    // The builder runs the first frames itself (that is where the file is opened).
    let h = Harness::builder()
        .with_size(egui::vec2(W, H))
        .with_pixels_per_point(1.0)
        .build_state(
            move |ctx, app: &mut VastgridApp| {
                let start = Instant::now();
                app.ui(ctx);
                sink.borrow_mut().push(FrameRec {
                    start,
                    ui: start.elapsed(),
                    cells: app.grid.cells_drawn,
                });
            },
            app,
        );
    (Bench { h, log }, t0)
}

impl Bench {
    fn app(&self) -> &VastgridApp {
        self.h.state()
    }

    fn indexing(&self) -> bool {
        self.app().host().is_some_and(|h| h.job_status().is_some())
    }

    fn last(&self) -> FrameRec {
        *self.log.borrow().last().expect("a frame ran")
    }

    /// Runs one frame with whatever input is queued; returns (ui, step, tess) times.
    fn frame(&mut self) -> (Duration, Duration, Duration) {
        let t = Instant::now();
        self.h.step();
        let step = t.elapsed();
        let ui = self.last().ui;
        let out = self.h.output();
        let ppp = out.pixels_per_point;
        let shapes = out.shapes.clone();
        let t = Instant::now();
        let prims = self.h.ctx.tessellate(shapes, ppp);
        let tess = t.elapsed();
        drop(prims);
        (ui, step, tess)
    }

    fn visible_cells(&self) -> usize {
        let g = &self.app().grid;
        let Some(svc) = self.app().service() else {
            return 0;
        };
        let shape = svc.model().shape();
        let r = g.vp.visible_rows(&g.metrics, shape);
        let c = g.vp.visible_cols(&g.metrics, shape);
        (r.end - r.start) as usize * (c.end - c.start) as usize
    }
}

// ---- statistics ------------------------------------------------------------------------------

#[derive(Default)]
struct Samples(Vec<f64>);

impl Samples {
    fn push(&mut self, v: f64) {
        self.0.push(v);
    }
    fn pct(&self, p: f64) -> f64 {
        if self.0.is_empty() {
            return 0.0;
        }
        let mut s = self.0.clone();
        s.sort_by(f64::total_cmp);
        let i = ((s.len() - 1) as f64 * p).round() as usize;
        s[i]
    }
    fn max(&self) -> f64 {
        self.0.iter().copied().fold(0.0, f64::max)
    }
    fn len(&self) -> usize {
        self.0.len()
    }
    fn line(&self) -> String {
        format!(
            "p50 {:6.2} p99 {:6.2} max {:7.2} ms (n={})",
            self.pct(0.5),
            self.pct(0.99),
            self.max(),
            self.len()
        )
    }
}

// ---- startup ---------------------------------------------------------------------------------

struct Startup {
    /// `VastgridApp::new` alone.
    new: Duration,
    /// UI time of the first frame (opens the document synchronously).
    first_frame_ui: Duration,
    /// Construction to the end of the first frame.
    first_frame: Duration,
    /// Construction to the end of the first frame that painted fetched cell text.
    first_text: Duration,
    frames_to_text: usize,
    cells: usize,
    visible: usize,
}

/// Builds the app and spins frames until the first screen shows real cell text.
fn start(args: Args, label: &str) -> (Bench, Startup) {
    let (mut b, t0) = build(args);
    let new = b
        .log
        .borrow()
        .first()
        .map_or(Duration::ZERO, |f| f.start - t0);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let found = b.log.borrow().iter().position(|f| f.cells > 0);
        if let Some(i) = found {
            let log = b.log.borrow();
            let f0 = log[0];
            let ft = log[i];
            let s = Startup {
                new,
                first_frame_ui: f0.ui,
                first_frame: (f0.start + f0.ui) - t0,
                first_text: (ft.start + ft.ui) - t0,
                frames_to_text: i + 1,
                cells: ft.cells,
                visible: 0,
            };
            drop(log);
            let visible = b.visible_cells();
            let s = Startup { visible, ..s };
            println!(
                "[budget] startup {label:<10} new {:6.2} ms | first frame {:7.2} ms (ui {:7.2}) \
                 | first text {:7.2} ms after {} frames ({} of {} visible cells)",
                ms(s.new),
                ms(s.first_frame),
                ms(s.first_frame_ui),
                ms(s.first_text),
                s.frames_to_text,
                s.cells,
                s.visible
            );
            return (b, s);
        }
        assert!(
            Instant::now() < deadline,
            "{label}: no cell text painted within 30 s"
        );
        std::thread::sleep(Duration::from_millis(1));
        b.frame();
    }
}

fn check_startup(label: &str, s: &Startup) {
    let cap = first_paint_cap_ms();
    assert!(
        ms(s.first_text) <= cap,
        "{label}: first paint with text took {:.1} ms (cap {cap} ms, release target \
         {RELEASE_FIRST_PAINT_MS} ms)",
        ms(s.first_text)
    );
    // Every visible cell that has data is painted on the first text frame (the first window
    // covers the screen); blank cells are not counted, so allow for them.
    assert!(
        s.cells * 2 >= s.visible,
        "{label}: first text frame painted only {} of {} visible cells",
        s.cells,
        s.visible
    );
}

// ---- scroll workload -------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Wheel,
    Trackpad,
    PageDown,
    CtrlDown,
    CtrlUp,
    Drag,
    Idle,
}

const KINDS: [Kind; 7] = [
    Kind::Wheel,
    Kind::Trackpad,
    Kind::PageDown,
    Kind::CtrlDown,
    Kind::CtrlUp,
    Kind::Drag,
    Kind::Idle,
];

#[derive(Default)]
struct Run {
    /// ui + tess: the enforced number.
    frame: Samples,
    ui: Samples,
    step: Samples,
    tess: Samples,
    /// `frame` for frames while the background indexer ran.
    while_indexing: Samples,
    per_kind: Vec<(Kind, Samples)>,
    /// Cells with fetched text painted per frame.
    cells: Samples,
    /// Lowest and highest first visible row reached.
    rows: (u64, u64),
    /// Slowest frames: (ms, kind, first row, frame number).
    worst: Vec<(f64, Kind, u64, usize)>,
}

impl Run {
    fn record(&mut self, kind: Kind, t: (Duration, Duration, Duration), indexing: bool, b: &Bench) {
        let f = ms(t.0) + ms(t.2);
        let row = b.app().grid.vp.first_row;
        if self.frame.len() == 0 {
            self.rows = (row, row);
        }
        self.rows = (self.rows.0.min(row), self.rows.1.max(row));
        self.cells.push(b.last().cells as f64);
        self.worst.push((f, kind, row, self.frame.len()));
        self.worst.sort_by(|a, b| b.0.total_cmp(&a.0));
        self.worst.truncate(5);
        self.frame.push(f);
        self.ui.push(ms(t.0));
        self.step.push(ms(t.1));
        self.tess.push(ms(t.2));
        if indexing {
            self.while_indexing.push(f);
        }
        match self.per_kind.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, s)) => s.push(f),
            None => {
                let mut s = Samples::default();
                s.push(f);
                self.per_kind.push((kind, s));
            }
        }
    }

    fn print(&self, label: &str) {
        println!("[budget] frames {label:<18} ui+tess {}", self.frame.line());
        println!("[budget]   {label:<18} ui      {}", self.ui.line());
        println!("[budget]   {label:<18} tess    {}", self.tess.line());
        println!("[budget]   {label:<18} step    {}", self.step.line());
        if self.while_indexing.len() > 0 {
            println!(
                "[budget]   {label:<18} indexing {}",
                self.while_indexing.line()
            );
        }
        println!(
            "[budget]   {label:<18} painted cells p50 {:.0} min {:.0}; first row {}..={}",
            self.cells.pct(0.5),
            self.cells.0.iter().copied().fold(f64::MAX, f64::min),
            self.rows.0,
            self.rows.1
        );
        let missed = self.frame.0.iter().filter(|f| **f > VSYNC_MS).count();
        if missed > 0 {
            println!(
                "[budget]   WARN {label}: {missed} frame(s) over one 60 Hz vsync ({VSYNC_MS} ms)"
            );
        }
        let worst: Vec<String> = self
            .worst
            .iter()
            .map(|(f, k, r, i)| format!("#{i} {k:?} {f:.1} ms @row {r}"))
            .collect();
        println!("[budget]   {label:<18} slowest: {}", worst.join(", "));
        for k in KINDS {
            if let Some((_, s)) = self.per_kind.iter().find(|(x, _)| *x == k) {
                println!(
                    "[budget]   {label:<18} {:<9} {}",
                    format!("{k:?}"),
                    s.line()
                );
            }
        }
    }

    fn check(&self, label: &str) {
        let p99_cap = RELEASE_FRAME_MS * slack();
        let max_cap = max_frame_cap_ms();
        let p99 = self.frame.pct(0.99);
        assert!(
            p99 <= p99_cap,
            "{label}: frame p99 {p99:.2} ms > {p99_cap} ms ({RELEASE_FRAME_MS} ms x {})",
            slack()
        );
        let stall = stall_ms();
        let stalls = self.frame.0.iter().filter(|&&f| f > stall).count();
        println!("[budget]   {label}: {stalls} frame(s) over the {stall} ms stall threshold");
        assert!(
            stalls <= MAX_STALLS,
            "{label}: {stalls} frames over {stall} ms (at most {MAX_STALLS} tolerated)"
        );
        let max = self.frame.max();
        assert!(
            max <= max_cap,
            "{label}: slowest frame {max:.2} ms > {max_cap} ms"
        );
    }
}

fn push_key(b: &mut Bench, key: Key, modifiers: Modifiers) {
    b.h.input_mut().modifiers = modifiers;
    for pressed in [true, false] {
        b.h.input_mut().events.push(Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        });
    }
}

fn pointer_button(b: &mut Bench, p: Pos2, pressed: bool) {
    let input = b.h.input_mut();
    input.events.push(Event::PointerMoved(p));
    input.events.push(Event::PointerButton {
        pos: p,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    });
}

/// Centre of the vertical scrollbar thumb and the track's (top, bottom) in screen points.
fn thumb(b: &Bench) -> (Pos2, f32, f32) {
    let g = &b.app().grid;
    let shape = b.app().service().expect("document open").model().shape();
    let top = g.grid_rect.min.y + g.metrics.header_h;
    let track = g.grid_rect.max.y - top;
    let geom = g.vp.v_scrollbar(&g.metrics, shape, track, 28.0);
    let x = g.grid_rect.max.x + 7.0;
    (
        pos2(x, top + geom.thumb_start + geom.thumb_len / 2.0),
        top + geom.thumb_len / 2.0,
        g.grid_rect.max.y - geom.thumb_len / 2.0,
    )
}

/// `frames` frames of mixed scrolling: mouse-wheel notches, trackpad pixels, PageDown,
/// Ctrl+Down / Ctrl+Up and scrollbar-thumb drags to random fractions.
fn scroll_workload(b: &mut Bench, frames: usize, seed: u64) -> Run {
    let mut rng = Rng::new(seed);
    let mut run = Run::default();
    let mut drag: Option<(Pos2, Pos2, u32)> = None;
    let mut n = 0;
    while n < frames {
        let center = b.app().grid.grid_rect.center();
        let kind = if let Some((from, to, step)) = drag {
            // Press, three moves, release: one frame each.
            let x = from.x;
            match step {
                0 => pointer_button(b, from, true),
                1..=3 => {
                    let y = from.y + (to.y - from.y) * step as f32 / 3.0;
                    b.h.input_mut().events.push(Event::PointerMoved(pos2(x, y)));
                }
                _ => pointer_button(b, to, false),
            }
            drag = (step < 4).then_some((from, to, step + 1));
            Kind::Drag
        } else {
            let r = rng.below(100);
            match r {
                0..=44 => {
                    let input = b.h.input_mut();
                    input.events.push(Event::PointerMoved(center));
                    input.events.push(Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta: egui::vec2(0.0, if r < 38 { -3.0 } else { 3.0 }),
                        modifiers: Modifiers::NONE,
                    });
                    Kind::Wheel
                }
                45..=64 => {
                    let input = b.h.input_mut();
                    input.events.push(Event::PointerMoved(center));
                    input.events.push(Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, -(5.0 + rng.unit() * 60.0)),
                        modifiers: Modifiers::NONE,
                    });
                    Kind::Trackpad
                }
                65..=76 => {
                    push_key(b, Key::PageDown, Modifiers::NONE);
                    Kind::PageDown
                }
                77..=82 => {
                    push_key(b, Key::ArrowDown, Modifiers::COMMAND);
                    Kind::CtrlDown
                }
                83..=86 => {
                    push_key(b, Key::ArrowUp, Modifiers::COMMAND);
                    Kind::CtrlUp
                }
                87..=94 => {
                    let (from, lo, hi) = thumb(b);
                    let to = pos2(from.x, lo + (hi - lo) * rng.unit());
                    drag = Some((from, to, 0));
                    continue;
                }
                _ => Kind::Idle,
            }
        };
        let indexing = b.indexing();
        let t = b.frame();
        b.h.input_mut().modifiers = Modifiers::NONE;
        run.record(kind, t, indexing, b);
        n += 1;
        std::thread::sleep(PACE);
    }
    // Leave no button held for the next workload.
    if let Some((_, to, _)) = drag {
        pointer_button(b, to, false);
        b.frame();
    }
    run
}

// ---- tests -----------------------------------------------------------------------------------

/// Frame budgets on the procedural 100M x 30 demo (Ctrl+Down / Ctrl+Up run on the background
/// edge seeker; the frame that pushes a jump waits at most 1 ms for it).
#[test]
fn demo_100m_budgets() {
    let _serial = serial();
    let frames = env_u64("VG_BUDGET_FRAMES", 300) as usize;
    let (mut b, s) = start(
        Args {
            file: None,
            demo: Some((100_000_000, 30)),
        },
        "demo-100M",
    );
    check_startup("demo-100M", &s);
    let run = scroll_workload(&mut b, frames, 0x5eed_0001);
    run.print("demo-100M");
    run.check("demo-100M scrolling");
    let run = drag_sweep(&mut b, frames);
    run.print("demo-100M sweep");
    run.check("demo-100M thumb sweep");
}

/// Resident set size in MB where cheaply available (Linux), for the report.
fn rss_mb() -> Option<f64> {
    let s = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: f64 = s.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096.0 / (1 << 20) as f64)
}

/// Holds the scrollbar thumb and drags it slowly down the whole track, letting each fetch land
/// before the next frame: every frame paints a screen of text it has never shown before (the
/// worst case for per-cell caches).
fn drag_sweep(b: &mut Bench, frames: usize) -> Run {
    let (from, lo, hi) = thumb(b);
    let rss0 = rss_mb();
    let mut run = Run::default();
    pointer_button(b, from, true);
    let t = b.frame();
    run.record(Kind::Drag, t, false, b);
    let steps = (frames / 2).max(1);
    for i in 1..=steps {
        let y = lo + (hi - lo) * i as f32 / steps as f32;
        b.h.input_mut()
            .events
            .push(Event::PointerMoved(pos2(from.x, y)));
        // The frame that moves (draws the stale window) and, once the fetch landed, the frame
        // that paints the new rows.
        for _ in 0..2 {
            let indexing = b.indexing();
            let t = b.frame();
            run.record(Kind::Drag, t, indexing, b);
            assert!(
                b.app().wait_for_fetch(Duration::from_secs(10)),
                "fetch timed out"
            );
        }
    }
    pointer_button(b, pos2(from.x, hi), false);
    b.frame();
    if let (Some(a), Some(z)) = (rss0, rss_mb()) {
        println!("[budget]   sweep RSS {a:.0} MB -> {z:.0} MB");
    }
    run
}

/// Startup and frame budgets on a generated CSV (default 1 GB), while it is still being
/// indexed in the background and, if indexing finishes in time, afterwards.
#[test]
fn csv_budgets() {
    let _serial = serial();
    let mb = env_u64("VG_BUDGET_MB", 1024).max(1);
    let frames = env_u64("VG_BUDGET_FRAMES", 300) as usize;
    let dir = ScratchDir::new();
    let path = dir.path().join("budget.csv");
    let t = Instant::now();
    let gen = csvgen::generate(&path, mb << 20, 0x0bad_5eed).expect("write CSV");
    let gen_time = t.elapsed();
    println!(
        "[budget] generated {:.1} MB, {} rows x {} cols ({} blocks of {} rows) in {:.0} ms",
        gen.bytes as f64 / (1 << 20) as f64,
        gen.rows,
        csvgen::COLS,
        gen.blocks,
        gen.block_rows,
        ms(gen_time)
    );
    measure_document_open(&path);
    csv_app(&path, gen, frames);
    // The app is dropped by now, but its detached viewport worker may still hold the mmap
    // for a moment (Windows refuses to delete a mapped file): retry, then warn.
    dir.close();
}

/// Scrolling a million-row CSV whose first columns are formatted (bold, italic, underline and
/// strikethrough on whole columns: every visible cell takes the rich text path) stays within
/// the same frame budget as plain text.
#[test]
fn csv_formatted_budgets() {
    let _serial = serial();
    let mb = env_u64("VG_BUDGET_FORMAT_MB", 128).max(1);
    let frames = env_u64("VG_BUDGET_FRAMES", 300) as usize;
    let dir = ScratchDir::new();
    let path = dir.path().join("formatted.csv");
    let gen = csvgen::generate(&path, mb << 20, 0x0bad_5eed).expect("write CSV");
    println!(
        "[budget] formatted: {} rows x {} cols ({:.0} MB)",
        gen.rows,
        csvgen::COLS,
        gen.bytes as f64 / (1 << 20) as f64
    );
    let (mut b, _s) = start(
        Args {
            file: Some(PathBuf::from(&path)),
            demo: None,
        },
        "csv formatted",
    );
    let wait = Instant::now();
    while b.indexing() {
        assert!(
            wait.elapsed() < Duration::from_secs(60),
            "csv formatted: still loading after 60 s (whole-column formatting needs the file)"
        );
        b.frame();
        std::thread::sleep(Duration::from_millis(16));
    }
    // Whole columns A..D: select them (Ctrl+Space on a range), then format.
    b.h.state_mut().grid.sel = vg_grid::Selection {
        anchor: vg_grid::Cursor::new(0, 0),
        active: vg_grid::Cursor::new(0, 3),
        extra: Vec::new(),
        cursor: None,
    };
    b.frame();
    push_key(&mut b, Key::Space, Modifiers::COMMAND);
    b.frame();
    // Excel for Mac strikes through with Cmd+Shift+X; Ctrl+5 elsewhere.
    let strike = if cfg!(target_os = "macos") {
        (Key::X, Modifiers::COMMAND | Modifiers::SHIFT)
    } else {
        (Key::Num5, Modifiers::COMMAND)
    };
    let cmd = Modifiers::COMMAND;
    for (key, mods) in [(Key::B, cmd), (Key::I, cmd), (Key::U, cmd), strike] {
        push_key(&mut b, key, mods);
        b.frame();
    }
    b.frame();
    let sh = b.app().host().expect("open").cell_format(1_000, 1);
    assert!(sh.xf.bold && sh.xf.italic && sh.xf.strike, "{sh:?}");
    let t = Instant::now();
    let run = scroll_workload(&mut b, frames, 0x5eed_0004);
    run.print("csv formatted");
    run.check("csv formatted scrolling");
    println!(
        "[budget] formatted: scroll workload took {:.0} ms",
        ms(t.elapsed())
    );
    drop(b);
    dir.close();
}

/// Scrolling a sheet with 300,000 merged cells (an XLSX written with that many `<mergeCell>`s)
/// stays within the frame budget: merges are looked up by index, not scanned per frame.
#[test]
fn xlsx_many_merges_budgets() {
    use vg_core::{CellRange, SheetId};
    use vg_doc::{DocEvent, Document, JobResult, SaveFormat, SaveScope};
    let _serial = serial();
    let n: u64 = env_u64("VG_BUDGET_MERGES", 300_000);
    let frames = env_u64("VG_BUDGET_FRAMES", 300) as usize;
    let dir = ScratchDir::new();
    let path = dir.path().join("merges.xlsx");
    {
        let mut doc = Document::new_empty(std::sync::Arc::new(vg_core::NoopNotifier));
        let tsv: String = (0..n).map(|i| format!("row {i}\n")).collect();
        doc.paste_tsv(SheetId(0), (0, 0), &tsv).expect("paste");
        vg_doc::testkit::set_merges(
            &doc,
            SheetId(0),
            (0..n)
                .map(|i| CellRange {
                    r0: i,
                    c0: 0,
                    r1: i,
                    c1: 1,
                })
                .collect(),
        );
        let id = doc.save(&path, SaveFormat::Xlsx, SaveScope::WholeSheet);
        let t = Instant::now();
        'wait: loop {
            for e in doc.poll() {
                if let DocEvent::JobDone { id: i, result } = e {
                    if i == id {
                        assert!(matches!(result, JobResult::Saved(_)), "{result:?}");
                        break 'wait;
                    }
                }
            }
            assert!(t.elapsed() < Duration::from_secs(120), "save timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let (mut b, _s) = start(
        Args {
            file: Some(PathBuf::from(&path)),
            demo: None,
        },
        "xlsx merges",
    );
    let wait = Instant::now();
    while b.indexing() && wait.elapsed() < Duration::from_secs(120) {
        b.frame();
        std::thread::sleep(Duration::from_millis(16));
    }
    // Let the sheet finish loading (merges are read after the cells): wait until they are in.
    let first = CellRange {
        r0: 0,
        c0: 0,
        r1: 0,
        c1: 1,
    };
    while !b.app().host().is_some_and(|h| h.is_merged(first)) {
        assert!(
            wait.elapsed() < Duration::from_secs(120),
            "xlsx merges: merged cells not loaded after 120 s"
        );
        b.frame();
        std::thread::sleep(Duration::from_millis(16));
    }
    let run = scroll_workload(&mut b, frames, 0x5eed_0005);
    run.print("xlsx merges");
    run.check("xlsx merges scrolling");
    drop(b);
    dir.close();
}

/// Moving and resizing charts with the mouse, over a filtered and an unfiltered sheet, stays
/// within the frame budget.
#[test]
fn chart_drag_budgets() {
    let _serial = serial();
    let frames = env_u64("VG_BUDGET_FRAMES", 300) as usize;
    let dir = ScratchDir::new();
    let path = dir.path().join("charts.xlsx");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/charts_combo.xlsx");
    std::fs::copy(fixture, &path).expect("copy the fixture");
    let (mut b, _s) = start(
        Args {
            file: Some(PathBuf::from(&path)),
            demo: None,
        },
        "charts",
    );
    let loaded = |b: &mut Bench| {
        let t = Instant::now();
        while b.app().charts.is_empty() || !b.app().charts.loaded() {
            assert!(t.elapsed() < Duration::from_secs(60), "charts not loaded");
            b.frame();
        }
        b.frame();
    };
    loaded(&mut b);
    let mut run = Run::default();
    for filtered in [false, true] {
        if filtered {
            let host = b.h.state_mut().host_mut().expect("open");
            host.filter(vg_core::Pred::Cmp(
                1,
                vg_core::CmpOp::Ge,
                vg_core::Value::Number(150.0),
            ));
            let t = Instant::now();
            while !b.app().host().is_some_and(|h| h.view_active()) {
                assert!(t.elapsed() < Duration::from_secs(60), "not filtered");
                b.frame();
            }
            loaded(&mut b);
        }
        // Its middle moves it, its corner (selected by the move) resizes it.
        for corner in [false, true] {
            let r = b.app().charts.shown_rects()[0].1;
            let from = if corner { r.right_bottom() } else { r.center() };
            pointer_button(&mut b, from, true);
            b.frame();
            for i in 0..frames / 4 {
                let a = i as f32 / 10.0;
                let to = from + egui::vec2(60.0 * a.sin(), 60.0 * a.cos());
                b.h.input_mut().events.push(Event::PointerMoved(to));
                let t = b.frame();
                run.record(Kind::Drag, t, false, &b);
                assert!(b.app().charts.dragging(), "corner {corner}, frame {i}");
            }
            pointer_button(&mut b, from + egui::vec2(30.0, 30.0), false);
            let t = b.frame();
            run.record(Kind::Drag, t, false, &b);
            b.frame();
            let now = b.app().charts.shown_rects()[0].1;
            assert_ne!(now, r, "corner {corner}");
        }
    }
    run.print("chart drag");
    run.check("chart drag");
    drop(b);
    dir.close();
}

/// A temporary directory removed on drop (including during a panic) with retries: on Windows
/// a file stays undeletable while a detached worker still maps it, and a 1 GB CSV must not
/// be leaked silently nor turn a passing run into a failure.
struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    /// How long removal keeps retrying, and the pause between attempts.
    const RETRY_FOR: Duration = Duration::from_secs(10);
    const RETRY_EVERY: Duration = Duration::from_millis(50);

    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("vg-budget-")
            .tempdir()
            .expect("tempdir");
        ScratchDir { path: dir.keep() }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Removes the directory now (see [`ScratchDir::remove`]); dropping does the work.
    fn close(self) {}

    /// Best-effort removal: retries for [`Self::RETRY_FOR`], then prints a warning (never
    /// panics). Returns whether the directory is gone.
    fn remove(path: &Path) -> bool {
        let start = Instant::now();
        loop {
            match std::fs::remove_dir_all(path) {
                Ok(()) => return true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
                Err(e) if start.elapsed() >= Self::RETRY_FOR => {
                    eprintln!(
                        "[budget] WARNING: could not remove {} after {:.1} s: {e}; \
                         delete it by hand",
                        path.display(),
                        start.elapsed().as_secs_f64()
                    );
                    return false;
                }
                Err(_) => std::thread::sleep(Self::RETRY_EVERY),
            }
        }
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        Self::remove(&self.path);
    }
}

#[test]
fn scratch_dir_is_removed_on_close_and_on_panic() {
    let dir = ScratchDir::new();
    let path = dir.path().to_path_buf();
    std::fs::write(path.join("f"), b"x").expect("write");
    dir.close();
    assert!(!path.exists());

    let path = std::panic::catch_unwind(|| {
        let dir = ScratchDir::new();
        std::fs::write(dir.path().join("f"), b"x").expect("write");
        let path = dir.path().to_path_buf();
        std::panic::panic_any(path);
    })
    .expect_err("panicked")
    .downcast::<PathBuf>()
    .expect("path payload");
    assert!(!path.exists(), "removed while unwinding");
    // Removing what is already gone is fine.
    assert!(ScratchDir::remove(&path));
}

/// `vg_doc::Document::open` alone (warm: the file was just written), best and median of 3.
fn measure_document_open(path: &Path) {
    let mut s = Samples::default();
    for _ in 0..3 {
        let t = Instant::now();
        let doc = vg_doc::Document::open(path, Arc::new(NoopNotifier)).expect("open CSV");
        s.push(ms(t.elapsed()));
        let t = Instant::now();
        drop(doc);
        let d = ms(t.elapsed());
        if d > 50.0 {
            println!("[budget] note: dropping the Document took {d:.1} ms");
        }
    }
    let best = s.0.iter().copied().fold(f64::MAX, f64::min);
    println!(
        "[budget] Document::open warm: best {best:.2} ms, median {:.2} ms",
        s.pct(0.5)
    );
    // What the app's first frame runs synchronously on the UI thread.
    let mut host = Samples::default();
    for _ in 0..3 {
        let t = Instant::now();
        let h = vg_app::host::doc::DocHost::open(path, Arc::new(NoopNotifier)).expect("open");
        host.push(ms(t.elapsed()));
        drop(h);
    }
    println!(
        "[budget] DocHost::open warm (blocks the UI thread): median {:.2} ms",
        host.pct(0.5)
    );
    let cap = first_paint_cap_ms();
    assert!(
        best <= cap,
        "Document::open took {best:.1} ms (cap {cap} ms)"
    );
}

fn csv_app(path: &Path, gen: Generated, frames: usize) {
    let (mut b, s) = start(
        Args {
            file: Some(PathBuf::from(path)),
            demo: None,
        },
        "csv",
    );
    check_startup("csv", &s);
    let indexing_at_start = b.indexing();
    let run = scroll_workload(&mut b, frames, 0x5eed_0002);
    run.print("csv (indexing)");
    if !indexing_at_start {
        println!("[budget]   note: indexing had already finished before scrolling started");
    }
    run.check("csv scrolling");
    if run.while_indexing.len() > 0 {
        let p99 = run.while_indexing.pct(0.99);
        let cap = RELEASE_FRAME_MS * slack();
        assert!(
            p99 <= cap,
            "csv: frame p99 while indexing {p99:.2} ms > {cap} ms"
        );
    }

    // Let the indexer finish (bounded so CI stays fast), keep painting like the app would.
    let wait = Instant::now();
    let limit = Duration::from_secs(env_u64("VG_BUDGET_INDEX_WAIT_S", 20));
    while b.indexing() && wait.elapsed() < limit {
        b.frame();
        std::thread::sleep(Duration::from_millis(16));
    }
    if b.indexing() {
        println!(
            "[budget] csv: still indexing after {:.1} s more; skipping the indexed run",
            wait.elapsed().as_secs_f64()
        );
    } else {
        b.frame();
        let rows = b.app().service().expect("open").model().shape().rows;
        println!(
            "[budget] csv: indexed {rows} rows ({:.1} s after scrolling ended)",
            wait.elapsed().as_secs_f64()
        );
        assert_eq!(rows, gen.rows, "row count after indexing");
        let run = scroll_workload(&mut b, frames, 0x5eed_0003);
        run.print("csv (indexed)");
        run.check("csv scrolling (indexed)");
    }
    let t = Instant::now();
    drop(b);
    println!(
        "[budget] csv: closing the app took {:.1} ms",
        ms(t.elapsed())
    );
}

/// The tests measure time: run them one at a time.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
