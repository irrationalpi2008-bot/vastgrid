//! Parts of an opened workbook that the writer can carry over unchanged: cell comments (the
//! legacy comments part plus the VML drawing that makes them show) and conditional formatting
//! (the `<conditionalFormatting>` blocks of a sheet plus the `<dxf>` styles they reference).
//!
//! The reader collects them ([`crate::XlsxBook::kept_parts`]); a caller hands them back through
//! [`crate::WriteBook::keep`]. Both are tied to cell addresses and to the workbook's sheet
//! names, so a caller that inserts or deletes rows/columns, reorders rows or renames sheets
//! must drop the affected sheets first ([`KeptParts::retain_sheets`], [`KeptParts::without_cond_formats`]).
use quick_xml::events::{BytesStart, Event};

/// Cell comments of one sheet, as stored in the file.
#[derive(Clone, Debug)]
pub struct KeptComments {
    /// The comments part (`xl/commentsN.xml`), verbatim.
    pub comments: Vec<u8>,
    /// The VML drawing part (`xl/drawings/vmlDrawingN.vml`) holding the note shapes, verbatim.
    pub vml: Vec<u8>,
}

/// What of one sheet is carried over.
#[derive(Clone, Debug, Default)]
pub struct KeptSheet {
    /// Legacy cell comments, if the sheet has some and they can be carried over safely.
    pub comments: Option<KeptComments>,
    /// The sheet's `<conditionalFormatting>` elements, serialised without namespace prefixes
    /// (ready to be placed after `</sheetData>` of a default-namespace worksheet).
    pub cond_formats: Option<Vec<u8>>,
}

/// Everything [`crate::XlsxBook::kept_parts`] found, one entry per sheet of the workbook.
#[derive(Clone, Debug, Default)]
pub struct KeptParts {
    /// Indexed like the workbook's sheets.
    pub sheets: Vec<KeptSheet>,
    /// The `<dxf>` elements of styles.xml in file order: conditional-format rules refer to
    /// them by index, so they are written back as a whole whenever any sheet keeps a format.
    pub dxfs: Vec<Vec<u8>>,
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

    pub(crate) fn any_cond_formats(&self) -> bool {
        self.sheets.iter().any(|s| s.cond_formats.is_some())
    }
}

/// Most bytes of conditional formatting kept per sheet; more is dropped (and reported).
pub(crate) const MAX_CF_BYTES: usize = 8 << 20;

/// Re-serialises one XML element subtree from a pull parser without namespace prefixes
/// (element and attribute prefixes and `xmlns` declarations are dropped) and without any
/// `extLst` (extension content is not understood, so it is not carried over).
pub(crate) struct RawCapture {
    pub out: Vec<u8>,
    depth: usize,
    skip: usize,
    limit: usize,
    pub overflow: bool,
}

impl RawCapture {
    pub fn new(limit: usize) -> RawCapture {
        RawCapture {
            out: Vec::new(),
            depth: 0,
            skip: 0,
            limit,
            overflow: false,
        }
    }

    fn open(&mut self, e: &BytesStart<'_>, empty: bool) {
        self.out.push(b'<');
        self.out.extend_from_slice(e.local_name().as_ref());
        for a in e.attributes().with_checks(false).flatten() {
            let k = a.key.as_ref();
            if k.contains(&b':') || k.starts_with(b"xmlns") {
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

    /// Feeds the next event (the first must be the root's start or empty tag). True once the
    /// root element is complete.
    pub fn feed(&mut self, ev: &Event<'_>) -> bool {
        if self.out.len() > self.limit {
            self.overflow = true;
        }
        match ev {
            Event::Start(e) => {
                if self.skip > 0 || e.local_name().as_ref() == b"extLst" {
                    self.skip += 1;
                } else {
                    self.open(e, false);
                    self.depth += 1;
                }
                false
            }
            Event::Empty(e) => {
                if self.skip == 0 && e.local_name().as_ref() != b"extLst" {
                    self.open(e, true);
                }
                self.depth == 0
            }
            Event::End(e) => {
                if self.skip > 0 {
                    self.skip -= 1;
                    return false;
                }
                self.out.extend_from_slice(b"</");
                self.out.extend_from_slice(e.local_name().as_ref());
                self.out.push(b'>');
                self.depth = self.depth.saturating_sub(1);
                self.depth == 0
            }
            Event::Text(t) if self.skip == 0 => {
                self.out.extend_from_slice(t.as_ref());
                false
            }
            Event::CData(t) if self.skip == 0 => {
                let esc = quick_xml::escape::escape(String::from_utf8_lossy(t.as_ref()));
                self.out.extend_from_slice(esc.as_bytes());
                false
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quick_xml::Reader;

    fn capture(xml: &str) -> String {
        let mut r = Reader::from_str(xml);
        let mut c = RawCapture::new(1 << 20);
        loop {
            let ev = r.read_event().expect("xml");
            if matches!(ev, Event::Eof) {
                break;
            }
            if c.feed(&ev) {
                break;
            }
        }
        String::from_utf8(c.out).expect("utf8")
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
    fn retain_and_drop() {
        let s = KeptSheet {
            comments: None,
            cond_formats: Some(b"<c/>".to_vec()),
        };
        let k = KeptParts {
            sheets: vec![s.clone(), s],
            dxfs: vec![],
        };
        assert!(k.retain_sheets(|i| i == 1).has_cond_formats(1));
        assert!(!k.retain_sheets(|i| i == 1).has_cond_formats(0));
        assert!(!k.without_cond_formats().any_cond_formats());
    }
}
