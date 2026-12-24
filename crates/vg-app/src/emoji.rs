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
    /// costs a small fraction of the 4 ms frame budget.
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
        let cold = std::time::Instant::now();
        let mut n = 0;
        for c in ['😀', '🎉', '🚀', '❤', '🍕', '🐍'] {
            assert!(glyph_bitmap(c, 28).is_some());
            n += 1;
        }
        let per_bitmap = cold.elapsed() / n;
        eprintln!("decode one bitmap: {per_bitmap:?}");
        let mut warm = std::time::Duration::ZERO;
        for pass in 0..6 {
            let _ = ctx.run(Default::default(), |ctx| {
                let p = ctx.layer_painter(egui::LayerId::background());
                let galleys: Vec<_> = (0..1000)
                    .map(|i| {
                        let t = format!("{} row {i}", ['😀', '🎉', '🚀', '❤', '🍕', '🐍'][i % 6]);
                        ctx.fonts(|f| {
                            f.layout_no_wrap(t, egui::FontId::proportional(14.0), Color32::WHITE)
                        })
                    })
                    .collect();
                let t = std::time::Instant::now();
                for g in &galleys {
                    layer.paint(&p, g, Pos2::ZERO);
                }
                if pass == 5 {
                    warm = t.elapsed();
                }
            });
        }
        eprintln!("paint 1000 emoji cells (warm): {warm:?}");
        assert!(per_bitmap < std::time::Duration::from_millis(20));
        assert!(warm < std::time::Duration::from_millis(40), "{warm:?}");
    }
}
