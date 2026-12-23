//! `XlsxBook`: workbook structure, lazy per-sheet loading and dropped-feature detection.
use crate::book::{
    read_dynamic_cm, read_sst, read_structure, read_styles, SheetEntry, SheetKind, Styles,
};
use crate::budget::{Budget, BudgetStop};
use crate::keep::{KeptComments, KeptParts, KeptSheet};
use crate::opc::{Package, Source};
use crate::sheet::{spawn_load, LoadErr, XlsxSheet};
use crate::store::StringPool;
use crate::ReadOptions;
use parking_lot::{Mutex, RwLock};
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock};
use vg_core::{
    Cancel, CoreError, DateSystem, DefinedName, Notifier, Result, SheetMeta, StyleSheet,
    TableSource, WorkbookProps, WorkbookSource,
};

/// State shared by the book and all its sheets (and their loader threads).
pub(crate) struct BookShared {
    pub src: Source,
    pub pool: RwLock<StringPool>,
    pub sst: Vec<u32>,
    /// False when the memory budget stopped reading sharedStrings.xml.
    pub sst_complete: bool,
    pub styles: Styles,
    /// Per `cm` value (1-based): does it point at a dynamic-array metadata record?
    pub dynamic_cm: Vec<bool>,
    pub date_system: DateSystem,
    pub max_cells: Option<u64>,
    pub cells: AtomicU64,
    /// Workbook-wide memory budget (`ReadOptions::memory_budget`).
    pub budget: Budget,
    pub notify: Arc<dyn Notifier>,
    pub cancel: Cancel,
    pub warnings: Mutex<Vec<String>>,
}

/// A loaded workbook: one columnar in-memory store per sheet, filled by background loaders.
pub struct XlsxBook {
    shared: Arc<BookShared>,
    entries: Vec<SheetEntry>,
    tables: Vec<OnceLock<Arc<XlsxSheet>>>,
    props: WorkbookProps,
    names: Vec<DefinedName>,
    /// Package-level features the writer drops (charts, pivots, VBA, ...).
    pkg_features: Vec<String>,
    /// Per sheet: features known from its relationships (comments).
    rel_features: Vec<Vec<&'static str>>,
    kept: OnceLock<Arc<KeptParts>>,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

fn package_features(pkg: &Package) -> Vec<String> {
    let count = |suffix: &str| {
        pkg.part_names()
            .filter(|n| {
                pkg.content_type(n)
                    .is_some_and(|t| t.to_ascii_lowercase().ends_with(suffix))
            })
            .count()
    };
    let mut v = Vec::new();
    let charts = count("drawingml.chart+xml");
    let images = pkg
        .part_names()
        .filter(|n| n.starts_with("xl/media/"))
        .count();
    let drawings = count("drawing+xml");
    if charts > 0 {
        v.push(plural(charts, "chart", "charts"));
    }
    if images > 0 {
        v.push(plural(images, "image", "images"));
    }
    if drawings > 0 && charts == 0 && images == 0 {
        v.push(plural(drawings, "drawing (shapes)", "drawings (shapes)"));
    }
    let embedded = pkg
        .part_names()
        .filter(|n| n.starts_with("xl/embeddings/"))
        .count();
    if embedded > 0 {
        v.push(plural(embedded, "embedded object", "embedded objects"));
    }
    let pivots = count("spreadsheetml.pivottable+xml");
    let caches = count("spreadsheetml.pivotcachedefinition+xml");
    if pivots > 0 {
        v.push(plural(pivots, "pivot table", "pivot tables"));
    } else if caches > 0 {
        v.push(plural(caches, "pivot cache", "pivot caches"));
    }
    let vba = count("vbaproject")
        + pkg
            .part_names()
            .filter(|n| n.ends_with("vbaproject.bin"))
            .count();
    if vba > 0 {
        v.push("VBA macros".to_string());
    }
    for (suffix, one, many) in [
        ("spreadsheetml.table+xml", "Excel table", "Excel tables"),
        (
            "spreadsheetml.externallink+xml",
            "external link",
            "external links",
        ),
        ("slicer+xml", "slicer", "slicers"),
        ("timeline+xml", "timeline", "timelines"),
        (
            "spreadsheetml.connections+xml",
            "data connection",
            "data connections",
        ),
        (
            "spreadsheetml.querytable+xml",
            "query table",
            "query tables",
        ),
        ("activex+xml", "ActiveX control", "ActiveX controls"),
        ("ctrlprop+xml", "form control", "form controls"),
    ] {
        let n = count(suffix);
        if n > 0 {
            v.push(plural(n, one, many));
        }
    }
    v
}

/// Largest comments / VML part carried over.
const MAX_KEPT_PART: u64 = 16 << 20;

fn read_all(pkg: &mut Package, part: &str) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let (r, size) = pkg.open_part(part, None).ok()??;
    if size > MAX_KEPT_PART {
        return None;
    }
    let mut v = Vec::with_capacity(size as usize);
    r.take(MAX_KEPT_PART + 1).read_to_end(&mut v).ok()?;
    (v.len() as u64 <= MAX_KEPT_PART).then_some(v)
}

/// A sheet's legacy comments and their VML drawing, if they can be carried over unchanged:
/// no threaded comments (they need parts the writer does not produce), the VML is the one the
/// sheet's `<legacyDrawing>` points at, has no relationships of its own (pictures) and holds
/// nothing but note shapes (no form controls).
fn read_comments(
    pkg: &mut Package,
    sheet_part: &str,
    legacy_rid: Option<&str>,
) -> Option<KeptComments> {
    let rels = pkg.rels(sheet_part).ok()?;
    if rels.iter().any(|r| r.is("threadedComment")) {
        return None;
    }
    let mut comments = rels.iter().filter(|r| r.is("comments") && !r.external);
    let c = comments.next()?;
    if comments.next().is_some() {
        return None;
    }
    let v = rels
        .iter()
        .find(|r| Some(r.id.as_str()) == legacy_rid && r.is("vmlDrawing") && !r.external)?;
    if !pkg.rels(&v.target).ok()?.is_empty() {
        return None;
    }
    let vml = read_all(pkg, &v.target)?;
    let lower = String::from_utf8_lossy(&vml).to_ascii_lowercase();
    let types = lower.matches("objecttype=").count();
    let notes =
        lower.matches("objecttype=\"note\"").count() + lower.matches("objecttype='note'").count();
    if types == 0 || types != notes {
        return None;
    }
    let comments = read_all(pkg, &c.target)?;
    Some(KeptComments { comments, vml })
}

impl XlsxBook {
    fn open(
        src: Source,
        opts: &ReadOptions,
        cancel: &Cancel,
        notify: Arc<dyn Notifier>,
    ) -> Result<XlsxBook> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let mut pkg = Package::open(&src)?;
        let st = read_structure(&mut pkg)?;
        let styles = match &st.styles_part {
            Some(p) => match pkg.open_part(p, None)? {
                Some((r, _)) => read_styles(r)?,
                None => Styles::empty(),
            },
            None => Styles::empty(),
        };
        // A broken metadata part only means no dynamic-array flags, never a failed open.
        let dynamic_cm = match &st.metadata_part {
            Some(p) => match pkg.open_part(p, None) {
                Ok(Some((r, _))) => read_dynamic_cm(r).unwrap_or_default(),
                _ => Vec::new(),
            },
            None => Vec::new(),
        };
        let mut pool = StringPool::default();
        let budget = Budget::new(opts.memory_budget);
        let mut sst_complete = true;
        let mut warnings = Vec::new();
        let mut pkg_features = package_features(&pkg);
        pkg_features.extend(styles.features.iter().cloned());
        let sst = match &st.sst_part {
            Some(p) => match pkg.open_part(p, None)? {
                Some((r, _)) => {
                    let info = read_sst(r, &mut pool, &budget)?;
                    if info.budget_stopped {
                        sst_complete = false;
                        warnings.push(format!(
                            "shared strings: stopped after {} strings because the workbook \
                             memory budget ({}) was reached; no sheet rows can be loaded",
                            crate::budget::fmt_count(info.ids.len() as u64),
                            crate::budget::fmt_bytes(budget.limit().unwrap_or(0))
                        ));
                    }
                    if info.too_long > 0 {
                        warnings.push(format!(
                            "{} shared strings are longer than 32,767 characters (kept; Excel truncates them)",
                            info.too_long
                        ));
                    }
                    if info.truncated > 0 {
                        warnings.push(format!(
                            "{} oversized shared strings were truncated",
                            info.truncated
                        ));
                    }
                    if info.rich > 0 {
                        pkg_features.push(format!(
                            "rich text formatting in {}",
                            plural(info.rich, "string", "strings")
                        ));
                    }
                    info.ids
                }
                None => Vec::new(),
            },
            None => Vec::new(),
        };
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let mut rel_features = Vec::with_capacity(st.sheets.len());
        for e in &st.sheets {
            let mut f = Vec::new();
            if let Some(p) = &e.part {
                for r in pkg.rels(p)? {
                    if (r.is("comments") || r.is("threadedComment")) && !f.contains(&"comments") {
                        f.push("comments");
                    }
                }
            }
            rel_features.push(f);
        }
        budget.charge_pool(&mut pool);
        let shared = Arc::new(BookShared {
            src,
            pool: RwLock::new(pool),
            sst,
            sst_complete,
            styles,
            dynamic_cm,
            date_system: st.props.date_system,
            max_cells: opts.max_cells,
            cells: AtomicU64::new(0),
            budget,
            notify,
            cancel: cancel.clone(),
            warnings: Mutex::new(warnings),
        });
        let book = XlsxBook {
            shared,
            tables: st.sheets.iter().map(|_| OnceLock::new()).collect(),
            entries: st.sheets,
            props: st.props,
            names: st.names,
            pkg_features,
            rel_features,
            kept: OnceLock::new(),
        };
        if !book.entries.is_empty() {
            let s0 = book.sheet_table(0);
            // Only a cancel or an exceeded cell limit (`max_cells`) fails the open; the memory
            // budget truncates sheet 0 instead (possibly to no rows). Other errors in sheet 0
            // (a missing or corrupt part) stay on that sheet, which keeps the rows read so far
            // and reports itself as incomplete, so the remaining sheets stay readable.
            if let Some(e @ (LoadErr::Cancelled | LoadErr::Unsupported(_))) = s0.wait_first_rows() {
                return Err(e.to_core());
            }
        }
        Ok(book)
    }

    /// Typed access to sheet `index` (starts its background load on first call). Out-of-range
    /// indexes yield an empty, already-loaded sheet.
    pub fn sheet_table(&self, index: usize) -> Arc<XlsxSheet> {
        let Some(e) = self.entries.get(index) else {
            let s = Arc::new(XlsxSheet::new(String::new(), self.shared.clone()));
            s.finish(Ok(()));
            return s;
        };
        self.tables[index]
            .get_or_init(|| {
                let s = Arc::new(XlsxSheet::new(e.name.clone(), self.shared.clone()));
                match (&e.part, e.kind) {
                    (Some(p), SheetKind::Work | SheetKind::Macro) => {
                        spawn_load(s.clone(), p.clone())
                    }
                    _ => s.finish(Ok(())),
                }
                s
            })
            .clone()
    }

    /// The comments and conditional formats the writer can carry over (see
    /// [`crate::WriteBook::keep`]), one entry per sheet. Needs every sheet's XML to have been read,
    /// so this loads and waits for all sheets not loaded yet (once; the answer is cached). A sheet
    /// that failed to load keeps nothing.
    pub fn kept_parts(&self) -> Arc<KeptParts> {
        self.kept
            .get_or_init(|| Arc::new(self.collect_kept()))
            .clone()
    }

    fn collect_kept(&self) -> KeptParts {
        let mut sheets = Vec::with_capacity(self.entries.len());
        let mut pkg = Package::open(&self.shared.src).ok();
        for (i, e) in self.entries.iter().enumerate() {
            let t = self.sheet_table(i);
            let loaded = t.wait_loaded().is_ok() && t.truncated().is_none();
            let info = t.keep_info();
            let mut k = KeptSheet::default();
            if loaded && !info.cf_overflow {
                k.cond_formats = info.cond_formats.filter(|c| !c.is_empty());
            }
            if let (Some(pkg), Some(part)) = (pkg.as_mut(), e.part.as_deref()) {
                k.comments = read_comments(pkg, part, info.legacy_rid.as_deref());
            }
            sheets.push(k);
        }
        let dxfs = if sheets.iter().any(|s| s.cond_formats.is_some()) {
            self.shared.styles.dxfs.clone()
        } else {
            Vec::new()
        };
        KeptParts { sheets, dxfs }
    }

    /// Loads every sheet (one at a time, so at most one extra loader thread runs) and waits for
    /// all of them; returns the first load error.
    pub fn wait_all(&self) -> Result<()> {
        for i in 0..self.entries.len() {
            self.sheet_table(i).wait_loaded()?;
        }
        Ok(())
    }

    /// Approximate heap bytes held by the workbook: the string pool and shared-string table plus
    /// every sheet started so far.
    pub fn memory_bytes(&self) -> usize {
        self.shared.pool.read().bytes()
            + self.shared.sst.capacity() * 4
            + self
                .tables
                .iter()
                .filter_map(|t| t.get())
                .map(|t| t.memory_bytes())
                .sum::<usize>()
    }

    /// Non-fatal problems found so far (over-long strings, sheets that failed to load, sheets
    /// truncated by the memory budget, ...), as user-facing sentences.
    pub fn warnings(&self) -> Vec<String> {
        self.shared.warnings.lock().clone()
    }

    /// The first sheet whose load was stopped by `ReadOptions::memory_budget`, if any. Once this
    /// is `Some` the budget is exhausted: sheets still loading stop at their next row batch and
    /// sheets opened later load no rows (each reports its own stop via
    /// [`XlsxSheet::truncated`]).
    pub fn budget_exceeded(&self) -> Option<BudgetStop> {
        self.shared.budget.first_stop()
    }

    /// The memory budget this workbook was opened with (`None` = unlimited).
    pub fn memory_budget(&self) -> Option<usize> {
        self.shared.budget.limit()
    }

    /// Bytes currently charged against the memory budget: the string pool plus every sheet's
    /// store (and, transiently, the estimates of row batches being applied). Once all loads have
    /// finished it equals [`XlsxBook::memory_bytes`]. Tracked even when the budget is `None`.
    pub fn budget_used(&self) -> usize {
        self.shared.budget.used()
    }
}

/// Cheap: reads `[Content_Types].xml`, `workbook.xml` and rels only (no sheet data).
pub fn list_sheets(path: &Path) -> Result<Vec<SheetMeta>> {
    let mut pkg = Package::open(&Source::Path(path.to_path_buf()))?;
    let st = read_structure(&mut pkg)?;
    Ok(st
        .sheets
        .into_iter()
        .map(|e| SheetMeta {
            name: e.name,
            hidden: e.hidden,
        })
        .collect())
}

/// Streams the sheet XML once. Returns when the workbook structure and the first rows of sheet 0
/// are readable; the remaining rows keep loading in the background (`info().rows_exact` flips to
/// true, `notify.wake()` fires as rows grow, throttled to ~30/s). Other sheets load lazily on the
/// first `sheet(i)` call. Cancelling `cancel` stops all loaders.
///
/// All sheets share `ReadOptions::memory_budget`; reaching it truncates sheets (see there and
/// [`XlsxBook::budget_exceeded`]) but never fails the open, even when it is reached while the
/// first rows of sheet 0 are read (sheet 0 then holds fewer rows, possibly none).
///
/// Errors: `Unsupported` for macro-enabled/binary/encrypted workbooks and when
/// `ReadOptions::max_cells` is exceeded, `Parse` for malformed packages, `Cancelled`.
pub fn open_workbook(
    path: &Path,
    opts: &ReadOptions,
    cancel: &Cancel,
    notify: Arc<dyn Notifier>,
) -> Result<XlsxBook> {
    XlsxBook::open(Source::Path(path.to_path_buf()), opts, cancel, notify)
}

/// Like [`open_workbook`] but reads the package from memory (benchmarks, fuzzing, embedded
/// files).
pub fn open_workbook_bytes(
    bytes: impl Into<Arc<[u8]>>,
    opts: &ReadOptions,
    cancel: &Cancel,
    notify: Arc<dyn Notifier>,
) -> Result<XlsxBook> {
    XlsxBook::open(Source::Bytes(bytes.into()), opts, cancel, notify)
}

impl WorkbookSource for XlsxBook {
    fn sheets(&self) -> Vec<SheetMeta> {
        self.entries
            .iter()
            .map(|e| SheetMeta {
                name: e.name.clone(),
                hidden: e.hidden,
            })
            .collect()
    }

    fn sheet(&self, index: usize) -> Arc<dyn TableSource> {
        self.sheet_table(index)
    }

    fn styles(&self) -> Arc<StyleSheet> {
        self.shared.styles.sheet.clone()
    }

    fn props(&self) -> WorkbookProps {
        self.props.clone()
    }

    fn defined_names(&self) -> Vec<DefinedName> {
        self.names.clone()
    }

    /// Package-level features plus per-sheet ones. Sheet-level detection needs the sheet XML, so
    /// this loads (and waits for) every sheet not loaded yet; saving reads all sheets anyway.
    fn dropped_on_save(&self) -> Vec<String> {
        let mut v = self.pkg_features.clone();
        for (i, e) in self.entries.iter().enumerate() {
            match e.kind {
                SheetKind::Chart => v.push(format!("chart sheet '{}'", e.name)),
                SheetKind::Dialog => v.push(format!("dialog sheet '{}'", e.name)),
                SheetKind::Macro => v.push(format!("Excel 4.0 macro sheet '{}'", e.name)),
                SheetKind::Work => {}
            }
            let t = self.sheet_table(i);
            if let Err(err) = t.wait_loaded() {
                v.push(format!(
                    "rows after row {} (the sheet failed to load: {err}) on {}",
                    t.info().rows,
                    e.name
                ));
            }
            if let Some(stop) = t.truncated() {
                v.push(stop.dropped());
            }
            let kept = self.kept_parts();
            let mut feats = self.rel_features[i].clone();
            // Carried over by the writer (see `kept_parts`).
            feats.retain(|f| *f != "comments" || !kept.has_comments(i));
            for f in t.features() {
                if !feats.contains(&f) {
                    feats.push(f);
                }
            }
            for f in feats {
                v.push(format!("{f} on {}", e.name));
            }
        }
        v
    }
}
