//! Clipboard formats: the TSV that egui's text clipboard carries and the HTML table flavour
//! that Excel, LibreOffice and browsers exchange for multi-cell copies, behind a small
//! [`SystemClipboard`] trait: [`ArboardClipboard`] (the platform clipboard with the HTML flavour,
//! installed by the `vastgrid` binary) or [`EguiClipboard`] (text only; tests and fallback).
use vg_grid::{parse_tsv, push_tsv_field};

/// HTML `<table>` document for clipboard TSV (Excel quoting as produced by
/// `vg_grid::selection_to_tsv`), with every cell HTML-escaped and in-cell newlines as `<br>`.
///
/// Tabs become `&#9;` and leading, trailing or repeated spaces `&nbsp;` so that HTML
/// whitespace collapsing does not alter the cell; [`html_to_tsv`] reverses both.
pub fn tsv_to_html(tsv: &str) -> String {
    let rows = parse_tsv(tsv);
    let mut out = String::from("<html><head><meta charset=\"utf-8\"></head><body><table>\r\n");
    for row in &rows {
        out.push_str("<tr>");
        for cell in row {
            out.push_str("<td>");
            escape_cell(&mut out, cell);
            out.push_str("</td>");
        }
        out.push_str("</tr>\r\n");
    }
    out.push_str("</table></body></html>\r\n");
    out
}

/// Appends `cell` as HTML text content (see [`tsv_to_html`]).
fn escape_cell(out: &mut String, cell: &str) {
    let chars: Vec<char> = cell.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#9;"),
            '\r' if chars.get(i + 1) == Some(&'\n') => {}
            '\n' | '\r' => out.push_str("<br>"),
            ' ' => {
                // A space survives collapsing only between two non-space characters on a line.
                let prev_ok = i > 0 && !matches!(chars[i - 1], ' ' | '\n' | '\r');
                let next_ok =
                    matches!(chars.get(i + 1), Some(c) if !matches!(c, ' ' | '\n' | '\r'));
                if prev_ok && next_ok {
                    out.push(' ');
                } else {
                    out.push_str("&nbsp;");
                }
            }
            _ => out.push(ch),
        }
        i += 1;
    }
}

/// TSV (Excel quoting) for the first `<table>` of an HTML clipboard fragment, honouring
/// `colspan`/`rowspan` (spanned slots stay empty), `<br>` as an in-cell newline and HTML
/// entities. `None` when the fragment holds no table.
///
/// Whitespace collapses as in HTML; `&nbsp;` decodes to a plain space that is kept (a cell
/// holding only `&nbsp;` becomes spaces) and `<br>` line ends are kept even at the end of a cell,
/// so `html_to_tsv(tsv_to_html(x))` reproduces `x` (an in-cell `\r\n` comes back as `\n`).
/// `<p>`/`<div>` blocks inside a cell start a new line (a block's closing line end is dropped). Rows are padded to the widest row and each ends with `\r\n`, like
/// `vg_grid::selection_to_tsv`. Nested tables contribute their text to the enclosing cell.
///
/// Limits: the result is truncated to Excel's sheet size (16,384 columns, 1,048,576 rows) and
/// to 16,777,216 padded cells in total (rows past that are dropped); `colspan`/`rowspan` are
/// capped at 1,000 and at the space left. Work and memory stay linear in the input plus the
/// output.
pub fn html_to_tsv(html: &str) -> Option<String> {
    let mut b = TableBuilder::default();
    let mut lex = Lexer { s: html, pos: 0 };
    let mut depth = 0usize;
    let mut found = false;
    while let Some(tok) = lex.next_token() {
        match tok {
            Token::Text(t) => {
                if depth > 0 {
                    b.text(t);
                }
            }
            Token::Tag(tag) => {
                if tag.name == "table" {
                    if tag.closing {
                        if depth == 1 {
                            break;
                        }
                        depth = depth.saturating_sub(1);
                    } else if !tag.self_closing {
                        depth += 1;
                        found = true;
                    }
                    continue;
                }
                if depth == 0 {
                    continue;
                }
                if b.full {
                    break;
                }
                if depth > 1 {
                    // Nested table: keep its text, flatten its structure.
                    if !tag.closing && matches!(tag.name.as_str(), "td" | "th") {
                        b.soft_space();
                    } else if tag.name == "br" {
                        b.line_break();
                    } else if matches!(tag.name.as_str(), "tr" | "p" | "div") {
                        b.block_break();
                    }
                    continue;
                }
                match (tag.name.as_str(), tag.closing) {
                    ("tr", false) => b.start_row(),
                    ("tr", true) => b.end_row(),
                    ("td" | "th", false) => b.start_cell(tag.colspan, tag.rowspan),
                    ("td" | "th", true) => b.end_cell(),
                    ("br", _) => b.line_break(),
                    ("p" | "div" | "li", _) => b.block_break(),
                    ("thead" | "tbody" | "tfoot", _) => b.end_row(),
                    _ => {}
                }
            }
        }
    }
    if !found {
        return None;
    }
    b.end_row();
    Some(b.into_tsv())
}

/// A start or end tag with the attributes the table builder needs.
#[derive(Debug)]
struct Tag {
    /// Lower-cased element name.
    name: String,
    closing: bool,
    self_closing: bool,
    colspan: usize,
    rowspan: usize,
}

#[derive(Debug)]
enum Token<'a> {
    Text(&'a str),
    Tag(Tag),
}

/// A tolerant HTML tokenizer: skips comments, `<!...>`/`<?...>` declarations and the contents
/// of `<style>`/`<script>`, and treats a `<` that does not start a tag as text.
struct Lexer<'a> {
    s: &'a str,
    pos: usize,
}

/// Cap for `colspan`/`rowspan`, so a hostile fragment cannot allocate a huge grid.
const MAX_SPAN: usize = 1000;

impl<'a> Lexer<'a> {
    fn next_token(&mut self) -> Option<Token<'a>> {
        loop {
            let rest = &self.s[self.pos..];
            if rest.is_empty() {
                return None;
            }
            if !rest.starts_with('<') {
                let end = rest.find('<').unwrap_or(rest.len());
                self.pos += end;
                return Some(Token::Text(&rest[..end]));
            }
            let bytes = rest.as_bytes();
            let next = bytes.get(1).copied();
            match next {
                Some(b'!') if rest.starts_with("<!--") => {
                    self.pos += rest[4..].find("-->").map_or(rest.len(), |i| i + 7);
                }
                Some(b'!' | b'?') => {
                    self.pos += rest.find('>').map_or(rest.len(), |i| i + 1);
                }
                Some(c) if c.is_ascii_alphabetic() || c == b'/' => {
                    let Some((tag, len)) = parse_tag(rest) else {
                        // `</` not followed by a name, or an unterminated tag: drop the rest
                        // of it like a browser would.
                        self.pos += rest.find('>').map_or(rest.len(), |i| i + 1);
                        continue;
                    };
                    self.pos += len;
                    if !tag.closing
                        && !tag.self_closing
                        && matches!(tag.name.as_str(), "style" | "script")
                    {
                        self.skip_raw_text(&tag.name);
                        continue;
                    }
                    return Some(Token::Tag(tag));
                }
                _ => {
                    self.pos += 1;
                    return Some(Token::Text("<"));
                }
            }
        }
    }

    /// Skips to just past `</name ...>` (ASCII case-insensitive) or the end of input.
    ///
    /// Allocation-free and linear in the bytes skipped, so a fragment holding many
    /// `<script></script>` pairs stays linear overall.
    fn skip_raw_text(&mut self, name: &str) {
        let hay = &self.s.as_bytes()[self.pos..];
        let name = name.as_bytes();
        let n = name.len() + 2;
        let found = (0..hay.len().saturating_sub(n - 1)).find(|&i| {
            hay[i] == b'<' && hay[i + 1] == b'/' && hay[i + 2..i + n].eq_ignore_ascii_case(name)
        });
        match found {
            Some(i) => {
                let after = &hay[i..];
                self.pos += i + after
                    .iter()
                    .position(|&c| c == b'>')
                    .map_or(after.len(), |j| j + 1);
            }
            None => self.pos = self.s.len(),
        }
    }
}

/// Parses a tag at the start of `s` (which starts with `<`); returns it and its byte length.
fn parse_tag(s: &str) -> Option<(Tag, usize)> {
    let b = s.as_bytes();
    let mut i = 1;
    let closing = b.get(i) == Some(&b'/');
    if closing {
        i += 1;
    }
    let name_start = i;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'-' || b[i] == b':') {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let mut tag = Tag {
        name: s[name_start..i].to_ascii_lowercase(),
        closing,
        self_closing: false,
        colspan: 1,
        rowspan: 1,
    };
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        match b.get(i) {
            None => return Some((tag, b.len())),
            Some(b'>') => return Some((tag, i + 1)),
            Some(b'/') => {
                i += 1;
                if b.get(i) == Some(&b'>') {
                    tag.self_closing = true;
                    return Some((tag, i + 1));
                }
                continue;
            }
            _ => {}
        }
        let an_start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        let attr = s[an_start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = "";
        if b.get(i) == Some(&b'=') {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            match b.get(i) {
                Some(&q @ (b'"' | b'\'')) => {
                    let start = i + 1;
                    let end = s[start..].find(q as char).map_or(b.len(), |j| start + j);
                    value = &s[start..end];
                    i = (end + 1).min(b.len());
                }
                _ => {
                    let start = i;
                    while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                        i += 1;
                    }
                    value = &s[start..i];
                }
            }
        }
        if attr == "colspan" || attr == "rowspan" {
            let n = value
                .trim()
                .parse::<u64>()
                .map_or(1, |n| n.clamp(1, MAX_SPAN as u64) as usize);
            if attr == "colspan" {
                tag.colspan = n;
            } else {
                tag.rowspan = n;
            }
        }
    }
}

/// Decodes the entity starting at `s[0] == '&'`; returns the text and the bytes consumed.
fn decode_entity(s: &str) -> Option<(char, usize)> {
    let semi = s
        .char_indices()
        .take(12)
        .find(|&(_, c)| c == ';')
        .map(|(i, _)| i)?;
    let body = &s[1..semi];
    let ch = if let Some(num) = body.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        char::from_u32(code)
            .filter(|&c| c != '\0')
            .unwrap_or('\u{FFFD}')
    } else {
        match body {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            // A protected (never collapsed) plain space: spreadsheets want spaces, not NBSP.
            "nbsp" => ' ',
            _ => return None,
        }
    };
    Some((ch, semi + 1))
}

/// Most columns a pasted table can produce (Excel's sheet width); cells beyond are dropped.
const MAX_COLS: usize = 16_384;
/// Most rows a pasted table can produce (Excel's sheet height); rows beyond are dropped.
const MAX_ROWS: usize = 1_048_576;
/// Most padded cells (rows × width) the TSV may hold; rows past the budget are dropped so a
/// tiny hostile fragment (one very wide row followed by many short ones) cannot expand into
/// gigabytes of padding.
const MAX_CELLS: usize = 1 << 24;

/// Accumulates the table grid while the tokenizer walks it.
///
/// Rows are stored sparsely (only cells that start there), so memory is O(cells read) and
/// spans cost nothing; padding happens in [`TableBuilder::into_tsv`].
#[derive(Default)]
struct TableBuilder {
    /// Per row: `(column, text)` of the cells starting in it, in increasing column order.
    rows: Vec<Vec<(usize, String)>>,
    /// Widest row so far (one past the last column covered by a cell).
    width: usize,
    /// Remaining rows each column is still covered by a `rowspan` from above.
    pending: Vec<usize>,
    /// Columns of the current row already taken by a `rowspan` from above.
    occupied: Vec<bool>,
    in_row: bool,
    /// No further rows fit the limits: everything after is ignored.
    full: bool,
    col: usize,
    /// The cell being filled: (row index, index into that row's cells).
    cell: Option<(usize, usize)>,
    buf: String,
    /// Collapsible whitespace seen since the last character of `buf`.
    space: bool,
    /// The trailing `\n` of `buf` came from a block boundary rather than a `<br>`.
    soft_nl: bool,
}

impl TableBuilder {
    fn start_row(&mut self) {
        self.end_row();
        if self.full {
            return;
        }
        let next = self.rows.len() + 1;
        if next > MAX_ROWS || next.saturating_mul(self.width.max(1)) > MAX_CELLS {
            self.full = true;
            return;
        }
        self.rows.push(Vec::new());
        self.in_row = true;
        self.col = 0;
        // O(width) per row; bounded by the MAX_CELLS budget checked above.
        self.occupied.clear();
        self.occupied.extend(self.pending.iter().map(|&n| n > 0));
        for n in &mut self.pending {
            *n = n.saturating_sub(1);
        }
    }

    fn end_row(&mut self) {
        self.end_cell();
        self.in_row = false;
    }

    fn start_cell(&mut self, colspan: usize, rowspan: usize) {
        self.end_cell();
        if !self.in_row {
            self.start_row();
        }
        if self.full {
            return;
        }
        while self.occupied.get(self.col).copied().unwrap_or(false) {
            self.col += 1;
        }
        if self.col >= MAX_COLS {
            // Past the last column: drop the cell (its text is ignored).
            return;
        }
        let row = self.rows.len() - 1;
        let end = self.col + colspan.clamp(1, MAX_COLS - self.col);
        let below = rowspan.clamp(1, MAX_ROWS - row) - 1;
        if below > 0 {
            if self.pending.len() < end {
                self.pending.resize(end, 0);
            }
            for c in self.col..end {
                self.pending[c] = self.pending[c].max(below);
            }
        }
        self.width = self.width.max(end);
        self.rows[row].push((self.col, String::new()));
        self.cell = Some((row, self.rows[row].len() - 1));
        self.col = end;
    }

    fn end_cell(&mut self) {
        let Some((row, idx)) = self.cell.take() else {
            return;
        };
        let mut text = std::mem::take(&mut self.buf);
        self.space = false;
        // A line end added by a closing block (`</p>`, `</div>`) is layout, not content; explicit
        // `<br>` line ends and `&nbsp;`-only cells are content and are kept.
        if self.soft_nl && text.ends_with('\n') {
            text.pop();
        }
        self.soft_nl = false;
        self.rows[row][idx].1 = text;
    }

    /// Source text inside the table.
    fn text(&mut self, t: &str) {
        if self.cell.is_none() {
            return;
        }
        let mut rest = t;
        while let Some(ch) = rest.chars().next() {
            if ch == '&' {
                if let Some((dec, len)) = decode_entity(rest) {
                    self.push_char(dec);
                    rest = &rest[len..];
                    continue;
                }
            }
            if matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0C') {
                self.space = true;
            } else {
                self.push_char(ch);
            }
            rest = &rest[ch.len_utf8()..];
        }
    }

    /// Appends a literal character, first emitting any pending collapsed space.
    fn push_char(&mut self, ch: char) {
        if self.space && !self.buf.is_empty() && !self.buf.ends_with('\n') {
            self.buf.push(' ');
        }
        self.space = false;
        self.soft_nl = false;
        self.buf.push(ch);
    }

    fn line_break(&mut self) {
        if self.cell.is_some() {
            self.buf.push('\n');
            self.space = false;
            self.soft_nl = false;
        }
    }

    /// A block boundary (`<p>`, `<div>`): a line break unless at the start of a line.
    fn block_break(&mut self) {
        if !self.buf.is_empty() && !self.buf.ends_with('\n') {
            self.line_break();
            self.soft_nl = true;
        }
    }

    /// Whitespace between nested-table cells.
    fn soft_space(&mut self) {
        self.space = true;
    }

    fn into_tsv(mut self) -> String {
        self.end_row();
        let width = self.width;
        let keep = self.rows.len().min(MAX_ROWS).min(MAX_CELLS / width.max(1));
        let mut out = String::new();
        for row in &self.rows[..keep] {
            let mut cells = row.iter().peekable();
            for c in 0..width {
                if c > 0 {
                    out.push('\t');
                }
                if let Some((_, field)) = cells.next_if(|(col, _)| *col == c) {
                    push_tsv_field(&mut out, field);
                }
            }
            out.push_str("\r\n");
        }
        out
    }
}

/// The platform clipboard as the app uses it.
pub trait SystemClipboard {
    /// Puts a copy on the clipboard: plain `tsv` and, where supported, the `html` flavour
    /// (empty when [`SystemClipboard::supports_html`] is false or the copy is too large).
    fn put(&mut self, ctx: &egui::Context, tsv: &str, html: &str);
    /// Whether `put` stores the HTML flavour; when false the app does not build it (it costs
    /// time and memory proportional to the copy). Defaults to true.
    fn supports_html(&self) -> bool {
        true
    }
    /// The clipboard's HTML flavour converted to TSV, when the platform exposes one; `None`
    /// falls back to `pasted_text`, the plain text the paste event delivered.
    ///
    /// Called on the UI thread when a paste arrives, so implementations must be bounded: they
    /// skip HTML for large pastes, for text the app put on the clipboard itself, and when the
    /// clipboard's HTML does not belong to `pasted_text`; see [`ArboardClipboard`].
    fn paste_html_as_tsv(&mut self, pasted_text: &str) -> Option<String>;
    /// The clipboard's raw HTML flavour under the same rules as
    /// [`SystemClipboard::paste_html_as_tsv`] (hosts that import HTML themselves use it);
    /// `None` when there is none. Defaults to `None`.
    fn paste_html(&mut self, _pasted_text: &str) -> Option<String> {
        None
    }
}

/// Text-only clipboard through egui (`OutputCommand::CopyText`).
#[derive(Default)]
pub struct EguiClipboard;

impl SystemClipboard for EguiClipboard {
    /// Copies `tsv` as plain text; egui has no HTML flavour, so `html` is dropped.
    fn put(&mut self, ctx: &egui::Context, tsv: &str, _html: &str) {
        ctx.copy_text(tsv.to_owned());
    }

    /// egui has no HTML flavour.
    fn supports_html(&self) -> bool {
        false
    }

    /// egui exposes no HTML flavour: always `None`.
    fn paste_html_as_tsv(&mut self, _pasted_text: &str) -> Option<String> {
        None
    }
}

/// The platform clipboard through arboard: copies carry both the TSV text and the HTML table
/// flavour, and pastes prefer an HTML table (from Excel, LibreOffice, Google Sheets or a web page)
/// over the plain text.
///
/// Reading the HTML flavour asks the clipboard owner for it, which can take a moment on X11 when
/// another application owns the clipboard; it happens only when the user pastes.
///
/// The HTML flavour is only consulted when it plausibly belongs to the pasted text: never for text
/// this app put itself (its exact TSV is pasted; an HTML round trip is lossy), never above
/// [`MAX_HTML_PASTE_TEXT`] bytes of pasted text, and only if arboard's text flavour equals the
/// pasted text. HTML above [`MAX_HTML_PASTE_HTML`] bytes is ignored.
pub struct ArboardClipboard {
    inner: arboard::Clipboard,
    /// `(hash, length)` of the TSV last passed to `put`.
    last_put: Option<(u64, usize)>,
}

/// Largest pasted plain text (bytes) for which the HTML flavour is read and parsed.
pub const MAX_HTML_PASTE_TEXT: usize = 1 << 20;
/// Largest HTML flavour (bytes) that is parsed.
pub const MAX_HTML_PASTE_HTML: usize = 8 << 20;

/// `s` without trailing `\r\n` / `\n` line ends.
fn trim_line_ends(mut s: &str) -> &str {
    while let Some(t) = s.strip_suffix("\r\n").or_else(|| s.strip_suffix('\n')) {
        s = t;
    }
    s
}

/// Hash and length identifying a copied TSV without keeping it. Ignores trailing line ends and
/// treats `\r\n` as `\n`, like the app's same-clipboard comparison.
fn tsv_fingerprint(text: &str) -> (u64, usize) {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut n = 0usize;
    let mut it = trim_line_ends(text).chars().peekable();
    while let Some(c) = it.next() {
        if c == '\r' && it.peek() == Some(&'\n') {
            continue;
        }
        c.hash(&mut h);
        n += 1;
    }
    (h.finish(), n)
}

/// Whether the clipboard's HTML flavour may be read for a paste of `pasted` (the pasted plain
/// text) when arboard's plain-text flavour is `clip_text` and `last_put` fingerprints the TSV this
/// app copied last. False for the app's own copies (platforms may rewrite line ends, which the
/// fingerprint ignores like the app's own same-clipboard check), for large pastes, and when the
/// text flavour differs from the pasted text (the HTML may belong to another clipboard).
fn html_paste_allowed(last_put: Option<(u64, usize)>, pasted: &str, clip_text: &str) -> bool {
    if pasted.len() > MAX_HTML_PASTE_TEXT {
        return false;
    }
    if last_put == Some(tsv_fingerprint(pasted)) {
        return false;
    }
    trim_line_ends(clip_text) == trim_line_ends(pasted)
}

impl ArboardClipboard {
    /// Connects to the platform clipboard; `None` when there is none (headless session).
    pub fn new() -> Option<Self> {
        arboard::Clipboard::new()
            .ok()
            .map(|inner| ArboardClipboard {
                inner,
                last_put: None,
            })
    }
}

impl SystemClipboard for ArboardClipboard {
    /// Stores `html` with `tsv` as its plain-text alternative, or just `tsv` when `html` is empty.
    /// Falls back to egui's text clipboard if the platform refuses.
    fn put(&mut self, ctx: &egui::Context, tsv: &str, html: &str) {
        self.last_put = Some(tsv_fingerprint(tsv));
        let stored = if html.is_empty() {
            self.inner.set_text(tsv)
        } else {
            self.inner.set_html(html, Some(tsv))
        };
        if stored.is_err() {
            ctx.copy_text(tsv.to_owned());
        }
    }

    fn paste_html_as_tsv(&mut self, pasted_text: &str) -> Option<String> {
        self.paste_html(pasted_text)
            .and_then(|html| html_to_tsv(&html))
    }

    fn paste_html(&mut self, pasted_text: &str) -> Option<String> {
        // Cheap checks first: no clipboard round trip for our own or huge pastes.
        if !html_paste_allowed(self.last_put, pasted_text, pasted_text) {
            return None;
        }
        let clip_text = self.inner.get().text().ok()?;
        if !html_paste_allowed(self.last_put, pasted_text, &clip_text) {
            return None;
        }
        drop(clip_text);
        let html = self.inner.get().html().ok()?;
        (html.len() <= MAX_HTML_PASTE_HTML).then_some(html)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tsv(rows: &[&[&str]]) -> String {
        let mut out = String::new();
        for row in rows {
            for (i, f) in row.iter().enumerate() {
                if i > 0 {
                    out.push('\t');
                }
                push_tsv_field(&mut out, f);
            }
            out.push_str("\r\n");
        }
        out
    }

    #[test]
    fn egui_clipboard_has_no_html_flavour() {
        let c = EguiClipboard;
        assert!(!c.supports_html());
    }

    #[test]
    fn html_shape_and_escaping() {
        let html = tsv_to_html(&tsv(&[&["a&b", "<x>"], &["\"q\"", "l1\nl2"]]));
        assert!(html.contains("<meta charset=\"utf-8\">"));
        assert!(html.contains("<table>"));
        assert!(html.contains("<tr><td>a&amp;b</td><td>&lt;x&gt;</td></tr>"));
        assert!(html.contains("<tr><td>&quot;q&quot;</td><td>l1<br>l2</td></tr>"));
        assert!(html.ends_with("</table></body></html>\r\n"));
    }

    #[test]
    fn round_trip_tricky_cells() {
        let cases: &[&[&[&str]]] = &[
            &[&["a", "b"], &["c", "d"]],
            &[&["tab\there", "quote \"x\"", "multi\nline\ntext"]],
            &[&["<script>", "a & b", "&amp;", "&#9;"]],
            &[&["unicode ü 漢字 🎉", "", "x"]],
            &[&["  lead", "trail  ", "in   between", "a b c"]],
            &[&["", ""], &["", "z"]],
            &[&["=SUM(A1:A2)", "1.5", "'quoted"]],
            &[&["\u{A0}nbsp", "blank\n\nline"]],
            &[&[" ", "   ", "a\n", "a\n\n"]],
            &[&["\n", " x ", "\n a"]],
        ];
        for rows in cases {
            let src = tsv(rows);
            let html = tsv_to_html(&src);
            assert_eq!(html_to_tsv(&html).as_deref(), Some(src.as_str()), "{html}");
        }
    }

    #[test]
    fn closing_block_newline_is_not_content() {
        assert_eq!(
            html_to_tsv("<table><tr><td><p>a</p></td><td><div>b</div>c<br></td></tr></table>")
                .as_deref(),
            Some("a\t\"b\nc\n\"\r\n")
        );
    }

    #[test]
    fn html_paste_decision() {
        let ours = "a \t b\r\n";
        let fp = Some(tsv_fingerprint(ours));
        // Our own copy, even with rewritten line ends: never via HTML.
        assert!(!html_paste_allowed(fp, ours, ours));
        assert!(!html_paste_allowed(fp, "a \t b\n", "a \t b\n"));
        let multi = "a\r\nb\r\n";
        assert!(!html_paste_allowed(
            Some(tsv_fingerprint(multi)),
            "a\nb",
            "a\nb"
        ));
        // Foreign copy whose text flavour matches (line-end differences ignored).
        assert!(html_paste_allowed(fp, "x\ty\r\n", "x\ty\n"));
        assert!(html_paste_allowed(None, "x", "x"));
        // HTML from a different clipboard (text flavour differs).
        assert!(!html_paste_allowed(None, "x", "y"));
        // Large pastes skip HTML.
        let big = "x".repeat(MAX_HTML_PASTE_TEXT + 1);
        assert!(!html_paste_allowed(None, &big, &big));
        let ok = "x".repeat(MAX_HTML_PASTE_TEXT);
        assert!(html_paste_allowed(None, &ok, &ok));
    }

    #[test]
    fn no_table() {
        assert_eq!(html_to_tsv("<html><body><p>hi</p></body></html>"), None);
        assert_eq!(html_to_tsv(""), None);
        assert_eq!(html_to_tsv("<tables>x</tables>"), None);
        assert_eq!(html_to_tsv("<table></table>").as_deref(), Some(""));
    }

    #[test]
    fn excel_windows_fragment() {
        let html = "Version:0.9\r\nStartHTML:0000000105\r\nEndHTML:0000001234\r\n\
<html xmlns:v=\"urn:schemas-microsoft-com:vml\"\r\nxmlns:o=\"urn:schemas-microsoft-com:office:office\"\r\n\
xmlns:x=\"urn:schemas-microsoft-com:office:excel\">\r\n<head>\r\n\
<meta http-equiv=Content-Type content=\"text/html; charset=utf-8\">\r\n\
<style>\r\n<!--table\r\n\t{mso-displayed-decimal-separator:\"\\.\";}\r\n\
.xl65\r\n\t{mso-number-format:\"\\@\";}\r\n<td>NOT A CELL</td>\r\n-->\r\n</style>\r\n</head>\r\n\
<body link=\"#0563C1\" vlink=\"#954F72\">\r\n\r\n\
<TABLE border=0 cellpadding=0 cellspacing=0 width=192 style='border-collapse:\r\n collapse;width:144pt'>\r\n\
<!--StartFragment-->\r\n <col width=64 span=3 style='width:48pt'>\r\n\
 <tr height=20 style='height:15.0pt'>\r\n\
  <td height=20 width=64 style='height:15.0pt;width:48pt'>Name</td>\r\n\
  <td class=xl65 width=64 style='width:48pt'>Code&nbsp; X</td>\r\n\
  <td align=right width=64 style='width:48pt' x:num>1.5</td>\r\n </tr>\r\n\
 <tr height=40 style='height:30.0pt'>\r\n\
  <td height=40 class=xl66 width=64 style='height:30.0pt;width:48pt'>line1<br\r\n  style='mso-data-placement:same-cell;' />line2</td>\r\n\
  <td colspan=2 style='mso-ignore:colspan'>Fish &amp; Chips &lt;3 &#233;&#xE9;</td>\r\n </tr>\r\n\
 <tr height=20 style='height:15.0pt'>\r\n  <td height=20 style='height:15.0pt'></td>\r\n  <td>&nbsp;</td>\r\n  <td>z</td>\r\n </tr>\r\n\
<!--EndFragment-->\r\n</TABLE>\r\n\r\n</body>\r\n\r\n</html>\r\n";
        let want = tsv(&[
            &["Name", "Code  X", "1.5"],
            &["line1\nline2", "Fish & Chips <3 éé", ""],
            &["", " ", "z"],
        ]);
        assert_eq!(html_to_tsv(html).as_deref(), Some(want.as_str()));
    }

    #[test]
    fn google_sheets_fragment() {
        let html = "<meta charset='utf-8'><google-sheets-html-origin><style type=\"text/css\"><!--td {border: 1px solid #cccccc;}br {mso-data-placement:same-cell;}--></style>\
<table xmlns=\"http://www.w3.org/1999/xhtml\" cellspacing=\"0\" cellpadding=\"0\" dir=\"ltr\" border=\"1\" style=\"table-layout:fixed;font-size:10pt;font-family:Arial;width:0px;border-collapse:collapse;border:none\" data-sheets-root=\"1\">\
<colgroup><col width=\"100\"/><col width=\"100\"/></colgroup><tbody>\
<tr style=\"height:21px;\"><td style=\"overflow:hidden;padding:2px 3px 2px 3px;vertical-align:bottom;\" data-sheets-value=\"{&quot;1&quot;:2,&quot;2&quot;:&quot;a&quot;}\">a</td>\
<td style=\"overflow:hidden;\" data-sheets-value=\"{&quot;1&quot;:3,&quot;3&quot;:42}\">42</td></tr>\
<tr style=\"height:21px;\"><td rowspan=\"2\" style=\"\">tall<br/>cell</td><td>b</td></tr>\
<tr style=\"height:21px;\"><td>c</td></tr></tbody></table></google-sheets-html-origin>";
        let want = tsv(&[&["a", "42"], &["tall\ncell", "b"], &["", "c"]]);
        assert_eq!(html_to_tsv(html).as_deref(), Some(want.as_str()));
    }

    #[test]
    fn libreoffice_fragment() {
        let html = "<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 4.0 Transitional//EN\">\n<HTML>\n<HEAD>\n\
\t<META HTTP-EQUIV=\"CONTENT-TYPE\" CONTENT=\"text/html; charset=utf-8\"/>\n\t<TITLE></TITLE>\n\
\t<STYLE TYPE=\"text/css\">\n\t\t<!-- \n\t\tbody,div,table,thead,tbody,tfoot,tr,th,td,p { font-family:\"Liberation Sans\"; font-size:x-small }\n\t\t -->\n\t</STYLE>\n</HEAD>\n<BODY TEXT=\"#000000\">\n\
<TABLE FRAME=VOID CELLSPACING=0 COLS=2 RULES=NONE BORDER=0>\n\t<COLGROUP><COL WIDTH=86><COL WIDTH=86></COLGROUP>\n\t<TBODY>\n\
\t\t<TR>\n\t\t\t<TD WIDTH=86 HEIGHT=17 ALIGN=LEFT><FONT FACE=\"DejaVu Sans\">x  y</FONT></TD>\n\
\t\t\t<TD WIDTH=86 ALIGN=RIGHT SDVAL=\"3\" SDNUM=\"1033;\">3</TD>\n\t\t</TR>\n\
\t\t<TR>\n\t\t\t<TD COLSPAN=2 HEIGHT=17 ALIGN=LEFT>wide <B>bold</B> text</TD>\n\t\t\t</TR>\n\
\t\t<TR>\n\t\t\t<TH>h</TH>\n\t\t\t<TD><P>para1</P><P>para2</P></TD>\n\t\t</TR>\n\
\t</TBODY>\n</TABLE>\n<!-- ************************************************************************** -->\n</BODY>\n\n</HTML>\n";
        let want = tsv(&[
            &["x y", "3"],
            &["wide bold text", ""],
            &["h", "para1\npara2"],
        ]);
        assert_eq!(html_to_tsv(html).as_deref(), Some(want.as_str()));
    }

    #[test]
    fn spans_and_odd_markup() {
        // rowspan + colspan block, implicit row, unclosed cells, nested table, stray `<`.
        let html = "<table><td rowspan=2 colspan=2>A</td><td>B<tr><td>C<tr><td>D<td>E<td>F\
<tr><td>x < y <i>&unknown; &#0; &#xZZ;</i></td><td><table><tr><td>in</td><td>ner</td></tr></table></td></table>\
<table><tr><td>second table ignored</td></tr></table>";
        let want = tsv(&[
            &["A", "", "B"],
            &["", "", "C"],
            &["D", "E", "F"],
            &["x < y &unknown; \u{FFFD} &#xZZ;", "in ner", ""],
        ]);
        assert_eq!(html_to_tsv(html).as_deref(), Some(want.as_str()));
    }

    #[test]
    fn attribute_quoting_and_huge_spans() {
        let html = "<table><tr><td colspan='2' title=\"a>b\" data-x=y>q</td><td COLSPAN = \"99999999999\">r</td></tr></table>";
        let out = html_to_tsv(html).expect("table");
        let rows = parse_tsv(&out);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].len(), 2 + MAX_SPAN);
        assert_eq!(rows[0][0], "q");
        assert_eq!(rows[0][2], "r");
    }

    #[test]
    fn many_raw_text_elements_are_linear() {
        // Used to lowercase the whole remaining input per `<script>`: quadratic.
        let mut html = String::from("<table><tr><td>a</td></tr></table>");
        for _ in 0..100_000 {
            html.push_str("<script></script><STYLE>x</Style >");
        }
        let unclosed = format!("<table><tr><td>a<script>{}", "<td>x</td>".repeat(100_000));
        let start = std::time::Instant::now();
        assert_eq!(html_to_tsv(&html).as_deref(), Some("a\r\n"));
        assert_eq!(html_to_tsv(&unclosed).as_deref(), Some("a\r\n"));
        let t = start.elapsed();
        assert!(t < std::time::Duration::from_secs(1), "{t:?}");
    }

    #[test]
    fn raw_text_close_tag_is_case_insensitive_and_non_ascii_safe() {
        let html = "<table><tr><td>a<ScRiPt>é</td>ü</sCrIpT\n>b</td></tr></table>";
        assert_eq!(html_to_tsv(html).as_deref(), Some("ab\r\n"));
        assert_eq!(
            html_to_tsv("<table><tr><td>x<style>ü</st").as_deref(),
            Some("x\r\n")
        );
    }

    #[test]
    fn hostile_spans_are_bounded() {
        let start = std::time::Instant::now();
        // One row of 1000 colspan=1000 cells (1M columns before the fix) + 2000 short rows.
        let mut html = String::from("<table><tr>");
        html.push_str(&"<td colspan=1000>w</td>".repeat(1000));
        html.push_str(&"<tr><td>x".repeat(2000));
        let out = html_to_tsv(&html).expect("table");
        let first = out.split("\r\n").next().expect("row");
        assert_eq!(first.split('\t').count(), MAX_COLS);
        assert_eq!(out.matches("\r\n").count(), 2001.min(MAX_CELLS / MAX_COLS));
        assert!(out.len() <= MAX_CELLS + 2 * (MAX_CELLS / MAX_COLS) + 17 * 1000);

        // Very many tiny rows after a full-width row: truncated to the cell budget.
        let mut html = String::from("<table><tr><td colspan=1000>a</td>");
        html.push_str(&"<td colspan=1000></td>".repeat(20));
        html.push_str(&"<tr>".repeat(1_000_000));
        let out = html_to_tsv(&html).expect("table");
        assert_eq!(out.matches("\r\n").count(), MAX_CELLS / MAX_COLS);
        assert!(out.len() <= MAX_CELLS + 2 * (MAX_CELLS / MAX_COLS));

        // Rowspans: a full-width row spanning down, many empty rows.
        let mut html = String::from("<table><tr>");
        html.push_str(&"<td rowspan=1000 colspan=1000>r</td>".repeat(17));
        html.push_str(&"<tr><td>z".repeat(5000));
        let out = html_to_tsv(&html).expect("table");
        let rows = out.matches("\r\n").count();
        assert_eq!(rows, MAX_CELLS / MAX_COLS);
        // While the rowspan covers every column, `z` cells fall past the last column.
        let lines: Vec<&str> = out.split("\r\n").collect();
        assert!(lines[..1000].iter().all(|l| !l.contains('z')));
        assert!(lines[1000].starts_with("z\t"));

        // Many rows but narrow: the row cap applies.
        let html = format!("<table>{}", "<tr><td>1".repeat(MAX_ROWS + 10));
        let out = html_to_tsv(&html).expect("table");
        assert_eq!(out.matches("\r\n").count(), MAX_ROWS);

        // Generous: the real caps are exercised (about 3 s in debug); the bound only catches
        // super-linear behaviour, not a slow or loaded CI machine.
        let t = start.elapsed();
        assert!(t < std::time::Duration::from_secs(60), "{t:?}");
    }

    #[test]
    fn script_and_comments_inside_cells() {
        let html = "<table><tr><td>a<!-- <td>no</td> -->b<script>document.write('<td>')</script>c</td></tr></table>";
        assert_eq!(html_to_tsv(html).as_deref(), Some("abc\r\n"));
    }

    #[test]
    fn egui_clipboard() {
        let ctx = egui::Context::default();
        let mut cb = EguiClipboard;
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            cb.put(ctx, "a\tb\r\n", "<table></table>");
        });
        assert!(out
            .platform_output
            .commands
            .iter()
            .any(|c| matches!(c, egui::OutputCommand::CopyText(t) if t == "a\tb\r\n")));
        assert_eq!(cb.paste_html_as_tsv("x"), None);
    }
}
