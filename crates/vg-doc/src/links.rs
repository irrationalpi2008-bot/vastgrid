//! Edit Links: the workbooks the formulas of an opened XLSX link to (`[1]Sheet1!A1`).
//!
//! Formulas calculate from the values the file cached for each link. This module lets the
//! user list the links ([`Document::external_links`]), refresh the cached values from the
//! linked file ([`Document::plan_link_update`] -> [`LinkUpdatePlan::run`] ->
//! [`Document::apply_link_update`]), re-point a link ([`Document::change_link_source`]) and
//! turn the formulas that read a link into their current values
//! ([`Document::break_link`], one undo step).
//!
//! Nothing here runs by itself: opening a workbook never reads a linked file (the app at most
//! tells the user the workbook has links, [`Document::links_notice`]). A linked file is only
//! ever read, never written: through the ordinary loaders, with a memory cap
//! ([`LINK_MEMORY_BUDGET`]), a time limit and a cap on the cells kept ([`MAX_LINK_CELLS`]).
//! Relative targets are resolved against the workbook's own directory.
//!
//! A link that was updated or re-pointed is written again on save; the others are written
//! back byte for byte.
use crate::backend::Backend;
use crate::overlay::CellEdit;
use crate::shared::DocShared;
use crate::undo::{Change, Command, WHOLE_SHEET};
use crate::{DocError, Document, MAX_CELL_OP};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellRef, ExternalBook, ExternalName, ExternalSheet, NoopNotifier, SheetId, TableSource,
    Value,
};
use vg_formula::{ExtBook, ExtRef, ExtTarget, RefKind};

/// Memory a linked XLSX may hold while it is read.
pub const LINK_MEMORY_BUDGET: usize = 256 << 20;
/// Cells kept in the cache of one link after an update.
pub const MAX_LINK_CELLS: usize = 4_000_000;
/// Longest wait for a linked file to load.
const LINK_TIMEOUT: Duration = Duration::from_secs(120);

/// Whether the file a link points at can be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkStatus {
    /// The target resolves to a file that exists.
    Found,
    /// The target resolves to a path that does not exist (or is not a file).
    NotFound,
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
    /// The local path the target resolves to.
    pub path: Option<PathBuf>,
    pub status: LinkStatus,
    /// Formulas that read the link (None until the workbook's formulas have been read).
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
    /// The cache was cut at [`MAX_LINK_CELLS`] or the linked file stopped loading early.
    pub truncated: bool,
}

/// A request to read the cells of one link from its file; runs without the document, so it can
/// be sent to a worker thread.
pub struct LinkUpdatePlan {
    index: usize,
    path: PathBuf,
    base: ExternalBook,
    wants: Vec<Want>,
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

/// Resolves a link target to a local path: `file:///` URIs are decoded, a relative target is
/// joined to `base` (the workbook's directory). None for URLs and for text with control
/// characters.
pub fn resolve_link_path(target: &str, base: Option<&Path>) -> Option<PathBuf> {
    if target.is_empty() || has_spoofing_chars(target) {
        return None;
    }
    let mut t = target.to_string();
    if let Some(r) = t.strip_prefix("file://") {
        // `file:///C:\x` (Windows: no leading '/') or `file:///home/x` (the path).
        let r = match r.strip_prefix('/') {
            Some(d) if looks_like_windows_path(d) => d,
            _ => r,
        };
        t = percent_decode(r);
    } else if t.contains("://") {
        return None;
    }
    if cfg!(not(windows)) && !looks_like_windows_path(&t) {
        t = t.replace('\\', "/");
    }
    let p = PathBuf::from(&t);
    if p.is_absolute() {
        Some(p)
    } else {
        Some(base?.join(p))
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

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len() + 0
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

fn status_of(path: &Option<PathBuf>) -> LinkStatus {
    match path {
        None => LinkStatus::Unsupported,
        Some(p) if std::fs::metadata(p).is_ok_and(|m| m.is_file()) => LinkStatus::Found,
        Some(_) => LinkStatus::NotFound,
    }
}

/// The text a typed or re-pointed link stores as its target (`file:///` + the path).
fn target_of(path: &Path) -> String {
    let p = path.display().to_string();
    if p.starts_with('/') {
        format!("file://{p}")
    } else {
        format!("file:///{p}")
    }
}

impl Document {
    fn link_base_dir(&self) -> Option<PathBuf> {
        self.path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    }

    /// The workbook's links, for the Edit Links dialog. `formulas` is filled once the
    /// workbook's formulas have been read.
    pub fn external_links(&self) -> Vec<LinkInfo> {
        let books = self.shared.externals();
        let dirty = self
            .shared
            .link_dirty
            .read()
            .map(|d| d.clone())
            .unwrap_or_default();
        let counts = self.link_formula_counts(books.len());
        let base = self.link_base_dir();
        books
            .iter()
            .enumerate()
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
                    formulas: counts.as_ref().map(|c| c.get(i).copied().unwrap_or(0)),
                    changed: dirty.get(i).copied().unwrap_or(false),
                }
            })
            .collect()
    }

    /// A non-blocking notice for after opening a workbook that has links ("Excel would ask
    /// whether to update them"): the app shows it once. None without links. Values are never
    /// updated automatically.
    pub fn links_notice(&self) -> Option<String> {
        let n = self.shared.externals().len();
        (n > 0).then(|| {
            format!(
                "This workbook has links to {n} other {}. Values are from the last update; \
                 use Data > Edit Links to update them.",
                if n == 1 { "workbook" } else { "workbooks" }
            )
        })
    }

    /// Every formula with its sheet and cell and the external references in it, grouped
    /// by nothing in particular. Needs the workbook's formulas to have been read.
    fn external_formulas(&self) -> Result<Vec<(SheetId, CellRef, Vec<ExtRef>)>, DocError> {
        if !self.source_formulas_ready() {
            return Err(DocError::Unsupported(
                "the workbook's formulas are still being read; try again in a moment".into(),
            ));
        }
        let names = self
            .shared
            .names
            .read()
            .map(|n| n.clone())
            .unwrap_or_default();
        let calc = self.shared.calc.lock().map_err(|_| crate::poisoned())?;
        let mut out = Vec::new();
        for sh in self.shared.sheet_list() {
            for at in calc.f.formulas_in(sh.id, WHOLE_SHEET) {
                let Some(text) = calc.f.formula_text(sh.id, at) else {
                    continue;
                };
                if !text.contains('[') && !text.contains('!') {
                    continue;
                }
                let ctx = vg_formula::ParseCtx {
                    sheet: sh.id,
                    sheet_names: names.clone(),
                };
                let Ok(e) = vg_formula::parse(&text, &ctx) else {
                    continue;
                };
                let refs: Vec<ExtRef> =
                    vg_formula::external_refs(&e).into_iter().cloned().collect();
                if !refs.is_empty() {
                    out.push((sh.id, at, refs));
                }
            }
        }
        Ok(out)
    }

    fn link_formula_counts(&self, links: usize) -> Option<Vec<usize>> {
        if links == 0 {
            return Some(Vec::new());
        }
        let f = self.external_formulas().ok()?;
        let mut counts = vec![0usize; links];
        for (_, _, refs) in &f {
            let mut seen: FxHashSet<u32> = FxHashSet::default();
            for r in refs {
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
        Some(counts)
    }

    fn link_book(&self, index: usize) -> Result<ExternalBook, DocError> {
        self.shared
            .externals()
            .get(index.wrapping_sub(1))
            .cloned()
            .ok_or_else(|| DocError::Unsupported(format!("this workbook has no link {index}")))
    }

    /// Prepares reading the cells of link `index` from its file: collects what the formulas
    /// read of it. Fails when the file is not a local, existing file.
    pub fn plan_link_update(&self, index: usize) -> Result<LinkUpdatePlan, DocError> {
        let base = self.link_book(index)?;
        let path =
            resolve_link_path(&base.target, self.link_base_dir().as_deref()).ok_or_else(|| {
                DocError::Unsupported(format!("'{}' is not a local file", base.target))
            })?;
        if !std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            return Err(DocError::Core(vg_core::CoreError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{} not found", path.display()),
            ))));
        }
        let mut seen: FxHashSet<(String, String)> = FxHashSet::default();
        let mut wants = Vec::new();
        for (_, _, refs) in self.external_formulas()? {
            for r in refs {
                if r.book != ExtBook::Index(index as u32) {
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
        Ok(LinkUpdatePlan {
            index,
            path,
            base,
            wants,
            backend: self.shared.backend.clone(),
        })
    }

    /// Stores the refreshed cache: formulas reading the link recalculate. The link is written
    /// again on save.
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
    /// updated. Never touches either file.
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
        self.shared
            .push_event(Some(crate::DocEvent::Invalidated(SheetId(0))));
        for sh in self.shared.sheet_list() {
            self.shared.invalidate(sh.id);
        }
    }

    /// Replaces every formula that reads link `index` with its current value, as one undo
    /// step. Returns how many formulas were replaced. The link itself stays in the file's
    /// link list.
    pub fn break_link(&mut self, index: usize) -> Result<usize, DocError> {
        self.link_book(index)?;
        let mut per_sheet: FxHashMap<SheetId, Vec<CellRef>> = FxHashMap::default();
        let mut total = 0u64;
        for (s, at, refs) in self.external_formulas()? {
            if refs.iter().any(|r| r.book == ExtBook::Index(index as u32)) {
                per_sheet.entry(s).or_default().push(at);
                total += 1;
            }
        }
        if total > MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "{total} formulas read this link (limit {MAX_CELL_OP})"
            )));
        }
        let mut cmds = Vec::new();
        let mut sheets: Vec<_> = per_sheet.into_iter().collect();
        sheets.sort_by_key(|(s, _)| s.0);
        for (sheet, mut cells) in sheets {
            cells.sort_by_key(|c| (c.row, c.col));
            let data = self.sheet(sheet)?.data();
            let changes = cells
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
                appended: (data.overlay.appended, data.overlay.appended),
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
        Ok(total as usize)
    }
}

/// The constant that stands for a computed value.
fn edit_of(v: Value) -> CellEdit {
    let input: Arc<str> = match &v {
        Value::Empty => "".into(),
        Value::Number(n) => format!("{n}").into(),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Value::Text(t) => t.clone(),
        Value::Error(e) => e.as_str().into(),
        Value::Array(_) => "".into(),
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
    }
}

/// What [`kept_with_links`] needs of the document.
pub(crate) fn kept_with_links(
    shared: &DocShared,
    kept: Option<vg_xlsx::KeptParts>,
    format: &crate::SaveFormat,
    xlsx: Option<&vg_xlsx::XlsxBook>,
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
    Some(k)
}

impl LinkUpdatePlan {
    /// The file that will be read.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens the linked file (read-only, memory-capped) and reads the cells the formulas use.
    /// Cancellable; gives up after two minutes.
    pub fn run(&self, cancel: &Cancel) -> Result<LinkRefresh, DocError> {
        let opened =
            self.backend
                .open_limited(&self.path, Arc::new(NoopNotifier), LINK_MEMORY_BUDGET)?;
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
        let deadline = Instant::now() + LINK_TIMEOUT;
        let mut total = 0usize;
        let mut wants: Vec<(String, RefKind)> = Vec::new();
        // Names first: they may point at more cells.
        let linked_names = opened
            .keep
            .as_ref()
            .map(|k| k.defined_names())
            .unwrap_or_default();
        for w in &self.wants {
            match w {
                Want::Cells { sheet, kind } => wants.push((sheet.clone(), kind.clone())),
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
                            wants.push((s, r.kind));
                        }
                    }
                }
            }
        }
        for (sheet, kind) in wants {
            if cancel.is_cancelled() {
                return Err(DocError::Core(vg_core::CoreError::Cancelled));
            }
            let Some(si) = find(&sheet) else {
                if !missing.iter().any(|m| m.eq_ignore_ascii_case(&sheet)) {
                    missing.push(sheet);
                }
                continue;
            };
            let src = &opened.sheets[si].1;
            wait_loaded(&**src, deadline, cancel, &mut report)?;
            let slot = sheet_slot(&mut book, &sheet);
            let cells = fresh.entry(slot).or_default();
            read_kind(&**src, &kind, cells, &mut total, &mut report);
        }
        for (slot, cells) in fresh {
            book.sheets[slot].cells = cells.into_iter().map(|((r, c), v)| (r, c, v)).collect();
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
    deadline: Instant,
    cancel: &Cancel,
    report: &mut LinkUpdateReport,
) -> Result<(), DocError> {
    loop {
        if cancel.is_cancelled() {
            return Err(DocError::Core(vg_core::CoreError::Cancelled));
        }
        let info = src.info();
        if info.done {
            if !info.rows_exact {
                report.truncated = true;
            }
            return Ok(());
        }
        if Instant::now() > deadline {
            report.truncated = true;
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Reads the cells `kind` covers (clipped to what the sheet holds) into `out`: sheet row 0
/// is the header row when the source has one (CSV).
fn read_kind(
    src: &dyn TableSource,
    kind: &RefKind,
    out: &mut FxHashMap<(u64, u32), Value>,
    total: &mut usize,
    report: &mut LinkUpdateReport,
) {
    let info = src.info();
    let head = u64::from(info.has_header);
    let rows = info.rows + head;
    let cols = info.cols;
    if rows == 0 || cols == 0 {
        return;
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
        return;
    }
    let c0 = c0 as u32;
    let c1 = c1 as u32;
    for r in r0..=r1 {
        if *total >= MAX_LINK_CELLS {
            report.truncated = true;
            return;
        }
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
}
