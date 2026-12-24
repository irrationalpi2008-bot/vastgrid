//! Fallback fonts for CJK and emoji text.
//!
//! egui's bundled fonts have no CJK or emoji coverage, so such text drew as boxes. At startup
//! [`spawn_fallback_loader`] looks, on a background thread, for system fonts that cover those
//! scripts, reads the few it finds and appends them to egui's font families after the bundled
//! font. The UI thread only pays for spawning the thread; nothing large is bundled into the
//! binary. Fonts that are missing or fail to load are skipped silently (a debug build prints
//! a note to stderr).
//!
//! egui draws glyph outlines in one colour, so a colour-bitmap emoji font (Noto Color Emoji,
//! Apple Color Emoji) cannot be drawn by egui itself. It is still installed in egui's families,
//! ahead of the bundled monochrome emoji, so that egui lays emoji out with its advance widths;
//! [`crate::emoji`] then paints the font's bitmaps over the glyphs egui left empty. Without such
//! a font the monochrome ones are used (Segoe UI Emoji, Noto Emoji).
use egui::{Context, FontData, FontDefinitions, FontFamily};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What a fallback font is for; at most one font is taken per group.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Group {
    /// Han ideographs (Chinese, Kanji), usually with kana and hangul as well.
    Cjk,
    /// Kana, for systems whose Han font lacks it.
    Kana,
    /// Hangul.
    Hangul,
    /// Monochrome emoji and symbols.
    Emoji,
    /// A colour-bitmap (CBDT/sbix) emoji font, drawn by [`crate::emoji`]. It is memory-mapped,
    /// not read, because Apple's is about 180 MB.
    ColourEmoji,
}

/// A font file name to look for, case-insensitively, and the face to use from it.
#[derive(Copy, Clone, Debug)]
pub struct Wanted {
    pub group: Group,
    pub file: &'static str,
    /// Face index inside a `.ttc` collection.
    pub index: u32,
}

const fn w(group: Group, file: &'static str) -> Wanted {
    Wanted {
        group,
        file,
        index: 0,
    }
}

/// Font names in order of preference, per group, for every platform (a name that does not
/// exist on this machine is simply not found).
pub const WANTED: &[Wanted] = &[
    // Windows
    w(Group::Cjk, "msyh.ttc"),
    w(Group::Cjk, "msjh.ttc"),
    w(Group::Cjk, "simsun.ttc"),
    w(Group::Kana, "YuGothR.ttc"),
    w(Group::Kana, "meiryo.ttc"),
    w(Group::Hangul, "malgun.ttf"),
    // (Segoe UI Emoji is a layered COLR font, which cannot be drawn here: monochrome only.)
    w(Group::Emoji, "seguiemj.ttf"),
    // macOS
    w(Group::Cjk, "PingFang.ttc"),
    w(Group::Cjk, "Hiragino Sans GB.ttc"),
    w(Group::Kana, "ヒラギノ角ゴシック W3.ttc"),
    w(Group::Hangul, "AppleSDGothicNeo.ttc"),
    w(Group::Cjk, "Arial Unicode.ttf"),
    w(Group::ColourEmoji, "Apple Color Emoji.ttc"),
    // Linux
    w(Group::Cjk, "NotoSansCJK-Regular.ttc"),
    w(Group::Cjk, "NotoSansCJKsc-Regular.otf"),
    w(Group::Cjk, "SourceHanSansSC-Regular.otf"),
    w(Group::Cjk, "wqy-microhei.ttc"),
    w(Group::Cjk, "wqy-zenhei.ttc"),
    w(Group::Cjk, "DroidSansFallbackFull.ttf"),
    w(Group::ColourEmoji, "NotoColorEmoji.ttf"),
    w(Group::Emoji, "NotoEmoji-Regular.ttf"),
    w(Group::Emoji, "Symbola.ttf"),
    w(Group::Emoji, "Symbola_hint.ttf"),
];

/// Directories searched (recursively, a few levels deep) for [`WANTED`].
pub fn system_font_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        dirs.push(Path::new(&root).join("Fonts"));
    } else if cfg!(target_os = "macos") {
        dirs.extend(
            ["/System/Library/Fonts", "/Library/Fonts"]
                .iter()
                .map(PathBuf::from),
        );
    } else {
        dirs.extend(
            ["/usr/share/fonts", "/usr/local/share/fonts"]
                .iter()
                .map(PathBuf::from),
        );
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = Path::new(&home);
        dirs.push(home.join(".fonts"));
        dirs.push(home.join(".local/share/fonts"));
        if cfg!(target_os = "macos") {
            dirs.push(home.join("Library/Fonts"));
        }
    }
    dirs
}

/// Fonts bigger than this are not read.
const MAX_FONT_BYTES: u64 = 64 << 20;
/// How deep below a root the search looks.
const MAX_DEPTH: usize = 5;

/// A fallback font located on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub group: Group,
    pub path: PathBuf,
    pub index: u32,
}

fn find_file(dir: &Path, file: &str, depth: usize) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for e in entries.flatten() {
        let Ok(ty) = e.file_type() else { continue };
        if ty.is_dir() {
            subdirs.push(e.path());
        } else if e.file_name().to_string_lossy().eq_ignore_ascii_case(file) {
            let ok = e
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_FONT_BYTES);
            if ok {
                return Some(e.path());
            }
        }
    }
    if depth == 0 {
        return None;
    }
    subdirs
        .into_iter()
        .find_map(|d| find_file(&d, file, depth - 1))
}

/// Finds, for each group, the first font of `wanted` that exists below one of `roots`. A file
/// that serves several groups (a CJK collection) is returned once, for the first of them.
/// Results are ordered Cjk, Kana, Hangul, Emoji, ColourEmoji. Only directory listings and file sizes are read.
pub fn discover(roots: &[PathBuf], wanted: &[Wanted]) -> Vec<Found> {
    let mut found: Vec<Found> = Vec::new();
    for group in [
        Group::Cjk,
        Group::Kana,
        Group::Hangul,
        Group::Emoji,
        Group::ColourEmoji,
    ] {
        let hit = wanted.iter().filter(|w| w.group == group).find_map(|w| {
            roots.iter().find_map(|r| {
                find_file(r, w.file, MAX_DEPTH).map(|path| Found {
                    group,
                    path,
                    index: w.index,
                })
            })
        });
        if let Some(h) = hit {
            if !found.iter().any(|f| f.path == h.path) {
                found.push(h);
            }
        }
    }
    found
}

/// Appends the fonts in `found` to the Proportional and Monospace families of `defs`, after
/// the fonts already there. Fonts that cannot be read are skipped; returns how many were added.
pub fn append_fallbacks(defs: &mut FontDefinitions, found: &[Found]) -> usize {
    let mut added = 0;
    for (n, f) in found.iter().enumerate() {
        if f.group == Group::ColourEmoji {
            added += usize::from(append_colour(defs, f, n));
            continue;
        }
        let bytes = match std::fs::read(&f.path) {
            Ok(b) => b,
            Err(e) => {
                debug(&format!("font {}: {e}", f.path.display()));
                continue;
            }
        };
        if !looks_like_font(&bytes, f.index) {
            debug(&format!(
                "font {}: not a TrueType/OpenType font",
                f.path.display()
            ));
            continue;
        }
        let name = format!("vg-fallback-{n}");
        let mut data = FontData::from_owned(bytes);
        data.index = f.index;
        defs.font_data.insert(name.clone(), Arc::new(data));
        for fam in [FontFamily::Proportional, FontFamily::Monospace] {
            defs.families.entry(fam).or_default().push(name.clone());
        }
        added += 1;
    }
    added
}

/// Installs the colour emoji font `f`: memory-mapped for the life of the process ([`crate::emoji`]
/// reads its bitmaps from the mapping; egui gets a small layout font derived from it that
/// claims only the default-emoji characters, see [`crate::emoji::layout_font`]), placed right after the first bundled font so it
/// comes before the bundled monochrome emoji but after the Latin text font, which keeps ASCII
/// and Latin out of it (an emoji font also maps digits and `#`).
fn append_colour(defs: &mut FontDefinitions, f: &Found, n: usize) -> bool {
    let Ok(file) = std::fs::File::open(&f.path) else {
        return false;
    };
    // SAFETY: the mapping is read-only and a system font is not rewritten while the program
    // runs; a font replaced in place by a package update could at worst show garbage glyphs
    // (the sfnt header is checked below, and egui and ab_glyph parse defensively).
    let Ok(map) = (unsafe { memmap2::Mmap::map(&file) }) else {
        return false;
    };
    let bytes: &'static [u8] = Box::leak(Box::new(map));
    if !looks_like_font(bytes, f.index) || !crate::emoji::install(bytes, f.index) {
        debug(&format!("colour font {}: unusable", f.path.display()));
        return false;
    }
    // egui gets only the small layout font (metrics and a cmap of the default-emoji characters).
    let Some(layout) = crate::emoji::layout_font(bytes, f.index) else {
        debug(&format!(
            "colour font {}: no layout metrics",
            f.path.display()
        ));
        return false;
    };
    let name = format!("vg-colour-emoji-{n}");
    let data = FontData::from_owned(layout);
    defs.font_data.insert(name.clone(), Arc::new(data));
    for fam in [FontFamily::Proportional, FontFamily::Monospace] {
        let list = defs.families.entry(fam).or_default();
        let at = list.len().min(1);
        list.insert(at, name.clone());
    }
    true
}

/// Cheap sanity check of the sfnt header (egui panics on a font it cannot parse, so garbage
/// must not reach it): TrueType, OpenType/CFF or a collection with face `index` in range.
fn looks_like_font(b: &[u8], index: u32) -> bool {
    match b.get(..4) {
        Some(b"\0\x01\0\0" | b"true" | b"OTTO") => index == 0,
        Some(b"ttcf") => b
            .get(8..12)
            .and_then(|n| n.try_into().ok())
            .is_some_and(|n: [u8; 4]| index < u32::from_be_bytes(n)),
        _ => false,
    }
}

fn debug(msg: &str) {
    if cfg!(debug_assertions) {
        eprintln!("vastgrid: {msg}");
    }
}

/// Looks for system CJK/emoji fonts on a background thread and installs them into `ctx` when
/// found. Returns immediately.
pub fn spawn_fallback_loader(ctx: &Context) {
    let ctx = ctx.clone();
    let spawned = std::thread::Builder::new()
        .name("vg-fonts".into())
        .spawn(move || {
            let found = discover(&system_font_dirs(), WANTED);
            if found.is_empty() {
                return;
            }
            let mut defs = FontDefinitions::default();
            if append_fallbacks(&mut defs, &found) > 0 {
                ctx.set_fonts(defs);
                ctx.request_repaint();
            }
        });
    if let Err(e) = spawned {
        debug(&format!("font thread: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, Pos2};
    use std::fs;

    fn touch(p: &Path, bytes: &[u8]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }

    #[test]
    fn discovers_per_group_in_preference_order() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(&root.join("a/b/NOTOSANSCJK-regular.ttc"), b"x");
        touch(&root.join("wqy-microhei.ttc"), b"x");
        touch(&root.join("deep/NotoEmoji-Regular.ttf"), b"x");
        touch(&root.join("unrelated.ttf"), b"x");
        let found = discover(&[root.to_path_buf()], WANTED);
        let groups: Vec<Group> = found.iter().map(|f| f.group).collect();
        assert_eq!(groups, [Group::Cjk, Group::Emoji]);
        // Preference order wins over directory order: Noto before WenQuanYi.
        assert!(found[0].path.ends_with("a/b/NOTOSANSCJK-regular.ttc"));
    }

    #[test]
    fn missing_dirs_and_empty_wanted_find_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(discover(&[tmp.path().join("nope")], WANTED).is_empty());
        assert!(discover(&[tmp.path().to_path_buf()], WANTED).is_empty());
        touch(&tmp.path().join("msyh.ttc"), b"x");
        assert!(discover(&[tmp.path().to_path_buf()], &[]).is_empty());
    }

    #[test]
    fn one_file_serving_two_groups_is_returned_once() {
        let tmp = tempfile::tempdir().unwrap();
        touch(&tmp.path().join("both.ttc"), b"x");
        let wanted = [w(Group::Cjk, "both.ttc"), w(Group::Kana, "both.ttc")];
        assert_eq!(discover(&[tmp.path().to_path_buf()], &wanted).len(), 1);
    }

    #[test]
    fn directories_named_like_fonts_and_too_deep_files_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("msyh.ttc")).unwrap();
        let mut deep = tmp.path().to_path_buf();
        for i in 0..=MAX_DEPTH + 1 {
            deep.push(format!("d{i}"));
        }
        touch(&deep.join("malgun.ttf"), b"x");
        assert!(discover(&[tmp.path().to_path_buf()], WANTED).is_empty());
    }

    #[test]
    fn append_skips_unreadable_and_appends_after_bundled_fonts() {
        let tmp = tempfile::tempdir().unwrap();
        let good = tmp.path().join("good.ttf");
        let mut ttc = b"ttcf\0\x02\0\0\0\0\0\x03".to_vec();
        ttc.extend_from_slice(&[0; 16]);
        touch(&good, &ttc);
        let bad = tmp.path().join("bad.ttf");
        touch(&bad, b"not really a font");
        let found = [
            Found {
                group: Group::Cjk,
                path: tmp.path().join("missing.ttf"),
                index: 0,
            },
            Found {
                group: Group::Cjk,
                path: bad,
                index: 0,
            },
            Found {
                group: Group::Emoji,
                path: good.clone(),
                index: 2,
            },
            Found {
                group: Group::Emoji,
                path: good,
                index: 3, // out of range for a 3-face collection
            },
        ];
        let mut defs = FontDefinitions::default();
        let before = defs.families[&FontFamily::Proportional].clone();
        assert_eq!(append_fallbacks(&mut defs, &found), 1);
        let after = &defs.families[&FontFamily::Proportional];
        assert_eq!(&after[..before.len()], &before[..]);
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(defs.font_data["vg-fallback-2"].index, 2);
    }

    /// Smoke test on the real machine: searching the system font directories only lists
    /// directories, so it must stay far below anything a user would notice.
    #[test]
    fn discovery_on_this_machine_is_quick() {
        let t = std::time::Instant::now();
        let found = discover(&system_font_dirs(), WANTED);
        let took = t.elapsed();
        eprintln!("font discovery: {took:?}, found {found:?}");
        assert!(took < std::time::Duration::from_secs(2));
    }

    /// Headless check with a real installed CJK font (skipped where there is none): after the
    /// fallbacks are installed egui has a glyph for a Han character it lacked before.
    #[test]
    fn installed_cjk_font_gives_egui_a_han_glyph() {
        let found = discover(&system_font_dirs(), WANTED);
        if !found.iter().any(|f| f.group == Group::Cjk) {
            eprintln!("no system CJK font; skipped");
            return;
        }
        let ctx = Context::default();
        let id = egui::FontId::proportional(14.0);
        let has = |ctx: &Context| {
            let _ = ctx.run(Default::default(), |_| {});
            ctx.fonts(|f| f.has_glyph(&id, '中'))
        };
        assert!(!has(&ctx), "bundled fonts have no Han glyphs");
        let mut defs = FontDefinitions::default();
        assert!(append_fallbacks(&mut defs, &found) > 0);
        ctx.set_fonts(defs);
        assert!(has(&ctx));
    }

    /// With a real colour emoji font installed (skipped where there is none): egui lays emoji
    /// out with the font's advance widths but draws nothing for them, the Latin text font keeps
    /// ASCII, sequences stay measurable, and [`crate::emoji::EmojiLayer`] prepares bitmaps for
    /// exactly the empty glyphs.
    #[test]
    fn installed_colour_emoji_font_is_laid_out_and_painted() {
        let found = discover(&system_font_dirs(), WANTED);
        if !found.iter().any(|f| f.group == Group::ColourEmoji) {
            eprintln!("no system colour emoji font; skipped");
            return;
        }
        let ctx = Context::default();
        let mut defs = FontDefinitions::default();
        assert!(append_fallbacks(&mut defs, &found) > 0);
        let list = &defs.families[&FontFamily::Proportional];
        assert!(
            list[1].starts_with("vg-colour-emoji"),
            "colour font right after the text font"
        );
        ctx.set_fonts(defs);
        assert!(crate::emoji::available());
        let font = egui::FontId::proportional(14.0);
        let mut layer = crate::emoji::EmojiLayer::default();
        let mut measured = Vec::new();
        let mut first_pass = true;
        for _ in 0..3 {
            let _ = ctx.run(Default::default(), |ctx| {
                let lay = |t: &str| {
                    ctx.fonts(|f| f.layout_no_wrap(t.into(), font.clone(), Color32::WHITE))
                };
                let p = ctx.layer_painter(egui::LayerId::background());
                let samples = [
                    "a",
                    "😀",
                    "😀😀",
                    "👍🏽",
                    "👨\u{200d}👩\u{200d}👧",
                    "🇮🇳",
                    "✔\u{fe0f}",
                    "7\u{fe0f}\u{20e3}",
                ];
                if first_pass {
                    measured = samples.iter().map(|t| lay(t).size().x).collect();
                    first_pass = false;
                }
                for t in samples {
                    let g = lay(t);
                    layer.paint(&p, &g, Pos2::ZERO);
                }
            });
        }
        // "a" comes from the Latin font; an emoji has width and two emoji are twice as wide.
        assert!(measured[0] > 0.0 && measured[1] > measured[0]);
        assert!((measured[2] - 2.0 * measured[1]).abs() < 0.5);
        // Sequences stay measurable and wider than a single emoji; nothing collapses to zero.
        assert!(measured.iter().all(|w| *w > 0.0));
        assert!(
            measured[4] > measured[1],
            "ZWJ family degrades to its parts"
        );
        // The emoji got bitmaps (several chars each: smile, thumb, tone, people, tiles...).
        assert!(layer.cached() >= 5, "cached {}", layer.cached());
        // Glyph lookup for sample emoji in the colour font.
        for c in ['😀', '👍', '🏽', '👨', '\u{1F1EE}', '\u{1F1F3}', '❤'] {
            assert!(crate::emoji::has_glyph(c), "{c:?}");
            assert!(crate::emoji::glyph_bitmap(c, 28).is_some(), "{c:?}");
        }
        assert!(!crate::emoji::has_glyph('中'));
    }

    /// Installing the colour font must not change the width of text symbols the colour font
    /// also maps (`✓ ‼ ♥ ↔` ...), and variation selectors and joiners take no room.
    #[test]
    fn colour_font_leaves_text_symbols_and_selectors_alone() {
        let found = discover(&system_font_dirs(), WANTED);
        if !found.iter().any(|f| f.group == Group::ColourEmoji) {
            eprintln!("no system colour emoji font; skipped");
            return;
        }
        let font = egui::FontId::proportional(14.0);
        let width = |ctx: &Context, t: &str| {
            let mut w = 0.0;
            let _ = ctx.run(Default::default(), |ctx| {
                w = ctx
                    .fonts(|f| f.layout_no_wrap(t.into(), font.clone(), Color32::WHITE))
                    .size()
                    .x;
            });
            w
        };
        let texts = [
            "✓",
            "‼",
            "♥",
            "↔",
            "▶",
            "☑",
            "☎",
            "⌛x",
            "✉",
            "ℹ",
            "〽",
            "㊗",
            "x\u{fe0f}",
            "x\u{fe0e}",
            "x\u{200d}x",
        ];
        let plain = Context::default();
        let before: Vec<f32> = texts.iter().map(|t| width(&plain, t)).collect();
        let with = Context::default();
        let mut defs = FontDefinitions::default();
        assert!(append_fallbacks(&mut defs, &found) > 0);
        with.set_fonts(defs);
        for (t, b) in texts.iter().zip(&before) {
            let a = width(&with, t);
            // Selectors and joiners are zero width: only compare the text symbols exactly.
            if !t.contains('\u{fe0f}')
                && !t.contains('\u{fe0e}')
                && !t.contains('\u{200d}')
                && *t != "⌛x"
            {
                assert_eq!(a, *b, "{t:?} changed width");
            }
        }
        let x = width(&with, "x");
        for t in ["x\u{fe0f}", "x\u{fe0e}", "x\u{200d}"] {
            assert!(
                (width(&with, t) - x).abs() < 0.5,
                "{t:?} must measure like x"
            );
        }
        assert!(width(&with, "😀") > 0.0);
    }
}
