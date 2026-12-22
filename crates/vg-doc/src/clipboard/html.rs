//! Clipboard HTML (CF_HTML / text/html): a tolerant tokenizer, the table extractor for Excel,
//! Google Sheets, LibreOffice and plain HTML tables, and the writer.
//!
//! Reading:
//! - Excel: `<style>` classes and inline `mso-number-format` (CSS escapes, named formats such
//!   as `Percent`), `x:num` / `x:str` / `x:bool` / `x:err` typed values, `&nbsp;`, `<br>` line
//!   breaks, `mso-spacerun` spans, nested `<font>` / `<span>`.
//! - Google Sheets: `data-sheets-value` JSON (`{"1":type,"2":text,"3":number,"4":bool}`),
//!   `data-sheets-formula` (relative R1C1), `data-sheets-numberformat` (`{"2":pattern}`).
//! - LibreOffice: `sdval` (number) and `sdnum` (`"lang;lang;format"`).
//! - Any table: `colspan` / `rowspan` (spanned cells are blank), only the first top-level
//!   table, malformed markup never panics.
use vg_core::{ErrorKind, Value};

/// Largest number of cells read from one HTML table.
pub const MAX_HTML_CELLS: usize = 1_000_000;
const MAX_SPAN: usize = 1000;
const MAX_COLS: usize = 16_384;

// ------------------------------------------------------------------ tokenizer

#[derive(Debug, Clone, PartialEq)]
pub enum Tok<'a> {
    /// Lower-cased tag name and attributes (lower-cased names, entity-decoded values).
    Start {
        name: String,
        attrs: Vec<(String, String)>,
    },
    End {
        name: String,
    },
    /// Raw (not entity-decoded) text, or the raw content of `<style>` / `<script>`.
    Text(&'a str),
}

fn find_ci(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from > hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
        .map(|p| p + from)
}

fn name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b':' || b == b'-' || b == b'_'
}

/// Splits HTML into tags and text. Comments, doctypes and processing instructions are dropped.
pub fn tokenize<'a>(s: &'a str) -> Vec<Tok<'a>> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut text_start = 0;
    let flush = |out: &mut Vec<Tok<'a>>, a: usize, z: usize| {
        if z > a {
            out.push(Tok::Text(&s[a..z]));
        }
    };
    while i < b.len() {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        let next = b.get(i + 1).copied().unwrap_or(0);
        if b[i..].starts_with(b"<!--") {
            flush(&mut out, text_start, i);
            i = match find_ci(b, i + 4, b"-->") {
                Some(p) => p + 3,
                None => b.len(),
            };
            text_start = i;
        } else if next == b'!' || next == b'?' {
            flush(&mut out, text_start, i);
            i = b[i..]
                .iter()
                .position(|&c| c == b'>')
                .map_or(b.len(), |p| i + p + 1);
            text_start = i;
        } else if next == b'/' && b.get(i + 2).is_some_and(|c| c.is_ascii_alphabetic()) {
            flush(&mut out, text_start, i);
            let mut j = i + 2;
            while j < b.len() && name_char(b[j]) {
                j += 1;
            }
            let name = s[i + 2..j].to_ascii_lowercase();
            i = b[j..]
                .iter()
                .position(|&c| c == b'>')
                .map_or(b.len(), |p| j + p + 1);
            out.push(Tok::End { name });
            text_start = i;
        } else if next.is_ascii_alphabetic() {
            flush(&mut out, text_start, i);
            let mut j = i + 1;
            while j < b.len() && name_char(b[j]) {
                j += 1;
            }
            let name = s[i + 1..j].to_ascii_lowercase();
            let (attrs, end) = attributes(s, j);
            i = end;
            let raw = matches!(name.as_str(), "style" | "script" | "title" | "textarea");
            out.push(Tok::Start {
                name: name.clone(),
                attrs,
            });
            if raw {
                let close = format!("</{name}");
                let stop = find_ci(b, i, close.as_bytes()).unwrap_or(b.len());
                flush(&mut out, i, stop);
                i = stop;
            }
            text_start = i;
        } else {
            i += 1;
        }
    }
    flush(&mut out, text_start, b.len());
    out
}

/// Parses attributes from `i` (just after the tag name) to the closing `>`.
fn attributes(s: &str, mut i: usize) -> (Vec<(String, String)>, usize) {
    let b = s.as_bytes();
    let mut attrs = Vec::new();
    loop {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        if i >= b.len() {
            return (attrs, i);
        }
        if b[i] == b'>' {
            return (attrs, i + 1);
        }
        let n0 = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        if i == n0 {
            // A stray '=' or similar: skip it.
            i += 1;
            continue;
        }
        let name = s[n0..i].to_ascii_lowercase();
        let mut j = i;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let mut value = String::new();
        if b.get(j) == Some(&b'=') {
            j += 1;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            match b.get(j) {
                Some(&q) if q == b'"' || q == b'\'' => {
                    let v0 = j + 1;
                    let v1 = b[v0..]
                        .iter()
                        .position(|&c| c == q)
                        .map_or(b.len(), |p| v0 + p);
                    value = decode_entities(&s[v0..v1]);
                    j = (v1 + 1).min(b.len());
                }
                _ => {
                    let v0 = j;
                    while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'>' {
                        j += 1;
                    }
                    value = decode_entities(&s[v0..j]);
                }
            }
            i = j;
        }
        attrs.push((name, value));
    }
}

fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "copy" => '©',
        "reg" => '®',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        "sect" => '§',
        "deg" => '°',
        "plusmn" => '±',
        "times" => '×',
        "divide" => '÷',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "laquo" => '«',
        "raquo" => '»',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "bull" => '•',
        "middot" => '·',
        "shy" => '\u{ad}',
        _ => return None,
    })
}

/// Decodes character references (`&amp;`, `&#160;`, `&#xA0;`, common named entities).
/// Unknown or unterminated references are kept literally.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let semi = rest[1..]
            .char_indices()
            .take(32)
            .find(|(_, c)| *c == ';' || *c == '&' || c.is_whitespace() || *c == '<')
            .filter(|(_, c)| *c == ';')
            .map(|(k, _)| k + 1);
        let decoded = semi.and_then(|e| {
            let body = &rest[1..e];
            let ch = if let Some(num) = body.strip_prefix('#') {
                let n = match num.strip_prefix(['x', 'X']) {
                    Some(h) => u32::from_str_radix(h, 16).ok(),
                    None => num.parse::<u32>().ok(),
                }?;
                Some(
                    char::from_u32(n)
                        .filter(|&c| c != '\0')
                        .unwrap_or('\u{fffd}'),
                )
            } else {
                named_entity(body)
            }?;
            Some((ch, e + 1))
        });
        match decoded {
            Some((ch, len)) => {
                out.push(ch);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

// ------------------------------------------------------------------ CSS

/// CSS unescape: `\` + 1-6 hex digits (one following whitespace consumed) or `\` + any char.
fn css_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 {
            match it.peek() {
                Some(h) if h.is_ascii_hexdigit() => {
                    hex.push(*h);
                    it.next();
                }
                _ => break,
            }
        }
        if hex.is_empty() {
            if let Some(n) = it.next() {
                out.push(n);
            }
            continue;
        }
        if matches!(it.peek(), Some(' ' | '\t' | '\n' | '\r' | '\x0c')) {
            it.next();
        }
        let n = u32::from_str_radix(&hex, 16).unwrap_or(0xfffd);
        out.push(
            char::from_u32(n)
                .filter(|&c| c != '\0')
                .unwrap_or('\u{fffd}'),
        );
    }
    out
}

/// CSS-escapes a number-format code for a double-quoted CSS string (Excel style: `0\.00`,
/// quotes as `\0022`).
pub fn css_escape(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    let mut out = String::new();
    for (k, &c) in chars.iter().enumerate() {
        if c.is_ascii_alphanumeric() || (!c.is_ascii() && !c.is_control()) || c == ' ' {
            out.push(c);
        } else if c.is_ascii_punctuation() && c != '"' && c != '\\' {
            out.push('\\');
            out.push(c);
        } else {
            out.push_str(&format!("\\{:04X}", c as u32));
            if chars
                .get(k + 1)
                .is_some_and(|n| n.is_ascii_hexdigit() || n.is_ascii_whitespace())
            {
                out.push(' ');
            }
        }
    }
    out
}

/// Splits `a:b; c:"d;e"` into (lower-cased property, raw value) pairs.
fn declarations(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut esc = false;
    let mut push = |cur: &mut String| {
        if let Some((p, v)) = cur.split_once(':') {
            out.push((p.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
        cur.clear();
    };
    for c in s.chars() {
        if esc {
            cur.push(c);
            esc = false;
            continue;
        }
        match (c, quote) {
            ('\\', _) => {
                cur.push(c);
                esc = true;
            }
            ('"' | '\'', None) => {
                quote = Some(c);
                cur.push(c);
            }
            (q, Some(open)) if q == open => {
                quote = None;
                cur.push(c);
            }
            (';', None) => push(&mut cur),
            _ => cur.push(c),
        }
    }
    push(&mut cur);
    out
}

/// Value of a CSS declaration with quotes removed and escapes resolved.
fn css_value(v: &str) -> String {
    let v = v.trim();
    let v = v.strip_suffix("!important").map(str::trim_end).unwrap_or(v);
    let mut chars = v.chars();
    match chars.next() {
        Some(q @ ('"' | '\'')) => {
            // Up to the matching unescaped quote.
            let mut body = String::new();
            let mut esc = false;
            for c in chars {
                if esc {
                    body.push('\\');
                    body.push(c);
                    esc = false;
                } else if c == '\\' {
                    esc = true;
                } else if c == q {
                    break;
                } else {
                    body.push(c);
                }
            }
            css_unescape(&body)
        }
        _ => css_unescape(v),
    }
}

/// Excel's named `mso-number-format` values (Office HTML). `None` = General.
/// unverified: the exact codes behind the names are from the Office HTML/XML reference, not
/// checked against a running Excel.
fn named_format(v: &str) -> Option<Option<&'static str>> {
    Some(Some(match v.to_ascii_lowercase().as_str() {
        "general" => return Some(None),
        "fixed" => "0.00",
        "standard" => "#,##0.00",
        "percent" => "0.00%",
        "scientific" => "0.00E+00",
        "short date" => "m/d/yyyy",
        "medium date" => "d-mmm-yy",
        "long date" => "dddd, mmmm d, yyyy",
        "short time" => "h:mm",
        "medium time" => "h:mm AM/PM",
        "long time" => "h:mm:ss AM/PM",
        _ => return None,
    }))
}

/// Number-format code of an `mso-number-format` declaration value (`None` = General).
fn mso_format(raw: &str) -> Option<String> {
    let v = css_value(raw);
    match named_format(&v) {
        Some(named) => named.map(str::to_string),
        None if v.trim().is_empty() => None,
        None => Some(v),
    }
}

/// Class name -> (rule order, resolved mso-number-format; None = General). Later rules
/// overwrite earlier ones for the same class.
#[derive(Default)]
struct Classes {
    map: rustc_hash::FxHashMap<String, (usize, Option<String>)>,
    rules: usize,
}

/// Collects the `mso-number-format` of class rules from a style sheet.
fn parse_css(css: &str, classes: &mut Classes) {
    // Drop comments and the HTML comment wrappers Excel puts around its rules.
    let mut clean = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(p) = rest.find("/*") {
        clean.push_str(&rest[..p]);
        rest = match rest[p + 2..].find("*/") {
            Some(e) => &rest[p + 2 + e + 2..],
            None => "",
        };
    }
    clean.push_str(rest);
    let clean = clean.replace("<!--", " ").replace("-->", " ");
    for rule in clean.split('}') {
        let Some((sel, body)) = rule.split_once('{') else {
            continue;
        };
        let Some((_, v)) = declarations(body)
            .into_iter()
            .rev()
            .find(|(p, _)| p == "mso-number-format")
        else {
            continue;
        };
        let fmt = mso_format(&v);
        for s in sel.split(',') {
            let s = s.trim();
            if let Some(p) = s.rfind('.') {
                let class = s[p + 1..].trim();
                if !class.is_empty() {
                    classes.rules += 1;
                    let order = classes.rules;
                    classes.map.insert(class.to_string(), (order, fmt.clone()));
                }
            }
        }
    }
}

// ------------------------------------------------------------------ JSON (data-sheets-*)

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    /// Member of an object.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn num(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            Json::Str(s) => s.trim().parse().ok(),
            Json::Bool(b) => Some(*b as u8 as f64),
            _ => None,
        }
    }
}

/// Parses a JSON document (depth-limited, tolerant of trailing garbage-free input only).
pub fn parse_json(s: &str) -> Option<Json> {
    let mut p = JsonParser {
        b: s.as_bytes(),
        s,
        i: 0,
    };
    let v = p.value(0)?;
    p.ws();
    (p.i == p.b.len()).then_some(v)
}

struct JsonParser<'a> {
    b: &'a [u8],
    s: &'a str,
    i: usize,
}

impl JsonParser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn value(&mut self, depth: u32) -> Option<Json> {
        if depth > 32 {
            return None;
        }
        self.ws();
        match *self.b.get(self.i)? {
            b'{' => {
                self.i += 1;
                let mut m = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Some(Json::Obj(m));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    self.ws();
                    if self.b.get(self.i) != Some(&b':') {
                        return None;
                    }
                    self.i += 1;
                    let v = self.value(depth + 1)?;
                    m.push((k, v));
                    self.ws();
                    match self.b.get(self.i)? {
                        b',' => self.i += 1,
                        b'}' => {
                            self.i += 1;
                            return Some(Json::Obj(m));
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut a = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Some(Json::Arr(a));
                }
                loop {
                    a.push(self.value(depth + 1)?);
                    self.ws();
                    match self.b.get(self.i)? {
                        b',' => self.i += 1,
                        b']' => {
                            self.i += 1;
                            return Some(Json::Arr(a));
                        }
                        _ => return None,
                    }
                }
            }
            b'"' => self.string().map(Json::Str),
            b't' if self.s[self.i..].starts_with("true") => {
                self.i += 4;
                Some(Json::Bool(true))
            }
            b'f' if self.s[self.i..].starts_with("false") => {
                self.i += 5;
                Some(Json::Bool(false))
            }
            b'n' if self.s[self.i..].starts_with("null") => {
                self.i += 4;
                Some(Json::Null)
            }
            _ => {
                let start = self.i;
                while self.i < self.b.len()
                    && matches!(
                        self.b[self.i],
                        b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
                    )
                {
                    self.i += 1;
                }
                self.s[start..self.i]
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .map(Json::Num)
            }
        }
    }
    fn hex4(&mut self) -> Option<u32> {
        let h = self.s.get(self.i..self.i + 4)?;
        let n = u32::from_str_radix(h, 16).ok()?;
        self.i += 4;
        Some(n)
    }
    fn string(&mut self) -> Option<String> {
        if self.b.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let start = self.i;
            while self.i < self.b.len() && self.b[self.i] != b'"' && self.b[self.i] != b'\\' {
                self.i += 1;
            }
            out.push_str(self.s.get(start..self.i)?);
            match *self.b.get(self.i)? {
                b'"' => {
                    self.i += 1;
                    return Some(out);
                }
                _ => {
                    self.i += 1;
                    let e = *self.b.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let c = if (0xD800..0xDC00).contains(&hi)
                                && self.s.get(self.i..self.i + 2) == Some("\\u")
                            {
                                self.i += 2;
                                let lo = self.hex4()?;
                                char::from_u32(
                                    0x10000
                                        + ((hi - 0xD800) << 10)
                                        + (lo.wrapping_sub(0xDC00) & 0x3FF),
                                )
                            } else {
                                char::from_u32(hi)
                            };
                            out.push(c.unwrap_or('\u{fffd}'));
                        }
                        other => out.push(other as char),
                    }
                }
            }
        }
    }
}

/// JSON string literal (with escapes) for `s`.
pub fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Shortest round-trip text of a number (plain digits; exponent form for very long ones).
pub fn num_text(n: f64) -> String {
    let plain = format!("{n}");
    if plain.len() > 24 {
        format!("{n:e}")
    } else {
        plain
    }
}

// ------------------------------------------------------------------ table extraction

/// One cell read from an HTML table.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HtmlCell {
    /// Visible text (whitespace collapsed, `<br>` = '\n', `&nbsp;` = space).
    pub text: String,
    /// Typed value when the markup carries one (x:num, data-sheets-value, sdval, ...).
    pub value: Option<Value>,
    /// Number-format code (None = General / unknown).
    pub fmt: Option<String>,
    /// Relative R1C1 formula with its leading '=' (Google Sheets `data-sheets-formula`).
    pub formula: Option<String>,
}

/// Rows of the first table (rectangular: short rows padded with blank cells).
pub type HtmlTable = Vec<Vec<HtmlCell>>;

struct OpenCell {
    attrs: Vec<(String, String)>,
    raw: String,
    text: String,
    pending_space: bool,
    spacerun: Vec<bool>,
}

impl OpenCell {
    /// Appends raw text, collapsing HTML whitespace (unless inside an mso-spacerun span), then
    /// decoding entities.
    fn push_text(&mut self, raw: &str) {
        let keep = self.spacerun.iter().any(|&s| s);
        self.raw.clear();
        for c in raw.chars() {
            if matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c') && !keep {
                self.pending_space = true;
                continue;
            }
            let last = self.raw.chars().last().or_else(|| self.text.chars().last());
            if self.pending_space && last.is_some_and(|l| l != '\n') {
                self.raw.push(' ');
            }
            self.pending_space = false;
            self.raw.push(c);
        }
        let decoded = decode_entities(&self.raw);
        self.text
            .extend(decoded.chars().map(|c| if c == '\u{a0}' { ' ' } else { c }));
    }
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn style_format(attrs: &[(String, String)]) -> Option<Option<String>> {
    let style = attr(attrs, "style")?;
    declarations(style)
        .into_iter()
        .rev()
        .find(|(p, _)| p == "mso-number-format")
        .map(|(_, v)| mso_format(&v))
}

fn class_format(attrs: &[(String, String)], classes: &Classes) -> Option<Option<String>> {
    let class = attr(attrs, "class")?;
    // Class names are case-sensitive; among several classes the rule written last wins.
    class
        .split_ascii_whitespace()
        .filter_map(|name| classes.map.get(name))
        .max_by_key(|(order, _)| *order)
        .map(|(_, f)| f.clone())
}

fn typed_value(attrs: &[(String, String)], text: &str) -> Option<Value> {
    if let Some(j) = attr(attrs, "data-sheets-value").and_then(parse_json) {
        let t = j.get("1").and_then(Json::num).unwrap_or(0.0) as i64;
        let v = match t {
            2 => match j.get("2") {
                Some(Json::Str(s)) => Some(Value::Text(s.as_str().into())),
                _ => None,
            },
            3 => j.get("3").and_then(Json::num).map(Value::Number),
            4 => j
                .get("4")
                .and_then(Json::num)
                .map(|n| Value::Bool(n != 0.0)),
            _ => None,
        };
        if v.is_some() {
            return v;
        }
    }
    if let Some(n) = attr(attrs, "x:num") {
        if let Ok(x) = n.trim().parse::<f64>() {
            if x.is_finite() {
                return Some(Value::Number(x));
            }
        }
    }
    if let Some(b) = attr(attrs, "x:bool") {
        let b = if b.is_empty() { text } else { b };
        if b.eq_ignore_ascii_case("true") || b == "1" {
            return Some(Value::Bool(true));
        }
        if b.eq_ignore_ascii_case("false") || b == "0" {
            return Some(Value::Bool(false));
        }
    }
    if let Some(e) = attr(attrs, "x:err") {
        let e = if e.is_empty() { text } else { e };
        if let Some(k) = ErrorKind::parse(e.trim()) {
            return Some(Value::Error(k));
        }
    }
    if let Some(s) = attr(attrs, "x:str") {
        let s = if s.is_empty() { text } else { s };
        return Some(Value::Text(s.into()));
    }
    if let Some(n) = attr(attrs, "sdval") {
        if let Ok(x) = n.trim().parse::<f64>() {
            if x.is_finite() {
                return Some(Value::Number(x));
            }
        }
    }
    None
}

fn finish_cell(cell: OpenCell, row_fmt: &Option<Option<String>>, classes: &Classes) -> HtmlCell {
    let a = &cell.attrs;
    let text = cell.text.clone();
    let fmt: Option<String> = style_format(a)
        .or_else(|| class_format(a, classes))
        .or_else(|| {
            attr(a, "data-sheets-numberformat")
                .and_then(parse_json)
                .and_then(|j| match j.get("2") {
                    Some(Json::Str(s)) if !s.is_empty() => Some(Some(s.clone())),
                    _ => None,
                })
        })
        .or_else(|| {
            attr(a, "sdnum")
                .and_then(|s| s.splitn(3, ';').nth(2))
                .filter(|f| !f.is_empty())
                // LibreOffice calls General "Standard".
                .map(|f| match f {
                    "General" | "Standard" => None,
                    f => Some(f.to_string()),
                })
        })
        .or_else(|| row_fmt.clone())
        .flatten();
    let mut value = typed_value(a, &text);
    if value.is_none() && fmt.as_deref() == Some("@") {
        // Text-formatted cells are text (Excel writes mso-number-format:"\@").
        value = Some(if text.is_empty() {
            Value::Empty
        } else {
            Value::Text(text.as_str().into())
        });
    }
    let formula = attr(a, "data-sheets-formula")
        .map(str::trim)
        .filter(|f| f.len() > 1 && f.starts_with('='))
        .map(str::to_string);
    HtmlCell {
        text,
        value,
        fmt,
        formula,
    }
}

fn span(attrs: &[(String, String)], name: &str) -> usize {
    attr(attrs, name)
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, MAX_SPAN)
}

struct Builder {
    rows: Vec<Vec<Option<HtmlCell>>>,
    /// Per column: rows still covered by a rowspan from above (including the current row).
    carry: Vec<usize>,
    /// Columns whose `carry` is non-zero (so a new row only touches those).
    active: Vec<usize>,
    cursor: usize,
    cells: usize,
    full: bool,
}

impl Builder {
    fn new_row(&mut self) {
        if self.full {
            return;
        }
        if self.rows.len() >= MAX_HTML_CELLS {
            self.full = true;
            return;
        }
        let carry = &mut self.carry;
        self.active.retain(|&c| {
            carry[c] = carry[c].saturating_sub(1);
            carry[c] > 0
        });
        self.rows.push(Vec::new());
        self.cursor = 0;
    }
    fn place(&mut self, cell: HtmlCell, colspan: usize, rowspan: usize) {
        if self.full {
            return;
        }
        if self.rows.is_empty() {
            self.new_row();
        }
        let mut col = self.cursor;
        while self.carry.get(col).is_some_and(|&c| c > 0) {
            col += 1;
        }
        if col >= MAX_COLS {
            return;
        }
        let colspan = colspan.min(MAX_COLS - col);
        let Some(row) = self.rows.last_mut() else {
            return;
        };
        if row.len() < col + colspan {
            row.resize(col + colspan, None);
        }
        row[col] = Some(cell);
        if self.carry.len() < col + colspan {
            self.carry.resize(col + colspan, 0);
        }
        for c in col..col + colspan {
            if self.carry[c] == 0 {
                self.active.push(c);
            }
            self.carry[c] = rowspan;
        }
        self.cursor = col + colspan;
        self.cells += colspan * rowspan;
        if self.cells > MAX_HTML_CELLS {
            self.full = true;
        }
    }
}

/// Extracts the first table. None when there is no table or it has no cells.
pub fn parse_table(html: &str) -> Option<HtmlTable> {
    let toks = tokenize(html);
    let mut classes = Classes::default();
    let mut depth = 0usize;
    let mut done = false;
    let mut b = Builder {
        rows: Vec::new(),
        carry: Vec::new(),
        active: Vec::new(),
        cursor: 0,
        cells: 0,
        full: false,
    };
    let mut cell: Option<OpenCell> = None;
    let mut row_fmt: Option<Option<String>> = None;
    let mut in_style = false;
    for tok in &toks {
        match tok {
            Tok::Start { name, attrs } => match name.as_str() {
                "style" => in_style = true,
                "table" => {
                    if done {
                        continue;
                    }
                    depth += 1;
                }
                _ if depth != 1 || done => {
                    if let (Some(c), true) = (cell.as_mut(), depth > 1) {
                        if name == "br" {
                            c.text.push('\n');
                            c.pending_space = false;
                        }
                    }
                }
                "tr" => {
                    if let Some(c) = cell.take() {
                        let (cs, rs) = (span(&c.attrs, "colspan"), span(&c.attrs, "rowspan"));
                        b.place(finish_cell(c, &row_fmt, &classes), cs, rs);
                    }
                    b.new_row();
                    row_fmt = style_format(attrs).or_else(|| class_format(attrs, &classes));
                }
                "td" | "th" => {
                    if let Some(c) = cell.take() {
                        let (cs, rs) = (span(&c.attrs, "colspan"), span(&c.attrs, "rowspan"));
                        b.place(finish_cell(c, &row_fmt, &classes), cs, rs);
                    }
                    cell = Some(OpenCell {
                        attrs: attrs.clone(),
                        raw: String::new(),
                        text: String::new(),
                        pending_space: false,
                        spacerun: Vec::new(),
                    });
                }
                "br" => {
                    if let Some(c) = cell.as_mut() {
                        c.text.push('\n');
                        c.pending_space = false;
                    }
                }
                "span" => {
                    if let Some(c) = cell.as_mut() {
                        let run = attr(attrs, "style").is_some_and(|s| {
                            declarations(s).iter().any(|(p, v)| {
                                p == "mso-spacerun" && v.trim().eq_ignore_ascii_case("yes")
                            })
                        });
                        c.spacerun.push(run);
                    }
                }
                _ => {}
            },
            Tok::End { name } => match name.as_str() {
                "style" => in_style = false,
                "table" => {
                    if done || depth == 0 {
                        continue;
                    }
                    depth -= 1;
                    if depth == 0 {
                        if let Some(c) = cell.take() {
                            let (cs, rs) = (span(&c.attrs, "colspan"), span(&c.attrs, "rowspan"));
                            b.place(finish_cell(c, &row_fmt, &classes), cs, rs);
                        }
                        done = true;
                    }
                }
                _ if depth != 1 || done => {}
                "td" | "th" | "tr" => {
                    if let Some(c) = cell.take() {
                        let (cs, rs) = (span(&c.attrs, "colspan"), span(&c.attrs, "rowspan"));
                        b.place(finish_cell(c, &row_fmt, &classes), cs, rs);
                    }
                }
                "span" => {
                    if let Some(c) = cell.as_mut() {
                        c.spacerun.pop();
                    }
                }
                _ => {}
            },
            Tok::Text(t) => {
                if in_style {
                    parse_css(t, &mut classes);
                } else if depth >= 1 && !done {
                    if let Some(c) = cell.as_mut() {
                        c.push_text(t);
                    }
                }
            }
        }
    }
    if let Some(c) = cell.take() {
        let (cs, rs) = (span(&c.attrs, "colspan"), span(&c.attrs, "rowspan"));
        b.place(finish_cell(c, &row_fmt, &classes), cs, rs);
    }
    // Drop trailing empty rows created by a final <tr> without cells.
    while b.rows.last().is_some_and(|r| r.is_empty()) {
        b.rows.pop();
    }
    let width = b.rows.iter().map(Vec::len).max().unwrap_or(0);
    if width == 0 {
        return None;
    }
    let mut total = 0usize;
    let mut out = Vec::with_capacity(b.rows.len());
    for r in b.rows {
        total += width;
        if total > MAX_HTML_CELLS {
            break;
        }
        let mut row: Vec<HtmlCell> = r.into_iter().map(Option::unwrap_or_default).collect();
        row.resize(width, HtmlCell::default());
        out.push(row);
    }
    (!out.is_empty()).then_some(out)
}

// ------------------------------------------------------------------ writer

/// One cell to write.
pub struct OutCell<'a> {
    pub display: &'a str,
    pub value: &'a Value,
    pub fmt: Option<&'a str>,
    /// Relative R1C1 formula with the leading '='.
    pub r1c1: Option<String>,
}

fn esc_text(s: &str, out: &mut String) {
    let chars: Vec<char> = s.chars().collect();
    for (k, &c) in chars.iter().enumerate() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' => out.push_str("<br>"),
            '\r' => out.push_str("&#13;"),
            '\t' => out.push_str("&#9;"),
            ' ' => {
                // Spaces that HTML would collapse or trim are written as &nbsp; (read back as
                // plain spaces).
                let prev_space = k == 0 || matches!(chars[k - 1], ' ' | '\n');
                let last = k + 1 == chars.len() || chars[k + 1] == '\n';
                if prev_space || last {
                    out.push_str("&nbsp;");
                } else {
                    out.push(' ');
                }
            }
            c => out.push(c),
        }
    }
}

fn esc_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\t' => out.push_str("&#9;"),
            c => out.push(c),
        }
    }
    out
}

/// Writes a complete HTML document holding one table, readable by Excel (mso-number-format,
/// x:num / x:str / x:bool / x:err) and Google Sheets (data-sheets-value / -formula /
/// -numberformat, `<google-sheets-html-origin>`).
pub fn write(rows: &[Vec<OutCell<'_>>]) -> String {
    let mut s = String::new();
    s.push_str(
        "<html xmlns:o=\"urn:schemas-microsoft-com:office:office\" \
         xmlns:x=\"urn:schemas-microsoft-com:office:excel\" \
         xmlns=\"http://www.w3.org/TR/REC-html40\">\r\n<head>\r\n\
         <meta http-equiv=\"Content-Type\" content=\"text/html; charset=utf-8\">\r\n\
         <meta name=\"ProgId\" content=\"Excel.Sheet\">\r\n\
         <meta name=\"Generator\" content=\"vastgrid\">\r\n\
         <style>\r\n<!--table {mso-displayed-decimal-separator:\"\\.\"; \
         mso-displayed-thousand-separator:\"\\,\";}\r\n\
         br {mso-data-placement:same-cell;}\r\n\
         td {mso-number-format:General; white-space:nowrap;}\r\n-->\r\n</style>\r\n\
         </head>\r\n<body>\r\n<google-sheets-html-origin>\r\n\
         <table border=\"0\" cellpadding=\"0\" cellspacing=\"0\" \
         style=\"border-collapse:collapse\">\r\n<!--StartFragment-->\r\n",
    );
    for row in rows {
        s.push_str(" <tr>\r\n");
        for c in row {
            s.push_str("  <td");
            if let Some(f) = c.fmt {
                s.push_str(" style=\"");
                s.push_str(&esc_attr(&format!(
                    "mso-number-format:\"{}\"",
                    css_escape(f)
                )));
                s.push('"');
                s.push_str(" data-sheets-numberformat=\"");
                s.push_str(&esc_attr(&format!(
                    "{{\"1\":2,\"2\":{},\"3\":1}}",
                    json_str(f)
                )));
                s.push('"');
            }
            match c.value {
                Value::Number(n) => {
                    s.push_str(&format!(" align=\"right\" x:num=\"{}\"", num_text(*n)));
                    s.push_str(&format!(
                        " data-sheets-value=\"{}\"",
                        esc_attr(&format!("{{\"1\":3,\"3\":{}}}", num_text(*n)))
                    ));
                }
                Value::Text(t) => {
                    s.push_str(&format!(" x:str=\"{}\"", esc_attr(t)));
                    s.push_str(&format!(
                        " data-sheets-value=\"{}\"",
                        esc_attr(&format!("{{\"1\":2,\"2\":{}}}", json_str(t)))
                    ));
                }
                Value::Bool(b) => {
                    let t = if *b { "TRUE" } else { "FALSE" };
                    s.push_str(&format!(" align=\"center\" x:bool=\"{t}\""));
                    s.push_str(&format!(
                        " data-sheets-value=\"{}\"",
                        esc_attr(&format!("{{\"1\":4,\"4\":{}}}", *b as u8))
                    ));
                }
                Value::Error(e) => {
                    s.push_str(&format!(
                        " align=\"center\" x:err=\"{}\"",
                        esc_attr(e.as_str())
                    ));
                }
                Value::Empty | Value::Array(_) => {}
            }
            if let Some(f) = &c.r1c1 {
                s.push_str(&format!(" data-sheets-formula=\"{}\"", esc_attr(f)));
            }
            s.push('>');
            esc_text(c.display, &mut s);
            s.push_str("</td>\r\n");
        }
        s.push_str(" </tr>\r\n");
    }
    s.push_str("<!--EndFragment-->\r\n</table>\r\n</body>\r\n</html>\r\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn tokenizer_is_tolerant() {
        let t = tokenize("a<b x=1 y='2' z=\"3\" w>t</b ><!-- c --><br/>< 5 &amp;");
        assert_eq!(t[0], Tok::Text("a"));
        assert_eq!(
            t[1],
            Tok::Start {
                name: "b".into(),
                attrs: vec![
                    ("x".into(), "1".into()),
                    ("y".into(), "2".into()),
                    ("z".into(), "3".into()),
                    ("w".into(), "".into())
                ]
            }
        );
        assert_eq!(t[2], Tok::Text("t"));
        assert_eq!(t[3], Tok::End { name: "b".into() });
        assert!(matches!(&t[4], Tok::Start { name, .. } if name == "br"));
        assert_eq!(t[5], Tok::Text("< 5 &amp;"));
        // Unterminated everything.
        let _ = tokenize("<td x=\"unterminated");
        let _ = tokenize("<!-- never closed");
        let _ = tokenize("<style>never closed");
    }

    #[test]
    fn entities() {
        assert_eq!(
            decode_entities("a&amp;b&lt;&#65;&#x42;&nbsp;&bogus; & x"),
            "a&b<AB\u{a0}&bogus; & x"
        );
        assert_eq!(decode_entities("&#0;&#xD800;"), "\u{fffd}\u{fffd}");
    }

    #[test]
    fn css_escapes_round_trip() {
        for code in [
            "0.00",
            "\"$\"#,##0.00",
            "0\" kg\"",
            "#,##0;[Red]-#,##0",
            "@",
            "yyyy-mm-dd\\ hh:mm",
            "0.0\"a\"0",
        ] {
            let e = css_escape(code);
            assert_eq!(css_value(&format!("\"{e}\"")), code, "{e}");
        }
        assert_eq!(css_value("\"0\\.00\""), "0.00");
        assert_eq!(
            css_value("\"\\0022$\\0022\\#\\,\\#\\#0\\.00\""),
            "\"$\"#,##0.00"
        );
        assert_eq!(mso_format("Percent").as_deref(), Some("0.00%"));
        assert_eq!(mso_format("General"), None);
        assert_eq!(mso_format("\"\\@\"").as_deref(), Some("@"));
    }

    #[test]
    fn json() {
        let j =
            parse_json(r#"{"1":2,"2":"a\"b\u00e9\ud83d\ude00","3":-1.5e3,"4":true,"x":[null,{}]}"#)
                .unwrap();
        assert_eq!(j.get("2"), Some(&Json::Str("a\"bé😀".into())));
        assert_eq!(j.get("3"), Some(&Json::Num(-1500.0)));
        assert!(parse_json("{\"1\":").is_none());
        assert!(parse_json(&"[".repeat(100)).is_none());
    }

    #[test]
    fn spans_and_nested_tables() {
        let t = parse_table(
            "<table><tr><td colspan=2>a</td><td rowspan=2>b</td></tr>\
             <tr><td>c<table><tr><td>inner</td></tr></table></td><td>d</td></tr>\
             <tr><td>e</td></table><table><tr><td>second</td></tr></table>",
        )
        .unwrap();
        let texts: Vec<Vec<&str>> = t
            .iter()
            .map(|r| r.iter().map(|c| c.text.as_str()).collect())
            .collect();
        assert_eq!(
            texts,
            vec![
                vec!["a", "", "b"],
                vec!["cinner", "d", ""],
                vec!["e", "", ""]
            ]
        );
    }

    #[test]
    fn whitespace_rules() {
        let t = parse_table(
            "<table><tr><td>  a \n b<br>c&nbsp;&nbsp;d <span style='mso-spacerun:yes'>  </span>e</td></tr></table>",
        )
        .unwrap();
        assert_eq!(t[0][0].text, "a b\nc  d   e");
    }

    #[test]
    fn class_names_are_case_sensitive_and_later_rules_win() {
        let t = parse_table(
            "<style>.XL65{mso-number-format:\"0\\.0\"} .b{mso-number-format:\"0\\.00\"} \
             .a{mso-number-format:\"0\\.000\"} .b{mso-number-format:Percent}</style>\
             <table><tr><td class=xl65>1</td><td class=XL65>1</td><td class=\"b a\">1</td>\
             <td class=\"a b\">1</td></tr></table>",
        )
        .unwrap();
        let f: Vec<Option<&str>> = t[0].iter().map(|c| c.fmt.as_deref()).collect();
        assert_eq!(f, vec![None, Some("0.0"), Some("0.00%"), Some("0.00%")]);
    }

    #[test]
    fn many_rows_after_wide_spans_stay_linear() {
        let mut html = String::from("<table><tr>");
        for _ in 0..17 {
            html.push_str("<td colspan=1000>x</td>");
        }
        html.push_str(&"<tr>".repeat(300_000));
        html.push_str("<tr><td rowspan=3>y</td></table>");
        let start = std::time::Instant::now();
        let t = parse_table(&html);
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
        // Rows past the cell budget are dropped, never allocated as a padded grid.
        if let Some(t) = t {
            assert!(t.len() * t[0].len() <= MAX_HTML_CELLS);
        }
    }

    #[test]
    fn no_table() {
        assert!(parse_table("<p>hello</p>").is_none());
        assert!(parse_table("<table></table>").is_none());
        assert!(parse_table("").is_none());
    }

    proptest! {
        #[test]
        fn never_panics(s in "(<|>|/|=|\"|'|&|#|;|td|tr|table|style|span|br|!--|colspan|rowspan|x:num|data-sheets-value|\\{|\\}|[0-9]|[a-z ]|\\PC){0,200}") {
            let _ = parse_table(&s);
        }

        #[test]
        fn never_panics_on_bytes(v in proptest::collection::vec(any::<u8>(), 0..300)) {
            let s = String::from_utf8_lossy(&v);
            let _ = parse_table(&format!("<table><tr><td>{s}</td></tr></table>"));
            let _ = parse_table(&s);
        }

        #[test]
        fn text_round_trips(s in "(\\PC|[ \t\r\n&<>\"'])*") {
            let v = Value::Text(s.as_str().into());
            let html = write(&[vec![OutCell { display: &s, value: &v, fmt: None, r1c1: None }]]);
            let t = parse_table(&html).unwrap();
            prop_assert_eq!(&t[0][0].value, &Some(v.clone()));
        }
    }
}
