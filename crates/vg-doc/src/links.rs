//! Edit Links: the workbooks the formulas of an opened XLSX link to (`[1]Sheet1!A1`).
//!
//! Formulas calculate from the values the file cached for each link. This module lets the
//! user list the links ([`Document::external_links`]), refresh the cached values from the
//! linked file ([`Document::plan_link_update`] -> [`LinkUpdatePlan::run`] ->
//! [`Document::apply_link_update`]), re-point a link ([`Document::change_link_source`]) and
//! turn the formulas that read a link into their current values
//! ([`Document::break_link`], one undo step; updating and re-pointing are not undoable).
//!
//! Nothing here runs by itself: opening a workbook never reads a linked file (the app at most
//! tells the user the workbook has links, [`Document::links_notice`]). A linked file is only
//! ever read, never written: through the ordinary loaders, only if it is a regular file, with
//! a memory cap ([`LINK_MEMORY_BUDGET`]), a time limit, a cap on the cells visited and kept
//! ([`MAX_LINK_CELLS`]) and a [`Cancel`]. Relative targets are resolved against the workbook's
//! own directory. A network target (`\\host\share`, `file://host/...`) is never touched
//! until the user confirms ([`Document::plan_link_update_confirmed`]): looking at it could
//! send credentials to that host.
//!
//! A link that was updated or re-pointed is written again on save; the others are written
//! back byte for byte.
use crate::backend::Backend;
use crate::overlay::CellEdit;
use crate::shared::{DocShared, Sheet};
use crate::undo::{Change, Command, WHOLE_SHEET};
use crate::{DocError, Document, MAX_CELL_OP};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellRange, CellRef, ExternalBook, ExternalName, ExternalSheet, NoopNotifier, SheetId,
    TableSource, Value,
};
use vg_formula::{ArrayMode, ExtBook, ExtRef, ExtTarget, RefKind};

/// Memory a linked XLSX may hold while it is read.
pub const LINK_MEMORY_BUDGET: usize = 256 << 20;
/// Cells kept in the cache of one link after an update.
pub const MAX_LINK_CELLS: usize = 4_000_000;
/// Cells of the linked file looked at (kept or not) by one update.
const MAX_VISITED: u64 = 64_000_000;
/// Longest an update takes before it stops with what it has.
const LINK_TIMEOUT: Duration = Duration::from_secs(120);

/// Whether the file a link points at can be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkStatus {
    /// The target resolves to a file that exists.
    Found,
    /// The target resolves to a path that does not exist (or is not a regular file).
    NotFound,
    /// A network location (`\\host\share`, `file://host/...`): not looked at, since that
    /// alone contacts the host. Updating needs the user's confirmation.
    Network,
    /// The target is not a local file (a URL, an unusable path): it is never opened.
    Unsupported,
}

/// One entry of the Edit Links list.
#[derive(Clone, Debug)]
pub struct LinkInfo {
    /// The `n` of `[n]` in formulas (1-based).
    pub index: usize,
    /// The target as stored in the file.
    pub target: String,
    /// The linked file's name for display.
    pub file: String,
    /// The local path the target resolves to (what an update would read).
    pub path: Option<PathBuf>,
    pub status: LinkStatus,
    /// Always None here: counting the formulas that read a link parses them all, so it is
    /// a separate, background step ([`Document::link_formula_counter`]).
    pub formulas: Option<usize>,
    /// Updated or re-pointed since the file was read (it is written again on save).
    pub changed: bool,
}

/// What an update changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkUpdateReport {
    /// Cells in the refreshed cache.
    pub cells: usize,
    /// Sheets the formulas use that the linked file does not have (their old cache is kept).
    pub missing_sheets: Vec<String>,
    /// Defined names the formulas use that the linked file does not have (dropped from the
    /// cache: they read `#REF!`, as in Excel).
    pub missing_names: Vec<String>,
    /// The cache was cut short: a cap or the time limit was hit, or the linked file stopped
    /// loading early.
    pub truncated: bool,
}

/// A request to read the cells of one link from its file; runs without the document, so it can
/// be sent to a worker thread.
pub struct LinkUpdatePlan {
    index: usize,
    path: PathBuf,
    base: ExternalBook,
    shared: Arc<DocShared>,
    /// The workbook's formulas had been read when the plan was made.
    ready: bool,
    backend: Arc<dyn Backend>,
}

enum Want {
    Cells { sheet: String, kind: RefKind },
    Name { sheet: Option<String>, name: String },
}

/// The refreshed cache of a link ([`LinkUpdatePlan::run`]).
pub struct LinkRefresh {
    index: usize,
    path: PathBuf,
    book: ExternalBook,
    report: LinkUpdateReport,
}

impl LinkRefresh {
    /// What the update found.
    pub fn report(&self) -> &LinkUpdateReport {
        &self.report
    }
}

/// Counts, per link, the formulas that read it; runs off the UI thread.
pub struct LinkCounter {
    shared: Arc<DocShared>,
    links: usize,
}

impl LinkCounter {
    /// How many formulas read each link (index = link number - 1).
    pub fn run(&self) -> Vec<usize> {
        let mut counts = vec![0usize; self.links];
        for f in collect_external_formulas(&self.shared) {
            let mut seen: FxHashSet<u32> = FxHashSet::default();
            for r in &f.refs {
                if let ExtBook::Index(n) = r.book {
                    if seen.insert(n) {
                        if let Some(c) = (n as usize).checked_sub(1).and_then(|i| counts.get_mut(i))
                        {
                            *c += 1;
                        }
                    }
                }
            }
        }
        counts
    }
}

/// Control characters and the direction-changing characters that make a path read as
/// something else.
fn has_spoofing_chars(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                | '\u{200E}' | '\u{200F}' | '\u{061C}')
    })
}

fn looks_like_windows_path(t: &str) -> bool {
    let b = t.as_bytes();
    (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':') || t.starts_with("\\\\")
}

/// Whether a RESOLVED path is a network location: two leading separators of either kind
/// (`\\host\share`, `//host/share`, `\/host`, `/\host`, `\\?\UNC\host`, `\\.\device`).
/// Windows reads all of those as UNC paths and would authenticate to the host when it looks
/// at the file. (On other systems `//x` is an ordinary path, treated as a network one all the
/// same: it is never looked at without the user's say-so.)
pub fn is_network_path(p: &Path) -> bool {
    let s = p.as_os_str().to_string_lossy();
    let mut c = s.chars();
    matches!((c.next(), c.next()), (Some('/' | '\\'), Some('/' | '\\')))
}

/// Whether the target names a network location, judged by what it resolves to (so every
/// spelling that ends up as a UNC path counts: `\\host\share`, `file://host/share`,
/// `file:///\\host\s`, `file:////host/s`, `\/host/s`, ...). False for a target that does not
/// resolve.
pub fn is_network_target(target: &str) -> bool {
    resolve_link_path(target, Some(Path::new("/base"))).is_some_and(|p| is_network_path(&p))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && b[i + 1].is_ascii_hexdigit()
            && b[i + 2].is_ascii_hexdigit()
        {
            let h = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(h, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolves a link target to a local path: `file:///` URIs are decoded, a relative target is
/// joined to `base` (the workbook's directory). None for URLs and for text with control or
/// direction-changing characters (also those that percent-decoding produces).
pub fn resolve_link_path(target: &str, base: Option<&Path>) -> Option<PathBuf> {
    if target.is_empty() || has_spoofing_chars(target) {
        return None;
    }
    let mut t = target.to_string();
    if let Some(r) = t.strip_prefix("file://") {
        // `file:///C:\x` (Windows: no leading '/'), `file:///home/x` (the path) or
        // `file://host/share/x` (a network location).
        let (host, rest) = if r.starts_with('/') {
            ("", r)
        } else {
            match r.find('/') {
                Some(i) => (&r[..i], &r[i..]),
                None => (r, ""),
            }
        };
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            let rest = percent_decode(rest);
            if has_spoofing_chars(host) || has_spoofing_chars(&rest) {
                return None;
            }
            return Some(PathBuf::from(format!("//{host}{rest}")));
        }
        let r = match rest.strip_prefix('/') {
            Some(d) if looks_like_windows_path(d) => d,
            _ => rest,
        };
        t = percent_decode(r);
    } else if t.contains("://") {
        return None;
    }
    if has_spoofing_chars(&t) {
        return None;
    }
    if cfg!(not(windows)) && !looks_like_windows_path(&t) {
        t = t.replace('\\', "/");
    }
    let p = PathBuf::from(&t);
    if p.is_absolute() || is_network_path(&p) {
        Some(p)
    } else {
        Some(base?.join(p))
    }
}

fn status_of(path: &Option<PathBuf>) -> LinkStatus {
    match path {
        Some(p) if is_network_path(p) => LinkStatus::Network,
        None => LinkStatus::Unsupported,
        Some(p) if std::fs::metadata(p).is_ok_and(|m| m.is_file()) => LinkStatus::Found,
        Some(_) => LinkStatus::NotFound,
    }
}

/// The text a re-pointed link stores as its target.
fn target_of(path: &Path) -> String {
    let p = path.display().to_string();
    if p.starts_with('/') {
        format!("file://{p}")
    } else {
        format!("file:///{p}")
    }
}

/// Opens `path` without blocking (a FIFO or a device would otherwise hang the open) and says
/// whether it is a regular file.
fn is_regular_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const O_NONBLOCK: i32 = 0x4;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(path)
            .and_then(|f| f.metadata())
            .is_ok_and(|m| m.is_file())
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path).is_ok_and(|m| m.is_file())
    }
}

/// A formula that reads a link.
struct ExtFormula {
    sheet: SheetId,
    at: CellRef,
    refs: Vec<ExtRef>,
    /// The range an array or spill formula fills (more than one cell).
    extent: Option<CellRange>,
}

/// A formula text that may read a link (it holds a `[`): its sheet, cell, text and the range an
/// array or spill formula fills.
type FormulaText = (SheetId, CellRef, String, Option<CellRange>);

/// The texts of the workbook's formulas that hold a `[`. Takes the engine lock only to copy
/// them out. `sheets`: those looked at.
fn bracket_formulas(shared: &DocShared, sheets: &[Arc<Sheet>]) -> Vec<FormulaText> {
    let mut texts = Vec::new();
    if let Ok(calc) = shared.calc.lock() {
        for sh in sheets {
            for at in calc.f.formulas_in(sh.id, WHOLE_SHEET) {
                let Some(text) = calc.f.formula_text(sh.id, at) else {
                    continue;
                };
                if !text.contains('[') {
                    continue;
                }
                let extent = calc
                    .f
                    .spill_range(sh.id, at)
                    .or_else(|| match calc.f.array_mode(sh.id, at) {
                        Some(ArrayMode::Fixed(r)) => Some(r),
                        _ => None,
                    })
                    .filter(|r| r.rows() * u64::from(r.cols()) > 1);
                texts.push((sh.id, at, text, extent));
            }
        }
    }
    texts
}

/// Every formula of the workbook with an external reference. The parsing happens off the
/// engine lock.
fn collect_external_formulas(shared: &DocShared) -> Vec<ExtFormula> {
    let names = shared.names.read().map(|n| n.clone()).unwrap_or_default();
    let mut out = Vec::new();
    for (sheet, at, text, extent) in bracket_formulas(shared, &shared.live_sheets()) {
        let ctx = vg_formula::ParseCtx {
            sheet,
            sheet_names: names.clone(),
        };
        let Ok(e) = vg_formula::parse(&text, &ctx) else {
            continue;
        };
        let refs: Vec<ExtRef> = vg_formula::external_refs(&e).into_iter().cloned().collect();
        if !refs.is_empty() {
            out.push(ExtFormula {
                sheet,
                at,
                refs,
                extent,
            });
        }
    }
    out
}

/// The `n` of every `[n]` in `text`, found without parsing (for text that does not parse).
fn bracketed_numbers(text: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'[' {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && b.get(j) == Some(&b']') {
                if let Ok(n) = text[i + 1..j].parse() {
                    out.push(n);
                }
            }
        }
        i += 1;
    }
    out
}

/// Which links something still reads.
#[derive(Default)]
struct LinkUse {
    /// Links a formula or defined name reads.
    used: FxHashSet<u32>,
    /// Links up to this number are never dropped: text that cannot be rewritten (a formula
    /// that does not parse, a validation or conditional format kept as the file had it) names
    /// a link, and dropping an earlier one would renumber it.
    pinned: u32,
}

impl LinkUse {
    fn pin_text(&mut self, text: &str) {
        for n in bracketed_numbers(text) {
            self.pinned = self.pinned.max(n);
        }
    }

    fn is_used(&self, n: u32) -> bool {
        n <= self.pinned || self.used.contains(&n)
    }
}

/// What reads the links: the formulas, the defined names, and the parts kept from the file.
/// The formulas must have been read from the source (`Document::source_formulas_ready`); those
/// of the sheets `from` count.
fn link_use(
    shared: &DocShared,
    from: &[Arc<Sheet>],
    defined: &[vg_core::DefinedName],
    kept: Option<&vg_xlsx::KeptParts>,
) -> LinkUse {
    let sheets = shared.names.read().map(|n| n.clone()).unwrap_or_default();
    let mut u = LinkUse::default();
    let scan = |u: &mut LinkUse, sheet: SheetId, text: &str| {
        let ctx = vg_formula::ParseCtx {
            sheet,
            sheet_names: sheets.clone(),
        };
        match vg_formula::parse(text.trim_start_matches('='), &ctx) {
            Ok(e) => {
                for r in vg_formula::external_refs(&e) {
                    match r.book {
                        ExtBook::Index(n) => {
                            u.used.insert(n);
                        }
                        // Typed by file name: resolved to a link when stored.
                        ExtBook::File { .. } => {}
                    }
                }
            }
            Err(_) => u.pin_text(text),
        }
    };
    for (sheet, _, text, _) in bracket_formulas(shared, from) {
        scan(&mut u, sheet, &text);
    }
    // Filled-down columns keep one formula per block, not one per cell.
    for sh in from {
        let anchors: Vec<String> = sh
            .state
            .read()
            .map(|st| st.blocks.iter().map(|b| b.anchor.clone()).collect())
            .unwrap_or_default();
        for a in anchors.iter().filter(|a| a.contains('[')) {
            scan(&mut u, sh.id, a);
        }
    }
    // Formulas the engine does not take (text it cannot read) stay in the source as written:
    // they cannot be renumbered, so the links they name are pinned.
    let cancel = Cancel::new();
    for sh in from {
        let ctx = vg_formula::ParseCtx {
            sheet: sh.id,
            sheet_names: sheets.clone(),
        };
        let _ = sh
            .data()
            .src
            .for_each_formula(&cancel, &mut |_, _, text: &str| {
                if text.contains('[') && vg_formula::parse(text, &ctx).is_err() {
                    u.pin_text(text);
                }
            });
    }
    for d in defined {
        if d.refers_to.contains('[') {
            scan(&mut u, d.scope.unwrap_or(SheetId(0)), &d.refers_to);
        }
    }
    if let Some(k) = kept {
        for s in &k.sheets {
            if let Some(c) = &s.cond_formats {
                u.pin_text(&String::from_utf8_lossy(c));
            }
            for v in s.validations.iter().chain(&s.ext_validations) {
                u.pin_text(&String::from_utf8_lossy(&v.body));
            }
            for f in &s.ext_formats {
                for t in f.formulas() {
                    u.pin_text(t);
                }
            }
        }
    }
    u
}

/// A link whose slot was emptied by [`Document::remove_unused_links`]: nothing is left of it
/// but its place in the numbering, until the file is saved.
fn is_removed(b: &ExternalBook) -> bool {
    b.target.is_empty()
}

/// The first link number in formula `text` that names a link removed from this session.
pub(crate) fn removed_link_in(text: &str, books: &[ExternalBook]) -> Option<u32> {
    if !books.iter().any(is_removed) {
        return None;
    }
    bracketed_numbers(text).into_iter().find(|n| {
        books
            .get((*n as usize).wrapping_sub(1))
            .is_some_and(is_removed)
    })
}

/// Links dropped from a saved file: the new number of each link (0-based position = old
/// number - 1), 0 for a dropped one.
pub(crate) struct LinkPrune {
    new_index: Vec<u32>,
}

impl LinkPrune {
    /// Whether link `i` (0-based) stays in the file.
    pub(crate) fn keeps(&self, i: usize) -> bool {
        self.new_index.get(i).is_some_and(|n| *n != 0)
    }

    /// The formula text with its links renumbered.
    pub(crate) fn renumber(&self, text: &str) -> String {
        vg_formula::renumber_external_links(text, &|n| match self
            .new_index
            .get((n as usize).wrapping_sub(1))
        {
            Some(0) | None => None,
            Some(m) => Some(*m),
        })
    }
}

/// The links a save leaves out: those emptied by removal and, once the workbook's formulas
/// have been read (`formulas_ready`), those nothing reads. None when every link stays.
pub(crate) fn plan_prune(
    shared: &DocShared,
    formulas_ready: bool,
    defined: &[vg_core::DefinedName],
    kept: Option<&vg_xlsx::KeptParts>,
) -> Option<Arc<LinkPrune>> {
    let books = shared.externals();
    if books.is_empty() {
        return None;
    }
    let u = formulas_ready.then(|| link_use(shared, &shared.live_sheets(), defined, kept));
    let mut next = 0u32;
    let mut any = false;
    let new_index: Vec<u32> = books
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let n = i as u32 + 1;
            let drop = match &u {
                Some(u) => !u.is_used(n),
                // Not read yet: only what was removed on purpose goes.
                None => is_removed(b),
            };
            if drop {
                any = true;
                0
            } else {
                next += 1;
                next
            }
        })
        .collect();
    any.then(|| Arc::new(LinkPrune { new_index }))
}

impl Document {
    fn link_base_dir(&self) -> Option<PathBuf> {
        self.path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    }

    /// The workbook's links, for the Edit Links dialog. Cheap: it neither reads the linked
    /// files (a network target is not even looked at) nor parses formulas.
    pub fn external_links(&self) -> Vec<LinkInfo> {
        let books = self.shared.externals();
        let dirty = self
            .shared
            .link_dirty
            .read()
            .map(|d| d.clone())
            .unwrap_or_default();
        let base = self.link_base_dir();
        books
            .iter()
            .enumerate()
            .filter(|(_, b)| !is_removed(b))
            .map(|(i, b)| {
                let path = resolve_link_path(&b.target, base.as_deref());
                LinkInfo {
                    index: i + 1,
                    target: b.target.clone(),
                    file: if b.file_name().is_empty() {
                        format!("link {}", i + 1)
                    } else {
                        b.file_name().to_string()
                    },
                    status: status_of(&path),
                    path,
                    formulas: None,
                    changed: dirty.get(i).copied().unwrap_or(false),
                }
            })
            .collect()
    }

    /// Counts the formulas reading each link, to be run on a worker thread. None without
    /// links or before the workbook's formulas have been read.
    pub fn link_formula_counter(&self) -> Option<LinkCounter> {
        let links = self.shared.externals().len();
        (links > 0 && self.source_formulas_ready()).then(|| LinkCounter {
            shared: self.shared.clone(),
            links,
        })
    }

    /// A non-blocking notice for after opening a workbook that has links ("Excel would ask
    /// whether to update them"): the app shows it once. None without links. Values are never
    /// updated automatically.
    pub fn links_notice(&self) -> Option<String> {
        let n = self
            .shared
            .externals()
            .iter()
            .filter(|b| !is_removed(b))
            .count();
        (n > 0).then(|| {
            format!(
                "This workbook has links to {n} other {}. Values are from the last update; \
                 use Data > Edit Links to update them.",
                if n == 1 { "workbook" } else { "workbooks" }
            )
        })
    }

    fn link_book(&self, index: usize) -> Result<ExternalBook, DocError> {
        self.shared
            .externals()
            .get(index.wrapping_sub(1))
            .cloned()
            .ok_or_else(|| DocError::Unsupported(format!("this workbook has no link {index}")))
    }

    /// Prepares reading the cells of link `index` from its file. Fails when the file is not a
    /// local, existing, regular file, and for a network location (see
    /// [`Document::plan_link_update_confirmed`]).
    pub fn plan_link_update(&self, index: usize) -> Result<LinkUpdatePlan, DocError> {
        self.plan_link(index, false)
    }

    /// [`Document::plan_link_update`] for a network location the user agreed to contact.
    pub fn plan_link_update_confirmed(&self, index: usize) -> Result<LinkUpdatePlan, DocError> {
        self.plan_link(index, true)
    }

    fn plan_link(&self, index: usize, allow_network: bool) -> Result<LinkUpdatePlan, DocError> {
        let base = self.link_book(index)?;
        let network = is_network_target(&base.target);
        if network && !allow_network {
            return Err(DocError::Unsupported(format!(
                "'{}' is a network location; reading it needs your confirmation",
                base.target
            )));
        }
        let path =
            resolve_link_path(&base.target, self.link_base_dir().as_deref()).ok_or_else(|| {
                DocError::Unsupported(format!("'{}' is not a local file", base.target))
            })?;
        if !network && !is_regular_file(&path) {
            return Err(DocError::Core(vg_core::CoreError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{} is not a file that can be read", path.display()),
            ))));
        }
        if !self.source_formulas_ready() {
            return Err(DocError::Unsupported(
                "the workbook's formulas are still being read; try again in a moment".into(),
            ));
        }
        Ok(LinkUpdatePlan {
            index,
            path,
            base,
            shared: self.shared.clone(),
            ready: true,
            backend: self.shared.backend.clone(),
        })
    }

    /// Stores the refreshed cache: formulas reading the link recalculate. The link is written
    /// again on save. Not undoable.
    pub fn apply_link_update(
        &mut self,
        refresh: LinkRefresh,
    ) -> Result<LinkUpdateReport, DocError> {
        let mut books = (*self.shared.externals()).clone();
        let slot = books
            .get_mut(refresh.index.wrapping_sub(1))
            .ok_or_else(|| DocError::Unsupported("the link no longer exists".into()))?;
        let still = resolve_link_path(&slot.target, self.link_base_dir().as_deref());
        if still.as_deref() != Some(refresh.path.as_path()) {
            return Err(DocError::Unsupported(
                "the link was re-pointed while it was being updated".into(),
            ));
        }
        *slot = refresh.book;
        self.set_links(books, Some(refresh.index));
        Ok(refresh.report)
    }

    /// [`Document::plan_link_update`], [`LinkUpdatePlan::run`] and
    /// [`Document::apply_link_update`] in one call (blocks while the file loads).
    pub fn update_link_values(&mut self, index: usize) -> Result<LinkUpdateReport, DocError> {
        let plan = self.plan_link_update(index)?;
        let refresh = plan.run(&Cancel::new())?;
        self.apply_link_update(refresh)
    }

    /// Re-points link `index` at another file. The cached values stay until the link is
    /// updated. Never touches either file. Not undoable.
    pub fn change_link_source(&mut self, index: usize, path: &Path) -> Result<(), DocError> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let target = target_of(path);
        if name.is_empty() || has_spoofing_chars(&target) {
            return Err(DocError::Unsupported(
                "that is not a usable file name".into(),
            ));
        }
        let mut books = (*self.shared.externals()).clone();
        let slot = books
            .get_mut(index.wrapping_sub(1))
            .ok_or_else(|| DocError::Unsupported(format!("this workbook has no link {index}")))?;
        slot.target = target;
        self.set_links(books, Some(index));
        Ok(())
    }

    fn set_links(&mut self, books: Vec<ExternalBook>, changed: Option<usize>) {
        if let Ok(mut d) = self.shared.link_dirty.write() {
            d.resize(books.len(), false);
            if let Some(i) = changed.and_then(|i| i.checked_sub(1)) {
                if let Some(x) = d.get_mut(i) {
                    *x = true;
                }
            }
        }
        if let Ok(mut calc) = self.shared.calc.lock() {
            calc.f.set_externals(&books);
        }
        if let Ok(mut e) = self.shared.externals.write() {
            *e = Arc::new(books);
        }
        self.recalc.kick();
        for sh in self.shared.sheet_list() {
            self.shared.invalidate(sh.id);
        }
    }

    /// The links no formula, defined name or kept validation/conditional format reads any more
    /// (numbers as formulas write them, `[n]`), for the Edit Links dialog's "Remove unused
    /// links". Fails before the workbook's formulas have been read.
    pub fn unused_links(&self) -> Result<Vec<usize>, DocError> {
        if !self.source_formulas_ready() {
            return Err(DocError::Unsupported(
                "the workbook's formulas are still being read; try again in a moment".into(),
            ));
        }
        let kept = self.xlsx.as_ref().map(|b| b.kept_parts());
        // Deleted sheets too: undo may bring them back, but not a link.
        let all = self.shared.sheet_list();
        let u = link_use(&self.shared, &all, &self.names, kept.as_deref());
        Ok(self
            .shared
            .externals()
            .iter()
            .enumerate()
            .filter(|(i, b)| !is_removed(b) && !u.is_used(*i as u32 + 1))
            .map(|(i, _)| i + 1)
            .collect())
    }

    /// Drops the links [`Document::unused_links`] lists: they leave the Edit Links list and
    /// the saved file's link parts (the rest are renumbered there, in formulas and defined
    /// names, so no `[n]` ever points at another workbook). A save also drops the links nothing
    /// reads, so this only makes it show now. Returns how many were removed. Not undoable.
    pub fn remove_unused_links(&mut self) -> Result<usize, DocError> {
        let unused = self.unused_links()?;
        if unused.is_empty() {
            return Ok(0);
        }
        let mut books = (*self.shared.externals()).clone();
        for i in &unused {
            if let Some(b) = books.get_mut(i - 1) {
                // Keeps its place: formulas of the session still number the others as before.
                *b = ExternalBook::default();
            }
        }
        self.set_links(books, None);
        Ok(unused.len())
    }

    /// Replaces every formula that reads link `index` with its current value, as one undo
    /// step: an array or spilling formula leaves all the values it had. Returns how many
    /// formulas were replaced. The link stays in the list until a save finds nothing reading it
    /// (it is then left out of the file).
    pub fn break_link(&mut self, index: usize) -> Result<usize, DocError> {
        self.link_book(index)?;
        if !self.source_formulas_ready() {
            return Err(DocError::Unsupported(
                "the workbook's formulas are still being read; try again in a moment".into(),
            ));
        }
        let mut per_sheet: FxHashMap<SheetId, Vec<CellRef>> = FxHashMap::default();
        let (mut formulas, mut cells) = (0u64, 0u64);
        for f in collect_external_formulas(&self.shared) {
            if !f
                .refs
                .iter()
                .any(|r| r.book == ExtBook::Index(index as u32))
            {
                continue;
            }
            formulas += 1;
            let list = per_sheet.entry(f.sheet).or_default();
            match f.extent {
                Some(r) => {
                    cells += r.rows() * u64::from(r.cols());
                    if cells > MAX_CELL_OP {
                        break;
                    }
                    for row in r.r0..=r.r1 {
                        for col in r.c0..=r.c1 {
                            list.push(CellRef { row, col });
                        }
                    }
                }
                None => {
                    cells += 1;
                    list.push(f.at);
                }
            }
        }
        if cells > MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "this link's formulas fill more than {MAX_CELL_OP} cells"
            )));
        }
        let mut cmds = Vec::new();
        let mut sheets: Vec<_> = per_sheet.into_iter().collect();
        sheets.sort_by_key(|(s, _)| s.0);
        for (sheet, mut list) in sheets {
            list.sort_by_key(|c| (c.row, c.col));
            list.dedup();
            let data = self.sheet(sheet)?.data();
            // A spill reaches rows that exist without being appended: writing there appends.
            let mut appended = data.overlay.appended;
            for c in &list {
                appended = appended.max(self.appended_for(&data, c.row)?);
            }
            let changes = list
                .iter()
                .map(|c| {
                    let key = (c.row, c.col);
                    Change {
                        key,
                        old: data.edit(c.row, c.col).cloned(),
                        new: Some(edit_of(data.value(c.row, c.col))),
                        old_fmt: data.overlay.fmt.get(&key).cloned(),
                        new_fmt: data.overlay.fmt.get(&key).cloned(),
                    }
                })
                .collect();
            cmds.push(Command::Cells {
                sheet,
                changes,
                appended: (data.overlay.appended, appended),
            });
        }
        if cmds.is_empty() {
            return Ok(0);
        }
        let cmd = if cmds.len() == 1 {
            cmds.remove(0)
        } else {
            Command::Group(cmds)
        };
        self.apply(&cmd, true);
        self.record(cmd);
        Ok(formulas as usize)
    }
}

/// The constant that stands for a computed value.
fn edit_of(v: Value) -> CellEdit {
    let input: Arc<str> = match &v {
        Value::Empty | Value::Array(_) => "".into(),
        Value::Number(n) => format!("{n}").into(),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Value::Text(t) => t.clone(),
        Value::Error(e) => e.as_str().into(),
    };
    let v = if matches!(v, Value::Array(_)) {
        Value::Empty
    } else {
        v
    };
    CellEdit {
        input,
        value: v,
        formula: false,
        array: None,
    }
}

/// What a save needs of the links: the kept parts with the changed links re-serialised.
pub(crate) fn kept_with_links(
    shared: &DocShared,
    kept: Option<vg_xlsx::KeptParts>,
    format: &crate::SaveFormat,
    xlsx: Option<&vg_xlsx::XlsxBook>,
    prune: Option<&LinkPrune>,
) -> Option<vg_xlsx::KeptParts> {
    let (crate::SaveFormat::Xlsx, Some(book)) = (format, xlsx) else {
        return kept;
    };
    // The links belong to the workbook, not to a sheet's rows: every XLSX save keeps them
    // (formulas keep their `[n]`), also an export of a view.
    let mut k = kept.unwrap_or_else(|| vg_xlsx::KeptParts {
        external_links: book.kept_parts().external_links.clone(),
        ..vg_xlsx::KeptParts::default()
    });
    let dirty = shared
        .link_dirty
        .read()
        .map(|d| d.clone())
        .unwrap_or_default();
    if dirty.iter().any(|d| *d) {
        let books = shared.externals();
        let mut links = (*k.external_links).clone();
        for (i, d) in dirty.iter().enumerate() {
            if let (true, Some(b), Some(slot)) = (*d, books.get(i), links.get_mut(i)) {
                *slot = vg_xlsx::write_link(b);
            }
        }
        k.external_links = Arc::new(links);
    }
    if let Some(p) = prune {
        let links: Vec<_> = k
            .external_links
            .iter()
            .enumerate()
            .filter(|(i, _)| p.keeps(*i))
            .map(|(_, l)| l.clone())
            .collect();
        k.external_links = Arc::new(links);
    }
    Some(k)
}

/// Limits of one update's reading.
struct Limits<'a> {
    cancel: &'a Cancel,
    deadline: Instant,
    visited: u64,
}

impl Limits<'_> {
    /// Err when cancelled; Ok(false) when the time or work limit says stop.
    fn go_on(&self) -> Result<bool, DocError> {
        if self.cancel.is_cancelled() {
            return Err(DocError::Core(vg_core::CoreError::Cancelled));
        }
        Ok(Instant::now() < self.deadline && self.visited < MAX_VISITED)
    }
}

impl LinkUpdatePlan {
    /// The file that will be read.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens the linked file (read-only, memory-capped, only if it is a regular file) and reads
    /// the cells the formulas use. Cancellable; stops with what it has after two minutes.
    pub fn run(&self, cancel: &Cancel) -> Result<LinkRefresh, DocError> {
        self.run_with_deadline(cancel, LINK_TIMEOUT)
    }

    /// [`LinkUpdatePlan::run`] with another time limit (tests use a zero one).
    pub fn run_with_deadline(
        &self,
        cancel: &Cancel,
        limit: Duration,
    ) -> Result<LinkRefresh, DocError> {
        let cancelled = || DocError::Core(vg_core::CoreError::Cancelled);
        let network = is_network_path(&self.path);
        if !network && !is_regular_file(&self.path) {
            return Err(DocError::Core(vg_core::CoreError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{} is not a file that can be read", self.path.display()),
            ))));
        }
        let mut wants: Vec<Want> = Vec::new();
        let mut seen: FxHashSet<(String, String)> = FxHashSet::default();
        if self.ready {
            for f in collect_external_formulas(&self.shared) {
                for r in f.refs {
                    if r.book != ExtBook::Index(self.index as u32) {
                        continue;
                    }
                    match &r.target {
                        ExtTarget::Ref(kind) => {
                            if let Some(sheet) = &r.sheet {
                                if seen.insert((sheet.to_lowercase(), format!("{kind:?}"))) {
                                    wants.push(Want::Cells {
                                        sheet: sheet.clone(),
                                        kind: kind.clone(),
                                    });
                                }
                            }
                        }
                        ExtTarget::Name(name) => {
                            let key = (
                                r.sheet.clone().unwrap_or_default().to_lowercase(),
                                format!("name:{}", name.to_lowercase()),
                            );
                            if seen.insert(key) {
                                wants.push(Want::Name {
                                    sheet: r.sheet.clone(),
                                    name: name.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let opened = self.backend.open_limited(
            &self.path,
            Arc::new(NoopNotifier),
            LINK_MEMORY_BUDGET,
            cancel,
        )?;
        let single = opened.keep.is_none() && opened.sheets.len() == 1;
        let find = |name: &str| -> Option<usize> {
            let l = name.to_lowercase();
            opened
                .sheets
                .iter()
                .position(|(m, _)| m.name.to_lowercase() == l)
                .or(single.then_some(0))
        };
        let mut report = LinkUpdateReport::default();
        let mut book = self.base.clone();
        // Cells of the sheets the formulas use, per sheet of the cache.
        let mut fresh: FxHashMap<usize, FxHashMap<(u64, u32), Value>> = FxHashMap::default();
        let mut missing: Vec<String> = Vec::new();
        let mut missing_names: Vec<String> = Vec::new();
        let sheet_slot = |book: &mut ExternalBook, name: &str| -> usize {
            let l = name.to_lowercase();
            match book.sheets.iter().position(|s| s.name.to_lowercase() == l) {
                Some(i) => i,
                None => {
                    book.sheets.push(ExternalSheet {
                        name: name.to_string(),
                        cells: Vec::new(),
                    });
                    book.sheets.len() - 1
                }
            }
        };
        let mut lim = Limits {
            cancel,
            deadline: Instant::now() + limit,
            visited: 0,
        };
        let mut total = 0usize;
        let mut cell_wants: Vec<(String, RefKind)> = Vec::new();
        // Names first: they may point at more cells.
        let linked_names = opened
            .keep
            .as_ref()
            .map(|k| k.defined_names())
            .unwrap_or_default();
        for w in &wants {
            match w {
                Want::Cells { sheet, kind } => cell_wants.push((sheet.clone(), kind.clone())),
                Want::Name { sheet, name } => {
                    let scope = sheet.as_deref().and_then(find);
                    let l = name.to_lowercase();
                    let def = linked_names
                        .iter()
                        .find(|d| {
                            d.name.to_lowercase() == l
                                && scope.is_some()
                                && d.scope.map(|s| s.0 as usize) == scope
                        })
                        .or_else(|| {
                            linked_names
                                .iter()
                                .find(|d| d.name.to_lowercase() == l && d.scope.is_none())
                        });
                    let Some(def) = def else {
                        let known = book.names.iter().any(|n| n.name.to_lowercase() == l);
                        book.names.retain(|n| n.name.to_lowercase() != l);
                        if known || !missing_names.contains(name) {
                            missing_names.push(name.clone());
                        }
                        continue;
                    };
                    let refers = def.refers_to.trim_start_matches('=').to_string();
                    let cache_scope = def.scope.and_then(|s| {
                        opened
                            .sheets
                            .get(s.0 as usize)
                            .map(|(m, _)| sheet_slot(&mut book, &m.name))
                    });
                    match book
                        .names
                        .iter_mut()
                        .find(|n| n.name.to_lowercase() == l && n.sheet == cache_scope)
                    {
                        Some(n) => n.refers_to = refers.clone(),
                        None => book.names.push(ExternalName {
                            name: def.name.clone(),
                            sheet: cache_scope,
                            refers_to: refers.clone(),
                        }),
                    }
                    let ctx = vg_formula::ParseCtx {
                        sheet: SheetId(0),
                        sheet_names: Vec::new(),
                    };
                    if let Ok(vg_formula::Expr::Ref(r)) = vg_formula::parse(&refers, &ctx) {
                        if let Some(s) = r.sheet {
                            cell_wants.push((s, r.kind));
                        }
                    }
                }
            }
        }
        for (sheet, kind) in cell_wants {
            if !lim.go_on()? {
                report.truncated = true;
                break;
            }
            let Some(si) = find(&sheet) else {
                if !missing.iter().any(|m| m.eq_ignore_ascii_case(&sheet)) {
                    missing.push(sheet);
                }
                continue;
            };
            let src = &opened.sheets[si].1;
            wait_loaded(&**src, &lim, &mut report)?;
            let slot = sheet_slot(&mut book, &sheet);
            let cells = fresh.entry(slot).or_default();
            read_kind(&**src, &kind, cells, &mut total, &mut report, &mut lim)?;
        }
        for (slot, cells) in fresh {
            // A cut-short read must not throw away what it did not reach: the cells it found
            // go over the old cache, the others keep their old values.
            let mut all: FxHashMap<(u64, u32), Value> = if report.truncated {
                book.sheets[slot]
                    .cells
                    .iter()
                    .map(|(r, c, v)| ((*r, *c), v.clone()))
                    .collect()
            } else {
                FxHashMap::default()
            };
            all.extend(cells);
            book.sheets[slot].cells = all.into_iter().map(|((r, c), v)| (r, c, v)).collect();
            book.sheets[slot].cells.sort_by_key(|c| (c.0, c.1));
        }
        report.cells = book.sheets.iter().map(|s| s.cells.len()).sum();
        report.missing_sheets = missing;
        missing_names.sort();
        missing_names.dedup();
        report.missing_names = missing_names;
        Ok(LinkRefresh {
            index: self.index,
            path: self.path.clone(),
            book,
            report,
        })
    }
}

/// Waits until the sheet has finished loading (or the limits hit).
fn wait_loaded(
    src: &dyn TableSource,
    lim: &Limits<'_>,
    report: &mut LinkUpdateReport,
) -> Result<(), DocError> {
    loop {
        if !lim.go_on()? {
            report.truncated = true;
            return Ok(());
        }
        let info = src.info();
        if info.done {
            if !info.rows_exact {
                report.truncated = true;
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Reads the cells `kind` covers (clipped to what the sheet holds) into `out`: sheet row 0
/// is the header row when the source has one (CSV). Every row checks the cancel flag and the
/// time and work limits, so a huge sparse used area costs bounded time.
fn read_kind(
    src: &dyn TableSource,
    kind: &RefKind,
    out: &mut FxHashMap<(u64, u32), Value>,
    total: &mut usize,
    report: &mut LinkUpdateReport,
    lim: &mut Limits<'_>,
) -> Result<(), DocError> {
    let info = src.info();
    let head = u64::from(info.has_header);
    let rows = info.rows + head;
    let cols = info.cols;
    if rows == 0 || cols == 0 {
        return Ok(());
    }
    let (r0, c0, r1, c1) = match kind {
        RefKind::Cell { row, col } => (row.idx, col.idx, row.idx, col.idx),
        RefKind::Range { r0, c0, r1, c1 } => (
            r0.idx.min(r1.idx),
            c0.idx.min(c1.idx),
            r0.idx.max(r1.idx),
            c0.idx.max(c1.idx),
        ),
        RefKind::Cols { c0, c1 } => (0, c0.idx.min(c1.idx), rows - 1, c0.idx.max(c1.idx)),
        RefKind::Rows { r0, r1 } => (
            r0.idx.min(r1.idx),
            0,
            r0.idx.max(r1.idx),
            u64::from(cols) - 1,
        ),
    };
    let (r1, c1) = (r1.min(rows - 1), c1.min(u64::from(cols) - 1));
    if r0 > r1 || c0 > c1 {
        return Ok(());
    }
    let (c0, c1) = (c0 as u32, c1 as u32);
    let width = u64::from(c1 - c0) + 1;
    for r in r0..=r1 {
        if *total >= MAX_LINK_CELLS || !lim.go_on()? {
            report.truncated = true;
            return Ok(());
        }
        lim.visited += width;
        if r < head {
            for c in c0..=c1 {
                let h = src.header(c);
                if !h.is_empty() && out.insert((r, c), Value::Text(Arc::from(&*h))).is_none() {
                    *total += 1;
                }
            }
            continue;
        }
        let dr = r - head;
        let _ = src.read(dr..dr + 1, c0..c1 + 1, &mut |_, cells| {
            for (i, cell) in cells.iter().enumerate() {
                let v = cell.to_value();
                if !matches!(v, Value::Empty) && out.insert((r, c0 + i as u32), v).is_none() {
                    *total += 1;
                }
            }
        });
    }
    Ok(())
}
