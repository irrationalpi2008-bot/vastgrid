//! Colours of cell formats: `<color>`, `<fgColor>` and `<bgColor>` name one by value, by its
//! place in the workbook's theme or in the palette, with a tint.
use crate::chart_model::{tinted, Theme};
use crate::opc::{attr, truthy};
use quick_xml::events::BytesStart;
use std::sync::Arc;

/// What a workbook's colour numbers stand for.
#[derive(Default)]
pub(crate) struct Palette {
    pub theme: Theme,
    /// A save writes the theme part, so a format may go on naming its colours.
    pub theme_kept: bool,
    /// The palette the file defines instead of [`INDEXED`], from its first entry.
    pub indexed: Vec<[u8; 3]>,
}

/// Palette entries 8 to 63 (0 to 7 are the same as 8 to 15).
const INDEXED: [u32; 56] = [
    0x000000, 0xFFFFFF, 0xFF0000, 0x00FF00, 0x0000FF, 0xFFFF00, 0xFF00FF, 0x00FFFF, 0x800000,
    0x008000, 0x000080, 0x808000, 0x800080, 0x008080, 0xC0C0C0, 0x808080, 0x9999FF, 0x993366,
    0xFFFFCC, 0xCCFFFF, 0x660066, 0xFF8080, 0x0066CC, 0xCCCCFF, 0x000080, 0xFF00FF, 0xFFFF00,
    0x00FFFF, 0x800080, 0x800000, 0x008080, 0x0000FF, 0x00CCFF, 0xCCFFFF, 0xCCFFCC, 0xFFFF99,
    0x99CCFF, 0xFF99CC, 0xCC99FF, 0xFFCC99, 0x3366FF, 0x33CCCC, 0x99CC00, 0xFFCC00, 0xFF9900,
    0xFF6600, 0x666699, 0x969696, 0x003366, 0x339966, 0x003300, 0x333300, 0x993300, 0x993366,
    0x333399, 0x333333,
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Base {
    /// The window's own text or background colour.
    Auto,
    Rgb([u8; 3]),
    Theme(usize),
    Indexed(usize),
}

/// A colour as a format names it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ColorRef {
    base: Base,
    tint: f64,
    /// `tint` as written.
    tint_text: Option<Box<str>>,
}

/// `RRGGBB` or `AARRGGBB`.
pub(crate) fn parse_rgb(v: &str) -> Option<[u8; 3]> {
    // Byte-based: attribute values are arbitrary text and may hold multibyte characters.
    let b = v.as_bytes();
    let hex = if b.len() == 8 { &b[2..] } else { b };
    if hex.len() != 6 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let n = hex
        .iter()
        .fold(0u32, |n, &c| n << 4 | (c as char).to_digit(16).unwrap_or(0));
    Some(split(n))
}

fn split(n: u32) -> [u8; 3] {
    [(n >> 16) as u8, (n >> 8) as u8, n as u8]
}

/// The attributes that name the colour `c`.
pub(crate) fn rgb_attrs([r, g, b]: [u8; 3]) -> String {
    format!("rgb=\"FF{r:02X}{g:02X}{b:02X}\"")
}

impl ColorRef {
    /// `None` when the element names no colour this version can read.
    pub fn read(e: &BytesStart<'_>) -> Option<ColorRef> {
        let number = |k| attr(e, k).and_then(|v| v.trim().parse::<usize>().ok());
        let base = if let Some(c) = attr(e, b"rgb") {
            Base::Rgb(parse_rgb(&c)?)
        } else if let Some(i) = number(b"theme") {
            Base::Theme(i)
        } else if let Some(i) = number(b"indexed") {
            Base::Indexed(i)
        } else if truthy(attr(e, b"auto")) {
            Base::Auto
        } else {
            return None;
        };
        let tint = attr(e, b"tint").and_then(|t| {
            let v = t.trim().parse::<f64>().ok()?;
            (v != 0.0 && (-1.0..=1.0).contains(&v)).then(|| (v, Box::from(t.trim())))
        });
        let (tint, tint_text) = tint.map_or((0.0, None), |(v, t)| (v, Some(t)));
        Some(ColorRef {
            base,
            tint,
            tint_text,
        })
    }

    /// The colour to show; `None` = automatic, or not in the palette.
    pub fn resolve(&self, p: &Palette) -> Option<[u8; 3]> {
        let c = match self.base {
            Base::Auto => return None,
            Base::Rgb(c) => c,
            Base::Theme(i) => p.theme.cell_color(i)?,
            Base::Indexed(i @ 0..=63) => match p.indexed.get(i) {
                Some(c) => *c,
                None => split(INDEXED[if i < 8 { i } else { i - 8 }]),
            },
            // 64 and 65 are the window's text (what automatic means) and its background.
            Base::Indexed(65) => [255; 3],
            Base::Indexed(_) => return None,
        };
        Some(tinted(c, self.tint))
    }

    /// The colour of text and lines, and what a save has to write instead of its value. The
    /// theme's black text colour is what automatic means: it follows the app's own colours.
    pub fn line(&self, p: &Palette) -> (Option<[u8; 3]>, Option<Arc<str>>) {
        let c = self.resolve(p);
        if self.base == Base::Theme(1) && c == Some([0; 3]) {
            return (None, None);
        }
        (c, c.and_then(|_| self.kept_attrs(p)))
    }

    /// The colour of a solid fill: the window's own colours are black and white there.
    pub fn solid(&self, p: &Palette) -> Option<[u8; 3]> {
        match self.base {
            Base::Auto | Base::Indexed(64) => Some([0; 3]),
            _ => self.resolve(p),
        }
    }

    /// Whether the value of the colour says all there is to it.
    pub fn is_plain(&self) -> bool {
        matches!(self.base, Base::Rgb(_)) && self.tint_text.is_none()
    }

    /// The attributes that name the colour, unless its value says as much, or a saved file cannot
    /// name it like this.
    fn kept_attrs(&self, p: &Palette) -> Option<Arc<str>> {
        if self.is_plain() || (matches!(self.base, Base::Theme(_)) && !p.theme_kept) {
            return None;
        }
        let mut s = match self.base {
            Base::Auto => "auto=\"1\"".to_string(),
            Base::Rgb(c) => rgb_attrs(c),
            Base::Theme(i) => format!("theme=\"{i}\""),
            Base::Indexed(i) => format!("indexed=\"{i}\""),
        };
        if let Some(t) = &self.tint_text {
            s.push_str(&format!(" tint=\"{t}\""));
        }
        Some(s.into())
    }
}
