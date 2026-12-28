//! Parts of an opened workbook that the writer can carry over: cell comments (the legacy
//! comments part plus the VML drawing that makes them show), conditional formatting (the
//! `<conditionalFormatting>` blocks of a sheet plus the `<dxf>` styles they reference), data
//! validation (`<dataValidations>`) and hyperlinks (`<hyperlinks>` plus their external
//! relationships). The extended (x14) conditional formats and validations of a sheet's `<extLst>`
//! are kept next to the plain ones (see `x14.rs`).
//!
//! The reader collects them ([`crate::XlsxBook::kept_parts`]); a caller hands them back through
//! [`crate::WriteBook::keep`]. All of them are tied to cell addresses, so a caller that inserts
//! or deletes rows/columns or reorders rows must adjust or drop them for the affected sheets
//! ([`KeptParts::remap_sheet`] moves all of them, [`KeptParts::retain_sheets`] drops comments
//! and conditional formats). Comments (legacy and threaded) and conditional formats are carried
//! as the file's XML and rewritten in place when they move; validations and hyperlinks are kept
//! structured.
use crate::x14::{links_of, strip_links, KeptExtFormat};
use quick_xml::events::{BytesStart, Event};
use rustc_hash::FxHashSet;
use std::sync::Arc;

/// Cell comments of one sheet, as stored in the file.
#[derive(Clone, Debug)]
pub struct KeptComments {
    /// The comments part (`xl/commentsN.xml`), verbatim. Shared between the sheets that point at
    /// the same part and between copies of [`KeptParts`]. For a threaded comment this holds its
    /// legacy-note fallback (Excel writes both).
    pub comments: Arc<[u8]>,
    /// The VML drawing part (`xl/drawings/vmlDrawingN.vml`) holding the note shapes, verbatim.
    pub vml: Arc<[u8]>,
    /// The sheet's threaded comments part (`xl/threadedComments/threadedCommentN.xml`),
    /// verbatim. Only kept together with [`KeptParts::persons`], which its `personId`s refer to.
    pub threaded: Option<Arc<[u8]>>,
}

impl KeptComments {
    /// The comments after rows and columns moved (`m` says where the cells of the opened file
    /// are now; the grid is `rows` x `cols`): refs of the comments, of the threaded comments
    /// and of the VML note shapes follow, those of deleted cells are removed everywhere. `None`
    /// when no comment is left, or when a part is not understood (then all of them must go).
    pub fn remap(&self, m: &dyn AxisRemap, rows: u32, cols: u32) -> Option<KeptComments> {
        use crate::anchored::{mapper, remap_ref_elements, remap_vml};
        let map = mapper(m, rows, cols);
        let (comments, left) = remap_ref_elements(&self.comments, b"comment", &map)?;
        if left == 0 {
            return None;
        }
        let vml = remap_vml(&self.vml, &map)?;
        let threaded = match &self.threaded {
            None => None,
            Some(t) => {
                let (t, n) = remap_ref_elements(t, b"threadedComment", &map)?;
                (n > 0).then(|| Arc::from(t))
            }
        };
        Some(KeptComments {
            comments: Arc::from(comments),
            vml: Arc::from(vml),
            threaded,
        })
    }

    /// The ids of the threaded comments, without braces.
    fn thread_ids(&self) -> Vec<String> {
        let threaded = self.threaded.as_deref().unwrap_or_default();
        String::from_utf8_lossy(threaded)
            .split(" id=\"{")
            .skip(1)
            .filter_map(|s| s.split_once("}\"").map(|x| x.0.to_string()))
            .collect()
    }

    /// The comments for a copy of their sheet: threaded comments have ids that are unique in
    /// the workbook (the fallback notes name them), so the copy's get new ones, not in `used`
    /// (upper case), which are added to it.
    fn for_copy(&self, used: &mut FxHashSet<String>) -> KeptComments {
        let mut out = self.clone();
        let Some(threaded) = &self.threaded else {
            return out;
        };
        let (Ok(mut t), Ok(mut c)) = (
            std::str::from_utf8(threaded).map(String::from),
            std::str::from_utf8(&self.comments).map(String::from),
        ) else {
            // Not UTF-8: the notes stay, without their threads.
            out.threaded = None;
            return out;
        };
        for id in self.thread_ids() {
            let mut n = 0;
            let new = loop {
                let new = copied_guid(&id, n);
                if used.insert(new.clone()) {
                    break new;
                }
                n += 1;
            };
            t = t.replace(&id, &new);
            c = c.replace(&id, &new);
        }
        out.threaded = Some(Arc::from(t.into_bytes()));
        out.comments = Arc::from(c.into_bytes());
        out
    }

    /// Number of comments (notes, threaded ones included through their fallback note).
    pub fn count(&self) -> usize {
        crate::anchored::count_elements(&self.comments, b"comment")
    }
}

/// The `n`-th other GUID (without braces, upper case) made from `id`.
fn copied_guid(id: &str, n: usize) -> String {
    use std::hash::{Hash, Hasher};
    let half = |salt: u8| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (salt, n, id.to_ascii_uppercase()).hash(&mut h);
        h.finish()
    };
    let (a, b) = (half(0), half(1));
    format!(
        "{:08X}-{:04X}-4{:03X}-{:04X}-{:012X}",
        a >> 32,
        (a >> 16) & 0xFFFF,
        a & 0xFFF,
        0x8000 | ((b >> 48) & 0x3FFF),
        b & 0xFFFF_FFFF_FFFF
    )
}

/// What of one sheet is carried over.
#[derive(Clone, Debug, Default)]
pub struct KeptSheet {
    /// Legacy cell comments, if the sheet has some and they can be carried over safely.
    pub comments: Option<KeptComments>,
    /// The sheet's `<conditionalFormatting>` elements, serialised without namespace prefixes
    /// (ready to be placed after `</sheetData>` of a default-namespace worksheet).
    pub cond_formats: Option<Arc<[u8]>>,
    /// The sheet's extended (x14) conditional formats, in file order. One that is the other half
    /// of a plain data bar has the id that rule names.
    pub ext_formats: Vec<KeptExtFormat>,
    /// The sheet's data validations, in file order.
    pub validations: Vec<KeptValidation>,
    /// The sheet's extended (x14) data validations, in file order, in the form of the plain ones.
    pub ext_validations: Vec<KeptValidation>,
    /// The sheet's hyperlinks, in file order.
    pub hyperlinks: Vec<KeptHyperlink>,
    /// The sheet's charts, in drawing order: those of the opened file
    /// ([`crate::XlsxBook::sheet_charts`]; their models say where they are now, so a caller
    /// that moved rows or columns replaces them with moved copies) and new ones. Like
    /// validations and hyperlinks, they are kept by [`KeptParts::retain_sheets`]; they are not
    /// moved by [`KeptParts::remap_sheet`] (their references name sheets: see
    /// [`vg_core::Chart::moved`]).
    pub charts: Vec<crate::SheetChart>,
    /// The sheet's pivot tables: those of the opened file ([`crate::XlsxBook::sheet_pivots`];
    /// their models say where they are now) and new ones. Kept by
    /// [`KeptParts::retain_sheets`] and not moved by [`KeptParts::remap_sheet`], like charts.
    pub pivots: Vec<crate::SheetPivot>,
    /// The pictures and shapes of the sheet, at their places in the file until
    /// [`KeptParts::remap_sheet`] moves them.
    pub drawing: Option<crate::KeptDrawing>,
    /// How the sheet is shown and printed.
    pub layout: crate::KeptLayout,
}

impl KeptSheet {
    /// Whether something on the sheet names one of the workbook's differential formats.
    pub(crate) fn uses_dxfs(&self) -> bool {
        let filter = self.layout.filter();
        self.cond_formats.is_some()
            || self.pivots.iter().any(|p| p.uses_dxfs())
            || filter.is_some_and(|f| f.settings.uses_dxfs())
    }

    /// Makes the two halves of extended data bars agree: an extended rule that only completes a
    /// plain one goes when no plain rule names it (true is returned then), and a plain rule that
    /// names a missing one becomes an ordinary data bar.
    pub(crate) fn pair_ext_rules(&mut self) -> bool {
        let base: FxHashSet<String> = self
            .cond_formats
            .as_ref()
            .map_or_else(Vec::new, |c| links_of(c))
            .into_iter()
            .collect();
        let mut lost = false;
        for f in &mut self.ext_formats {
            f.rules.retain(|r| {
                let ok = !r.needs_base() || r.id().is_some_and(|i| base.contains(i));
                lost |= !ok;
                ok
            });
        }
        self.ext_formats.retain(|f| !f.rules.is_empty());
        let ext = self.ext_ids();
        if base.iter().any(|b| !ext.contains(b)) {
            if let Some(c) = &self.cond_formats {
                self.cond_formats = Some(Arc::from(strip_links(c, &ext)));
            }
        }
        lost
    }

    fn ext_ids(&self) -> FxHashSet<String> {
        self.ext_formats
            .iter()
            .flat_map(|f| f.rules.iter().filter_map(|r| r.id()))
            .map(str::to_string)
            .collect()
    }

    /// Moves the plain and the extended conditional formats together: a rule of which one half
    /// cannot be kept goes with the other.
    fn remap_formats(&mut self, m: &dyn AxisRemap, rows: u32, cols: u32) {
        let map = crate::anchored::mapper(m, rows, cols);
        let before = self.ext_ids();
        self.ext_formats = self
            .ext_formats
            .iter()
            .filter_map(|f| f.remap(m, &map))
            .collect();
        let after = self.ext_ids();
        let dead: FxHashSet<String> = before.difference(&after).cloned().collect();
        let Some(cf) = &self.cond_formats else {
            return;
        };
        let linked: FxHashSet<String> = links_of(cf).into_iter().collect();
        self.cond_formats = crate::anchored::remap_cond_formats(cf, m, &map, &dead)
            .flatten()
            .map(Arc::from);
        let left: FxHashSet<String> = self
            .cond_formats
            .as_ref()
            .map_or_else(Vec::new, |c| links_of(c))
            .into_iter()
            .collect();
        for f in &mut self.ext_formats {
            f.rules.retain(|r| {
                r.id()
                    .is_none_or(|i| !linked.contains(i) || left.contains(i))
            });
        }
        self.ext_formats.retain(|f| !f.rules.is_empty());
    }

    fn remap_validations(&mut self, m: &dyn AxisRemap, rows: u32, cols: u32) {
        let map = crate::anchored::mapper(m, rows, cols);
        for list in [&mut self.validations, &mut self.ext_validations] {
            *list = std::mem::take(list)
                .into_iter()
                .filter_map(|v| {
                    let shift = crate::anchored::reanchor(&v.ranges, m, &map)?;
                    let body = crate::anchored::remap_validation_body(&v.body, shift, m)?;
                    let ranges: Vec<Rect> = v.ranges.iter().filter_map(|r| map(*r)).collect();
                    (!ranges.is_empty()).then(|| KeptValidation {
                        ranges,
                        body: Arc::from(body),
                        ..v
                    })
                })
                .collect();
        }
    }

    /// Moves what is on the sheet: [`KeptParts::remap_sheet`] in place, for a caller that moves
    /// many sheets.
    pub fn remap(&mut self, m: &dyn AxisRemap, rows: u32, cols: u32) {
        self.comments = self.comments.as_ref().and_then(|c| c.remap(m, rows, cols));
        self.layout.remap(m, rows, cols);
        self.drawing = self.drawing.take().and_then(|d| d.remap(m, rows, cols));
        self.remap_rules(m, rows, cols);
        self.hyperlinks.retain_mut(|h| {
            let new = h.range.remap(m).and_then(|r| r.clamp(rows, cols));
            h.range = new.unwrap_or(h.range);
            new.is_some()
        });
    }

    /// [`KeptParts::remap_rules`] in place.
    pub fn remap_rules(&mut self, m: &dyn AxisRemap, rows: u32, cols: u32) {
        self.remap_formats(m, rows, cols);
        self.remap_validations(m, rows, cols);
    }

    /// Leaves only the comments (and the charts and pivots, which the caller places, and the
    /// layout but for that of single rows) on the sheet: its rows are written in another order, which ranges cannot follow.
    pub fn keep_only_comments(&mut self) {
        self.layout.reorder_rows();
        *self = KeptSheet {
            comments: self.comments.take(),
            charts: std::mem::take(&mut self.charts),
            pivots: std::mem::take(&mut self.pivots),
            layout: std::mem::take(&mut self.layout),
            ..KeptSheet::default()
        };
    }

    /// Whether a formula of a conditional format or validation may name a sheet, so that edits
    /// elsewhere concern it ([`KeptSheet::remap_rules`]).
    pub fn mentions_sheets(&self) -> bool {
        // `!`, or a character reference that could stand for one.
        let raw = |b: &[u8]| b.contains(&b'!') || memchr::memmem::find(b, b"&#").is_some();
        self.cond_formats.as_ref().is_some_and(|c| raw(c))
            || self
                .validations
                .iter()
                .chain(&self.ext_validations)
                .any(|v| raw(&v.body))
            || self
                .ext_formats
                .iter()
                .any(|f| f.formulas().iter().any(|t| t.contains('!')))
    }
}

/// A rectangle of cells, 0-based and inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub r0: u32,
    pub c0: u32,
    pub r1: u32,
    pub c1: u32,
}

impl Rect {
    /// `A1` or `A1:B3` text (a single cell without the colon).
    pub fn to_a1(self) -> String {
        fn cell(o: &mut Vec<u8>, r: u32, c: u32) {
            crate::util::push_col_name(o, c);
            o.extend_from_slice((r + 1).to_string().as_bytes());
        }
        let mut o = Vec::new();
        cell(&mut o, self.r0, self.c0);
        if (self.r0, self.c0) != (self.r1, self.c1) {
            o.push(b':');
            cell(&mut o, self.r1, self.c1);
        }
        String::from_utf8(o).unwrap_or_default()
    }
}

/// How rows and columns moved: maps a span of indices to the span its surviving members occupy
/// afterwards. Inserted rows inside a span extend it; deleted ones shrink it.
pub trait AxisRemap {
    /// New first and last row of the rows `lo..=hi`, or `None` when all of them were deleted.
    fn rows(&self, lo: u32, hi: u32) -> Option<(u32, u32)>;
    /// The same for columns.
    fn cols(&self, lo: u32, hi: u32) -> Option<(u32, u32)>;
    /// Calls `f` with where the rows of `lo..=hi` that are left are now, in order: once or more
    /// for each stretch that stayed together, without the rows inserted between them.
    fn row_pieces(&self, lo: u32, hi: u32, f: &mut dyn FnMut(u32, u32)) {
        for (a, b) in (lo..=hi).filter_map(|i| self.rows(i, i)) {
            f(a, b);
        }
    }
    /// The same for columns.
    fn col_pieces(&self, lo: u32, hi: u32, f: &mut dyn FnMut(u32, u32)) {
        for (a, b) in (lo..=hi).filter_map(|i| self.cols(i, i)) {
            f(a, b);
        }
    }
    /// A formula of the sheet (file dialect, no leading `=`) with its references moved the same
    /// way. The formula is written for a cell `(d_row, d_col)` away from the one it was
    /// anchored at (its relative references shift by that first, then follow the edit); this is
    /// how a conditional-format rule is re-anchored when the top-left cell of its area was
    /// deleted. The default cannot rewrite formulas: rules that refer to cells are then dropped.
    fn formula(&self, _text: &str, _d_row: i64, _d_col: i64) -> FormulaEdit {
        FormulaEdit::Unsupported
    }
}

/// What [`AxisRemap::formula`] made of a formula.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormulaEdit {
    /// No reference moved: keep the text as written.
    Same,
    /// The text after the references moved.
    Changed(String),
    /// Not understood, it points at a sheet that cannot be followed, or it refers to a cell that
    /// was deleted: the rule goes.
    Unsupported,
}

impl Rect {
    /// The rectangle after the edit; `None` when its rows or its columns are all gone.
    pub fn remap(self, m: &dyn AxisRemap) -> Option<Rect> {
        let (r0, r1) = m.rows(self.r0, self.r1)?;
        let (c0, c1) = m.cols(self.c0, self.c1)?;
        Some(Rect { r0, c0, r1, c1 })
    }

    /// The part of the rectangle inside a grid of `rows` x `cols`; `None` when none is.
    pub fn clamp(self, rows: u32, cols: u32) -> Option<Rect> {
        if self.r0 >= rows || self.c0 >= cols {
            return None;
        }
        Some(Rect {
            r1: self.r1.min(rows - 1),
            c1: self.c1.min(cols - 1),
            ..self
        })
    }
}

/// One `<dataValidation>` of a sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptValidation {
    /// Cells it applies to (`sqref`).
    pub ranges: Vec<Rect>,
    /// Every attribute but `sqref`, unescaped, in file order (`type`, `operator`, `allowBlank`,
    /// the prompt and error texts ...).
    pub attrs: Vec<(String, String)>,
    /// Content (`<formula1>`, `<formula2>`), serialised without namespace prefixes.
    pub body: Arc<[u8]>,
}

impl KeptValidation {
    /// Approximate bytes held.
    pub(crate) fn size(&self) -> usize {
        self.body.len()
            + self.ranges.len() * 16
            + self
                .attrs
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>()
            + 64
    }
}

/// One `<hyperlink>` of a sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptHyperlink {
    /// The cell or range it is attached to (`ref`).
    pub range: Rect,
    /// External target (URL, path, `mailto:`), from the sheet's relationships. The writer gives
    /// it a relationship with `TargetMode="External"`; `None` for internal links.
    pub target: Option<String>,
    /// Internal location (`Sheet2!A1`, a defined name). Not rewritten by structural edits, as
    /// Excel does not either.
    pub location: Option<String>,
    pub display: Option<String>,
    pub tooltip: Option<String>,
}

impl KeptHyperlink {
    pub(crate) fn size(&self) -> usize {
        64 + [&self.target, &self.location, &self.display, &self.tooltip]
            .iter()
            .map(|o| o.as_ref().map_or(0, |s| s.len()))
            .sum::<usize>()
    }
}

/// Whether the XML content of a validation (`<formula1>..</formula1>`) holds a reference: a
/// cell (`A1`, `$B$2`), a whole row/column span (`A:A`, `1:3`), a sheet (`!`), an external
/// workbook (`[`) or a quoted sheet name. Constants, lists (`"a,b"`), names and function calls
/// are not references.
pub(crate) fn has_references(xml: &[u8]) -> bool {
    // Text outside tags, entities decoded, string literals blanked out.
    let mut text = Vec::with_capacity(xml.len());
    let mut in_tag = false;
    for &b in xml {
        match b {
            b'<' => {
                in_tag = true;
                text.push(b' ');
            }
            b'>' => in_tag = false,
            _ if !in_tag => text.push(b),
            _ => {}
        }
    }
    let text = String::from_utf8_lossy(&text)
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let mut code = String::with_capacity(text.len());
    let mut in_str = false;
    for ch in text.chars() {
        if ch == '"' {
            in_str = !in_str;
            code.push(' ');
        } else if !in_str {
            code.push(ch);
        }
    }
    if code.contains(['!', '[', '\'']) {
        return true;
    }
    let b = code.as_bytes();
    let is_word = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'$');
    let mut i = 0;
    while i < b.len() {
        if !is_word(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && is_word(b[i]) {
            i += 1;
        }
        let tok = &code[start..i];
        let called = b.get(i) == Some(&b'(');
        let colon = (start > 0 && b[start - 1] == b':') || b.get(i) == Some(&b':');
        let bare = tok.replace('$', "");
        let letters = bare.bytes().take_while(u8::is_ascii_alphabetic).count();
        let rest = &bare[letters..];
        let digits = !rest.is_empty() && rest.bytes().all(|c| c.is_ascii_digit());
        let cell = (1..=3).contains(&letters) && digits;
        let col_span = colon && (1..=3).contains(&letters) && rest.is_empty();
        let row_span = colon && letters == 0 && digits;
        if !called && (cell || col_span || row_span || (tok.contains('$') && !bare.is_empty())) {
            return true;
        }
    }
    false
}

/// Everything [`crate::XlsxBook::kept_parts`] found, one entry per sheet of the workbook.
#[derive(Clone, Debug, Default)]
pub struct KeptParts {
    /// Indexed like the workbook's sheets.
    pub sheets: Vec<KeptSheet>,
    /// The `<dxf>` elements of styles.xml in file order: conditional-format rules refer to
    /// them by index, so they are written back as a whole whenever any sheet keeps a format.
    pub dxfs: Arc<Vec<Vec<u8>>>,
    /// The workbook's external links (`[1]Sheet1!A1` reads link 1), parts and relationships
    /// verbatim, in file order. Workbook-wide: unaffected by edits to sheets.
    pub external_links: Arc<Vec<crate::external::KeptExternalLink>>,
    /// The workbook's persons part (`xl/persons/person.xml`), verbatim: the authors of threaded
    /// comments. Workbook-wide, unaffected by edits.
    pub persons: Option<Arc<[u8]>>,
}

impl KeptParts {
    /// Whether sheet `i` has comments to carry over.
    pub fn has_comments(&self, i: usize) -> bool {
        self.sheets.get(i).is_some_and(|s| s.comments.is_some())
    }

    /// Whether sheet `i` has conditional formats to carry over.
    pub fn has_cond_formats(&self, i: usize) -> bool {
        self.sheets
            .get(i)
            .is_some_and(|s| s.cond_formats.is_some() || !s.ext_formats.is_empty())
    }

    /// Whether sheet `i` has data validations to carry over.
    pub fn has_validations(&self, i: usize) -> bool {
        self.sheets
            .get(i)
            .is_some_and(|s| !s.validations.is_empty() || !s.ext_validations.is_empty())
    }

    /// Number of data validations on sheet `i`, extended ones included.
    pub fn validation_count(&self, i: usize) -> usize {
        self.sheets
            .get(i)
            .map_or(0, |s| s.validations.len() + s.ext_validations.len())
    }

    /// Number of pictures and shapes on sheet `i`.
    pub fn object_count(&self, i: usize) -> usize {
        self.sheets
            .get(i)
            .and_then(|s| s.drawing.as_ref())
            .map_or(0, crate::KeptDrawing::count)
    }

    /// Number of comments on sheet `i`.
    pub fn comment_count(&self, i: usize) -> usize {
        self.sheets
            .get(i)
            .and_then(|s| s.comments.as_ref())
            .map_or(0, KeptComments::count)
    }

    /// Number of conditional-format rules on sheet `i`, extended ones included (a data bar and
    /// its extended half are one rule).
    pub fn cond_format_rule_count(&self, i: usize) -> usize {
        let Some(s) = self.sheets.get(i) else {
            return 0;
        };
        let cf = s.cond_formats.as_deref().unwrap_or_default();
        let halves: FxHashSet<String> = links_of(cf).into_iter().collect();
        let own = s
            .ext_formats
            .iter()
            .flat_map(|f| &f.rules)
            .filter(|r| r.id().is_none_or(|i| !halves.contains(i)))
            .count();
        crate::anchored::count_elements(cf, b"cfRule") + own
    }

    /// A copy with only the layout carried over for the sheets for which `drop(index)` is true: no
    /// comments, conditional formats, validations or hyperlinks (a sheet saved in several
    /// worksheets, whose cell addresses no longer match the file's).
    pub fn without_sheets(&self, drop: impl Fn(usize) -> bool) -> KeptParts {
        let mut k = self.clone();
        for (i, s) in k.sheets.iter_mut().enumerate() {
            if drop(i) {
                *s = KeptSheet {
                    layout: std::mem::take(&mut s.layout),
                    ..KeptSheet::default()
                };
            }
        }
        k
    }

    /// A copy in which sheet `to` has what sheet `from` has, for every `(from, to)`: sheets
    /// added to the workbook as copies of its sheets.
    pub fn with_copies(&self, copies: impl IntoIterator<Item = (usize, usize)>) -> KeptParts {
        let mut k = self.clone();
        let mut used: FxHashSet<String> = self
            .sheets
            .iter()
            .filter_map(|s| s.comments.as_ref())
            .flat_map(KeptComments::thread_ids)
            .map(|id| id.to_ascii_uppercase())
            .collect();
        for (from, to) in copies {
            let Some(s) = self.sheets.get(from) else {
                continue;
            };
            if k.sheets.len() <= to {
                k.sheets.resize(to + 1, KeptSheet::default());
            }
            k.sheets[to] = KeptSheet {
                comments: s.comments.as_ref().map(|c| c.for_copy(&mut used)),
                ..s.clone()
            };
        }
        k
    }

    /// Whether sheet `i` has hyperlinks to carry over.
    pub fn has_hyperlinks(&self, i: usize) -> bool {
        self.sheets.get(i).is_some_and(|s| !s.hyperlinks.is_empty())
    }

    /// A copy that keeps the comments and conditional formats of the sheets for which
    /// `keep(index)` is true and none of the others (use [`KeptParts::remap_sheet`] to move
    /// them instead). Validations and hyperlinks are kept for
    /// every sheet: they are structured, so [`KeptParts::remap_sheet`] can move them instead;
    /// so are charts, pictures, shapes and the layout.
    pub fn retain_sheets(&self, keep: impl Fn(usize) -> bool) -> KeptParts {
        KeptParts {
            sheets: self
                .sheets
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    if keep(i) {
                        s.clone()
                    } else {
                        KeptSheet {
                            validations: s.validations.clone(),
                            ext_validations: s.ext_validations.clone(),
                            hyperlinks: s.hyperlinks.clone(),
                            charts: s.charts.clone(),
                            pivots: s.pivots.clone(),
                            drawing: s.drawing.clone(),
                            layout: s.layout.clone(),
                            ..KeptSheet::default()
                        }
                    }
                })
                .collect(),
            dxfs: self.dxfs.clone(),
            external_links: self.external_links.clone(),
            persons: self.persons.clone(),
        }
    }

    /// A copy where the comments, conditional formats, validations and hyperlinks of sheet `i`
    /// follow rows and columns that were inserted or deleted (`m` says where the cells of the
    /// opened file are now). A range grows when rows are inserted inside it and shrinks when some
    /// of its rows are deleted; one whose rows or columns are all deleted is dropped, as Excel
    /// does (a validation that loses every range goes with them). Ranges are cut at the grid's
    /// edge (`rows` x `cols`).
    ///
    /// Comments move with their cells (a deleted cell's comment goes, its VML shape and threaded
    /// comment with it). The formulas of conditional formats and validations, extended ones too,
    /// are rewritten through [`AxisRemap::formula`] (re-anchored when the top-left cell of the area
    /// was deleted); a rule or validation whose formulas refer to cells and cannot be rewritten, or
    /// refer to deleted cells, is dropped. If a part is not understood the sheet's comments or
    /// conditional formats are dropped whole.
    pub fn remap_sheet(&self, i: usize, m: &dyn AxisRemap, rows: u32, cols: u32) -> KeptParts {
        let mut k = self.clone();
        if let Some(s) = k.sheets.get_mut(i) {
            s.remap(m, rows, cols);
        }
        k
    }

    /// A copy where only the conditional formats and validations of sheet `i` go through `m`, like
    /// in [`KeptParts::remap_sheet`] (comments and hyperlinks stay as they are): for a sheet that
    /// stayed while others, which its formulas name, moved.
    pub fn remap_rules(&self, i: usize, m: &dyn AxisRemap, rows: u32, cols: u32) -> KeptParts {
        let mut k = self.clone();
        if let Some(s) = k.sheets.get_mut(i) {
            s.remap_rules(m, rows, cols);
        }
        k
    }

    /// A copy without any conditional format (their rules may refer to sheet names).
    pub fn without_cond_formats(&self) -> KeptParts {
        let mut k = self.clone();
        for s in &mut k.sheets {
            s.cond_formats = None;
            s.ext_formats = Vec::new();
        }
        k
    }

    /// A copy without the conditional formats whose rules mention another sheet (a `!` in a
    /// rule), for a caller that cannot move them ([`KeptParts::remap_rules`]).
    pub fn without_cross_sheet_cond_formats(&self) -> KeptParts {
        let mut k = self.clone();
        for s in &mut k.sheets {
            if s.cond_formats.as_ref().is_some_and(|c| c.contains(&b'!')) {
                s.cond_formats = None;
            }
            s.ext_formats
                .retain(|f| !f.formulas().iter().any(|t| t.contains('!')));
            s.pair_ext_rules();
        }
        k
    }

    /// Whether a sheet has conditional formats or a pivot table that use [`Self::dxfs`].
    pub(crate) fn uses_dxfs(&self) -> bool {
        self.sheets.iter().any(KeptSheet::uses_dxfs)
    }
}

/// Most bytes of conditional formatting kept per sheet; more is dropped (and reported).
pub(crate) const MAX_CF_BYTES: usize = 8 << 20;

/// Most bytes of comments / VML parts kept across the whole workbook; more is dropped (and
/// reported).
pub(crate) const MAX_KEPT_TOTAL: u64 = 64 << 20;

/// Largest image carried over, and all images (with the shapes) of a workbook together.
pub(crate) const MAX_IMAGE: u64 = 64 << 20;
pub(crate) const MAX_IMAGES_TOTAL: u64 = 256 << 20;

/// Deepest element nesting a capture follows before it gives up.
const MAX_CAPTURE_DEPTH: usize = 64;

/// Most attributes of one element that is carried over (the schema's elements have under 30).
/// It also bounds the search for duplicates.
pub(crate) const MAX_ATTRS: usize = 128;

/// Whether `n` is a name without a prefix that XML allows, of ASCII characters: every name of
/// the schemas is.
pub(crate) fn is_name(n: &[u8]) -> bool {
    let start = |c: u8| c.is_ascii_alphabetic() || c == b'_';
    n.first().is_some_and(|c| start(*c))
        && n.iter()
            .all(|c| start(*c) || c.is_ascii_digit() || matches!(c, b'-' | b'.'))
}

/// Elements that can only be worksheet-level siblings, never part of a conditional format:
/// meeting one means the capture ran past its element's end.
pub(crate) const CF_STOP: &[&[u8]] = &[
    b"worksheet",
    b"sheetPr",
    b"dimension",
    b"sheetViews",
    b"sheetFormatPr",
    b"cols",
    b"sheetData",
    b"row",
    b"c",
    b"sheetCalcPr",
    b"sheetProtection",
    b"autoFilter",
    b"mergeCells",
    b"phoneticPr",
    b"conditionalFormatting",
    b"dataValidations",
    b"hyperlinks",
    b"printOptions",
    b"pageMargins",
    b"pageSetup",
    b"headerFooter",
    b"rowBreaks",
    b"colBreaks",
    b"drawing",
    b"legacyDrawing",
    b"tableParts",
    b"protectedRanges",
    b"scenarios",
    b"dataConsolidate",
    b"customSheetViews",
    b"smartTags",
    b"cellWatches",
    b"ignoredErrors",
    b"oleObjects",
    b"controls",
    b"webPublishItems",
    b"picture",
    // Content of worksheet-level extensions (sparklines, x14 conditional formats, slicers, ...).
    b"sparklineGroups",
    b"conditionalFormattings",
    b"slicerList",
];

/// The same for a `<dataValidation>` element: the siblings of the worksheet, which a capture
/// that lost its end tag would run into.
pub(crate) const DV_STOP: &[&[u8]] = &[
    b"worksheet",
    b"sheetPr",
    b"dimension",
    b"sheetViews",
    b"sheetFormatPr",
    b"cols",
    b"sheetData",
    b"row",
    b"c",
    b"sheetCalcPr",
    b"sheetProtection",
    b"autoFilter",
    b"mergeCells",
    b"phoneticPr",
    b"conditionalFormatting",
    b"dataValidation",
    b"dataValidations",
    b"hyperlinks",
    b"printOptions",
    b"pageMargins",
    b"pageSetup",
    b"headerFooter",
    b"rowBreaks",
    b"colBreaks",
    b"drawing",
    b"legacyDrawing",
    b"tableParts",
    b"protectedRanges",
    b"scenarios",
    b"dataConsolidate",
    b"customSheetViews",
    b"smartTags",
    b"cellWatches",
    b"ignoredErrors",
    b"oleObjects",
    b"controls",
    b"webPublishItems",
    b"picture",
    b"sparklineGroups",
    b"conditionalFormattings",
    b"slicerList",
];

/// Most bytes of validations (and of hyperlinks) kept per sheet; more is dropped (and reported).
pub(crate) const MAX_DV_BYTES: usize = 8 << 20;
pub(crate) const MAX_LINK_BYTES: usize = 32 << 20;

/// Parses a captured `<dataValidation>` element (see [`RawCapture`]): its `sqref` becomes
/// ranges, the other attributes and the content are kept as they are. `None` when it has no
/// usable range.
pub(crate) fn parse_validation(raw: &[u8]) -> Option<KeptValidation> {
    let mut r = quick_xml::Reader::from_reader(raw);
    r.config_mut().check_end_names = false;
    let ev = r.read_event().ok()?;
    let (e, empty) = match &ev {
        Event::Start(e) => (e, false),
        Event::Empty(e) => (e, true),
        _ => return None,
    };
    let mut ranges = Vec::new();
    let mut attrs = Vec::new();
    for a in e.attributes().with_checks(false).flatten() {
        let key = String::from_utf8_lossy(a.key.as_ref()).into_owned();
        let val = a.unescape_value().ok()?.into_owned();
        if key == "sqref" {
            ranges = crate::util::parse_sqref(val.as_bytes());
        } else if !attrs.iter().any(|(k, _)| *k == key) {
            attrs.push((key, val));
        }
    }
    if ranges.is_empty() {
        return None;
    }
    let body: &[u8] = if empty {
        &[]
    } else {
        let from = r.buffer_position() as usize;
        let to = raw.len().saturating_sub(b"</dataValidation>".len());
        raw.get(from..to.max(from)).unwrap_or(&[])
    };
    Some(KeptValidation {
        ranges,
        attrs,
        body: Arc::from(body),
    })
}

/// The same for a `<dxf>` element of styles.xml.
pub(crate) const DXF_STOP: &[&[u8]] = &[
    b"styleSheet",
    b"dxfs",
    b"dxf",
    b"numFmts",
    b"fonts",
    b"fills",
    b"borders",
    b"cellStyleXfs",
    b"cellXfs",
    b"cellStyles",
    b"xf",
    b"colors",
    b"tableStyles",
];

/// How a [`RawCapture`] fared after an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Capture {
    /// Needs more events.
    More,
    /// The root element is complete.
    Done,
    /// The input is not what a well-formed element looks like (ended early, mismatched end tag,
    /// ran into a sibling that cannot be nested here, too deep): nothing usable was captured.
    /// The event that said so was NOT consumed; the caller handles it as usual.
    Abort,
}

/// Whether the `<ext>` is the one that names a rule's extended half.
fn has_link_uri(e: &BytesStart<'_>) -> bool {
    e.attributes().with_checks(false).flatten().any(|a| {
        a.key.as_ref() == b"uri"
            && a.value
                .eq_ignore_ascii_case(crate::x14::LINK_URI.as_bytes())
    })
}

/// Re-serialises one XML element subtree from a pull parser without namespace prefixes
/// (element and attribute prefixes and `xmlns` declarations are dropped) and without any
/// `extLst` (extension content is not carried over), but for the id a `<cfRule>` names its
/// extended half by (see [`crate::x14`]), which is written in one fixed form.
///
/// The reader does not check end-tag names, so this does: the output is well-formed or the
/// capture is abandoned.
pub(crate) struct RawCapture {
    pub out: Vec<u8>,
    /// Local names of the open elements (the root first).
    stack: Vec<Vec<u8>>,
    skip: usize,
    limit: usize,
    stop: &'static [&'static [u8]],
    /// Over the limit, or it ended with something no XML may hold: nothing is buffered any more,
    /// only the nesting is followed.
    pub overflow: bool,
    /// It holds something that cannot be written back.
    bad: bool,
    /// Inside the extension that names a rule's extended half.
    in_link: bool,
    /// Text of its `<id>` while that is open, then the id.
    link_text: Option<String>,
    link: Option<String>,
}

impl RawCapture {
    pub fn new(limit: usize, stop: &'static [&'static [u8]]) -> RawCapture {
        RawCapture {
            out: Vec::new(),
            stack: Vec::new(),
            skip: 0,
            limit,
            stop,
            overflow: false,
            bad: false,
            in_link: false,
            link_text: None,
            link: None,
        }
    }

    fn open(&mut self, e: &BytesStart<'_>, empty: bool) {
        if self.overflow {
            return;
        }
        self.out.push(b'<');
        self.out.extend_from_slice(e.local_name().as_ref());
        self.bad |= !is_name(e.local_name().as_ref());
        let mut seen: Vec<&[u8]> = Vec::new();
        for a in e.attributes().with_checks(false).flatten() {
            let k = a.key.0;
            if seen.len() >= MAX_ATTRS {
                self.bad = true;
                break;
            }
            // Twice the same attribute is not well-formed: the first counts.
            if seen.contains(&k) {
                continue;
            }
            seen.push(k);
            // `xml:space` matters (it keeps leading and trailing blanks of `<t>`); every other
            // prefixed attribute and namespace declaration is dropped with its prefix.
            if (k.contains(&b':') && k != b"xml:space") || k.starts_with(b"xmlns") {
                continue;
            }
            self.bad |= k != b"xml:space" && !is_name(k);
            self.out.push(b' ');
            self.out.extend_from_slice(k);
            self.out.extend_from_slice(b"=\"");
            for &b in a.value.iter() {
                match b {
                    b'"' => self.out.extend_from_slice(b"&quot;"),
                    b'<' => self.out.extend_from_slice(b"&lt;"),
                    _ => self.out.push(b),
                }
            }
            self.out.push(b'"');
        }
        self.out.extend_from_slice(if empty { b"/>" } else { b">" });
    }

    /// An element inside an `extLst`, or that itself, ended.
    fn close_skipped(&mut self, name: &[u8]) {
        match name {
            b"id" => {
                if let Some(t) = self.link_text.take() {
                    let t = t.trim();
                    if crate::x14::is_guid(t) {
                        self.link = Some(t.to_string());
                    }
                }
            }
            b"ext" => self.in_link = false,
            _ => {}
        }
        if self.skip == 0 {
            self.in_link = false;
            self.link_text = None;
            let of_rule = self.stack.last().is_some_and(|p| p == b"cfRule");
            if let (Some(id), true, false) = (self.link.take(), of_rule, self.overflow) {
                self.out
                    .extend_from_slice(crate::x14::link_xml(&id).as_bytes());
            }
        }
    }

    fn forbidden(&self, name: &[u8]) -> bool {
        // The root itself is the first element; every later one must not be a stop element.
        !self.stack.is_empty() && self.stop.contains(&name)
    }

    /// Feeds the next event (the first must be the root's start or empty tag).
    pub fn feed(&mut self, ev: &Event<'_>) -> Capture {
        let r = self.feed_inner(ev);
        let bad = self.bad || (r == Capture::Done && !crate::x14::valid_refs(&self.out));
        if (self.out.len() > self.limit || bad) && !self.overflow {
            self.overflow = true;
            self.out = Vec::new();
        }
        r
    }

    fn feed_inner(&mut self, ev: &Event<'_>) -> Capture {
        match ev {
            Event::Eof => Capture::Abort,
            Event::Start(e) => {
                let ln = e.local_name();
                let name = ln.as_ref();
                if self.stack.len() >= MAX_CAPTURE_DEPTH {
                    return Capture::Abort;
                }
                // Checked even inside a skipped extLst: a worksheet-level extension block that an
                // unclosed element ran into must not be swallowed.
                if self.forbidden(name) {
                    return Capture::Abort;
                }
                if self.skip > 0 || (name == b"extLst" && !self.stack.is_empty()) {
                    self.skip += 1;
                    match name {
                        b"ext" => self.in_link = has_link_uri(e),
                        b"id" if self.in_link => self.link_text = Some(String::new()),
                        _ => {}
                    }
                } else {
                    self.open(e, false);
                }
                self.stack.push(name.to_vec());
                Capture::More
            }
            Event::Empty(e) => {
                let ln = e.local_name();
                let name = ln.as_ref();
                if self.forbidden(name) {
                    return Capture::Abort;
                }
                if self.skip == 0 && !(name == b"extLst" && !self.stack.is_empty()) {
                    self.open(e, true);
                }
                if self.stack.is_empty() {
                    Capture::Done
                } else {
                    Capture::More
                }
            }
            Event::End(e) => {
                let ln = e.local_name();
                match self.stack.last() {
                    Some(top) if top.as_slice() == ln.as_ref() => {}
                    _ => return Capture::Abort,
                }
                self.stack.pop();
                if self.skip > 0 {
                    self.skip -= 1;
                    self.close_skipped(ln.as_ref());
                    return Capture::More;
                }
                if !self.overflow {
                    self.out.extend_from_slice(b"</");
                    self.out.extend_from_slice(ln.as_ref());
                    self.out.push(b'>');
                }
                if self.stack.is_empty() {
                    Capture::Done
                } else {
                    Capture::More
                }
            }
            Event::Text(t) if self.link_text.is_some() => {
                if let Some(id) = self.link_text.as_mut() {
                    // An id is short; more is not one.
                    if id.len() < 100 {
                        id.push_str(&String::from_utf8_lossy(t));
                    }
                }
                Capture::More
            }
            Event::Text(t) if self.skip == 0 && !self.overflow => {
                // `>` may stand for itself in text, but not after `]]`.
                for (i, part) in t.split(|b| *b == b'>').enumerate() {
                    if i > 0 {
                        self.out.extend_from_slice(b"&gt;");
                    }
                    self.out.extend_from_slice(part);
                }
                Capture::More
            }
            Event::CData(t) if self.skip == 0 && !self.overflow => {
                let esc = quick_xml::escape::escape(String::from_utf8_lossy(t.as_ref()));
                self.out.extend_from_slice(esc.as_bytes());
                Capture::More
            }
            _ => Capture::More,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quick_xml::Reader;

    fn capture(xml: &str) -> String {
        capture_with(xml, 1 << 20).0
    }

    fn capture_with(xml: &str, limit: usize) -> (String, Capture, bool) {
        let mut r = Reader::from_str(xml);
        r.config_mut().check_end_names = false;
        let mut c = RawCapture::new(limit, CF_STOP);
        let res = loop {
            let ev = r.read_event().expect("xml");
            match c.feed(&ev) {
                Capture::More => {}
                other => break other,
            }
        };
        (String::from_utf8(c.out).expect("utf8"), res, c.overflow)
    }

    #[test]
    fn threads_of_a_copied_sheet_have_ids_of_their_own() {
        let (a, b) = (
            "11111111-2222-4333-8444-555555555555",
            "AAAAAAAA-2222-4333-8444-555555555555",
        );
        let person = "99999999-2222-4333-8444-555555555555";
        let part = |s: String| Arc::from(s.into_bytes());
        let kept = KeptParts {
            sheets: vec![
                KeptSheet::default(),
                KeptSheet {
                    comments: Some(KeptComments {
                        comments: part(format!("<author>tc={{{a}}}</author>")),
                        vml: part("<xml/>".into()),
                        threaded: Some(part(format!(
                            "<threadedComment ref=\"A1\" personId=\"{{{person}}}\" id=\"{{{a}}}\"/>\
                             <threadedComment ref=\"A1\" personId=\"{{{person}}}\" id=\"{{{b}}}\" \
                             parentId=\"{{{a}}}\"/>"
                        ))),
                    }),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let k = kept.with_copies([(1, 3), (1, 4), (9, 5)]);
        assert_eq!(k.sheets.len(), 5);
        let texts = |i: usize| {
            let c = k.sheets[i].comments.clone().unwrap();
            let s = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
            (s(&c.comments), s(&c.threaded.unwrap()))
        };
        let id = |notes: &str| notes[12..48].to_string();
        assert_eq!(id(&texts(1).0), a);
        let mut ids = vec![a.to_string()];
        for i in [3, 4] {
            let (notes, threads) = texts(i);
            let new = id(&notes);
            assert!(!ids.contains(&new), "{new}");
            assert_eq!(threads.matches(&new).count(), 2, "itself and its reply");
            assert_eq!(threads.matches(person).count(), 2);
            assert!(!threads.contains(a) && !threads.contains(b), "{threads}");
            ids.push(new);
        }
        // Saved without some sheet and opened again, the copy's slot is free for another one.
        let saved = KeptParts {
            sheets: vec![k.sheets[1].clone(), k.sheets[3].clone()],
            ..Default::default()
        };
        let again = saved.with_copies([(0, 2), (1, 3)]);
        let mut all: Vec<String> = again
            .sheets
            .iter()
            .flat_map(|s| s.comments.as_ref().unwrap().thread_ids())
            .collect();
        assert_eq!(all.len(), 8);
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 8, "{all:?}");
    }

    #[test]
    fn strips_prefixes_namespaces_and_extensions() {
        let x = r#"<x:cf xmlns:x="u" sqref="A1:B2" xr:uid="{1}"><x:cfRule type="cellIs" operator="between" dxfId="0" priority="1"><x:formula>1&lt;2</x:formula><x:extLst><x:ext><y:id>{9}</y:id></x:ext></x:extLst></x:cfRule><x:cfRule type="x"/></x:cf>"#;
        assert_eq!(
            capture(x),
            r#"<cf sqref="A1:B2"><cfRule type="cellIs" operator="between" dxfId="0" priority="1"><formula>1&lt;2</formula></cfRule><cfRule type="x"/></cf>"#
        );
    }

    #[test]
    fn single_quoted_attribute_with_double_quote_is_escaped() {
        let x =
            "<cf sqref='A1'><cfRule type='expression'><formula a='x\"y'>1</formula></cfRule></cf>";
        assert!(capture(x).contains(r#"a="x&quot;y""#));
    }

    #[test]
    fn mismatched_end_tag_aborts() {
        let (_, r, _) = capture_with("<cf><cfRule><formula>1</fomula></cfRule></cf>", 1 << 20);
        assert_eq!(r, Capture::Abort);
    }

    #[test]
    fn eof_and_sibling_abort() {
        let (_, r, _) = capture_with("<cf><cfRule><formula>1", 1 << 20);
        assert_eq!(r, Capture::Abort);
        let (_, r, _) = capture_with("<cf><cfRule><sheetData/></cf>", 1 << 20);
        assert_eq!(r, Capture::Abort);
        let (_, r, _) = capture_with("<cf><cfRule></cf>", 1 << 20);
        assert_eq!(r, Capture::Abort);
    }

    #[test]
    fn overflow_stops_buffering_but_follows_nesting() {
        let x = format!(
            "<cf><cfRule><formula>{}</formula></cfRule></cf>",
            "1".repeat(500)
        );
        let (out, r, over) = capture_with(&x, 100);
        assert_eq!(r, Capture::Done);
        assert!(over);
        assert!(out.is_empty());
    }

    #[test]
    fn retain_and_drop() {
        let s = KeptSheet {
            comments: None,
            cond_formats: Some(Arc::from(&b"<c/>"[..])),
            ..KeptSheet::default()
        };
        let k = KeptParts {
            sheets: vec![s.clone(), s],
            ..KeptParts::default()
        };
        assert!(k.retain_sheets(|i| i == 1).has_cond_formats(1));
        assert!(!k.retain_sheets(|i| i == 1).has_cond_formats(0));
        assert!(!k.without_cond_formats().uses_dxfs());
        assert!(k.without_cross_sheet_cond_formats().uses_dxfs());
        let x = KeptSheet {
            comments: None,
            cond_formats: Some(Arc::from(&b"<c><f>A!$B$5&gt;0</f></c>"[..])),
            ..KeptSheet::default()
        };
        let k = KeptParts {
            sheets: vec![x],
            ..KeptParts::default()
        };
        assert!(!k.without_cross_sheet_cond_formats().uses_dxfs());
    }

    #[test]
    fn references_are_told_from_constants_and_names() {
        let f = |t: &str| has_references(format!("<formula1>{t}</formula1>").as_bytes());
        for yes in [
            "$A$1:$A$5",
            "A1",
            "Sheet2!$A$1",
            "&apos;My Sheet&apos;!A1",
            "A:A",
            "1:3",
            "[1]Sheet1!A1",
            "OFFSET(A1,0,0)",
            "XFD1048576",
        ] {
            assert!(f(yes), "{yes}");
        }
        for no in [
            "1",
            "10.5",
            "&quot;a,b,c&quot;",
            "&quot;A1,B2&quot;",
            "MyList",
            "my_list.2",
            "TODAY()",
            "LOG10(5)",
            "DATE(2020,1,1)",
            "ROW()&gt;1",
            "",
        ] {
            assert!(!f(no), "{no}");
        }
    }
}
