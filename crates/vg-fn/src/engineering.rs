//! Engineering functions: base conversion (DEC2BIN DEC2OCT DEC2HEX BIN2DEC BIN2OCT BIN2HEX
//! OCT2DEC OCT2BIN OCT2HEX HEX2DEC HEX2BIN HEX2OCT), bitwise operations (BITAND BITOR BITXOR
//! BITLSHIFT BITRSHIFT), DELTA, GESTEP, CONVERT and the Bessel functions (BESSELJ BESSELY BESSELI
//! BESSELK).
//!
//! Base conversion follows the Analysis ToolPak rules: at most 10 digits; negative numbers are
//! written as 10-digit two's complement (the `places` argument is then ignored); out-of-range
//! values, invalid digits and bad `places` => #NUM!. Like the other Analysis ToolPak functions,
//! these reject logical values (#VALUE!) instead of coercing them to 1/0.
use crate::util::{lift, num, spec, text, to_int, to_num, to_text, R};
use vg_core::{Arg, CallCtx, ErrorKind, FnSpec, Registry, Value};

/// Registers this family.
pub fn register(r: &mut Registry) {
    let x = |s: FnSpec, f: &'static str| FnSpec {
        file_name: Some(f),
        ..s
    };
    r.register(spec("DEC2BIN", 1, 2, f_dec2bin));
    r.register(spec("DEC2OCT", 1, 2, f_dec2oct));
    r.register(spec("DEC2HEX", 1, 2, f_dec2hex));
    r.register(spec("BIN2DEC", 1, 1, f_bin2dec));
    r.register(spec("BIN2OCT", 1, 2, f_bin2oct));
    r.register(spec("BIN2HEX", 1, 2, f_bin2hex));
    r.register(spec("OCT2DEC", 1, 1, f_oct2dec));
    r.register(spec("OCT2BIN", 1, 2, f_oct2bin));
    r.register(spec("OCT2HEX", 1, 2, f_oct2hex));
    r.register(spec("HEX2DEC", 1, 1, f_hex2dec));
    r.register(spec("HEX2BIN", 1, 2, f_hex2bin));
    r.register(spec("HEX2OCT", 1, 2, f_hex2oct));
    r.register(x(spec("BITAND", 2, 2, f_bitand), "_xlfn.BITAND"));
    r.register(x(spec("BITOR", 2, 2, f_bitor), "_xlfn.BITOR"));
    r.register(x(spec("BITXOR", 2, 2, f_bitxor), "_xlfn.BITXOR"));
    r.register(x(spec("BITLSHIFT", 2, 2, f_bitlshift), "_xlfn.BITLSHIFT"));
    r.register(x(spec("BITRSHIFT", 2, 2, f_bitrshift), "_xlfn.BITRSHIFT"));
    r.register(spec("DELTA", 1, 2, f_delta));
    r.register(spec("GESTEP", 1, 2, f_gestep));
    r.register(spec("CONVERT", 3, 3, f_convert));
    r.register(spec("BESSELJ", 2, 2, f_besselj));
    r.register(spec("BESSELY", 2, 2, f_bessely));
    r.register(spec("BESSELI", 2, 2, f_besseli));
    r.register(spec("BESSELK", 2, 2, f_besselk));
}

// ---------------------------------------------------------------------------------------------
// Helpers.

/// Numeric coercion for Analysis ToolPak arguments: logical values => #VALUE!, empty => 0.
fn atp_num(v: &Value) -> R<f64> {
    match v {
        Value::Bool(_) => Err(ErrorKind::Value),
        _ => to_num(v),
    }
}

/// Lifts `f` over every argument and turns its result into a `Value`.
fn lifted(c: &CallCtx<'_>, a: &[Arg], f: &dyn Fn(&[Value]) -> R<Value>) -> Value {
    let mask = (1u64 << a.len().min(63)) - 1;
    lift(c, a, mask, &|v| f(v).unwrap_or_else(Value::Error))
}

/// Optional numeric argument `i` of a lifted call: absent / empty => None.
fn opt_arg(v: &[Value], i: usize) -> R<Option<f64>> {
    match v.get(i) {
        None | Some(Value::Empty) => Ok(None),
        Some(x) => atp_num(x).map(Some),
    }
}

// ---------------------------------------------------------------------------------------------
// Base conversion.

/// radix^10: the two's complement modulus of a 10-digit number in `radix` (2, 8 or 16).
fn modulus(radix: u32) -> i64 {
    (radix as i64).pow(10)
}

/// Parses an Analysis ToolPak number: up to 10 digits of `radix`; a 10-digit value in the upper
/// half of the range is negative (two's complement). Numbers are read via their text form.
pub fn parse_radix(v: &Value, radix: u32) -> R<i64> {
    let s = match v {
        Value::Bool(_) => return Err(ErrorKind::Value),
        other => to_text(other)?,
    };
    if s.chars().count() > 10 {
        return Err(ErrorKind::Num);
    }
    let mut x: i64 = 0;
    for ch in s.chars() {
        let d = ch.to_digit(radix).ok_or(ErrorKind::Num)?;
        x = x * radix as i64 + d as i64;
    }
    let m = modulus(radix);
    if x >= m / 2 {
        x -= m;
    }
    Ok(x)
}

/// Formats `x` in `radix` (2, 8 or 16) the Analysis ToolPak way: range -radix^10/2 ..
/// radix^10/2 - 1 (else #NUM!); negatives as 10-digit two's complement; `places` (1..=10, else
/// #NUM!) pads positive results and must not be shorter than the result (#NUM!).
pub fn format_radix(x: i64, radix: u32, places: Option<f64>) -> R<String> {
    let m = modulus(radix);
    if x < -m / 2 || x >= m / 2 {
        return Err(ErrorKind::Num);
    }
    let (mut u, neg) = if x < 0 { (x + m, true) } else { (x, false) };
    let mut digits = Vec::new();
    loop {
        let d = (u % radix as i64) as u32;
        digits.push(std::char::from_digit(d, radix).map_or('0', |c| c.to_ascii_uppercase()));
        u /= radix as i64;
        if u == 0 {
            break;
        }
    }
    if !neg {
        if let Some(p) = places {
            let p = p.trunc();
            if !(1.0..=10.0).contains(&p) || (p as usize) < digits.len() {
                return Err(ErrorKind::Num);
            }
            while digits.len() < p as usize {
                digits.push('0');
            }
        }
    }
    Ok(digits.iter().rev().collect())
}

/// DEC2x: truncated decimal number to `radix`.
fn from_dec(v: &[Value], radix: u32) -> R<Value> {
    let x = atp_num(&v[0])?;
    let places = opt_arg(v, 1)?;
    let m = modulus(radix) as f64;
    let t = x.trunc();
    if t < -m / 2.0 || t >= m / 2.0 {
        return Err(ErrorKind::Num);
    }
    Ok(text(format_radix(t as i64, radix, places)?))
}

/// x2DEC: `radix` text to a decimal number.
fn to_dec(v: &[Value], radix: u32) -> R<Value> {
    Ok(num(parse_radix(&v[0], radix)? as f64))
}

/// x2y between non-decimal bases.
fn between(v: &[Value], from: u32, to: u32) -> R<Value> {
    let x = parse_radix(&v[0], from)?;
    let places = opt_arg(v, 1)?;
    Ok(text(format_radix(x, to, places)?))
}

macro_rules! conv {
    ($name:ident, $body:expr) => {
        fn $name(c: &CallCtx<'_>, a: &[Arg]) -> Value {
            lifted(c, a, &$body)
        }
    };
}

conv!(f_dec2bin, |v: &[Value]| from_dec(v, 2));
conv!(f_dec2oct, |v: &[Value]| from_dec(v, 8));
conv!(f_dec2hex, |v: &[Value]| from_dec(v, 16));
conv!(f_bin2dec, |v: &[Value]| to_dec(v, 2));
conv!(f_oct2dec, |v: &[Value]| to_dec(v, 8));
conv!(f_hex2dec, |v: &[Value]| to_dec(v, 16));
conv!(f_bin2oct, |v: &[Value]| between(v, 2, 8));
conv!(f_bin2hex, |v: &[Value]| between(v, 2, 16));
conv!(f_oct2bin, |v: &[Value]| between(v, 8, 2));
conv!(f_oct2hex, |v: &[Value]| between(v, 8, 16));
conv!(f_hex2bin, |v: &[Value]| between(v, 16, 2));
conv!(f_hex2oct, |v: &[Value]| between(v, 16, 8));

// ---------------------------------------------------------------------------------------------
// Bitwise operations.

/// 2^48: bitwise operands and results must be below this.
const BIT_LIMIT: f64 = 281_474_976_710_656.0;

/// A BIT* operand: a non-negative integer below 2^48 (else #NUM!).
fn bit_operand(v: &Value) -> R<u64> {
    let x = atp_num(v)?;
    if !(0.0..BIT_LIMIT).contains(&x) || x.fract() != 0.0 {
        return Err(ErrorKind::Num);
    }
    Ok(x as u64)
}

fn bitop(c: &CallCtx<'_>, a: &[Arg], f: fn(u64, u64) -> u64) -> Value {
    lifted(c, a, &|v| {
        let x = bit_operand(&v[0])?;
        let y = bit_operand(&v[1])?;
        Ok(num(f(x, y) as f64))
    })
}

fn f_bitand(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    bitop(c, a, |x, y| x & y)
}

fn f_bitor(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    bitop(c, a, |x, y| x | y)
}

fn f_bitxor(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    bitop(c, a, |x, y| x ^ y)
}

/// Shifts `x` left by `n` bits (negative `n` shifts right): |n| > 53 or a result >= 2^48
/// => #NUM!.
fn shift(v: &[Value], left: bool) -> R<Value> {
    let x = bit_operand(&v[0])?;
    let n = to_int(atp_num(&v[1])?)?;
    if n.abs() > 53 {
        return Err(ErrorKind::Num);
    }
    let n = if left { n } else { -n };
    let r = if n >= 0 {
        (x as u128) << n
    } else {
        (x >> (-n)) as u128
    };
    if r as f64 >= BIT_LIMIT {
        return Err(ErrorKind::Num);
    }
    Ok(num(r as f64))
}

fn f_bitlshift(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| shift(v, true))
}

fn f_bitrshift(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| shift(v, false))
}

// ---------------------------------------------------------------------------------------------
// DELTA / GESTEP.

fn f_delta(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| {
        let x = atp_num(&v[0])?;
        let y = opt_arg(v, 1)?.unwrap_or(0.0);
        Ok(num(if x == y { 1.0 } else { 0.0 }))
    })
}

fn f_gestep(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| {
        let x = atp_num(&v[0])?;
        let step = opt_arg(v, 1)?.unwrap_or(0.0);
        Ok(num(if x >= step { 1.0 } else { 0.0 }))
    })
}

// ---------------------------------------------------------------------------------------------
// CONVERT.

/// Measurement category of a CONVERT unit.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Cat {
    Mass,
    Length,
    Time,
    Pressure,
    Force,
    Energy,
    Power,
    Magnetism,
    Temperature,
    Volume,
    Area,
    Information,
    Speed,
}

/// Which prefixes a unit accepts.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Pfx {
    /// None.
    No,
    /// Metric prefixes (k, m, ...), raised to the unit's dimension power (2 for m2, 3 for m3).
    Metric(i32),
    /// Metric and binary prefixes (ki, Mi, ...): bit and byte.
    Binary,
}

/// One CONVERT unit: `factor` base units per unit (base: g, m, s, Pa, N, J, W, T, K, m3, m2,
/// bit, m/s). Temperature factors are unused (see [`to_kelvin`]).
struct Unit {
    names: &'static [&'static str],
    cat: Cat,
    factor: f64,
    pfx: Pfx,
}

const IN: f64 = 0.0254;
const FT: f64 = 0.3048;
const YD: f64 = 0.9144;
const MI: f64 = 1609.344;
const NMI: f64 = 1852.0;
const LY: f64 = 9_460_730_472_580_800.0;
const PICA_PT: f64 = IN / 72.0;
const GAL: f64 = 0.003_785_411_784;
const UK_GAL: f64 = 0.004_546_09;
const LBM: f64 = 453.592_37;
const G0: f64 = 9.806_65;
const HOUR: f64 = 3600.0;

#[rustfmt::skip]
const UNITS: &[Unit] = &[
    // Weight and mass (gram).
    Unit { names: &["g"], cat: Cat::Mass, factor: 1.0, pfx: Pfx::Metric(1) },
    Unit { names: &["sg"], cat: Cat::Mass, factor: LBM * G0 / FT, pfx: Pfx::No },
    Unit { names: &["lbm"], cat: Cat::Mass, factor: LBM, pfx: Pfx::No },
    Unit { names: &["u"], cat: Cat::Mass, factor: 1.660_538_782e-24, pfx: Pfx::Metric(1) },
    Unit { names: &["ozm"], cat: Cat::Mass, factor: LBM / 16.0, pfx: Pfx::No },
    Unit { names: &["grain"], cat: Cat::Mass, factor: 0.064_798_91, pfx: Pfx::No },
    Unit { names: &["cwt", "shweight"], cat: Cat::Mass, factor: LBM * 100.0, pfx: Pfx::No },
    Unit { names: &["uk_cwt", "lcwt", "hweight"], cat: Cat::Mass, factor: LBM * 112.0, pfx: Pfx::No },
    Unit { names: &["stone"], cat: Cat::Mass, factor: LBM * 14.0, pfx: Pfx::No },
    Unit { names: &["ton"], cat: Cat::Mass, factor: LBM * 2000.0, pfx: Pfx::No },
    Unit { names: &["uk_ton", "LTON", "brton"], cat: Cat::Mass, factor: LBM * 2240.0, pfx: Pfx::No },
    // Distance (meter).
    Unit { names: &["m"], cat: Cat::Length, factor: 1.0, pfx: Pfx::Metric(1) },
    Unit { names: &["mi"], cat: Cat::Length, factor: MI, pfx: Pfx::No },
    Unit { names: &["Nmi"], cat: Cat::Length, factor: NMI, pfx: Pfx::No },
    Unit { names: &["in"], cat: Cat::Length, factor: IN, pfx: Pfx::No },
    Unit { names: &["ft"], cat: Cat::Length, factor: FT, pfx: Pfx::No },
    Unit { names: &["yd"], cat: Cat::Length, factor: YD, pfx: Pfx::No },
    Unit { names: &["ang"], cat: Cat::Length, factor: 1e-10, pfx: Pfx::Metric(1) },
    Unit { names: &["ell"], cat: Cat::Length, factor: 1.143, pfx: Pfx::No },
    Unit { names: &["ly"], cat: Cat::Length, factor: LY, pfx: Pfx::Metric(1) },
    Unit { names: &["parsec", "pc"], cat: Cat::Length, factor: 3.085_677_581_281_55e16, pfx: Pfx::Metric(1) },
    Unit { names: &["Picapt", "Pica"], cat: Cat::Length, factor: PICA_PT, pfx: Pfx::No },
    Unit { names: &["pica"], cat: Cat::Length, factor: IN / 6.0, pfx: Pfx::No },
    Unit { names: &["survey_mi"], cat: Cat::Length, factor: 5280.0 * 1200.0 / 3937.0, pfx: Pfx::No },
    // Time (second).
    Unit { names: &["yr"], cat: Cat::Time, factor: 365.25 * 86400.0, pfx: Pfx::No },
    Unit { names: &["day", "d"], cat: Cat::Time, factor: 86400.0, pfx: Pfx::No },
    Unit { names: &["hr"], cat: Cat::Time, factor: HOUR, pfx: Pfx::No },
    Unit { names: &["mn", "min"], cat: Cat::Time, factor: 60.0, pfx: Pfx::No },
    Unit { names: &["sec", "s"], cat: Cat::Time, factor: 1.0, pfx: Pfx::Metric(1) },
    // Pressure (pascal).
    Unit { names: &["Pa", "p"], cat: Cat::Pressure, factor: 1.0, pfx: Pfx::Metric(1) },
    Unit { names: &["atm", "at"], cat: Cat::Pressure, factor: 101_325.0, pfx: Pfx::Metric(1) },
    Unit { names: &["mmHg"], cat: Cat::Pressure, factor: 101_325.0 / 760.0, pfx: Pfx::Metric(1) },
    Unit { names: &["psi"], cat: Cat::Pressure, factor: LBM * G0 / (IN * IN) / 1000.0, pfx: Pfx::No },
    Unit { names: &["Torr"], cat: Cat::Pressure, factor: 101_325.0 / 760.0, pfx: Pfx::No },
    // Force (newton).
    Unit { names: &["N"], cat: Cat::Force, factor: 1.0, pfx: Pfx::Metric(1) },
    Unit { names: &["dyn", "dy"], cat: Cat::Force, factor: 1e-5, pfx: Pfx::Metric(1) },
    Unit { names: &["lbf"], cat: Cat::Force, factor: LBM * G0 / 1000.0, pfx: Pfx::No },
    Unit { names: &["pond"], cat: Cat::Force, factor: G0 / 1000.0, pfx: Pfx::Metric(1) },
    // Energy (joule).
    Unit { names: &["J"], cat: Cat::Energy, factor: 1.0, pfx: Pfx::Metric(1) },
    Unit { names: &["e"], cat: Cat::Energy, factor: 1e-7, pfx: Pfx::Metric(1) },
    Unit { names: &["c"], cat: Cat::Energy, factor: 4.184, pfx: Pfx::Metric(1) },
    Unit { names: &["cal"], cat: Cat::Energy, factor: 4.1868, pfx: Pfx::Metric(1) },
    Unit { names: &["eV", "ev"], cat: Cat::Energy, factor: 1.602_176_487e-19, pfx: Pfx::Metric(1) },
    Unit { names: &["HPh", "hh"], cat: Cat::Energy, factor: 550.0 * FT * LBM * G0 / 1000.0 * HOUR, pfx: Pfx::No },
    Unit { names: &["Wh", "wh"], cat: Cat::Energy, factor: HOUR, pfx: Pfx::Metric(1) },
    Unit { names: &["flb"], cat: Cat::Energy, factor: FT * LBM * G0 / 1000.0, pfx: Pfx::No },
    Unit { names: &["BTU", "btu"], cat: Cat::Energy, factor: 1_055.055_852_62, pfx: Pfx::No },
    // Power (watt).
    Unit { names: &["HP", "h"], cat: Cat::Power, factor: 550.0 * FT * LBM * G0 / 1000.0, pfx: Pfx::No },
    Unit { names: &["PS"], cat: Cat::Power, factor: 75.0 * G0, pfx: Pfx::No },
    Unit { names: &["W", "w"], cat: Cat::Power, factor: 1.0, pfx: Pfx::Metric(1) },
    // Magnetism (tesla).
    Unit { names: &["T"], cat: Cat::Magnetism, factor: 1.0, pfx: Pfx::Metric(1) },
    Unit { names: &["ga"], cat: Cat::Magnetism, factor: 1e-4, pfx: Pfx::Metric(1) },
    // Temperature (handled by to_kelvin / from_kelvin).
    Unit { names: &["C", "cel"], cat: Cat::Temperature, factor: 1.0, pfx: Pfx::No },
    Unit { names: &["F", "fah"], cat: Cat::Temperature, factor: 1.0, pfx: Pfx::No },
    Unit { names: &["K", "kel"], cat: Cat::Temperature, factor: 1.0, pfx: Pfx::Metric(1) },
    Unit { names: &["Rank"], cat: Cat::Temperature, factor: 1.0, pfx: Pfx::No },
    Unit { names: &["Reau"], cat: Cat::Temperature, factor: 1.0, pfx: Pfx::No },
    // Volume (cubic meter).
    Unit { names: &["tsp"], cat: Cat::Volume, factor: GAL / 768.0, pfx: Pfx::No },
    Unit { names: &["tspm"], cat: Cat::Volume, factor: 5e-6, pfx: Pfx::No },
    Unit { names: &["tbs"], cat: Cat::Volume, factor: GAL / 256.0, pfx: Pfx::No },
    Unit { names: &["oz"], cat: Cat::Volume, factor: GAL / 128.0, pfx: Pfx::No },
    Unit { names: &["cup"], cat: Cat::Volume, factor: GAL / 16.0, pfx: Pfx::No },
    Unit { names: &["pt", "us_pt"], cat: Cat::Volume, factor: GAL / 8.0, pfx: Pfx::No },
    Unit { names: &["uk_pt"], cat: Cat::Volume, factor: UK_GAL / 8.0, pfx: Pfx::No },
    Unit { names: &["qt"], cat: Cat::Volume, factor: GAL / 4.0, pfx: Pfx::No },
    Unit { names: &["uk_qt"], cat: Cat::Volume, factor: UK_GAL / 4.0, pfx: Pfx::No },
    Unit { names: &["gal"], cat: Cat::Volume, factor: GAL, pfx: Pfx::No },
    Unit { names: &["uk_gal"], cat: Cat::Volume, factor: UK_GAL, pfx: Pfx::No },
    Unit { names: &["l", "L", "lt"], cat: Cat::Volume, factor: 1e-3, pfx: Pfx::Metric(1) },
    Unit { names: &["ang3", "ang^3"], cat: Cat::Volume, factor: 1e-30, pfx: Pfx::Metric(3) },
    Unit { names: &["barrel"], cat: Cat::Volume, factor: GAL * 42.0, pfx: Pfx::No },
    Unit { names: &["bushel"], cat: Cat::Volume, factor: 0.035_239_070_166_88, pfx: Pfx::No },
    Unit { names: &["ft3", "ft^3"], cat: Cat::Volume, factor: FT * FT * FT, pfx: Pfx::No },
    Unit { names: &["in3", "in^3"], cat: Cat::Volume, factor: IN * IN * IN, pfx: Pfx::No },
    Unit { names: &["ly3", "ly^3"], cat: Cat::Volume, factor: LY * LY * LY, pfx: Pfx::No },
    Unit { names: &["m3", "m^3"], cat: Cat::Volume, factor: 1.0, pfx: Pfx::Metric(3) },
    Unit { names: &["mi3", "mi^3"], cat: Cat::Volume, factor: MI * MI * MI, pfx: Pfx::No },
    Unit { names: &["yd3", "yd^3"], cat: Cat::Volume, factor: YD * YD * YD, pfx: Pfx::No },
    Unit { names: &["Nmi3", "Nmi^3"], cat: Cat::Volume, factor: NMI * NMI * NMI, pfx: Pfx::No },
    Unit { names: &["Picapt3", "Picapt^3", "Pica3", "Pica^3"], cat: Cat::Volume, factor: PICA_PT * PICA_PT * PICA_PT, pfx: Pfx::No },
    Unit { names: &["GRT", "regton"], cat: Cat::Volume, factor: 100.0 * FT * FT * FT, pfx: Pfx::No },
    Unit { names: &["MTON"], cat: Cat::Volume, factor: 40.0 * FT * FT * FT, pfx: Pfx::No },
    // Area (square meter).
    Unit { names: &["uk_acre"], cat: Cat::Area, factor: 4_046.856_422_4, pfx: Pfx::No },
    Unit { names: &["us_acre"], cat: Cat::Area, factor: 160.0 * (16.5 * 1200.0 / 3937.0) * (16.5 * 1200.0 / 3937.0), pfx: Pfx::No },
    Unit { names: &["ang2", "ang^2"], cat: Cat::Area, factor: 1e-20, pfx: Pfx::Metric(2) },
    Unit { names: &["ar"], cat: Cat::Area, factor: 100.0, pfx: Pfx::Metric(1) },
    Unit { names: &["ft2", "ft^2"], cat: Cat::Area, factor: FT * FT, pfx: Pfx::No },
    Unit { names: &["ha"], cat: Cat::Area, factor: 10_000.0, pfx: Pfx::No },
    Unit { names: &["in2", "in^2"], cat: Cat::Area, factor: IN * IN, pfx: Pfx::No },
    Unit { names: &["ly2", "ly^2"], cat: Cat::Area, factor: LY * LY, pfx: Pfx::No },
    Unit { names: &["m2", "m^2"], cat: Cat::Area, factor: 1.0, pfx: Pfx::Metric(2) },
    Unit { names: &["Morgen"], cat: Cat::Area, factor: 2500.0, pfx: Pfx::No },
    Unit { names: &["mi2", "mi^2"], cat: Cat::Area, factor: MI * MI, pfx: Pfx::No },
    Unit { names: &["Nmi2", "Nmi^2"], cat: Cat::Area, factor: NMI * NMI, pfx: Pfx::No },
    Unit { names: &["Picapt2", "Picapt^2", "Pica2", "Pica^2"], cat: Cat::Area, factor: PICA_PT * PICA_PT, pfx: Pfx::No },
    Unit { names: &["yd2", "yd^2"], cat: Cat::Area, factor: YD * YD, pfx: Pfx::No },
    // Information (bit).
    Unit { names: &["bit"], cat: Cat::Information, factor: 1.0, pfx: Pfx::Binary },
    Unit { names: &["byte"], cat: Cat::Information, factor: 8.0, pfx: Pfx::Binary },
    // Speed (meter per second).
    Unit { names: &["admkn"], cat: Cat::Speed, factor: 6080.0 * FT / HOUR, pfx: Pfx::No },
    Unit { names: &["kn"], cat: Cat::Speed, factor: NMI / HOUR, pfx: Pfx::No },
    Unit { names: &["m/h", "m/hr"], cat: Cat::Speed, factor: 1.0 / HOUR, pfx: Pfx::Metric(1) },
    Unit { names: &["m/s", "m/sec"], cat: Cat::Speed, factor: 1.0, pfx: Pfx::Metric(1) },
    Unit { names: &["mph"], cat: Cat::Speed, factor: MI / HOUR, pfx: Pfx::No },
];

/// Metric prefixes ("da" before the one-letter ones so it is tried first).
const METRIC: &[(&str, f64)] = &[
    ("da", 1e1),
    ("Y", 1e24),
    ("Z", 1e21),
    ("E", 1e18),
    ("P", 1e15),
    ("T", 1e12),
    ("G", 1e9),
    ("M", 1e6),
    ("k", 1e3),
    ("h", 1e2),
    ("d", 1e-1),
    ("c", 1e-2),
    ("m", 1e-3),
    ("u", 1e-6),
    ("n", 1e-9),
    ("p", 1e-12),
    ("f", 1e-15),
    ("a", 1e-18),
    ("z", 1e-21),
    ("y", 1e-24),
];

/// Binary prefixes (bit and byte only).
const BINARY: &[(&str, f64)] = &[
    ("Yi", 1_208_925_819_614_629_174_706_176.0),
    ("Zi", 1_180_591_620_717_411_303_424.0),
    ("Ei", 1_152_921_504_606_846_976.0),
    ("Pi", 1_125_899_906_842_624.0),
    ("Ti", 1_099_511_627_776.0),
    ("Gi", 1_073_741_824.0),
    ("Mi", 1_048_576.0),
    ("ki", 1024.0),
];

fn find_unit(name: &str) -> Option<&'static Unit> {
    UNITS.iter().find(|u| u.names.contains(&name))
}

/// Resolves a (case-sensitive) unit name with an optional prefix: (unit, prefix multiplier).
fn resolve(name: &str) -> Option<(&'static Unit, f64)> {
    if let Some(u) = find_unit(name) {
        return Some((u, 1.0));
    }
    for (p, f) in BINARY {
        if let Some(u) = name.strip_prefix(p).and_then(find_unit) {
            if u.pfx == Pfx::Binary {
                return Some((u, *f));
            }
        }
    }
    for (p, f) in METRIC {
        if let Some(u) = name.strip_prefix(p).and_then(find_unit) {
            match u.pfx {
                Pfx::Metric(k) => return Some((u, f.powi(k))),
                Pfx::Binary => return Some((u, *f)),
                Pfx::No => {}
            }
        }
    }
    None
}

/// Temperature in `unit` (a temperature unit's first name) to kelvin.
fn to_kelvin(x: f64, unit: &str) -> f64 {
    match unit {
        "C" => x + 273.15,
        "F" => (x - 32.0) / 1.8 + 273.15,
        "Rank" => x / 1.8,
        "Reau" => x * 1.25 + 273.15,
        _ => x,
    }
}

/// Kelvin to a temperature in `unit`.
fn from_kelvin(k: f64, unit: &str) -> f64 {
    match unit {
        "C" => k - 273.15,
        "F" => (k - 273.15) * 1.8 + 32.0,
        "Rank" => k * 1.8,
        "Reau" => (k - 273.15) * 0.8,
        _ => k,
    }
}

/// `x` re-read from its 15-significant-digit representation (removes binary noise such as
/// 0.49999999999999994 for an exact 0.5).
fn snap15(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    format!("{:.14e}", x).parse().unwrap_or(x)
}

/// Converts `x` between two CONVERT unit names. Unknown units, prefixes on units that do not
/// accept them and units of different categories => #N/A.
pub fn convert(x: f64, from: &str, to: &str) -> R<f64> {
    let (fu, fp) = resolve(from).ok_or(ErrorKind::NA)?;
    let (tu, tp) = resolve(to).ok_or(ErrorKind::NA)?;
    if fu.cat != tu.cat {
        return Err(ErrorKind::NA);
    }
    let r = if fu.cat == Cat::Temperature {
        from_kelvin(to_kelvin(x * fp, fu.names[0]), tu.names[0]) / tp
    } else if std::ptr::eq(fu, tu) {
        x * (fp / tp)
    } else {
        x * fp * fu.factor / (tu.factor * tp)
    };
    crate::util::num_r(snap15(r))
}

fn f_convert(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| {
        let x = atp_num(&v[0])?;
        let from = to_text(&v[1])?;
        let to = to_text(&v[2])?;
        Ok(num(convert(x, &from, &to)?))
    })
}

// ---------------------------------------------------------------------------------------------
// Bessel functions.

/// Order argument: truncated, negative => #NUM!.
fn order(v: &Value) -> R<i32> {
    let n = atp_num(v)?.trunc();
    if !(0.0..=1.0e6).contains(&n) {
        return Err(ErrorKind::Num);
    }
    Ok(n as i32)
}

/// Modified Bessel function of the first kind I_n(x) by its power series.
fn bessel_i(x: f64, n: i32) -> f64 {
    let h = x / 2.0;
    // (x/2)^n / n!
    let mut term = 1.0;
    for k in 1..=n {
        term *= h / k as f64;
    }
    let q = h * h;
    let mut sum = term;
    let mut k = 1.0;
    while k < 10_000.0 {
        term *= q / (k * (k + n as f64));
        sum += term;
        if term.abs() <= sum.abs() * 1e-17 {
            break;
        }
        k += 1.0;
    }
    sum
}

/// Modified Bessel function of the second kind K_n(x), x > 0, from the integral
/// K_n(x) = ∫_0^∞ exp(-x cosh t) cosh(n t) dt evaluated with the (exponentially convergent)
/// trapezoidal rule.
fn bessel_k(x: f64, n: i32) -> f64 {
    let h = 0.02;
    let mut sum = 0.5 * libm::exp(-x);
    let mut t = h;
    loop {
        let xc = x * libm::cosh(t);
        let e = -xc + n as f64 * t;
        if e < -745.0 {
            break;
        }
        // exp(-x cosh t) cosh(n t) = (exp(e) + exp(-x cosh t - n t)) / 2
        let term = 0.5 * (libm::exp(e) + libm::exp(-xc - n as f64 * t));
        sum += term;
        if !sum.is_finite() || t > 800.0 {
            break;
        }
        t += h;
    }
    sum * h
}

fn bessel(c: &CallCtx<'_>, a: &[Arg], f: fn(f64, i32) -> R<f64>) -> Value {
    lifted(c, a, &|v| {
        let x = atp_num(&v[0])?;
        let n = order(&v[1])?;
        Ok(num(f(x, n)?))
    })
}

/// BESSELJ(x, n): Bessel function of the first kind.
fn f_besselj(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    bessel(c, a, |x, n| Ok(libm::jn(n, x)))
}

/// BESSELY(x, n): Bessel function of the second kind; x <= 0 => #NUM!.
fn f_bessely(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    bessel(c, a, |x, n| {
        if x <= 0.0 {
            return Err(ErrorKind::Num);
        }
        Ok(libm::yn(n, x))
    })
}

/// BESSELI(x, n): modified Bessel function of the first kind.
fn f_besseli(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    bessel(c, a, |x, n| Ok(bessel_i(x, n)))
}

/// BESSELK(x, n): modified Bessel function of the second kind; x <= 0 => #NUM!.
fn f_besselk(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    bessel(c, a, |x, n| {
        if x <= 0.0 {
            return Err(ErrorKind::Num);
        }
        Ok(bessel_k(x, n))
    })
}

#[cfg(test)]
mod tests {
    use crate::testutil::*;
    use vg_core::ErrorKind::*;
    use vg_core::Value;

    fn close(v: Value, want: f64, rel: f64) {
        match v {
            Value::Number(x) => assert!(
                (x - want).abs() <= rel * want.abs().max(1e-300),
                "got {x}, want {want}"
            ),
            other => panic!("got {other:?}, want {want}"),
        }
    }

    #[test]
    fn base_conversion() {
        let m = Mock::new();
        assert_eq!(m.call("DEC2BIN", &[n(9.0), n(4.0)]), vt("1001"));
        assert_eq!(m.call("DEC2BIN", &[n(-100.0)]), vt("1110011100"));
        assert_eq!(m.call("DEC2BIN", &[n(511.0)]), vt("111111111"));
        assert_eq!(m.call("DEC2BIN", &[n(512.0)]), ve(Num));
        assert_eq!(m.call("DEC2BIN", &[n(-512.0)]), vt("1000000000"));
        assert_eq!(m.call("DEC2BIN", &[n(-513.0)]), ve(Num));
        assert_eq!(m.call("DEC2BIN", &[n(9.0), n(3.0)]), ve(Num));
        assert_eq!(m.call("DEC2BIN", &[n(9.0), n(0.0)]), ve(Num));
        assert_eq!(m.call("DEC2BIN", &[n(9.0), n(11.0)]), ve(Num));
        assert_eq!(m.call("DEC2BIN", &[n(-1.0), n(2.0)]), vt("1111111111"));
        assert_eq!(m.call("DEC2BIN", &[b(true)]), ve(Value));
        assert_eq!(m.call("DEC2BIN", &[t("abc")]), ve(Value));
        assert_eq!(m.call("DEC2OCT", &[n(58.0), n(3.0)]), vt("072"));
        assert_eq!(m.call("DEC2OCT", &[n(-100.0)]), vt("7777777634"));
        assert_eq!(m.call("DEC2HEX", &[n(100.0), n(4.0)]), vt("0064"));
        assert_eq!(m.call("DEC2HEX", &[n(-54.0)]), vt("FFFFFFFFCA"));
        assert_eq!(m.call("DEC2HEX", &[n(28.0)]), vt("1C"));
        assert_eq!(m.call("DEC2HEX", &[n(549_755_813_888.0)]), ve(Num));
        assert_num(m.call("BIN2DEC", &[n(1100100.0)]), 100.0);
        assert_num(m.call("BIN2DEC", &[t("1111111111")]), -1.0);
        assert_eq!(m.call("BIN2DEC", &[t("12")]), ve(Num));
        assert_eq!(m.call("BIN2DEC", &[t("11111111111")]), ve(Num));
        assert_eq!(m.call("BIN2OCT", &[n(1001.0), n(3.0)]), vt("011"));
        assert_eq!(m.call("BIN2OCT", &[t("1111111111")]), vt("7777777777"));
        assert_eq!(m.call("BIN2HEX", &[n(11111011.0), n(4.0)]), vt("00FB"));
        assert_eq!(m.call("BIN2HEX", &[t("1111111111")]), vt("FFFFFFFFFF"));
        assert_num(m.call("OCT2DEC", &[n(54.0)]), 44.0);
        assert_num(m.call("OCT2DEC", &[t("7777777533")]), -165.0);
        assert_eq!(m.call("OCT2BIN", &[n(3.0), n(3.0)]), vt("011"));
        assert_eq!(m.call("OCT2BIN", &[t("7777777000")]), vt("1000000000"));
        assert_eq!(m.call("OCT2BIN", &[t("1000")]), ve(Num));
        assert_eq!(m.call("OCT2HEX", &[n(100.0), n(4.0)]), vt("0040"));
        assert_eq!(m.call("OCT2HEX", &[t("7777777533")]), vt("FFFFFFFF5B"));
        assert_num(m.call("HEX2DEC", &[t("A5")]), 165.0);
        assert_num(m.call("HEX2DEC", &[t("FFFFFFFF5B")]), -165.0);
        assert_num(m.call("HEX2DEC", &[t("3DA408B9")]), 1_034_160_313.0);
        assert_eq!(m.call("HEX2DEC", &[t("G")]), ve(Num));
        assert_eq!(m.call("HEX2BIN", &[t("F"), n(8.0)]), vt("00001111"));
        assert_eq!(m.call("HEX2BIN", &[t("B7")]), vt("10110111"));
        assert_eq!(m.call("HEX2BIN", &[t("FFFFFFFFFF")]), vt("1111111111"));
        assert_eq!(m.call("HEX2BIN", &[t("200")]), ve(Num));
        assert_eq!(m.call("HEX2OCT", &[t("F"), n(3.0)]), vt("017"));
        assert_eq!(m.call("HEX2OCT", &[t("3B4E")]), vt("35516"));
        assert_eq!(m.call("HEX2OCT", &[t("FFFFFFFF00")]), vt("7777777400"));
        assert_eq!(m.call("HEX2OCT", &[t("FFDFFFFFFF")]), ve(Num));
    }

    #[test]
    fn bits_delta_gestep() {
        let m = Mock::new();
        assert_num(m.call("BITAND", &[n(1.0), n(5.0)]), 1.0);
        assert_num(m.call("BITAND", &[n(13.0), n(25.0)]), 9.0);
        assert_num(m.call("BITOR", &[n(23.0), n(10.0)]), 31.0);
        assert_num(m.call("BITXOR", &[n(5.0), n(3.0)]), 6.0);
        assert_num(m.call("BITLSHIFT", &[n(4.0), n(2.0)]), 16.0);
        assert_num(m.call("BITRSHIFT", &[n(13.0), n(2.0)]), 3.0);
        assert_num(m.call("BITLSHIFT", &[n(16.0), n(-2.0)]), 4.0);
        assert_eq!(m.call("BITAND", &[n(-1.0), n(5.0)]), ve(Num));
        assert_eq!(m.call("BITAND", &[n(1.5), n(5.0)]), ve(Num));
        assert_eq!(m.call("BITOR", &[n(2f64.powi(48)), n(1.0)]), ve(Num));
        assert_eq!(m.call("BITLSHIFT", &[n(1.0), n(48.0)]), ve(Num));
        assert_eq!(m.call("BITLSHIFT", &[n(1.0), n(54.0)]), ve(Num));
        assert_eq!(m.call("BITXOR", &[t("a"), n(1.0)]), ve(Value));
        assert_num(m.call("DELTA", &[n(5.0), n(4.0)]), 0.0);
        assert_num(m.call("DELTA", &[n(5.0), n(5.0)]), 1.0);
        assert_num(m.call("DELTA", &[n(0.5), n(0.0)]), 0.0);
        assert_num(m.call("DELTA", &[n(0.0)]), 1.0);
        assert_num(m.call("GESTEP", &[n(5.0), n(4.0)]), 1.0);
        assert_num(m.call("GESTEP", &[n(-4.0), n(-5.0)]), 1.0);
        assert_num(m.call("GESTEP", &[n(-1.0)]), 0.0);
        assert_eq!(m.call("GESTEP", &[t("x")]), ve(Value));
    }

    #[test]
    fn convert() {
        let m = Mock::new();
        let cv = |x: f64, a: &str, b: &str| m.call("CONVERT", &[n(x), t(a), t(b)]);
        close(cv(1.0, "lbm", "kg"), 0.4535924, 1e-7);
        assert_num(cv(68.0, "F", "C"), 20.0);
        assert_num(cv(6.0, "tsp", "tbs"), 2.0);
        assert_num(cv(6.0, "gal", "l"), 22.712470704);
        assert_num(cv(6.0, "mi", "km"), 9.656064);
        close(cv(6.0, "km", "mi"), 3.728227153, 1e-9);
        assert_num(cv(6.0, "in", "ft"), 0.5);
        close(cv(6.0, "cm", "in"), 2.362204724, 1e-9);
        assert_eq!(cv(2.5, "ft", "sec"), ve(NA));
        assert_eq!(cv(1.0, "xyz", "m"), ve(NA));
        assert_eq!(cv(1.0, "kft", "m"), ve(NA));
        assert_eq!(cv(1.0, "M", "m"), ve(NA));
        assert_num(cv(100.0, "C", "K"), 373.15);
        assert_num(cv(0.0, "C", "F"), 32.0);
        assert_num(cv(0.0, "K", "Rank"), 0.0);
        assert_num(cv(80.0, "Reau", "C"), 100.0);
        assert_num(cv(1.0, "kibyte", "bit"), 8192.0);
        assert_num(cv(1.0, "kbyte", "byte"), 1000.0);
        assert_eq!(cv(1.0, "kim", "m"), ve(NA));
        assert_num(cv(1.0, "km2", "m2"), 1e6);
        assert_num(cv(1.0, "cm^3", "l"), 0.001);
        assert_num(cv(1.0, "ha", "m2"), 10000.0);
        assert_num(cv(1.0, "hr", "mn"), 60.0);
        assert_num(cv(36.0, "km/h", "m/s"), 10.0);
        assert_num(cv(1.0, "atm", "Pa"), 101325.0);
        assert_num(cv(1.0, "kW", "W"), 1000.0);
        close(cv(1.0, "HP", "W"), 745.69987158227, 1e-12);
        assert_num(cv(1.0, "T", "ga"), 10000.0);
        assert_num(cv(1.0, "N", "dyn"), 100000.0);
        assert_num(cv(1.0, "Wh", "J"), 3600.0);
        assert_num(cv(1.0, "yr", "day"), 365.25);
        assert_num(cv(1.0, "m", "m"), 1.0);
        assert_eq!(m.call("CONVERT", &[b(true), t("m"), t("ft")]), ve(Value));
        assert_eq!(m.call("CONVERT", &[t("x"), t("m"), t("ft")]), ve(Value));
    }

    #[test]
    fn bessel() {
        let m = Mock::new();
        // Microsoft's documented results (Excel's own approximations agree to ~1e-7).
        close(m.call("BESSELJ", &[n(1.9), n(2.0)]), 0.329925829, 1e-6);
        close(m.call("BESSELY", &[n(2.5), n(1.0)]), 0.145918138, 1e-6);
        close(m.call("BESSELI", &[n(1.5), n(1.0)]), 0.981666428, 1e-6);
        close(m.call("BESSELK", &[n(1.5), n(1.0)]), 0.277387804, 1e-6);
        // Exact values.
        close(
            m.call("BESSELJ", &[n(1.9), n(2.0)]),
            0.329_925_727_692_387,
            1e-12,
        );
        // Reference values (Abramowitz & Stegun tables).
        close(m.call("BESSELK", &[n(1.0), n(0.0)]), 0.421024438, 1e-8);
        close(m.call("BESSELK", &[n(0.1), n(2.0)]), 199.503964, 1e-8);
        close(m.call("BESSELI", &[n(10.0), n(0.0)]), 2815.716628, 1e-9);
        close(
            m.call("BESSELJ", &[n(-1.9), n(2.0)]),
            0.329_925_727_692_387,
            1e-12,
        );
        assert_eq!(m.call("BESSELJ", &[n(1.0), n(-1.0)]), ve(Num));
        assert_eq!(m.call("BESSELY", &[n(0.0), n(1.0)]), ve(Num));
        assert_eq!(m.call("BESSELK", &[n(-1.0), n(1.0)]), ve(Num));
        assert_eq!(m.call("BESSELI", &[t("a"), n(1.0)]), ve(Value));
    }

    #[test]
    fn lifting() {
        let m = Mock::new();
        match m.call("DEC2HEX", &[arr(vec![vec![vn(10.0), vn(255.0)]])]) {
            Value::Array(a) => assert_eq!(a.data, vec![vt("A"), vt("FF")]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn golden_engineering() {
        crate::stat::golden::run_file("engineering.toml");
        assert!(crate::stat::golden::count("engineering.toml") >= 150);
    }
}
