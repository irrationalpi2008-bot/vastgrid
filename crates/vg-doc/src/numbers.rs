//! The numbers of a CSV. Its cells are all text in the file; this module decides which of them
//! are numbers to formulas, charts, pivot tables and an XLSX save, so that a document behaves
//! the same before and after it is saved as XLSX, and which number format shows such a number
//! the way the CSV wrote it.
//!
//! A cell is a number when `vg_query::parse_num` reads it as one (as the grid, sort and filter
//! do) and a double with a number format can show its digits again. It stays text when digits
//! would be lost or changed: leading zeros (`00123`), more than 15 significant digits (card
//! numbers, long ids), an exponent the format cannot repeat (`12E3`, `1E400`). Only spaces
//! around the number and the case of an `e` are not kept.
use crate::backend::SourceKind;
use crate::grid::style_code;
use crate::overlay::LogicalTable;
use crate::shared::DocShared;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::{Arc, Mutex};
use vg_core::{CellXf, Col, DateSystem, Locale, Raw, Row, StyleId, StyleLookup, StyleSheet};
use vg_query::{CharSet, ShownFormats};

/// Whether `code` is the format of text cells.
pub fn is_text_format(code: Option<&Arc<str>>) -> bool {
    code.is_some_and(|c| &**c == "@")
}

/// How a CSV wrote a number: which signs, separators and decimals. Packed, so that every shape
/// has a small number of its own (0: General shows it).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Shape(u16);

/// What stands before (and for brackets around) the digits.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u16)]
enum Pre {
    /// Nothing, or the `-` every format shows by itself.
    Auto,
    Plus,
    /// `$5`, `-$5`.
    Cur,
    CurMinus,
    PlusCur,
    CurPlus,
    Paren,
    ParenCur,
    /// `-0.00`, `-$0.00`: a zero has no sign of its own.
    MinusZero,
    MinusZeroCur,
}

const PRES: [Pre; 10] = [
    Pre::Auto,
    Pre::Plus,
    Pre::Cur,
    Pre::CurMinus,
    Pre::PlusCur,
    Pre::CurPlus,
    Pre::Paren,
    Pre::ParenCur,
    Pre::MinusZero,
    Pre::MinusZeroCur,
];

/// Most decimals a shape has; numbers with more stay text.
const MAX_DECIMALS: u16 = 20;

const GROUPED: u16 = 1 << 4;
const NO_INT: u16 = 1 << 5;
const DOT: u16 = 1 << 6;
/// Set in every shape that is not General (`0` alone is a shape too).
const CODED: u16 = 1 << 14;
/// `1.5E+10`: bits 4.. are then the exponent's sign and digits.
const SCI: u16 = 1 << 15;

impl Shape {
    fn plain(pre: Pre, percent: u16, flags: u16, decimals: u16) -> Shape {
        Shape(CODED | pre as u16 | flags | percent << 7 | decimals << 9)
    }

    fn sci(pre: Pre, plus: bool, digits: u16, decimals: u16) -> Shape {
        Shape(CODED | SCI | pre as u16 | u16::from(plus) << 4 | digits << 5 | decimals << 9)
    }

    /// The number format code showing it, None for General.
    pub fn code(self) -> Option<String> {
        if self.0 & CODED == 0 {
            return None;
        }
        let decimals = (self.0 >> 9 & 31) as usize;
        let pre = PRES[(self.0 & 15) as usize % PRES.len()];
        let mut n = String::new();
        if self.0 & SCI != 0 {
            n.push('0');
            if decimals > 0 {
                n.push('.');
                n.push_str(&"0".repeat(decimals));
            }
            n.push_str(if self.0 & 1 << 4 != 0 { "E+" } else { "E-" });
            n.push_str(&"0".repeat((self.0 >> 5 & 3) as usize));
        } else {
            n.push_str(match (self.0 & NO_INT != 0, self.0 & GROUPED != 0) {
                (true, _) => "",
                (_, true) => "#,##0",
                _ => "0",
            });
            if self.0 & DOT != 0 {
                n.push('.');
                n.push_str(&"0".repeat(decimals));
            }
            n.push_str(["", "%", " %", ""][(self.0 >> 7 & 3) as usize]);
        }
        Some(match pre {
            Pre::Auto => n,
            Pre::Plus => format!("+{n};-{n}"),
            Pre::Cur => format!("${n}"),
            Pre::CurMinus => format!("${n};$-{n};$-{n}"),
            Pre::PlusCur => format!("+${n};-${n}"),
            Pre::CurPlus => format!("$+{n};$-{n}"),
            Pre::Paren => format!("{n};({n});({n})"),
            Pre::ParenCur => format!("${n};(${n});(${n})"),
            Pre::MinusZero => format!("{n};-{n};-{n}"),
            Pre::MinusZeroCur => format!("${n};-${n};-${n}"),
        })
    }

    /// Every shape with a code.
    fn all() -> impl Iterator<Item = Shape> {
        let plain = PRES.into_iter().flat_map(|p| {
            (0..3).flat_map(move |pc| {
                let int = [0, GROUPED].into_iter().flat_map(move |g| {
                    let dots = (0..=MAX_DECIMALS).map(move |d| Shape::plain(p, pc, g | DOT, d));
                    dots.chain([Shape::plain(p, pc, g, 0)])
                });
                int.chain((1..=MAX_DECIMALS).map(move |d| Shape::plain(p, pc, NO_INT | DOT, d)))
            })
        });
        let sci = [Pre::Auto, Pre::Plus].into_iter().flat_map(|p| {
            [false, true].into_iter().flat_map(move |s| {
                (1..=3).flat_map(move |x| (0..15).map(move |d| Shape::sci(p, s, x, d)))
            })
        });
        plain.chain(sci)
    }
}

/// The number the CSV text `s` holds and how it is written, None when it stays text.
pub fn number(s: &str) -> Option<(f64, Shape)> {
    let b = s.as_bytes();
    // Most text cells end here.
    let first = *b.iter().find(|c| !matches!(c, b' ' | b'\t'))?;
    if !(first.is_ascii_digit() || matches!(first, b'-' | b'+' | b'.' | b'$' | b'(')) {
        return None;
    }
    let (shape, zero, minus) = scan(s.trim_matches([' ', '\t', '\u{a0}']))?;
    let n = vg_query::parse_num(s)?;
    // Too small for a double to hold with all its digits.
    if (n == 0.0) != zero || (n != 0.0 && n.abs() < f64::MIN_POSITIVE) {
        return None;
    }
    let pre = shape.0 & 15;
    let zero_pre = match PRES[pre as usize] {
        Pre::Auto if zero && minus => Pre::MinusZero,
        Pre::Cur if zero && minus => Pre::MinusZeroCur,
        _ => return Some((n, shape)),
    };
    Some((n, Shape(CODED | shape.0 & !15 | zero_pre as u16)))
}

/// The shape of number text, whether all its digits are zeros and whether it starts with a
/// `-`. None when a format cannot show its digits again. What a number may look like is left
/// to `parse_num`: this accepts more (`1,2`).
fn scan(t: &str) -> Option<(Shape, bool, bool)> {
    let mut b = t.as_bytes();
    let (mut paren, mut minus, mut plus, mut cur) = (false, false, false, false);
    let mut cur_first = false;
    if let [b'(', inner @ .., b')'] = b {
        paren = true;
        b = inner;
    }
    while let [c, rest @ ..] = b {
        match c {
            b'-' if !minus && !plus => minus = true,
            b'+' if !minus && !plus => plus = true,
            b'$' if !cur => {
                cur = true;
                cur_first = !minus && !plus;
            }
            _ => break,
        }
        b = rest;
    }
    let mut percent = 0;
    if let [rest @ .., b'%'] = b {
        b = rest.trim_ascii_end();
        percent = if b.len() == rest.len() { 1 } else { 2 };
    }
    let pre = match (paren, cur, minus, plus) {
        (true, _, true, _) | (true, _, _, true) => return None,
        (true, false, ..) => Pre::Paren,
        (true, true, ..) => Pre::ParenCur,
        (_, false, _, true) => Pre::Plus,
        (_, false, ..) => Pre::Auto,
        (_, true, true, _) if cur_first => Pre::CurMinus,
        (_, true, _, true) if cur_first => Pre::CurPlus,
        (_, true, _, true) => Pre::PlusCur,
        (_, true, ..) => Pre::Cur,
    };

    let (mut int, mut decimals, mut significant) = (0usize, 0usize, 0usize);
    let (mut grouped, mut dot, mut lead, mut last) = (false, false, b'0', b'0');
    // Zeros right after the point of a number below 1.
    let mut small = 0;
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        match c {
            b'0'..=b'9' => {
                if int + decimals == 0 {
                    lead = c;
                }
                if dot {
                    decimals += 1;
                } else {
                    int += 1;
                }
                if significant > 0 || c != b'0' {
                    significant += 1;
                } else if dot {
                    small += 1;
                }
                last = c;
            }
            b',' if !dot => grouped = true,
            b'.' if !dot => dot = true,
            _ => break,
        }
        i += 1;
    }
    if int + decimals == 0
        || (int > 1 && lead == b'0')
        || significant > 15
        || decimals > MAX_DECIMALS as usize
    {
        return None;
    }
    let zero = significant == 0;
    let d = decimals as u16;
    if i < b.len() {
        // One digit before the point is what a format shows; anything else would be changed.
        if !matches!(b[i], b'e' | b'E')
            || paren
            || cur
            || percent != 0
            || grouped
            || int != 1
            || zero
            || lead == b'0'
            || (dot && d == 0)
        {
            return None;
        }
        let e = &b[i + 1..];
        let (sign, digits) = match e {
            [b'+', r @ ..] => (true, r),
            [b'-', r @ ..] => (false, r),
            r => (false, r),
        };
        if !(1..=3).contains(&digits.len()) || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        // An exponent of zero is shown without its `-`.
        if e[0] == b'-' && digits.iter().all(|d| *d == b'0') {
            return None;
        }
        let shape = Shape::sci(pre, sign, digits.len() as u16, d);
        return Some((shape, zero, minus));
    }
    // General shows up to 11 characters, and no zeros at the end of the decimals.
    let general = pre == Pre::Auto
        && percent == 0
        && !grouped
        && if dot {
            int > 0 && d > 0 && last != b'0' && int + decimals < 10 && (lead != b'0' || small < 4)
        } else {
            int <= 11
        };
    if general {
        return Some((Shape::default(), zero, minus));
    }
    // `$5` in the format of `$5,000`: one format for the column.
    if cur && int <= 3 && int > 0 {
        grouped = true;
    }
    let mut flags = 0;
    if grouped {
        flags |= GROUPED;
    }
    if dot {
        flags |= DOT;
    }
    if int == 0 {
        flags |= NO_INT;
    }
    Some((Shape::plain(pre, percent, flags, d), zero, minus))
}

/// Which texts of a CSV are numbers.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CsvRule {
    /// [`number`].
    Commas,
    /// The fields are separated by `;`, as programs write them where the comma is the decimal
    /// sign: `1,234` may be 1.234 there, so what has a comma stays text.
    NoCommas,
}

impl CsvRule {
    /// The rule of an open document, None when it is not a CSV.
    pub fn of(kind: &SourceKind) -> Option<CsvRule> {
        match kind {
            SourceKind::Csv {
                delimiter: b';', ..
            } => Some(CsvRule::NoCommas),
            SourceKind::Csv { .. } => Some(CsvRule::Commas),
            _ => None,
        }
    }

    /// [`number`] by this rule.
    pub fn number(self, s: &str) -> Option<(f64, Shape)> {
        number(s).filter(|_| self == CsvRule::Commas || !s.contains(','))
    }

    /// [`Self::number`] for the text `s` that logical cell (`r`, `c`) of a CSV's sheet holds:
    /// None for what the user entered as text and for cells the user formatted as Text.
    pub fn cell(self, data: &LogicalTable, r: Row, c: Col, s: &str) -> Option<(f64, Shape)> {
        let n = self.number(s)?;
        let text = data.is_overlaid(r, c) || is_text_format(data.fmt_override(r, c));
        (!text).then_some(n)
    }

    /// Whether the text `s` of logical cell (`r`, `c`), which entry rules would read as a number
    /// or a date, stays text when it is copied or filled: number text formulas do not count
    /// as a number, and cells formatted as Text. (Dates are read as when they are typed.)
    pub fn keeps_text(self, data: &LogicalTable, r: Row, c: Col, s: &str) -> bool {
        is_text_format(data.fmt_override(r, c))
            || (vg_query::parse_num(s).is_some() && self.number(s).is_none())
    }
}

/// How the jobs of a document read its cells: statistics count what `COUNT` and `SUM` do, and
/// text filters and the search match what the grid shows.
pub struct DocCells {
    data: Arc<LogicalTable>,
    csv: Option<CsvRule>,
    shared: Arc<DocShared>,
    sys: DateSystem,
    src_rows: u64,
    /// Number format id of each style.
    ids: Vec<u32>,
    /// The formats by id, and those of `Overlay::fmt` and `col_fmt` by code; without General,
    /// which may round to fit a cell: the raw digits are matched then.
    by_id: FxHashMap<u32, DocFormat>,
    by_code: FxHashMap<Arc<str>, DocFormat>,
    all: ShownFormats,
}

/// A number format of a document and whether it is of the first kind of [`ShownFormats`].
struct DocFormat {
    format: vg_numfmt::Format,
    decimal: bool,
}

/// What a format with the code `code` can show: the kind of [`ShownFormats`] it is (true: the
/// first), its characters and its longest run of digits. Whatever is not understood can show
/// anything.
fn shown_by(code: &str) -> (bool, CharSet, usize) {
    const ANY: (bool, CharSet, usize) = (false, CharSet::ALL, usize::MAX);
    // The code without literals (each leaves a `|`), and the characters they show.
    let (mut rest, mut literals) = (String::new(), String::new());
    let mut it = code.chars();
    while let Some(c) = it.next() {
        match c {
            '"' => literals.extend(it.by_ref().take_while(|c| *c != '"')),
            '\\' | '*' => literals.extend(it.next()),
            // The width of a character: a space.
            '_' => {
                it.next();
            }
            '[' => {
                let tag: String = it.by_ref().take_while(|c| *c != ']').collect();
                let colors = [
                    "red", "black", "blue", "green", "white", "cyan", "magenta", "yellow",
                ];
                match tag.strip_prefix('$') {
                    Some(t) => literals.push_str(t.rsplit_once('-').map_or(t, |x| x.0)),
                    None if colors.contains(&&*tag.to_ascii_lowercase()) => {}
                    None => return ANY,
                }
            }
            c => {
                rest.extend(c.to_lowercase());
                continue;
            }
        }
        rest.push('|');
    }
    let rest = rest.replace("am/pm", "|").replace("a/p", "|");
    if rest.contains(['g', 'b', 'a']) || literals.contains(|c: char| c.is_ascii_digit()) {
        return ANY;
    }
    let chars = CharSet::of("0123456789-# ")
        .union(CharSet::of(&rest))
        .union(CharSet::of(&literals));
    if !rest.contains(['y', 'm', 'd', 'h', 's']) {
        // Exponents and fractions show digits of their own.
        let plain = !rest.contains(|c: char| c == 'e' || c == '/' || ('1'..='9').contains(&c));
        return (plain, chars.union(CharSet::of("+")), usize::MAX);
    }
    if rest.contains('e') {
        return ANY;
    }
    // Months and days have names from three letters on; other parts two digits, years four.
    let (mut run, mut longest) = (0, 0);
    let b = rest.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let n = b[i..].iter().take_while(|c| **c == b[i]).count();
        run = match b[i] {
            b'y' => run + 4,
            b'm' | b'd' if n > 2 => 0,
            b'm' | b'd' | b'h' | b's' => run + 2,
            b'0' => run + n,
            _ => 0,
        };
        longest = longest.max(run);
        i += n;
    }
    let names = CharSet::of("january february march april may june july august september october november december monday tuesday wednesday thursday friday saturday sunday am pm");
    (false, chars.union(names), longest)
}

thread_local! {
    /// Reused by [`DocCells`], whose cells are formatted by the million.
    static OUT: std::cell::RefCell<vg_numfmt::Formatted> = Default::default();
}

impl DocCells {
    pub fn new(shared: &Arc<DocShared>, data: Arc<LogicalTable>) -> Arc<DocCells> {
        let styles = shared.style_sheet();
        let mut all = ShownFormats::default();
        let mut parsed = |code: &str| {
            // A number in a Text cell is shown as with General.
            if code.eq_ignore_ascii_case("General") || code == "@" {
                return None;
            }
            let format = vg_numfmt::Format::parse(code).ok()?;
            let (decimal, chars, run) = shown_by(code);
            if decimal {
                all.decimal = all.decimal.union(chars);
            } else {
                all.other = all.other.union(chars);
                all.other_run = all.other_run.max(run);
            }
            Some(DocFormat { format, decimal })
        };
        let mut by_id = FxHashMap::default();
        let mut tried = FxHashSet::default();
        for (i, xf) in styles.xfs.iter().enumerate() {
            if tried.insert(xf.numfmt_id) {
                let code = style_code(&styles, &*shared.backend, i as StyleId);
                if let Some(f) = code.and_then(|c| parsed(&c)) {
                    by_id.insert(xf.numfmt_id, f);
                }
            }
        }
        let mut by_code = FxHashMap::default();
        let mut tried = FxHashSet::default();
        let own = &data.overlay;
        for code in own.fmt.values().chain(own.col_fmt.values()) {
            if tried.insert(code) {
                if let Some(f) = parsed(code) {
                    by_code.insert(code.clone(), f);
                }
            }
        }
        Arc::new(DocCells {
            csv: shared.csv_rule(),
            shared: shared.clone(),
            sys: shared.date_system(),
            src_rows: data.src_rows(),
            ids: styles.xfs.iter().map(|x| x.numfmt_id).collect(),
            by_id,
            by_code,
            all,
            data,
        })
    }

    fn format(&self, row: Row, col: Col) -> Option<&DocFormat> {
        if let Some(c) = self.data.fmt_override(row, col) {
            return self.by_code.get(c);
        }
        if self.by_id.is_empty() {
            return None;
        }
        let style = self.data.style_with(self.src_rows, row, col, None);
        match self.ids.get(style as usize) {
            Some(id) => self.by_id.get(id),
            // A whole-column or whole-row format resolved since the job started.
            None => self.by_id.get(&self.shared.xf(style).numfmt_id),
        }
    }

    /// See [`vg_query::CellRules::shown`]; None when the raw text is all there is to match.
    fn write_shown(
        &self,
        (row, col): (Row, Col),
        raw: &Raw<'_>,
        decimal: bool,
        out: &mut String,
    ) -> Option<()> {
        let number = match raw {
            Raw::Number(n) => *n,
            Raw::Text(s) => {
                // The text itself unless the user gave a number of a CSV a format.
                self.data.fmt_override(row, col)?;
                self.csv?.cell(&self.data, row, col, s)?.0
            }
            _ => return None,
        };
        let f = self.format(row, col)?;
        if f.decimal && !decimal {
            return None;
        }
        OUT.with_borrow_mut(|t| {
            vg_numfmt::format_number_into(&f.format, number, self.sys, Locale::en_us(), None, t);
            out.clear();
            out.push_str(&t.text);
        });
        Some(())
    }
}

impl vg_query::CellRules for DocCells {
    fn number(&self, row: Row, col: Col, raw: &Raw<'_>) -> Option<f64> {
        match raw {
            Raw::Number(n) => Some(*n),
            Raw::Text(s) => Some(self.csv?.cell(&self.data, row, col, s)?.0),
            _ => None,
        }
    }

    fn shown(&self, row: Row, col: Col, raw: &Raw<'_>, decimal: bool, out: &mut String) -> bool {
        self.write_shown((row, col), raw, decimal, out).is_some()
    }

    fn formats(&self) -> ShownFormats {
        self.all
    }
}

/// Style ids of [`NumberStyles`] start here: far from those of the document.
const FIRST_STYLE: StyleId = 1 << 30;

/// The formats an XLSX save gives the numbers of a CSV: ids made while the sheets are written,
/// found by the writer through `StyleSheet::live`.
#[derive(Debug)]
pub struct NumberStyles {
    /// The save's copy of the document's formats, and those made since.
    base: Vec<CellXf>,
    live: Option<Arc<dyn StyleLookup>>,
    /// Number format id of each shape.
    ids: FxHashMap<Shape, u32>,
    made: Mutex<Made>,
}

#[derive(Debug, Default)]
struct Made {
    /// `None`: the cell keeps its own format.
    by_shape: FxHashMap<(StyleId, Shape), Option<StyleId>>,
    xfs: Vec<CellXf>,
}

impl NumberStyles {
    /// Adds the number formats of every shape to `styles` (the writer writes the ones used)
    /// and resolves ids for it from now on. Call it when `styles` is otherwise complete.
    pub fn install(styles: &mut StyleSheet, builtin: &dyn Fn(&str) -> Option<u32>) -> Arc<Self> {
        let first = styles.custom_numfmts.iter().map(|f| f.0 + 1).max();
        let mut next = first.unwrap_or(0).max(164);
        let mut ids = FxHashMap::default();
        for shape in Shape::all() {
            let Some(code) = shape.code() else { continue };
            let id = builtin(&code).unwrap_or_else(|| {
                styles.custom_numfmts.push((next, code.into()));
                next += 1;
                next - 1
            });
            ids.insert(shape, id);
        }
        let me = Arc::new(NumberStyles {
            base: styles.xfs.clone(),
            live: styles.live.take(),
            ids,
            made: Mutex::default(),
        });
        styles.live = Some(me.clone());
        me
    }

    /// The style of a cell of style `own` that holds a number of `shape`: `own` with the
    /// number format of the shape, unless it has a number format already.
    pub fn over(&self, own: StyleId, shape: Shape) -> StyleId {
        if shape == Shape::default() {
            return own;
        }
        let Ok(mut made) = self.made.lock() else {
            return own;
        };
        let made = &mut *made;
        let id = *made.by_shape.entry((own, shape)).or_insert_with(|| {
            let mut xf = match self.base.get(own as usize) {
                Some(x) => x.clone(),
                None => self
                    .live
                    .as_ref()
                    .and_then(|l| l.xf(own))
                    .unwrap_or_default(),
            };
            if xf.numfmt_id != 0 {
                return None;
            }
            xf.numfmt_id = *self.ids.get(&shape)?;
            made.xfs.push(xf);
            Some(FIRST_STYLE + (made.xfs.len() - 1) as StyleId)
        });
        id.unwrap_or(own)
    }
}

impl StyleLookup for NumberStyles {
    fn xf(&self, id: StyleId) -> Option<CellXf> {
        match id.checked_sub(FIRST_STYLE) {
            Some(i) => self.made.lock().ok()?.xfs.get(i as usize).cloned(),
            None => self.live.as_ref()?.xf(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn shown(n: f64, shape: Shape) -> String {
        let code = shape.code().unwrap_or_else(|| "General".into());
        let f = vg_numfmt::Format::parse(&code).unwrap();
        vg_numfmt::format_number(&f, n, DateSystem::default(), Locale::en_us(), None).text
    }

    #[test]
    fn what_formats_can_show() {
        let kind = |code: &str| {
            let (decimal, chars, run) = shown_by(code);
            (decimal, CharSet::of("z").within(chars), run)
        };
        let any = usize::MAX;
        for code in [
            "0.00",
            "#,##0_);[Red](#,##0)",
            "0%",
            "0\" days\"",
            "[$€-407]0",
            "0;0;0;@",
        ] {
            assert_eq!(kind(code), (true, false, any), "{code}");
        }
        for (code, run) in [
            ("yyyy-mm-dd", 4),
            ("[$-409]d-mmm-yy", 4),
            ("yyyymmdd", 8),
            ("h:mm:ss.000 AM/PM", 3),
        ] {
            assert_eq!(kind(code), (false, false, run), "{code}");
        }
        assert_eq!(kind("0.00E+00"), (false, false, any));
        assert_eq!(kind("# ?/8"), (false, false, any));
        for code in ["[h]:mm", "[>100]0", "\"7\"0", "General\" kg\""] {
            assert_eq!(kind(code), (false, true, any), "{code}");
        }
    }

    #[test]
    fn numbers_are_shown_as_written() {
        for (s, n, code) in [
            ("5", 5.0, None),
            ("-5", -5.0, None),
            ("0", 0.0, None),
            ("3.25", 3.25, None),
            ("0.001", 0.001, None),
            ("5.10", 5.1, Some("0.00")),
            ("0.0", 0.0, Some("0.0")),
            ("-0.00", 0.0, Some("0.00;-0.00;-0.00")),
            ("5.", 5.0, Some("0.")),
            (".5", 0.5, Some(".0")),
            ("+5", 5.0, Some("+0;-0")),
            ("+441234567890", 441234567890.0, Some("+0;-0")),
            ("123456789012345", 123456789012345.0, Some("0")),
            (
                "3.24159265358979",
                3.24159265358979,
                Some("0.00000000000000"),
            ),
            ("0.0000123", 0.0000123, Some("0.0000000")),
            ("1,234", 1234.0, Some("#,##0")),
            ("-1,234,567.80", -1234567.8, Some("#,##0.00")),
            ("12%", 0.12, Some("0%")),
            ("12.5%", 0.125, Some("0.0%")),
            ("12 %", 0.12, Some("0 %")),
            ("$1,234.50", 1234.5, Some("$#,##0.00")),
            ("$5", 5.0, Some("$#,##0")),
            ("-$1234", -1234.0, Some("$0")),
            ("$-5.00", -5.0, Some("$#,##0.00;$-#,##0.00;$-#,##0.00")),
            ("(5)", -5.0, Some("0;(0);(0)")),
            ("($1,000)", -1000.0, Some("$#,##0;($#,##0);($#,##0)")),
            ("1.5E+10", 1.5e10, Some("0.0E+00")),
            ("1E5", 1e5, Some("0E-0")),
            ("-2.5E-07", -2.5e-7, Some("0.0E-00")),
        ] {
            let (x, shape) = number(s).unwrap_or_else(|| panic!("{s} is a number"));
            assert_eq!(x, n, "{s}");
            assert_eq!(shape.code().as_deref(), code, "{s}");
            assert_eq!(shown(x, shape), s, "{s}: {code:?}");
        }
        // The spaces around a number and the case of its `e` are not kept.
        assert_eq!(number(" 7 "), number("7"));
        assert_eq!(number("1e5"), number("1E5"));
    }

    #[test]
    fn what_would_change_stays_text() {
        for s in [
            "",
            " ",
            "abc",
            "-",
            "$",
            "007",
            "00123",
            "-01.5",
            "00",
            "$007",
            "0,123",
            "4111111111111111",
            "12345678901234567",
            "1.2345678901234567",
            "1000000000000000",
            "0.10000000000000000",
            "12E3",
            "0E5",
            "0.5E3",
            "1E-0",
            "2.5E-00",
            "1E400",
            "1E-400",
            "4.9E-324",
            "$1E5",
            "1E0005",
            "1,2",
            "1.2.3",
            "2024-01-31",
            "1/2",
            "12:30",
            "TRUE",
            "nan",
            "inf",
            "0x10",
            "1 000",
        ] {
            assert_eq!(number(s), None, "{s:?}");
        }
    }

    #[test]
    fn every_shape_has_its_own_code_the_format_engine_reads() {
        let mut seen = std::collections::HashSet::new();
        let mut n = 0;
        for s in Shape::all() {
            let code = s.code().unwrap();
            assert!(vg_numfmt::Format::parse(&code).is_ok(), "{code}");
            assert!(seen.insert(s), "{s:?}");
            n += 1;
        }
        assert!(n < 4000, "{n}");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4000))]
        /// Whatever counts as a number is one to `parse_num`, has a registered shape and is
        /// shown exactly as it was written; what has at most 15 digits and no leading zero is one.
        #[test]
        fn nothing_is_lost(
            pre in "[-+]?\\$?|\\$[-+]?|\\(\\$?",
            int in "0|[1-9][0-9]{0,8}|[1-9][0-9]{0,2}(,[0-9]{3}){1,3}|0[0-9]{1,3}|",
            frac in "(\\.[0-9]{0,8})?",
            post in "|%| %|E[-+]?[0-9]{1,3}",
        ) {
            let close = if pre.starts_with('(') { ")" } else { "" };
            let s = format!("{pre}{int}{frac}{post}{close}");
            if let Some((n, shape)) = number(&s) {
                prop_assert_eq!(vg_query::parse_num(&s), Some(n));
                prop_assert!(shape == Shape::default() || Shape::all().any(|x| x == shape));
                prop_assert_eq!(shown(n, shape), s);
            } else if vg_query::parse_num(&s).is_some() && !post.starts_with('E') {
                let digits = int.replace(',', "") + frac.trim_start_matches('.');
                let long = digits.trim_start_matches('0').len() > 15;
                prop_assert!(long || (int.len() > 1 && int.starts_with('0')), "{s} is a number");
            }
        }
    }
}
