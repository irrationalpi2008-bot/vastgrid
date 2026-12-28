//! `XlsxBook`: workbook structure, lazy per-sheet loading and dropped-feature detection.
use crate::book::{read_dynamic_cm, read_structure, read_styles, SheetEntry, SheetKind, Styles};
use crate::budget::{Budget, BudgetStop};
use crate::external::read_links;
use crate::keep::{
    KeptComments, KeptParts, KeptSheet, MAX_IMAGE, MAX_IMAGES_TOTAL, MAX_KEPT_TOTAL,
};
use crate::opc::{Package, Source};
use crate::shapes::KeptMedia;
use crate::sheet::{spawn_load, LoadErr, XlsxSheet};
use crate::sst::{parse_into, spawn_parse, SstSummary, SstTable};
use crate::store::StringPool;
use crate::ReadOptions;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock};
use vg_core::{
    Cancel, CoreError, DateSystem, DefinedName, ListObject, Notifier, Result, SheetId, SheetMeta,
    StyleSheet, TableSource, WorkbookProps, WorkbookSource,
};

/// State shared by the book and all its sheets (and their loader threads).
pub(crate) struct BookShared {
    pub src: Source,
    pub pool: RwLock<StringPool>,
    /// sst index -> pool id; filled while sharedStrings.xml is parsed (see `crate::sst`).
    pub sst: Arc<SstTable>,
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

/// Aborts the shared-strings parser unless disarmed.
struct AbortOnDrop(Option<Arc<SstTable>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            t.abort();
        }
    }
}

impl BookShared {
    /// Warnings about sharedStrings.xml (known once it has been read).
    fn sst_warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        if let Some(e) = self.sst.failure() {
            if !matches!(e, LoadErr::Cancelled) {
                w.push(format!("shared strings could not be read: {}", e.to_core()));
            }
            return w;
        }
        let Some(SstSummary {
            count,
            counters,
            budget_stopped,
        }) = self.sst.summary()
        else {
            return w;
        };
        if budget_stopped {
            w.push(format!(
                "shared strings: stopped after {} strings because the workbook \
                 memory budget ({}) was reached; no sheet rows can be loaded",
                crate::budget::fmt_count(count as u64),
                crate::budget::fmt_bytes(self.budget.limit().unwrap_or(0))
            ));
        }
        if counters.too_long > 0 {
            w.push(format!(
                "{} shared strings are longer than 32,767 characters (kept; Excel truncates them)",
                counters.too_long
            ));
        }
        if counters.truncated > 0 {
            w.push(format!(
                "{} oversized shared strings were truncated",
                counters.truncated
            ));
        }
        w
    }
}

/// A loaded workbook: one columnar in-memory store per sheet, filled by background loaders.
pub struct XlsxBook {
    shared: Arc<BookShared>,
    entries: Vec<SheetEntry>,
    active: usize,
    tables: Vec<OnceLock<Arc<XlsxSheet>>>,
    props: WorkbookProps,
    names: Vec<DefinedName>,
    /// Excel tables of the worksheets (`xl/tables/tableN.xml`), in sheet order.
    list_objects: Vec<ListObject>,
    /// Package-level features the writer drops (charts, pivots, VBA, ...).
    pkg_features: Vec<String>,
    /// Per sheet: features known from its relationships (comments).
    rel_features: Vec<Vec<&'static str>>,
    /// Per sheet: the charts of its drawing that the writer carries over.
    charts: Vec<Vec<Arc<crate::FileChart>>>,
    /// The file's theme part, when it can be carried over.
    theme: Option<Arc<[u8]>>,
    /// The image and drawing parts of the package; those that are not a worksheet's are lost.
    images: Vec<String>,
    drawings: Vec<String>,
    /// Charts of the package that are not carried over.
    lost_charts: usize,
    /// Per sheet: the pivot tables the writer carries over.
    pivots: Vec<Vec<Arc<crate::FilePivot>>>,
    /// Workbooks the formulas link to (`xl/externalLinks`), in file order.
    external: Vec<vg_core::ExternalBook>,
    /// The link parts and their relationships, verbatim (written back on save).
    external_kept: Arc<Vec<crate::external::KeptExternalLink>>,
    kept: OnceLock<KeptState>,
    /// Bytes of kept comment/VML/conditional-format parts, charged to the budget.
    kept_bytes: std::sync::atomic::AtomicUsize,
}

/// The carried-over parts plus what was found but could not be kept.
struct KeptState {
    parts: Arc<KeptParts>,
    /// Per sheet: it has conditional formats that were dropped for want of room.
    cf_capped: Vec<bool>,
    /// Per sheet: validations / hyperlinks that were dropped (too large, unreadable, a link to
    /// a relationship that does not exist).
    extra_lost: Vec<Vec<&'static str>>,
    /// Per sheet: the pictures and shapes that are not kept, as `dropped_on_save` words.
    objects_lost: Vec<Vec<String>>,
    /// The drawings that were read, and the images in them: what of them is lost is in
    /// `objects_lost`.
    drawn: rustc_hash::FxHashSet<String>,
    /// Kept conditional formats refer to `<dxf>` styles that could not be read in full.
    dxf_lossy: bool,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// `linked`: external-link parts the workbook lists (and the writer carries over): only the
/// others count as lost. So do the pivot tables and pivot caches carried over
/// (`pivots_kept`). `charts` chart parts are lost. Images and drawings are not looked at here.
fn package_features(
    pkg: &Package,
    linked: usize,
    charts: usize,
    pivots_kept: (usize, usize),
) -> Vec<String> {
    let count = |suffix: &str| {
        pkg.part_names()
            .filter(|n| {
                pkg.content_type(n)
                    .is_some_and(|t| t.to_ascii_lowercase().ends_with(suffix))
            })
            .count()
    };
    let mut v = Vec::new();
    if charts > 0 {
        v.push(plural(charts, "chart", "charts"));
    }
    let embedded = pkg
        .part_names()
        .filter(|n| n.starts_with("xl/embeddings/"))
        .count();
    if embedded > 0 {
        v.push(plural(embedded, "embedded object", "embedded objects"));
    }
    // Pivot tables (and their caches) that are carried over are not lost.
    let pivots = count("spreadsheetml.pivottable+xml").saturating_sub(pivots_kept.0);
    let caches = count("spreadsheetml.pivotcachedefinition+xml").saturating_sub(pivots_kept.1);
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
    // Excel tables are read and written back (`crate::tables`); what of them is lost is
    // reported per table when they are read.
    for (suffix, one, many) in [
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
        let n = if suffix.contains("externallink") {
            n.saturating_sub(linked)
        } else {
            n
        };
        if n > 0 {
            v.push(plural(n, one, many));
        }
    }
    v
}

/// Largest comments / VML part carried over.
const MAX_KEPT_PART: u64 = 16 << 20;

/// Collection of the kept parts of one workbook: parts are shared between the sheets that point
/// at them, and all of them together stay within [`MAX_KEPT_TOTAL`] and the memory budget.
struct KeptCx<'a> {
    budget: &'a Budget,
    parts: HashMap<String, Option<Arc<[u8]>>>,
    total: u64,
    /// Bytes of images and shapes, which have a limit of their own.
    images_total: u64,
    charged: usize,
}

impl KeptCx<'_> {
    /// Room for `n` more bytes; charges them when granted.
    fn admit(&mut self, n: u64) -> bool {
        if self.total.saturating_add(n) > MAX_KEPT_TOTAL || !self.charge(n) {
            return false;
        }
        self.total += n;
        true
    }

    /// Like [`Self::admit`], for an image or a shape.
    fn admit_image(&mut self, n: u64) -> bool {
        if self.images_total.saturating_add(n) > MAX_IMAGES_TOTAL || !self.charge(n) {
            return false;
        }
        self.images_total += n;
        true
    }

    fn charge(&mut self, n: u64) -> bool {
        let Ok(b) = usize::try_from(n) else {
            return false;
        };
        // Optional memory: never exhausts the budget (which would truncate sheets still loading).
        if !self.budget.try_reserve_optional(b) {
            return false;
        }
        self.charged += b;
        true
    }

    fn read(&mut self, pkg: &mut Package, part: &str) -> Option<Arc<[u8]>> {
        use std::io::Read as _;
        if let Some(c) = self.parts.get(part) {
            return c.clone();
        }
        let got = (|| {
            let (r, size) = pkg.open_part(part, None).ok()??;
            if size > MAX_KEPT_PART || !self.admit(size) {
                return None;
            }
            let mut v = Vec::with_capacity(size as usize);
            r.take(MAX_KEPT_PART + 1).read_to_end(&mut v).ok()?;
            (v.len() as u64 <= MAX_KEPT_PART).then(|| Arc::from(v))
        })();
        self.parts.insert(part.to_string(), got.clone());
        got
    }
}

/// The image part `part`, when it is one and there is room for it.
fn read_image(pkg: &mut Package, cx: &mut KeptCx<'_>, part: &str) -> Option<Arc<KeptMedia>> {
    use std::io::Read as _;
    let content_type = pkg.content_type(part)?.to_string();
    if !content_type.to_ascii_lowercase().starts_with("image/") {
        return None;
    }
    let ext = part.rsplit('/').next()?.rsplit_once('.')?.1;
    let ext = ext.to_ascii_lowercase();
    let taken = matches!(ext.as_str(), "xml" | "rels" | "vml");
    if ext.is_empty() || taken || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let (r, size) = pkg.open_part(part, None).ok()??;
    if size > MAX_IMAGE || !cx.admit_image(size) {
        return None;
    }
    let mut v = Vec::with_capacity(size as usize);
    r.take(size + 1).read_to_end(&mut v).ok()?;
    (v.len() as u64 <= size).then(|| {
        Arc::new(KeptMedia {
            ext,
            content_type,
            bytes: Arc::from(v),
        })
    })
}

/// Whether the part's root element is in the transitional spreadsheetml namespace (Strict
/// files use another one, which the writer's own parts do not match).
fn is_transitional_main(xml: &[u8]) -> bool {
    use quick_xml::events::Event;
    const MAIN: &[u8] = b"http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    let mut r = quick_xml::Reader::from_reader(xml);
    let mut buf = Vec::new();
    loop {
        match r.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.name();
                let want: Vec<u8> = match name.as_ref().iter().position(|&c| c == b':') {
                    Some(i) => [b"xmlns:".as_slice(), &name.as_ref()[..i]].concat(),
                    None => b"xmlns".to_vec(),
                };
                return e
                    .attributes()
                    .with_checks(false)
                    .flatten()
                    .any(|a| a.key.as_ref() == want.as_slice() && a.value.as_ref() == MAIN);
            }
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
        buf.clear();
    }
}

/// A sheet's legacy comments and their VML drawing, if they can be carried over: the VML is the one the
/// sheet's `<legacyDrawing>` points at, has no relationships of its own (pictures) and holds
/// nothing but note shapes (no form controls), and the comments are in the transitional
/// namespace.
fn read_comments(
    pkg: &mut Package,
    cx: &mut KeptCx<'_>,
    sheet_part: &str,
    legacy_rid: Option<&str>,
    persons: bool,
) -> Option<KeptComments> {
    let rels = pkg.rels(sheet_part).ok()?;
    // Threaded comments come with their legacy-note fallback; they are carried over when the
    // workbook's persons part is too and there is one threaded part in the transitional form.
    let mut threaded_rels = rels
        .iter()
        .filter(|r| r.is("threadedComment") && !r.external);
    let threaded_rel = threaded_rels.next();
    if (threaded_rel.is_some() && !persons)
        || threaded_rels.next().is_some()
        || rels.iter().any(|r| r.is("threadedComment") && r.external)
    {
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
    let vml = cx.read(pkg, &v.target)?;
    let lower = String::from_utf8_lossy(&vml).to_ascii_lowercase();
    let types = lower.matches("objecttype=").count();
    let notes =
        lower.matches("objecttype=\"note\"").count() + lower.matches("objecttype='note'").count();
    if types == 0 || types != notes {
        return None;
    }
    let comments = cx.read(pkg, &c.target)?;
    if !is_transitional_main(&comments) {
        return None;
    }
    let threaded = match threaded_rel {
        None => None,
        Some(t) => {
            let x = cx.read(pkg, &t.target)?;
            if !pkg.rels(&t.target).ok()?.is_empty() || !is_threaded_root(&x) {
                return None;
            }
            Some(x)
        }
    };
    Some(KeptComments {
        comments,
        vml,
        threaded,
    })
}

/// Whether the part's root element is `ThreadedComments`.
fn is_threaded_root(xml: &[u8]) -> bool {
    use quick_xml::events::Event;
    let mut r = quick_xml::Reader::from_reader(xml);
    loop {
        match r.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) => {
                return e.local_name().as_ref() == b"ThreadedComments"
            }
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
    }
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
        let budget = Budget::new(opts.memory_budget);
        let links = read_links(&mut pkg, &st.external_parts);
        // Charts of the worksheets' drawings (small parts, read now so they show at once).
        let mut cap = crate::chart::ReadCap {
            left: MAX_KEPT_TOTAL,
        };
        let mut charts = Vec::with_capacity(st.sheets.len());
        let theme = crate::chart::read_theme(&mut pkg, st.theme_part.as_deref(), &mut cap);
        for e in &st.sheets {
            let mut sc = crate::chart::SheetCharts::default();
            if let (Some(p), SheetKind::Work) = (&e.part, e.kind) {
                let rels = pkg.rels(p)?;
                if let Some(d) = rels.iter().find(|r| r.is("drawing") && !r.external) {
                    sc = crate::chart::read_sheet_charts(&mut pkg, &d.target, &theme, &mut cap);
                }
            }
            charts.push(sc.charts);
        }
        let kept_charts: usize = charts.iter().map(Vec::len).sum();
        let of_type = |suffix: &str| -> Vec<String> {
            pkg.part_names()
                .filter(|n| {
                    pkg.content_type(n)
                        .is_some_and(|t| t.to_ascii_lowercase().ends_with(suffix))
                })
                .map(str::to_string)
                .collect()
        };
        let lost_charts = of_type("drawingml.chart+xml")
            .len()
            .saturating_sub(kept_charts);
        let drawings = of_type(".drawing+xml");
        let images = pkg
            .part_names()
            .filter(|n| n.starts_with("xl/media/"))
            .map(str::to_string)
            .collect();
        // Pivot tables of the worksheets (with their caches; records within the same cap).
        let mut pivot_caches = Default::default();
        let mut pivots = Vec::with_capacity(st.sheets.len());
        let formats = crate::pivot_spec::Formats {
            styles: &styles.sheet,
            date: st.props.date_system,
        };
        for e in &st.sheets {
            let mut sp = crate::pivot::SheetPivots::default();
            if let (Some(p), SheetKind::Work) = (&e.part, e.kind) {
                sp = crate::pivot::read_sheet_pivots(
                    &mut pkg,
                    p,
                    &e.name,
                    &mut pivot_caches,
                    &formats,
                    &mut cap.left,
                );
            }
            pivots.push(sp.pivots);
        }
        let kept_pivots: usize = pivots.iter().map(Vec::len).sum();
        let kept_caches = pivot_caches.values().filter(|c| c.is_some()).count();
        let mut pkg_features = package_features(
            &pkg,
            links.kept.len(),
            lost_charts,
            (kept_pivots, kept_caches),
        );
        pkg_features.extend(styles.features.iter().cloned());
        let shared = Arc::new(BookShared {
            src,
            pool: RwLock::new(StringPool::default()),
            sst: Arc::new(SstTable::new()),
            styles,
            dynamic_cm,
            date_system: st.props.date_system,
            max_cells: opts.max_cells,
            cells: AtomicU64::new(0),
            budget,
            notify,
            cancel: cancel.clone(),
            warnings: Mutex::new(Vec::new()),
        });
        // A failed open stops the strings parser (disarmed once the book exists).
        let mut guard = AbortOnDrop(Some(shared.sst.clone()));
        match &st.sst_part {
            Some(p) => match pkg.open_part(p, None)? {
                // Small part: parse it now; a corrupt one fails the open.
                Some((r, size)) if size <= opts.sst_inline_limit => {
                    parse_into(&shared, &|| false, r)?
                }
                // Big part: its own thread, so the first rows do not wait for all strings.
                Some(_) => spawn_parse(shared.clone(), p.clone())?,
                None => shared.sst.finish_empty(),
            },
            None => shared.sst.finish_empty(),
        }
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        shared
            .warnings
            .lock()
            .extend(links.warnings.iter().cloned());
        let mut rel_features = Vec::with_capacity(st.sheets.len());
        let mut list_objects = Vec::new();
        for (i, e) in st.sheets.iter().enumerate() {
            let mut f = Vec::new();
            if let Some(p) = &e.part {
                for r in pkg.rels(p)? {
                    if r.is("comments") && !f.contains(&"comments") {
                        f.push("comments");
                    }
                    if r.is("threadedComment") && !f.contains(&"threaded comments") {
                        f.push("threaded comments");
                    }
                    if r.is("table") && !r.external && e.kind == SheetKind::Work {
                        read_list_object(
                            &mut pkg,
                            &r.target,
                            SheetId(i as u32),
                            &e.name,
                            &mut list_objects,
                            &mut pkg_features,
                        );
                    }
                }
            }
            rel_features.push(f);
        }
        let book = XlsxBook {
            shared,
            tables: st.sheets.iter().map(|_| OnceLock::new()).collect(),
            entries: st.sheets,
            props: st.props,
            active: st.active,
            names: st.names,
            list_objects,
            pkg_features,
            rel_features,
            charts,
            theme: theme.1,
            images,
            drawings,
            lost_charts,
            pivots,
            external: links.books,
            external_kept: Arc::new(links.kept),
            kept: OnceLock::new(),
            kept_bytes: std::sync::atomic::AtomicUsize::new(0),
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
            // A corrupt sharedStrings.xml that was parsed in the background fails the open when
            // it is already known by now (later, it shows up as a warning and as load errors).
            if let Some(e) = book.shared.sst.failure() {
                return Err(e.to_core());
            }
        }
        guard.0 = None;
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

    /// The sheet the file opens on: index into its sheets (0 when it says none, or a wrong one).
    pub fn active_sheet(&self) -> usize {
        if self.active < self.entries.len() {
            self.active
        } else {
            0
        }
    }

    /// The comments and conditional formats the writer can carry over (see
    /// [`crate::WriteBook::keep`]), one entry per sheet. Needs every sheet's XML to have been read,
    /// so this loads and waits for all sheets not loaded yet (once; the answer is cached). A sheet
    /// that failed to load keeps nothing.
    pub fn kept_parts(&self) -> Arc<KeptParts> {
        self.kept_state().parts.clone()
    }

    /// The charts of sheet `index` that a save carries over (read when the file was opened, so
    /// this never waits), in drawing order, at their places in the file.
    pub fn sheet_charts(&self, index: usize) -> Vec<crate::SheetChart> {
        self.charts.get(index).map_or_else(Vec::new, |v| {
            v.iter()
                .map(|f| crate::SheetChart {
                    model: f.model.clone(),
                    file: Some(f.clone()),
                })
                .collect()
        })
    }

    /// The pivot tables of sheet `index` that a save carries over (read when the file was
    /// opened), at their places in the file.
    pub fn sheet_pivots(&self, index: usize) -> Vec<crate::SheetPivot> {
        self.pivots.get(index).map_or_else(Vec::new, |v| {
            v.iter()
                .map(|f| crate::SheetPivot {
                    model: f.model.clone(),
                    file: Some(f.clone()),
                    layout: None,
                    carry: None,
                })
                .collect()
        })
    }

    /// Whether [`XlsxBook::kept_parts`] (and so `dropped_on_save`) answers without waiting.
    pub fn kept_ready(&self) -> bool {
        self.kept.get().is_some()
    }

    fn kept_state(&self) -> &KeptState {
        self.kept.get_or_init(|| self.collect_kept())
    }

    fn collect_kept(&self) -> KeptState {
        let mut sheets = Vec::with_capacity(self.entries.len());
        let mut cf_capped = vec![false; self.entries.len()];
        let mut extra_lost: Vec<Vec<&'static str>> = vec![Vec::new(); self.entries.len()];
        let mut pkg = Package::open(&self.shared.src).ok();
        let mut cx = KeptCx {
            budget: &self.shared.budget,
            parts: HashMap::new(),
            total: 0,
            images_total: 0,
            charged: 0,
        };
        // The persons part (authors of threaded comments), found through the workbook's rels.
        let persons = pkg.as_mut().and_then(|pkg| {
            let root = pkg.rels("").ok()?;
            let wb = root
                .iter()
                .find(|r| r.is("officeDocument") && !r.external)?
                .target
                .clone();
            let rel = pkg
                .rels(&wb)
                .ok()?
                .into_iter()
                .find(|r| r.is("person") && !r.external)?;
            let x = cx.read(pkg, &rel.target)?;
            (pkg.rels(&rel.target).ok()?.is_empty()).then_some(x)
        });
        // Charge kept parts only once every sheet is loaded, so they never compete with rows.
        let loaded: Vec<bool> = (0..self.entries.len())
            .map(|i| {
                let t = self.sheet_table(i);
                t.wait_loaded().is_ok() && t.truncated().is_none()
            })
            .collect();
        self.shared
            .sst
            .wait_finished(|| self.shared.cancel.is_cancelled());
        for (i, e) in self.entries.iter().enumerate() {
            let t = self.sheet_table(i);
            let loaded = loaded[i];
            let info = t.keep_info();
            let mut k = KeptSheet {
                charts: self.sheet_charts(i),
                pivots: self.sheet_pivots(i),
                ..KeptSheet::default()
            };
            k.layout = info.layout;
            if !cx.admit(k.layout.size() as u64) {
                k.layout.drop_rows();
                extra_lost[i].push("row heights, hidden rows, row groups and the autofilter");
            }
            if loaded && !info.cf_overflow {
                if let Some(cf) = info.cond_formats.filter(|c| !c.is_empty()) {
                    if cx.admit(cf.len() as u64) {
                        k.cond_formats = Some(cf);
                    } else {
                        cf_capped[i] = true;
                    }
                }
            }
            if let (Some(pkg), Some(part)) = (pkg.as_mut(), e.part.as_deref()) {
                k.comments = read_comments(
                    pkg,
                    &mut cx,
                    part,
                    info.legacy_rid.as_deref(),
                    persons.is_some(),
                );
            }
            if loaded {
                let (mut dv_lost, mut link_lost) = (info.dv_lost, info.link_lost);
                let dv_size: usize = info.validations.iter().map(|v| v.size()).sum();
                if !info.validations.is_empty() {
                    if cx.admit(dv_size as u64) {
                        k.validations = info.validations;
                    } else {
                        dv_lost = true;
                    }
                }
                let link_size: usize = info.links.iter().map(|l| l.size()).sum();
                if !info.links.is_empty() {
                    if cx.admit(link_size as u64) {
                        let rels = if info.link_rids.iter().any(|r| r.is_some()) {
                            match (pkg.as_mut(), e.part.as_deref()) {
                                (Some(pkg), Some(part)) => pkg.rels(part).ok(),
                                _ => None,
                            }
                        } else {
                            Some(Vec::new())
                        };
                        let rels = rels.unwrap_or_default();
                        for (mut l, rid) in info.links.into_iter().zip(info.link_rids) {
                            if let Some(rid) = rid {
                                match rels
                                    .iter()
                                    .find(|r| r.id == rid && r.is("hyperlink") && r.external)
                                {
                                    Some(r) => l.target = Some(r.raw_target.clone()),
                                    None => {
                                        link_lost = true;
                                        continue;
                                    }
                                }
                            }
                            k.hyperlinks.push(l);
                        }
                    } else {
                        link_lost = true;
                    }
                }
                let ext_size = info.ext_formats.iter().map(|f| f.size()).sum::<usize>()
                    + info.ext_validations.iter().map(|v| v.size()).sum::<usize>();
                if ext_size > 0 {
                    if cx.admit(ext_size as u64) {
                        k.ext_formats = info.ext_formats;
                        k.ext_validations = info.ext_validations;
                    } else {
                        if !info.ext_formats.is_empty() {
                            extra_lost[i].push("conditional formatting (extended rules)");
                        }
                        if !info.ext_validations.is_empty() {
                            extra_lost[i].push("data validation (extended rules)");
                        }
                    }
                }
                if k.pair_ext_rules() {
                    extra_lost[i].push("conditional formatting (extended rules)");
                }
                if dv_lost {
                    extra_lost[i].push("data validation");
                }
                if link_lost {
                    extra_lost[i].push("hyperlinks");
                }
            }
            sheets.push(k);
        }
        // Pictures and shapes last: they never take the room of the other parts.
        let mut objects_lost = vec![Vec::new(); self.entries.len()];
        let mut drawn = rustc_hash::FxHashSet::default();
        if let Some(pkg) = pkg.as_mut() {
            let mut images = HashMap::new();
            for (i, e) in self.entries.iter().enumerate() {
                let (Some(part), SheetKind::Work) = (&e.part, e.kind) else {
                    continue;
                };
                (sheets[i].drawing, objects_lost[i]) = self
                    .collect_objects(pkg, &mut cx, part, &e.name, &mut images, &mut drawn)
                    .unwrap_or_default();
            }
            // Files store an image once: one that is also a header's, a background's or on a
            // chart sheet is lost there.
            for e in &self.entries {
                let Some(part) = &e.part else { continue };
                for r in pkg.rels(part).unwrap_or_default() {
                    let holder =
                        r.is("vmlDrawing") || (r.is("drawing") && e.kind != SheetKind::Work);
                    let shown = match r.external {
                        true => continue,
                        false if holder => pkg.rels(&r.target).unwrap_or_default(),
                        false => vec![r],
                    };
                    for i in shown.iter().filter(|i| i.is("image") && !i.external) {
                        if let Some(n) = pkg.listed_name(&i.target) {
                            drawn.remove(&n);
                        }
                    }
                }
            }
        }
        self.kept_bytes
            .fetch_add(cx.charged, std::sync::atomic::Ordering::AcqRel);
        // The `<dxf>` styles are kept for the conditional formats, tables and pivot tables that
        // use them.
        let uses_dxfs = sheets.iter().any(KeptSheet::uses_dxfs)
            || self.list_objects.iter().any(ListObject::uses_dxfs);
        let dxfs = if uses_dxfs {
            Arc::new(self.shared.styles.dxfs.clone())
        } else {
            Arc::default()
        };
        let dxf_lossy = self.shared.styles.dxf_lossy && uses_dxfs;
        KeptState {
            parts: Arc::new(KeptParts {
                sheets,
                dxfs,
                external_links: self.external_kept.clone(),
                persons,
            }),
            dxf_lossy,
            cf_capped,
            extra_lost,
            objects_lost,
            drawn,
        }
    }

    /// The pictures and shapes of the worksheet `part` (named `name`), and what of them is not
    /// kept. `None` without a readable drawing.
    fn collect_objects(
        &self,
        pkg: &mut Package,
        cx: &mut KeptCx<'_>,
        part: &str,
        name: &str,
        images: &mut HashMap<String, Option<Arc<KeptMedia>>>,
        drawn: &mut rustc_hash::FxHashSet<String>,
    ) -> Option<(Option<crate::KeptDrawing>, Vec<String>)> {
        let sheet_rels = pkg.rels(part).ok()?;
        let d = sheet_rels.iter().find(|r| r.is("drawing") && !r.external)?;
        let mut cap = crate::chart::ReadCap {
            left: MAX_KEPT_TOTAL,
        };
        let xml = crate::chart::read_part(pkg, &d.target, &mut cap)?;
        let rels = pkg.rels(&d.target).unwrap_or_default();
        let cx = std::cell::RefCell::new(cx);
        let found = crate::shapes::read_objects(
            pkg,
            &xml,
            &rels,
            self.theme.as_ref(),
            &mut |pkg, p| {
                images
                    .entry(p.to_string())
                    .or_insert_with(|| read_image(pkg, &mut cx.borrow_mut(), p))
                    .clone()
            },
            &mut |n| cx.borrow_mut().admit_image(n as u64),
        )?;
        drawn.extend(pkg.listed_name(&d.target));
        for r in rels.iter().filter(|r| !r.external) {
            drawn.extend(pkg.listed_name(&r.target));
        }
        let lost = [
            (found.lost_pictures, "picture", "pictures"),
            (found.lost_shapes, "drawing shape", "drawing shapes"),
        ];
        let lost = lost
            .iter()
            .filter(|l| l.0 > 0)
            .map(|&(n, one, many)| format!("{} on {name}", plural(n, one, many)))
            .collect();
        Some((found.kept, lost))
    }

    /// Loads every sheet (one at a time, so at most one extra loader thread runs) and waits for
    /// all of them; returns the first load error.
    pub fn wait_all(&self) -> Result<()> {
        for i in 0..self.entries.len() {
            self.sheet_table(i).wait_loaded()?;
        }
        // A sheet that uses no shared strings can finish before the strings parser does.
        self.shared
            .sst
            .wait_finished(|| self.shared.cancel.is_cancelled());
        Ok(())
    }

    /// Approximate heap bytes held by the workbook: the string pool and shared-string table plus
    /// every sheet started so far.
    pub fn memory_bytes(&self) -> usize {
        self.shared.pool.read().bytes()
            + self.shared.sst.bytes()
            + self.kept_bytes.load(std::sync::atomic::Ordering::Acquire)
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
        // Once the budget is exhausted the strings parser stops at its next block (it interns
        // nothing more), so this wait is short: it makes the budget warning appear together
        // with the sheet stops it explains.
        if self.shared.budget.is_exhausted() {
            self.shared
                .sst
                .wait_finished(|| self.shared.cancel.is_cancelled());
        }
        let mut w = self.shared.sst_warnings();
        w.extend(self.shared.warnings.lock().iter().cloned());
        w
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

/// Reads the table part `part` of sheet `sheet` into `out`; a table that cannot be kept (or
/// read) is described in `dropped` instead. Never fails the open.
fn read_list_object(
    pkg: &mut Package,
    part: &str,
    sheet: SheetId,
    sheet_name: &str,
    out: &mut Vec<ListObject>,
    dropped: &mut Vec<String>,
) {
    let read = match pkg.open_part(part, None) {
        Ok(Some((r, _))) => crate::tables::read_table(r, sheet),
        Ok(None) => return,
        Err(e) => Err(e),
    };
    match read {
        Ok(crate::tables::ReadTable::Table { table, lost }) => {
            for l in lost {
                dropped.push(format!("{l} of table '{}' on {sheet_name}", table.name));
            }
            out.push(*table);
        }
        Ok(crate::tables::ReadTable::Dropped(what)) => {
            dropped.push(format!("{what} on {sheet_name}"))
        }
        Err(e) => dropped.push(format!(
            "an Excel table on {sheet_name} (could not be read: {e})"
        )),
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
            very_hidden: e.very_hidden,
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
                very_hidden: e.very_hidden,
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

    fn tables(&self) -> Vec<ListObject> {
        self.list_objects.clone()
    }

    fn external_books(&self) -> Vec<vg_core::ExternalBook> {
        self.external.clone()
    }

    /// Package-level features plus per-sheet ones. Sheet-level detection needs the sheet XML, so
    /// this loads (and waits for) every sheet not loaded yet; saving reads all sheets anyway.
    fn dropped_on_save(&self) -> Vec<String> {
        let mut v = self.pkg_features.clone();
        // Images and drawings of something other than a worksheet's drawing (a chart sheet, a
        // header, a sheet's background).
        let drawn = &self.kept_state().drawn;
        let left = |parts: &[String]| parts.iter().filter(|p| !drawn.contains(*p)).count();
        let (images, drawings) = (left(&self.images), left(&self.drawings));
        if images > 0 {
            v.push(plural(images, "image", "images"));
        }
        if drawings > 0 && self.lost_charts == 0 && images == 0 {
            v.push(plural(drawings, "drawing (shapes)", "drawings (shapes)"));
        }
        // Not waited for here: this runs on the UI thread once every sheet is loaded, and
        // every worksheet loader ends only after the strings parser did.
        // Formatted runs are written back for cells that were not edited; what is lost is what
        // was too large or too many to keep (see `crate::rich`). Inline strings count too, so
        // this does not depend on a sharedStrings part.
        let lost = self.shared.sst.rich.dropped();
        if lost > 0 {
            v.push(format!(
                "rich text formatting in {} (too large or too many to keep; saved as plain text)",
                plural(lost, "cell", "cells")
            ));
        }
        if self.shared.sst.summary().is_some() {
        } else if let Some(e) = self
            .shared
            .sst
            .failure()
            .filter(|e| !matches!(e, LoadErr::Cancelled))
        {
            v.push(format!(
                "shared strings (could not be read: {})",
                e.to_core()
            ));
        }
        if self.kept_state().dxf_lossy {
            v.push(
                "conditional formatting and table column styles (unreadable or too large)"
                    .to_string(),
            );
        }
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
            let state = self.kept_state();
            let kept = &state.parts;
            let mut feats = self.rel_features[i].clone();
            if state.cf_capped[i] {
                feats.push("conditional formatting");
            }
            for f in &state.extra_lost[i] {
                if !feats.contains(f) {
                    feats.push(f);
                }
            }
            // Carried over by the writer (see `kept_parts`).
            feats.retain(|f| *f != "comments" || !kept.has_comments(i));
            let threaded = kept.sheets[i]
                .comments
                .as_ref()
                .is_some_and(|c| c.threaded.is_some());
            feats.retain(|f| *f != "threaded comments" || !threaded);
            for f in t.features() {
                if !feats.contains(&f) {
                    feats.push(f);
                }
            }
            for f in feats {
                v.push(format!("{f} on {}", e.name));
            }
            v.extend(state.objects_lost[i].iter().cloned());
        }
        v
    }
}
