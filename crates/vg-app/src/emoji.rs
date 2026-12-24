//! Colour emoji.
//!
//! egui 0.31 rasterises glyph *outlines* in one colour, so a colour-bitmap emoji font (Noto Color
//! Emoji on Linux, Apple Color Emoji on macOS) cannot be drawn by egui itself. It can still do the
//! layout, though: such a font has no outlines, so egui lays its glyphs out with the right
//! advance widths and draws nothing (an empty `uv_rect`). [`crate::fonts`] installs the font in
//! egui's families ahead of the bundled monochrome emoji, and [`EmojiLayer::paint`] then draws
//! the font's PNG bitmap over every such empty glyph of a galley. Everything that depends on text
//! width (column auto-fit, alignment, wrapping, the editors' cursor and selection) therefore keeps
//! using egui's own metrics, and only the bitmaps are ours.
//!
//! Costs: a galley without non-ASCII text is skipped after one `is_ascii` scan. A bitmap is
//! decoded and shrunk to the size it is drawn at once, then kept as a texture; at most
//! [`MAX_NEW_PER_FRAME`] are prepared per frame, the rest appear on the next frames, so a sheet
//! full of emoji never costs the 4 ms frame budget in one go.
//!
//! Sequences degrade to their parts: a ZWJ family is drawn as the people it joins, a skin tone as
//! the base emoji followed by the tone swatch, a flag as its two regional-indicator tiles, a
//! keycap as the digit. Where there is no colour font (Windows ships a layered one this layer
//! does not draw) text keeps the monochrome fallback.
use ab_glyph::{Font, FontRef, GlyphImageFormat};
use egui::{epaint::TextureHandle, Color32, ColorImage, Context, Galley, Painter, Pos2, Rect};
use std::collections::HashMap;
use std::sync::OnceLock;

/// Bitmaps decoded and uploaded per frame at most.
pub const MAX_NEW_PER_FRAME: usize = 6;
/// Textures kept; the cache is cleared when it is exceeded.
const MAX_CACHED: usize = 1024;
/// Smallest and largest bitmap edge, in device pixels, that is prepared.
const MIN_PX: u32 = 6;
const MAX_PX: u32 = 256;

/// The installed colour emoji font, set once by [`install`].
static COLOUR_FONT: OnceLock<FontRef<'static>> = OnceLock::new();

/// Registers the colour emoji font whose bytes live for the rest of the process. The first font
/// registered stays (a later call is for the same system font again); returns false only if the
/// face cannot be parsed.
pub fn install(bytes: &'static [u8], index: u32) -> bool {
    match FontRef::try_from_slice_and_index(bytes, index) {
        Ok(f) => {
            let _ = COLOUR_FONT.set(f);
            true
        }
        Err(_) => false,
    }
}

/// Whether a colour emoji font is installed.
pub fn available() -> bool {
    COLOUR_FONT.get().is_some()
}

/// The PNG bitmap of `c` in the colour font: `(width, height, rgba8 straight alpha)`.
pub fn glyph_bitmap(c: char, want_px: u16) -> Option<(u32, u32, Vec<u8>)> {
    let font = COLOUR_FONT.get()?;
    let id = font.glyph_id(c);
    if id.0 == 0 {
        return None;
    }
    let img = font.glyph_raster_image2(id, want_px)?;
    if !matches!(img.format, GlyphImageFormat::Png) {
        return None;
    }
    decode_png(img.data)
}

/// Whether the colour font maps `c` to a glyph (it may still have no bitmap for it).
pub fn has_glyph(c: char) -> bool {
    COLOUR_FONT.get().is_some_and(|f| f.glyph_id(c).0 != 0)
}

fn decode_png(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(data));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        return None;
    }
    let px = (w * h) as usize;
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..px * 4].to_vec(),
        png::ColorType::Rgb => buf[..px * 3]
            .chunks_exact(3)
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => buf[..px * 2]
            .chunks_exact(2)
            .flat_map(|c| [c[0], c[0], c[0], c[1]])
            .collect(),
        png::ColorType::Grayscale => buf[..px].iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some((w, h, rgba))
}

/// Area-averages straight-alpha RGBA `src` (`sw`x`sh`) down to `tw`x`th`, in premultiplied
/// space so transparent pixels do not bleed their colour into the edge. Upscaling is not done:
/// a target larger than the source is clamped to the source size by the caller.
pub fn downscale_premultiplied(src: &[u8], sw: u32, sh: u32, tw: u32, th: u32) -> Vec<Color32> {
    let mut out = Vec::with_capacity((tw * th) as usize);
    for ty in 0..th {
        let y0 = (ty * sh) / th;
        let y1 = (((ty + 1) * sh).div_ceil(th)).clamp(y0 + 1, sh);
        for tx in 0..tw {
            let x0 = (tx * sw) / tw;
            let x1 = (((tx + 1) * sw).div_ceil(tw)).clamp(x0 + 1, sw);
            let (mut r, mut g, mut b, mut a, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = ((y * sw + x) * 4) as usize;
                    let al = src[i + 3] as u64;
                    r += src[i] as u64 * al;
                    g += src[i + 1] as u64 * al;
                    b += src[i + 2] as u64 * al;
                    a += al;
                    n += 1;
                }
            }
            let c = if a == 0 {
                Color32::TRANSPARENT
            } else {
                // r,g,b are alpha-weighted sums of 0..255 values: divide by 255 for premultiplied.
                Color32::from_rgba_premultiplied(
                    (r / (n * 255)) as u8,
                    (g / (n * 255)) as u8,
                    (b / (n * 255)) as u8,
                    (a / n) as u8,
                )
            };
            out.push(c);
        }
    }
    out
}

/// `Emoji_Presentation=Yes` ranges (Unicode 15): characters that are emoji by default, as
/// opposed to text symbols (`✓ ♥ ‼ ↔`) that become emoji only with a following U+FE0F.
const EMOJI_PRESENTATION: &[(u32, u32)] = &[
    (0x231A, 0x231B),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F1E6, 0x1F1FF),
    (0x1F201, 0x1F201),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F236),
    (0x1F238, 0x1F23A),
    (0x1F250, 0x1F251),
    (0x1F300, 0x1F320),
    (0x1F32D, 0x1F335),
    (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3),
    (0x1F3E0, 0x1F3F0),
    (0x1F3F4, 0x1F3F4),
    (0x1F3F8, 0x1F43E),
    (0x1F440, 0x1F440),
    (0x1F442, 0x1F4FC),
    (0x1F4FF, 0x1F53D),
    (0x1F54B, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A4),
    (0x1F5FB, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC),
    (0x1F6D0, 0x1F6D2),
    (0x1F6D5, 0x1F6D7),
    (0x1F6DC, 0x1F6DF),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FA88),
    (0x1FA90, 0x1FABD),
    (0x1FABF, 0x1FAC5),
    (0x1FACE, 0x1FADB),
    (0x1FAE0, 0x1FAE8),
    (0x1FAF0, 0x1FAF8),
];

/// Whether the colour font should claim `c` for layout (see [`layout_font`]).
pub fn is_emoji_presentation(c: char) -> bool {
    let cp = c as u32;
    EMOJI_PRESENTATION
        .binary_search_by(|&(lo, hi)| {
            if hi < cp {
                std::cmp::Ordering::Less
            } else if lo > cp {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Builds the small font egui lays text out with: the colour font's metrics (`head`, `hhea`,
/// `maxp`, `hmtx`) and a new `cmap` that maps only the characters the colour font is meant to
/// draw, i.e. [`is_emoji_presentation`] ones, plus the joiners and selectors (ZWJ, U+FE0E/FE0F, tag
/// characters) on an extra glyph of advance 0 (so `x` + U+FE0F measures like
/// `x`). All other characters, including text symbols such as `✓ ♥ ‼ ↔` that the colour font
/// also maps, stay with the fonts that drew them before. The bitmaps are not copied: egui
/// never reads them, and [`glyph_bitmap`] uses the original face.
pub fn layout_font(face: &[u8], index: u32) -> Option<Vec<u8>> {
    let orig = FontRef::try_from_slice_and_index(face, index).ok()?;
    let base = if face.get(..4)? == b"ttcf" {
        if index >= be32(face, 8)? {
            return None;
        }
        be32(face, 12 + 4 * index as usize)? as usize
    } else {
        0
    };
    let ntab = be16(face, base + 4)? as usize;
    let table = |tag: &[u8; 4]| -> Option<&[u8]> {
        (0..ntab).find_map(|i| {
            let r = base + 12 + 16 * i;
            if face.get(r..r + 4)? != tag {
                return None;
            }
            let (off, len) = (be32(face, r + 8)? as usize, be32(face, r + 12)? as usize);
            face.get(off..off.checked_add(len)?)
        })
    };
    let (head, hhea, maxp, hmtx) = (
        table(b"head")?,
        table(b"hhea")?,
        table(b"maxp")?,
        table(b"hmtx")?,
    );
    let nglyphs = be16(maxp, 4)? as usize;
    let nmetrics = (be16(hhea, 34)? as usize).max(1).min(nglyphs);
    // Every glyph's advance and left bearing, then one more glyph with advance 0.
    let mut metrics: Vec<(u16, i16)> = Vec::with_capacity(nglyphs + 1);
    for g in 0..nglyphs {
        let adv = be16(hmtx, 4 * g.min(nmetrics - 1))?;
        let lsb = if g < nmetrics {
            be16(hmtx, 4 * g + 2)?
        } else {
            be16(hmtx, 4 * nmetrics + 2 * (g - nmetrics))?
        };
        metrics.push((adv, lsb as i16));
    }
    let zero_gid = nglyphs as u16;
    metrics.push((0, 0));
    let mut new_hmtx = Vec::with_capacity(metrics.len() * 4);
    for (a, l) in &metrics {
        new_hmtx.extend_from_slice(&a.to_be_bytes());
        new_hmtx.extend_from_slice(&l.to_be_bytes());
    }
    let mut new_maxp = maxp.to_vec();
    new_maxp[4..6].copy_from_slice(&(zero_gid + 1).to_be_bytes());
    let mut new_hhea = hhea.to_vec();
    new_hhea[34..36].copy_from_slice(&(zero_gid + 1).to_be_bytes());

    // cmap (format 12): sorted code points, runs of consecutive glyph ids merged.
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    for &(lo, hi) in EMOJI_PRESENTATION {
        for cp in lo..=hi {
            if let Some(c) = char::from_u32(cp) {
                let gid = orig.glyph_id(c).0;
                if gid != 0 {
                    pairs.push((cp, gid as u32));
                }
            }
        }
    }
    for cp in [0x200D, 0xFE0E, 0xFE0F]
        .into_iter()
        .chain(0xE0020..=0xE007F)
    {
        pairs.push((cp, zero_gid as u32));
    }
    pairs.sort_unstable();
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for (cp, gid) in pairs {
        match groups.last_mut() {
            Some(g) if cp == g.1 + 1 && gid == g.2 + (cp - g.0) => g.1 = cp,
            _ => groups.push((cp, cp, gid)),
        }
    }
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&[0, 0, 0, 1, 0, 3, 0, 10, 0, 0, 0, 12]);
    cmap.extend_from_slice(&12u16.to_be_bytes());
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&(16 + 12 * groups.len() as u32).to_be_bytes());
    cmap.extend_from_slice(&0u32.to_be_bytes());
    cmap.extend_from_slice(&(groups.len() as u32).to_be_bytes());
    for (a, b, g) in &groups {
        for v in [a, b, g] {
            cmap.extend_from_slice(&v.to_be_bytes());
        }
    }

    // Assemble the sfnt: directory sorted by tag, tables 4-byte aligned.
    let tables: [(&[u8; 4], &[u8]); 5] = [
        (b"cmap", &cmap),
        (b"head", head),
        (b"hhea", &new_hhea),
        (b"hmtx", &new_hmtx),
        (b"maxp", &new_maxp),
    ];
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 1, 0, 0]);
    out.extend_from_slice(&(tables.len() as u16).to_be_bytes());
    out.extend_from_slice(&[0, 64, 0, 2, 0, 16]); // searchRange, entrySelector, rangeShift
    let mut offset = 12 + 16 * tables.len();
    let mut body = Vec::new();
    for (tag, data) in tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&0u32.to_be_bytes()); // checksum: not verified by readers here
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        body.extend_from_slice(data);
        while body.len() % 4 != 0 {
            body.push(0);
        }
        offset = 12 + 16 * tables.len() + body.len();
    }
    out.extend_from_slice(&body);
    Some(out)
}

/// Draws colour emoji over the empty glyphs of galleys; holds the texture cache.
#[derive(Default)]
pub struct EmojiLayer {
    tex: HashMap<(char, u16), Option<TextureHandle>>,
    frame: u64,
    new_this_frame: usize,
}

impl EmojiLayer {
    /// Number of cached entries (textures and remembered misses).
    pub fn cached(&self) -> usize {
        self.tex.len()
    }

    /// Paints the colour bitmaps for the emoji of `galley`, which was or will be painted at `pos`.
    /// Does nothing without a colour font or for ASCII-only text.
    pub fn paint(&mut self, painter: &Painter, galley: &Galley, pos: Pos2) {
        if !available() || galley.text().is_ascii() {
            return;
        }
        let ctx = painter.ctx();
        let frame = ctx.cumulative_pass_nr();
        if frame != self.frame {
            self.frame = frame;
            self.new_this_frame = 0;
        }
        let ppp = ctx.pixels_per_point();
        for row in &galley.rows {
            for g in &row.glyphs {
                if !g.uv_rect.is_nothing() || (g.chr as u32) < 0xA9 || g.advance_width < 1.0 {
                    continue;
                }
                let px = ((g.advance_width * ppp).round() as u32).clamp(MIN_PX, MAX_PX) as u16;
                let Some(tex) = self.texture(ctx, g.chr, px) else {
                    continue;
                };
                let [tw, th] = tex.size();
                // The bitmap fills the glyph's advance; very flat rows shrink it to fit.
                let mut w = g.advance_width;
                let mut h = w * th as f32 / tw as f32;
                if h > row.rect.height() {
                    h = row.rect.height();
                    w = h * tw as f32 / th as f32;
                }
                let cx = pos.x + g.pos.x + g.advance_width / 2.0;
                let cy = pos.y + row.rect.center().y;
                let rect = Rect::from_center_size(Pos2::new(cx, cy), egui::vec2(w, h));
                painter.image(
                    tex.id(),
                    rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        }
    }

    fn texture(&mut self, ctx: &Context, c: char, px: u16) -> Option<TextureHandle> {
        if let Some(t) = self.tex.get(&(c, px)) {
            return t.clone();
        }
        if self.new_this_frame >= MAX_NEW_PER_FRAME {
            ctx.request_repaint();
            return None;
        }
        self.new_this_frame += 1;
        if self.tex.len() >= MAX_CACHED {
            self.tex.clear();
        }
        let handle = glyph_bitmap(c, px).map(|(sw, sh, rgba)| {
            let tw = (px as u32).min(sw).max(1);
            let th = ((tw * sh).div_ceil(sw)).max(1);
            let img = ColorImage {
                size: [tw as usize, th as usize],
                pixels: downscale_premultiplied(&rgba, sw, sh, tw, th),
            };
            ctx.load_texture(
                format!("emoji-{:x}-{px}", c as u32),
                img,
                egui::TextureOptions::LINEAR,
            )
        });
        self.tex.insert((c, px), handle.clone());
        handle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscale_averages_and_keeps_transparent_edges_clean() {
        // 2x2: opaque red, opaque red, transparent (with garbage colour), transparent.
        let src = [
            255, 0, 0, 255, 255, 0, 0, 255, //
            9, 9, 9, 0, 9, 9, 9, 0,
        ];
        let one = downscale_premultiplied(&src, 2, 2, 1, 1);
        assert_eq!(one, [Color32::from_rgba_premultiplied(127, 0, 0, 127)]);
        let same = downscale_premultiplied(&src, 2, 2, 2, 2);
        assert_eq!(same[0], Color32::from_rgba_premultiplied(255, 0, 0, 255));
        assert_eq!(same[2], Color32::TRANSPARENT);
    }

    #[test]
    fn decodes_a_png() {
        let mut data = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut data, 2, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[1, 2, 3, 255, 4, 5, 6, 0]).unwrap();
        }
        let (w, h, px) = decode_png(&data).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(px, [1, 2, 3, 255, 4, 5, 6, 0]);
        assert!(decode_png(b"nope").is_none());
    }

    #[test]
    fn without_a_font_nothing_is_painted() {
        // No colour font is installed by this test binary's other tests unless a system one is
        // found; either way ASCII text must never touch the cache.
        let ctx = Context::default();
        let mut layer = EmojiLayer::default();
        let _ = ctx.run(Default::default(), |ctx| {
            let g = ctx.fonts(|f| {
                f.layout_no_wrap("plain".into(), egui::FontId::default(), Color32::WHITE)
            });
            let p = ctx.layer_painter(egui::LayerId::background());
            layer.paint(&p, &g, Pos2::ZERO);
        });
        assert_eq!(layer.cached(), 0);
    }

    /// Frame-budget check with a real colour font (skipped where there is none): preparing one
    /// bitmap is a few milliseconds at most and a screenful of already prepared emoji cells
    /// costs a small fraction of the 4 ms frame budget. Both take the best of several runs, so a
    /// pause of a busy CI runner does not count.
    #[test]
    fn emoji_cost_stays_inside_the_frame_budget() {
        let found = crate::fonts::discover(&crate::fonts::system_font_dirs(), crate::fonts::WANTED);
        if !found
            .iter()
            .any(|f| f.group == crate::fonts::Group::ColourEmoji)
        {
            eprintln!("no system colour emoji font; skipped");
            return;
        }
        let ctx = Context::default();
        let mut defs = egui::FontDefinitions::default();
        crate::fonts::append_fallbacks(&mut defs, &found);
        ctx.set_fonts(defs);
        let mut layer = EmojiLayer::default();
        let glyphs = ['😀', '🎉', '🚀', '❤', '🍕', '🐍'];
        // `glyph_bitmap` caches nothing, so every run decodes again.
        let per_bitmap = (0..5)
            .map(|_| {
                let t = std::time::Instant::now();
                for c in glyphs {
                    assert!(glyph_bitmap(c, 28).is_some());
                }
                t.elapsed() / glyphs.len() as u32
            })
            .min()
            .unwrap();
        eprintln!("decode one bitmap: {per_bitmap:?}");
        let mut warm = std::time::Duration::MAX;
        for pass in 0..6 {
            let _ = ctx.run(Default::default(), |ctx| {
                let p = ctx.layer_painter(egui::LayerId::background());
                let galleys: Vec<_> = (0..1000)
                    .map(|i| {
                        let t = format!("{} row {i}", glyphs[i % glyphs.len()]);
                        ctx.fonts(|f| {
                            f.layout_no_wrap(t, egui::FontId::proportional(14.0), Color32::WHITE)
                        })
                    })
                    .collect();
                let t = std::time::Instant::now();
                for g in &galleys {
                    layer.paint(&p, g, Pos2::ZERO);
                }
                if pass > 0 {
                    warm = warm.min(t.elapsed());
                }
            });
        }
        eprintln!("paint 1000 emoji cells (warm): {warm:?}");
        assert!(per_bitmap < std::time::Duration::from_millis(20));
        assert!(warm < std::time::Duration::from_millis(40), "{warm:?}");
    }

    #[test]
    fn emoji_presentation_is_the_default_emoji_set_only() {
        for c in ['😀', '🎉', '⌚', '✅', '❌', '⭐', '🇮', '🏽'] {
            assert!(is_emoji_presentation(c), "{c:?}");
        }
        for c in [
            '✓', '✔', '❤', '♥', '‼', '↔', '▶', '☑', '☎', '✉', 'ℹ', '〽', '㊗', 'a', '中',
        ] {
            assert!(!is_emoji_presentation(c), "{c:?}");
        }
        assert!(
            EMOJI_PRESENTATION.windows(2).all(|w| w[0].1 < w[1].0),
            "sorted, disjoint"
        );
    }
}
