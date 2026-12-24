//! The worksheet extensions (`<extLst>`) the writer carries over: extended conditional formats
//! (`x14:conditionalFormattings`: data bars with a border or an axis, custom icon sets, rules that
//! read another sheet) and extended data validations (`x14:dataValidations`: those that read
//! another sheet).
//!
//! A block is read into a small tree with its namespaces resolved and checked against the elements,
//! attributes and order the `x14` schema allows; what does not fit is not kept (and is reported),
//! so nothing unknown reaches a saved file. The writer always uses the prefixes `x14` and `xm`.
//!
//! A data bar has two halves: the plain `<cfRule>` older versions read, which names the extended
//! rule in an `x14:id`, and the extended rule with that id. The halves are kept or dropped
//! together.
use crate::anchored::{edit_formula, reanchor, Mapper};
use crate::keep::{is_name, AxisRemap, KeptValidation, Rect, MAX_ATTRS};
use crate::util::{parse_sqref, push_xml_attr, push_xml_text};
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::{Namespace, ResolveResult};
use quick_xml::NsReader;
use rustc_hash::FxHashSet;
use std::sync::Arc;

const NS_X14: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
const NS_XM: &str = "http://schemas.microsoft.com/office/excel/2006/main";
const NS_MAIN: &[u8] = b"http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_MAIN_STRICT: &[u8] = b"http://purl.oclc.org/ooxml/spreadsheetml/main";

/// `uri` of the extension that holds the id of a rule's extended half.
pub(crate) const LINK_URI: &str = "{B025F937-C7B1-47D3-B67F-A62EFF666E3E}";
/// What surrounds that id in the kept bytes of a plain rule.
const LINK_OPEN: &str = "<extLst><ext uri=\"{B025F937-C7B1-47D3-B67F-A62EFF666E3E}\" xmlns:x14=\"http://schemas.microsoft.com/office/spreadsheetml/2009/9/main\"><x14:id>";
const LINK_CLOSE: &str = "</x14:id></ext></extLst>";

/// Most bytes of extended rules kept per sheet and kind; more is dropped (and reported).
pub(crate) const MAX_EXT_BYTES: usize = 8 << 20;
/// Most elements of one extended format or validation.
const MAX_NODES: usize = 20_000;
const MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ns {
    Main,
    X14,
    Xm,
    Other,
}

/// One element.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Node {
    ns: Ns,
    name: Box<str>,
    /// Attributes without a prefix, unescaped.
    attrs: Vec<(Box<str>, String)>,
    kids: Vec<Node>,
    /// Text content, unescaped.
    text: String,
}

/// One rule of an extended conditional format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExtRule {
    node: Node,
}

/// One `<x14:conditionalFormatting>` of a sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptExtFormat {
    /// Cells it applies to (`xm:sqref`).
    pub ranges: Vec<Rect>,
    /// It belongs to a pivot table (`pivot="1"`).
    pivot: bool,
    pub(crate) rules: Vec<ExtRule>,
}

/// `{8-4-4-4-12}` hexadecimal digits in braces.
pub(crate) fn is_guid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 38
        && b[0] == b'{'
        && b[37] == b'}'
        && b[1..37].iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Only characters XML 1.0 allows (a character reference can name others).
fn xml_chars(s: &str) -> bool {
    s.chars().all(|c| {
        matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..)
    })
}

/// Whether escaped text copied from a file can be written as it is: every `&` starts a character
/// or entity XML knows, and there are no control characters.
pub(crate) fn valid_refs(raw: &[u8]) -> bool {
    if raw
        .iter()
        .any(|b| *b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'))
    {
        return false;
    }
    memchr::memchr_iter(b'&', raw).all(|i| {
        let rest = &raw[i..raw.len().min(i + 12)];
        memchr::memchr(b';', rest)
            .and_then(|e| std::str::from_utf8(&rest[..=e]).ok())
            .and_then(|t| quick_xml::escape::unescape(t).ok())
            .is_some_and(|t| xml_chars(&t))
    })
}

impl Node {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| &**k == key)
            .map(|(_, v)| v.as_str())
    }

    fn is(&self, ns: Ns, name: &str) -> bool {
        self.ns == ns && &*self.name == name
    }

    /// `f` on the text of every `<xm:f>` below; false as soon as it says so.
    fn each_formula(&mut self, f: &mut dyn FnMut(&mut String) -> bool) -> bool {
        if self.is(Ns::Xm, "f") {
            return f(&mut self.text);
        }
        self.kids.iter_mut().all(|k| k.each_formula(f))
    }

    fn formulas<'a>(&'a self, out: &mut Vec<&'a str>) {
        if self.is(Ns::Xm, "f") {
            out.push(&self.text);
        }
        for k in &self.kids {
            k.formulas(out);
        }
    }

    fn size(&self) -> usize {
        std::mem::size_of::<Node>()
            + self.name.len()
            + self.text.len()
            + self
                .attrs
                .iter()
                .map(|(k, v)| 40 + k.len() + v.len())
                .sum::<usize>()
            + self.kids.iter().map(Node::size).sum::<usize>()
    }

    fn write(&self, out: &mut Vec<u8>) {
        let prefix: &[u8] = match self.ns {
            Ns::Main | Ns::Other => b"",
            Ns::X14 => b"x14:",
            Ns::Xm => b"xm:",
        };
        out.push(b'<');
        out.extend_from_slice(prefix);
        out.extend_from_slice(self.name.as_bytes());
        for (k, v) in &self.attrs {
            out.push(b' ');
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(b"=\"");
            push_xml_attr(out, v);
            out.push(b'"');
        }
        if self.kids.is_empty() && self.text.is_empty() {
            out.extend_from_slice(b"/>");
            return;
        }
        out.push(b'>');
        push_xml_text(out, &self.text);
        for k in &self.kids {
            k.write(out);
        }
        out.extend_from_slice(b"</");
        out.extend_from_slice(prefix);
        out.extend_from_slice(self.name.as_bytes());
        out.push(b'>');
    }
}

// ------------------------------------------------------------------ schema

const COLOR: &[&str] = &["auto", "indexed", "rgb", "theme", "tint"];
const VALIDATION: &[&str] = &[
    "type",
    "errorStyle",
    "imeMode",
    "operator",
    "allowBlank",
    "showDropDown",
    "showInputMessage",
    "showErrorMessage",
    "errorTitle",
    "error",
    "promptTitle",
    "prompt",
];

/// Attributes and children (in order; the most of each) of an `x14` element.
type Spec = (
    &'static [&'static str],
    &'static [(Ns, &'static str, usize)],
);

fn spec(name: &str) -> Option<Spec> {
    use Ns::{Main, Xm, X14};
    Some(match name {
        "cfRule" => (
            &[
                "type",
                "priority",
                "stopIfTrue",
                "aboveAverage",
                "percent",
                "bottom",
                "operator",
                "text",
                "timePeriod",
                "rank",
                "stdDev",
                "equalAverage",
                "activePresent",
                "id",
            ],
            &[
                (Xm, "f", 3),
                (X14, "colorScale", 1),
                (X14, "dataBar", 1),
                (X14, "iconSet", 1),
                (X14, "dxf", 1),
            ],
        ),
        "colorScale" => (&[], &[(X14, "cfvo", 3), (X14, "color", 3)]),
        "dataBar" => (
            &[
                "minLength",
                "maxLength",
                "showValue",
                "border",
                "gradient",
                "direction",
                "negativeBarColorSameAsPositive",
                "negativeBarBorderColorSameAsPositive",
                "axisPosition",
            ],
            &[
                (X14, "cfvo", 2),
                (X14, "fillColor", 1),
                (X14, "borderColor", 1),
                (X14, "negativeFillColor", 1),
                (X14, "negativeBorderColor", 1),
                (X14, "axisColor", 1),
            ],
        ),
        "iconSet" => (
            &["iconSet", "showValue", "percent", "reverse", "custom"],
            &[(X14, "cfvo", 5), (X14, "cfIcon", 5)],
        ),
        "cfvo" => (&["type", "gte"], &[(Xm, "f", 1)]),
        "cfIcon" => (&["iconSet", "iconId"], &[]),
        "color"
        | "fillColor"
        | "borderColor"
        | "negativeFillColor"
        | "negativeBorderColor"
        | "axisColor" => (COLOR, &[]),
        "dxf" => (
            &[],
            &[
                (Main, "font", 1),
                (Main, "numFmt", 1),
                (Main, "fill", 1),
                (Main, "alignment", 1),
                (Main, "border", 1),
                (Main, "protection", 1),
            ],
        ),
        _ => return None,
    })
}

/// Removes nested `extLst`s, noting in `cut` that one held something.
fn cut_ext_lst(n: &mut Node, cut: &mut bool) {
    n.kids.retain(|k| {
        let ext = &*k.name == "extLst";
        *cut |= ext && !k.kids.is_empty();
        !ext
    });
}

/// Keeps the attributes called one of `known`, noting in `cut` that there were others.
fn cut_attrs(n: &mut Node, known: &[&str], cut: &mut bool) {
    let all = n.attrs.len();
    n.attrs.retain(|(k, _)| known.contains(&&**k));
    *cut |= n.attrs.len() < all;
}

/// Checks `n` (and what is below) against the schema, leaving out attributes it does not know and
/// nested `extLst`s (then `cut` is set). False when an element does not belong where it is.
fn conform(n: &mut Node, cut: &mut bool) -> bool {
    match n.ns {
        // Formats are written like those of styles.xml: main namespace only, no text.
        Ns::Main => {
            cut_ext_lst(n, cut);
            n.text.is_empty()
                && n.kids
                    .iter_mut()
                    .all(|k| k.ns == Ns::Main && conform(k, cut))
        }
        Ns::Xm => {
            cut_attrs(n, &[], cut);
            &*n.name == "f" && n.kids.is_empty() && !n.text.trim().is_empty()
        }
        Ns::Other => false,
        Ns::X14 => {
            let Some((attrs, kids)) = spec(&n.name) else {
                return false;
            };
            cut_attrs(n, attrs, cut);
            cut_ext_lst(n, cut);
            if !n.text.is_empty() {
                return false;
            }
            // Children in schema order, none too often.
            let (mut at, mut count) = (0, 0);
            for k in &n.kids {
                let Some(i) = kids.iter().position(|(ns, name, _)| k.is(*ns, name)) else {
                    return false;
                };
                if i < at {
                    return false;
                }
                count = if i == at { count + 1 } else { 1 };
                at = i;
                if count > kids[i].2 {
                    return false;
                }
            }
            let of = |name: &str| n.kids.iter().filter(|k| k.is(Ns::X14, name)).count();
            let complete = match &*n.name {
                "dataBar" => of("cfvo") == 2,
                "colorScale" => of("cfvo") >= 2 && of("cfvo") == of("color"),
                "iconSet" => {
                    of("cfvo") >= 3 && matches!(of("cfIcon"), i if i == 0 || i == of("cfvo"))
                }
                "cfvo" => n.attr("type").is_some(),
                "cfIcon" => n.attr("iconSet").is_some() && n.attr("iconId").is_some(),
                _ => true,
            };
            complete && n.kids.iter_mut().all(|k| conform(k, cut))
        }
    }
}

impl ExtRule {
    /// `cut` is set when a setting of the rule is left out.
    fn new(mut node: Node, cut: &mut bool) -> Option<ExtRule> {
        if !conform(&mut node, cut) {
            return None;
        }
        if node
            .attr("priority")
            .is_some_and(|p| p.parse::<i32>().is_err())
        {
            return None;
        }
        if node.attr("id").is_some_and(|i| !is_guid(i)) {
            node.attrs.retain(|(k, _)| &**k != "id");
            *cut = true;
        }
        // Neither a rule of its own nor the other half of one.
        if node.attr("priority").is_none() && node.attr("id").is_none() {
            return None;
        }
        Some(ExtRule { node })
    }

    pub(crate) fn id(&self) -> Option<&str> {
        self.node.attr("id")
    }

    /// Whether it only extends the plain rule that names its id (it has no priority).
    pub(crate) fn needs_base(&self) -> bool {
        self.node.attr("priority").is_none()
    }
}

impl KeptExtFormat {
    /// The texts of all formulas of its rules.
    pub fn formulas(&self) -> Vec<&str> {
        let mut v = Vec::new();
        for r in &self.rules {
            r.node.formulas(&mut v);
        }
        v
    }

    /// Approximate bytes held.
    pub(crate) fn size(&self) -> usize {
        64 + self.ranges.len() * 16 + self.rules.iter().map(|r| r.node.size()).sum::<usize>()
    }

    /// The format after rows and columns moved, like the plain ones: areas follow, formulas are
    /// rewritten and a rule whose formula cannot be is dropped. `None` when nothing is left.
    pub(crate) fn remap(&self, m: &dyn AxisRemap, map: Mapper<'_>) -> Option<KeptExtFormat> {
        let shift = reanchor(&self.ranges, m, map)?;
        let ranges: Vec<Rect> = self.ranges.iter().filter_map(|r| map(*r)).collect();
        let rules: Vec<ExtRule> = self
            .rules
            .iter()
            .filter_map(|r| {
                let mut r = r.clone();
                let ok = r
                    .node
                    .each_formula(&mut |t| match edit_formula(t, shift, m) {
                        Some(n) => {
                            *t = n;
                            true
                        }
                        None => false,
                    });
                ok.then_some(r)
            })
            .collect();
        (!ranges.is_empty() && !rules.is_empty()).then_some(KeptExtFormat {
            ranges,
            pivot: self.pivot,
            rules,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"<x14:conditionalFormatting xmlns:xm=\"");
        out.extend_from_slice(NS_XM.as_bytes());
        out.extend_from_slice(if self.pivot {
            b"\" pivot=\"1\">"
        } else {
            b"\">"
        });
        for r in &self.rules {
            r.node.write(out);
        }
        write_sqref(out, &self.ranges);
        out.extend_from_slice(b"</x14:conditionalFormatting>");
    }
}

fn write_sqref(out: &mut Vec<u8>, ranges: &[Rect]) {
    let t: Vec<String> = ranges.iter().map(|r| r.to_a1()).collect();
    out.extend_from_slice(b"<xm:sqref>");
    out.extend_from_slice(t.join(" ").as_bytes());
    out.extend_from_slice(b"</xm:sqref>");
}

/// Writes the worksheet's `<extLst>` (nothing when there is nothing to keep). Validations must
/// have a range.
pub(crate) fn write_ext_lst(
    out: &mut Vec<u8>,
    formats: &[KeptExtFormat],
    validations: &[(&KeptValidation, Vec<Rect>)],
) {
    if formats.is_empty() && validations.is_empty() {
        return;
    }
    let ext = |out: &mut Vec<u8>, uri: &str| {
        out.extend_from_slice(format!("<ext uri=\"{uri}\" xmlns:x14=\"{NS_X14}\">").as_bytes());
    };
    out.extend_from_slice(b"<extLst>");
    if !formats.is_empty() {
        ext(out, "{78C0D931-6437-407d-A8EE-F0AAD7539E65}");
        out.extend_from_slice(b"<x14:conditionalFormattings>");
        for f in formats {
            f.write(out);
        }
        out.extend_from_slice(b"</x14:conditionalFormattings></ext>");
    }
    if !validations.is_empty() {
        ext(out, "{CCE6A557-97BC-4b89-ADB6-D9C93CAAB3DF}");
        out.extend_from_slice(
            format!(
                "<x14:dataValidations count=\"{}\" xmlns:xm=\"{NS_XM}\">",
                validations.len()
            )
            .as_bytes(),
        );
        for (v, ranges) in validations {
            out.extend_from_slice(b"<x14:dataValidation");
            for (k, val) in &v.attrs {
                out.push(b' ');
                out.extend_from_slice(k.as_bytes());
                out.extend_from_slice(b"=\"");
                push_xml_attr(out, val);
                out.push(b'"');
            }
            out.push(b'>');
            // The body was made by `ext_validation`: `<formula1>text</formula1>..`.
            for (i, t) in crate::anchored::formula_texts(&v.body).iter().enumerate() {
                let n = i + 1;
                out.extend_from_slice(format!("<x14:formula{n}><xm:f>").as_bytes());
                push_xml_text(out, t);
                out.extend_from_slice(format!("</xm:f></x14:formula{n}>").as_bytes());
            }
            write_sqref(out, ranges);
            out.extend_from_slice(b"</x14:dataValidation>");
        }
        out.extend_from_slice(b"</x14:dataValidations></ext>");
    }
    out.extend_from_slice(b"</extLst>");
}

// ------------------------------------------------------------------ links between the halves

/// The bytes that name the extended half `id` inside a plain rule.
pub(crate) fn link_xml(id: &str) -> String {
    format!("{LINK_OPEN}{id}{LINK_CLOSE}")
}

/// The ids the plain rules in `cf` name, in order.
pub(crate) fn links_of(cf: &[u8]) -> Vec<String> {
    let f = memchr::memmem::Finder::new(LINK_OPEN);
    f.find_iter(cf)
        .filter_map(|i| {
            let at = i + LINK_OPEN.len();
            let id = std::str::from_utf8(cf.get(at..at + 38)?).ok()?;
            is_guid(id).then(|| id.to_string())
        })
        .collect()
}

/// `cf` without the links whose id is not in `keep`.
pub(crate) fn strip_links(cf: &[u8], keep: &FxHashSet<String>) -> Vec<u8> {
    let f = memchr::memmem::Finder::new(LINK_OPEN);
    let mut out = Vec::with_capacity(cf.len());
    let mut from = 0;
    for i in f.find_iter(cf) {
        let at = i + LINK_OPEN.len();
        let end = at + 38 + LINK_CLOSE.len();
        let kept = cf
            .get(at..at + 38)
            .is_some_and(|id| keep.contains(&*String::from_utf8_lossy(id)));
        if !kept && end <= cf.len() {
            out.extend_from_slice(&cf[from..i]);
            from = end;
        }
    }
    out.extend_from_slice(&cf[from..]);
    out
}

// ------------------------------------------------------------------ reading

/// Namespace declarations in scope, inner ones last.
pub(crate) type Scope = Vec<(Vec<u8>, Vec<u8>)>;

/// Most namespace declarations in scope that are followed.
const MAX_SCOPE: usize = 128;

/// Adds the declarations of `e` to `scope`.
pub(crate) fn declare(scope: &mut Scope, e: &BytesStart<'_>) {
    for a in e.attributes().with_checks(false).flatten() {
        let k = a.key.as_ref();
        if k == b"xmlns" || k.starts_with(b"xmlns:") {
            scope.retain(|(o, _)| o != k);
            // Far more than any writer declares; each one is searched for every name.
            if scope.len() >= MAX_SCOPE {
                return;
            }
            scope.push((k.to_vec(), a.value.to_vec()));
        }
    }
}

/// Copies one element of the sheet with everything below it, as it is written in the file.
pub(crate) struct ExtCapture {
    out: Vec<u8>,
    /// Names of the open elements, and how many namespaces each declares.
    stack: Vec<(Vec<u8>, usize)>,
    overflow: bool,
}

impl ExtCapture {
    /// `scope`: the namespaces declared around the element.
    pub fn new(scope: &Scope) -> ExtCapture {
        let mut out = b"<scope".to_vec();
        for (k, v) in scope {
            out.push(b' ');
            out.extend_from_slice(k);
            out.extend_from_slice(b"=\"");
            for &b in v {
                match b {
                    b'"' => out.extend_from_slice(b"&quot;"),
                    _ => out.push(b),
                }
            }
            out.push(b'"');
        }
        out.push(b'>');
        ExtCapture {
            out,
            stack: Vec::new(),
            overflow: false,
        }
    }

    /// Feeds the next event (the first is the element's start or empty tag).
    pub fn feed(&mut self, ev: &Event<'_>) -> crate::keep::Capture {
        use crate::keep::Capture;
        // More attributes on an element, or namespaces in scope, than any rule has: both are searched
        // over and over, so the block is given up like one that is too large.
        if let Event::Start(e) | Event::Empty(e) = ev {
            let (mut attrs, mut spaces) = (0, 0);
            for a in e.attributes().with_checks(false).flatten() {
                attrs += 1;
                spaces += usize::from(a.key.as_ref().starts_with(b"xmlns"));
            }
            let open: usize = self.stack.iter().map(|s| s.1).sum();
            if attrs > MAX_ATTRS || open + spaces > MAX_SCOPE {
                self.overflow = true;
                self.out = Vec::new();
            }
            if let Event::Start(e) = ev {
                if self.stack.len() >= MAX_DEPTH {
                    return Capture::Abort;
                }
                self.stack.push((e.name().as_ref().to_vec(), spaces));
            }
        }
        let mut push = |parts: &[&[u8]]| {
            if !self.overflow {
                parts.iter().for_each(|p| self.out.extend_from_slice(p));
                if self.out.len() > MAX_EXT_BYTES {
                    self.overflow = true;
                    self.out = Vec::new();
                }
            }
        };
        match ev {
            Event::Eof => return Capture::Abort,
            Event::Start(e) => push(&[b"<", e, b">"]),
            Event::Empty(e) => push(&[b"<", e, b"/>"]),
            Event::End(e) => {
                if self.stack.last().map(|s| s.0.as_slice()) != Some(e.name().as_ref()) {
                    return Capture::Abort;
                }
                self.stack.pop();
                push(&[b"</", e.name().as_ref(), b">"]);
            }
            Event::Text(t) => push(&[t]),
            Event::CData(t) => {
                let esc = quick_xml::escape::escape(String::from_utf8_lossy(t)).into_owned();
                push(&[esc.as_bytes()]);
            }
            _ => {}
        }
        if self.stack.is_empty() {
            Capture::Done
        } else {
            Capture::More
        }
    }

    /// The captured element, `None` when it was too large.
    pub fn finish(mut self) -> Option<Vec<u8>> {
        if self.overflow {
            return None;
        }
        self.out.extend_from_slice(b"</scope>");
        Some(self.out)
    }
}

/// What a captured `x14:conditionalFormattings` or `x14:dataValidations` holds.
#[derive(Default)]
pub(crate) struct ExtRules {
    pub formats: Vec<KeptExtFormat>,
    pub validations: Vec<KeptValidation>,
    /// Something in it could not be kept.
    pub lost: bool,
    /// Settings of rules and validations that are kept were left out.
    pub cut: bool,
}

/// Reads the output of [`ExtCapture::finish`].
pub(crate) fn parse(raw: &[u8]) -> ExtRules {
    let mut out = ExtRules::default();
    if parse_into(raw, &mut out).is_none() {
        out.lost = true;
    }
    out
}

fn ns_of(r: &ResolveResult<'_>) -> Ns {
    match r {
        ResolveResult::Bound(Namespace(n)) if *n == NS_X14.as_bytes() => Ns::X14,
        ResolveResult::Bound(Namespace(n)) if *n == NS_XM.as_bytes() => Ns::Xm,
        ResolveResult::Bound(Namespace(n)) if *n == NS_MAIN || *n == NS_MAIN_STRICT => Ns::Main,
        _ => Ns::Other,
    }
}

/// `None` when the rest could not be read.
fn parse_into(raw: &[u8], out: &mut ExtRules) -> Option<()> {
    let mut r = NsReader::from_reader(raw);
    // The capture's root, then the block.
    let mut depth = 0;
    loop {
        let (ns, ev) = r.read_resolved_event().ok()?;
        let ns = ns_of(&ns);
        let (e, empty) = match &ev {
            Event::Start(e) => (e, false),
            Event::Empty(e) => (e, true),
            Event::End(_) => {
                depth -= 1;
                continue;
            }
            Event::Eof => return Some(()),
            _ => continue,
        };
        if depth < 2 {
            let known = matches!(
                e.local_name().as_ref(),
                b"conditionalFormattings" | b"dataValidations"
            );
            if depth == 1 && !(ns == Ns::X14 && known) {
                return None;
            }
            depth += usize::from(!empty);
            continue;
        }
        let mut left = MAX_NODES;
        let node = read_node(&mut r, ns, e.clone().into_owned(), empty, 0, &mut left)?;
        if node.is(Ns::X14, "conditionalFormatting") {
            out.lost |= !ext_format(node, &mut out.formats, &mut out.cut);
        } else if node.is(Ns::X14, "dataValidation") {
            match ext_validation(node, &mut out.cut) {
                Some(v) => out.validations.push(v),
                None => out.lost = true,
            }
        } else if &*node.name != "extLst" {
            out.lost = true;
        }
    }
}

fn read_node(
    r: &mut NsReader<&[u8]>,
    ns: Ns,
    e: BytesStart<'static>,
    empty: bool,
    depth: usize,
    left: &mut usize,
) -> Option<Node> {
    *left = left.checked_sub(1)?;
    if depth > MAX_DEPTH {
        return None;
    }
    let mut attrs: Vec<(Box<str>, String)> = Vec::new();
    // Names XML does not allow belong to no schema.
    let mut valid = is_name(e.local_name().as_ref());
    for a in e.attributes().with_checks(false) {
        let a = a.ok()?;
        let k = std::str::from_utf8(a.key.as_ref()).ok()?;
        if k.contains(':') || k == "xmlns" || attrs.iter().any(|(o, _)| &**o == k) {
            continue;
        }
        let v = a.unescape_value().ok()?;
        if !xml_chars(&v) {
            return None;
        }
        valid &= is_name(k.as_bytes());
        attrs.push((k.into(), v.into_owned()));
    }
    let mut n = Node {
        ns: if valid { ns } else { Ns::Other },
        name: std::str::from_utf8(e.local_name().as_ref()).ok()?.into(),
        attrs,
        kids: Vec::new(),
        text: String::new(),
    };
    loop {
        if empty {
            break;
        }
        let (ns, ev) = r.read_resolved_event().ok()?;
        let ns = ns_of(&ns);
        match ev {
            Event::Start(e) => {
                let e = e.into_owned();
                n.kids.push(read_node(r, ns, e, false, depth + 1, left)?);
            }
            Event::Empty(e) => {
                let e = e.into_owned();
                n.kids.push(read_node(r, ns, e, true, depth + 1, left)?);
            }
            Event::Text(t) => n.text.push_str(&t.unescape().ok()?),
            Event::End(_) => break,
            Event::Eof => return None,
            _ => {}
        }
    }
    if !xml_chars(&n.text) {
        return None;
    }
    // Indentation between elements.
    if n.text.trim().is_empty() {
        n.text.clear();
    }
    Some(n)
}

/// Takes the `xm:sqref` out of `n`; empty when there is none or it cannot be read in full.
fn take_ranges(n: &mut Node) -> Vec<Rect> {
    let Some(i) = n.kids.iter().position(|k| k.is(Ns::Xm, "sqref")) else {
        return Vec::new();
    };
    let t = n.kids.remove(i).text;
    let v = parse_sqref(t.as_bytes());
    if v.len() == t.split_ascii_whitespace().count() {
        v
    } else {
        Vec::new()
    }
}

/// Adds the format; false when some of it (or all) could not be kept.
fn ext_format(mut n: Node, out: &mut Vec<KeptExtFormat>, cut: &mut bool) -> bool {
    let ranges = take_ranges(&mut n);
    if ranges.is_empty() {
        return false;
    }
    let pivot = matches!(n.attr("pivot"), Some("1" | "true"));
    cut_attrs(&mut n, &["pivot"], cut);
    cut_ext_lst(&mut n, cut);
    let mut whole = true;
    let mut rules = Vec::new();
    for k in std::mem::take(&mut n.kids) {
        let rule = k
            .is(Ns::X14, "cfRule")
            .then(|| ExtRule::new(k, cut))
            .flatten();
        match rule {
            Some(r) => rules.push(r),
            None => whole = false,
        }
    }
    if !rules.is_empty() {
        out.push(KeptExtFormat {
            ranges,
            pivot,
            rules,
        });
    }
    whole
}

/// The validation in the form of the plain ones: `<formula1>text</formula1>` as its content.
fn ext_validation(mut n: Node, cut: &mut bool) -> Option<KeptValidation> {
    let ranges = take_ranges(&mut n);
    if ranges.is_empty() {
        return None;
    }
    cut_attrs(&mut n, VALIDATION, cut);
    cut_ext_lst(&mut n, cut);
    let mut body = Vec::new();
    for (next, k) in (1..).zip(&n.kids) {
        let name = format!("formula{next}");
        let [f] = k.kids.as_slice() else {
            return None;
        };
        if next > 2 || !k.is(Ns::X14, &name) || !f.is(Ns::Xm, "f") || !f.kids.is_empty() {
            return None;
        }
        body.extend_from_slice(format!("<{name}>").as_bytes());
        push_xml_text(&mut body, &f.text);
        body.extend_from_slice(format!("</{name}>").as_bytes());
    }
    Some(KeptValidation {
        ranges,
        attrs: n
            .attrs
            .into_iter()
            .map(|(k, v)| (k.into_string(), v))
            .collect(),
        body: Arc::from(body),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "{11111111-2222-3333-4444-555555555555}";

    fn block(kind: &str, inner: &str) -> ExtRules {
        parse(
            format!(
                r#"<scope xmlns="{}" xmlns:x="{NS_X14}" xmlns:m="{NS_XM}"><x:{kind}>{inner}</x:{kind}></scope>"#,
                std::str::from_utf8(NS_MAIN).unwrap()
            )
            .as_bytes(),
        )
    }

    fn cf(rule: &str) -> ExtRules {
        block(
            "conditionalFormattings",
            &format!(
                "<x:conditionalFormatting>{rule}<m:sqref>A1:A3</m:sqref></x:conditionalFormatting>"
            ),
        )
    }

    fn written(r: &ExtRules) -> String {
        let mut out = Vec::new();
        let v: Vec<_> = r
            .validations
            .iter()
            .map(|v| (v, v.ranges.clone()))
            .collect();
        write_ext_lst(&mut out, &r.formats, &v);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn other_prefixes_are_written_as_x14_and_xm() {
        let r = cf(&format!(
            r#"<x:cfRule type="expression" priority="1" id="{ID}" odd="1" m:p="2"><m:f>A1&gt;1</m:f><x:dxf><font><b/></font></x:dxf><x:extLst><x:ext/></x:extLst></x:cfRule>"#
        ));
        // The odd attribute and the nested extension are left out, the rule stays.
        assert!(!r.lost && r.cut);
        let w = written(&r);
        assert!(
            w.contains(&format!(
                r#"<x14:cfRule type="expression" priority="1" id="{ID}"><xm:f>A1&gt;1</xm:f><x14:dxf><font><b/></font></x14:dxf></x14:cfRule><xm:sqref>A1:A3</xm:sqref>"#
            )),
            "{w}"
        );
    }

    #[test]
    fn what_the_schema_does_not_allow_is_lost() {
        for rule in [
            // Unknown element, wrong namespace, wrong order, too few or many thresholds.
            r#"<x:cfRule type="expression" priority="1"><x:new/></x:cfRule>"#,
            r#"<x:cfRule type="expression" priority="1"><f>1</f></x:cfRule>"#,
            r#"<x:cfRule type="expression" priority="1"><x:dxf/><m:f>1</m:f></x:cfRule>"#,
            r#"<x:cfRule type="dataBar" priority="1"><x:dataBar><x:cfvo type="min"/></x:dataBar></x:cfRule>"#,
            r#"<x:cfRule type="iconSet" priority="1"><x:iconSet><x:cfvo type="min"/><x:cfvo/><x:cfvo type="max"/></x:iconSet></x:cfRule>"#,
            r#"<x:cfRule type="expression" priority="1"><m:f>1</m:f>text</x:cfRule>"#,
            r#"<x:cfRule type="expression" priority="1"><x:dxf><x:font/></x:dxf></x:cfRule>"#,
            // No priority and no usable id, a priority that is no number.
            r#"<x:cfRule type="dataBar"/>"#,
            r#"<x:cfRule type="dataBar" id="7"/>"#,
            r#"<x:cfRule type="expression" priority="x"><m:f>1</m:f></x:cfRule>"#,
            // Names XML does not allow.
            r#"<x:cfRule type="expression" priority="1"><x:dxf><font><b a<b="1"/></font></x:dxf></x:cfRule>"#,
            r#"<x:cfRule type="expression" priority="1"><x:dxf><font><b 1a="1"/></font></x:dxf></x:cfRule>"#,
            // A character XML does not allow, an unknown entity.
            r#"<x:cfRule type="expression" priority="1"><m:f>"&#1;"</m:f></x:cfRule>"#,
            r#"<x:cfRule type="expression" priority="1" text="&nope;"><m:f>1</m:f></x:cfRule>"#,
        ] {
            let r = cf(rule);
            assert!(r.lost && r.formats.is_empty(), "{rule}");
        }
    }

    #[test]
    fn a_bad_rule_does_not_take_the_good_ones_along() {
        let good = r#"<x:cfRule type="expression" priority="1"><m:f>1</m:f></x:cfRule>"#;
        let r = cf(&format!("{good}<x:cfRule/>{good}"));
        assert!(r.lost);
        assert_eq!(r.formats[0].rules.len(), 2);
    }

    #[test]
    fn ranges_must_be_readable() {
        for sqref in [
            "",
            "<m:sqref/>",
            "<m:sqref>A1 B</m:sqref>",
            "<x:sqref>A1</x:sqref>",
        ] {
            let r = block(
                "conditionalFormattings",
                &format!(
                    r#"<x:conditionalFormatting><x:cfRule priority="1"/>{sqref}</x:conditionalFormatting>"#
                ),
            );
            assert!(r.lost && r.formats.is_empty(), "{sqref}");
        }
    }

    #[test]
    fn validations_round_trip_and_bad_ones_are_lost() {
        let dv = |inner: &str| {
            block(
                "dataValidations",
                &format!(
                    r#"<x:dataValidation type="whole" sqref="Z1" uid="1">{inner}<m:sqref>A1</m:sqref></x:dataValidation>"#
                ),
            )
        };
        let r = dv(
            "<x:formula1><m:f>S!A1&amp;1</m:f></x:formula1><x:formula2><m:f>2</m:f></x:formula2>",
        );
        assert!(!r.lost && r.cut);
        assert!(written(&r).contains(
            r#"<x14:dataValidation type="whole"><x14:formula1><xm:f>S!A1&amp;1</xm:f></x14:formula1><x14:formula2><xm:f>2</xm:f></x14:formula2><xm:sqref>A1</xm:sqref></x14:dataValidation>"#
        ));
        for bad in [
            "<x:formula2><m:f>2</m:f></x:formula2>",
            "<x:formula1>2</x:formula1>",
            "<x:formula1><m:f>2</m:f><m:f>2</m:f></x:formula1>",
            "<x:other/>",
        ] {
            let r = dv(bad);
            assert!(r.lost && r.validations.is_empty(), "{bad}");
        }
    }

    #[test]
    fn references_xml_does_not_allow() {
        for ok in ["", "a&amp;b&#10;&#x20AC;&lt;", "x\ny"] {
            assert!(valid_refs(ok.as_bytes()), "{ok}");
        }
        for bad in [
            "&", "&nbsp;", "&#1;", "&#0;", "a & b;", "&amp", "\u{1}", "&#xFFFF;",
        ] {
            assert!(!valid_refs(bad.as_bytes()), "{bad}");
        }
    }

    #[test]
    fn links_are_found_and_stripped() {
        let other = ID.replace('1', "9");
        let cf = format!("<a>{}</a><b>{}</b>", link_xml(ID), link_xml(&other));
        assert_eq!(links_of(cf.as_bytes()), [ID, other.as_str()]);
        let keep: FxHashSet<String> = [other.clone()].into_iter().collect();
        assert_eq!(
            String::from_utf8(strip_links(cf.as_bytes(), &keep)).unwrap(),
            format!("<a></a><b>{}</b>", link_xml(&other))
        );
        assert!(LINK_OPEN.contains(LINK_URI) && LINK_OPEN.contains(NS_X14));
        assert!(!is_guid("{11111111-2222-3333-4444-55555555555g}"));
    }
}
