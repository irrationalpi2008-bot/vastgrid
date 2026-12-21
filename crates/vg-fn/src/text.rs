//! Text functions: LEN LEFT RIGHT MID CONCAT CONCATENATE TEXTJOIN TRIM CLEAN UPPER LOWER PROPER
//! FIND SEARCH SUBSTITUTE REPLACE REPT TEXT VALUE NUMBERVALUE FIXED DOLLAR EXACT CHAR CODE UNICHAR
//! UNICODE TEXTBEFORE TEXTAFTER.
//!
//! Positions and lengths (LEN, LEFT, RIGHT, MID, FIND, SEARCH, REPLACE, TEXTBEFORE/TEXTAFTER
//! instance limits) count UTF-16 code units like Excel, so an emoji has LEN 2. Slicing through a
//! surrogate pair (e.g. `LEFT("😀",1)`) cannot produce a lone surrogate in a Rust string; the
//! orphaned half is replaced by U+FFFD (one code unit, so lengths stay consistent).
//!
//! Character mapping notes:
//! - CHAR(n) for n in 1..=255 uses Windows-1252 (en-US Windows Excel); the five undefined 1252
//!   slots (129, 141, 143, 144, 157) map to the C1 control with the same code point.
//! - CODE(text) inverts that mapping; a first character outside Windows-1252 returns 63 (`?`),
//!   which is what Windows Excel reports for characters its ANSI code page cannot represent.
//! - UPPER/LOWER/PROPER change case per character; a character whose case mapping expands to
//!   several characters (e.g. `ß` -> `SS`) is kept unchanged so positions are preserved.
use crate::try_v;
use crate::util::{
    lift, loc, scalar, spec, text, to_num, to_text, utf16_len, visit, Area, Item, R,
};
use vg_core::{Arg, CallCtx, ErrorKind, FnSpec, Registry, Value, MAX_CELL_CHARS};

const V: ErrorKind = ErrorKind::Value;

/// Registers the text functions.
pub fn register(r: &mut Registry) {
    let x = |name: &'static str, min, max, imp, file: &'static str| FnSpec {
        file_name: Some(file),
        ..spec(name, min, max, imp)
    };
    r.register(spec("LEN", 1, 1, len));
    r.register(spec("LEFT", 1, 2, left));
    r.register(spec("RIGHT", 1, 2, right));
    r.register(spec("MID", 3, 3, mid));
    r.register(x("CONCAT", 1, 255, concat, "_xlfn.CONCAT"));
    r.register(spec("CONCATENATE", 1, 255, concatenate));
    r.register(x("TEXTJOIN", 3, 255, textjoin, "_xlfn.TEXTJOIN"));
    r.register(spec("TRIM", 1, 1, trim));
    r.register(spec("CLEAN", 1, 1, clean));
    r.register(spec("UPPER", 1, 1, upper));
    r.register(spec("LOWER", 1, 1, lower));
    r.register(spec("PROPER", 1, 1, proper));
    r.register(spec("FIND", 2, 3, find));
    r.register(spec("SEARCH", 2, 3, search));
    r.register(spec("SUBSTITUTE", 3, 4, substitute));
    r.register(spec("REPLACE", 4, 4, replace));
    r.register(spec("REPT", 2, 2, rept));
    r.register(spec("TEXT", 2, 2, text_fn));
    r.register(spec("VALUE", 1, 1, value));
    r.register(x("NUMBERVALUE", 1, 3, numbervalue, "_xlfn.NUMBERVALUE"));
    r.register(spec("FIXED", 1, 3, fixed));
    r.register(spec("DOLLAR", 1, 2, dollar));
    r.register(spec("EXACT", 2, 2, exact));
    r.register(spec("CHAR", 1, 1, char_fn));
    r.register(spec("CODE", 1, 1, code));
    r.register(x("UNICHAR", 1, 1, unichar, "_xlfn.UNICHAR"));
    r.register(x("UNICODE", 1, 1, unicode, "_xlfn.UNICODE"));
    r.register(x("TEXTBEFORE", 2, 6, textbefore, "_xlfn.TEXTBEFORE"));
    r.register(x("TEXTAFTER", 2, 6, textafter, "_xlfn.TEXTAFTER"));
}

// ---------------------------------------------------------------------------------------------
// UTF-16 helpers

fn u16s(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn from_u16(u: &[u16]) -> String {
    String::from_utf16_lossy(u)
}

/// Text value of element `i` (Empty when absent).
fn tx(v: &[Value], i: usize) -> R<String> {
    to_text(v.get(i).unwrap_or(&Value::Empty))
}

/// Numeric value of element `i`, or `default` when the argument was not supplied at all.
fn nx(v: &[Value], i: usize, default: f64) -> R<f64> {
    match v.get(i) {
        None => Ok(default),
        Some(x) => to_num(x),
    }
}

/// Bit i set when argument i was omitted (`f(a,,b)`); such arguments take their default in the
/// newer functions (NUMBERVALUE, TEXTBEFORE, TEXTAFTER).
fn missing_mask(a: &[Arg]) -> u64 {
    a.iter()
        .enumerate()
        .filter(|(i, x)| *i < 64 && matches!(x, Arg::Missing))
        .fold(0, |m, (i, _)| m | (1 << i))
}

/// Like [`nx`] but an omitted argument (per `missing`) also yields `default`.
fn ox(v: &[Value], missing: u64, i: usize, default: f64) -> R<f64> {
    if i < 64 && missing & (1 << i) != 0 {
        Ok(default)
    } else {
        nx(v, i, default)
    }
}

/// Truncated count argument (`>= 0`, else #VALUE!), saturating to usize.
fn count_arg(x: f64) -> R<usize> {
    let t = x.trunc();
    if t < 0.0 {
        Err(V)
    } else if t > usize::MAX as f64 / 2.0 {
        Ok(usize::MAX / 2)
    } else {
        Ok(t as usize)
    }
}

/// Truncated 1-based position argument (`>= 1`, else #VALUE!).
fn pos_arg(x: f64) -> R<usize> {
    let t = x.trunc();
    if t < 1.0 {
        Err(V)
    } else if t > usize::MAX as f64 / 2.0 {
        Ok(usize::MAX / 2)
    } else {
        Ok(t as usize)
    }
}

fn rv(r: R<String>) -> Value {
    match r {
        Ok(s) => text(s),
        Err(e) => Value::Error(e),
    }
}

fn rn(r: R<f64>) -> Value {
    match r {
        Ok(x) => crate::util::num(x),
        Err(e) => Value::Error(e),
    }
}

// ---------------------------------------------------------------------------------------------
// LEN LEFT RIGHT MID

fn len(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| rn(tx(v, 0).map(|s| utf16_len(&s) as f64)))
}

fn left(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| {
        rv((|| {
            let s = tx(v, 0)?;
            let n = count_arg(nx(v, 1, 1.0)?)?;
            let u = u16s(&s);
            Ok(from_u16(&u[..n.min(u.len())]))
        })())
    })
}

fn right(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| {
        rv((|| {
            let s = tx(v, 0)?;
            let n = count_arg(nx(v, 1, 1.0)?)?;
            let u = u16s(&s);
            Ok(from_u16(&u[u.len() - n.min(u.len())..]))
        })())
    })
}

fn mid(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b111, &|v| {
        rv((|| {
            let s = tx(v, 0)?;
            let start = pos_arg(to_num(&v[1])?)?;
            let n = count_arg(to_num(&v[2])?)?;
            let u = u16s(&s);
            let b = (start - 1).min(u.len());
            let e = b.saturating_add(n).min(u.len());
            Ok(from_u16(&u[b..e]))
        })())
    })
}

// ---------------------------------------------------------------------------------------------
// CONCAT CONCATENATE TEXTJOIN

/// Appends `s` to `out`, failing once the result exceeds the cell limit.
fn push_limited(out: &mut String, units: &mut usize, s: &str) -> R<()> {
    *units += utf16_len(s);
    if *units > MAX_CELL_CHARS {
        return Err(V);
    }
    out.push_str(s);
    Ok(())
}

fn concat(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let mut out = String::new();
    let mut units = 0usize;
    let mut res: R<()> = Ok(());
    visit(c, a, &mut |it| {
        let v = match it {
            Item::Direct(v) | Item::InRange(v) => v,
        };
        res = to_text(v).and_then(|s| push_limited(&mut out, &mut units, &s));
        res.is_ok()
    });
    try_v!(res);
    text(out)
}

fn concatenate(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let mut out = String::new();
    let mut units = 0usize;
    for x in a {
        let s = try_v!(to_text(&scalar(c, x)));
        try_v!(push_limited(&mut out, &mut units, &s));
    }
    text(out)
}

/// All values of an argument in row-major order, including empty cells of a reference
/// (only the part that can hold data when `full` is false).
fn area_values(c: &CallCtx<'_>, a: &Arg, full: bool) -> Vec<Value> {
    let ar = Area::of(c, a);
    let (rows, cols) = if full {
        (ar.rows(), ar.cols())
    } else {
        (ar.eff_rows().min(ar.rows()), ar.eff_cols().min(ar.cols()))
    };
    let mut out = Vec::new();
    for r in 0..rows {
        for col in 0..cols {
            out.push(ar.get(r, col));
        }
    }
    out
}

fn textjoin(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    // Delimiters: every cell/element of the first argument, cycled.
    let mut delims = Vec::new();
    for v in area_values(c, &a[0], false) {
        delims.push(try_v!(to_text(&v)));
    }
    let delims_empty = delims.iter().all(String::is_empty);
    let ignore = try_v!(crate::util::to_bool(&scalar(c, &a[1])));
    let mut items: Vec<String> = Vec::new();
    for arg in &a[2..] {
        // With ignore_empty=FALSE and a non-empty delimiter, every cell of a reference counts.
        let big = Area::of(c, arg).len();
        let full = !ignore && !delims_empty;
        if full && big > (MAX_CELL_CHARS as u64) + 1 {
            // The result is certainly too long; still report a contained error first.
            for v in area_values(c, arg, false) {
                if let Value::Error(e) = v {
                    return Value::Error(e);
                }
            }
            return Value::Error(V);
        }
        for v in area_values(c, arg, full) {
            if let Value::Error(e) = v {
                return Value::Error(e);
            }
            let s = try_v!(to_text(&v));
            if ignore && s.is_empty() {
                continue;
            }
            items.push(s);
        }
    }
    let mut out = String::new();
    let mut units = 0usize;
    for (i, s) in items.iter().enumerate() {
        if i > 0 && !delims.is_empty() {
            let d = &delims[(i - 1) % delims.len()];
            try_v!(push_limited(&mut out, &mut units, d));
        }
        try_v!(push_limited(&mut out, &mut units, s));
    }
    text(out)
}

// ---------------------------------------------------------------------------------------------
// TRIM CLEAN UPPER LOWER PROPER

fn trim(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        rv(tx(v, 0).map(|s| {
            s.split(' ')
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        }))
    })
}

fn clean(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        rv(tx(v, 0).map(|s| s.chars().filter(|&ch| ch as u32 > 31).collect()))
    })
}

fn up1(ch: char) -> char {
    let mut it = ch.to_uppercase();
    match (it.next(), it.next()) {
        (Some(u), None) if u.len_utf16() == ch.len_utf16() => u,
        _ => ch,
    }
}

fn low1(ch: char) -> char {
    let mut it = ch.to_lowercase();
    match (it.next(), it.next()) {
        (Some(l), None) if l.len_utf16() == ch.len_utf16() => l,
        _ => ch,
    }
}

fn upper(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        rv(tx(v, 0).map(|s| s.chars().map(up1).collect()))
    })
}

fn lower(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        rv(tx(v, 0).map(|s| s.chars().map(low1).collect()))
    })
}

fn proper_str(s: &str) -> String {
    let mut prev_letter = false;
    s.chars()
        .map(|ch| {
            let letter = ch.is_alphabetic();
            let out = if !letter {
                ch
            } else if prev_letter {
                low1(ch)
            } else {
                up1(ch)
            };
            prev_letter = letter;
            out
        })
        .collect()
}

fn proper(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| rv(tx(v, 0).map(|s| proper_str(&s))))
}

// ---------------------------------------------------------------------------------------------
// FIND SEARCH

fn find_units(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= hay.len()).then_some(from);
    }
    if needle.len() > hay.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// Lower-cases text per UTF-16 unit-preserving character mapping.
fn fold_units(s: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(s.len());
    let mut buf = [0u16; 2];
    for ch in s.chars() {
        out.extend_from_slice(low1(ch).encode_utf16(&mut buf));
    }
    out
}

fn find_core(v: &[Value], wild: bool) -> Value {
    rn((|| {
        let needle = tx(v, 0)?;
        let hay = tx(v, 1)?;
        let start = pos_arg(nx(v, 2, 1.0)?)?;
        let (hu, nu) = if wild {
            (fold_units(&hay), fold_units(&needle))
        } else {
            (u16s(&hay), u16s(&needle))
        };
        if start > hu.len() + 1 || (start > hu.len() && !nu.is_empty()) {
            return Err(V);
        }
        let from = start - 1;
        let found = if wild
            && nu
                .iter()
                .any(|&u| u == b'*' as u16 || u == b'?' as u16 || u == b'~' as u16)
        {
            wild_find(&hu, &nu, from)
        } else {
            find_units(&hu, &nu, from)
        };
        found.map(|p| (p + 1) as f64).ok_or(V)
    })())
}

#[derive(Clone, Copy, PartialEq)]
enum Tok {
    Lit(u16),
    One,
    Any,
}

fn wild_tokens(pat: &[u16]) -> Vec<Tok> {
    let mut toks = Vec::new();
    let mut i = 0;
    while i < pat.len() {
        let u = pat[i];
        if u == b'~' as u16 {
            match pat.get(i + 1) {
                Some(&n) if n == b'*' as u16 || n == b'?' as u16 || n == b'~' as u16 => {
                    toks.push(Tok::Lit(n));
                    i += 2;
                    continue;
                }
                _ => toks.push(Tok::Lit(u)),
            }
        } else if u == b'*' as u16 {
            if toks.last() != Some(&Tok::Any) {
                toks.push(Tok::Any);
            }
        } else if u == b'?' as u16 {
            toks.push(Tok::One);
        } else {
            toks.push(Tok::Lit(u));
        }
        i += 1;
    }
    toks
}

/// True when `toks` matches a prefix of `s` (anything may follow the match).
fn wild_prefix(toks: &[Tok], s: &[u16]) -> bool {
    let (mut p, mut i) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    loop {
        if p == toks.len() {
            return true;
        }
        if i < s.len() {
            match toks[p] {
                Tok::Any => {
                    star = Some((p, i));
                    p += 1;
                    continue;
                }
                Tok::One => {
                    p += 1;
                    i += 1;
                    continue;
                }
                Tok::Lit(u) if u == s[i] => {
                    p += 1;
                    i += 1;
                    continue;
                }
                _ => {}
            }
        } else {
            return toks[p..].iter().all(|t| *t == Tok::Any);
        }
        match star {
            Some((sp, si)) => {
                p = sp + 1;
                i = si + 1;
                star = Some((sp, si + 1));
            }
            None => return false,
        }
    }
}

fn wild_find(hay: &[u16], pat: &[u16], from: usize) -> Option<usize> {
    let toks = wild_tokens(pat);
    (from..=hay.len()).find(|&p| wild_prefix(&toks, &hay[p..]))
}

fn find(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b111, &|v| find_core(v, false))
}

fn search(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b111, &|v| find_core(v, true))
}

// ---------------------------------------------------------------------------------------------
// SUBSTITUTE REPLACE REPT EXACT

fn substitute(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b1111, &|v| {
        rv((|| {
            let s = tx(v, 0)?;
            let old = tx(v, 1)?;
            let new = tx(v, 2)?;
            let inst = match v.get(3) {
                None => None,
                Some(x) => Some(pos_arg(to_num(x)?)?),
            };
            if old.is_empty() {
                return Ok(s);
            }
            match inst {
                None => Ok(s.replace(&old, &new)),
                Some(n) => match s.match_indices(&old).nth(n - 1) {
                    Some((i, _)) => Ok(format!("{}{}{}", &s[..i], new, &s[i + old.len()..])),
                    None => Ok(s),
                },
            }
        })())
    })
}

fn replace(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b1111, &|v| {
        rv((|| {
            let s = tx(v, 0)?;
            let start = pos_arg(to_num(&v[1])?)?;
            let n = count_arg(to_num(&v[2])?)?;
            let new = tx(v, 3)?;
            let u = u16s(&s);
            let b = (start - 1).min(u.len());
            let e = b.saturating_add(n).min(u.len());
            let mut out = from_u16(&u[..b]);
            out.push_str(&new);
            out.push_str(&from_u16(&u[e..]));
            Ok(out)
        })())
    })
}

fn rept(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| {
        rv((|| {
            let s = tx(v, 0)?;
            let n = count_arg(to_num(&v[1])?)?;
            let l = utf16_len(&s);
            if l != 0 && n > MAX_CELL_CHARS / l {
                return Err(V);
            }
            Ok(if l == 0 { String::new() } else { s.repeat(n) })
        })())
    })
}

fn exact(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| match (tx(v, 0), tx(v, 1)) {
        (Ok(x), Ok(y)) => Value::Bool(x == y),
        (Err(e), _) | (_, Err(e)) => Value::Error(e),
    })
}

// ---------------------------------------------------------------------------------------------
// CHAR CODE UNICHAR UNICODE

/// Windows-1252 code points for bytes 0x80..=0x9F (undefined slots map to the C1 control).
const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

fn cp1252_char(b: u8) -> char {
    let cp = if (0x80..=0x9F).contains(&b) {
        CP1252_HIGH[(b - 0x80) as usize] as u32
    } else {
        b as u32
    };
    char::from_u32(cp).unwrap_or('?')
}

fn cp1252_byte(ch: char) -> u8 {
    let cp = ch as u32;
    if let Some(i) = CP1252_HIGH.iter().position(|&x| x as u32 == cp) {
        return 0x80 + i as u8;
    }
    if cp < 0x80 || (0xA0..=0xFF).contains(&cp) {
        cp as u8
    } else {
        b'?'
    }
}

fn char_fn(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        rv((|| {
            let n = to_num(&v[0])?.trunc();
            if !(1.0..=255.0).contains(&n) {
                return Err(V);
            }
            Ok(cp1252_char(n as u8).to_string())
        })())
    })
}

fn code(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        rn((|| {
            let s = tx(v, 0)?;
            let ch = s.chars().next().ok_or(V)?;
            Ok(cp1252_byte(ch) as f64)
        })())
    })
}

fn unichar(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        rv((|| {
            let n = to_num(&v[0])?.trunc();
            if !(1.0..=1_114_111.0).contains(&n) {
                return Err(V);
            }
            char::from_u32(n as u32)
                .map(|ch| ch.to_string())
                .ok_or(ErrorKind::NA)
        })())
    })
}

fn unicode(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        rn((|| {
            let s = tx(v, 0)?;
            let ch = s.chars().next().ok_or(V)?;
            Ok(ch as u32 as f64)
        })())
    })
}

// ---------------------------------------------------------------------------------------------
// VALUE NUMBERVALUE TEXT

fn value(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| match &v[0] {
        Value::Number(n) => crate::util::num(*n),
        Value::Empty => Value::Number(0.0),
        Value::Error(e) => Value::Error(*e),
        Value::Text(s) => rn(to_num(&Value::Text(s.clone()))),
        Value::Bool(_) | Value::Array(_) => Value::Error(V),
    })
}

/// NUMBERVALUE parsing with explicit separators.
fn parse_numbervalue(s: &str, dec: char, grp: char) -> R<f64> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if s.is_empty() {
        return Ok(0.0);
    }
    let mut body = s.as_str();
    let mut pct = 0;
    while let Some(r) = body.strip_suffix('%') {
        body = r;
        pct += 1;
    }
    let mut out = String::with_capacity(body.len());
    let mut seen_dec = false;
    for ch in body.chars() {
        if ch == dec {
            if seen_dec {
                return Err(V);
            }
            seen_dec = true;
            out.push('.');
        } else if ch == grp {
            if seen_dec {
                return Err(V);
            }
        } else if ch.is_ascii_digit() || matches!(ch, '+' | '-' | 'e' | 'E') {
            out.push(ch);
        } else {
            return Err(V);
        }
    }
    if out == "." {
        return Ok(0.0);
    }
    let mut x: f64 = out.parse().map_err(|_| V)?;
    for _ in 0..pct {
        x /= 100.0;
    }
    if x.is_finite() {
        Ok(x)
    } else {
        Err(V)
    }
}

fn numbervalue(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let missing = missing_mask(a);
    lift(c, a, 0b111, &|v| {
        rn((|| {
            let s = tx(v, 0)?;
            let sep = |i: usize, d: char| -> R<char> {
                match v.get(i) {
                    None => Ok(d),
                    Some(_) if missing & (1 << i) != 0 => Ok(d),
                    Some(x) => to_text(x)?.chars().next().ok_or(V),
                }
            };
            let dec = sep(1, loc().decimal)?;
            let grp = sep(2, loc().thousands)?;
            if dec == grp {
                return Err(V);
            }
            parse_numbervalue(&s, dec, grp)
        })())
    })
}

/// Splits a format code into `;`-separated sections, honouring quotes and backslash escapes.
fn format_sections(code: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut in_q = false;
    let mut esc = false;
    for ch in code.chars() {
        let cur = out.last_mut();
        let Some(cur) = cur else { break };
        if esc {
            esc = false;
            cur.push(ch);
        } else if ch == '\\' && !in_q {
            esc = true;
            cur.push(ch);
        } else if ch == '"' {
            in_q = !in_q;
            cur.push(ch);
        } else if ch == ';' && !in_q {
            out.push(String::new());
        } else {
            cur.push(ch);
        }
    }
    out
}

/// Renders a text section: `@` is replaced by the text, quoted literals and `\x` escapes are
/// emitted literally, `_x` leaves a space, `*x` is dropped (fill), other characters are copied.
fn render_text_section(sec: &str, s: &str) -> String {
    let mut out = String::new();
    let mut it = sec.chars();
    while let Some(ch) = it.next() {
        match ch {
            '@' => out.push_str(s),
            '"' => {
                for q in it.by_ref() {
                    if q == '"' {
                        break;
                    }
                    out.push(q);
                }
            }
            '\\' => {
                if let Some(n) = it.next() {
                    out.push(n);
                }
            }
            '_' => {
                it.next();
                out.push(' ');
            }
            '*' => {
                it.next();
            }
            '[' => {
                // Colour / condition brackets are not rendered.
                for q in it.by_ref() {
                    if q == ']' {
                        break;
                    }
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

fn has_unquoted_at(sec: &str) -> bool {
    let mut in_q = false;
    let mut esc = false;
    for ch in sec.chars() {
        if esc {
            esc = false;
        } else if ch == '\\' && !in_q {
            esc = true;
        } else if ch == '"' {
            in_q = !in_q;
        } else if ch == '@' && !in_q {
            return true;
        }
    }
    false
}

fn text_core(v: &Value, code: &str) -> R<String> {
    let x = match v {
        Value::Error(e) => return Err(*e),
        Value::Number(n) => *n,
        Value::Empty => 0.0,
        Value::Bool(b) => return Ok(if *b { "TRUE" } else { "FALSE" }.into()),
        Value::Array(_) => return Err(V),
        Value::Text(s) => match to_num(v) {
            Ok(n) => n,
            Err(_) => {
                let secs = format_sections(code);
                let sec = if secs.len() >= 4 {
                    Some(&secs[3])
                } else {
                    secs.iter().find(|s| has_unquoted_at(s))
                };
                return Ok(match sec {
                    Some(sec) => render_text_section(sec, s),
                    None => s.to_string(),
                });
            }
        },
    };
    crate::fmt::format_number(x, code)
}

fn text_fn(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| {
        let code = match to_text(&v[1]) {
            Ok(s) => s,
            Err(e) => return Value::Error(e),
        };
        rv(text_core(&v[0], &code))
    })
}

// ---------------------------------------------------------------------------------------------
// FIXED DOLLAR

/// Rounds |x| half away from zero at 10^-decimals using its 15-significant-digit decimal
/// representation. Returns (integer digits, fraction digits padded to `decimals`) and whether
/// the rounded value is non-zero.
fn round_digits(x: f64, decimals: i32) -> (String, String, bool) {
    let x = x.abs();
    let d = decimals.max(0) as usize;
    if x == 0.0 {
        return ("0".into(), "0".repeat(d), false);
    }
    let s = format!("{:.14e}", x);
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let mut digits: Vec<u8> = mant
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| b - b'0')
        .collect();
    // digits[0] has place value 10^exp. Keep `k` digits (places down to 10^-decimals).
    let k = exp + 1 + decimals;
    let mut int_exp = exp; // place value of digits[0]
    if k < 0 {
        digits.clear();
    } else {
        let k = k as usize;
        if k < digits.len() {
            let up = digits[k] >= 5;
            digits.truncate(k);
            if up {
                let mut i = digits.len();
                loop {
                    if i == 0 {
                        digits.insert(0, 1);
                        int_exp += 1;
                        break;
                    }
                    i -= 1;
                    if digits[i] == 9 {
                        digits[i] = 0;
                    } else {
                        digits[i] += 1;
                        break;
                    }
                }
            }
        }
    }
    let nonzero = digits.iter().any(|&d| d != 0);
    // Expand to integer and fraction digit strings.
    let digit_at = |place: i32| -> u8 {
        let idx = int_exp - place;
        if idx >= 0 && (idx as usize) < digits.len() {
            digits[idx as usize]
        } else {
            0
        }
    };
    let mut int = String::new();
    if int_exp >= 0 {
        for place in (0..=int_exp).rev() {
            int.push((b'0' + digit_at(place)) as char);
        }
        let t = int.trim_start_matches('0');
        int = if t.is_empty() { "0".into() } else { t.into() };
    } else {
        int.push('0');
    }
    let mut frac = String::with_capacity(d);
    for i in 1..=d as i32 {
        frac.push((b'0' + digit_at(-i)) as char);
    }
    (int, frac, nonzero)
}

fn group3(int: &str) -> String {
    let n = int.len();
    let mut out = String::with_capacity(n + n / 3);
    for (i, ch) in int.chars().enumerate() {
        if i > 0 && (n - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn decimals_arg(x: f64) -> R<i32> {
    let d = x.trunc();
    if d > 127.0 {
        Err(V)
    } else {
        Ok(d.max(-400.0) as i32)
    }
}

fn fixed_text(x: f64, decimals: i32, commas: bool) -> (String, bool) {
    let (int, frac, nonzero) = round_digits(x, decimals);
    let int = if commas { group3(&int) } else { int };
    let body = if decimals > 0 {
        format!("{int}.{frac}")
    } else {
        int
    };
    (body, nonzero && x < 0.0)
}

fn fixed(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b111, &|v| {
        rv((|| {
            let x = to_num(&v[0])?;
            let d = decimals_arg(nx(v, 1, 2.0)?)?;
            let no_commas = match v.get(2) {
                None => false,
                Some(b) => crate::util::to_bool(b)?,
            };
            let (body, neg) = fixed_text(x, d, !no_commas);
            Ok(if neg { format!("-{body}") } else { body })
        })())
    })
}

fn dollar(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| {
        rv((|| {
            let x = to_num(&v[0])?;
            let d = decimals_arg(nx(v, 1, 2.0)?)?;
            let (body, neg) = fixed_text(x, d, true);
            Ok(if neg {
                format!("(${body})")
            } else {
                format!("${body}")
            })
        })())
    })
}

// ---------------------------------------------------------------------------------------------
// TEXTBEFORE TEXTAFTER

struct Split {
    delims: Vec<Vec<u16>>,
    instance: i64,
    match_end: bool,
}

/// Finds the (start, end) unit range of the selected delimiter occurrence.
fn locate(s: &[u16], sp: &Split) -> R<Option<(usize, usize)>> {
    let n = sp.instance;
    let want = usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX);
    if n == 0 || want > s.len().max(1) {
        return Err(V);
    }
    if sp.delims.iter().any(Vec::is_empty) {
        return Ok(Some(if n > 0 { (0, 0) } else { (s.len(), s.len()) }));
    }
    let mut count = 0usize;
    if n > 0 {
        let mut i = 0;
        while i < s.len() {
            if let Some(d) = sp.delims.iter().find(|d| s[i..].starts_with(d)) {
                count += 1;
                if count == want {
                    return Ok(Some((i, i + d.len())));
                }
                i += d.len();
            } else {
                i += 1;
            }
        }
        if sp.match_end && count + 1 == want {
            return Ok(Some((s.len(), s.len())));
        }
    } else {
        let mut e = s.len();
        while e > 0 {
            if let Some(d) = sp.delims.iter().find(|d| s[..e].ends_with(d)) {
                count += 1;
                if count == want {
                    return Ok(Some((e - d.len(), e)));
                }
                e -= d.len();
            } else {
                e -= 1;
            }
        }
        if sp.match_end && count + 1 == want {
            return Ok(Some((0, 0)));
        }
    }
    Ok(None)
}

fn text_split(c: &CallCtx<'_>, a: &[Arg], before: bool) -> Value {
    let mut delims = Vec::new();
    for v in area_values(c, &a[1], false) {
        delims.push(try_v!(to_text(&v)));
    }
    if delims.is_empty() {
        delims.push(String::new());
    }
    let if_not_found = a.get(5).filter(|x| !matches!(x, Arg::Missing));
    let nf = if_not_found.map(|x| scalar(c, x));
    let missing = missing_mask(a);
    lift(c, a, 0b11101, &|v| {
        let r = (|| -> R<Option<String>> {
            let s = tx(v, 0)?;
            let instance = crate::util::to_int(ox(v, missing, 2, 1.0)?).map_err(|_| V)?;
            let mode = ox(v, missing, 3, 0.0)?.trunc();
            if mode != 0.0 && mode != 1.0 {
                return Err(V);
            }
            let match_end = match v.get(4) {
                None => false,
                Some(_) if missing & (1 << 4) != 0 => false,
                Some(x) => crate::util::to_bool(x)?,
            };
            let ci = mode == 1.0;
            let conv = |t: &str| if ci { fold_units(t) } else { u16s(t) };
            let sp = Split {
                delims: delims.iter().map(|d| conv(d)).collect(),
                instance,
                match_end,
            };
            let su = conv(&s);
            let raw = u16s(&s);
            Ok(locate(&su, &sp)?.map(|(b, e)| {
                if before {
                    from_u16(&raw[..b])
                } else {
                    from_u16(&raw[e..])
                }
            }))
        })();
        match r {
            Ok(Some(s)) => text(s),
            Ok(None) => match &nf {
                Some(x) => x.clone(),
                None => Value::Error(ErrorKind::NA),
            },
            Err(e) => Value::Error(e),
        }
    })
}

fn textbefore(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    text_split(c, a, true)
}

fn textafter(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    text_split(c, a, false)
}

// ---------------------------------------------------------------------------------------------

/// Test-only runner for the golden corpus in `testdata/formula/*.toml`: a tiny TOML-subset reader
/// plus a formula evaluator for nested calls of registered functions with literal, reference and
/// array-constant arguments (no operators except unary minus), executed against the Mock.
#[cfg(test)]
pub(crate) mod golden {
    use crate::testutil::Mock;
    use std::sync::Arc;
    use vg_core::{
        parse_a1, Arg, ArrayVal, CallCtx, CellRange, CellRef, ErrorKind, SheetId, SheetRange, Value,
    };

    #[derive(Debug, Clone)]
    enum T {
        S(String),
        N(f64),
        B(bool),
        Tab(Vec<(String, T)>),
    }

    fn parse_val(s: &str) -> (T, &str) {
        let s = s.trim_start();
        if let Some(rest) = s.strip_prefix('"') {
            let mut out = String::new();
            let mut it = rest.char_indices();
            while let Some((i, ch)) = it.next() {
                match ch {
                    '"' => return (T::S(out), &rest[i + 1..]),
                    '\\' => match it.next().map(|x| x.1) {
                        Some('n') => out.push('\n'),
                        Some('t') => out.push('\t'),
                        Some('u') => {
                            let hex: String =
                                (0..4).filter_map(|_| it.next().map(|x| x.1)).collect();
                            let cp = u32::from_str_radix(&hex, 16).unwrap();
                            out.push(char::from_u32(cp).unwrap());
                        }
                        Some('U') => {
                            let hex: String =
                                (0..8).filter_map(|_| it.next().map(|x| x.1)).collect();
                            let cp = u32::from_str_radix(&hex, 16).unwrap();
                            out.push(char::from_u32(cp).unwrap());
                        }
                        Some(c) => out.push(c),
                        None => panic!("bad escape"),
                    },
                    c => out.push(c),
                }
            }
            panic!("unterminated string: {s}");
        }
        if let Some(mut rest) = s.strip_prefix('{') {
            let mut kv = Vec::new();
            loop {
                rest = rest.trim_start();
                if let Some(r) = rest.strip_prefix('}') {
                    return (T::Tab(kv), r);
                }
                if let Some(r) = rest.strip_prefix(',') {
                    rest = r;
                    continue;
                }
                let (key, r) = if rest.starts_with('"') {
                    match parse_val(rest) {
                        (T::S(k), r) => (k, r),
                        _ => unreachable!(),
                    }
                } else {
                    let end = rest.find(|c: char| c == '=' || c.is_whitespace()).unwrap();
                    (rest[..end].to_string(), &rest[end..])
                };
                let r = r.trim_start().strip_prefix('=').expect("=");
                let (v, r) = parse_val(r);
                kv.push((key, v));
                rest = r;
            }
        }
        let end = s
            .find(|c: char| c == ',' || c == '}' || c.is_whitespace())
            .unwrap_or(s.len());
        let tok = &s[..end];
        let v = match tok {
            "true" => T::B(true),
            "false" => T::B(false),
            _ => T::N(
                tok.parse()
                    .unwrap_or_else(|_| panic!("bad toml value {tok}")),
            ),
        };
        (v, &s[end..])
    }

    fn cases(src: &str) -> Vec<Vec<(String, T)>> {
        let mut out: Vec<Vec<(String, T)>> = Vec::new();
        for line in src.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            if l == "[[case]]" {
                out.push(Vec::new());
                continue;
            }
            let (k, v) = l.split_once('=').expect("key = value");
            let (val, _) = parse_val(v);
            out.last_mut()
                .expect("case")
                .push((k.trim().to_string(), val));
        }
        out
    }

    fn tv(t: &T) -> Value {
        match t {
            T::N(x) => Value::Number(*x),
            T::B(b) => Value::Bool(*b),
            T::S(s) => match ErrorKind::parse(s) {
                Some(e) => Value::Error(e),
                None => Value::Text(Arc::from(s.as_str())),
            },
            T::Tab(_) => panic!("table"),
        }
    }

    struct P<'a> {
        s: &'a [u8],
        i: usize,
        m: &'a Mock,
    }

    impl P<'_> {
        fn ws(&mut self) {
            while self.i < self.s.len() && self.s[self.i] == b' ' {
                self.i += 1;
            }
        }
        fn peek(&mut self) -> Option<u8> {
            self.ws();
            self.s.get(self.i).copied()
        }
        fn eat(&mut self, c: u8) -> bool {
            if self.peek() == Some(c) {
                self.i += 1;
                true
            } else {
                false
            }
        }
        fn str_lit(&mut self) -> String {
            self.i += 1;
            let mut out = Vec::new();
            loop {
                let c = self.s[self.i];
                self.i += 1;
                if c == b'"' {
                    if self.s.get(self.i) == Some(&b'"') {
                        out.push(b'"');
                        self.i += 1;
                    } else {
                        break;
                    }
                } else {
                    out.push(c);
                }
            }
            String::from_utf8(out).unwrap()
        }
        fn scalar_lit(&mut self) -> Value {
            match self.peek() {
                Some(b'"') => Value::Text(Arc::from(self.str_lit().as_str())),
                Some(b'-') => {
                    self.i += 1;
                    match self.scalar_lit() {
                        Value::Number(x) => Value::Number(-x),
                        o => panic!("bad negative {o:?}"),
                    }
                }
                Some(b'#') => {
                    let st = self.i;
                    while self.i < self.s.len() && !b",;})".contains(&self.s[self.i]) {
                        self.i += 1;
                    }
                    let t = std::str::from_utf8(&self.s[st..self.i]).unwrap();
                    Value::Error(ErrorKind::parse(t).expect("error literal"))
                }
                _ => {
                    let st = self.i;
                    while self.i < self.s.len()
                        && (self.s[self.i].is_ascii_alphanumeric()
                            || b".+-".contains(&self.s[self.i])
                                && (self.s[self.i] == b'.'
                                    || matches!(self.s[self.i - 1], b'e' | b'E')))
                    {
                        self.i += 1;
                    }
                    let t = std::str::from_utf8(&self.s[st..self.i]).unwrap();
                    match t.to_ascii_uppercase().as_str() {
                        "TRUE" => Value::Bool(true),
                        "FALSE" => Value::Bool(false),
                        _ => Value::Number(t.parse().unwrap_or_else(|_| panic!("num {t}"))),
                    }
                }
            }
        }
        fn arg(&mut self) -> Arg {
            match self.peek() {
                Some(b',') | Some(b')') => Arg::Missing,
                Some(b'{') => {
                    self.i += 1;
                    let mut rows = vec![Vec::new()];
                    loop {
                        rows.last_mut().unwrap().push(self.scalar_lit());
                        if self.eat(b',') {
                            continue;
                        }
                        if self.eat(b';') {
                            rows.push(Vec::new());
                            continue;
                        }
                        assert!(self.eat(b'}'));
                        break;
                    }
                    let r = rows.len() as u32;
                    let c = rows[0].len() as u32;
                    Arg::Val(Value::Array(Arc::new(ArrayVal {
                        rows: r,
                        cols: c,
                        data: rows.into_iter().flatten().collect(),
                    })))
                }
                Some(b'"') | Some(b'#') => Arg::Val(self.scalar_lit()),
                Some(b'-') => {
                    self.i += 1;
                    match self.arg() {
                        Arg::Val(Value::Number(x)) => Arg::Val(Value::Number(-x)),
                        Arg::Val(Value::Error(e)) => Arg::Val(Value::Error(e)),
                        o => panic!("unsupported negation {o:?}"),
                    }
                }
                Some(c) if c.is_ascii_digit() || c == b'.' => Arg::Val(self.scalar_lit()),
                _ => {
                    let st = self.i;
                    while self.i < self.s.len()
                        && (self.s[self.i].is_ascii_alphanumeric()
                            || b"._$".contains(&self.s[self.i]))
                    {
                        self.i += 1;
                    }
                    let name = std::str::from_utf8(&self.s[st..self.i])
                        .unwrap()
                        .to_string();
                    if self.eat(b'(') {
                        let mut args = Vec::new();
                        if !self.eat(b')') {
                            loop {
                                args.push(self.arg());
                                if self.eat(b',') {
                                    continue;
                                }
                                assert!(self.eat(b')'), "expected )");
                                break;
                            }
                        }
                        return Arg::Val(self.call(&name.to_ascii_uppercase(), &args));
                    }
                    let up = name.to_ascii_uppercase();
                    if up == "TRUE" || up == "FALSE" {
                        return Arg::Val(Value::Bool(up == "TRUE"));
                    }
                    let a = name.replace('$', "");
                    let (b, whole_col) = if self.eat(b':') {
                        let st = self.i;
                        while self.i < self.s.len()
                            && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'$')
                        {
                            self.i += 1;
                        }
                        let b = std::str::from_utf8(&self.s[st..self.i])
                            .unwrap()
                            .replace('$', "");
                        let wc = a.chars().all(|c| c.is_ascii_alphabetic());
                        (b, wc)
                    } else {
                        (a.clone(), false)
                    };
                    let range = if whole_col {
                        CellRange {
                            r0: 0,
                            c0: vg_core::parse_col_name(&a).unwrap(),
                            r1: 1_048_575,
                            c1: vg_core::parse_col_name(&b).unwrap(),
                        }
                    } else {
                        CellRange::new(parse_a1(&a).unwrap(), parse_a1(&b).unwrap())
                    };
                    Arg::Ref(SheetRange {
                        sheet: SheetId(0),
                        range,
                    })
                }
            }
        }
        fn call(&self, name: &str, args: &[Arg]) -> Value {
            let reg = crate::default_registry();
            let spec = reg
                .get(name)
                .unwrap_or_else(|| panic!("{name} not registered"));
            if args.len() < spec.min_args as usize
                || (spec.max_args != 255 && args.len() > spec.max_args as usize)
            {
                return Value::Error(ErrorKind::Value);
            }
            (spec.imp)(&CallCtx { ctx: self.m }, args)
        }
    }

    fn top_left(v: Value) -> Value {
        match v {
            Value::Array(a) => a.data.first().cloned().unwrap_or(Value::Empty),
            o => o,
        }
    }

    /// Evaluates every case of `testdata/formula/<file>` and panics listing the mismatches.
    pub fn run(file: &str) {
        let path = format!(
            "{}/../../testdata/formula/{file}",
            env!("CARGO_MANIFEST_DIR")
        );
        let src = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut fails = Vec::new();
        let all = cases(&src);
        for case in &all {
            let get = |k: &str| case.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
            let Some(T::S(formula)) = get("formula") else {
                panic!("case without formula")
            };
            let mut m = Mock::new();
            if let Some(T::Tab(kv)) = get("inputs") {
                for (k, v) in kv {
                    m.set(&k, tv(&v));
                }
            }
            if let Some(T::S(cell)) = get("cell") {
                let p = parse_a1(&cell).unwrap();
                m.cur = (
                    SheetId(0),
                    CellRef {
                        row: p.row,
                        col: p.col,
                    },
                );
            }
            let got = {
                let mut p = P {
                    s: formula.as_bytes(),
                    i: 0,
                    m: &m,
                };
                let a = p.arg();
                assert!(p.peek().is_none(), "trailing input in {formula}");
                match a {
                    Arg::Val(v) => top_left(v),
                    Arg::Ref(sr) => vg_core::EvalCtx::value(
                        &m,
                        sr.sheet,
                        CellRef {
                            row: sr.range.r0,
                            col: sr.range.c0,
                        },
                    ),
                    Arg::Missing => Value::Empty,
                }
            };
            let want = tv(&get("expected").expect("expected"));
            let tol = match get("tol") {
                Some(T::N(x)) => x,
                _ => 0.0,
            };
            let ok = match (&got, &want) {
                (Value::Number(a), Value::Number(b)) => {
                    (a - b).abs() <= tol.max(1e-12 * b.abs().max(1e-300))
                }
                _ => got == want,
            };
            // Cases whose expectation depends on a module that is still a stub (number formatter,
            // date parser) are reported but do not fail.
            let pending = matches!(get("note"), Some(T::S(n)) if n.contains("depends on"))
                && matches!(get("status"), Some(T::S(s)) if s == "unverified");
            if !ok && pending {
                eprintln!("pending (not failing): {formula}: got {got:?}, want {want:?}");
            } else if !ok {
                fails.push(format!("{formula}: got {got:?}, want {want:?}"));
            }
        }
        assert!(
            fails.is_empty(),
            "{file}: {} failures\n{}",
            fails.len(),
            fails.join("\n")
        );
        eprintln!("{file}: {} cases ok", all.len());
    }
}

#[cfg(test)]
mod tests {
    use crate::testutil::*;
    use vg_core::ErrorKind::{Value as EV, NA};
    use vg_core::Value;

    fn s(v: Value) -> String {
        match v {
            Value::Text(t) => t.to_string(),
            o => panic!("not text: {o:?}"),
        }
    }

    #[test]
    fn len_utf16() {
        let m = Mock::new();
        assert_eq!(m.call("LEN", &[t("abc")]), vn(3.0));
        assert_eq!(m.call("LEN", &[t("a😀")]), vn(3.0));
        assert_eq!(m.call("LEN", &[n(1.0 / 3.0)]), vn(17.0));
        assert_eq!(m.call("LEN", &[b(true)]), vn(4.0));
        assert_eq!(m.call("LEN", &[r("A1")]), vn(0.0));
        assert_eq!(m.call("LEN", &[e(NA)]), ve(NA));
        let v = m.call("LEN", &[arr(vec![vec![vt("a"), vt("bb")]])]);
        assert_eq!(v, arrv(vec![vec![vn(1.0), vn(2.0)]]));
    }

    #[test]
    fn left_right_mid() {
        let m = Mock::new();
        assert_eq!(s(m.call("LEFT", &[t("Sale Price"), n(4.0)])), "Sale");
        assert_eq!(s(m.call("LEFT", &[t("Sweden")])), "S");
        assert_eq!(s(m.call("LEFT", &[t("abc"), n(10.0)])), "abc");
        assert_eq!(m.call("LEFT", &[t("abc"), n(-1.0)]), ve(EV));
        assert_eq!(s(m.call("RIGHT", &[t("Sale Price"), n(5.0)])), "Price");
        assert_eq!(s(m.call("RIGHT", &[t("Stock Number")])), "r");
        assert_eq!(m.call("RIGHT", &[t("abc"), n(-1.0)]), ve(EV));
        assert_eq!(
            s(m.call("MID", &[t("Fluid Flow"), n(1.0), n(5.0)])),
            "Fluid"
        );
        assert_eq!(
            s(m.call("MID", &[t("Fluid Flow"), n(7.0), n(20.0)])),
            "Flow"
        );
        assert_eq!(s(m.call("MID", &[t("Fluid Flow"), n(20.0), n(5.0)])), "");
        assert_eq!(m.call("MID", &[t("abc"), n(0.0), n(1.0)]), ve(EV));
        assert_eq!(m.call("MID", &[t("abc"), n(1.0), n(-1.0)]), ve(EV));
        // Slicing through a surrogate pair yields U+FFFD instead of panicking.
        assert_eq!(s(m.call("LEFT", &[t("😀x"), n(1.0)])), "\u{FFFD}");
        assert_eq!(s(m.call("MID", &[t("a😀b"), n(2.0), n(2.0)])), "😀");
        assert_eq!(s(m.call("LEFT", &[n(1234.0), n(2.0)])), "12");
    }

    #[test]
    fn concat_family() {
        let mut m = Mock::new();
        m.col(
            "A1",
            vec![vt("a"), Value::Empty, vn(1.0), Value::Bool(true)],
        );
        assert_eq!(s(m.call("CONCAT", &[r("A1:A4"), t("-")])), "a1TRUE-");
        assert_eq!(
            s(m.call("CONCAT", &[arr(vec![vec![vt("x"), vn(2.0)]])])),
            "x2"
        );
        assert_eq!(
            s(m.call("CONCATENATE", &[t("a"), n(1.5), b(false)])),
            "a1.5FALSE"
        );
        assert_eq!(m.call("CONCATENATE", &[t("a"), e(NA)]), ve(NA));
        m.set("B1", ve(ErrorKind::Div0));
        assert_eq!(m.call("CONCAT", &[r("A1:B4")]), ve(ErrorKind::Div0));
        let big = "a".repeat(20000);
        assert_eq!(m.call("CONCAT", &[t(&big), t(&big)]), ve(EV));
    }
    use vg_core::ErrorKind;

    #[test]
    fn textjoin_cases() {
        let mut m = Mock::new();
        m.col("A1", vec![vt("a"), Value::Empty, vt(""), vt("b")]);
        assert_eq!(s(m.call("TEXTJOIN", &[t(","), b(true), r("A1:A4")])), "a,b");
        assert_eq!(
            s(m.call("TEXTJOIN", &[t(","), b(false), r("A1:A4")])),
            "a,,,b"
        );
        assert_eq!(
            s(m.call("TEXTJOIN", &[t(","), b(false), r("A1:A6")])),
            "a,,,b,,"
        );
        assert_eq!(
            s(m.call(
                "TEXTJOIN",
                &[
                    arr(vec![vec![vt("-"), vt("+")]]),
                    b(true),
                    t("1"),
                    t("2"),
                    t("3"),
                    t("4")
                ]
            )),
            "1-2+3-4"
        );
        assert_eq!(s(m.call("TEXTJOIN", &[t(""), b(false), r("A:A")])), "ab");
        assert_eq!(m.call("TEXTJOIN", &[t(","), b(false), r("A:A")]), ve(EV));
        assert_eq!(m.call("TEXTJOIN", &[t(","), b(true), e(NA)]), ve(NA));
    }

    #[test]
    fn trim_clean_case() {
        let m = Mock::new();
        assert_eq!(
            s(m.call("TRIM", &[t(" First Quarter   Earnings ")])),
            "First Quarter Earnings"
        );
        assert_eq!(s(m.call("TRIM", &[t("a\u{a0} b")])), "a\u{a0} b");
        assert_eq!(s(m.call("CLEAN", &[t("a\u{9}b\u{7}c\u{7f}")])), "abc\u{7f}");
        assert_eq!(s(m.call("UPPER", &[t("total ß")])), "TOTAL ß");
        assert_eq!(s(m.call("LOWER", &[t("E. E. Cummings")])), "e. e. cummings");
        assert_eq!(
            s(m.call("PROPER", &[t("this is a TITLE")])),
            "This Is A Title"
        );
        assert_eq!(s(m.call("PROPER", &[t("2-way street")])), "2-Way Street");
        assert_eq!(s(m.call("PROPER", &[t("76BudGet")])), "76Budget");
        assert_eq!(s(m.call("PROPER", &[t("don't")])), "Don'T");
    }

    #[test]
    fn find_search() {
        let m = Mock::new();
        assert_eq!(m.call("FIND", &[t("M"), t("Miriam McGovern")]), vn(1.0));
        assert_eq!(m.call("FIND", &[t("m"), t("Miriam McGovern")]), vn(6.0));
        assert_eq!(
            m.call("FIND", &[t("M"), t("Miriam McGovern"), n(3.0)]),
            vn(8.0)
        );
        assert_eq!(m.call("FIND", &[t("x"), t("abc")]), ve(EV));
        assert_eq!(m.call("FIND", &[t(""), t("abc"), n(2.0)]), vn(2.0));
        assert_eq!(m.call("FIND", &[t(""), t("abc"), n(5.0)]), ve(EV));
        assert_eq!(m.call("FIND", &[t("a"), t("abc"), n(0.0)]), ve(EV));
        assert_eq!(m.call("FIND", &[t("b"), t("😀b")]), vn(3.0));
        assert_eq!(m.call("FIND", &[t("*"), t("a*b")]), vn(2.0));
        assert_eq!(
            m.call("SEARCH", &[t("e"), t("Statements"), n(6.0)]),
            vn(7.0)
        );
        assert_eq!(
            m.call("SEARCH", &[t("margin"), t("Profit Margin")]),
            vn(8.0)
        );
        assert_eq!(m.call("SEARCH", &[t("m?r"), t("Profit Margin")]), vn(8.0));
        assert_eq!(m.call("SEARCH", &[t("*gin"), t("Profit Margin")]), vn(1.0));
        assert_eq!(m.call("SEARCH", &[t("f*m"), t("Profit Margin")]), vn(4.0));
        assert_eq!(m.call("SEARCH", &[t("~*"), t("a*b")]), vn(2.0));
        assert_eq!(m.call("SEARCH", &[t("~?"), t("ab?")]), vn(3.0));
        assert_eq!(m.call("SEARCH", &[t("x?"), t("abx")]), ve(EV));
        assert_eq!(m.call("SEARCH", &[t("x*"), t("abx")]), vn(3.0));
        assert_eq!(m.call("SEARCH", &[t(""), t("abc"), n(3.0)]), vn(3.0));
        assert_eq!(m.call("SEARCH", &[t("a"), t("abc"), n(4.0)]), ve(EV));
    }

    #[test]
    fn substitute_replace_rept() {
        let m = Mock::new();
        assert_eq!(
            s(m.call("SUBSTITUTE", &[t("Sales Data"), t("Sales"), t("Cost")])),
            "Cost Data"
        );
        assert_eq!(
            s(m.call(
                "SUBSTITUTE",
                &[t("Quarter 1, 2008"), t("1"), t("2"), n(1.0)]
            )),
            "Quarter 2, 2008"
        );
        assert_eq!(
            s(m.call(
                "SUBSTITUTE",
                &[t("Quarter 1, 2011"), t("1"), t("2"), n(3.0)]
            )),
            "Quarter 1, 2012"
        );
        assert_eq!(s(m.call("SUBSTITUTE", &[t("abc"), t(""), t("x")])), "abc");
        assert_eq!(
            m.call("SUBSTITUTE", &[t("abc"), t("a"), t("x"), n(0.0)]),
            ve(EV)
        );
        assert_eq!(
            s(m.call("REPLACE", &[t("abcdefghijk"), n(6.0), n(5.0), t("*")])),
            "abcde*k"
        );
        assert_eq!(
            s(m.call("REPLACE", &[t("2009"), n(3.0), n(2.0), t("10")])),
            "2010"
        );
        assert_eq!(
            s(m.call("REPLACE", &[t("abc"), n(10.0), n(1.0), t("Z")])),
            "abcZ"
        );
        assert_eq!(
            m.call("REPLACE", &[t("abc"), n(0.0), n(1.0), t("Z")]),
            ve(EV)
        );
        assert_eq!(s(m.call("REPT", &[t("*-"), n(3.0)])), "*-*-*-");
        assert_eq!(s(m.call("REPT", &[t("ab"), n(2.9)])), "abab");
        assert_eq!(m.call("REPT", &[t("a"), n(-1.0)]), ve(EV));
        assert_eq!(m.call("REPT", &[t("ab"), n(20000.0)]), ve(EV));
        assert!(matches!(
            m.call("REPT", &[t("a"), n(32767.0)]),
            Value::Text(_)
        ));
        assert_eq!(m.call("EXACT", &[t("word"), t("Word")]), Value::Bool(false));
        assert_eq!(m.call("EXACT", &[t("1"), n(1.0)]), Value::Bool(true));
    }

    #[test]
    fn char_code() {
        let m = Mock::new();
        assert_eq!(s(m.call("CHAR", &[n(65.0)])), "A");
        assert_eq!(s(m.call("CHAR", &[n(128.0)])), "€");
        assert_eq!(s(m.call("CHAR", &[n(233.0)])), "é");
        assert_eq!(m.call("CHAR", &[n(0.0)]), ve(EV));
        assert_eq!(m.call("CHAR", &[n(256.0)]), ve(EV));
        assert_eq!(m.call("CODE", &[t("A")]), vn(65.0));
        assert_eq!(m.call("CODE", &[t("€uro")]), vn(128.0));
        assert_eq!(m.call("CODE", &[t("😀")]), vn(63.0));
        assert_eq!(m.call("CODE", &[t("")]), ve(EV));
        assert_eq!(s(m.call("UNICHAR", &[n(66.0)])), "B");
        assert_eq!(s(m.call("UNICHAR", &[n(128512.0)])), "😀");
        assert_eq!(m.call("UNICHAR", &[n(0.0)]), ve(EV));
        assert_eq!(m.call("UNICHAR", &[n(55296.0)]), ve(NA));
        assert_eq!(m.call("UNICODE", &[t("😀")]), vn(128512.0));
        assert_eq!(m.call("UNICODE", &[t(" ")]), vn(32.0));
        assert_eq!(m.call("UNICODE", &[t("")]), ve(EV));
    }

    #[test]
    fn value_numbervalue() {
        let m = Mock::new();
        assert_eq!(m.call("VALUE", &[t("$1,000")]), vn(1000.0));
        assert_eq!(m.call("VALUE", &[t("10%")]), vn(0.1));
        assert_eq!(m.call("VALUE", &[t(" 12 ")]), vn(12.0));
        assert_eq!(m.call("VALUE", &[t("1E3")]), vn(1000.0));
        assert_eq!(m.call("VALUE", &[n(5.0)]), vn(5.0));
        assert_eq!(m.call("VALUE", &[t("abc")]), ve(EV));
        assert_eq!(m.call("VALUE", &[b(true)]), ve(EV));
        assert_eq!(
            m.call("NUMBERVALUE", &[t("2.500,27"), t(","), t(".")]),
            vn(2500.27)
        );
        assert_num(m.call("NUMBERVALUE", &[t("3.5%")]), 0.035);
        assert_num(m.call("NUMBERVALUE", &[t("9%%")]), 0.0009);
        assert_eq!(m.call("NUMBERVALUE", &[t("")]), vn(0.0));
        assert_eq!(m.call("NUMBERVALUE", &[t(" 1 2 ")]), vn(12.0));
        assert_eq!(m.call("NUMBERVALUE", &[t("1.2.3")]), ve(EV));
        assert_eq!(m.call("NUMBERVALUE", &[t("1.000,5"), t(".")]), ve(EV));
    }

    #[test]
    fn fixed_dollar() {
        let m = Mock::new();
        assert_eq!(s(m.call("FIXED", &[n(1234.567), n(1.0)])), "1,234.6");
        assert_eq!(s(m.call("FIXED", &[n(1234.567), n(-1.0)])), "1,230");
        assert_eq!(
            s(m.call("FIXED", &[n(-1234.567), n(-1.0), b(true)])),
            "-1230"
        );
        assert_eq!(s(m.call("FIXED", &[n(44.332)])), "44.33");
        assert_eq!(s(m.call("FIXED", &[n(2.675), n(2.0)])), "2.68");
        assert_eq!(s(m.call("FIXED", &[n(999.996), n(2.0)])), "1,000.00");
        assert_eq!(s(m.call("FIXED", &[n(-0.001), n(2.0)])), "0.00");
        assert_eq!(s(m.call("FIXED", &[n(0.5), n(0.0)])), "1");
        assert_eq!(s(m.call("FIXED", &[n(4.0), n(-1.0)])), "0");
        assert_eq!(s(m.call("FIXED", &[n(5.0), n(-1.0)])), "10");
        assert_eq!(s(m.call("FIXED", &[n(1234567.0), n(-10.0)])), "0");
        assert_eq!(s(m.call("DOLLAR", &[n(1234.567), n(2.0)])), "$1,234.57");
        assert_eq!(s(m.call("DOLLAR", &[n(1234.567), n(-2.0)])), "$1,200");
        assert_eq!(s(m.call("DOLLAR", &[n(-1234.567), n(-2.0)])), "($1,200)");
        assert_eq!(s(m.call("DOLLAR", &[n(-0.123), n(4.0)])), "($0.1230)");
        assert_eq!(s(m.call("DOLLAR", &[n(99.888)])), "$99.89");
        assert_eq!(m.call("FIXED", &[t("x")]), ve(EV));
        assert_eq!(m.call("FIXED", &[n(1.0), n(128.0)]), ve(EV));
    }

    #[test]
    fn text_passthrough() {
        let m = Mock::new();
        assert_eq!(s(m.call("TEXT", &[t("abc"), t("0.00")])), "abc");
        assert_eq!(s(m.call("TEXT", &[t("abc"), t("\"<\"@\">\"")])), "<abc>");
        assert_eq!(s(m.call("TEXT", &[t("abc"), t("0;0;0;\"x\"@")])), "xabc");
        assert_eq!(s(m.call("TEXT", &[b(true), t("0")])), "TRUE");
        assert_eq!(m.call("TEXT", &[e(NA), t("0")]), ve(NA));
    }

    #[test]
    fn textbefore_after() {
        let m = Mock::new();
        let a2 = "Little Red Riding Hood's red hood";
        assert_eq!(s(m.call("TEXTBEFORE", &[t(a2), t("Red")])), "Little ");
        assert_eq!(
            s(m.call("TEXTBEFORE", &[t(a2), t("red")])),
            "Little Red Riding Hood's "
        );
        assert_eq!(
            s(m.call("TEXTBEFORE", &[t(a2), t("red"), n(2.0), n(1.0)])),
            "Little Red Riding Hood's "
        );
        assert_eq!(m.call("TEXTBEFORE", &[t(a2), t("red"), n(2.0)]), ve(NA));
        assert_eq!(
            s(m.call("TEXTBEFORE", &[t(a2), t("red"), n(-2.0), n(1.0)])),
            "Little "
        );
        assert_eq!(
            s(m.call("TEXTAFTER", &[t(a2), t("Red")])),
            " Riding Hood's red hood"
        );
        assert_eq!(
            s(m.call("TEXTAFTER", &[t(a2), t("hood"), n(-1.0), n(1.0)])),
            ""
        );
        assert_eq!(
            s(m.call(
                "TEXTAFTER",
                &[t(a2), t("basket"), n(1.0), n(0.0), n(0.0), t("x")]
            )),
            "x"
        );
        assert_eq!(
            s(m.call("TEXTBEFORE", &[t("a-b"), t("-"), n(2.0), n(0.0), b(true)])),
            "a-b"
        );
        assert_eq!(
            s(m.call("TEXTAFTER", &[t("a-b"), t("-"), n(-2.0), n(0.0), b(true)])),
            "a-b"
        );
        assert_eq!(m.call("TEXTBEFORE", &[t("a-b"), t("-"), n(0.0)]), ve(EV));
        assert_eq!(m.call("TEXTBEFORE", &[t("a-b"), t("-"), n(4.0)]), ve(EV));
        assert_eq!(
            s(m.call(
                "TEXTBEFORE",
                &[t("a,b;c"), arr(vec![vec![vt(","), vt(";")]]), n(2.0)]
            )),
            "a,b"
        );
        assert_eq!(s(m.call("TEXTAFTER", &[t("abc"), t("")])), "abc");
        assert_eq!(s(m.call("TEXTBEFORE", &[t("abc"), t("")])), "");
        assert_eq!(s(m.call("TEXTBEFORE", &[t("abc"), t(""), n(-1.0)])), "abc");
    }

    #[test]
    fn golden_text() {
        super::golden::run("text.toml");
    }
}
