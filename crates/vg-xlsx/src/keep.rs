//! Parts of an opened workbook that the writer can carry over unchanged: cell comments (the
//! legacy comments part plus the VML drawing that makes them show) and conditional formatting
//! (the `<conditionalFormatting>` blocks of a sheet plus the `<dxf>` styles they reference).
//!
//! The reader collects them ([`crate::XlsxBook::kept_parts`]); a caller hands them back through
//! [`crate::WriteBook::keep`]. Both are tied to cell addresses and to the workbook's sheet
//! names, so a caller that inserts or deletes rows/columns, reorders rows or renames sheets
//! must drop the affected sheets first ([`KeptParts::retain_sheets`], [`KeptParts::without_cond_formats`]).
use quick_xml::events::{BytesStart, Event};
use std::sync::Arc;

/// Cell comments of one sheet, as stored in the file.
#[derive(Clone, Debug)]
pub struct KeptComments {
    /// The comments part (`xl/commentsN.xml`), verbatim. Shared between the sheets that point at
    /// the same part and between copies of [`KeptParts`].
    pub comments: Arc<[u8]>,
    /// The VML drawing part (`xl/drawings/vmlDrawingN.vml`) holding the note shapes, verbatim.
    pub vml: Arc<[u8]>,
}

/// What of one sheet is carried over.
#[derive(Clone, Debug, Default)]
pub struct KeptSheet {
    /// Legacy cell comments, if the sheet has some and they can be carried over safely.
    pub comments: Option<KeptComments>,
    /// The sheet's `<conditionalFormatting>` elements, serialised without namespace prefixes
    /// (ready to be placed after `</sheetData>` of a default-namespace worksheet).
    pub cond_formats: Option<Arc<[u8]>>,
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
}

impl KeptParts {
    /// Whether sheet `i` has comments to carry over.
    pub fn has_comments(&self, i: usize) -> bool {
        self.sheets.get(i).is_some_and(|s| s.comments.is_some())
    }

    /// Whether sheet `i` has conditional formats to carry over.
    pub fn has_cond_formats(&self, i: usize) -> bool {
        self.sheets.get(i).is_some_and(|s| s.cond_formats.is_some())
    }

    /// A copy that keeps everything of the sheets for which `keep(index)` is true and nothing
    /// of the others.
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
                        KeptSheet::default()
                    }
                })
                .collect(),
            dxfs: self.dxfs.clone(),
            external_links: self.external_links.clone(),
        }
    }

    /// A copy without any conditional format (their rules may refer to sheet names).
    pub fn without_cond_formats(&self) -> KeptParts {
        let mut k = self.clone();
        for s in &mut k.sheets {
            s.cond_formats = None;
        }
        k
    }

    /// A copy without the conditional formats whose rules mention another sheet (a `!` in a
    /// rule): they go stale when rows or columns of that sheet move.
    pub fn without_cross_sheet_cond_formats(&self) -> KeptParts {
        let mut k = self.clone();
        for s in &mut k.sheets {
            if s.cond_formats.as_ref().is_some_and(|c| c.contains(&b'!')) {
                s.cond_formats = None;
            }
        }
        k
    }

    pub(crate) fn any_cond_formats(&self) -> bool {
        self.sheets.iter().any(|s| s.cond_formats.is_some())
    }
}

/// Most bytes of conditional formatting kept per sheet; more is dropped (and reported).
pub(crate) const MAX_CF_BYTES: usize = 8 << 20;

/// Most bytes of comments / VML parts kept across the whole workbook; more is dropped (and
/// reported).
pub(crate) const MAX_KEPT_TOTAL: u64 = 64 << 20;

/// Deepest element nesting a capture follows before it gives up.
const MAX_CAPTURE_DEPTH: usize = 64;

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

/// Re-serialises one XML element subtree from a pull parser without namespace prefixes
/// (element and attribute prefixes and `xmlns` declarations are dropped) and without any
/// `extLst` (extension content is not understood, so it is not carried over).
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
    /// Over the limit: nothing is buffered any more, only the nesting is followed.
    pub overflow: bool,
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
        }
    }

    fn open(&mut self, e: &BytesStart<'_>, empty: bool) {
        if self.overflow {
            return;
        }
        self.out.push(b'<');
        self.out.extend_from_slice(e.local_name().as_ref());
        for a in e.attributes().with_checks(false).flatten() {
            let k = a.key.as_ref();
            // `xml:space` matters (it keeps leading and trailing blanks of `<t>`); every other
            // prefixed attribute and namespace declaration is dropped with its prefix.
            if (k.contains(&b':') && k != b"xml:space") || k.starts_with(b"xmlns") {
                continue;
            }
            self.out.push(b' ');
            self.out.extend_from_slice(k);
            self.out.extend_from_slice(b"=\"");
            for &b in a.value.iter() {
                if b == b'"' {
                    self.out.extend_from_slice(b"&quot;");
                } else {
                    self.out.push(b);
                }
            }
            self.out.push(b'"');
        }
        self.out.extend_from_slice(if empty { b"/>" } else { b">" });
    }

    fn forbidden(&self, name: &[u8]) -> bool {
        // The root itself is the first element; every later one must not be a stop element.
        !self.stack.is_empty() && self.stop.contains(&name)
    }

    /// Feeds the next event (the first must be the root's start or empty tag).
    pub fn feed(&mut self, ev: &Event<'_>) -> Capture {
        let r = self.feed_inner(ev);
        if self.out.len() > self.limit && !self.overflow {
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
            Event::Text(t) if self.skip == 0 && !self.overflow => {
                self.out.extend_from_slice(t.as_ref());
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
        };
        let k = KeptParts {
            sheets: vec![s.clone(), s],
            ..KeptParts::default()
        };
        assert!(k.retain_sheets(|i| i == 1).has_cond_formats(1));
        assert!(!k.retain_sheets(|i| i == 1).has_cond_formats(0));
        assert!(!k.without_cond_formats().any_cond_formats());
        assert!(k.without_cross_sheet_cond_formats().any_cond_formats());
        let x = KeptSheet {
            comments: None,
            cond_formats: Some(Arc::from(&b"<c><f>A!$B$5&gt;0</f></c>"[..])),
        };
        let k = KeptParts {
            sheets: vec![x],
            ..KeptParts::default()
        };
        assert!(!k.without_cross_sheet_cond_formats().any_cond_formats());
    }
}
