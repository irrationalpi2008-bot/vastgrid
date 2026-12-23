//! Test support: a deterministic CPU rasterizer for egui output (no GPU needed, identical on
//! Linux, Windows and macOS CI runners) and a tiny PNG codec for committed snapshots.
#![allow(dead_code)]
pub mod keys;
pub mod wait;
use egui::epaint::{ClippedPrimitive, ImageData, Primitive, TextureId};
use egui::{Color32, TexturesDelta};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

/// Premultiplied sRGBA texture.
struct Tex {
    w: usize,
    h: usize,
    px: Vec<Color32>,
}

/// Textures uploaded by egui, shared between the harness (which feeds deltas) and the test.
#[derive(Default)]
pub struct TexStore {
    textures: HashMap<TextureId, Tex>,
}

/// `egui_kittest::TestRenderer` that just records texture uploads.
pub struct CpuRenderer(pub Rc<RefCell<TexStore>>);

impl egui_kittest::TestRenderer for CpuRenderer {
    fn handle_delta(&mut self, delta: &TexturesDelta) {
        let mut store = self.0.borrow_mut();
        for (id, d) in &delta.set {
            let (w, h, px): (usize, usize, Vec<Color32>) = match &d.image {
                ImageData::Color(img) => (img.size[0], img.size[1], img.pixels.clone()),
                ImageData::Font(f) => (f.size[0], f.size[1], f.srgba_pixels(None).collect()),
            };
            match d.pos {
                None => {
                    store.textures.insert(*id, Tex { w, h, px });
                }
                Some([x0, y0]) => {
                    if let Some(t) = store.textures.get_mut(id) {
                        for y in 0..h {
                            for x in 0..w {
                                if x0 + x < t.w && y0 + y < t.h {
                                    t.px[(y0 + y) * t.w + x0 + x] = px[y * w + x];
                                }
                            }
                        }
                    }
                }
            }
        }
        for id in &delta.free {
            store.textures.remove(id);
        }
    }
}

/// An RGBA8 image.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub w: usize,
    pub h: usize,
    pub px: Vec<[u8; 4]>,
}

fn sample(t: &Tex, u: f32, v: f32) -> [f32; 4] {
    // Bilinear, clamp to edge.
    let x = u * t.w as f32 - 0.5;
    let y = v * t.h as f32 - 0.5;
    let x0 = x.floor();
    let y0 = y.floor();
    let fx = x - x0;
    let fy = y - y0;
    let at = |xi: f32, yi: f32| {
        let xi = (xi.max(0.0) as usize).min(t.w - 1);
        let yi = (yi.max(0.0) as usize).min(t.h - 1);
        let c = t.px[yi * t.w + xi];
        [c.r() as f32, c.g() as f32, c.b() as f32, c.a() as f32]
    };
    let a = at(x0, y0);
    let b = at(x0 + 1.0, y0);
    let c = at(x0, y0 + 1.0);
    let d = at(x0 + 1.0, y0 + 1.0);
    let mut out = [0.0; 4];
    for i in 0..4 {
        let top = a[i] + (b[i] - a[i]) * fx;
        let bot = c[i] + (d[i] - c[i]) * fx;
        out[i] = top + (bot - top) * fy;
    }
    out
}

/// Rasterizes tessellated egui output into an opaque image (premultiplied alpha blending in
/// gamma space, like egui's own renderers).
pub fn rasterize(
    store: &TexStore,
    prims: &[ClippedPrimitive],
    ppp: f32,
    w: usize,
    h: usize,
) -> Image {
    let mut buf = vec![[0.0f32; 4]; w * h];
    for p in prims {
        let Primitive::Mesh(mesh) = &p.primitive else {
            continue;
        };
        let Some(tex) = store.textures.get(&mesh.texture_id) else {
            continue;
        };
        let clip = p.clip_rect;
        let cx0 = ((clip.min.x * ppp).round().max(0.0) as usize).min(w);
        let cy0 = ((clip.min.y * ppp).round().max(0.0) as usize).min(h);
        let cx1 = ((clip.max.x * ppp).round().max(0.0) as usize).min(w);
        let cy1 = ((clip.max.y * ppp).round().max(0.0) as usize).min(h);
        for tri in mesh.indices.chunks_exact(3) {
            let v = [
                &mesh.vertices[tri[0] as usize],
                &mesh.vertices[tri[1] as usize],
                &mesh.vertices[tri[2] as usize],
            ];
            let p: Vec<(f32, f32)> = v.iter().map(|v| (v.pos.x * ppp, v.pos.y * ppp)).collect();
            let area =
                (p[1].0 - p[0].0) * (p[2].1 - p[0].1) - (p[2].0 - p[0].0) * (p[1].1 - p[0].1);
            if area.abs() < 1e-9 {
                continue;
            }
            let minx = p
                .iter()
                .map(|q| q.0)
                .fold(f32::MAX, f32::min)
                .floor()
                .max(cx0 as f32) as usize;
            let maxx = (p.iter().map(|q| q.0).fold(f32::MIN, f32::max).ceil() as usize).min(cx1);
            let miny = p
                .iter()
                .map(|q| q.1)
                .fold(f32::MAX, f32::min)
                .floor()
                .max(cy0 as f32) as usize;
            let maxy = (p.iter().map(|q| q.1).fold(f32::MIN, f32::max).ceil() as usize).min(cy1);
            for y in miny..maxy {
                for x in minx..maxx {
                    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                    let e = |a: (f32, f32), b: (f32, f32)| {
                        (b.0 - a.0) * (py - a.1) - (b.1 - a.1) * (px - a.0)
                    };
                    let w0 = e(p[1], p[2]) / area;
                    let w1 = e(p[2], p[0]) / area;
                    let w2 = e(p[0], p[1]) / area;
                    if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                        continue;
                    }
                    let u = w0 * v[0].uv.x + w1 * v[1].uv.x + w2 * v[2].uv.x;
                    let vv = w0 * v[0].uv.y + w1 * v[1].uv.y + w2 * v[2].uv.y;
                    let t = sample(tex, u, vv);
                    let col = |c: Color32| [c.r() as f32, c.g() as f32, c.b() as f32, c.a() as f32];
                    let (c0, c1, c2) = (col(v[0].color), col(v[1].color), col(v[2].color));
                    let mut src = [0.0f32; 4];
                    for i in 0..4 {
                        let vc = w0 * c0[i] + w1 * c1[i] + w2 * c2[i];
                        src[i] = vc * t[i] / 255.0;
                    }
                    let d = &mut buf[y * w + x];
                    let inv = 1.0 - src[3] / 255.0;
                    for i in 0..4 {
                        d[i] = src[i] + d[i] * inv;
                    }
                }
            }
        }
    }
    Image {
        w,
        h,
        px: buf
            .iter()
            .map(|c| {
                [
                    c[0].round().clamp(0.0, 255.0) as u8,
                    c[1].round().clamp(0.0, 255.0) as u8,
                    c[2].round().clamp(0.0, 255.0) as u8,
                    255,
                ]
            })
            .collect(),
    }
}

/// Renders the harness' last frame.
pub fn render<S>(h: &egui_kittest::Harness<'_, S>, store: &Rc<RefCell<TexStore>>) -> Image {
    let out = h.output();
    let ppp = out.pixels_per_point;
    let prims = h.ctx.tessellate(out.shapes.clone(), ppp);
    let rect = h.ctx.screen_rect();
    let w = (rect.width() * ppp).round() as usize;
    let hgt = (rect.height() * ppp).round() as usize;
    rasterize(&store.borrow(), &prims, ppp, w, hgt)
}

// ---------------------------------------------------------------------------------------------
// PNG: RGB8, per-row Sub/Up filter, zlib with fixed-Huffman LZ77 deflate. The decoder reads
// what the encoder writes (stored and fixed-Huffman blocks).

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, t) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *t = c;
    }
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = table[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    fn bits(&mut self, v: u32, n: u32) {
        self.acc |= (v as u64) << self.n;
        self.n += n;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }
    /// Huffman codes are sent most significant bit first.
    fn code(&mut self, code: u32, len: u32) {
        let mut r = 0;
        for i in 0..len {
            r |= ((code >> i) & 1) << (len - 1 - i);
        }
        self.bits(r, len);
    }
    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.out.push(self.acc as u8);
        }
        self.out
    }
}

fn lit(w: &mut BitWriter, sym: u32) {
    match sym {
        0..=143 => w.code(0x30 + sym, 8),
        144..=255 => w.code(0x190 + sym - 144, 9),
        256..=279 => w.code(sym - 256, 7),
        _ => w.code(0xC0 + sym - 280, 8),
    }
}

fn deflate_fixed(data: &[u8]) -> Vec<u8> {
    let mut w = BitWriter {
        out: Vec::new(),
        acc: 0,
        n: 0,
    };
    w.bits(1, 1); // final block
    w.bits(1, 2); // fixed Huffman
    let mut head = vec![usize::MAX; 1 << 15];
    let mut prev = vec![usize::MAX; data.len()];
    let hash = |i: usize| -> usize {
        ((data[i] as usize) << 10 ^ (data[i + 1] as usize) << 5 ^ data[i + 2] as usize) & 0x7FFF
    };
    let mut i = 0;
    while i < data.len() {
        let mut best = (0usize, 0usize);
        if i + 3 <= data.len() {
            let hsh = hash(i);
            let mut cand = head[hsh];
            let mut tries = 0;
            while cand != usize::MAX && i - cand <= 32_768 && tries < 32 {
                let max = (data.len() - i).min(258);
                let mut l = 0;
                while l < max && data[cand + l] == data[i + l] {
                    l += 1;
                }
                if l > best.0 {
                    best = (l, i - cand);
                    if l == max {
                        break;
                    }
                }
                cand = prev[cand];
                tries += 1;
            }
            prev[i] = head[hsh];
            head[hsh] = i;
        }
        if best.0 >= 3 {
            let (len, dist) = best;
            let li = LEN_BASE
                .iter()
                .rposition(|&b| b as usize <= len)
                .unwrap_or(0);
            lit(&mut w, 257 + li as u32);
            w.bits((len - LEN_BASE[li] as usize) as u32, LEN_EXTRA[li] as u32);
            let di = DIST_BASE
                .iter()
                .rposition(|&b| b as usize <= dist)
                .unwrap_or(0);
            w.code(di as u32, 5);
            w.bits(
                (dist - DIST_BASE[di] as usize) as u32,
                DIST_EXTRA[di] as u32,
            );
            let end = (i + len).min(data.len().saturating_sub(2));
            for (k, p) in prev.iter_mut().enumerate().take(end).skip(i + 1) {
                let hsh = hash(k);
                *p = head[hsh];
                head[hsh] = k;
            }
            i += len;
        } else {
            lit(&mut w, data[i] as u32);
            i += 1;
        }
    }
    lit(&mut w, 256);
    w.finish()
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Result<u32, String> {
        let b = *self.data.get(self.pos).ok_or("truncated deflate stream")?;
        let v = (b >> self.bit) & 1;
        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.pos += 1;
        }
        Ok(v as u32)
    }
    fn bits(&mut self, n: u32) -> Result<u32, String> {
        let mut v = 0;
        for i in 0..n {
            v |= self.bit()? << i;
        }
        Ok(v)
    }
    fn msb(&mut self, n: u32) -> Result<u32, String> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Ok(v)
    }
    fn fixed_sym(&mut self) -> Result<u32, String> {
        let mut c = self.msb(7)?;
        if c <= 23 {
            return Ok(256 + c);
        }
        c = (c << 1) | self.bit()?;
        if (0x30..=0xBF).contains(&c) {
            return Ok(c - 0x30);
        }
        if (0xC0..=0xC7).contains(&c) {
            return Ok(280 + c - 0xC0);
        }
        c = (c << 1) | self.bit()?;
        if (0x190..=0x1FF).contains(&c) {
            return Ok(144 + c - 0x190);
        }
        Err("bad fixed Huffman code".into())
    }
}

fn inflate(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut r = BitReader {
        data,
        pos: 0,
        bit: 0,
    };
    let mut out = Vec::new();
    loop {
        let last = r.bits(1)?;
        match r.bits(2)? {
            0 => {
                if r.bit != 0 {
                    r.bit = 0;
                    r.pos += 1;
                }
                let len = u16::from_le_bytes([data[r.pos], data[r.pos + 1]]) as usize;
                r.pos += 4;
                out.extend_from_slice(data.get(r.pos..r.pos + len).ok_or("truncated")?);
                r.pos += len;
            }
            1 => loop {
                let s = r.fixed_sym()?;
                if s < 256 {
                    out.push(s as u8);
                } else if s == 256 {
                    break;
                } else {
                    let li = (s - 257) as usize;
                    let len = *LEN_BASE.get(li).ok_or("bad length")? as usize
                        + r.bits(LEN_EXTRA[li] as u32)? as usize;
                    let di = r.msb(5)? as usize;
                    let dist = *DIST_BASE.get(di).ok_or("bad distance")? as usize
                        + r.bits(DIST_EXTRA[di] as u32)? as usize;
                    let start = out.len().checked_sub(dist).ok_or("bad distance")?;
                    for k in 0..len {
                        out.push(out[start + k]);
                    }
                }
            },
            _ => return Err("unsupported deflate block (only stored/fixed)".into()),
        }
        if last == 1 {
            return Ok(out);
        }
    }
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut c = kind.to_vec();
    c.extend_from_slice(data);
    out.extend_from_slice(&c);
    out.extend_from_slice(&crc32(&c).to_be_bytes());
}

/// Encodes an opaque RGB PNG.
pub fn encode_png(img: &Image) -> Vec<u8> {
    let stride = img.w * 3;
    let mut raw = Vec::with_capacity((stride + 1) * img.h);
    let mut prev = vec![0u8; stride];
    let mut row = vec![0u8; stride];
    for y in 0..img.h {
        for x in 0..img.w {
            row[x * 3..x * 3 + 3].copy_from_slice(&img.px[y * img.w + x][..3]);
        }
        let sub: Vec<u8> = (0..stride)
            .map(|i| row[i].wrapping_sub(if i >= 3 { row[i - 3] } else { 0 }))
            .collect();
        let up: Vec<u8> = (0..stride).map(|i| row[i].wrapping_sub(prev[i])).collect();
        let cost = |v: &[u8]| {
            v.iter()
                .map(|&b| (b as i8).unsigned_abs() as u32)
                .sum::<u32>()
        };
        if cost(&up) < cost(&sub) {
            raw.push(2);
            raw.extend_from_slice(&up);
        } else {
            raw.push(1);
            raw.extend_from_slice(&sub);
        }
        std::mem::swap(&mut prev, &mut row);
    }
    let mut z = vec![0x78, 0x01];
    z.extend_from_slice(&deflate_fixed(&raw));
    z.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&(img.w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(img.h as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Decodes PNGs written by [`encode_png`].
pub fn decode_png(bytes: &[u8]) -> Result<Image, String> {
    if bytes.get(..8) != Some(b"\x89PNG\r\n\x1a\n") {
        return Err("not a PNG".into());
    }
    let mut pos = 8;
    let (mut w, mut h) = (0usize, 0usize);
    let mut idat = Vec::new();
    while pos + 8 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().map_err(|_| "bad")?) as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let data = bytes.get(pos + 8..pos + 8 + len).ok_or("truncated chunk")?;
        match kind {
            b"IHDR" => {
                w = u32::from_be_bytes(data[0..4].try_into().map_err(|_| "bad")?) as usize;
                h = u32::from_be_bytes(data[4..8].try_into().map_err(|_| "bad")?) as usize;
                if data[8] != 8 || data[9] != 2 {
                    return Err("only RGB8 PNGs are supported".into());
                }
            }
            b"IDAT" => idat.extend_from_slice(data),
            _ => {}
        }
        pos += 12 + len;
    }
    let raw = inflate(idat.get(2..).ok_or("empty IDAT")?)?;
    let stride = w * 3;
    let mut prev = vec![0u8; stride];
    let mut px = Vec::with_capacity(w * h);
    for y in 0..h {
        let line = raw
            .get(y * (stride + 1)..(y + 1) * (stride + 1))
            .ok_or("truncated image data")?;
        let mut row = line[1..].to_vec();
        for i in 0..stride {
            let a = if i >= 3 { row[i - 3] } else { 0 };
            let b = prev[i];
            let c = if i >= 3 { prev[i - 3] } else { 0 };
            row[i] = row[i].wrapping_add(match line[0] {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((a as u16 + b as u16) / 2) as u8,
                4 => {
                    let p = a as i16 + b as i16 - c as i16;
                    let (pa, pb, pc) = (
                        (p - a as i16).abs(),
                        (p - b as i16).abs(),
                        (p - c as i16).abs(),
                    );
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
                f => return Err(format!("bad filter {f}")),
            });
        }
        for x in 0..w {
            px.push([row[x * 3], row[x * 3 + 1], row[x * 3 + 2], 255]);
        }
        prev = row;
    }
    Ok(Image { w, h, px })
}

fn snapshot_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots")
}

/// Compares `img` with `tests/snapshots/<name>.png`. Set `UPDATE_SNAPSHOTS=1` to (re)write it.
/// Tolerates small rasterization differences between platforms: a pixel counts as different
/// when a channel differs by more than 48, and up to 0.5% of pixels may differ. On failure
/// `<name>.new.png` and `<name>.diff.png` are written next to the snapshot.
pub fn check_snapshot(name: &str, img: &Image) {
    let dir = snapshot_dir();
    let path = dir.join(format!("{name}.png"));
    if let Some(out) = std::env::var_os("SCREENSHOT_DIR") {
        let out = PathBuf::from(out);
        let _ = std::fs::create_dir_all(&out);
        let _ = std::fs::write(out.join(format!("{name}.png")), encode_png(img));
    }
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() || !path.exists() {
        std::fs::create_dir_all(&dir).expect("create snapshot dir");
        std::fs::write(&path, encode_png(img)).expect("write snapshot");
        if std::env::var_os("UPDATE_SNAPSHOTS").is_none() {
            eprintln!("wrote new snapshot {}", path.display());
        }
        return;
    }
    let bytes = std::fs::read(&path).expect("read snapshot");
    let want = decode_png(&bytes).expect("decode snapshot");
    let fail = |why: String| {
        let _ = std::fs::write(dir.join(format!("{name}.new.png")), encode_png(img));
        panic!("snapshot {name} differs: {why} (see tests/snapshots/{name}.new.png; set UPDATE_SNAPSHOTS=1 to accept)");
    };
    if (want.w, want.h) != (img.w, img.h) {
        fail(format!("size {}x{} vs {}x{}", img.w, img.h, want.w, want.h));
    }
    let mut diff = img.clone();
    let mut bad = 0usize;
    for (i, (a, b)) in img.px.iter().zip(&want.px).enumerate() {
        let d = (0..3).map(|k| a[k].abs_diff(b[k])).max().unwrap_or(0);
        if d > 48 {
            bad += 1;
            diff.px[i] = [255, 0, 255, 255];
        }
    }
    let allowed = img.px.len() / 200;
    if bad > allowed {
        let _ = std::fs::write(dir.join(format!("{name}.diff.png")), encode_png(&diff));
        fail(format!("{bad} pixels differ (allowed {allowed})"));
    }
}

#[test]
fn png_round_trip() {
    let mut img = Image {
        w: 37,
        h: 23,
        px: Vec::new(),
    };
    for i in 0..37 * 23 {
        let v = (i * 7 % 251) as u8;
        img.px
            .push([v, v / 2, if i % 5 == 0 { 255 } else { 3 }, 255]);
    }
    let png = encode_png(&img);
    assert_eq!(decode_png(&png).unwrap(), img);
    let flat = Image {
        w: 400,
        h: 300,
        px: vec![[250, 250, 250, 255]; 400 * 300],
    };
    let png = encode_png(&flat);
    assert!(png.len() < 4000, "{} bytes", png.len());
    assert_eq!(decode_png(&png).unwrap(), flat);
}
