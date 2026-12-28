//! Streaming, constant-memory XLSX writer.
//!
//! Sheets are streamed from `SheetFeed::for_each_row` straight into deflated ZIP entries; shared
//! strings go to a temp file (deduplicated by exact text up to a fixed memory budget) and are copied into `xl/sharedStrings.xml` at the end. Element order follows
//! the ECMA-376 schema so Excel opens the file without a repair prompt.
use crate::book::line_name;
use crate::color::rgb_attrs;
use crate::keep::{KeptParts, KeptSheet};
use crate::lines::{self, LineFormat, Lines};
use crate::opc::zip_err;
use crate::shift::{restore_xlfn, strip_xlfn};
use crate::util::{
    push_col_name, push_number, push_ooxml_text, push_xml_attr, truncate_utf16, utf16_len,
};
use crate::zipout::{EntryOpts, ZipOut};
use crate::{WriteBook, WriteOptions};
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vg_core::{
    Cancel, CellRange, CellXf, Col, CoreError, DateSystem, ErrorKind, FontEffects, HAlign, KeptXf,
    ListObject, OutCell, Raw, Result, Row, SheetFeed, SheetState, StyleId, StyleSheet, TableSource,
    Underline, VAlign, DEFAULT_FONT_HALF_PTS, MAX_CELL_CHARS, MAX_COLS_XLSX, MAX_ROWS_XLSX,
};

/// What a successful write produced.
#[derive(Clone, Debug, Default)]
pub struct WriteReport {
    /// Non-fatal changes made to the data (truncated strings, NaN numbers, dropped columns ...).
    pub warnings: Vec<String>,
    /// Final names of the sheets written, in order (split sheets included).
    pub sheets: Vec<String>,
    /// Data rows written (header rows excluded).
    pub rows: u64,
    /// Non-empty cells written (header cells included).
    pub cells: u64,
}

impl Default for WriteOptions {
    fn default() -> Self {
        WriteOptions {
            full_calc_on_load: true,
            date_system: DateSystem::Y1900,
            split_over_limit: false,
            max_rows: MAX_ROWS_XLSX,
            active: None,
        }
    }
}

const MAX_WARNINGS: usize = 50;
const FLUSH_AT: usize = 1 << 16;
/// Memory budget for the shared-string dedupe map (text bytes plus per-entry overhead). Past it,
/// new strings are still written but no longer deduplicated, keeping memory bounded.
const SST_DEDUPE_BYTES: usize = 192 << 20;
/// Estimated per-entry cost of the dedupe map beyond the text itself (box, index, table slot).
const SST_ENTRY_OVERHEAD: usize = 40;
const NS_MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
/// Relationship types and content types of threaded comments and their persons part.
const NS_THREADED_REL: &str =
    "http://schemas.microsoft.com/office/2017/10/relationships/threadedComment";
const NS_PERSON_REL: &str = "http://schemas.microsoft.com/office/2017/10/relationships/person";
const CT_THREADED: &str = "application/vnd.ms-excel.threadedcomments+xml";
const CT_PERSON: &str = "application/vnd.ms-excel.person+xml";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
/// `xl/metadata.xml` exactly as Excel writes it for dynamic arrays: one `XLDAPR` metadata type,
/// one future-metadata record (`fDynamic="1"`) and one cell-metadata record pointing at it
/// (cells reference it with `cm="1"`).
const METADATA_XML: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n",
    "<metadata xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" ",
    "xmlns:xda=\"http://schemas.microsoft.com/office/spreadsheetml/2017/dynamicarray\">",
    "<metadataTypes count=\"1\"><metadataType name=\"XLDAPR\" minSupportedVersion=\"120000\" ",
    "copy=\"1\" pasteAll=\"1\" pasteValues=\"1\" merge=\"1\" splitFirst=\"1\" rowColShift=\"1\" ",
    "clearFormats=\"1\" clearComments=\"1\" assign=\"1\" coerce=\"1\" cellMeta=\"1\"/></metadataTypes>",
    "<futureMetadata name=\"XLDAPR\" count=\"1\"><bk><extLst>",
    "<ext uri=\"{bdbb8cdc-fa1e-496e-a857-3c3f30c029c3}\" ",
    "xmlns:xda=\"http://schemas.microsoft.com/office/spreadsheetml/2017/dynamicarray\">",
    "<xda:dynamicArrayProperties fDynamic=\"1\" fCollapsed=\"0\"/></ext></extLst></bk></futureMetadata>",
    "<cellMetadata count=\"1\"><bk><rc t=\"1\" v=\"0\"/></bk></cellMetadata></metadata>"
);
const XML_DECL: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";

/// Sanitises a sheet name to Excel's rules: at most 31 characters, none of `[ ] : * ? / \`,
/// no leading/trailing apostrophe, not empty, not the reserved name "History".
pub fn sanitize_sheet_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| match c {
            '[' | ']' | ':' | '*' | '?' | '/' | '\\' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    s = s.trim_matches('\'').to_string();
    if s.trim().is_empty() {
        s = "Sheet".to_string();
    }
    if s.eq_ignore_ascii_case("history") {
        s.push('_');
    }
    truncate_utf16(&s, 31).trim_end_matches('\'').to_string()
}

/// Returns a name not in `taken` (case-insensitive) by appending " (2)", " (3)" ... and records it.
fn unique_name(base: &str, taken: &mut FxHashSet<String>) -> String {
    let base = sanitize_sheet_name(base);
    if taken.insert(base.to_lowercase()) {
        return base;
    }
    for k in 2u32.. {
        let suffix = format!(" ({k})");
        let room = 31 - suffix.len();
        let cand = format!("{}{}", truncate_utf16(&base, room), suffix);
        if taken.insert(cand.to_lowercase()) {
            return cand;
        }
    }
    unreachable!("u32 range of suffixes exhausted")
}

/// The feed the workbook opens on: the one asked for, or else the first, that is visible.
fn active_feed(book: &WriteBook<'_>, opts: &WriteOptions) -> usize {
    let shown = |f: &dyn SheetFeed| f.state() == SheetState::Visible;
    opts.active
        .filter(|&i| book.sheets.get(i).is_some_and(|f| shown(*f)))
        .or_else(|| book.sheets.iter().position(|f| shown(*f)))
        .unwrap_or(0)
}

/// The names the writer gives sheets called `names`: valid for Excel and unique.
pub fn written_sheet_names(names: &[String]) -> Vec<String> {
    let mut taken = FxHashSet::default();
    names.iter().map(|n| unique_name(n, &mut taken)).collect()
}

/// Name for the k-th (k >= 2) continuation sheet of `base`: "Base (k)", cut so that it fits the
/// 31 characters of a sheet name, and recorded in `taken`. A number whose name another sheet
/// (or an earlier part) already has is skipped: parts of "Big" next to a sheet "Big (2)" are
/// "Big (3)", "Big (4)", ...
fn split_name(base: &str, k: u32, taken: &mut FxHashSet<String>) -> String {
    for n in k.. {
        let suffix = format!(" ({n})");
        let cand = format!("{}{}", truncate_utf16(base, 31 - suffix.len()), suffix);
        if taken.insert(cand.to_lowercase()) {
            return cand;
        }
    }
    unreachable!("u32 range of suffixes exhausted")
}

/// Adapts any `TableSource` (for example an [`crate::XlsxSheet`]) into a `SheetFeed`, carrying
/// values, formulas and styles. The table's header (if `has_header`) becomes the bold header row.
/// Used by the `roundtrip` example and conformance tests; vg-doc has its own overlay-aware feed.
pub struct TableFeed<'a> {
    table: &'a dyn TableSource,
    name: String,
}

impl<'a> TableFeed<'a> {
    pub fn new(table: &'a dyn TableSource, name: impl Into<String>) -> Self {
        TableFeed {
            table,
            name: name.into(),
        }
    }
}

impl SheetFeed for TableFeed<'_> {
    fn name(&self) -> &str {
        &self.name
    }
    fn cols(&self) -> Col {
        self.table.info().cols
    }
    fn rows(&self) -> u64 {
        self.table.info().rows
    }
    fn header(&self) -> Option<Vec<String>> {
        let info = self.table.info();
        info.has_header.then(|| {
            (0..info.cols)
                .map(|c| self.table.header(c).into_owned())
                .collect()
        })
    }
    fn merges(&self) -> Vec<CellRange> {
        self.table.merges()
    }
    fn col_styles(&self) -> Vec<(Col, Col, StyleId)> {
        self.table.col_styles()
    }
    fn row_styles(&self) -> Vec<(Row, StyleId)> {
        self.table.row_styles()
    }
    fn for_each_row(
        &self,
        cancel: &Cancel,
        f: &mut dyn FnMut(vg_core::Row, &[OutCell<'_>]),
    ) -> Result<()> {
        let info = self.table.info();
        let step = 4096;
        let mut start = 0;
        while start < info.rows {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let end = (start + step).min(info.rows);
            self.table.read(start..end, 0..info.cols, &mut |r, cells| {
                let out: Vec<OutCell<'_>> = cells
                    .iter()
                    .enumerate()
                    .map(|(c, v)| {
                        let formula = self
                            .table
                            .formula(r, c as Col)
                            .map(|f| Cow::Owned(f.into_owned()));
                        let formula_present = formula.is_some();
                        OutCell {
                            value: v.clone(),
                            formula,
                            style: self.table.style(r, c as Col),
                            array: if formula_present {
                                self.table.array_formula(r, c as Col)
                            } else {
                                None
                            },
                        }
                    })
                    .collect();
                f(r, &out);
            })?;
            start = end;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Styles
// ---------------------------------------------------------------------------------------------

/// Font identity: bold, italic, underline, strike, size (half-points), colour, name.
/// Bold, italic, underline, strike, size, the attributes of the colour, name, effects.
type FontKey = (
    bool,
    bool,
    Underline,
    bool,
    u16,
    Option<Arc<str>>,
    Arc<str>,
    FontEffects,
);
/// Cell format identity: numFmt, font, fill, border (indices into the output tables) and the
/// attributes and content of the `<xf>` element for its alignment and protection.
type XfKey = (u32, u32, u32, u32, Arc<str>);

/// The font every workbook starts with (font 0): what `CellXf`'s default size and name mean.
const DEFAULT_FONT_NAME: &str = "Calibri";

/// Excel limits font names to 31 characters (longer ones make the file need repair).
fn clamp_font_name(n: &str) -> Arc<str> {
    Arc::from(n.chars().take(31).collect::<String>())
}

struct StyleOut {
    /// Custom number formats in use: output id and code, each code once.
    numfmts: Vec<(u32, Arc<str>)>,
    /// All custom number formats of the document by their id there.
    codes: FxHashMap<u32, Arc<str>>,
    fonts: Vec<FontKey>,
    /// `<fill>` elements, after the first two, and `<border>` elements.
    fills: Vec<Arc<str>>,
    borders: Vec<Arc<str>>,
    xfs: Vec<XfKey>,
    /// Output format of each style id, filled on first use: only the formats the sheets
    /// refer to are written (a document may hold thousands it never shows).
    map: Vec<Option<u32>>,
    /// The same for ids far past the end of `map`.
    far: FxHashMap<StyleId, u32>,
    src: Vec<CellXf>,
    live: Option<Arc<dyn vg_core::StyleLookup>>,
    header_xf: u32,
    /// Carried-over `<dxf>` elements (conditional formats refer to them by index).
    dxfs: Arc<Vec<Vec<u8>>>,
    /// Document number-format id -> output id, filled on first use.
    id_map: FxHashMap<u32, u32>,
    default_name: Arc<str>,
    default_half: u16,
    xf_index: FxHashMap<XfKey, u32>,
    font_index: FxHashMap<FontKey, u32>,
    fill_index: FxHashMap<Arc<str>, u32>,
    border_index: FxHashMap<Arc<str>, u32>,
    /// The `<colors>` element of the opened file.
    colors: Option<Arc<[u8]>>,
}

/// The index of `key` in `list`, added when new.
fn index_of<K: Clone + Eq + std::hash::Hash>(
    list: &mut Vec<K>,
    index: &mut FxHashMap<K, u32>,
    key: K,
) -> u32 {
    if let Some(&i) = index.get(&key) {
        return i;
    }
    let i = list.len() as u32;
    list.push(key.clone());
    index.insert(key, i);
    i
}

/// The `<border>` element of a format.
fn border_xml(xf: &CellXf, kept: &KeptXf) -> Arc<str> {
    let mut o = String::from("<border");
    if let Some(d) = &kept.diagonal {
        for (on, name) in [(d.up, "diagonalUp"), (d.down, "diagonalDown")] {
            if on {
                o.push_str(&format!(" {name}=\"1\""));
            }
        }
    }
    o.push('>');
    let b = &xf.borders;
    let edges = [
        ("left", &b.left),
        ("right", &b.right),
        ("top", &b.top),
        ("bottom", &b.bottom),
    ];
    for ((tag, e), kept) in edges.into_iter().zip(&kept.edges) {
        if e.is_none() {
            o.push_str(&format!("<{tag}/>"));
            continue;
        }
        let kept = kept.as_ref().filter(|k| k.read_as == *e);
        let style = kept.map_or_else(|| line_name(e.style), |k| k.style);
        let color = match (kept.and_then(|k| k.color.as_deref()), e.color) {
            (Some(c), _) => c.to_string(),
            (None, Some(c)) => rgb_attrs(c),
            (None, None) => "auto=\"1\"".to_string(),
        };
        o.push_str(&format!(
            "<{tag} style=\"{style}\"><color {color}/></{tag}>"
        ));
    }
    match &kept.diagonal {
        Some(d) => {
            let color = d.color.as_deref().unwrap_or("auto=\"1\"");
            let style = d.style;
            o.push_str(&format!(
                "<diagonal style=\"{style}\"><color {color}/></diagonal>"
            ));
        }
        None => o.push_str("<diagonal/>"),
    }
    o.push_str("</border>");
    o.into()
}

/// The rest of the `<xf>` element of a format after its indices: alignment and protection.
fn xf_tail(xf: &CellXf, kept: &KeptXf) -> Arc<str> {
    let h = match (kept.halign, xf.halign) {
        (Some((read_as, h)), now) if read_as == now => Some(h),
        (_, HAlign::General) => None,
        (_, HAlign::Left) => Some("left"),
        (_, HAlign::Center) => Some("center"),
        (_, HAlign::Right) => Some("right"),
    };
    let v = match (kept.valign, xf.valign) {
        (Some((read_as, v)), now) if read_as == now => Some(v),
        (_, VAlign::Bottom) => None,
        (_, VAlign::Top) => Some("top"),
        (_, VAlign::Center) => Some("center"),
    };
    let number = |n: u8| (n != 0).then(|| n.to_string());
    let flag = |f: bool| f.then(|| "1".to_string());
    let mut align = String::new();
    for (name, value) in [
        ("horizontal", h.map(str::to_string)),
        ("vertical", v.map(str::to_string)),
        ("textRotation", number(kept.rotation)),
        ("wrapText", flag(xf.wrap)),
        ("indent", number(xf.indent)),
        ("justifyLastLine", flag(kept.justify_last_line)),
        ("shrinkToFit", flag(kept.shrink)),
        ("readingOrder", number(kept.reading_order)),
    ] {
        if let Some(v) = value {
            align.push_str(&format!(" {name}=\"{v}\""));
        }
    }
    let mut protect = String::new();
    if kept.unlocked {
        protect.push_str(" locked=\"0\"");
    }
    if kept.formula_hidden {
        protect.push_str(" hidden=\"1\"");
    }
    let (mut attrs, mut children) = (String::new(), String::new());
    if !align.is_empty() {
        attrs.push_str(" applyAlignment=\"1\"");
        children.push_str(&format!("<alignment{align}/>"));
    }
    if !protect.is_empty() {
        attrs.push_str(" applyProtection=\"1\"");
        children.push_str(&format!("<protection{protect}/>"));
    }
    if children.is_empty() {
        "/>".into()
    } else {
        format!("{attrs}>{children}</xf>").into()
    }
}

/// Most cell formats Excel opens without repairing the file.
const MAX_XFS_XLSX: usize = 64_000;

impl StyleOut {
    fn build(st: &StyleSheet) -> StyleOut {
        let codes = st.custom_numfmts.iter().cloned().collect();
        // The file's own default font (say Arial 10) stays font 0.
        let (default_name, default_half): (Arc<str>, u16) = match &st.default_font {
            Some((n, h)) => (clamp_font_name(n), *h),
            None => (Arc::from(DEFAULT_FONT_NAME), DEFAULT_FONT_HALF_PTS),
        };
        let font0: FontKey = (
            false,
            false,
            Underline::None,
            false,
            default_half,
            None,
            default_name.clone(),
            FontEffects::default(),
        );
        let plain = (CellXf::default(), KeptXf::default());
        let border0 = border_xml(&plain.0, &plain.1);
        let xf0: XfKey = (0, 0, 0, 0, xf_tail(&plain.0, &plain.1));
        let mut s = StyleOut {
            numfmts: Vec::new(),
            codes,
            fonts: vec![font0.clone()],
            fills: Vec::new(),
            borders: vec![border0.clone()],
            xfs: vec![xf0.clone()],
            map: vec![None; st.xfs.len()],
            far: FxHashMap::default(),
            src: st.xfs.clone(),
            live: st.live.clone(),
            header_xf: 0,
            dxfs: Arc::default(),
            id_map: FxHashMap::default(),
            default_name,
            default_half,
            xf_index: FxHashMap::default(),
            font_index: FxHashMap::default(),
            fill_index: FxHashMap::default(),
            border_index: FxHashMap::default(),
            colors: st.colors.clone(),
        };
        s.xf_index.insert(xf0, 0);
        s.font_index.insert(font0, 0);
        s.border_index.insert(border0, 0);
        let mut header = st.xfs.first().cloned().unwrap_or_default();
        header.bold = true;
        s.header_xf = s.intern(&header);
        s
    }

    /// The output id of the document's number format `id`, added to the table when new.
    fn numfmt(&mut self, id: u32) -> u32 {
        if let Some(&o) = self.id_map.get(&id) {
            return o;
        }
        let Some(code) = self.codes.get(&id).cloned() else {
            return if id < 164 { id } else { 0 };
        };
        let out = self.custom_numfmt(&code);
        self.id_map.insert(id, out);
        out
    }

    /// The output id of the custom format `code`, added to the table when new.
    fn custom_numfmt(&mut self, code: &str) -> u32 {
        match self.numfmts.iter().find(|(_, c)| &**c == code) {
            Some((id, _)) => *id,
            None => {
                let id = 164 + self.numfmts.len() as u32;
                self.numfmts.push((id, code.into()));
                id
            }
        }
    }

    /// The output id of the number format `code`, added to the table when new.
    fn numfmt_id(&mut self, code: &str) -> u32 {
        let builtin = (0..50).find(|&i| vg_numfmt::Format::builtin(i) == Some(code));
        if let Some(id) = builtin {
            return id;
        }
        self.custom_numfmt(code)
    }

    /// The output format for `xf`, added to the tables when new.
    fn intern(&mut self, xf: &CellXf) -> u32 {
        let numfmt = self.numfmt(xf.numfmt_id);
        let plain = KeptXf::default();
        let kept = xf.kept.as_deref().unwrap_or(&plain);
        let kept_color = kept
            .font_color
            .as_ref()
            .filter(|(c, _)| *c == xf.font_color);
        let fk: FontKey = (
            xf.bold,
            xf.italic,
            xf.underline,
            xf.strike,
            if xf.font_size == 0 {
                self.default_half
            } else {
                xf.font_size
            },
            match kept_color {
                Some((_, attrs)) => Some(attrs.clone()),
                None => xf.font_color.map(|c| rgb_attrs(c).into()),
            },
            xf.font_name
                .as_deref()
                .map(clamp_font_name)
                .unwrap_or_else(|| self.default_name.clone()),
            kept.font_effects,
        );
        let font = index_of(&mut self.fonts, &mut self.font_index, fk);
        let kept_fill = kept.fill.as_ref().filter(|(c, _)| *c == xf.fill);
        let fill = match (kept_fill, xf.fill) {
            (Some((_, x)), _) => Some(x.clone()),
            (None, Some(c)) => Some(Arc::from(format!(
                "<fill><patternFill patternType=\"solid\"><fgColor {}/><bgColor indexed=\"64\"/></patternFill></fill>",
                rgb_attrs(c)
            ))),
            (None, None) => None,
        };
        // After the two fills every workbook starts with.
        let fill = fill.map_or(0, |x| {
            2 + index_of(&mut self.fills, &mut self.fill_index, x)
        });
        let border = border_xml(xf, kept);
        let border = index_of(&mut self.borders, &mut self.border_index, border);
        let key = (numfmt, font, fill, border, xf_tail(xf, kept));
        index_of(&mut self.xfs, &mut self.xf_index, key)
    }

    /// The output format of style `id` (added on first use).
    fn get(&mut self, id: StyleId) -> u32 {
        if id as usize >= self.map.len() {
            if let Some(&o) = self.far.get(&id) {
                return o;
            }
            // A format the document made after the sheet was copied.
            let Some(xf) = self.live.as_ref().and_then(|l| l.xf(id)) else {
                return 0;
            };
            // Ids need not follow each other: far ones get no table up to them.
            if id as usize - self.map.len() > MAX_XFS_XLSX {
                let o = self.intern(&xf);
                self.far.insert(id, o);
                return o;
            }
            self.map.resize(id as usize + 1, None);
            self.src.resize(id as usize + 1, CellXf::default());
            self.src[id as usize] = xf;
        }
        match self.map.get(id as usize).copied() {
            Some(Some(o)) => o,
            Some(None) => {
                let xf = self.src[id as usize].clone();
                let o = self.intern(&xf);
                self.map[id as usize] = Some(o);
                o
            }
            None => 0,
        }
    }

    fn xml(&self) -> Vec<u8> {
        let mut o = Vec::with_capacity(4096);
        o.extend_from_slice(XML_DECL.as_bytes());
        o.extend_from_slice(format!("<styleSheet xmlns=\"{NS_MAIN}\">").as_bytes());
        if !self.numfmts.is_empty() {
            o.extend_from_slice(format!("<numFmts count=\"{}\">", self.numfmts.len()).as_bytes());
            for (id, code) in &self.numfmts {
                o.extend_from_slice(format!("<numFmt numFmtId=\"{id}\" formatCode=\"").as_bytes());
                push_xml_attr(&mut o, code);
                o.extend_from_slice(b"\"/>");
            }
            o.extend_from_slice(b"</numFmts>");
        }
        o.extend_from_slice(format!("<fonts count=\"{}\">", self.fonts.len()).as_bytes());
        for (b, i, u, strike, half, color, name, effects) in &self.fonts {
            // CT_Font order: b, i, strike, outline, shadow, u, vertAlign, sz, color, name, family.
            o.extend_from_slice(b"<font>");
            if *b {
                o.extend_from_slice(b"<b/>");
            }
            if *i {
                o.extend_from_slice(b"<i/>");
            }
            if *strike {
                o.extend_from_slice(b"<strike/>");
            }
            if effects.outline {
                o.extend_from_slice(b"<outline/>");
            }
            if effects.shadow {
                o.extend_from_slice(b"<shadow/>");
            }
            match u {
                Underline::None => {}
                Underline::Single if effects.accounting_underline => {
                    o.extend_from_slice(b"<u val=\"singleAccounting\"/>")
                }
                Underline::Double if effects.accounting_underline => {
                    o.extend_from_slice(b"<u val=\"doubleAccounting\"/>")
                }
                Underline::Single => o.extend_from_slice(b"<u/>"),
                Underline::Double => o.extend_from_slice(b"<u val=\"double\"/>"),
            }
            if let Some(v) = effects.vert_align {
                o.extend_from_slice(format!("<vertAlign val=\"{v}\"/>").as_bytes());
            }
            o.extend_from_slice(format!("<sz val=\"{}", half / 2).as_bytes());
            if half % 2 == 1 {
                o.extend_from_slice(b".5");
            }
            o.extend_from_slice(b"\"/>");
            if let Some(c) = color {
                o.extend_from_slice(format!("<color {c}/>").as_bytes());
            }
            o.extend_from_slice(b"<name val=\"");
            push_xml_attr(&mut o, name);
            o.extend_from_slice(b"\"/><family val=\"2\"/></font>");
        }
        o.extend_from_slice(b"</fonts>");
        o.extend_from_slice(format!("<fills count=\"{}\">", self.fills.len() + 2).as_bytes());
        o.extend_from_slice(
            b"<fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill>",
        );
        for f in &self.fills {
            o.extend_from_slice(f.as_bytes());
        }
        o.extend_from_slice(b"</fills>");
        o.extend_from_slice(format!("<borders count=\"{}\">", self.borders.len()).as_bytes());
        for b in &self.borders {
            o.extend_from_slice(b.as_bytes());
        }
        o.extend_from_slice(b"</borders>");
        o.extend_from_slice(b"<cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>");
        o.extend_from_slice(format!("<cellXfs count=\"{}\">", self.xfs.len()).as_bytes());
        for (numfmt, font, fill, border, tail) in &self.xfs {
            o.extend_from_slice(
                format!("<xf numFmtId=\"{numfmt}\" fontId=\"{font}\" fillId=\"{fill}\" borderId=\"{border}\" xfId=\"0\"")
                    .as_bytes(),
            );
            if *numfmt != 0 {
                o.extend_from_slice(b" applyNumberFormat=\"1\"");
            }
            if *font != 0 {
                o.extend_from_slice(b" applyFont=\"1\"");
            }
            if *fill != 0 {
                o.extend_from_slice(b" applyFill=\"1\"");
            }
            if *border != 0 {
                o.extend_from_slice(b" applyBorder=\"1\"");
            }
            o.extend_from_slice(tail.as_bytes());
        }
        o.extend_from_slice(b"</cellXfs>");
        o.extend_from_slice(b"<cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles>");
        if self.dxfs.is_empty() {
            o.extend_from_slice(b"<dxfs count=\"0\"/>");
        } else {
            o.extend_from_slice(format!("<dxfs count=\"{}\">", self.dxfs.len()).as_bytes());
            for d in self.dxfs.iter() {
                o.extend_from_slice(d);
            }
            o.extend_from_slice(b"</dxfs>");
        }
        o.extend_from_slice(b"<tableStyles count=\"0\"/>");
        o.extend_from_slice(self.colors.as_deref().unwrap_or_default());
        o.extend_from_slice(b"</styleSheet>");
        o
    }
}

// ---------------------------------------------------------------------------------------------
// Shared strings
// ---------------------------------------------------------------------------------------------

struct Sst {
    file: BufWriter<File>,
    /// Exact text -> index. Keys are compared in full, so distinct strings never share an index.
    map: FxHashMap<Box<str>, u32>,
    /// Approximate heap bytes held by `map`; deduplication stops past [`SST_DEDUPE_BYTES`].
    map_bytes: usize,
    /// Rich-text items (inner XML of the `<si>`) -> index, kept in full (the number of rich
    /// items is bounded at read time, see `crate::rich`).
    rich: FxHashMap<Box<str>, u32>,
    unique: u32,
    count: u64,
}

impl Sst {
    fn new(dir: Option<&Path>) -> io::Result<Sst> {
        let f = match dir.map(tempfile::tempfile_in) {
            Some(Ok(f)) => f,
            _ => tempfile::tempfile()?,
        };
        Ok(Sst {
            file: BufWriter::with_capacity(1 << 16, f),
            map: FxHashMap::default(),
            map_bytes: 0,
            rich: FxHashMap::default(),
            unique: 0,
            count: 0,
        })
    }

    /// Adds the shared-string item made of the formatted runs `runs` (inner XML of `<si>`).
    fn add_rich(&mut self, runs: &str) -> io::Result<u32> {
        self.count += 1;
        if let Some(&i) = self.rich.get(runs) {
            return Ok(i);
        }
        let id = self.unique;
        self.unique += 1;
        if self.rich.len() < crate::rich::MAX_ENTRIES {
            self.rich.insert(runs.into(), id);
        }
        self.file.write_all(b"<si>")?;
        self.file.write_all(runs.as_bytes())?;
        self.file.write_all(b"</si>")?;
        Ok(id)
    }

    fn add(&mut self, s: &str) -> io::Result<u32> {
        self.count += 1;
        if let Some(&i) = self.map.get(s) {
            return Ok(i);
        }
        let id = self.unique;
        let cost = s.len() + SST_ENTRY_OVERHEAD;
        if self.map_bytes + cost <= SST_DEDUPE_BYTES {
            self.map_bytes += cost;
            self.map.insert(s.into(), id);
        }
        self.unique += 1;
        let mut b = Vec::with_capacity(s.len() + 32);
        b.extend_from_slice(b"<si>");
        push_t(&mut b, s);
        b.extend_from_slice(b"</si>");
        self.file.write_all(&b)?;
        Ok(id)
    }
}

/// `<t>` element with `xml:space="preserve"` when the text has leading/trailing whitespace.
fn push_t(b: &mut Vec<u8>, s: &str) {
    let ws = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r');
    if s.starts_with(ws) || s.ends_with(ws) {
        b.extend_from_slice(b"<t xml:space=\"preserve\">");
    } else {
        b.extend_from_slice(b"<t>");
    }
    push_ooxml_text(b, s);
    b.extend_from_slice(b"</t>");
}

// ---------------------------------------------------------------------------------------------
// Writer state
// ---------------------------------------------------------------------------------------------

struct SheetOut {
    name: String,
    /// Index into the source `WriteBook::sheets`.
    feed: usize,
}

struct Writer<'a> {
    zip: ZipOut,
    buf: Vec<u8>,
    sst: Sst,
    styles: StyleOut,
    report: WriteReport,
    warn_more: usize,
    sheets: Vec<SheetOut>,
    taken: FxHashSet<String>,
    col_names: Vec<Vec<u8>>,
    opts: &'a WriteOptions,
    /// The feed the workbook opens on: visible, unless none is.
    active_feed: usize,
    // current part
    part_rows: u64,
    header: Option<Vec<String>>,
    base_name: String,
    part_no: u32,
    feed_idx: usize,
    feed_rows: u64,
    feed_cols: Col,
    widths: Vec<Option<f32>>,
    /// Merged ranges of the current feed (valid, disjoint, sorted by first row/column).
    merges: Vec<CellRange>,
    /// Whole-column styles (output xf ids; sorted, disjoint) and whole-row styles (feed row,
    /// output xf id; ascending) of the current feed.
    col_styles: Vec<(Col, Col, u32)>,
    row_styles: Vec<(Row, u32)>,
    /// Next entry of `row_styles` not written yet.
    rs_pos: usize,
    /// The rows of the part that have a height, are hidden or are grouped.
    lines: Lines,
    done_rows: u64,
    total_rows: u64,
    /// Some cell carries `cm="1"`: `xl/metadata.xml` must be written.
    uses_dynamic: bool,
    /// Excel tables of the current feed (validated; header names fixed as the rows go by).
    feed_tables: Vec<ListObject>,
    /// Table names written so far, and the workbook's defined names (upper-case; a table
    /// name must differ from both).
    table_names: FxHashSet<String>,
    defined_names: FxHashSet<String>,
    /// Table parts to write: (sheet part number, relationship number in that sheet, table
    /// id, XML).
    table_parts: Vec<(usize, usize, usize, Vec<u8>)>,
    /// External hyperlink targets: (sheet part number, relationship number in that sheet, target).
    link_rels: Vec<(usize, usize, String)>,
    /// Comments and conditional formats to carry over (see `WriteBook::keep`).
    keep: Option<&'a KeptParts>,
    /// Output sheet numbers (1-based) written with legacy comments.
    commented: Vec<(usize, usize)>,
    /// Sheet part numbers that got a threaded-comments part.
    threaded: Vec<usize>,
    /// Drawings with charts: (sheet part number, relationship number in that sheet, parts).
    drawings: Vec<(usize, usize, crate::chart::DrawingOut)>,
    /// Chart parts numbered so far.
    chart_count: usize,
    /// Sheets with pivot tables: (sheet part number, first free relationship number, feed).
    pivot_sheets: Vec<(usize, usize, usize)>,
    /// The feed being written when it may hold rich text, and the feed's number of the row
    /// being written (None: write plain text, e.g. for a table header row).
    rich_feed: Option<&'a dyn SheetFeed>,
    rich_row: Option<u64>,
}

/// Entry options: `est_bytes` is the expected uncompressed size (ZIP64 fields and parallel
/// compression are chosen from it; see `zipout`).
fn opts_for(est_bytes: u64) -> EntryOpts {
    EntryOpts { est_bytes }
}

impl Writer<'_> {
    fn warn(&mut self, w: String) {
        if self.report.warnings.len() < MAX_WARNINGS {
            self.report.warnings.push(w);
        } else {
            self.warn_more += 1;
        }
    }

    fn flush(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            self.zip.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn col_name(&mut self, c: Col) -> &[u8] {
        while self.col_names.len() <= c as usize {
            let mut v = Vec::with_capacity(3);
            push_col_name(&mut v, self.col_names.len() as Col);
            self.col_names.push(v);
        }
        &self.col_names[c as usize]
    }

    fn header_rows(&self) -> u64 {
        self.header.is_some() as u64
    }

    /// Data rows a part holds: the sheet limit less the repeated header row.
    fn cap(&self) -> u64 {
        self.opts.max_rows.clamp(2, MAX_ROWS_XLSX) - self.header_rows()
    }

    /// Starts sheet part for the current feed (part_no 1 = first).
    fn begin_part(&mut self) -> Result<()> {
        let name = if self.part_no == 1 {
            self.base_name.clone()
        } else {
            split_name(&self.base_name, self.part_no, &mut self.taken)
        };
        self.sheets.push(SheetOut {
            name,
            feed: self.feed_idx,
        });
        let n = self.sheets.len();
        let remaining = self
            .feed_rows
            .saturating_sub((self.part_no as u64 - 1) * self.cap());
        let rows_here = remaining.min(self.cap()) + self.header_rows();
        let cols = self.feed_cols.clamp(1, MAX_COLS_XLSX);
        let est = rows_here.saturating_mul(cols as u64).saturating_mul(48);
        self.zip
            .start_file(format!("xl/worksheets/sheet{n}.xml"), opts_for(est))
            .map_err(zip_err)?;
        self.part_rows = 0;
        let mut b = std::mem::take(&mut self.buf);
        b.extend_from_slice(XML_DECL.as_bytes());
        b.extend_from_slice(
            format!("<worksheet xmlns=\"{NS_MAIN}\" xmlns:r=\"{NS_R}\">").as_bytes(),
        );
        let layout = self.layout_for_part();
        layout.write_properties(&mut b);
        b.extend_from_slice(b"<dimension ref=\"A1");
        if rows_here > 0 && self.feed_cols > 0 && (rows_here > 1 || self.feed_cols > 1) {
            b.push(b':');
            b.extend_from_slice(self.col_name(cols - 1).to_vec().as_slice());
            b.extend_from_slice(itoa::Buffer::new().format(rows_here).as_bytes());
        }
        b.extend_from_slice(b"\"/>");
        // sheetViews
        b.extend_from_slice(b"<sheetViews><sheetView");
        // The tab the workbook opens on, and only that one: Excel edits selected sheets together.
        if self.part_no == 1 && self.feed_idx == self.active_feed {
            b.extend_from_slice(b" tabSelected=\"1\"");
        }
        b.extend_from_slice(layout.view_attrs().as_bytes());
        let (at, pane) = layout.pane();
        b.extend_from_slice(at.as_bytes());
        b.extend_from_slice(b" workbookViewId=\"0\"");
        if self.header.is_some() {
            b.extend_from_slice(
                b"><pane ySplit=\"1\" topLeftCell=\"A2\" activePane=\"bottomLeft\" state=\"frozen\"/><selection pane=\"bottomLeft\" activeCell=\"A2\" sqref=\"A2\"/></sheetView>",
            );
        } else if pane.is_empty() {
            b.extend_from_slice(b"/>");
        } else {
            b.extend_from_slice(format!(">{pane}</sheetView>").as_bytes());
        }
        b.extend_from_slice(
            format!("</sheetViews><sheetFormatPr{}/>", layout.format_attrs()).as_bytes(),
        );
        self.lines = Lines::new(layout.rows().clone());
        // cols: per-column widths and whole-column styles. A width gets its own element (as
        // before); columns with only a style (or hidden or grouped) go into runs of equal ones.
        let widths: Vec<Option<f32>> = self
            .widths
            .iter()
            .map(|w| {
                w.filter(|w| w.is_finite() && *w > 0.0)
                    .map(|w| w.min(255.0))
            })
            .collect();
        let styled_end = self.col_styles.last().map_or(0, |r| r.1 as usize + 1);
        let lines_end = layout.cols().last().map_or(0, |r| r.hi as usize + 1);
        let ncols = widths
            .len()
            .max(styled_end)
            .max(lines_end)
            .min(MAX_COLS_XLSX as usize);
        let mut col_style = vec![(0u32, LineFormat::default()); ncols];
        for r in layout.cols() {
            for c in r.lo..=r.hi.min(MAX_COLS_XLSX - 1) {
                col_style[c as usize].1 = r.fmt;
            }
        }
        for &(a, z, st) in &self.col_styles {
            for c in a..=z.min(MAX_COLS_XLSX - 1) {
                col_style[c as usize].0 = st;
            }
        }
        let width_of = |c: usize| widths.get(c).copied().flatten();
        let mut cols_xml = Vec::new();
        let mut c = 0usize;
        while c < ncols {
            let (w, st) = (width_of(c), col_style[c]);
            if w.is_none() && st == (0, LineFormat::default()) {
                c += 1;
                continue;
            }
            let mut last = c;
            if w.is_none() {
                while last + 1 < ncols && width_of(last + 1).is_none() && col_style[last + 1] == st
                {
                    last += 1;
                }
            }
            cols_xml.extend_from_slice(
                format!("<col min=\"{}\" max=\"{}\" width=\"", c + 1, last + 1).as_bytes(),
            );
            match w {
                Some(w) => {
                    push_number(&mut cols_xml, w as f64);
                }
                None => cols_xml.extend_from_slice(b"9.140625"),
            }
            cols_xml.push(b'"');
            if st.0 != 0 {
                cols_xml.extend_from_slice(format!(" style=\"{}\"", st.0).as_bytes());
            }
            lines::push_attrs(&mut cols_xml, &st.1);
            if w.is_some() {
                cols_xml.extend_from_slice(b" customWidth=\"1\"");
            }
            cols_xml.extend_from_slice(b"/>");
            c = last + 1;
        }
        if !cols_xml.is_empty() {
            b.extend_from_slice(b"<cols>");
            b.extend_from_slice(&cols_xml);
            b.extend_from_slice(b"</cols>");
        }
        self.rs_pos = self
            .row_styles
            .partition_point(|r| r.0 < (self.part_no as u64 - 1) * self.cap());
        b.extend_from_slice(b"<sheetData>");
        self.buf = b;
        if let Some(h) = self.header.clone() {
            self.write_header(&h)?;
        }
        Ok(())
    }

    /// First feed row of the current part.
    fn part_lo(&self) -> u64 {
        (self.part_no as u64 - 1) * self.cap()
    }

    /// The style and the rest of the format of feed row `r`, given that of all rows before it was
    /// taken.
    fn take_row_format(&mut self, r: u64) -> (u32, LineFormat) {
        let mut style = 0;
        if let Some(&(_, st)) = self.row_styles.get(self.rs_pos).filter(|s| s.0 == r) {
            self.rs_pos += 1;
            style = st;
        }
        (style, self.lines.take(r))
    }

    /// Writes the attributes for what [`Self::take_row_format`] says; whether the row must be
    /// written for it.
    fn push_row_format(&mut self, (style, line): (u32, LineFormat)) -> bool {
        if style != 0 {
            self.buf.extend_from_slice(b" s=\"");
            self.buf
                .extend_from_slice(itoa::Buffer::new().format(style).as_bytes());
            self.buf.extend_from_slice(b"\" customFormat=\"1\"");
        }
        lines::push_attrs(&mut self.buf, &line);
        style != 0 || !line.is_default()
    }

    /// Writes empty `<row/>` elements for the rows of this part before feed row `upto` with a
    /// format that no cell row has covered.
    fn emit_formatted_rows(&mut self, upto: u64) -> Result<()> {
        let lo = self.part_lo();
        loop {
            let styled = self.row_styles.get(self.rs_pos).map(|s| s.0);
            let Some(r) = styled
                .into_iter()
                .chain(self.lines.next())
                .min()
                .filter(|r| *r < upto)
            else {
                return Ok(());
            };
            let format = self.take_row_format(r);
            if r < lo || format == (0, LineFormat::default()) {
                continue;
            }
            let row1 = r - lo + 1 + self.header_rows();
            self.buf
                .extend_from_slice(format!("<row r=\"{row1}\"").as_bytes());
            self.push_row_format(format);
            self.buf.extend_from_slice(b"/>");
            if self.buf.len() >= FLUSH_AT {
                self.flush()?;
            }
        }
    }

    /// Reads the merged ranges and whole-column / whole-row styles of the feed.
    fn load_layout(&mut self, feed: &dyn SheetFeed) {
        let (merges, bad) = crate::sheet::clean_merges(feed.merges());
        if bad > 0 {
            let name = self.base_name.clone();
            self.warn(format!(
                "{name}: {bad} invalid or overlapping merged ranges were not written"
            ));
        }
        self.merges = merges;
        let runs: Vec<(Col, Col, StyleId)> = feed
            .col_styles()
            .into_iter()
            .filter(|&(a, z, _)| a <= z && a < MAX_COLS_XLSX)
            .map(|(a, z, st)| (a, z.min(MAX_COLS_XLSX - 1), self.styles.get(st)))
            .filter(|r| r.2 != 0)
            .collect();
        self.col_styles = crate::sheet::clean_col_runs(runs);
        let mut rows: Vec<(Row, u32)> = feed
            .row_styles()
            .into_iter()
            .filter(|&(r, _)| r < MAX_ROWS_XLSX)
            .map(|(r, st)| (r, self.styles.get(st)))
            .filter(|r| r.1 != 0)
            .collect();
        rows.sort_by_key(|r| r.0);
        rows.dedup_by_key(|r| r.0);
        self.row_styles = rows;
        self.rs_pos = 0;
    }

    /// Writes `<mergeCells>` for the merged ranges that lie inside the current part; ranges
    /// that straddle a part boundary (or reach past column XFD) are dropped with a warning.
    fn write_merges(&mut self) {
        let (lo, hi) = (self.part_lo(), self.part_lo() + self.cap());
        let start = self.merges.partition_point(|m| m.r0 < lo);
        let end = self.merges.partition_point(|m| m.r0 < hi);
        let mut xml = Vec::new();
        let (mut n, mut dropped) = (0usize, 0usize);
        let off = self.header_rows();
        for m in &self.merges[start..end] {
            if m.r1 >= hi || m.c1 >= MAX_COLS_XLSX {
                dropped += 1;
                continue;
            }
            n += 1;
            xml.extend_from_slice(
                format!(
                    "<mergeCell ref=\"{}:{}\"/>",
                    vg_core::a1(m.r0 - lo + off, m.c0),
                    vg_core::a1(m.r1 - lo + off, m.c1)
                )
                .as_bytes(),
            );
        }
        if n > 0 {
            self.buf
                .extend_from_slice(format!("<mergeCells count=\"{n}\">").as_bytes());
            self.buf.extend_from_slice(&xml);
            self.buf.extend_from_slice(b"</mergeCells>");
        }
        if dropped > 0 {
            let name = self
                .sheets
                .last()
                .map(|x| x.name.clone())
                .unwrap_or_default();
            self.warn(format!(
                "{name}: {dropped} merged ranges crossing a sheet split or column XFD were not written"
            ));
        }
    }

    fn write_header(&mut self, h: &[String]) -> Result<()> {
        self.buf.extend_from_slice(b"<row r=\"1\">");
        let s = self.styles.header_xf;
        for (c, text) in h.iter().enumerate().take(MAX_COLS_XLSX as usize) {
            if text.is_empty() {
                continue;
            }
            let text = self.limit_text(text, 0, c as Col);
            let idx = self.sst.add(&text)?;
            self.cell_open(1, c as Col, s, Some("s"));
            self.buf.extend_from_slice(b"<v>");
            self.buf
                .extend_from_slice(itoa::Buffer::new().format(idx).as_bytes());
            self.buf.extend_from_slice(b"</v></c>");
            self.report.cells += 1;
        }
        self.buf.extend_from_slice(b"</row>");
        Ok(())
    }

    /// What to carry over into the sheet part being finished: only the first part of a feed
    /// without a header row (a header would shift every row, and further parts hold other rows).
    fn kept_for_part(&self) -> Option<&KeptSheet> {
        if self.part_no != 1 || self.header.is_some() {
            return None;
        }
        self.keep?.sheets.get(self.feed_idx)
    }

    /// How the sheet part being written looks and prints.
    fn layout_for_part(&self) -> crate::KeptLayout {
        if self.header.is_some() {
            return Default::default();
        }
        let layout = self
            .keep
            .and_then(|k| k.sheets.get(self.feed_idx))
            .map(|k| k.layout.clone())
            .unwrap_or_default();
        match self.part_no {
            1 => layout,
            _ => layout.continued(),
        }
    }

    fn end_part(&mut self) -> Result<()> {
        let kept = self.kept_for_part().cloned();
        self.emit_formatted_rows(self.part_lo() + self.cap())?;
        self.buf.extend_from_slice(b"</sheetData>");
        let layout = self.layout_for_part();
        if let Some(f) = layout.filter() {
            f.write(&mut self.buf);
        }
        self.write_merges();
        // CT_Worksheet order: sheetData, ..., autoFilter, ..., mergeCells, phoneticPr, conditionalFormatting,
        // dataValidations, hyperlinks, printOptions, pageMargins, pageSetup, headerFooter, ...,
        // drawing, legacyDrawing, ..., tableParts, extLst.
        if let Some(cf) = kept.as_ref().and_then(|k| k.cond_formats.as_ref()) {
            self.buf.extend_from_slice(cf);
        }
        // The sheet's relationships: rId1/rId2 for kept comments (VML drawing, comments), then
        // one per external hyperlink and per table part (`write_inner` writes them as one rels
        // part).
        let commented = kept.as_ref().is_some_and(|k| k.comments.is_some());
        // A threaded-comments relationship follows as rId3.
        let threaded = kept
            .as_ref()
            .and_then(|k| k.comments.as_ref())
            .is_some_and(|c| c.threaded.is_some());
        let mut next_rid = match (commented, threaded) {
            (false, _) => 1,
            (true, false) => 3,
            (true, true) => 4,
        };
        if let Some(k) = kept.as_ref() {
            self.write_validations(&k.validations);
            self.write_hyperlinks(&k.hyperlinks, &mut next_rid);
        }
        layout.write_page(&mut self.buf);
        // Charts, pictures and shapes: the drawing is built now, so a sheet only points at one
        // that will exist. Written for the first part of a sheet, header row or not: the caller
        // placed them.
        let (charts, objects) = match (self.part_no, self.keep) {
            (1, Some(k)) => k.sheets.get(self.feed_idx).map_or((&[][..], None), |s| {
                (s.charts.as_slice(), s.drawing.as_ref())
            }),
            _ => (&[][..], None),
        };
        if !charts.is_empty() || objects.is_some() {
            let name = self
                .sheets
                .last()
                .map(|s| s.name.clone())
                .unwrap_or_default();
            match crate::chart::build_drawing(charts, objects, self.chart_count + 1) {
                Some(d) => {
                    if d.failed > 0 {
                        self.warn(format!(
                            "{} on '{name}' could not be written",
                            if d.failed == 1 {
                                "1 chart".to_string()
                            } else {
                                format!("{} charts", d.failed)
                            }
                        ));
                    }
                    self.chart_count += d.charts.len();
                    self.buf
                        .extend_from_slice(format!("<drawing r:id=\"rId{next_rid}\"/>").as_bytes());
                    self.drawings.push((self.sheets.len(), next_rid, d));
                    next_rid += 1;
                }
                None => self.warn(format!(
                    "the {} on '{name}' could not be written",
                    if objects.is_some() {
                        "charts, pictures and shapes"
                    } else {
                        "charts"
                    }
                )),
            }
        }
        if commented {
            self.buf
                .extend_from_slice(b"<legacyDrawing r:id=\"rId1\"/>");
            self.commented.push((self.sheets.len(), self.feed_idx));
        }
        if self.part_no == 1 && !self.feed_tables.is_empty() {
            // `tableParts` comes after the page setup, drawings and controls.
            let n = self.feed_tables.len();
            self.buf
                .extend_from_slice(format!("<tableParts count=\"{n}\">").as_bytes());
            let part = self.sheets.len();
            for t in std::mem::take(&mut self.feed_tables) {
                let id = self.table_parts.len() + 1;
                self.buf
                    .extend_from_slice(format!("<tablePart r:id=\"rId{next_rid}\"/>").as_bytes());
                self.table_parts.push((
                    part,
                    next_rid,
                    id,
                    crate::tables::table_xml(&t, id, self.styles.dxfs.len()),
                ));
                next_rid += 1;
            }
            self.buf.extend_from_slice(b"</tableParts>");
        }
        if let Some(k) = kept.as_ref() {
            let vals: Vec<_> = k
                .ext_validations
                .iter()
                .filter_map(|v| {
                    let r = self.ranges_in_sheet(v);
                    (!r.is_empty()).then_some((v, r))
                })
                .collect();
            crate::x14::write_ext_lst(&mut self.buf, &k.ext_formats, &vals);
        }
        // Pivot tables are only relationships of the sheet; like charts, written for the first
        // part of a sheet (the caller placed them).
        let has_pivots = self.part_no == 1
            && self
                .keep
                .and_then(|k| k.sheets.get(self.feed_idx))
                .is_some_and(|s| !s.pivots.is_empty());
        if has_pivots {
            self.pivot_sheets
                .push((self.sheets.len(), next_rid, self.feed_idx));
        }
        self.buf.extend_from_slice(b"</worksheet>");
        self.flush()
    }

    /// The cells of a validation that lie inside the sheet being written.
    fn ranges_in_sheet(&self, v: &crate::KeptValidation) -> Vec<crate::Rect> {
        let cap = self.cap().min(MAX_ROWS_XLSX) as u32;
        v.ranges
            .iter()
            .filter_map(|r| r.clamp(cap, MAX_COLS_XLSX))
            .collect()
    }

    /// Writes the kept `<dataValidations>` (ranges cut to the sheet; a validation without a
    /// range left is skipped).
    fn write_validations(&mut self, vals: &[crate::KeptValidation]) {
        let items: Vec<(&crate::KeptValidation, String)> = vals
            .iter()
            .filter_map(|v| {
                let ranges: Vec<String> = self
                    .ranges_in_sheet(v)
                    .into_iter()
                    .map(crate::Rect::to_a1)
                    .collect();
                (!ranges.is_empty()).then(|| (v, ranges.join(" ")))
            })
            .collect();
        if items.is_empty() {
            return;
        }
        self.buf
            .extend_from_slice(format!("<dataValidations count=\"{}\">", items.len()).as_bytes());
        for (v, sqref) in items {
            self.buf.extend_from_slice(b"<dataValidation");
            for (k, val) in &v.attrs {
                self.buf.push(b' ');
                self.buf.extend_from_slice(k.as_bytes());
                self.buf.extend_from_slice(b"=\"");
                push_xml_attr(&mut self.buf, val);
                self.buf.push(b'"');
            }
            self.buf.extend_from_slice(b" sqref=\"");
            push_xml_attr(&mut self.buf, &sqref);
            if v.body.is_empty() {
                self.buf.extend_from_slice(b"\"/>");
            } else {
                self.buf.extend_from_slice(b"\">");
                self.buf.extend_from_slice(&v.body);
                self.buf.extend_from_slice(b"</dataValidation>");
            }
        }
        self.buf.extend_from_slice(b"</dataValidations>");
    }

    /// Writes the kept `<hyperlinks>`; each external target gets a relationship
    /// (`TargetMode="External"`) numbered from `next_rid`.
    fn write_hyperlinks(&mut self, links: &[crate::KeptHyperlink], next_rid: &mut usize) {
        let cap = self.cap().min(MAX_ROWS_XLSX) as u32;
        let items: Vec<(&crate::KeptHyperlink, crate::Rect)> = links
            .iter()
            .filter_map(|l| Some((l, l.range.clamp(cap, MAX_COLS_XLSX)?)))
            .collect();
        if items.is_empty() {
            return;
        }
        let part = self.sheets.len();
        self.buf.extend_from_slice(b"<hyperlinks>");
        for (l, r) in items {
            self.buf.extend_from_slice(b"<hyperlink ref=\"");
            self.buf.extend_from_slice(r.to_a1().as_bytes());
            self.buf.push(b'"');
            if let Some(t) = &l.target {
                self.buf
                    .extend_from_slice(format!(" r:id=\"rId{}\"", *next_rid).as_bytes());
                self.link_rels.push((part, *next_rid, t.clone()));
                *next_rid += 1;
            }
            for (name, val) in [
                ("location", &l.location),
                ("tooltip", &l.tooltip),
                ("display", &l.display),
            ] {
                if let Some(v) = val {
                    self.buf.extend_from_slice(format!(" {name}=\"").as_bytes());
                    push_xml_attr(&mut self.buf, v);
                    self.buf.push(b'"');
                }
            }
            self.buf.extend_from_slice(b"/>");
        }
        self.buf.extend_from_slice(b"</hyperlinks>");
    }

    /// Picks the tables of the current feed that can be written (see `WriteBook::tables`).
    fn take_tables(&mut self, all: &[ListObject]) {
        self.feed_tables.clear();
        let feed = self.feed_idx;
        for t in all.iter().filter(|t| t.sheet.0 as usize == feed) {
            let r = t.range;
            let key = t.name.to_uppercase();
            let why = if self.header.is_some() {
                Some("the sheet is written with a header row")
            } else if t.name.is_empty()
                || t.name.chars().any(|c| c.is_whitespace())
                || self.table_names.contains(&key)
            {
                Some("its name is empty, invalid or not unique")
            } else if self.defined_names.contains(&key) {
                Some("a defined name has the same name")
            } else if t.columns.len() as u64 != r.cols() as u64
                || r.c1 >= MAX_COLS_XLSX
                || r.r1 >= self.cap()
                || (t.header_rows > 0 && r.r0 >= self.feed_rows)
                || r.rows() <= (t.header_rows + t.totals_rows) as u64
            {
                Some("it does not fit the sheet")
            } else if self
                .feed_tables
                .iter()
                .any(|o| crate::tables_overlap(o.range, r))
            {
                Some("it overlaps another table")
            } else {
                None
            };
            match why {
                Some(w) => self.warn(format!(
                    "{}: Excel table '{}' dropped: {w}",
                    self.base_name, t.name
                )),
                None => {
                    self.table_names.insert(key);
                    self.feed_tables.push(t.clone());
                }
            }
        }
    }

    /// The name of the table of the current feed holding the cell (`row` 0-based).
    fn table_at(&self, row: u64, col: Col) -> Option<String> {
        if self.part_no != 1 {
            return None;
        }
        self.feed_tables
            .iter()
            .find(|t| t.range.contains(vg_core::CellRef { row, col }))
            .map(|t| t.name.clone())
    }

    /// `cells` of sheet row `row` with the header cells of the tables starting on it turned
    /// into the texts Excel requires (an empty one gets its column's name; numbers and
    /// booleans their text), each table's column names updated to them (unique per table).
    fn table_headers(&mut self, row: u64, cells: &[OutCell<'_>]) -> Vec<OutCell<'static>> {
        let mut out: Vec<OutCell<'static>> = cells.iter().map(owned_cell).collect();
        let mut changed = Vec::new();
        for t in self
            .feed_tables
            .iter_mut()
            .filter(|t| t.header_rows > 0 && t.range.r0 == row)
        {
            let need = t.range.c1 as usize + 1;
            if out.len() < need {
                out.resize_with(need, || OutCell::new(Raw::Empty, None, 0));
            }
            let c0 = t.range.c0 as usize;
            let texts: Vec<Option<String>> = (0..t.columns.len())
                .map(|i| match out.get(c0 + i).map(|c| &c.value) {
                    Some(Raw::Text(s)) if !s.is_empty() => Some(s.to_string()),
                    Some(Raw::Number(x)) => Some(vg_core::header_number_text(*x)),
                    Some(Raw::Bool(b)) => Some((if *b { "TRUE" } else { "FALSE" }).to_string()),
                    _ => None,
                })
                .collect();
            let names = t.header_names(&texts, &[]);
            for (i, name) in names.into_iter().enumerate() {
                let Some(cell) = out.get_mut(c0 + i) else {
                    continue;
                };
                // Excel requires header cells to hold their column's name as text.
                let as_text = matches!(&cell.value, Raw::Text(s) if **s == *name);
                if !as_text && (cell.formula.is_some() || !matches!(cell.value, Raw::Empty)) {
                    changed.push(vg_core::a1(row, (c0 + i) as Col));
                }
                t.columns[i].name = name.clone();
                *cell = OutCell::new(Raw::Text(Cow::Owned(name)), None, cell.style);
            }
        }
        for at in changed {
            self.warn(format!(
                "{}!{at}: a table header cell is saved as its column name (text)",
                self.base_name
            ));
        }
        out
    }

    fn limit_text<'s>(&mut self, s: &'s str, row: u64, col: Col) -> Cow<'s, str> {
        if s.len() > MAX_CELL_CHARS && utf16_len(s) > MAX_CELL_CHARS {
            let name = self
                .sheets
                .last()
                .map(|x| x.name.clone())
                .unwrap_or_default();
            self.warn(format!(
                "{name}!{}: text truncated to {MAX_CELL_CHARS} characters",
                vg_core::a1(row, col)
            ));
            Cow::Borrowed(truncate_utf16(s, MAX_CELL_CHARS))
        } else {
            Cow::Borrowed(s)
        }
    }

    fn cell_open(&mut self, row1: u64, c: Col, style: u32, t: Option<&str>) {
        self.col_name(c);
        let b = &mut self.buf;
        b.extend_from_slice(b"<c r=\"");
        b.extend_from_slice(&self.col_names[c as usize]);
        b.extend_from_slice(itoa::Buffer::new().format(row1).as_bytes());
        b.push(b'"');
        if style != 0 {
            b.extend_from_slice(b" s=\"");
            b.extend_from_slice(itoa::Buffer::new().format(style).as_bytes());
            b.push(b'"');
        }
        if let Some(t) = t {
            b.extend_from_slice(b" t=\"");
            b.extend_from_slice(t.as_bytes());
            b.push(b'"');
        }
        b.push(b'>');
    }

    fn row(&mut self, cells: &[OutCell<'_>]) -> Result<()> {
        if self.part_rows == self.cap() {
            if !self.opts.split_over_limit {
                return Err(CoreError::Unsupported(format!(
                    "sheet '{}' has more than {} rows",
                    self.base_name,
                    self.cap()
                )));
            }
            self.end_part()?;
            self.part_no += 1;
            self.begin_part()?;
        }
        self.part_rows += 1;
        let row1 = self.part_rows + self.header_rows();
        let feed_row = self.part_lo() + self.part_rows - 1;
        self.emit_formatted_rows(feed_row)?;
        let row_format = self.take_row_format(feed_row);
        let fixed;
        let cells = if self.part_no == 1
            && self
                .feed_tables
                .iter()
                .any(|t| t.header_rows > 0 && t.range.r0 == row1 - 1)
        {
            fixed = self.table_headers(row1 - 1, cells);
            // A table header is written as its column name: no rich text there.
            self.rich_row = None;
            &fixed[..]
        } else {
            cells
        };
        let start = self.buf.len();
        self.buf.extend_from_slice(b"<row r=\"");
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(row1).as_bytes());
        self.buf.push(b'"');
        let formatted = self.push_row_format(row_format);
        self.buf.push(b'>');
        let open_len = self.buf.len();
        if cells.len() > MAX_COLS_XLSX as usize {
            let name = self
                .sheets
                .last()
                .map(|x| x.name.clone())
                .unwrap_or_default();
            self.warn(format!(
                "{name} row {row1}: {} cells beyond column XFD dropped",
                cells.len() - MAX_COLS_XLSX as usize
            ));
        }
        for (c, cell) in cells.iter().enumerate().take(MAX_COLS_XLSX as usize) {
            self.cell(row1, c as Col, cell)?;
        }
        if self.buf.len() == open_len {
            if formatted {
                // A formatted row without cells: `<row .../>`.
                self.buf.truncate(open_len - 1);
                self.buf.extend_from_slice(b"/>");
            } else {
                self.buf.truncate(start);
            }
        } else {
            self.buf.extend_from_slice(b"</row>");
        }
        self.report.rows += 1;
        self.done_rows += 1;
        if self.buf.len() >= FLUSH_AT {
            self.flush()?;
        }
        Ok(())
    }

    fn cell(&mut self, row1: u64, c: Col, cell: &OutCell<'_>) -> Result<()> {
        let style = self.styles.get(cell.style);
        let value = match &cell.value {
            Raw::Number(x) if !x.is_finite() => {
                let name = self
                    .sheets
                    .last()
                    .map(|x| x.name.clone())
                    .unwrap_or_default();
                self.warn(format!(
                    "{name}!{}: non-finite number written as #NUM!",
                    vg_core::a1(row1 - 1, c)
                ));
                Raw::Error(ErrorKind::Num)
            }
            v => v.clone(),
        };
        if let Some(f) = cell.formula.as_deref().filter(|f| !f.trim().is_empty()) {
            let f = f.strip_prefix('=').unwrap_or(f);
            let t = match &value {
                Raw::Text(_) => Some("str"),
                Raw::Bool(_) => Some("b"),
                Raw::Error(_) => Some("e"),
                _ => None,
            };
            self.cell_open(row1, c, style, t);
            let array = cell.array;
            match array {
                Some(a) => {
                    if a.dynamic {
                        // `cm="1"`: the first (only) cellMetadata record, see `METADATA_XML`.
                        self.buf.pop();
                        self.buf.extend_from_slice(b" cm=\"1\">");
                        self.uses_dynamic = true;
                    }
                    // Extent relative to the anchor (so a part split keeps the shape), clamped
                    // to the part and the grid.
                    let last_row1 =
                        (row1 + (a.last_row - a.first_row)).min(self.cap() + self.header_rows());
                    let last_col = (c as u64 + (a.last_col - a.first_col) as u64)
                        .min(MAX_COLS_XLSX as u64 - 1) as Col;
                    self.buf.extend_from_slice(b"<f t=\"array\" ref=\"");
                    self.buf.extend_from_slice(&self.col_names[c as usize]);
                    self.buf
                        .extend_from_slice(itoa::Buffer::new().format(row1).as_bytes());
                    if (last_row1, last_col) != (row1, c) {
                        self.buf.push(b':');
                        self.col_name(last_col);
                        self.buf
                            .extend_from_slice(&self.col_names[last_col as usize]);
                        self.buf
                            .extend_from_slice(itoa::Buffer::new().format(last_row1).as_bytes());
                    }
                    self.buf.extend_from_slice(b"\">");
                }
                None => self.buf.extend_from_slice(b"<f>"),
            }
            let mut f = restore_xlfn(&strip_xlfn(f));
            if f.contains('[') {
                // Structured references in the form Excel reads from files.
                let table = self.table_at(row1 - 1, c);
                if let Cow::Owned(g) = crate::tables::file_structured(&f, table.as_deref()) {
                    f = g;
                }
            }
            push_ooxml_text(&mut self.buf, &f);
            self.buf.extend_from_slice(b"</f>");
            match &value {
                Raw::Empty => {}
                Raw::Text(s) => {
                    let s = self.limit_text(s, row1 - 1, c);
                    self.buf.extend_from_slice(b"<v>");
                    push_ooxml_text(&mut self.buf, &s);
                    self.buf.extend_from_slice(b"</v>");
                }
                v => self.push_v(v),
            }
            self.buf.extend_from_slice(b"</c>");
            self.report.cells += 1;
            return Ok(());
        }
        match &value {
            Raw::Empty => {
                // A format of its own is written even when it is format 0: without the cell a
                // reader takes that of the row or column.
                if style != 0 || cell.style != 0 {
                    self.cell_open(row1, c, style, None);
                    self.buf.truncate(self.buf.len() - 1);
                    self.buf.extend_from_slice(b"/>");
                }
                return Ok(());
            }
            Raw::Text(s) => {
                let rich = match (self.rich_feed, self.rich_row) {
                    (Some(f), Some(r)) if s.len() <= MAX_CELL_CHARS => f.rich_text(r, c),
                    _ => None,
                };
                let idx = match rich {
                    Some(runs) => self.sst.add_rich(&runs)?,
                    None => {
                        let s = self.limit_text(s, row1 - 1, c);
                        self.sst.add(&s)?
                    }
                };
                self.cell_open(row1, c, style, Some("s"));
                self.buf.extend_from_slice(b"<v>");
                self.buf
                    .extend_from_slice(itoa::Buffer::new().format(idx).as_bytes());
                self.buf.extend_from_slice(b"</v></c>");
            }
            Raw::Number(_) => {
                self.cell_open(row1, c, style, None);
                self.push_v(&value);
                self.buf.extend_from_slice(b"</c>");
            }
            Raw::Bool(_) => {
                self.cell_open(row1, c, style, Some("b"));
                self.push_v(&value);
                self.buf.extend_from_slice(b"</c>");
            }
            Raw::Error(_) => {
                self.cell_open(row1, c, style, Some("e"));
                self.push_v(&value);
                self.buf.extend_from_slice(b"</c>");
            }
        }
        self.report.cells += 1;
        Ok(())
    }

    fn push_v(&mut self, v: &Raw<'_>) {
        let b = &mut self.buf;
        b.extend_from_slice(b"<v>");
        match v {
            Raw::Number(x) => {
                push_number(b, *x);
            }
            Raw::Bool(x) => b.push(if *x { b'1' } else { b'0' }),
            Raw::Error(e) => b.extend_from_slice(e.as_str().as_bytes()),
            Raw::Text(s) => push_ooxml_text(b, s),
            Raw::Empty => {}
        }
        b.extend_from_slice(b"</v>");
    }

    fn small(&mut self, name: &str, data: &[u8]) -> Result<()> {
        self.zip.start_file(name, opts_for(0)).map_err(zip_err)?;
        self.zip.write_all(data)?;
        Ok(())
    }
}

/// `c` with its text owned.
fn owned_cell(c: &OutCell<'_>) -> OutCell<'static> {
    OutCell {
        value: match &c.value {
            Raw::Empty => Raw::Empty,
            Raw::Text(s) => Raw::Text(Cow::Owned(s.to_string())),
            Raw::Number(x) => Raw::Number(*x),
            Raw::Bool(b) => Raw::Bool(*b),
            Raw::Error(e) => Raw::Error(*e),
        },
        formula: c.formula.as_ref().map(|f| Cow::Owned(f.to_string())),
        style: c.style,
        array: c.array,
    }
}

fn now_w3c() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let c = vg_datetime::civil_from_days(secs.div_euclid(86_400));
    let (y, m, d) = (c.y, c.m, c.d);
    let t = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        t / 3600,
        t / 60 % 60,
        t % 60
    )
}

fn tmp_path(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// Like [`crate::write_workbook`], returning a report of the sheets written and any data changes.
pub fn write_workbook_report(
    out: &Path,
    book: &WriteBook<'_>,
    opts: &WriteOptions,
    cancel: &Cancel,
    progress: &dyn Fn(f32),
) -> Result<WriteReport> {
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    if !opts.split_over_limit {
        for f in book.sheets {
            let cap = opts.max_rows.clamp(2, MAX_ROWS_XLSX) - f.header().is_some() as u64;
            if f.rows() > cap {
                return Err(CoreError::Unsupported(format!(
                    "sheet '{}' has {} rows; XLSX holds at most {cap} (enable split_over_limit)",
                    f.name(),
                    f.rows()
                )));
            }
        }
    }
    let tmp = tmp_path(out);
    match write_inner(&tmp, out.parent(), book, opts, cancel, progress) {
        Ok(r) => {
            if let Err(e) = std::fs::rename(&tmp, out) {
                let _ = std::fs::remove_file(&tmp);
                return Err(e.into());
            }
            Ok(r)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn write_inner(
    tmp: &Path,
    dir: Option<&Path>,
    book: &WriteBook<'_>,
    opts: &WriteOptions,
    cancel: &Cancel,
    progress: &dyn Fn(f32),
) -> Result<WriteReport> {
    let file = File::create(tmp)?;
    let dir = dir.filter(|d| !d.as_os_str().is_empty());
    let mut taken = FxHashSet::default();
    let base_names: Vec<String> = book
        .sheets
        .iter()
        .map(|f| unique_name(f.name(), &mut taken))
        .collect();
    let total_rows: u64 = book.sheets.iter().map(|f| f.rows()).sum::<u64>().max(1);
    let mut w = Writer {
        zip: ZipOut::new(BufWriter::with_capacity(1 << 17, file)),
        buf: Vec::with_capacity(FLUSH_AT + 4096),
        sst: Sst::new(dir)?,
        styles: StyleOut::build(book.styles),
        report: WriteReport::default(),
        warn_more: 0,
        sheets: Vec::new(),
        taken,
        col_names: Vec::new(),
        opts,
        active_feed: active_feed(book, opts),
        part_rows: 0,
        header: None,
        base_name: String::new(),
        part_no: 1,
        feed_idx: 0,
        feed_rows: 0,
        feed_cols: 0,
        widths: Vec::new(),
        merges: Vec::new(),
        col_styles: Vec::new(),
        row_styles: Vec::new(),
        rs_pos: 0,
        lines: Lines::default(),
        done_rows: 0,
        total_rows,
        uses_dynamic: false,
        feed_tables: Vec::new(),
        table_names: FxHashSet::default(),
        defined_names: book.names.iter().map(|n| n.name.to_uppercase()).collect(),
        table_parts: Vec::new(),
        link_rels: Vec::new(),
        keep: book.keep,
        commented: Vec::new(),
        threaded: Vec::new(),
        drawings: Vec::new(),
        chart_count: 0,
        pivot_sheets: Vec::new(),
        rich_feed: None,
        rich_row: None,
    };
    w.styles.dxfs = match book.keep {
        Some(k) if k.uses_dxfs() || book.tables.iter().any(ListObject::uses_dxfs) => k.dxfs.clone(),
        _ => Arc::default(),
    };
    let feeds: &[&dyn SheetFeed] = book.sheets;
    for (fi, feed) in feeds.iter().enumerate() {
        w.feed_idx = fi;
        w.base_name = base_names[fi].clone();
        w.header = feed.header();
        w.part_no = 1;
        w.feed_rows = feed.rows();
        w.feed_cols = feed
            .cols()
            .max(w.header.as_ref().map_or(0, |h| h.len() as Col));
        // Columns past the data can carry widths too.
        let width_cols = feed
            .col_widths()
            .iter()
            .map(|r| r.1.saturating_add(1))
            .max()
            .unwrap_or(0);
        w.widths = (0..w.feed_cols.max(width_cols).min(MAX_COLS_XLSX))
            .map(|c| feed.col_width(c))
            .collect();
        w.take_tables(book.tables);
        w.load_layout(*feed);
        w.begin_part()?;
        let mut err: Option<CoreError> = None;
        w.rich_feed = feed.has_rich_text().then_some(*feed);
        let res = feed.for_each_row(cancel, &mut |feed_row, cells| {
            if err.is_some() {
                return;
            }
            w.rich_row = Some(feed_row);
            if w.done_rows % 4096 == 0 {
                if cancel.is_cancelled() {
                    err = Some(CoreError::Cancelled);
                    return;
                }
                if w.done_rows % 65_536 == 0 {
                    progress((w.done_rows as f64 / w.total_rows as f64).min(0.99) as f32);
                }
            }
            if let Err(e) = w.row(cells) {
                err = Some(e);
            }
        });
        res?;
        if let Some(e) = err {
            return Err(e);
        }
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        w.end_part()?;
    }
    if w.sheets.is_empty() {
        // A workbook needs at least one sheet.
        w.feed_idx = usize::MAX;
        w.base_name = unique_name("Sheet1", &mut w.taken);
        w.header = None;
        w.feed_rows = 0;
        w.feed_cols = 0;
        w.widths.clear();
        w.merges.clear();
        w.col_styles.clear();
        w.row_styles.clear();
        w.feed_tables.clear();
        w.part_no = 1;
        w.begin_part()?;
        w.end_part()?;
    }

    // Shared strings.
    let mut sst = Sst::new(dir)?;
    std::mem::swap(&mut sst, &mut w.sst);
    let mut f = sst.file.into_inner().map_err(|e| e.into_error())?;
    f.seek(SeekFrom::Start(0))?;
    w.zip
        .start_file(
            "xl/sharedStrings.xml",
            opts_for(f.metadata().map_or(0, |m| m.len())),
        )
        .map_err(zip_err)?;
    w.zip.write_all(
        format!(
            "{XML_DECL}<sst xmlns=\"{NS_MAIN}\" count=\"{}\" uniqueCount=\"{}\">",
            sst.count, sst.unique
        )
        .as_bytes(),
    )?;
    let mut chunk = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        w.zip.write_all(&chunk[..n])?;
    }
    w.zip.write_all(b"</sst>")?;

    if w.styles.xfs.len() > MAX_XFS_XLSX {
        let n = w.styles.xfs.len();
        w.warn(format!(
            "the workbook has {n} distinct cell formats; Excel opens at most {MAX_XFS_XLSX} without repairing the file"
        ));
    }
    // The number formats of the value fields of new pivots.
    let mut pivot_fmts: FxHashMap<&str, u32> = FxHashMap::default();
    for p in book
        .keep
        .iter()
        .flat_map(|k| &k.sheets)
        .flat_map(|s| &s.pivots)
    {
        if let (None, Some(spec)) = (&p.file, &p.model.spec) {
            for code in spec.values.iter().filter_map(|v| v.format()) {
                pivot_fmts.insert(code, w.styles.numfmt_id(code));
            }
            for code in p.carry.iter().flat_map(|c| c.num_fmts()) {
                pivot_fmts.insert(code, w.styles.numfmt_id(code));
            }
        }
    }
    let styles = w.styles.xml();
    w.small("xl/styles.xml", &styles)?;

    // Relationships of each sheet part (sheet number -> `<Relationship>` elements), written
    // as one rels part per sheet once the comments and tables have added theirs.
    let mut sheet_rels: std::collections::BTreeMap<usize, String> = Default::default();
    // Carried-over comments: the comments part, its VML drawing and the sheet's relationships.
    for (n, feed) in std::mem::take(&mut w.commented) {
        let Some(c) = book
            .keep
            .and_then(|k| k.sheets.get(feed))
            .and_then(|k| k.comments.as_ref())
        else {
            continue;
        };
        w.small(&format!("xl/comments{n}.xml"), &c.comments)?;
        w.small(&format!("xl/drawings/vmlDrawing{n}.vml"), &c.vml)?;
        // rId1/rId2 match the sheet's `legacyDrawing` (see `Writer::end_part`).
        sheet_rels.entry(n).or_default().push_str(&format!(
            "<Relationship Id=\"rId1\" Type=\"{NS_R}/vmlDrawing\" Target=\"../drawings/vmlDrawing{n}.vml\"/>\
<Relationship Id=\"rId2\" Type=\"{NS_R}/comments\" Target=\"../comments{n}.xml\"/>"
        ));
        if let Some(t) = &c.threaded {
            w.small(&format!("xl/threadedComments/threadedComment{n}.xml"), t)?;
            sheet_rels.entry(n).or_default().push_str(&format!(
                "<Relationship Id=\"rId3\" Type=\"{NS_THREADED_REL}\" Target=\"../threadedComments/threadedComment{n}.xml\"/>"
            ));
            w.threaded.push(n);
        }
        w.commented.push((n, feed));
    }

    // Drawings with their charts (and the charts' style and colour parts).
    let drawings = std::mem::take(&mut w.drawings);
    let mut chart_types: Vec<(String, String)> = Vec::new();
    // Images, each written once: by its address, its number.
    let mut images: rustc_hash::FxHashMap<*const u8, usize> = Default::default();
    // Content types of the images by extension.
    let mut image_types: std::collections::BTreeMap<String, String> = Default::default();
    for (d, (sheet, rid, out)) in drawings.iter().enumerate() {
        let d = d + 1;
        w.small(&format!("xl/drawings/drawing{d}.xml"), &out.xml)?;
        let mut rels = String::new();
        for (id, no) in &out.rels {
            let mut a = Vec::new();
            push_xml_attr(&mut a, id);
            rels.push_str(&format!(
                "<Relationship Id=\"{}\" Type=\"{NS_R}/chart\" Target=\"../charts/chart{no}.xml\"/>",
                String::from_utf8_lossy(&a)
            ));
        }
        for r in &out.object_rels {
            let (target, mode) = match &r.target {
                crate::shapes::RelTarget::External(t) => (t.clone(), " TargetMode=\"External\""),
                crate::shapes::RelTarget::Media(m) => {
                    let next = images.len() + 1;
                    let no = *images.entry(m.bytes.as_ptr()).or_insert(next);
                    let name = format!("image{no}.{}", m.ext);
                    if no == next {
                        w.small(&format!("xl/media/{name}"), &m.bytes)?;
                        let typ = image_types
                            .entry(m.ext.clone())
                            .or_insert_with(|| m.content_type.clone());
                        if *typ != m.content_type {
                            chart_types.push((format!("/xl/media/{name}"), m.content_type.clone()));
                        }
                    }
                    (format!("../media/{name}"), "")
                }
            };
            let (mut id, mut typ, mut tgt) = (Vec::new(), Vec::new(), Vec::new());
            push_xml_attr(&mut id, &r.id);
            push_xml_attr(&mut typ, &r.typ);
            push_xml_attr(&mut tgt, &target);
            rels.push_str(&format!(
                "<Relationship Id=\"{}\" Type=\"{}\" Target=\"{}\"{mode}/>",
                String::from_utf8_lossy(&id),
                String::from_utf8_lossy(&typ),
                String::from_utf8_lossy(&tgt)
            ));
        }
        w.small(
            &format!("xl/drawings/_rels/drawing{d}.xml.rels"),
            format!("{XML_DECL}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{rels}</Relationships>").as_bytes(),
        )?;
        for c in &out.charts {
            let no = c.no;
            w.small(&format!("xl/charts/chart{no}.xml"), &c.xml)?;
            if c.extras.is_empty() {
                continue;
            }
            let mut rels = String::new();
            for (j, e) in c.extras.iter().enumerate() {
                let name = crate::chart::extra_name(e, no, j, &c.extras);
                w.small(&format!("xl/charts/{name}"), &e.xml)?;
                let (mut id, mut typ, mut tgt) = (Vec::new(), Vec::new(), Vec::new());
                push_xml_attr(&mut id, &e.rid);
                push_xml_attr(&mut typ, &e.rel_type);
                push_xml_attr(&mut tgt, &name);
                rels.push_str(&format!(
                    "<Relationship Id=\"{}\" Type=\"{}\" Target=\"{}\"/>",
                    String::from_utf8_lossy(&id),
                    String::from_utf8_lossy(&typ),
                    String::from_utf8_lossy(&tgt)
                ));
                chart_types.push((format!("/xl/charts/{name}"), e.content_type.clone()));
            }
            w.small(
                &format!("xl/charts/_rels/chart{no}.xml.rels"),
                format!("{XML_DECL}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{rels}</Relationships>").as_bytes(),
            )?;
        }
        sheet_rels.entry(*sheet).or_default().push_str(&format!(
            "<Relationship Id=\"rId{rid}\" Type=\"{NS_R}/drawing\" Target=\"../drawings/drawing{d}.xml\"/>"
        ));
    }

    // Pivot tables with their caches.
    let pivot_lists: Vec<(usize, usize, &[crate::SheetPivot])> = w
        .pivot_sheets
        .iter()
        .filter_map(|(n, rid, feed)| {
            book.keep
                .and_then(|k| k.sheets.get(*feed))
                .map(|s| (*n, *rid, s.pivots.as_slice()))
        })
        .collect();
    let pivots = crate::pivot::build_pivots(
        &pivot_lists,
        &crate::pivot::FormatIds {
            id: &|code| pivot_fmts.get(code).copied().unwrap_or(0),
            date: opts.date_system,
        },
    );
    for name in &pivots.failed {
        w.warn(format!("pivot table '{name}' could not be written"));
    }
    for (path, bytes) in &pivots.files {
        w.small(path, bytes)?;
    }
    for (sheet, rel) in &pivots.sheet_rels {
        sheet_rels.entry(*sheet).or_default().push_str(rel);
    }

    // Workbook.
    let mut wb = Vec::with_capacity(1024);
    wb.extend_from_slice(XML_DECL.as_bytes());
    wb.extend_from_slice(format!("<workbook xmlns=\"{NS_MAIN}\" xmlns:r=\"{NS_R}\">").as_bytes());
    if opts.date_system == DateSystem::Y1904 {
        wb.extend_from_slice(b"<workbookPr date1904=\"1\"/>");
    } else {
        wb.extend_from_slice(b"<workbookPr/>");
    }
    // Split parts of one feed share its state. The active tab must be a visible sheet.
    let state_of = |s: &SheetOut| {
        book.sheets
            .get(s.feed)
            .map_or(SheetState::Visible, |f| f.state())
    };
    let first_visible = w
        .sheets
        .iter()
        .position(|s| state_of(s) == SheetState::Visible);
    // Excel needs one visible sheet (it repairs the file otherwise): when every sheet is
    // hidden, the first is written visible.
    let active = w
        .sheets
        .iter()
        .position(|s| s.feed == w.active_feed)
        .unwrap_or(0);
    let force_visible = first_visible.is_none() && !w.sheets.is_empty();
    if force_visible {
        let name = w.sheets[0].name.clone();
        w.warn(format!(
            "every sheet was hidden; '{name}' is saved visible (Excel needs one visible sheet)"
        ));
    }
    wb.extend_from_slice(
        format!("<bookViews><workbookView activeTab=\"{active}\"/></bookViews><sheets>").as_bytes(),
    );
    for (i, s) in w.sheets.iter().enumerate() {
        wb.extend_from_slice(b"<sheet name=\"");
        push_xml_attr(&mut wb, &s.name);
        wb.extend_from_slice(format!("\" sheetId=\"{}\"", i + 1).as_bytes());
        match state_of(s) {
            _ if force_visible && i == 0 => {}
            SheetState::Visible => {}
            SheetState::Hidden => wb.extend_from_slice(b" state=\"hidden\""),
            SheetState::VeryHidden => wb.extend_from_slice(b" state=\"veryHidden\""),
        }
        wb.extend_from_slice(format!(" r:id=\"rId{}\"/>", i + 1).as_bytes());
    }
    wb.extend_from_slice(b"</sheets>");
    // External links of the opened file, parts verbatim: formulas keep their `[n]`.
    let links: &[crate::external::KeptExternalLink] =
        book.keep.map_or(&[], |k| k.external_links.as_slice());
    let link_base = w.sheets.len() + 3 + usize::from(w.uses_dynamic);
    let link_rid = |i: usize| link_base + i;
    if !links.is_empty() {
        wb.extend_from_slice(b"<externalReferences>");
        for i in 0..links.len() {
            wb.extend_from_slice(
                format!("<externalReference r:id=\"rId{}\"/>", link_rid(i)).as_bytes(),
            );
        }
        wb.extend_from_slice(b"</externalReferences>");
    }
    let first_part = |feed: usize| w.sheets.iter().position(|s| s.feed == feed);
    let mut names = Vec::new();
    let mut seen: FxHashSet<(String, Option<usize>)> = FxHashSet::default();
    for n in book.names {
        let scope = match n.scope {
            None => None,
            Some(id) => match first_part(id.0 as usize) {
                Some(p) => Some(p),
                None => {
                    names.push(Err(format!(
                        "defined name '{}' dropped: its sheet scope {} does not exist",
                        n.name, id.0
                    )));
                    continue;
                }
            },
        };
        if n.name.is_empty() || !seen.insert((n.name.to_lowercase(), scope)) {
            names.push(Err(format!(
                "defined name '{}' dropped: empty or duplicate",
                n.name
            )));
            continue;
        }
        names.push(Ok((n, scope)));
    }
    if names.iter().any(|n| n.is_ok()) {
        wb.extend_from_slice(b"<definedNames>");
        for (n, scope) in names.iter().flatten() {
            wb.extend_from_slice(b"<definedName name=\"");
            push_xml_attr(&mut wb, &n.name);
            wb.push(b'"');
            if let Some(s) = scope {
                wb.extend_from_slice(format!(" localSheetId=\"{s}\"").as_bytes());
            }
            if n.hidden || n.name.starts_with("_xlnm._FilterDatabase") {
                wb.extend_from_slice(b" hidden=\"1\"");
            }
            wb.push(b'>');
            let r = n.refers_to.strip_prefix('=').unwrap_or(&n.refers_to);
            push_ooxml_text(&mut wb, &restore_xlfn(&strip_xlfn(r)));
            wb.extend_from_slice(b"</definedName>");
        }
        wb.extend_from_slice(b"</definedNames>");
    }
    for msg in names.into_iter().filter_map(|n| n.err()) {
        w.warn(msg);
    }
    wb.extend_from_slice(b"<calcPr calcId=\"191029\"");
    if opts.full_calc_on_load {
        wb.extend_from_slice(b" fullCalcOnLoad=\"1\"");
    }
    wb.extend_from_slice(b"/>");
    // CT_Workbook: calcPr, oleSize, customWorkbookViews, pivotCaches, ...
    let pivot_rid = |k: usize| link_base + links.len() + k;
    if pivots.caches > 0 {
        wb.extend_from_slice(b"<pivotCaches>");
        for k in 1..=pivots.caches {
            wb.extend_from_slice(
                format!("<pivotCache cacheId=\"{k}\" r:id=\"rId{}\"/>", pivot_rid(k)).as_bytes(),
            );
        }
        wb.extend_from_slice(b"</pivotCaches>");
    }
    wb.extend_from_slice(b"</workbook>");
    w.small("xl/workbook.xml", &wb)?;

    let n = w.sheets.len();
    if w.uses_dynamic {
        w.small("xl/metadata.xml", METADATA_XML.as_bytes())?;
    }
    for (i, l) in links.iter().enumerate() {
        w.small(
            &format!("xl/externalLinks/externalLink{}.xml", i + 1),
            &l.part,
        )?;
        if let Some(r) = &l.rels {
            w.small(
                &format!("xl/externalLinks/_rels/externalLink{}.xml.rels", i + 1),
                r,
            )?;
        }
    }
    // External hyperlink targets.
    for (sheet, rid, target) in std::mem::take(&mut w.link_rels) {
        let mut t = Vec::new();
        push_xml_attr(&mut t, &target);
        sheet_rels.entry(sheet).or_default().push_str(&format!(
            "<Relationship Id=\"rId{rid}\" Type=\"{NS_R}/hyperlink\" Target=\"{}\" TargetMode=\"External\"/>",
            String::from_utf8_lossy(&t)
        ));
    }
    // Table parts and their relationships.
    let parts = std::mem::take(&mut w.table_parts);
    for (sheet, rid, id, xml) in &parts {
        w.small(&format!("xl/tables/table{id}.xml"), xml)?;
        sheet_rels.entry(*sheet).or_default().push_str(&format!(
            "<Relationship Id=\"rId{rid}\" Type=\"{NS_R}/table\" Target=\"../tables/table{id}.xml\"/>"
        ));
    }
    for (sheet, body) in &sheet_rels {
        let r = format!(
            "{XML_DECL}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{body}</Relationships>"
        );
        w.small(
            &format!("xl/worksheets/_rels/sheet{sheet}.xml.rels"),
            r.as_bytes(),
        )?;
    }
    let mut rels = String::with_capacity(512);
    rels.push_str(XML_DECL);
    rels.push_str(
        "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
    );
    for i in 1..=n {
        rels.push_str(&format!("<Relationship Id=\"rId{i}\" Type=\"{NS_R}/worksheet\" Target=\"worksheets/sheet{i}.xml\"/>"));
    }
    rels.push_str(&format!(
        "<Relationship Id=\"rId{}\" Type=\"{NS_R}/styles\" Target=\"styles.xml\"/>",
        n + 1
    ));
    rels.push_str(&format!(
        "<Relationship Id=\"rId{}\" Type=\"{NS_R}/sharedStrings\" Target=\"sharedStrings.xml\"/>",
        n + 2
    ));
    if w.uses_dynamic {
        rels.push_str(&format!(
            "<Relationship Id=\"rId{}\" Type=\"{NS_R}/sheetMetadata\" Target=\"metadata.xml\"/>",
            n + 3
        ));
    }
    for i in 0..links.len() {
        rels.push_str(&format!(
            "<Relationship Id=\"rId{}\" Type=\"{NS_R}/externalLink\" Target=\"externalLinks/externalLink{}.xml\"/>",
            link_rid(i),
            i + 1
        ));
    }
    // The persons part the threaded comments refer to.
    let persons = book
        .keep
        .and_then(|k| k.persons.as_ref())
        .filter(|_| !w.threaded.is_empty());
    if let Some(p) = persons {
        w.small("xl/persons/person.xml", p)?;
        rels.push_str(&format!(
            "<Relationship Id=\"rId{}\" Type=\"{NS_PERSON_REL}\" Target=\"persons/person.xml\"/>",
            link_base + links.len()
        ));
    }
    // The theme the colours of formats and of kept charts name.
    let of_drawings = || drawings.iter().find_map(|(_, _, out)| out.theme.clone());
    let theme = book.styles.theme.clone().or_else(of_drawings);
    if let Some(t) = &theme {
        w.small("xl/theme/theme1.xml", t)?;
        rels.push_str(&format!(
            "<Relationship Id=\"rIdTheme\" Type=\"{NS_R}/theme\" Target=\"theme/theme1.xml\"/>"
        ));
    }
    for k in 1..=pivots.caches {
        rels.push_str(&format!(
            "<Relationship Id=\"rId{}\" Type=\"{NS_R}/pivotCacheDefinition\" Target=\"pivotCache/pivotCacheDefinition{k}.xml\"/>",
            pivot_rid(k)
        ));
    }
    rels.push_str("</Relationships>");
    w.small("xl/_rels/workbook.xml.rels", rels.as_bytes())?;

    let mut ct = String::with_capacity(1024);
    ct.push_str(XML_DECL);
    ct.push_str("<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">");
    ct.push_str("<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>");
    ct.push_str("<Default Extension=\"xml\" ContentType=\"application/xml\"/>");
    if !w.commented.is_empty() {
        ct.push_str("<Default Extension=\"vml\" ContentType=\"application/vnd.openxmlformats-officedocument.vmlDrawing\"/>");
    }
    for (ext, typ) in &image_types {
        let mut t = Vec::new();
        push_xml_attr(&mut t, typ);
        ct.push_str(&format!(
            "<Default Extension=\"{ext}\" ContentType=\"{}\"/>",
            String::from_utf8_lossy(&t)
        ));
    }
    ct.push_str("<Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>");
    for i in 1..=n {
        ct.push_str(&format!("<Override PartName=\"/xl/worksheets/sheet{i}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"));
    }
    for (n, _) in &w.commented {
        ct.push_str(&format!("<Override PartName=\"/xl/comments{n}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml\"/>"));
    }
    for n in &w.threaded {
        ct.push_str(&format!("<Override PartName=\"/xl/threadedComments/threadedComment{n}.xml\" ContentType=\"{CT_THREADED}\"/>"));
    }
    if persons.is_some() {
        ct.push_str(&format!(
            "<Override PartName=\"/xl/persons/person.xml\" ContentType=\"{CT_PERSON}\"/>"
        ));
    }
    ct.push_str("<Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>");
    if theme.is_some() {
        ct.push_str("<Override PartName=\"/xl/theme/theme1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.theme+xml\"/>");
    }
    ct.push_str("<Override PartName=\"/xl/sharedStrings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml\"/>");
    if w.uses_dynamic {
        ct.push_str("<Override PartName=\"/xl/metadata.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml\"/>");
    }
    for i in 0..links.len() {
        ct.push_str(&format!("<Override PartName=\"/xl/externalLinks/externalLink{}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.externalLink+xml\"/>", i + 1));
    }
    for (_, _, id, _) in &parts {
        ct.push_str(&format!("<Override PartName=\"/xl/tables/table{id}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml\"/>"));
    }
    for (d, (_, _, out)) in drawings.iter().enumerate() {
        ct.push_str(&format!(
            "<Override PartName=\"/xl/drawings/drawing{}.xml\" ContentType=\"{}\"/>",
            d + 1,
            crate::chart::CT_DRAWING
        ));
        for c in &out.charts {
            ct.push_str(&format!(
                "<Override PartName=\"/xl/charts/chart{}.xml\" ContentType=\"{}\"/>",
                c.no,
                crate::chart::CT_CHART
            ));
        }
    }
    for (name, typ) in &chart_types {
        let (mut n, mut t) = (Vec::new(), Vec::new());
        push_xml_attr(&mut n, name);
        push_xml_attr(&mut t, typ);
        ct.push_str(&format!(
            "<Override PartName=\"{}\" ContentType=\"{}\"/>",
            String::from_utf8_lossy(&n),
            String::from_utf8_lossy(&t)
        ));
    }
    for (name, typ) in &pivots.types {
        ct.push_str(&format!(
            "<Override PartName=\"{name}\" ContentType=\"{typ}\"/>"
        ));
    }
    ct.push_str("<Override PartName=\"/docProps/core.xml\" ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/>");
    ct.push_str("<Override PartName=\"/docProps/app.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.extended-properties+xml\"/>");
    ct.push_str("</Types>");
    w.small("[Content_Types].xml", ct.as_bytes())?;

    let root_rels = format!(
        "{XML_DECL}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"{NS_R}/officeDocument\" Target=\"xl/workbook.xml\"/>\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties\" Target=\"docProps/core.xml\"/>\
<Relationship Id=\"rId3\" Type=\"{NS_R}/extended-properties\" Target=\"docProps/app.xml\"/>\
</Relationships>"
    );
    w.small("_rels/.rels", root_rels.as_bytes())?;

    let now = now_w3c();
    let core = format!(
        "{XML_DECL}<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" \
xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:dcterms=\"http://purl.org/dc/terms/\" \
xmlns:dcmitype=\"http://purl.org/dc/dcmitype/\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\
<dc:creator>vastgrid</dc:creator>\
<dcterms:created xsi:type=\"dcterms:W3CDTF\">{now}</dcterms:created>\
<dcterms:modified xsi:type=\"dcterms:W3CDTF\">{now}</dcterms:modified>\
</cp:coreProperties>"
    );
    w.small("docProps/core.xml", core.as_bytes())?;
    let app = format!(
        "{XML_DECL}<Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\" \
xmlns:vt=\"http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes\">\
<Application>vastgrid</Application></Properties>"
    );
    w.small("docProps/app.xml", app.as_bytes())?;

    let inner = w.zip.finish().map_err(zip_err)?;
    let file = inner.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    let mut report = w.report;
    if w.warn_more > 0 {
        report
            .warnings
            .push(format!("... and {} more warnings", w.warn_more));
    }
    report.sheets = w.sheets.into_iter().map(|s| s.name).collect();
    progress(1.0);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sst_dedupe_is_exact() {
        let mut sst = Sst::new(None).unwrap();
        let a = sst.add("alpha").unwrap();
        let b = sst.add("beta").unwrap();
        assert_ne!(a, b);
        assert_eq!(sst.add("alpha").unwrap(), a);
        // Many distinct strings never share an index (a hash-only key could collide).
        let mut seen = FxHashSet::default();
        for i in 0..50_000u32 {
            assert!(seen.insert(sst.add(&format!("s{i}")).unwrap()));
        }
        assert_eq!(sst.unique, 50_002);
        assert_eq!(sst.count, 50_003);
        // Past the memory budget new strings are written undeduplicated but still exact.
        sst.map_bytes = SST_DEDUPE_BYTES;
        let x = sst.add("over budget").unwrap();
        let y = sst.add("over budget").unwrap();
        assert_ne!(x, y);
        assert_eq!(sst.add("alpha").unwrap(), a);
    }

    #[test]
    fn sheet_name_rules() {
        assert_eq!(sanitize_sheet_name("a/b\\c?d*e[f]g:h"), "a_b_c_d_e_f_g_h");
        assert_eq!(sanitize_sheet_name("'quoted'"), "quoted");
        assert_eq!(sanitize_sheet_name(""), "Sheet");
        assert_eq!(sanitize_sheet_name("History"), "History_");
        let long = "x".repeat(40);
        assert_eq!(sanitize_sheet_name(&long).len(), 31);
        let mut taken = FxHashSet::default();
        assert_eq!(unique_name("Data", &mut taken), "Data");
        assert_eq!(unique_name("data", &mut taken), "data (2)");
        assert_eq!(unique_name("DATA", &mut taken), "DATA (3)");
        let n = unique_name(&long, &mut taken);
        let n2 = unique_name(&long, &mut taken);
        assert_eq!(n.len(), 31);
        assert_eq!(n2, format!("{} (2)", "x".repeat(27)));
        assert_eq!(split_name("Big", 2, &mut taken), "Big (2)");
        // A taken number is skipped, not suffixed again.
        assert_eq!(split_name("Big", 2, &mut taken), "Big (3)");
        assert_eq!(
            split_name(&long, 3, &mut taken),
            format!("{} (3)", "x".repeat(27))
        );
    }

    #[test]
    fn styles_dedupe_and_remap() {
        let st = StyleSheet {
            custom_numfmts: vec![
                (170, "0.000".into()),
                (171, "0.000".into()),
                (172, "yyyy".into()),
            ],
            xfs: vec![
                CellXf::default(),
                CellXf {
                    numfmt_id: 170,
                    ..Default::default()
                },
                CellXf {
                    numfmt_id: 171,
                    ..Default::default()
                },
                CellXf {
                    numfmt_id: 14,
                    bold: true,
                    ..Default::default()
                },
                CellXf {
                    fill: Some([1, 2, 3]),
                    halign: HAlign::Right,
                    ..Default::default()
                },
                CellXf {
                    numfmt_id: 999,
                    ..Default::default()
                },
            ],
            default_font: None,
            ..Default::default()
        };
        let mut s = StyleOut::build(&st);
        assert!(
            s.numfmts.is_empty(),
            "number formats are added on first use"
        );
        let (g1, g2) = (s.get(1), s.get(2));
        assert_eq!(g1, g2);
        assert_eq!(s.get(0), 0);
        assert_eq!(s.get(5), 0, "unknown custom id falls back to General");
        let (g3, g4) = (s.get(3), s.get(4));
        assert_eq!(s.xfs[g3 as usize], (14, 1, 0, 0, Arc::from("/>")));
        assert_eq!(s.xfs[g4 as usize].2, 2);
        assert_eq!(s.numfmts, vec![(164, "0.000".into())]);
        let xml = String::from_utf8(s.xml()).unwrap();
        let order = [
            "<numFmts",
            "<fonts",
            "<fills",
            "<borders",
            "<cellStyleXfs",
            "<cellXfs",
            "<cellStyles",
            "<dxfs",
            "<tableStyles",
        ];
        let pos: Vec<usize> = order.iter().map(|t| xml.find(t).unwrap()).collect();
        assert!(pos.windows(2).all(|p| p[0] < p[1]), "{xml}");
    }
}
