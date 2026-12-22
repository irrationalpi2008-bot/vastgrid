//! Format-code tokenizer and section compiler (ECMA-376 Part 1, 18.8.31).
use crate::FmtError;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    /// One literal character (unquoted or `\x`).
    Char(char),
    /// Quoted literal text.
    Str(Box<str>),
    /// Digit placeholder `0`, `#` or `?`.
    Digit(u8),
    Point,
    Comma,
    Percent,
    Exp {
        upper: bool,
        plus: bool,
    },
    Slash,
    At,
    /// `_x`: a blank as wide as `x` (rendered as one space).
    Skip,
    /// `*x`: repeat `x` to fill the cell (parsed, not rendered).
    Fill,
    General,
    /// 2 = two-digit year, 4 = four-digit year.
    Year(u8),
    /// 1..=5 letters.
    Month(u8),
    Minute(u8),
    /// 1..=4 letters.
    Day(u8),
    Hour(u8),
    Second(u8),
    AmPm(Box<str>, Box<str>),
    Elapsed(Unit, u8),
    SubSec(u8),
    /// Fraction numerator / denominator slots (compiled fraction sections only).
    FracNum,
    FracDen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unit {
    H,
    M,
    S,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Op {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Cond {
    pub op: Op,
    pub v: f64,
}

impl Cond {
    pub fn test(&self, x: f64) -> bool {
        match self.op {
            Op::Lt => x < self.v,
            Op::Le => x <= self.v,
            Op::Gt => x > self.v,
            Op::Ge => x >= self.v,
            Op::Eq => x == self.v,
            Op::Ne => x != self.v,
        }
    }
    /// A condition that selects negative numbers (`[<0]`, `[<=-1]`, ...): Excel then shows the
    /// number without its sign, like an ordinary negative section.
    pub fn is_negative_test(&self) -> bool {
        matches!(self.op, Op::Lt | Op::Le) && self.v <= 0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    General,
    Number,
    Fraction,
    Date,
    Text,
    /// Only literals (or nothing).
    Literal,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct NumInfo {
    pub n_int: usize,
    pub n_frac: usize,
    pub thousands: bool,
    /// Power of ten applied to the value (+2 per `%`, -3 per scaling comma).
    pub scale: i32,
    pub has_exp: bool,
    pub int_has_hash: bool,
    /// Minimum exponent digits (count of `0` placeholders after E).
    pub exp_min: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct FracInfo {
    /// Number of integer-part placeholders (0 for an improper fraction such as `?/?`).
    pub n_int: usize,
    pub num: Vec<u8>,
    pub den: Vec<u8>,
    pub fixed_den: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct Section {
    pub toks: Vec<Tok>,
    pub color: Option<[u8; 3]>,
    pub cond: Option<Cond>,
    pub kind: Kind,
    pub num: NumInfo,
    pub frac: FracInfo,
    pub hour12: bool,
    pub subsec: u8,
}

const NAMED: [(&str, [u8; 3]); 8] = [
    ("black", [0, 0, 0]),
    ("white", [255, 255, 255]),
    ("red", [255, 0, 0]),
    ("green", [0, 255, 0]),
    ("blue", [0, 0, 255]),
    ("yellow", [255, 255, 0]),
    ("magenta", [255, 0, 255]),
    ("cyan", [0, 255, 255]),
];

/// Excel's default 56-colour palette ([Color1]..[Color56]).
pub(crate) const PALETTE: [u32; 56] = [
    0x000000, 0xFFFFFF, 0xFF0000, 0x00FF00, 0x0000FF, 0xFFFF00, 0xFF00FF, 0x00FFFF, 0x800000,
    0x008000, 0x000080, 0x808000, 0x800080, 0x008080, 0xC0C0C0, 0x808080, 0x9999FF, 0x993366,
    0xFFFFCC, 0xCCFFFF, 0x660066, 0xFF8080, 0x0066CC, 0xCCCCFF, 0x000080, 0xFF00FF, 0xFFFF00,
    0x00FFFF, 0x800080, 0x800000, 0x008080, 0x0000FF, 0x00CCFF, 0xCCFFFF, 0xCCFFCC, 0xFFFF99,
    0x99CCFF, 0xFF99CC, 0xCC99FF, 0xFFCC99, 0x3366FF, 0x33CCCC, 0x99CC00, 0xFFCC00, 0xFF9900,
    0xFF6600, 0x666699, 0x969696, 0x003366, 0x339966, 0x003300, 0x333300, 0x993300, 0x993366,
    0x333399, 0x333333,
];

fn rgb(v: u32) -> [u8; 3] {
    [(v >> 16) as u8, (v >> 8) as u8, v as u8]
}

/// Splits a code into sections at `;` outside quotes, brackets and escapes.
pub(crate) fn split_sections(code: &str) -> Result<Vec<&str>, FmtError> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = code.char_indices();
    while let Some((i, c)) = it.next() {
        match c {
            '"' => loop {
                match it.next() {
                    Some((_, '"')) => break,
                    Some(_) => {}
                    None => return Err(FmtError("unterminated quote".into())),
                }
            },
            '\\' | '_' | '*' => {
                if it.next().is_none() {
                    return Err(FmtError(format!("'{c}' at end of code")));
                }
            }
            '[' => loop {
                match it.next() {
                    Some((_, ']')) => break,
                    Some(_) => {}
                    None => return Err(FmtError("unterminated '['".into())),
                }
            },
            ';' => {
                out.push(&code[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&code[start..]);
    if out.len() > 4 {
        return Err(FmtError("more than 4 sections".into()));
    }
    Ok(out)
}

fn starts_ci(s: &[char], i: usize, pat: &str) -> bool {
    let mut k = i;
    for p in pat.chars() {
        match s.get(k) {
            Some(c) if c.eq_ignore_ascii_case(&p) => k += 1,
            _ => return false,
        }
    }
    true
}

fn parse_cond(s: &str) -> Result<Cond, FmtError> {
    let (op, rest) = if let Some(r) = s.strip_prefix("<=") {
        (Op::Le, r)
    } else if let Some(r) = s.strip_prefix(">=") {
        (Op::Ge, r)
    } else if let Some(r) = s.strip_prefix("<>") {
        (Op::Ne, r)
    } else if let Some(r) = s.strip_prefix('<') {
        (Op::Lt, r)
    } else if let Some(r) = s.strip_prefix('>') {
        (Op::Gt, r)
    } else if let Some(r) = s.strip_prefix('=') {
        (Op::Eq, r)
    } else {
        return Err(FmtError(format!("bad condition [{s}]")));
    };
    let v: f64 = rest
        .trim()
        .parse()
        .map_err(|_| FmtError(format!("bad condition value [{s}]")))?;
    if !v.is_finite() {
        return Err(FmtError(format!("bad condition value [{s}]")));
    }
    Ok(Cond { op, v })
}

/// Tokenizes one section.
pub(crate) fn lex(sec: &str) -> Result<Section, FmtError> {
    let s: Vec<char> = sec.chars().collect();
    let mut toks = Vec::new();
    let mut color = None;
    let mut cond = None;
    let mut system: Option<&str> = None;
    let mut i = 0;
    let run = |i: usize, c: char| {
        s[i..]
            .iter()
            .take_while(|x| x.eq_ignore_ascii_case(&c))
            .count()
    };
    while i < s.len() {
        let c = s[i];
        match c {
            '"' => {
                let j = s[i + 1..]
                    .iter()
                    .position(|&x| x == '"')
                    .ok_or_else(|| FmtError("unterminated quote".into()))?;
                let lit: String = s[i + 1..i + 1 + j].iter().collect();
                if !lit.is_empty() {
                    toks.push(Tok::Str(lit.into()));
                }
                i += j + 2;
            }
            '\\' => {
                let x = *s.get(i + 1).ok_or_else(|| FmtError("'\\' at end".into()))?;
                toks.push(Tok::Char(x));
                i += 2;
            }
            '_' => {
                s.get(i + 1).ok_or_else(|| FmtError("'_' at end".into()))?;
                toks.push(Tok::Skip);
                i += 2;
            }
            '*' => {
                s.get(i + 1).ok_or_else(|| FmtError("'*' at end".into()))?;
                toks.push(Tok::Fill);
                i += 2;
            }
            '[' => {
                let j = s[i + 1..]
                    .iter()
                    .position(|&x| x == ']')
                    .ok_or_else(|| FmtError("unterminated '['".into()))?;
                let inner: String = s[i + 1..i + 1 + j].iter().collect();
                i += j + 2;
                let lower = inner.to_ascii_lowercase();
                if let Some((_, c)) = NAMED.iter().find(|(n, _)| *n == lower) {
                    color = Some(*c);
                } else if let Some(n) = lower.strip_prefix("color") {
                    let n: usize = n
                        .trim()
                        .parse()
                        .map_err(|_| FmtError(format!("bad colour [{inner}]")))?;
                    if !(1..=56).contains(&n) {
                        return Err(FmtError(format!("bad colour [{inner}]")));
                    }
                    color = Some(rgb(PALETTE[n - 1]));
                } else if inner.starts_with(['<', '>', '=']) {
                    cond = Some(parse_cond(&inner)?);
                } else if let Some(rest) = inner.strip_prefix('$') {
                    // [$sym-locale]: the symbol ends at the FIRST '-' (locales such as
                    // "x-sysdate" or "en-US" contain more dashes).
                    let (sym, lcid) = rest.split_once('-').unwrap_or((rest, ""));
                    for ch in sym.chars() {
                        toks.push(Tok::Char(ch));
                    }
                    let lcid = lcid.to_ascii_uppercase();
                    // System long date / system time placeholders, expanded below only
                    // when the section has no date/time tokens of its own.
                    if lcid.ends_with("F800") || lcid == "X-SYSDATE" {
                        system = Some("dddd, mmmm d, yyyy");
                    } else if lcid.ends_with("F400") || lcid == "X-SYSTIME" {
                        system = Some("h:mm:ss AM/PM");
                    }
                } else if lower.starts_with(['h', 'm', 's'])
                    && lower.bytes().all(|b| b == lower.as_bytes()[0])
                {
                    let unit = match lower.as_bytes()[0] {
                        b'h' => Unit::H,
                        b'm' => Unit::M,
                        _ => Unit::S,
                    };
                    toks.push(Tok::Elapsed(unit, lower.len().min(255) as u8));
                } else if lower.starts_with("dbnum") || lower.starts_with("natnum") {
                    // East Asian numeral systems: ignored in en-US.
                } else {
                    return Err(FmtError(format!("unknown bracket [{inner}]")));
                }
            }
            '0' | '#' | '?' => {
                toks.push(Tok::Digit(c as u8));
                i += 1;
            }
            '.' => {
                toks.push(Tok::Point);
                i += 1;
            }
            ',' => {
                toks.push(Tok::Comma);
                i += 1;
            }
            '%' => {
                toks.push(Tok::Percent);
                i += 1;
            }
            '/' => {
                toks.push(Tok::Slash);
                i += 1;
            }
            '@' => {
                toks.push(Tok::At);
                i += 1;
            }
            'E' | 'e' if matches!(s.get(i + 1), Some('+' | '-')) => {
                toks.push(Tok::Exp {
                    upper: c == 'E',
                    plus: s[i + 1] == '+',
                });
                i += 2;
            }
            'G' | 'g' if starts_ci(&s, i, "general") => {
                toks.push(Tok::General);
                i += 7;
            }
            'A' | 'a' if starts_ci(&s, i, "am/pm") => {
                // Excel shows AM/PM in upper case whatever the code's case (A/P keeps it).
                toks.push(Tok::AmPm("AM".into(), "PM".into()));
                i += 5;
            }
            'A' | 'a' if starts_ci(&s, i, "a/p") => {
                toks.push(Tok::AmPm(
                    s[i].to_string().into(),
                    s[i + 2].to_string().into(),
                ));
                i += 3;
            }
            'y' | 'Y' | 'e' | 'E' => {
                let n = if c.eq_ignore_ascii_case(&'e') {
                    run(i, 'e')
                } else {
                    run(i, 'y')
                };
                let y = if c.eq_ignore_ascii_case(&'e') || n > 2 {
                    4
                } else {
                    2
                };
                toks.push(Tok::Year(y));
                i += n;
            }
            'm' | 'M' => {
                let n = run(i, 'm');
                toks.push(Tok::Month(n.min(5) as u8));
                i += n;
            }
            'd' | 'D' => {
                let n = run(i, 'd');
                toks.push(Tok::Day(n.min(4) as u8));
                i += n;
            }
            'h' | 'H' => {
                let n = run(i, 'h');
                toks.push(Tok::Hour(n.min(2) as u8));
                i += n;
            }
            's' | 'S' => {
                let n = run(i, 's');
                toks.push(Tok::Second(n.min(2) as u8));
                i += n;
            }
            _ => {
                toks.push(Tok::Char(c));
                i += 1;
            }
        }
    }
    if let Some(pattern) = system {
        if !toks.iter().any(is_dt) {
            toks.extend(lex(pattern)?.toks);
        }
    }
    Ok(Section {
        toks,
        color,
        cond,
        kind: Kind::Literal,
        num: NumInfo::default(),
        frac: FracInfo::default(),
        hour12: false,
        subsec: 0,
    })
}

fn is_dt(t: &Tok) -> bool {
    matches!(
        t,
        Tok::Year(_)
            | Tok::Month(_)
            | Tok::Minute(_)
            | Tok::Day(_)
            | Tok::Hour(_)
            | Tok::Second(_)
            | Tok::AmPm(..)
            | Tok::Elapsed(..)
    )
}

/// Literal rendering of a structural token in a context where it has no meaning.
fn as_literal(t: &Tok) -> Tok {
    match t {
        Tok::Digit(c) => Tok::Char(*c as char),
        Tok::Point => Tok::Char('.'),
        Tok::Comma => Tok::Char(','),
        Tok::Percent => Tok::Char('%'),
        Tok::Slash => Tok::Char('/'),
        Tok::Exp { upper, plus } => Tok::Str(
            match (upper, plus) {
                (true, true) => "E+",
                (true, false) => "E-",
                (false, true) => "e+",
                (false, false) => "e-",
            }
            .into(),
        ),
        other => other.clone(),
    }
}

/// Classifies a lexed section and resolves context-dependent tokens.
pub(crate) fn compile(mut sec: Section) -> Result<Section, FmtError> {
    let toks = std::mem::take(&mut sec.toks);
    if toks.iter().any(is_dt) {
        sec.kind = Kind::Date;
        sec.toks = compile_date(toks, &mut sec);
    } else if toks.contains(&Tok::General) {
        sec.kind = Kind::General;
        sec.toks = toks
            .iter()
            .map(|t| match t {
                Tok::Digit(_) | Tok::Point | Tok::Comma | Tok::Slash | Tok::Exp { .. } => {
                    as_literal(t)
                }
                _ => t.clone(),
            })
            .collect();
    } else if toks.iter().any(|t| matches!(t, Tok::Digit(_))) {
        if is_fraction(&toks) {
            sec.kind = Kind::Fraction;
            sec.toks = compile_fraction(toks, &mut sec)?;
        } else {
            sec.kind = Kind::Number;
            sec.toks = compile_number(toks, &mut sec);
        }
    } else if toks.contains(&Tok::At) {
        sec.kind = Kind::Text;
        sec.toks = toks
            .iter()
            .map(|t| {
                if t == &Tok::At {
                    Tok::At
                } else {
                    as_literal(t)
                }
            })
            .collect();
    } else if toks.is_empty() && (sec.color.is_some() || sec.cond.is_some()) {
        // "[Red]" or "[>100]" alone: the number is shown as General.
        sec.kind = Kind::General;
        sec.toks = vec![Tok::General];
    } else {
        sec.kind = Kind::Literal;
        sec.toks = toks.iter().map(as_literal).collect();
    }
    Ok(sec)
}

fn compile_date(toks: Vec<Tok>, sec: &mut Section) -> Vec<Tok> {
    sec.hour12 = toks.iter().any(|t| matches!(t, Tok::AmPm(..)));
    let mut out: Vec<Tok> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        match &toks[i] {
            Tok::Point if matches!(toks.get(i + 1), Some(Tok::Digit(b'0'))) => {
                let n = toks[i + 1..]
                    .iter()
                    .take_while(|t| **t == Tok::Digit(b'0'))
                    .count();
                let n3 = n.min(3) as u8;
                sec.subsec = sec.subsec.max(n3);
                out.push(Tok::SubSec(n3));
                i += 1 + n;
            }
            t if is_dt(t) || matches!(t, Tok::Char(_) | Tok::Str(_) | Tok::Skip | Tok::Fill) => {
                out.push(t.clone());
                i += 1;
            }
            Tok::General | Tok::At => {
                i += 1;
            }
            t => {
                out.push(as_literal(t));
                i += 1;
            }
        }
    }
    // Month vs minute: `m`/`mm` right after an hour or right before a second means minutes.
    let dt_idx: Vec<usize> = (0..out.len()).filter(|&k| is_dt(&out[k])).collect();
    for (p, &k) in dt_idx.iter().enumerate() {
        if let Tok::Month(n) = out[k] {
            if n > 2 {
                continue;
            }
            let prev_hour =
                p > 0 && matches!(out[dt_idx[p - 1]], Tok::Hour(_) | Tok::Elapsed(Unit::H, _));
            let next_sec = dt_idx
                .get(p + 1)
                .is_some_and(|&q| matches!(out[q], Tok::Second(_) | Tok::Elapsed(Unit::S, _)));
            if prev_hour || next_sec {
                out[k] = Tok::Minute(n);
            }
        }
    }
    out
}

fn is_fraction(toks: &[Tok]) -> bool {
    let Some(p) = toks.iter().position(|t| *t == Tok::Slash) else {
        return false;
    };
    let before = toks[..p].iter().any(|t| matches!(t, Tok::Digit(_)));
    let after = toks[p + 1..]
        .iter()
        .find(|t| !matches!(t, Tok::Char(' ')))
        .is_some_and(|t| matches!(t, Tok::Digit(_) | Tok::Char('1'..='9')));
    before && after
}

fn compile_fraction(toks: Vec<Tok>, sec: &mut Section) -> Result<Vec<Tok>, FmtError> {
    let slash = toks
        .iter()
        .position(|t| *t == Tok::Slash)
        .unwrap_or(toks.len());
    // Numerator: the digit run that ends right before the slash (spaces allowed in between).
    let mut k = slash;
    while k > 0 && toks[k - 1] == Tok::Char(' ') {
        k -= 1;
    }
    let num_end = k;
    while k > 0 && matches!(toks[k - 1], Tok::Digit(_)) {
        k -= 1;
    }
    let num_start = k;
    // Denominator: digit placeholders and literal digits after the slash.
    let mut d0 = slash + 1;
    while d0 < toks.len() && toks[d0] == Tok::Char(' ') {
        d0 += 1;
    }
    let mut d1 = d0;
    while d1 < toks.len() && matches!(toks[d1], Tok::Digit(_) | Tok::Char('0'..='9')) {
        d1 += 1;
    }
    let den_chars: Vec<char> = toks[d0..d1]
        .iter()
        .map(|t| match t {
            Tok::Digit(c) => *c as char,
            Tok::Char(c) => *c,
            _ => '?',
        })
        .collect();
    if den_chars.iter().any(|c| c.is_ascii_digit() && *c != '0') {
        let v: String = den_chars
            .iter()
            .map(|c| if c.is_ascii_digit() { *c } else { '0' })
            .collect();
        let den: u64 = v.parse().map_err(|_| FmtError("bad denominator".into()))?;
        if den == 0 {
            return Err(FmtError("zero denominator".into()));
        }
        sec.frac.fixed_den = Some(den);
    }
    sec.frac.num = toks[num_start..num_end]
        .iter()
        .map(|t| if let Tok::Digit(c) = t { *c } else { b'?' })
        .collect();
    sec.frac.den = den_chars.iter().map(|c| *c as u8).collect();
    let n_int = toks[..num_start]
        .iter()
        .filter(|t| matches!(t, Tok::Digit(_)))
        .count();
    sec.frac.n_int = n_int;
    // Rebuild: integer digits stay as Digit tokens; numerator/denominator become markers.
    let mut out = Vec::with_capacity(toks.len());
    for (i, t) in toks.iter().enumerate() {
        if i >= num_start && i < num_end {
            if i == num_start {
                out.push(Tok::FracNum);
            }
        } else if i == slash {
            out.push(Tok::Slash);
        } else if i >= d0 && i < d1 {
            if i == d0 {
                out.push(Tok::FracDen);
            }
        } else if i < num_start && matches!(t, Tok::Digit(_)) {
            out.push(t.clone());
        } else if matches!(
            t,
            Tok::Comma | Tok::Point | Tok::Percent | Tok::Digit(_) | Tok::Exp { .. }
        ) {
            out.push(as_literal(t));
        } else {
            out.push(t.clone());
        }
    }
    Ok(out)
}

fn compile_number(toks: Vec<Tok>, sec: &mut Section) -> Vec<Tok> {
    let exp_at = toks
        .iter()
        .position(|t| matches!(t, Tok::Exp { .. }))
        .filter(|&e| toks[e + 1..].iter().any(|t| matches!(t, Tok::Digit(_))));
    let num_end = exp_at.unwrap_or(toks.len());
    let point = toks[..num_end].iter().position(|t| *t == Tok::Point);
    let int_end = point.unwrap_or(num_end);
    let last_digit = toks[..num_end]
        .iter()
        .rposition(|t| matches!(t, Tok::Digit(_)));
    let mut out = Vec::with_capacity(toks.len());
    let mut info = NumInfo {
        has_exp: exp_at.is_some(),
        ..NumInfo::default()
    };
    for (i, t) in toks.iter().enumerate() {
        match t {
            Tok::Comma if i < num_end => {
                let digit_before = toks[..i].iter().any(|t| matches!(t, Tok::Digit(_)));
                let digit_after_int = i < int_end
                    && toks[i + 1..int_end]
                        .iter()
                        .any(|t| matches!(t, Tok::Digit(_)));
                // A comma directly after a digit/point (or another such comma) with no digit
                // placeholder after it scales by 1000.
                let mut b = i;
                while b > 0 && toks[b - 1] == Tok::Comma {
                    b -= 1;
                }
                let adjacent = b > 0 && matches!(toks[b - 1], Tok::Digit(_) | Tok::Point);
                let trailing = last_digit.is_some_and(|l| i > l);
                if i < int_end && digit_before && digit_after_int {
                    info.thousands = true;
                } else if adjacent && trailing {
                    info.scale -= 3;
                } else {
                    out.push(Tok::Char(','));
                }
            }
            Tok::Percent => {
                info.scale += 2;
                out.push(Tok::Percent);
            }
            Tok::Digit(c) => {
                if i < int_end {
                    info.n_int += 1;
                    if *c == b'#' {
                        info.int_has_hash = true;
                    }
                } else if i < num_end {
                    info.n_frac += 1;
                } else if *c == b'0' {
                    info.exp_min += 1;
                }
                out.push(t.clone());
            }
            Tok::Point if Some(i) != point => out.push(Tok::Char('.')),
            Tok::Exp { .. } if Some(i) != exp_at => out.push(as_literal(t)),
            Tok::Slash => out.push(Tok::Char('/')),
            Tok::At => {}
            _ => out.push(t.clone()),
        }
    }
    sec.num = info;
    out
}
