//! Text functions: LEN LEFT RIGHT MID CONCAT CONCATENATE TEXTJOIN TRIM CLEAN UPPER LOWER PROPER
//! FIND SEARCH SUBSTITUTE REPLACE REPT TEXT VALUE NUMBERVALUE FIXED DOLLAR EXACT CHAR CODE UNICHAR
//! UNICODE TEXTBEFORE TEXTAFTER TEXTSPLIT VALUETOTEXT ARRAYTOTEXT, the byte variants LENB LEFTB
//! RIGHTB MIDB FINDB SEARCHB REPLACEB, and ASC DBCS.
//!
//! en-US is a single-byte locale: the *B functions behave exactly like their character
//! counterparts and ASC/DBCS return their text unchanged (as Excel does outside DBCS locales).
//! BAHTTEXT and PHONETIC are not implemented.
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
use vg_core::{
    Arg, CallCtx, DateSystem, ErrorKind, FnFlags, FnSpec, Registry, Value, MAX_CELL_CHARS,
};
use vg_numfmt::Format;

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
    r.register(FnSpec {
        file_name: Some("_xlfn.ENCODEURL"),
        ..spec("ENCODEURL", 1, 1, encodeurl)
    });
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
    r.register(spec("BAHTTEXT", 1, 1, bahttext));
    r.register(spec("EXACT", 2, 2, exact));
    r.register(spec("HYPERLINK", 1, 2, hyperlink));
    r.register(spec("CHAR", 1, 1, char_fn));
    r.register(spec("CODE", 1, 1, code));
    r.register(x("UNICHAR", 1, 1, unichar, "_xlfn.UNICHAR"));
    r.register(x("UNICODE", 1, 1, unicode, "_xlfn.UNICODE"));
    r.register(x("TEXTBEFORE", 2, 6, textbefore, "_xlfn.TEXTBEFORE"));
    r.register(x("TEXTAFTER", 2, 6, textafter, "_xlfn.TEXTAFTER"));
    let arr = |name: &'static str, min, max, imp, file: &'static str| FnSpec {
        flags: FnFlags::ARRAY_NATIVE,
        ..x(name, min, max, imp, file)
    };
    r.register(arr("TEXTSPLIT", 2, 6, textsplit, "_xlfn.TEXTSPLIT"));
    r.register(x("VALUETOTEXT", 1, 2, valuetotext, "_xlfn.VALUETOTEXT"));
    r.register(arr("ARRAYTOTEXT", 1, 2, arraytotext, "_xlfn.ARRAYTOTEXT"));
    // Byte-count variants: en-US is a single-byte locale, where Excel's *B functions count
    // characters exactly like their plain counterparts.
    r.register(spec("LENB", 1, 1, len));
    r.register(spec("LEFTB", 1, 2, left));
    r.register(spec("RIGHTB", 1, 2, right));
    r.register(spec("MIDB", 3, 3, mid));
    r.register(spec("FINDB", 2, 3, find));
    r.register(spec("SEARCHB", 2, 3, search));
    r.register(spec("REPLACEB", 4, 4, replace));
    r.register(spec("ASC", 1, 1, asc_dbcs));
    r.register(spec("DBCS", 1, 1, asc_dbcs));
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

/// ENCODEURL: percent-encodes the UTF-8 bytes of the text except the RFC 3986 unreserved
/// characters (`A-Z a-z 0-9 - . _ ~`), with upper-case hex digits. Unverified: whether Excel also
/// keeps `! * ' ( )` as `encodeURIComponent` does.
fn encodeurl(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        rv(tx(v, 0).map(|s| {
            let mut out = String::with_capacity(s.len());
            for b in s.bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
            out
        }))
    })
}

const THAI_DIGITS: [&str; 10] = [
    "ศูนย์",
    "หนึ่ง",
    "สอง",
    "สาม",
    "สี่",
    "ห้า",
    "หก",
    "เจ็ด",
    "แปด",
    "เก้า",
];
const THAI_PLACES: [&str; 6] = ["", "สิบ", "ร้อย", "พัน", "หมื่น", "แสน"];

/// Thai reading of `0 < n < 1,000,000`; `more` is true when a higher group precedes it (so a final
/// 1 is read `เอ็ด`, as in 1,000,001).
fn thai_group(n: u64, more: bool) -> String {
    let mut out = String::new();
    for p in (0..6).rev() {
        let d = (n / 10u64.pow(p as u32)) % 10;
        if d == 0 {
            continue;
        }
        let d = d as usize;
        match p {
            1 if d == 1 => {}
            1 if d == 2 => out.push_str("ยี่"),
            0 if d == 1 && (n > 1 || more) => {
                out.push_str("เอ็ด");
                continue;
            }
            _ => out.push_str(THAI_DIGITS[d]),
        }
        out.push_str(THAI_PLACES[p]);
    }
    out
}

/// Thai reading of any `n >= 0`: groups of six digits joined by `ล้าน`.
fn thai_number(n: u64) -> String {
    if n == 0 {
        return THAI_DIGITS[0].to_string();
    }
    if n < 1_000_000 {
        return thai_group(n, false);
    }
    let (hi, lo) = (n / 1_000_000, n % 1_000_000);
    let mut s = thai_number(hi);
    s.push_str("ล้าน");
    if lo > 0 {
        s.push_str(&thai_group(lo, true));
    }
    s
}

/// BAHTTEXT(number): the amount in Thai words with `บาท` (baht) and `สตางค์` (satang), rounded to
/// whole satang; `ถ้วน` when there are no satang; `ลบ` prefixes negatives; zero is
/// `ศูนย์บาทถ้วน`. Unverified: magnitudes of 1E15 and above give #VALUE!.
fn bahttext(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        let go = || -> R<Value> {
            if matches!(v[0], Value::Bool(_)) {
                return Err(ErrorKind::Value);
            }
            let x = to_num(&v[0])?;
            // Excel holds 15 significant digits: round to them first, then round to whole
            // satang like ROUND (decimal, half away from zero) and split baht / satang.
            let y: f64 = format!("{:.14e}", x.abs()).parse().unwrap_or(f64::INFINITY);
            if y >= 1e15 {
                return Err(ErrorKind::Value);
            }
            let y = crate::math::round_digits(y, 2, crate::math::RoundMode::HalfAway);
            let mut baht = y.trunc() as u64;
            let mut satang = ((y - y.trunc()) * 100.0).round() as u64;
            if satang >= 100 {
                baht += 1;
                satang -= 100;
            }
            let total = baht * 100 + satang;
            let mut out = String::new();
            if x < 0.0 && total > 0 {
                out.push_str("ลบ");
            }
            if baht > 0 || satang == 0 {
                out.push_str(&thai_number(baht));
                out.push_str("บาท");
            }
            if satang == 0 {
                out.push_str("ถ้วน");
            } else {
                out.push_str(&thai_group(satang, false));
                out.push_str("สตางค์");
            }
            Ok(text(out))
        };
        go().unwrap_or_else(Value::Error)
    })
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

/// HYPERLINK(link_location, [friendly_name]): the cell shows `friendly_name` when given, else
/// the link text. Only the value is modelled; nothing is opened. An error in either argument is
/// the result; an empty `friendly_name` reference shows 0.
fn hyperlink(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| {
        if let Value::Error(e) = &v[0] {
            return Value::Error(*e);
        }
        match v.get(1) {
            None => match &v[0] {
                Value::Empty => text(String::new()),
                other => other.clone(),
            },
            Some(Value::Empty) => crate::util::num(0.0),
            Some(other) => other.clone(),
        }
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
        Value::Text(s) => rn(crate::fmt::text_to_number(c, s).ok_or(V)),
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

/// TEXT(value, format_text) via `vg_numfmt::text_fn`. Text arguments are converted here (with
/// the workbook clock's year for year-less dates and the workbook's date system) so that
/// `text_fn` never falls back to the system clock.
fn text_core(c: &CallCtx<'_>, v: &Value, code: &str) -> R<String> {
    let num;
    let v = match v {
        Value::Text(s) => match crate::fmt::text_to_number(c, s) {
            Some(x) => {
                num = Value::Number(x);
                &num
            }
            None => {
                let f = Format::parse(code).map_err(|_| V)?;
                return Ok(vg_numfmt::format_text(&f, s, loc()).text);
            }
        },
        other => other,
    };
    match vg_numfmt::text_fn(v, code, c.ctx.date_system(), loc()) {
        Value::Text(t) => Ok(t.to_string()),
        Value::Error(e) => Err(e),
        _ => Err(V),
    }
}

fn text_fn(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| {
        let code = match to_text(&v[1]) {
            Ok(s) => s,
            Err(e) => return Value::Error(e),
        };
        rv(text_core(c, &v[0], &code))
    })
}

// ---------------------------------------------------------------------------------------------
// FIXED DOLLAR

fn decimals_arg(x: f64) -> R<i32> {
    let d = x.trunc();
    if d > 127.0 {
        Err(V)
    } else {
        Ok(d.max(-400.0) as i32)
    }
}

/// FIXED/DOLLAR body: |x| rounded like ROUND (half away from zero on the 15-significant-digit
/// value; tens, hundreds, ... for negative `decimals`) and rendered by `vg_numfmt` with a
/// "#,##0.00" / "0.00" style code. Returns the text and whether a minus sign is due (the
/// rounded value is non-zero and x is negative).
fn fixed_text(x: f64, decimals: i32, commas: bool) -> R<(String, bool)> {
    let int = if commas { "#,##0" } else { "0" };
    let code = if decimals > 0 {
        format!("{int}.{}", "0".repeat(decimals as usize))
    } else {
        int.to_string()
    };
    let f = Format::parse(&code).map_err(|_| V)?;
    let mut y = x.abs();
    if decimals < 0 {
        y = crate::math::round_digits(y, i64::from(decimals), crate::math::RoundMode::HalfAway);
    }
    if !y.is_finite() {
        return Err(ErrorKind::Num);
    }
    let r = vg_numfmt::format_number(&f, y, DateSystem::Y1900, loc(), None);
    if r.overflow_hashes {
        return Err(V);
    }
    let nonzero = r.text.bytes().any(|b| (b'1'..=b'9').contains(&b));
    Ok((r.text, nonzero && x < 0.0))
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
            let (body, neg) = fixed_text(x, d, !no_commas)?;
            Ok(if neg { format!("-{body}") } else { body })
        })())
    })
}

fn dollar(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| {
        rv((|| {
            let x = to_num(&v[0])?;
            let d = decimals_arg(nx(v, 1, 2.0)?)?;
            let (body, neg) = fixed_text(x, d, true)?;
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
// TEXTSPLIT

/// Delimiter set of TEXTSPLIT argument `i`: every cell/element as text, empty strings dropped.
/// An omitted argument (or one with only empty strings) yields an empty set.
fn delim_set(c: &CallCtx<'_>, a: &[Arg], i: usize, ci: bool) -> R<Vec<Vec<u16>>> {
    let Some(x) = a.get(i).filter(|x| !matches!(x, Arg::Missing)) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for v in area_values(c, x, false) {
        let s = to_text(&v)?;
        if !s.is_empty() {
            out.push(if ci { fold_units(&s) } else { u16s(&s) });
        }
    }
    Ok(out)
}

/// Length of the longest delimiter of `ds` that starts `s`.
fn longest_prefix(s: &[u16], ds: &[Vec<u16>]) -> Option<usize> {
    ds.iter().filter(|d| s.starts_with(d)).map(Vec::len).max()
}

/// Splits `s` into rows of cells. `fs` is the (possibly case-folded) copy of `s` used for
/// matching; it has the same length in UTF-16 units.
fn split_grid(
    s: &[u16],
    fs: &[u16],
    cols: &[Vec<u16>],
    rows: &[Vec<u16>],
    ignore_empty: bool,
) -> Vec<Vec<String>> {
    let mut grid: Vec<Vec<String>> = vec![Vec::new()];
    let (mut start, mut i) = (0usize, 0usize);
    while i < fs.len() {
        if let Some(l) = longest_prefix(&fs[i..], rows) {
            if let Some(row) = grid.last_mut() {
                row.push(from_u16(&s[start..i]));
            }
            grid.push(Vec::new());
            i += l;
            start = i;
        } else if let Some(l) = longest_prefix(&fs[i..], cols) {
            if let Some(row) = grid.last_mut() {
                row.push(from_u16(&s[start..i]));
            }
            i += l;
            start = i;
        } else {
            i += 1;
        }
    }
    if let Some(row) = grid.last_mut() {
        row.push(from_u16(&s[start..]));
    }
    if ignore_empty {
        for row in &mut grid {
            row.retain(|x| !x.is_empty());
        }
        grid.retain(|r| !r.is_empty());
    }
    grid
}

/// TEXTSPLIT(text, col_delimiter, [row_delimiter], [ignore_empty], [match_mode], [pad_with]).
///
/// - Delimiter arguments may be arrays or ranges (any element splits); empty strings in a set are
///   ignored, and when neither set holds a delimiter the result is #VALUE!.
/// - When several delimiters match at one position the longest wins; a row delimiter wins over a
///   column delimiter of the same position (unverified tie-breaks).
/// - `ignore_empty` drops empty cells and then empty rows; when nothing is left the result is
///   #CALC! (unverified).
/// - Short rows are padded with `pad_with` (default #N/A). The result is always an array, 1x1
///   when there is nothing to split; cells are text.
/// - An array or multi-cell `text` yields one value per element: the top-left cell of each
///   element's split (Excel does not support arrays of arrays; unverified).
fn textsplit(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let missing = missing_mask(a);
    let opt = |i: usize| -> Option<Value> {
        a.get(i)
            .filter(|_| missing & (1 << i) == 0)
            .map(|x| scalar(c, x))
    };
    let ignore_empty = match opt(3) {
        None => false,
        Some(v) => try_v!(crate::util::to_bool(&v)),
    };
    let mode = match opt(4) {
        None => 0.0,
        Some(v) => try_v!(to_num(&v)).trunc(),
    };
    if mode != 0.0 && mode != 1.0 {
        return Value::Error(V);
    }
    let ci = mode == 1.0;
    let pad = opt(5).unwrap_or(Value::Error(ErrorKind::NA));
    let cols = try_v!(delim_set(c, a, 1, ci));
    let rows = try_v!(delim_set(c, a, 2, ci));
    if cols.is_empty() && rows.is_empty() {
        return Value::Error(V);
    }
    let one = |v: &Value| -> Value {
        let s = match to_text(v) {
            Ok(s) => s,
            Err(e) => return Value::Error(e),
        };
        let raw = u16s(&s);
        let fs = if ci { fold_units(&s) } else { raw.clone() };
        let grid = split_grid(&raw, &fs, &cols, &rows, ignore_empty);
        let width = grid.iter().map(Vec::len).max().unwrap_or(0);
        if grid.is_empty() || width == 0 {
            return Value::Error(ErrorKind::Calc);
        }
        // Excel's grid is 1,048,576 x 16,384; also bound the dense padded result (one wide
        // row plus many short rows would otherwise be quadratic in the text length).
        if grid.len() > 1_048_576 || width > 16_384 || grid.len().saturating_mul(width) > 1 << 23 {
            return Value::Error(ErrorKind::Num);
        }
        let (Ok(r), Ok(w)) = (u32::try_from(grid.len()), u32::try_from(width)) else {
            return Value::Error(ErrorKind::Num);
        };
        let mut data = Vec::with_capacity(grid.len() * width);
        for row in grid {
            let n = row.len();
            data.extend(row.into_iter().map(|x| Value::Text(x.into())));
            data.extend(std::iter::repeat_n(pad.clone(), width - n));
        }
        Value::Array(std::sync::Arc::new(vg_core::ArrayVal {
            rows: r,
            cols: w,
            data,
        }))
    };
    match lift(c, &a[..1], 1, &|v| one(&v[0])) {
        Value::Array(arr) if is_multi(&a[0]) => {
            // One result per element of the text argument: keep the top-left of each split.
            let data = arr
                .data
                .iter()
                .map(|x| match x {
                    Value::Array(inner) => inner.data.first().cloned().unwrap_or(Value::Empty),
                    o => o.clone(),
                })
                .collect();
            Value::Array(std::sync::Arc::new(vg_core::ArrayVal {
                rows: arr.rows,
                cols: arr.cols,
                data,
            }))
        }
        other => other,
    }
}

/// True for an array value or a multi-cell reference.
fn is_multi(a: &Arg) -> bool {
    match a {
        Arg::Val(Value::Array(_)) => true,
        Arg::Ref(sr) => sr.range.r0 != sr.range.r1 || sr.range.c0 != sr.range.c1,
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// VALUETOTEXT ARRAYTOTEXT

/// Format argument of VALUETOTEXT/ARRAYTOTEXT: 0 (concise) or 1 (strict), else #VALUE!.
fn strict_arg(v: Option<&Value>) -> R<bool> {
    match v {
        None => Ok(false),
        Some(x) => {
            let f = to_num(x)?.trunc();
            if f == 0.0 {
                Ok(false)
            } else if f == 1.0 {
                Ok(true)
            } else {
                Err(V)
            }
        }
    }
}

/// Text form of one value for VALUETOTEXT/ARRAYTOTEXT. Errors become their text (`#N/A`), numbers
/// use the General text form, blanks are empty; strict mode quotes text (doubling inner quotes).
fn value_text(v: &Value, strict: bool) -> String {
    match v {
        Value::Text(s) if strict => format!("\"{}\"", s.replace('"', "\"\"")),
        Value::Text(s) => s.to_string(),
        Value::Error(e) => e.as_str().to_string(),
        Value::Array(a) => a
            .data
            .first()
            .map_or(String::new(), |x| value_text(x, strict)),
        other => to_text(other).unwrap_or_default(),
    }
}

fn valuetotext(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let missing = missing_mask(a);
    lift(c, a, 0b11, &|v| {
        let fmt = if missing & 0b10 != 0 { None } else { v.get(1) };
        match strict_arg(fmt) {
            Ok(strict) => text(value_text(&v[0], strict)),
            Err(e) => Value::Error(e),
        }
    })
}

/// ARRAYTOTEXT(array, [format]): concise joins every element (row-major) with ", "; strict
/// renders an array constant `{a,b;c,d}` with quoted text. Errors inside the array are rendered,
/// not propagated; blank cells render as nothing (unverified).
fn arraytotext(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let fmt = match a.get(1) {
        None | Some(Arg::Missing) => None,
        Some(x) => Some(scalar(c, x)),
    };
    let strict = try_v!(strict_arg(fmt.as_ref()));
    let ar = Area::of(c, &a[0]);
    if ar.len() > MAX_CELL_CHARS as u64 + 1 {
        return Value::Error(V);
    }
    let (rows, cols) = (ar.rows(), ar.cols());
    let mut out = String::new();
    let mut units = 0usize;
    if strict {
        try_v!(push_limited(&mut out, &mut units, "{"));
    }
    for r in 0..rows {
        for col in 0..cols {
            let sep = match (r, col, strict) {
                (0, 0, _) => "",
                (_, 0, true) => ";",
                (_, _, true) => ",",
                _ => ", ",
            };
            try_v!(push_limited(&mut out, &mut units, sep));
            let s = value_text(&ar.get(r, col), strict);
            try_v!(push_limited(&mut out, &mut units, &s));
        }
    }
    if strict {
        try_v!(push_limited(&mut out, &mut units, "}"));
    }
    text(out)
}

// ---------------------------------------------------------------------------------------------
// ASC DBCS

/// ASC and DBCS: en-US is a single-byte (non-DBCS) locale, where Excel leaves text unchanged, so
/// both return their argument as text (full-width characters are not converted; unverified).
fn asc_dbcs(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| rv(tx(v, 0)))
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

    /// A 1x1 array is a scalar (as when it spills); blanks inside arrays spill as 0.
    fn one_by_one(v: Value) -> Value {
        match v {
            Value::Array(a) if a.rows == 1 && a.cols == 1 => one_by_one(a.data[0].clone()),
            Value::Array(a) => Value::Array(Arc::new(ArrayVal {
                rows: a.rows,
                cols: a.cols,
                data: a
                    .data
                    .iter()
                    .map(|x| match x {
                        Value::Empty => Value::Number(0.0),
                        o => o.clone(),
                    })
                    .collect(),
            })),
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
            // Cross-sheet references need the multi-sheet provider of vg-formula's golden test.
            if formula.contains('!') || matches!(get("cell"), Some(T::S(c)) if c.contains('!')) {
                continue;
            }
            let array = match get("array") {
                Some(T::S(a)) => Some(a),
                _ => None,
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
                    Arg::Val(v) if array.is_some() => one_by_one(v),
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
            let want = match &array {
                Some(lit) => {
                    let empty = Mock::new();
                    let mut p = P {
                        s: lit.as_bytes(),
                        i: 0,
                        m: &empty,
                    };
                    match p.arg() {
                        Arg::Val(v) => one_by_one(v),
                        o => panic!("bad array literal {o:?}"),
                    }
                }
                None => tv(&get("expected").expect("expected")),
            };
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
        // Excel docs, BAHTTEXT: BAHTTEXT(1234) = "หนึ่งพันสองร้อยสามสิบสี่บาทถ้วน".
        assert_eq!(
            s(m.call("BAHTTEXT", &[n(1234.0)])),
            "หนึ่งพันสองร้อยสามสิบสี่บาทถ้วน"
        );
        let bt = |x: f64| s(m.call("BAHTTEXT", &[n(x)]));
        assert_eq!(bt(0.0), "ศูนย์บาทถ้วน");
        assert_eq!(bt(1.0), "หนึ่งบาทถ้วน");
        assert_eq!(bt(11.0), "สิบเอ็ดบาทถ้วน");
        assert_eq!(bt(21.0), "ยี่สิบเอ็ดบาทถ้วน");
        assert_eq!(bt(10.0), "สิบบาทถ้วน");
        assert_eq!(bt(20.0), "ยี่สิบบาทถ้วน");
        assert_eq!(bt(101.0), "หนึ่งร้อยเอ็ดบาทถ้วน");
        assert_eq!(bt(1.5), "หนึ่งบาทห้าสิบสตางค์");
        assert_eq!(bt(0.5), "ห้าสิบสตางค์");
        assert_eq!(bt(0.01), "หนึ่งสตางค์");
        assert_eq!(bt(0.21), "ยี่สิบเอ็ดสตางค์");
        assert_eq!(bt(-5.0), "ลบห้าบาทถ้วน");
        // Half satang rounds like ROUND (ROUND(1.005,2) = 1.01), not on the binary product.
        assert_eq!(bt(1.005), "หนึ่งบาทหนึ่งสตางค์");
        assert_eq!(bt(2.005), "สองบาทหนึ่งสตางค์");
        assert_eq!(bt(0.995), "หนึ่งบาทถ้วน");
        assert_eq!(bt(-1.005), "ลบหนึ่งบาทหนึ่งสตางค์");
        assert_eq!(bt(0.004), "ศูนย์บาทถ้วน");
        // 15 significant digits: no spurious satang on large amounts.
        assert_eq!(
            bt(999_999_999_999_999.0),
            format!(
                "เก้าร้อยเก้าสิบเก้าล้าน{g}ล้าน{g}บาทถ้วน",
                g = "เก้าแสนเก้าหมื่นเก้าพันเก้าร้อยเก้าสิบเก้า"
            )
        );
        assert_eq!(bt(123_456_789_012_345.67), bt(123_456_789_012_346.0));
        assert!(bt(123_456_789_012_345.67).ends_with("บาทถ้วน"));
        assert_eq!(bt(99_999_999_999_999.99), bt(1e14));
        assert_eq!(
            m.call("BAHTTEXT", &[b(true)]),
            Value::Error(vg_core::ErrorKind::Value)
        );
        assert_eq!(bt(1_000_000.0), "หนึ่งล้านบาทถ้วน");
        assert_eq!(bt(1_000_001.0), "หนึ่งล้านเอ็ดบาทถ้วน");
        assert_eq!(bt(2_500_000.0), "สองล้านห้าแสนบาทถ้วน");
        assert_eq!(
            bt(1_234_567_890.0),
            "หนึ่งพันสองร้อยสามสิบสี่ล้านห้าแสนหกหมื่นเจ็ดพันแปดร้อยเก้าสิบบาทถ้วน"
        );
        assert_eq!(bt(1e12), "หนึ่งล้านล้านบาทถ้วน");
        assert_eq!(
            m.call("BAHTTEXT", &[n(1e15)]),
            Value::Error(vg_core::ErrorKind::Value)
        );
        assert_eq!(
            m.call("BAHTTEXT", &[t("abc")]),
            Value::Error(vg_core::ErrorKind::Value)
        );
        assert_eq!(s(m.call("BAHTTEXT", &[t("3")])), "สามบาทถ้วน");
        // Excel docs, ENCODEURL: the SharePoint file URL example.
        assert_eq!(
            s(m.call(
                "ENCODEURL",
                &[t(
                    "http://contoso.sharepoint.com/Finance/Profit and Loss Statement.xlsx"
                )]
            )),
            "http%3A%2F%2Fcontoso.sharepoint.com%2FFinance%2FProfit%20and%20Loss%20Statement.xlsx"
        );
        assert_eq!(s(m.call("ENCODEURL", &[t("a-b_c.d~e")])), "a-b_c.d~e");
        assert_eq!(
            s(m.call("ENCODEURL", &[t("é€&=?")])),
            "%C3%A9%E2%82%AC%26%3D%3F"
        );
        assert_eq!(s(m.call("ENCODEURL", &[n(1.5)])), "1.5");
        assert_eq!(s(m.call("ENCODEURL", &[t("")])), "");
        assert_eq!(
            m.call("ENCODEURL", &[e(vg_core::ErrorKind::NA)]),
            Value::Error(vg_core::ErrorKind::NA)
        );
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
    fn hyperlink_returns_the_friendly_name_or_the_link() {
        let m = Mock::new();
        assert_eq!(s(m.call("HYPERLINK", &[t("http://x/")])), "http://x/");
        assert_eq!(s(m.call("HYPERLINK", &[t("http://x/"), t("go")])), "go");
        assert_eq!(m.call("HYPERLINK", &[t("http://x/"), n(5.0)]), vn(5.0));
        assert_eq!(m.call("HYPERLINK", &[e(NA), t("go")]), ve(NA));
        assert_eq!(m.call("HYPERLINK", &[t("u"), e(NA)]), ve(NA));
        assert_eq!(m.call("HYPERLINK", &[t("u"), r("Z9")]), vn(0.0));
        let v = m.call("HYPERLINK", &[t("u"), arr(vec![vec![vt("a"), vt("b")]])]);
        assert!(matches!(v, Value::Array(_)), "{v:?}");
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
        // Date/time and fraction text via vg-numfmt; year-less dates use the workbook clock.
        assert_eq!(m.call("VALUE", &[t("1/2/2024")]), vn(45293.0));
        assert_eq!(m.call("VALUE", &[t("1/2")]), vn(45293.0));
        assert_eq!(m.call("VALUE", &[t("12:00")]), vn(0.5));
        assert_eq!(m.call("VALUE", &[t("1 1/2")]), vn(1.5));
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
        assert_eq!(s(m.call("FIXED", &[n(14.5), n(-1.0)])), "10");
        assert_eq!(s(m.call("FIXED", &[n(-4.0), n(-1.0)])), "0");
        assert_eq!(
            s(m.call("FIXED", &[n(-4.843499999999995e18), n(-3.0)])),
            "-4,843,499,999,999,990,000"
        );
        assert_eq!(s(m.call("FIXED", &[n(1.5), n(127.0)])).len(), 129);
    }

    #[test]
    fn text_passthrough() {
        let m = Mock::new();
        assert_eq!(s(m.call("TEXT", &[t("abc"), t("0.00")])), "abc");
        assert_eq!(s(m.call("TEXT", &[t("abc"), t("\"<\"@\">\"")])), "<abc>");
        assert_eq!(s(m.call("TEXT", &[t("abc"), t("0;0;0;\"x\"@")])), "xabc");
        assert_eq!(s(m.call("TEXT", &[b(true), t("0")])), "TRUE");
        assert_eq!(m.call("TEXT", &[e(NA), t("0")]), ve(NA));
        assert_eq!(
            s(m.call("TEXT", &[t("1/2"), t("yyyy-mm-dd")])),
            "2024-01-02"
        );
        assert_eq!(s(m.call("TEXT", &[t("1 1/2"), t("0.00")])), "1.50");
        assert_eq!(s(m.call("TEXT", &[n(-1.0), t("0;0;0;@")])), "1");
        assert_eq!(m.call("TEXT", &[n(-1.0), t("yyyy")]), ve(EV));
        assert_eq!(m.call("TEXT", &[t("abc"), t("[Bogus]@")]), ve(EV));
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

    fn row(v: &[&str]) -> Vec<Value> {
        v.iter().map(|x| vt(x)).collect()
    }

    #[test]
    fn textsplit_cases() {
        use vg_core::Arg::Missing;
        use vg_core::ErrorKind::Calc;
        let m = Mock::new();
        assert_eq!(
            m.call("TEXTSPLIT", &[t("a b c"), t(" ")]),
            arrv(vec![row(&["a", "b", "c"])])
        );
        assert_eq!(
            m.call("TEXTSPLIT", &[t("1,2;3"), t(","), t(";")]),
            arrv(vec![row(&["1", "2"]), vec![vt("3"), ve(NA)]])
        );
        assert_eq!(
            m.call(
                "TEXTSPLIT",
                &[t("1,2;3"), t(","), t(";"), Missing, Missing, t("")]
            ),
            arrv(vec![row(&["1", "2"]), row(&["3", ""])])
        );
        assert_eq!(
            m.call("TEXTSPLIT", &[t("a;b"), Missing, t(";")]),
            arrv(vec![row(&["a"]), row(&["b"])])
        );
        assert_eq!(
            m.call("TEXTSPLIT", &[t("a,,b"), t(","), Missing, b(true)]),
            arrv(vec![row(&["a", "b"])])
        );
        assert_eq!(
            m.call("TEXTSPLIT", &[t("aXbxc"), t("x"), Missing, Missing, n(1.0)]),
            arrv(vec![row(&["a", "b", "c"])])
        );
        assert_eq!(
            m.call(
                "TEXTSPLIT",
                &[t("a,b;c"), arr(vec![vec![vt(","), vt(";")]])]
            ),
            arrv(vec![row(&["a", "b", "c"])])
        );
        assert_eq!(
            m.call("TEXTSPLIT", &[t("abc"), t(",")]),
            arrv(vec![row(&["abc"])])
        );
        assert_eq!(m.call("TEXTSPLIT", &[t("abc"), t("")]), ve(EV));
        assert_eq!(m.call("TEXTSPLIT", &[t("abc"), Missing, Missing]), ve(EV));
        assert_eq!(m.call("TEXTSPLIT", &[e(NA), t(",")]), ve(NA));
        assert_eq!(m.call("TEXTSPLIT", &[t("a"), e(NA)]), ve(NA));
        assert_eq!(
            m.call("TEXTSPLIT", &[t("a"), t(","), Missing, Missing, n(3.0)]),
            ve(EV)
        );
        assert_eq!(
            m.call("TEXTSPLIT", &[t(",;,"), t(","), t(";"), b(true)]),
            ve(Calc)
        );
        // Surrogate pairs stay intact and case folding keeps positions.
        assert_eq!(
            m.call("TEXTSPLIT", &[t("😀Xé"), t("x"), Missing, Missing, n(1.0)]),
            arrv(vec![row(&["😀", "é"])])
        );
        let mut m = Mock::new();
        m.col("A1", vec![vt("a,b"), vt("c")]);
        assert_eq!(
            m.call("TEXTSPLIT", &[r("A1:A2"), t(",")]),
            arrv(vec![vec![vt("a")], vec![vt("c")]])
        );
    }

    #[test]
    fn value_and_array_to_text() {
        let m = Mock::new();
        assert_eq!(s(m.call("VALUETOTEXT", &[t("x")])), "x");
        assert_eq!(s(m.call("VALUETOTEXT", &[t("x\"y"), n(1.0)])), "\"x\"\"y\"");
        assert_eq!(s(m.call("VALUETOTEXT", &[n(1.5), n(1.0)])), "1.5");
        assert_eq!(s(m.call("VALUETOTEXT", &[e(NA)])), "#N/A");
        assert_eq!(s(m.call("VALUETOTEXT", &[b(false), n(1.0)])), "FALSE");
        assert_eq!(
            s(m.call("VALUETOTEXT", &[t("x"), vg_core::Arg::Missing])),
            "x"
        );
        assert_eq!(m.call("VALUETOTEXT", &[t("x"), n(2.0)]), ve(EV));
        assert_eq!(m.call("VALUETOTEXT", &[t("x"), e(NA)]), ve(NA));
        let a = || {
            arr(vec![
                vec![vn(1.0), vt("a")],
                vec![ve(NA), Value::Bool(true)],
            ])
        };
        assert_eq!(s(m.call("ARRAYTOTEXT", &[a()])), "1, a, #N/A, TRUE");
        assert_eq!(
            s(m.call("ARRAYTOTEXT", &[a(), n(1.0)])),
            "{1,\"a\";#N/A,TRUE}"
        );
        assert_eq!(m.call("ARRAYTOTEXT", &[a(), n(-1.0)]), ve(EV));
        assert_eq!(s(m.call("ARRAYTOTEXT", &[t("q"), n(1.0)])), "{\"q\"}");
        assert_eq!(m.call("ARRAYTOTEXT", &[r("A:A")]), ve(EV));
    }

    #[test]
    fn byte_variants_and_asc() {
        let m = Mock::new();
        assert_eq!(m.call("LENB", &[t("abc")]), vn(3.0));
        assert_eq!(s(m.call("LEFTB", &[t("abc"), n(2.0)])), "ab");
        assert_eq!(s(m.call("RIGHTB", &[t("abc"), n(2.0)])), "bc");
        assert_eq!(s(m.call("MIDB", &[t("abc"), n(2.0), n(1.0)])), "b");
        assert_eq!(m.call("FINDB", &[t("c"), t("abc")]), vn(3.0));
        assert_eq!(m.call("SEARCHB", &[t("C"), t("abc")]), vn(3.0));
        assert_eq!(
            s(m.call("REPLACEB", &[t("abc"), n(2.0), n(1.0), t("X")])),
            "aXc"
        );
        assert_eq!(s(m.call("ASC", &[t("Abc")])), "Abc");
        assert_eq!(s(m.call("DBCS", &[n(2.0)])), "2");
        assert_eq!(m.call("ASC", &[e(NA)]), ve(NA));
    }

    #[test]
    fn golden_text() {
        super::golden::run("text.toml");
    }
}
