//! Rendering of compiled sections into an output String (no other allocation).
use crate::dec::{round15, Dec};
use crate::parse::{Kind, Section, Tok, Unit};
use vg_core::{DateSystem, Locale};

/// Pushes literal-like tokens; returns false for tokens that are not literals.
#[inline]
fn lit(t: &Tok, out: &mut String) -> bool {
    match t {
        Tok::Char(c) => out.push(*c),
        Tok::Str(s) => out.push_str(s),
        Tok::Skip => out.push(' '),
        Tok::Fill => {}
        Tok::Percent => out.push('%'),
        _ => return false,
    }
    true
}

#[inline]
fn push_digit(out: &mut String, d: u8) {
    out.push((b'0' + d) as char);
}

fn push_padded(out: &mut String, v: u64, width: usize) {
    let mut buf = [0u8; 20];
    let mut k = 0;
    let mut x = v;
    loop {
        buf[k] = (x % 10) as u8;
        x /= 10;
        k += 1;
        if x == 0 {
            break;
        }
    }
    for _ in k..width {
        out.push('0');
    }
    for i in (0..k).rev() {
        push_digit(out, buf[i]);
    }
}

/// Excel "General" for |x| <= 1e308 with at most `max_chars` characters (sign excluded).
pub(crate) fn write_general(out: &mut String, x: f64, max_chars: usize) {
    if !x.is_finite() {
        out.push_str("#NUM!");
        return;
    }
    if x == 0.0 {
        out.push('0');
        return;
    }
    if x < 0.0 {
        out.push('-');
    }
    let w = max_chars.max(1);
    let dec = Dec::from_f64(x);
    let v = dec.exp - 1; // floor(log10 |x|)
    if v >= -4 && dec.int_len() <= w {
        let mut d = dec;
        let int_w = d.int_len().max(1);
        let k = w.saturating_sub(int_w + 1);
        d.round_frac(k as i32);
        if !d.is_zero() && d.int_len().max(1) <= w {
            let il = d.int_len();
            if il == 0 {
                out.push('0');
            }
            for i in 0..il {
                push_digit(out, d.int_digit(i));
            }
            let fl = d.frac_len();
            if fl > 0 {
                out.push('.');
                for j in 0..fl {
                    push_digit(out, d.frac_digit(j));
                }
            }
            return;
        }
    }
    // Scientific: d.ddddE+XX within the width.
    let exp_len = |e: i32| if e.abs() >= 100 { 5 } else { 4 };
    let mut d = dec;
    let mut e = v;
    for _ in 0..2 {
        let sig = w.saturating_sub(exp_len(e) + 1).max(1);
        d = dec;
        d.round_sig(sig);
        e = d.exp - 1;
        if sig == w.saturating_sub(exp_len(e) + 1).max(1) {
            break;
        }
    }
    push_digit(out, d.int_digit(0));
    if d.n > 1 {
        out.push('.');
        for &c in &d.d[1..d.n] {
            push_digit(out, c);
        }
    }
    out.push('E');
    out.push(if e < 0 { '-' } else { '+' });
    push_padded(out, u64::from(e.unsigned_abs()), 2);
}

/// Number section (digits, decimals, thousands, scaling, percent, exponent).
pub(crate) fn render_number(sec: &Section, xa: f64, out: &mut String) {
    let ni = &sec.num;
    let mut d = Dec::from_f64(xa);
    if !d.is_zero() {
        d.exp += ni.scale;
    }
    let mut e10: i32 = 0;
    if ni.has_exp {
        if !d.is_zero() {
            let e0 = d.exp - 1;
            let n = ni.n_int as i32;
            e10 = if n == 0 {
                e0 + 1
            } else if ni.int_has_hash {
                e0.div_euclid(n) * n
            } else {
                e0 - (n - 1)
            };
            d.exp -= e10;
            d.round_frac(ni.n_frac as i32);
            if !d.is_zero() && d.exp > n {
                let shift = if ni.int_has_hash && n > 0 { n } else { 1 };
                d.exp -= shift;
                e10 += shift;
            }
        }
    } else {
        d.round_frac(ni.n_frac as i32);
    }
    let ilen = d.int_len();
    let flen = d.frac_len();
    let n_int = ni.n_int;
    let mut int_i = 0usize;
    let mut frac_j = 0usize;
    let mut after_point = false;
    let mut in_exp = false;
    // Emits integer digit at position p (from the right) and a thousands separator after it.
    let emit_int = |out: &mut String, p: usize| {
        push_digit(out, d.int_digit(ilen - 1 - p));
        if ni.thousands && p > 0 && p % 3 == 0 {
            out.push(',');
        }
    };
    for t in &sec.toks {
        if lit(t, out) {
            continue;
        }
        match t {
            Tok::Digit(c) if in_exp => {
                let _ = c;
            }
            Tok::Digit(c) if !after_point => {
                let p = n_int - 1 - int_i;
                if int_i == 0 {
                    for q in (n_int..ilen).rev() {
                        emit_int(out, q);
                    }
                }
                int_i += 1;
                if p < ilen {
                    emit_int(out, p);
                } else {
                    match c {
                        b'0' => {
                            out.push('0');
                            if ni.thousands && p > 0 && p % 3 == 0 {
                                out.push(',');
                            }
                        }
                        b'?' => out.push(' '),
                        _ => {}
                    }
                }
            }
            Tok::Digit(c) => {
                if frac_j < flen {
                    push_digit(out, d.frac_digit(frac_j));
                } else {
                    match c {
                        b'0' => out.push('0'),
                        b'?' => out.push(' '),
                        _ => {}
                    }
                }
                frac_j += 1;
            }
            Tok::Point => {
                if n_int == 0 {
                    for q in (0..ilen).rev() {
                        emit_int(out, q);
                    }
                }
                after_point = true;
                out.push('.');
            }
            Tok::Exp { upper, plus } => {
                if n_int == 0 && !after_point {
                    for q in (0..ilen).rev() {
                        emit_int(out, q);
                    }
                }
                in_exp = true;
                after_point = true;
                out.push(if *upper { 'E' } else { 'e' });
                if e10 < 0 {
                    out.push('-');
                } else if *plus {
                    out.push('+');
                }
                push_padded(out, u64::from(e10.unsigned_abs()), ni.exp_min);
            }
            _ => {}
        }
    }
}

/// Best rational approximation of `x >= 0` with denominator <= `max_den`.
pub(crate) fn best_fraction(x: f64, max_den: u64) -> (u64, u64) {
    let max_den = max_den.max(1);
    let (mut p0, mut q0, mut p1, mut q1) = (0u64, 1u64, 1u64, 0u64);
    let mut v = x;
    for _ in 0..64 {
        let a = v.floor();
        if a > 1e15 {
            break;
        }
        let a = a as u64;
        let q2 = a.saturating_mul(q1).saturating_add(q0);
        if q2 > max_den {
            // Best semiconvergent vs the last convergent.
            let k = (max_den - q0) / q1.max(1);
            let (ps, qs) = (k * p1 + p0, k * q1 + q0);
            if qs > 0 && q1 > 0 {
                let es = (x - ps as f64 / qs as f64).abs();
                let ec = (x - p1 as f64 / q1 as f64).abs();
                if es < ec {
                    return (ps, qs);
                }
            }
            break;
        }
        let p2 = a.saturating_mul(p1).saturating_add(p0);
        (p0, q0, p1, q1) = (p1, q1, p2, q2);
        let f = v - v.floor();
        if f < 1e-12 {
            break;
        }
        v = 1.0 / f;
        if (x - p1 as f64 / q1 as f64).abs() < 1e-15 * x.max(1.0) {
            break;
        }
    }
    if q1 == 0 {
        (x.round() as u64, 1)
    } else {
        (p1, q1)
    }
}

fn round_half_away(x: f64) -> f64 {
    x.round()
}

/// Fraction section (`# ?/?`, `?/?`, `# ?/16`, ...).
pub(crate) fn render_fraction(sec: &Section, xa: f64, out: &mut String) {
    let fi = &sec.frac;
    let x = round15(xa);
    let den_digits = fi.den.len().clamp(1, 7) as u32;
    let max_den = 10u64.pow(den_digits) - 1;
    let (mut whole, mut num, mut den);
    if fi.n_int > 0 {
        let w = x.floor();
        let f = x - w;
        whole = w;
        match fi.fixed_den {
            Some(dd) => {
                num = round_half_away(f * dd as f64) as u64;
                den = dd;
            }
            None => {
                (num, den) = best_fraction(f, max_den);
            }
        }
        if num >= den && num > 0 {
            whole += 1.0;
            num = 0;
        }
        if num == 0 && fi.fixed_den.is_none() {
            den = 1;
        }
    } else {
        whole = 0.0;
        match fi.fixed_den {
            Some(dd) => {
                num = round_half_away(x * dd as f64).min(1e18) as u64;
                den = dd;
            }
            None => {
                (num, den) = best_fraction(x, max_den);
            }
        }
    }
    let blank = fi.n_int > 0 && num == 0;
    let wd = Dec::from_f64(whole);
    let ilen = wd.int_len();
    let mut int_i = 0;
    for t in &sec.toks {
        if lit(t, out) {
            continue;
        }
        match t {
            Tok::Digit(c) => {
                let p = fi.n_int - 1 - int_i;
                if int_i == 0 {
                    for q in (fi.n_int..ilen).rev() {
                        push_digit(out, wd.int_digit(ilen - 1 - q));
                    }
                }
                int_i += 1;
                if p < ilen {
                    push_digit(out, wd.int_digit(ilen - 1 - p));
                } else if p == 0 && ilen == 0 && num == 0 {
                    out.push('0');
                } else {
                    match c {
                        b'0' => out.push('0'),
                        b'?' => out.push(' '),
                        _ => {}
                    }
                }
            }
            Tok::FracNum => {
                if blank {
                    for _ in 0..fi.num.len() {
                        out.push(' ');
                    }
                } else {
                    let nd = count_digits(num);
                    for &c in fi.num.iter().take(fi.num.len().saturating_sub(nd)) {
                        match c {
                            b'0' => out.push('0'),
                            b'?' => out.push(' '),
                            _ => {}
                        }
                    }
                    push_padded(out, num, 0);
                }
            }
            Tok::Slash => out.push(if blank { ' ' } else { '/' }),
            Tok::FracDen => {
                if blank {
                    for _ in 0..fi.den.len() {
                        out.push(' ');
                    }
                } else if fi.fixed_den.is_some() {
                    push_padded(out, den, 0);
                } else {
                    let nd = count_digits(den);
                    let zeros = fi
                        .den
                        .iter()
                        .take(fi.den.len().saturating_sub(nd))
                        .filter(|c| **c == b'0')
                        .count();
                    push_padded(out, den, nd + zeros);
                    for &c in fi.den.iter().skip(nd + zeros) {
                        if c == b'?' {
                            out.push(' ');
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn count_digits(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 10 {
        v /= 10;
        n += 1;
    }
    n
}

/// Date/time section; returns false when the value is outside the representable range.
pub(crate) fn render_date(
    sec: &Section,
    x: f64,
    sys: DateSystem,
    loc: &Locale,
    out: &mut String,
) -> bool {
    if x.is_nan() || x < 0.0 {
        return false;
    }
    let p10 = 10i64.pow(u32::from(sec.subsec));
    let per_day = 86_400 * p10;
    // One rounding of the value itself feeds both the clock fields and the elapsed units, so
    // they always agree; the 1904 offset is a whole number of days added afterwards.
    let own = round15(x * per_day as f64).round();
    let offset = match sys {
        DateSystem::Y1900 => 0,
        DateSystem::Y1904 => vg_datetime::OFFSET_1904 as i64 * per_day,
    };
    let limit = ((vg_datetime::MAX_DAY + 1) * per_day - offset) as f64;
    if own.is_nan() || own >= limit {
        return false;
    }
    let own = own as i64;
    let total = own + offset;
    let day = total / per_day;
    let rem = total % per_day;
    let secs = rem / p10;
    let sub = rem % p10;
    let (h, mi, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    let elapsed_secs = || own / p10;
    let Some(c) = vg_datetime::day_to_civil(day) else {
        return false;
    };
    let wd = (day - 1).rem_euclid(7) as usize;
    for t in &sec.toks {
        if lit(t, out) {
            continue;
        }
        match t {
            Tok::Year(2) => push_padded(out, (c.y % 100) as u64, 2),
            Tok::Year(_) => push_padded(out, c.y as u64, 4),
            Tok::Month(n) => {
                let name = loc.months[usize::from(c.m.clamp(1, 12)) - 1];
                match n {
                    1 => push_padded(out, u64::from(c.m), 1),
                    2 => push_padded(out, u64::from(c.m), 2),
                    3 => out.extend(name.chars().take(3)),
                    4 => out.push_str(name),
                    _ => out.extend(name.chars().take(1)),
                }
            }
            Tok::Day(n) => match n {
                1 => push_padded(out, u64::from(c.d), 1),
                2 => push_padded(out, u64::from(c.d), 2),
                3 => out.extend(loc.days[wd].chars().take(3)),
                _ => out.push_str(loc.days[wd]),
            },
            Tok::Hour(n) => {
                let hh = if sec.hour12 {
                    match h % 12 {
                        0 => 12,
                        v => v,
                    }
                } else {
                    h
                };
                push_padded(out, hh as u64, usize::from(*n));
            }
            Tok::Minute(n) => push_padded(out, mi as u64, usize::from(*n)),
            Tok::Second(n) => push_padded(out, s as u64, usize::from(*n)),
            Tok::AmPm(am, pm) => out.push_str(if h < 12 { am } else { pm }),
            Tok::Elapsed(u, w) => {
                let e = elapsed_secs();
                let v = match u {
                    Unit::H => e / 3600,
                    Unit::M => e / 60,
                    Unit::S => e,
                };
                push_padded(out, v.max(0) as u64, usize::from(*w));
            }
            Tok::SubSec(n) => {
                out.push('.');
                let v = sub / 10i64.pow(u32::from(sec.subsec - *n));
                push_padded(out, v as u64, usize::from(*n));
            }
            _ => {}
        }
    }
    true
}

/// Text section: `@` is replaced by the text.
pub(crate) fn render_text(sec: &Section, s: &str, out: &mut String) {
    for t in &sec.toks {
        if !lit(t, out) && *t == Tok::At {
            out.push_str(s);
        }
    }
}

/// General section (possibly with literals) or a literal-only section.
/// Returns the number of characters the General parts produced (all ASCII).
pub(crate) fn render_general(sec: &Section, xa: f64, max_chars: usize, out: &mut String) -> usize {
    let mut n = 0;
    for t in &sec.toks {
        if !lit(t, out) && matches!(t, Tok::General | Tok::At) {
            let before = out.len();
            write_general(out, xa, max_chars);
            n += out.len() - before;
        }
    }
    n
}

/// Number of General slots in a section (for width fitting).
pub(crate) fn general_slots(sec: &Section) -> usize {
    sec.toks
        .iter()
        .filter(|t| matches!(t, Tok::General | Tok::At))
        .count()
}

/// Literal-only sections ignore the value.
pub(crate) fn render_literal(sec: &Section, out: &mut String) {
    debug_assert!(matches!(sec.kind, Kind::Literal));
    for t in &sec.toks {
        lit(t, out);
    }
}
