//! A tiny TOML subset reader for the golden corpora (the workspace has no `toml` crate).
//! Supports `key = value` lines, `#` comments, basic and literal strings, integers, floats,
//! booleans, (multi-line) arrays and single-line inline tables. Shared by vg-datetime and
//! vg-numfmt tests via `#[path]`.
#![allow(dead_code)]

#[derive(Debug, Clone, PartialEq)]
pub enum TVal {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Arr(Vec<TVal>),
    Table(Vec<(String, TVal)>),
}

impl TVal {
    pub fn get(&self, k: &str) -> Option<&TVal> {
        match self {
            TVal::Table(t) => t.iter().find(|(n, _)| n == k).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn str(&self, k: &str) -> Option<&str> {
        match self.get(k)? {
            TVal::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn num(&self, k: &str) -> Option<f64> {
        match self.get(k)? {
            TVal::Int(i) => Some(*i as f64),
            TVal::Float(f) => Some(*f),
            _ => None,
        }
    }
    pub fn bool(&self, k: &str) -> Option<bool> {
        match self.get(k)? {
            TVal::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn arr(&self, k: &str) -> &[TVal] {
        match self.get(k) {
            Some(TVal::Arr(a)) => a,
            _ => &[],
        }
    }
    /// Compact one-line rendering used in failure reports.
    pub fn render(&self) -> String {
        match self {
            TVal::Str(s) => format!("{s:?}"),
            TVal::Int(i) => i.to_string(),
            TVal::Float(f) => format!("{f:?}"),
            TVal::Bool(b) => b.to_string(),
            TVal::Arr(a) => format!(
                "[{}]",
                a.iter().map(TVal::render).collect::<Vec<_>>().join(", ")
            ),
            TVal::Table(t) => format!(
                "{{ {} }}",
                t.iter()
                    .map(|(k, v)| format!("{k} = {}", v.render()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
    src: &'a str,
}

pub fn parse(src: &str) -> Result<TVal, String> {
    let mut p = P {
        s: src.as_bytes(),
        i: 0,
        src,
    };
    let mut out = Vec::new();
    loop {
        p.ws_nl();
        if p.i >= p.s.len() {
            break;
        }
        let k = p.key()?;
        p.ws();
        p.expect(b'=')?;
        p.ws();
        let v = p.value()?;
        out.push((k, v));
        p.ws();
        p.comment();
        if p.i < p.s.len() && p.s[p.i] != b'\n' && p.s[p.i] != b'\r' {
            return Err(p.err("expected end of line"));
        }
    }
    Ok(TVal::Table(out))
}

impl P<'_> {
    fn err(&self, m: &str) -> String {
        let line = self.src[..self.i.min(self.src.len())].matches('\n').count() + 1;
        format!("line {line}: {m}")
    }
    fn ws(&mut self) {
        while self.i < self.s.len() && (self.s[self.i] == b' ' || self.s[self.i] == b'\t') {
            self.i += 1;
        }
    }
    fn comment(&mut self) {
        if self.i < self.s.len() && self.s[self.i] == b'#' {
            while self.i < self.s.len() && self.s[self.i] != b'\n' {
                self.i += 1;
            }
        }
    }
    fn ws_nl(&mut self) {
        loop {
            self.ws();
            self.comment();
            if self.i < self.s.len() && (self.s[self.i] == b'\n' || self.s[self.i] == b'\r') {
                self.i += 1;
            } else {
                break;
            }
        }
    }
    fn expect(&mut self, c: u8) -> Result<(), String> {
        if self.i < self.s.len() && self.s[self.i] == c {
            self.i += 1;
            Ok(())
        } else {
            Err(self.err(&format!("expected '{}'", c as char)))
        }
    }
    fn key(&mut self) -> Result<String, String> {
        if self.i < self.s.len() && (self.s[self.i] == b'"' || self.s[self.i] == b'\'') {
            return self.string();
        }
        let st = self.i;
        while self.i < self.s.len()
            && (self.s[self.i].is_ascii_alphanumeric() || b"_-".contains(&self.s[self.i]))
        {
            self.i += 1;
        }
        if st == self.i {
            return Err(self.err("expected key"));
        }
        Ok(self.src[st..self.i].to_string())
    }
    fn string(&mut self) -> Result<String, String> {
        let q = self.s[self.i];
        self.i += 1;
        let mut out = String::new();
        loop {
            let Some(ch) = self.src[self.i..].chars().next() else {
                return Err(self.err("unterminated string"));
            };
            self.i += ch.len_utf8();
            if ch as u32 == u32::from(q) {
                return Ok(out);
            }
            if ch == '\n' {
                return Err(self.err("newline in string"));
            }
            if ch == '\\' && q == b'"' {
                let Some(e) = self.src[self.i..].chars().next() else {
                    return Err(self.err("bad escape"));
                };
                self.i += e.len_utf8();
                match e {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'u' | 'U' => {
                        let n = if e == 'u' { 4 } else { 8 };
                        let hex = self.src.get(self.i..self.i + n).ok_or("bad \\u")?;
                        let cp = u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                        out.push(char::from_u32(cp).ok_or("bad code point")?);
                        self.i += n;
                    }
                    _ => return Err(self.err("unknown escape")),
                }
            } else {
                out.push(ch);
            }
        }
    }
    fn value(&mut self) -> Result<TVal, String> {
        let Some(&c) = self.s.get(self.i) else {
            return Err(self.err("expected value"));
        };
        match c {
            b'"' | b'\'' => Ok(TVal::Str(self.string()?)),
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.ws_nl();
                    if self.s.get(self.i) == Some(&b']') {
                        self.i += 1;
                        return Ok(TVal::Arr(v));
                    }
                    v.push(self.value()?);
                    self.ws_nl();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {}
                        _ => return Err(self.err("expected ',' or ']'")),
                    }
                }
            }
            b'{' => {
                self.i += 1;
                let mut t = Vec::new();
                loop {
                    self.ws();
                    if self.s.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        return Ok(TVal::Table(t));
                    }
                    let k = self.key()?;
                    self.ws();
                    self.expect(b'=')?;
                    self.ws();
                    let v = self.value()?;
                    t.push((k, v));
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {}
                        _ => return Err(self.err("expected ',' or '}'")),
                    }
                }
            }
            _ => {
                let st = self.i;
                while self.i < self.s.len()
                    && (self.s[self.i].is_ascii_alphanumeric() || b"+-._".contains(&self.s[self.i]))
                {
                    self.i += 1;
                }
                let tok: String = self.src[st..self.i].chars().filter(|c| *c != '_').collect();
                match tok.as_str() {
                    "true" => Ok(TVal::Bool(true)),
                    "false" => Ok(TVal::Bool(false)),
                    "inf" | "+inf" => Ok(TVal::Float(f64::INFINITY)),
                    "-inf" => Ok(TVal::Float(f64::NEG_INFINITY)),
                    "nan" | "+nan" | "-nan" => Ok(TVal::Float(f64::NAN)),
                    t => {
                        if let Ok(i) = t.parse::<i64>() {
                            Ok(TVal::Int(i))
                        } else {
                            t.parse::<f64>()
                                .map(TVal::Float)
                                .map_err(|_| self.err(&format!("bad value '{t}'")))
                        }
                    }
                }
            }
        }
    }
}

/// Loads `testdata/numfmt/known-diffs.toml`: `allow = ["file:index-or-id", ...]`.
pub fn known_diffs(root: &std::path::Path) -> Vec<String> {
    let p = root.join("testdata/numfmt/known-diffs.toml");
    let Ok(src) = std::fs::read_to_string(p) else {
        return Vec::new();
    };
    let doc = parse(&src).expect("known-diffs.toml parses");
    doc.arr("allow")
        .iter()
        .filter_map(|v| match v {
            TVal::Str(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

/// Workspace root, from a crate's CARGO_MANIFEST_DIR (crates/<name>).
pub fn workspace_root(manifest_dir: &str) -> std::path::PathBuf {
    std::path::Path::new(manifest_dir)
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}
