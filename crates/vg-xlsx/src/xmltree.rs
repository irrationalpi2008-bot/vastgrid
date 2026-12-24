//! A small element tree over the bytes of an XML part: each element knows where it starts and
//! ends, so a part can be read by structure and changed by splicing bytes ([`Edits`]) without
//! touching anything else in it. Used for chart parts.
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::ops::Range;

/// Deepest nesting read (chart parts nest about 20 deep).
const MAX_DEPTH: usize = 256;
const NONE: u32 = u32::MAX;

/// Index of an element in its [`Tree`].
pub(crate) type El = usize;

#[derive(Clone, Copy, Debug)]
struct Node {
    /// `<` of the start tag.
    start: u32,
    /// Past the `>` of the start tag.
    tag_end: u32,
    /// `<` of the end tag (`tag_end` for an empty element).
    inner_end: u32,
    end: u32,
    name_len: u16,
    /// Length of the name's prefix with its colon.
    prefix_len: u16,
    first: u32,
    last: u32,
    next: u32,
}

pub(crate) struct Tree<'a> {
    xml: &'a [u8],
    nodes: Vec<Node>,
}

impl<'a> Tree<'a> {
    /// Reads `xml`; `None` when it is not one well-formed element.
    pub fn parse(xml: &'a [u8]) -> Option<Tree<'a>> {
        u32::try_from(xml.len()).ok()?;
        let mut r = Reader::from_reader(xml);
        let mut nodes: Vec<Node> = Vec::new();
        let mut stack: Vec<usize> = Vec::new();
        loop {
            let pos = r.buffer_position() as u32;
            let ev = r.read_event().ok()?;
            let now = r.buffer_position() as u32;
            match &ev {
                Event::Start(e) | Event::Empty(e) => {
                    if stack.is_empty() && !nodes.is_empty() || stack.len() >= MAX_DEPTH {
                        return None;
                    }
                    let name = e.name();
                    let i = nodes.len();
                    nodes.push(Node {
                        start: pos,
                        tag_end: now,
                        inner_end: now,
                        end: now,
                        name_len: u16::try_from(name.as_ref().len()).ok()?,
                        prefix_len: name.prefix().map_or(0, |p| p.as_ref().len() as u16 + 1),
                        first: NONE,
                        last: NONE,
                        next: NONE,
                    });
                    if let Some(&p) = stack.last() {
                        match nodes[p].last {
                            NONE => nodes[p].first = i as u32,
                            l => nodes[l as usize].next = i as u32,
                        }
                        nodes[p].last = i as u32;
                    }
                    if matches!(ev, Event::Start(_)) {
                        stack.push(i);
                    }
                }
                Event::End(_) => {
                    let i = stack.pop()?;
                    nodes[i].inner_end = pos;
                    nodes[i].end = now;
                }
                Event::Text(t) => {
                    // Broken entities make a part unreadable, wherever they are.
                    t.unescape().ok()?;
                }
                Event::Eof => break,
                _ => {}
            }
        }
        (stack.is_empty() && !nodes.is_empty()).then_some(Tree { xml, nodes })
    }

    pub const ROOT: El = 0;

    /// The element's name without its prefix.
    pub fn name(&self, e: El) -> &'a [u8] {
        let n = &self.nodes[e];
        let s = n.start as usize + 1;
        &self.xml[s + usize::from(n.prefix_len)..s + usize::from(n.name_len)]
    }

    /// The prefix of the element's name with its colon, or empty.
    pub fn prefix(&self, e: El) -> &'a str {
        let n = &self.nodes[e];
        let s = n.start as usize + 1;
        std::str::from_utf8(&self.xml[s..s + usize::from(n.prefix_len)]).unwrap_or("")
    }

    pub fn children(&self, e: El) -> impl Iterator<Item = El> + '_ {
        let mut at = self.nodes[e].first;
        std::iter::from_fn(move || {
            let i = (at != NONE).then_some(at as usize)?;
            at = self.nodes[i].next;
            Some(i)
        })
    }

    /// The first child called `name`.
    pub fn child(&self, e: El, name: &str) -> Option<El> {
        self.children(e).find(|&c| self.name(c) == name.as_bytes())
    }

    /// Follows `path` down through first children of those names.
    pub fn path(&self, e: El, path: &[&str]) -> Option<El> {
        path.iter().try_fold(e, |e, n| self.child(e, n))
    }

    /// Every element inside `e`, in document order (elements are stored in that order).
    pub fn descendants(&self, e: El) -> impl Iterator<Item = El> + '_ {
        let end = self.nodes[e].end;
        (e + 1..self.nodes.len()).take_while(move |&i| self.nodes[i].start < end)
    }

    /// The attribute `name` (as written, with its prefix if it has one).
    pub fn attr(&self, e: El, name: &str) -> Option<String> {
        let n = &self.nodes[e];
        let tag = &self.xml[n.start as usize + 1..n.tag_end as usize - 1];
        let tag = tag.strip_suffix(b"/").unwrap_or(tag);
        let s = BytesStart::from_content(std::str::from_utf8(tag).ok()?, n.name_len.into());
        let a = s
            .attributes()
            .with_checks(false)
            .flatten()
            .find(|a| a.key.as_ref() == name.as_bytes())?;
        a.unescape_value().ok().map(|v| v.into_owned())
    }

    /// The `val` attribute of the child `name` (how DrawingML writes most settings).
    pub fn val(&self, e: El, name: &str) -> Option<String> {
        self.attr(self.child(e, name)?, "val")
    }

    /// The text directly inside `e`.
    pub fn text(&self, e: El) -> String {
        let raw = &self.xml[self.inner(e)];
        if !raw.contains(&b'<') {
            return std::str::from_utf8(raw)
                .ok()
                .and_then(|s| quick_xml::escape::unescape(s).ok())
                .map(|s| s.into_owned())
                .unwrap_or_default();
        }
        // Comments, CDATA sections or child elements inside.
        let mut out = String::new();
        let mut depth = 0usize;
        let mut r = Reader::from_reader(raw);
        while let Ok(ev) = r.read_event() {
            match ev {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth = depth.saturating_sub(1),
                Event::Text(t) if depth == 0 => out.push_str(&t.unescape().unwrap_or_default()),
                Event::CData(t) if depth == 0 => out.push_str(&String::from_utf8_lossy(&t)),
                Event::Eof => break,
                _ => {}
            }
        }
        out
    }

    pub fn span(&self, e: El) -> Range<usize> {
        self.nodes[e].start as usize..self.nodes[e].end as usize
    }

    /// Between the start tag and the end tag.
    pub fn inner(&self, e: El) -> Range<usize> {
        self.nodes[e].tag_end as usize..self.nodes[e].inner_end as usize
    }

    pub fn start_tag(&self, e: El) -> &'a [u8] {
        &self.xml[self.nodes[e].start as usize..self.nodes[e].tag_end as usize]
    }

    /// The element's bytes.
    pub fn raw(&self, e: El) -> &'a [u8] {
        &self.xml[self.span(e)]
    }

    /// Whether it is written `<x/>`.
    fn is_empty_tag(&self, e: El) -> bool {
        self.start_tag(e).ends_with(b"/>")
    }

    /// The element's bytes under another local name.
    pub fn renamed(&self, e: El, name: &str) -> Vec<u8> {
        let mut ed = Edits::default();
        ed.rename(self, e, name);
        ed.apply_to(self.xml, self.span(e))
    }
}

/// Byte replacements collected against one [`Tree`].
#[derive(Default)]
pub(crate) struct Edits(Vec<(Range<usize>, Vec<u8>)>);

impl Edits {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn replace(&mut self, at: Range<usize>, with: impl Into<Vec<u8>>) {
        self.0.push((at, with.into()));
    }

    pub fn remove(&mut self, t: &Tree<'_>, e: El) {
        self.replace(t.span(e), "");
    }

    /// Replaces the text of `e`.
    pub fn set_text(&mut self, t: &Tree<'_>, e: El, text: &str) {
        let mut v = Vec::new();
        crate::util::push_xml_text(&mut v, &crate::util::xml_chars(text));
        if t.is_empty_tag(e) {
            let name = format!("{}{}", t.prefix(e), String::from_utf8_lossy(t.name(e)));
            self.open_empty(t, e, &name, &v);
        } else {
            self.replace(t.inner(e), v);
        }
    }

    fn open_empty(&mut self, t: &Tree<'_>, e: El, name: &str, inner: &[u8]) {
        let end = t.span(e).end;
        // Opened by an earlier insertion: this one goes after it.
        if let Some((_, v)) = self.0.iter_mut().find(|(r, _)| *r == (end - 2..end)) {
            let at = v.len() - name.len() - 3;
            v.splice(at..at, inner.iter().copied());
            return;
        }
        let mut v = b">".to_vec();
        v.extend_from_slice(inner);
        v.extend_from_slice(format!("</{name}>").as_bytes());
        self.replace(end - 2..end, v);
    }

    /// Sets the `val` attribute of `e` (an element that has nothing else to keep).
    pub fn set_val(&mut self, t: &Tree<'_>, e: El, val: &str) {
        self.replace(
            t.span(e),
            format!(
                "<{}{} val=\"{val}\"/>",
                t.prefix(e),
                String::from_utf8_lossy(t.name(e))
            ),
        );
    }

    /// Inserts the element `xml` called `name` into `parent`, whose children come in `order`.
    pub fn insert(&mut self, t: &Tree<'_>, parent: El, order: &[&str], name: &str, xml: &str) {
        let rank = |n: &[u8]| order.iter().position(|o| o.as_bytes() == n);
        let mine = rank(name.as_bytes()).unwrap_or(order.len());
        let after = t
            .children(parent)
            .filter(|&c| rank(t.name(c)).is_some_and(|r| r <= mine))
            .last();
        match after {
            Some(c) => {
                let at = t.span(c).end;
                self.replace(at..at, xml);
            }
            None if t.is_empty_tag(parent) => {
                let n = format!(
                    "{}{}",
                    t.prefix(parent),
                    String::from_utf8_lossy(t.name(parent))
                );
                self.open_empty(t, parent, &n, xml.as_bytes());
            }
            None => {
                let at = t.inner(parent).start;
                self.replace(at..at, xml);
            }
        }
    }

    /// Changes the local name of `e`.
    pub fn rename(&mut self, t: &Tree<'_>, e: El, name: &str) {
        let n = &t.nodes[e];
        let len = usize::from(n.name_len - n.prefix_len);
        let at = n.start as usize + 1 + usize::from(n.prefix_len);
        self.replace(at..at + len, name);
        if !t.is_empty_tag(e) {
            let at = n.inner_end as usize + 2 + usize::from(n.prefix_len);
            self.replace(at..at + len, name);
        }
    }

    /// `xml` with the replacements made (those inside an earlier, larger one are dropped).
    pub fn apply(self, xml: &[u8]) -> Vec<u8> {
        self.apply_to(xml, 0..xml.len())
    }

    fn apply_to(mut self, xml: &[u8], span: Range<usize>) -> Vec<u8> {
        self.0.sort_by_key(|(r, _)| r.start);
        let mut out = Vec::with_capacity(span.len() + 256);
        let mut at = span.start;
        for (r, with) in &self.0 {
            if r.start < at || r.end > span.end {
                debug_assert!(false, "overlapping edits at {r:?}");
                continue;
            }
            out.extend_from_slice(&xml[at..r.start]);
            out.extend_from_slice(with);
            at = r.end;
        }
        out.extend_from_slice(&xml[at..span.end]);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const X: &str = r#"<?xml version="1.0"?><c:a xmlns:c="u"><c:b val="1"/><!-- x --><c:d>t &amp; <![CDATA[<u>]]></c:d><c:b val="2"><c:e/></c:b></c:a>"#;

    #[test]
    fn reads_structure_and_text() {
        let t = Tree::parse(X.as_bytes()).unwrap();
        assert_eq!(t.name(Tree::ROOT), b"a");
        assert_eq!(t.prefix(Tree::ROOT), "c:");
        assert_eq!(t.children(0).count(), 3);
        assert_eq!(t.val(0, "b").as_deref(), Some("1"));
        assert_eq!(t.text(t.child(0, "d").unwrap()), "t & <u>");
        assert_eq!(t.descendants(0).count(), 4);
        let last = t.children(0).last().unwrap();
        assert_eq!(t.descendants(last).count(), 1);
        assert_eq!(t.renamed(last, "zz"), br#"<c:zz val="2"><c:e/></c:zz>"#);
    }

    #[test]
    fn edits_splice_and_keep_the_rest() {
        let t = Tree::parse(X.as_bytes()).unwrap();
        let mut ed = Edits::default();
        ed.set_text(&t, t.child(0, "d").unwrap(), "a<b");
        let b2 = t.children(0).last().unwrap();
        let e = t.child(b2, "e").unwrap();
        ed.insert(&t, e, &["q"], "q", "<c:q/>");
        ed.insert(&t, e, &["q", "r"], "r", "<c:r/>");
        ed.insert(&t, 0, &["b", "c", "d"], "c", "<c:c/>");
        let out = String::from_utf8(ed.apply(X.as_bytes())).unwrap();
        // `c` goes after the last `b`.
        assert_eq!(
            out,
            r#"<?xml version="1.0"?><c:a xmlns:c="u"><c:b val="1"/><!-- x --><c:d>a&lt;b</c:d><c:b val="2"><c:e><c:q/><c:r/></c:e></c:b><c:c/></c:a>"#
        );
        assert_eq!(Edits::default().apply(X.as_bytes()), X.as_bytes());
    }

    #[test]
    fn malformed_xml_is_refused() {
        for bad in [
            "",
            "x",
            "<a>",
            "<a></b>",
            "<a/><b/>",
            "<a>&nope;</a>",
            "</a>",
        ] {
            assert!(Tree::parse(bad.as_bytes()).is_none(), "{bad}");
        }
        let deep = "<a>".repeat(5000) + &"</a>".repeat(5000);
        assert!(Tree::parse(deep.as_bytes()).is_none());
    }
}
