//! Regression tests for the wave-2 bench findings: memory released before a saved file is
//! re-opened, and the recalculation progress API.
use crate::backend::{Backend, Formulas, Opened, XlsxWrite};
use crate::testkit::{mock_document, MockBackend};
use crate::{DocEvent, Document, JobResult, SaveFormat, SaveScope};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellWindow, DateSystem, Eol, NoopNotifier, Notifier, Result, SheetFeed, SheetId,
    TableSource, Value, WorkbookProps,
};
use vg_numfmt::{Entry, Formatted};

/// Mock backend that records, on every `open`, whether sources from earlier opens were still
/// alive.
#[derive(Default)]
struct Tracking {
    inner: MockBackend,
    opened: Mutex<Vec<Weak<dyn TableSource>>>,
    /// One entry per `open` after the first: were earlier sources still referenced?
    alive_at_open: Mutex<Vec<bool>>,
}

impl Backend for Tracking {
    fn parse_entry(&self, input: &str, sys: DateSystem) -> Entry {
        self.inner.parse_entry(input, sys)
    }
    fn check_format(&self, code: &str) -> std::result::Result<(), String> {
        self.inner.check_format(code)
    }
    fn format(&self, v: &Value, code: &str, sys: DateSystem) -> Formatted {
        self.inner.format(v, code, sys)
    }
    fn builtin_code(&self, id: u32) -> Option<&'static str> {
        self.inner.builtin_code(id)
    }
    fn shift_formula(
        &self,
        f: &str,
        d_row: i64,
        d_col: i64,
    ) -> std::result::Result<String, String> {
        self.inner.shift_formula(f, d_row, d_col)
    }
    fn new_formulas(&self, props: &WorkbookProps) -> Box<dyn Formulas> {
        self.inner.new_formulas(props)
    }
    fn open(
        &self,
        path: &Path,
        notify: Arc<dyn Notifier>,
    ) -> std::result::Result<Opened, crate::DocError> {
        {
            let mut seen = self.opened.lock().unwrap();
            if !seen.is_empty() {
                let alive = seen.iter().any(|w| w.strong_count() > 0);
                self.alive_at_open.lock().unwrap().push(alive);
            }
            let o = self.inner.open(path, notify.clone())?;
            seen.extend(o.sheets.iter().map(|(_, s)| Arc::downgrade(s)));
            return Ok(o);
        }
    }
    fn write_csv(
        &self,
        feed: &dyn SheetFeed,
        out: &Path,
        delimiter: u8,
        bom: bool,
        eol: Eol,
        cancel: &Cancel,
        progress: &dyn Fn(f32),
    ) -> Result<()> {
        self.inner
            .write_csv(feed, out, delimiter, bom, eol, cancel, progress)
    }
    fn write_xlsx(
        &self,
        out: &Path,
        book: &XlsxWrite<'_>,
        cancel: &Cancel,
        progress: &dyn Fn(f32),
    ) -> Result<()> {
        self.inner.write_xlsx(out, book, cancel, progress)
    }
}

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn wait_done(doc: &mut Document) -> JobResult {
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { result, .. } = e {
                return result;
            }
        }
        assert!(start.elapsed() < Duration::from_secs(20), "job timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn save_releases_the_old_source_before_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.csv");
    std::fs::write(&a, "h1,h2\n1,2\n3,4\n").unwrap();
    for target in [dir.path().join("b.csv"), a.clone()] {
        let backend = Arc::new(Tracking::default());
        let mut doc = Document::open_with(backend.clone(), &a, noop()).unwrap();
        doc.set_cell(SheetId(0), 0, 0, "10").unwrap();
        let id = doc.save(
            &target,
            SaveFormat::Csv {
                delimiter: b',',
                bom: false,
            },
            SaveScope::WholeSheet,
        );
        let _ = id;
        let r = wait_done(&mut doc);
        assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
        let alive = backend.alive_at_open.lock().unwrap().clone();
        assert_eq!(alive, vec![false], "old source alive while re-opening");
        assert!(!doc.is_dirty());
        assert_eq!(doc.grid(SheetId(0)).edit_text(0, 0), "10");
    }
}

#[test]
fn recalc_progress_is_observable() {
    let mut doc = mock_document(noop());
    let g0 = doc.recalc_generation();
    doc.set_cell(SheetId(0), 0, 0, "4").unwrap();
    doc.set_cell(SheetId(0), 0, 1, "=A1*2").unwrap();
    let start = Instant::now();
    while doc.is_recalculating() || doc.recalc_generation() == g0 {
        let _ = doc.poll();
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "recalc never finished"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(doc.recalc_generation() > g0);
    let g = doc.grid(SheetId(0));
    let mut w = CellWindow::new(0..1, 1..2);
    g.fetch(0..1, 1..2, &mut w);
    assert_eq!(
        w.get(0, 1).map(|c| c.0.to_string()).unwrap_or_default(),
        "8"
    );
    // An undo is another recalculation.
    let g1 = doc.recalc_generation();
    assert!(doc.undo());
    let start = Instant::now();
    while doc.is_recalculating() || doc.recalc_generation() == g1 {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "recalc never finished"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}
