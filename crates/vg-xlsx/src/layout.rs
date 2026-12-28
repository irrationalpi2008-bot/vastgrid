//! How a sheet is shown and printed: frozen panes, zoom and the other view settings, tab colour,
//! row heights, hidden and grouped rows and columns, the sheet's own AutoFilter, page setup,
//! margins, headers and footers and page breaks. vg-doc does not use any of it; it is carried from the opened file to the saved one (see [`crate::KeptSheet`]) and
//! follows inserted and deleted rows and columns.
//!
//! Only the attributes listed here are kept, and only with values the schema allows: Excel
//! refuses ("repairs") a file with others, so what is written does not depend on the file
//! having been a valid one.
use crate::keep::AxisRemap;
use crate::lines::{self, LineFormat, Run};
use crate::tables::SheetFilter;
use quick_xml::events::BytesStart;
use std::sync::Arc;
use vg_core::{CellRange, MAX_COLS_XLSX, MAX_ROWS_XLSX};

/// The tallest row, in points.
const MAX_ROW_HEIGHT: f64 = 409.5;
/// The most page breaks Excel has on a sheet, each way.
const MAX_BREAKS: usize = 1026;
/// The most characters of a header or footer.
const MAX_HEADER_CHARS: usize = 255;

/// The values an attribute can have.
enum Kind {
    Bool,
    Int(u64, u64),
    Num(f64, f64),
    One(&'static [&'static str]),
    Argb,
    /// A length with its unit, like `100mm`.
    Length,
}
use Kind::{Argb, Bool, Int, Length, Num, One};

type Spec = &'static [(&'static str, Kind)];

const ANY: Kind = Int(0, u32::MAX as u64);

const TAB_COLOR: Spec = &[
    ("auto", Bool),
    ("indexed", ANY),
    ("rgb", Argb),
    ("theme", ANY),
    ("tint", Num(-1.0, 1.0)),
];
const OUTLINE_PR: Spec = &[
    ("applyStyles", Bool),
    ("summaryBelow", Bool),
    ("summaryRight", Bool),
    ("showOutlineSymbols", Bool),
];
const PAGE_PR: Spec = &[("autoPageBreaks", Bool), ("fitToPage", Bool)];
const VIEW: Spec = &[
    ("showFormulas", Bool),
    ("showGridLines", Bool),
    ("showRowColHeaders", Bool),
    ("showZeros", Bool),
    ("rightToLeft", Bool),
    ("showRuler", Bool),
    ("showOutlineSymbols", Bool),
    ("defaultGridColor", Bool),
    ("showWhiteSpace", Bool),
    ("view", One(&["normal", "pageBreakPreview", "pageLayout"])),
    ("colorId", Int(0, 64)),
    ("zoomScale", Int(10, 400)),
    ("zoomScaleNormal", Int(0, 400)),
    ("zoomScaleSheetLayoutView", Int(0, 400)),
    ("zoomScalePageLayoutView", Int(0, 400)),
];
/// Of a pane that is split but not frozen (its place is a distance, not a number of cells).
const SPLIT: Spec = &[
    ("xSplit", Num(0.0, 1e9)),
    ("ySplit", Num(0.0, 1e9)),
    (
        "activePane",
        One(&["bottomRight", "topRight", "bottomLeft", "topLeft"]),
    ),
];
const FORMAT: Spec = &[
    ("baseColWidth", Int(0, 255)),
    ("defaultColWidth", Num(0.0, 255.0)),
    ("defaultRowHeight", Num(0.0, MAX_ROW_HEIGHT)),
    ("customHeight", Bool),
    ("thickTop", Bool),
    ("thickBottom", Bool),
];
const PRINT_OPTIONS: Spec = &[
    ("horizontalCentered", Bool),
    ("verticalCentered", Bool),
    ("headings", Bool),
    ("gridLines", Bool),
    ("gridLinesSet", Bool),
];
const MARGIN: Kind = Num(0.0, 49.0);
const MARGINS: Spec = &[
    ("left", MARGIN),
    ("right", MARGIN),
    ("top", MARGIN),
    ("bottom", MARGIN),
    ("header", MARGIN),
    ("footer", MARGIN),
];
const PAGE_SETUP: Spec = &[
    ("paperSize", Int(0, 65535)),
    ("paperHeight", Length),
    ("paperWidth", Length),
    ("scale", Int(10, 400)),
    ("firstPageNumber", ANY),
    ("fitToWidth", Int(0, 32767)),
    ("fitToHeight", Int(0, 32767)),
    ("pageOrder", One(&["downThenOver", "overThenDown"])),
    ("orientation", One(&["default", "portrait", "landscape"])),
    ("usePrinterDefaults", Bool),
    ("blackAndWhite", Bool),
    ("draft", Bool),
    ("cellComments", One(&["none", "asDisplayed", "atEnd"])),
    ("useFirstPageNumber", Bool),
    ("errors", One(&["displayed", "blank", "dash", "NA"])),
    ("horizontalDpi", ANY),
    ("verticalDpi", ANY),
    ("copies", Int(1, 32767)),
];
const HEADER_FOOTER: Spec = &[
    ("differentOddEven", Bool),
    ("differentFirst", Bool),
    ("scaleWithDoc", Bool),
    ("alignWithMargins", Bool),
];
/// The texts of a `<headerFooter>`, in the order the schema has them.
const HEADERS: [&str; 6] = [
    "oddHeader",
    "oddFooter",
    "evenHeader",
    "evenFooter",
    "firstHeader",
    "firstFooter",
];

impl Kind {
    /// `v` in the form it is written in; `None` when it is not such a value.
    fn read(&self, v: &str) -> Option<String> {
        let v = v.trim();
        match self {
            Bool => match v {
                "1" | "true" => Some("1".into()),
                "0" | "false" => Some("0".into()),
                _ => None,
            },
            Int(lo, hi) => v
                .parse::<u64>()
                .ok()
                .filter(|n| (lo..=hi).contains(&n))
                .map(|n| n.to_string()),
            Num(lo, hi) => number(v, *lo, *hi).map(|n| n.to_string()),
            One(names) => names.contains(&v).then(|| v.to_string()),
            Argb => (v.len() == 8 && v.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| v.to_ascii_uppercase()),
            Length => {
                let unit = ["mm", "cm", "in", "pt", "pc", "pi"]
                    .into_iter()
                    .find(|u| v.ends_with(u))?;
                let n = number(v.strip_suffix(unit)?, 0.0, 1e6)?;
                Some(format!("{n}{unit}"))
            }
        }
    }
}

fn number(v: &str, lo: f64, hi: f64) -> Option<f64> {
    v.trim()
        .parse::<f64>()
        .ok()
        .filter(|n| (lo..=hi).contains(n))
}

fn value(e: &BytesStart<'_>, name: &str) -> Option<String> {
    e.attributes()
        .with_checks(false)
        .flatten()
        .find(|a| a.key.as_ref() == name.as_bytes())
        .and_then(|a| a.unescape_value().ok())
        .map(|v| v.into_owned())
}

/// Whether an attribute is there and true.
fn flag(v: Option<String>) -> bool {
    v.is_some_and(|v| matches!(v.trim(), "1" | "true"))
}

/// The attributes `spec` of `e` as they are written: ` name="value"` each.
fn attrs(e: &BytesStart<'_>, spec: Spec) -> String {
    let mut out = String::new();
    for (name, kind) in spec {
        if let Some(v) = value(e, name).and_then(|v| kind.read(&v)) {
            out.push_str(&format!(" {name}=\"{v}\""));
        }
    }
    out
}

/// Rows and columns that stay in place while the rest scrolls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Frozen {
    /// The first of them (what was scrolled away when they were frozen cannot be reached).
    row: u32,
    col: u32,
    rows: u32,
    cols: u32,
}

/// How a sheet is shown and printed, as its file says.
#[derive(Clone, Debug, Default)]
pub struct KeptLayout {
    tab_color: String,
    outline_pr: String,
    page_pr: String,
    view: String,
    frozen: Option<Frozen>,
    split: String,
    format: String,
    /// The rows the file does not have are hidden (`zeroHeight`).
    zero_height: bool,
    /// The rows and the columns with a format of their own, in order.
    rows: Arc<[Run]>,
    cols: Arc<[Run]>,
    filter: Option<SheetFilter>,
    print_options: String,
    margins: String,
    page_setup: String,
    header_attrs: String,
    headers: [Option<String>; 6],
    /// The rows and columns a manual page break is before, with the cells it goes over.
    row_breaks: Vec<(u32, u32, u32)>,
    col_breaks: Vec<(u32, u32, u32)>,
    /// The rows are written in another order: what is kept of them does not move.
    reordered: bool,
}

/// Collects a [`KeptLayout`] while a worksheet is read.
#[derive(Default)]
pub(crate) struct LayoutReader {
    out: KeptLayout,
    row_runs: Vec<Run>,
    col_runs: Vec<Run>,
    /// Inside `<customSheetViews>`, whose settings have the same names, or `<rowBreaks>`
    /// (`<colBreaks>`: false).
    custom: bool,
    rows: bool,
    views: usize,
    default_width: Option<f32>,
}

impl LayoutReader {
    /// The width of columns the file gives none, in characters (Excel's when it does not say).
    pub fn default_width(&self) -> f32 {
        self.default_width.unwrap_or(9.140625)
    }

    /// Whether an element met now is the sheet's own, not one of a saved view of it.
    pub fn is_own(&self) -> bool {
        !self.custom
    }

    /// The sheet's AutoFilter; `Err`: one that cannot be kept, with the place it is at. The rows
    /// it hides are shown then: there would be no filter to show them with.
    pub fn filter(&mut self, f: Result<SheetFilter, Option<CellRange>>) {
        match f {
            Ok(f) => self.out.filter = Some(f),
            Err(Some(r)) => {
                let (lo, hi) = (r.r0 as u32, r.r1 as u32);
                self.row_runs = lines::show(&self.row_runs, lo, hi, self.out.zero_height);
            }
            Err(None) => {}
        }
    }

    /// An element of the worksheet outside its extensions. The index of the header or footer
    /// when it is one: its text is for [`Self::header`].
    pub fn start(&mut self, e: &BytesStart<'_>, empty: bool) -> Option<usize> {
        let ln = e.local_name();
        let name = ln.as_ref();
        if name == b"customSheetViews" {
            self.custom = !empty;
        }
        if self.custom {
            return None;
        }
        let o = &mut self.out;
        match name {
            b"tabColor" => o.tab_color = attrs(e, TAB_COLOR),
            b"outlinePr" => o.outline_pr = attrs(e, OUTLINE_PR),
            b"pageSetUpPr" => o.page_pr = attrs(e, PAGE_PR),
            b"sheetView" => {
                self.views += 1;
                // More than one: other windows of the workbook.
                if self.views == 1 {
                    o.view = attrs(e, VIEW);
                    let at = value(e, "topLeftCell");
                    let at = at.and_then(|v| crate::util::parse_rect(v.as_bytes()));
                    let (row, col) = at.map_or((0, 0), |r| (r.r0, r.c0));
                    o.frozen = Some(Frozen {
                        row,
                        col,
                        rows: 0,
                        cols: 0,
                    });
                }
            }
            b"pane" if self.views == 1 => {
                let frozen = value(e, "state").is_some_and(|s| s.starts_with("frozen"));
                if !frozen {
                    o.split = attrs(e, SPLIT);
                } else if let Some(f) = &mut o.frozen {
                    let n = |name, max: u32| {
                        value(e, name)
                            .and_then(|v| number(&v, 0.0, f64::from(max - 1)))
                            .map_or(0, |n| n as u32)
                    };
                    f.rows = n("ySplit", MAX_ROWS_XLSX as u32);
                    f.cols = n("xSplit", MAX_COLS_XLSX);
                }
            }
            b"sheetFormatPr" => {
                o.format = attrs(e, FORMAT);
                self.default_width =
                    value(e, "defaultColWidth").and_then(|v| v.trim().parse().ok());
                o.zero_height = flag(value(e, "zeroHeight"));
            }
            b"printOptions" => o.print_options = attrs(e, PRINT_OPTIONS),
            b"pageMargins" => {
                o.margins = attrs(e, MARGINS);
                // All of them are required.
                if o.margins.matches('=').count() != MARGINS.len() {
                    o.margins.clear();
                }
            }
            b"pageSetup" => o.page_setup = attrs(e, PAGE_SETUP),
            b"headerFooter" => o.header_attrs = attrs(e, HEADER_FOOTER),
            b"rowBreaks" => self.rows = true,
            b"colBreaks" => self.rows = false,
            b"brk" => {
                let n = |name| value(e, name).and_then(|v| v.trim().parse::<u32>().ok());
                let manual = flag(value(e, "man"));
                let (list, max, over) = if self.rows {
                    (&mut o.row_breaks, MAX_ROWS_XLSX as u32, MAX_COLS_XLSX)
                } else {
                    (&mut o.col_breaks, MAX_COLS_XLSX, MAX_ROWS_XLSX as u32)
                };
                if let Some(id) = n("id").filter(|id| manual && (1..max).contains(id)) {
                    let to = n("max").unwrap_or(over - 1).min(over - 1);
                    if list.len() < MAX_BREAKS {
                        list.push((id, n("min").unwrap_or(0).min(to), to));
                    }
                }
            }
            _ if empty => {}
            _ => return HEADERS.iter().position(|h| h.as_bytes() == name),
        }
        None
    }

    pub fn end(&mut self, name: &[u8]) {
        if name == b"customSheetViews" {
            self.custom = false;
        }
    }

    /// The text (escaped) of the header or footer `i`; whether it could be kept.
    pub fn header(&mut self, i: usize, text: &[u8]) -> bool {
        let text = String::from_utf8_lossy(text);
        let Ok(text) = quick_xml::escape::unescape(&text) else {
            return false;
        };
        // `&G` is a picture, which is not carried over (`&&G` is an ampersand and a G).
        let mut out = String::new();
        let mut it = text
            .chars()
            .filter(|c| (!c.is_control() || *c == '\n') && !matches!(c, '\u{FFFE}' | '\u{FFFF}'));
        while let Some(c) = it.next() {
            if c != '&' {
                out.push(c);
                continue;
            }
            match it.next() {
                Some('G' | 'g') => {}
                next => {
                    out.push('&');
                    out.extend(next);
                }
            }
        }
        let fits = out.encode_utf16().count() <= MAX_HEADER_CHARS;
        if fits && !out.is_empty() {
            self.out.headers[i] = Some(out);
        }
        fits
    }

    /// What the attributes of the element of a row say. `ht`: the height the user gave it.
    pub fn row(&mut self, row: u32, ht: Option<&[u8]>, fmt: LineFormat) {
        if self.row_runs.last().is_some_and(|l| row <= l.hi) {
            return;
        }
        let ht = ht
            .and_then(|v| std::str::from_utf8(v).ok())
            .and_then(|v| number(v, 0.0, MAX_ROW_HEIGHT));
        // No height at all is another way to hide a row.
        let hidden = fmt.hidden || ht == Some(0.0);
        let fmt = LineFormat {
            ht: ht.map(|h| h as f32).filter(|h| *h > 0.0),
            hidden,
            listed: self.out.zero_height && !hidden,
            ..fmt
        };
        lines::push(&mut self.row_runs, row, row, fmt);
    }

    /// The same for the columns `lo..=hi`.
    pub fn cols(&mut self, lo: u32, hi: u32, fmt: LineFormat) {
        if !fmt.is_default() && self.col_runs.len() < MAX_COLS_XLSX as usize {
            self.col_runs.push(Run { lo, hi, fmt });
        }
    }

    pub fn finish(self) -> KeptLayout {
        let mut out = self.out;
        out.rows = Arc::from(self.row_runs);
        let mut cols = self.col_runs;
        cols.sort_by_key(|r| r.lo);
        let mut own: Vec<Run> = Vec::new();
        let mut from = 0;
        for c in cols {
            // Those that overlap are not valid: the first counts.
            lines::push(&mut own, c.lo.max(from), c.hi, c.fmt);
            from = from.max(c.hi + 1);
        }
        out.cols = Arc::from(own);
        out.frozen = out.frozen.filter(|f| {
            f.rows + f.cols > 0
                && f.row + f.rows < MAX_ROWS_XLSX as u32
                && f.col + f.cols < MAX_COLS_XLSX
        });
        for l in [&mut out.row_breaks, &mut out.col_breaks] {
            l.sort_unstable();
            l.dedup_by_key(|b| b.0);
        }
        out
    }
}

/// Where the line before `at` is: before the same row (or column), or if that was deleted, after
/// what is left before it. `None`: nothing is.
fn moved_line(at: u32, span: &dyn Fn(u32, u32) -> Option<(u32, u32)>) -> Option<u32> {
    span(at, at)
        .map(|s| s.0)
        .or_else(|| span(0, at.checked_sub(1)?).map(|s| s.1 + 1))
        .filter(|n| *n > 0)
}

/// The first and the number of the frozen rows (or columns) `at..at + n` of a sheet of `max`.
fn moved_frozen(
    at: u32,
    n: u32,
    max: u32,
    span: &dyn Fn(u32, u32) -> Option<(u32, u32)>,
) -> (u32, u32) {
    if n == 0 {
        return (at, 0);
    }
    let Some((lo, hi)) = span(at, at + n - 1) else {
        return (0, 0);
    };
    let lo = if at == 0 { 0 } else { lo };
    // One is left to scroll.
    (lo, (hi + 1).min(max - 1).saturating_sub(lo))
}

fn move_breaks(
    list: &mut Vec<(u32, u32, u32)>,
    max: u32,
    span: &dyn Fn(u32, u32) -> Option<(u32, u32)>,
) {
    for b in list.iter_mut() {
        b.0 = moved_line(b.0, span).unwrap_or(0);
    }
    list.retain(|b| (1..max).contains(&b.0));
    list.dedup_by_key(|b| b.0);
}

impl KeptLayout {
    pub(crate) fn rows(&self) -> &Arc<[Run]> {
        &self.rows
    }

    pub(crate) fn cols(&self) -> &[Run] {
        &self.cols
    }

    pub(crate) fn filter(&self) -> Option<&SheetFilter> {
        self.filter.as_ref()
    }

    /// How many columns the sheet's own AutoFilter filters by; `None`: it has no filter.
    pub fn filtered_columns(&self) -> Option<usize> {
        self.filter.as_ref().map(SheetFilter::criteria)
    }

    /// Whether the sheet's own AutoFilter says how its rows were sorted.
    pub fn filter_sorts(&self) -> bool {
        self.filter
            .as_ref()
            .is_some_and(|f| f.settings.sort.is_some())
    }

    /// The memory taken by what grows with the sheet.
    pub(crate) fn size(&self) -> usize {
        std::mem::size_of_val(&*self.rows) + self.filter.as_ref().map_or(0, SheetFilter::size)
    }

    /// Leaves out what is about single rows, and the filter that hides some.
    pub(crate) fn drop_rows(&mut self) {
        self.rows = Arc::default();
        self.zero_height = false;
        self.filter = None;
    }

    /// Whether single rows have settings (a height, a page break before them, hidden, in a
    /// group), or the sheet hides those it does not have.
    pub fn has_row_settings(&self) -> bool {
        self.zero_height || !self.rows.is_empty() || !self.row_breaks.is_empty()
    }

    /// For a further worksheet of a sheet that does not fit in one: its rows are others, so what
    /// is about rows goes.
    pub(crate) fn continued(mut self) -> KeptLayout {
        self.reorder_rows();
        if let Some(f) = &mut self.frozen {
            (f.row, f.rows) = (0, 0);
        }
        self.frozen = self.frozen.filter(|f| f.cols > 0);
        self
    }

    /// The rows are written in the order of a view: what is about single rows goes.
    pub(crate) fn reorder_rows(&mut self) {
        self.drop_rows();
        self.row_breaks.clear();
        self.reordered = true;
    }

    /// Moves what is about rows and columns. Those inserted among rows of one height or in a group
    /// are like them, but never hidden; those above or among the frozen rows are frozen too.
    pub(crate) fn remap(&mut self, m: &dyn AxisRemap, rows: u32, cols: u32) {
        let row = |lo, hi| m.rows(lo, hi).filter(|s| s.0 < rows);
        let col = |lo, hi| m.cols(lo, hi).filter(|s| s.0 < cols);
        if let Some(f) = &mut self.frozen {
            if !self.reordered {
                (f.row, f.rows) = moved_frozen(f.row, f.rows, rows, &row);
            }
            (f.col, f.cols) = moved_frozen(f.col, f.cols, cols, &col);
        }
        self.frozen = self.frozen.filter(|f| f.rows + f.cols > 0);
        let zero = self.zero_height;
        if !self.rows.is_empty() {
            let now = |lo, hi, f: &mut dyn FnMut(u32, u32)| m.row_pieces(lo, hi, f);
            self.rows = lines::remap(&self.rows, rows, zero, &now).into();
        }
        if !self.cols.is_empty() {
            let now = |lo, hi, f: &mut dyn FnMut(u32, u32)| m.col_pieces(lo, hi, f);
            self.cols = lines::remap(&self.cols, cols, false, &now).into();
        }
        if let Some(f) = self.filter.take() {
            let area = f.range;
            let n = f.criteria();
            self.filter = f.remap(&row, &col);
            // Without all of what hid them, rows would stay hidden for no reason to be seen.
            if self.filtered_columns().unwrap_or(0) < n {
                if let Some(f) = &mut self.filter {
                    f.settings.columns.retain(|c| c.xml.is_empty());
                }
                if let Some((lo, hi)) = row(area.r0 as u32, area.r1 as u32) {
                    self.rows = lines::show(&self.rows, lo, hi, zero).into();
                }
            }
        }
        if !self.reordered {
            move_breaks(&mut self.row_breaks, rows, &row);
        }
        move_breaks(&mut self.col_breaks, cols, &col);
    }

    /// `<sheetPr>`, which comes first in the worksheet.
    pub(crate) fn write_properties(&self, b: &mut Vec<u8>) {
        let tag = |name: &str, attrs: &str| {
            if attrs.is_empty() {
                String::new()
            } else {
                format!("<{name}{attrs}/>")
            }
        };
        let s = tag("tabColor", &self.tab_color)
            + &tag("outlinePr", &self.outline_pr)
            + &tag("pageSetUpPr", &self.page_pr);
        let filtered = match self.filtered_columns() {
            Some(1..) => " filterMode=\"1\"",
            _ => "",
        };
        if !s.is_empty() {
            b.extend_from_slice(format!("<sheetPr{filtered}>{s}</sheetPr>").as_bytes());
        } else if !filtered.is_empty() {
            b.extend_from_slice(format!("<sheetPr{filtered}/>").as_bytes());
        }
    }

    /// The attributes of `<sheetView>` that are kept.
    pub(crate) fn view_attrs(&self) -> &str {
        &self.view
    }

    /// The first cell shown, as an attribute of `<sheetView>`, and the content of that.
    pub(crate) fn pane(&self) -> (String, String) {
        let a1 = |r: u32, c: u32| vg_core::a1(u64::from(r), c);
        let Some(f) = &self.frozen else {
            let split = match self.split.as_str() {
                "" => String::new(),
                s => format!("<pane{s}/>"),
            };
            return (String::new(), split);
        };
        let at = match (f.row, f.col) {
            (0, 0) => String::new(),
            (r, c) => format!(" topLeftCell=\"{}\"", a1(r, c)),
        };
        let (mut splits, mut pane) = (String::new(), "bottomRight");
        if f.cols > 0 {
            splits.push_str(&format!(" xSplit=\"{}\"", f.cols));
        } else {
            pane = "bottomLeft";
        }
        if f.rows > 0 {
            splits.push_str(&format!(" ySplit=\"{}\"", f.rows));
        } else {
            pane = "topRight";
        }
        let cell = a1(f.row + f.rows, f.col + f.cols);
        (
            at,
            format!(
                "<pane{splits} topLeftCell=\"{cell}\" activePane=\"{pane}\" state=\"frozen\"/>\
                 <selection pane=\"{pane}\" activeCell=\"{cell}\" sqref=\"{cell}\"/>"
            ),
        )
    }

    /// The attributes of `<sheetFormatPr>`.
    pub(crate) fn format_attrs(&self) -> String {
        let mut s = self.format.clone();
        if !s.contains(" defaultRowHeight=") {
            s.push_str(" defaultRowHeight=\"15\"");
        }
        if self.zero_height {
            s.push_str(" zeroHeight=\"1\"");
        }
        for (name, runs) in [("Row", &self.rows), ("Col", &self.cols)] {
            match lines::max_level(runs) {
                0 => {}
                n => s.push_str(&format!(" outlineLevel{name}=\"{n}\"")),
            }
        }
        s
    }

    /// From `<printOptions>` to `<colBreaks>`: what follows the hyperlinks.
    pub(crate) fn write_page(&self, b: &mut Vec<u8>) {
        let mut s = String::new();
        if !self.print_options.is_empty() {
            s.push_str(&format!("<printOptions{}/>", self.print_options));
        }
        s.push_str(&match self.margins.as_str() {
            "" => DEFAULT_MARGINS.to_string(),
            m => format!("<pageMargins{m}/>"),
        });
        if !self.page_setup.is_empty() {
            s.push_str(&format!("<pageSetup{}/>", self.page_setup));
        }
        if !self.header_attrs.is_empty() || self.headers.iter().any(Option::is_some) {
            s.push_str(&format!("<headerFooter{}>", self.header_attrs));
            for (name, text) in HEADERS.iter().zip(&self.headers) {
                if let Some(t) = text {
                    let t = quick_xml::escape::escape(t.as_str());
                    s.push_str(&format!("<{name}>{t}</{name}>"));
                }
            }
            s.push_str("</headerFooter>");
        }
        for (name, list) in [
            ("rowBreaks", &self.row_breaks),
            ("colBreaks", &self.col_breaks),
        ] {
            if list.is_empty() {
                continue;
            }
            let n = list.len();
            s.push_str(&format!("<{name} count=\"{n}\" manualBreakCount=\"{n}\">"));
            for (id, min, max) in list {
                let min = match min {
                    0 => String::new(),
                    m => format!(" min=\"{m}\""),
                };
                s.push_str(&format!("<brk id=\"{id}\"{min} max=\"{max}\" man=\"1\"/>"));
            }
            s.push_str(&format!("</{name}>"));
        }
        b.extend_from_slice(s.as_bytes());
    }
}

/// Excel's own margins.
pub(crate) const DEFAULT_MARGINS: &str = "<pageMargins left=\"0.7\" right=\"0.7\" top=\"0.75\" \
     bottom=\"0.75\" header=\"0.3\" footer=\"0.3\"/>";
