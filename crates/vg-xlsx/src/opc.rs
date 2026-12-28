//! Open Packaging Conventions layer: the ZIP container, `[Content_Types].xml`, relationships and
//! bounded part readers (zip-bomb guards).
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use rustc_hash::FxHashMap;
use std::io::{self, BufReader, Cursor, Read, Seek};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use vg_core::{CoreError, Result};
use zip::result::ZipError;
use zip::ZipArchive;

/// Any part may decompress to at most `max(PART_FLOOR, compressed * MAX_RATIO)` bytes.
/// Real SpreadsheetML compresses 5-50x; deflate's theoretical maximum is ~1032x.
pub(crate) const PART_FLOOR: u64 = 64 << 20;
pub(crate) const MAX_RATIO: u64 = 250;

pub(crate) trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

#[derive(Clone)]
struct ArcBytes(Arc<[u8]>);
impl AsRef<[u8]> for ArcBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Where the package bytes come from. Each reader thread opens its own archive handle.
#[derive(Clone)]
pub(crate) enum Source {
    Path(PathBuf),
    Bytes(Arc<[u8]>),
}

impl Source {
    fn open(&self) -> Result<Box<dyn ReadSeek>> {
        Ok(match self {
            Source::Path(p) => Box::new(BufReader::with_capacity(1 << 16, std::fs::File::open(p)?)),
            Source::Bytes(b) => Box::new(Cursor::new(ArcBytes(b.clone()))),
        })
    }
    fn sniff(&self) -> Result<[u8; 8]> {
        let mut r = self.open()?;
        let mut m = [0u8; 8];
        let mut n = 0;
        while n < 8 {
            match r.read(&mut m[n..])? {
                0 => break,
                k => n += k,
            }
        }
        Ok(m)
    }
}

pub(crate) fn zip_err(e: ZipError) -> CoreError {
    match e {
        ZipError::Io(e) => CoreError::Io(e),
        ZipError::UnsupportedArchive(s) => CoreError::Unsupported(format!("zip: {s}")),
        other => CoreError::Parse(format!("zip: {other}")),
    }
}

/// Counts decompressed bytes, fails past `limit`, optionally publishes progress.
pub(crate) struct Limited<R> {
    inner: R,
    read: u64,
    limit: u64,
    progress: Option<Arc<AtomicU64>>,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        if self.read > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "part decompresses beyond the size limit (possible zip bomb)",
            ));
        }
        if let Some(p) = &self.progress {
            p.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok(n)
    }
}

/// A bounded streaming reader over one ZIP entry.
pub(crate) type PartReader<'a> = Limited<zip::read::ZipFile<'a, Box<dyn ReadSeek>>>;

#[derive(Default)]
pub(crate) struct ContentTypes {
    defaults: FxHashMap<String, String>,
    overrides: FxHashMap<String, String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Rel {
    pub id: String,
    pub typ: String,
    /// Resolved part name (no leading '/'); empty for external targets.
    pub target: String,
    /// The `Target` attribute as written; only kept for external targets (URLs, paths).
    pub raw_target: String,
    pub external: bool,
}

impl Rel {
    /// Matches transitional and strict relationship type URIs by their last path segment.
    pub fn is(&self, kind: &str) -> bool {
        self.typ.rsplit('/').next() == Some(kind)
    }
}

pub(crate) struct Package {
    zip: ZipArchive<Box<dyn ReadSeek>>,
    names: FxHashMap<String, usize>,
    pub ct: ContentTypes,
}

fn norm_key(name: &str) -> String {
    name.replace('\\', "/")
        .trim_start_matches('/')
        .to_ascii_lowercase()
}

fn percent_decode(s: &str) -> Option<String> {
    if !s.contains('%') {
        return None;
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Resolves a relationship target against the directory of `base` (a part name).
pub(crate) fn resolve_target(base: &str, target: &str) -> String {
    let target = target.replace('\\', "/");
    let joined = if let Some(abs) = target.strip_prefix('/') {
        abs.to_string()
    } else {
        match base.rfind('/') {
            Some(p) => format!("{}/{}", &base[..p], target),
            None => target,
        }
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

pub(crate) fn rels_path(part: &str) -> String {
    match part.rfind('/') {
        Some(p) => format!("{}/_rels/{}.rels", &part[..p], &part[p + 1..]),
        None => format!("_rels/{part}.rels"),
    }
}

/// Value of the attribute whose local name is `key` (namespace prefix ignored).
pub(crate) fn attr(e: &BytesStart<'_>, key: &[u8]) -> Option<String> {
    for a in e.attributes().with_checks(false).flatten() {
        if a.key.local_name().as_ref() == key {
            return Some(match a.unescape_value() {
                Ok(v) => v.into_owned(),
                Err(_) => String::from_utf8_lossy(&a.value).into_owned(),
            });
        }
    }
    None
}

/// `"1"`/`"true"` (any case) => true.
pub(crate) fn truthy(v: Option<String>) -> bool {
    matches!(v.as_deref(), Some(s) if s == "1" || s.eq_ignore_ascii_case("true"))
}

pub(crate) fn xml_reader<R: Read>(r: R) -> Reader<BufReader<R>> {
    let mut x = Reader::from_reader(BufReader::with_capacity(1 << 16, r));
    let c = x.config_mut();
    c.trim_text(false);
    c.check_end_names = false;
    c.check_comments = false;
    x
}

pub(crate) fn xml_err(e: quick_xml::Error) -> CoreError {
    match e {
        quick_xml::Error::Io(e) => CoreError::Io(io::Error::new(e.kind(), e.to_string())),
        other => CoreError::Parse(format!("xml: {other}")),
    }
}

impl Package {
    pub fn open(src: &Source) -> Result<Package> {
        let zip = match ZipArchive::new(src.open()?) {
            Ok(z) => z,
            Err(e) => {
                let m = src.sniff()?;
                if m == [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1] {
                    return Err(CoreError::Unsupported(
                        "password-protected workbook or legacy binary .xls (OLE container)".into(),
                    ));
                }
                return Err(match zip_err(e) {
                    CoreError::Io(e) => CoreError::Io(e),
                    other => CoreError::Parse(format!("not an XLSX (ZIP) file: {other}")),
                });
            }
        };
        let mut fixed = FxHashMap::default();
        for i in 0..zip.len() {
            if let Some(n) = zip.name_for_index(i) {
                fixed.entry(norm_key(n)).or_insert(i);
            }
        }
        let mut p = Package {
            zip,
            names: fixed,
            ct: ContentTypes::default(),
        };
        p.ct = p.read_content_types()?;
        Ok(p)
    }

    fn index_of(&self, part: &str) -> Option<usize> {
        let k = norm_key(part);
        if let Some(&i) = self.names.get(&k) {
            return Some(i);
        }
        percent_decode(&k).and_then(|d| self.names.get(&d).copied())
    }

    /// The name [`Self::part_names`] lists `part` under.
    pub fn listed_name(&self, part: &str) -> Option<String> {
        let k = norm_key(part);
        if self.names.contains_key(&k) {
            return Some(k);
        }
        percent_decode(&k).filter(|d| self.names.contains_key(d))
    }

    pub fn has(&self, part: &str) -> bool {
        self.index_of(part).is_some()
    }

    /// All part names (as stored, lower-cased, no leading '/').
    pub fn part_names(&self) -> impl Iterator<Item = &str> {
        self.names.keys().map(String::as_str)
    }

    /// Opens a part for streaming with the zip-bomb guard. None if the part does not exist.
    pub fn open_part(
        &mut self,
        part: &str,
        progress: Option<Arc<AtomicU64>>,
    ) -> Result<Option<(PartReader<'_>, u64)>> {
        let Some(i) = self.index_of(part) else {
            return Ok(None);
        };
        let f = self.zip.by_index(i).map_err(zip_err)?;
        let size = f.size();
        let limit = PART_FLOOR.max(f.compressed_size().saturating_mul(MAX_RATIO));
        Ok(Some((
            Limited {
                inner: f,
                read: 0,
                limit,
                progress,
            },
            size,
        )))
    }

    /// Content type of a part: Override first, then the extension Default.
    pub fn content_type(&self, part: &str) -> Option<&str> {
        let k = norm_key(part);
        if let Some(t) = self.ct.overrides.get(&k) {
            return Some(t);
        }
        let ext = k.rsplit_once('.').map(|(_, e)| e)?;
        self.ct.defaults.get(ext).map(String::as_str)
    }

    fn read_content_types(&mut self) -> Result<ContentTypes> {
        let mut ct = ContentTypes::default();
        let Some((r, _)) = self.open_part("[Content_Types].xml", None)? else {
            return Ok(ct);
        };
        let mut x = xml_reader(r);
        let mut buf = Vec::new();
        loop {
            match x.read_event_into(&mut buf).map_err(xml_err)? {
                Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                    b"Default" => {
                        if let (Some(ext), Some(t)) =
                            (attr(&e, b"Extension"), attr(&e, b"ContentType"))
                        {
                            ct.defaults.insert(ext.to_ascii_lowercase(), t);
                        }
                    }
                    b"Override" => {
                        if let (Some(p), Some(t)) =
                            (attr(&e, b"PartName"), attr(&e, b"ContentType"))
                        {
                            ct.overrides.insert(norm_key(&p), t);
                        }
                    }
                    _ => {}
                },
                Event::Eof => break,
                _ => {}
            }
            buf.clear();
        }
        Ok(ct)
    }

    /// Relationships of `part` ("" = package root). Missing rels part => empty.
    pub fn rels(&mut self, part: &str) -> Result<Vec<Rel>> {
        let path = if part.is_empty() {
            "_rels/.rels".to_string()
        } else {
            rels_path(part)
        };
        let Some((r, _)) = self.open_part(&path, None)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        let mut x = xml_reader(r);
        let mut buf = Vec::new();
        loop {
            match x.read_event_into(&mut buf).map_err(xml_err)? {
                Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == b"Relationship" => {
                    let external = attr(&e, b"TargetMode").as_deref() == Some("External");
                    let target = attr(&e, b"Target").unwrap_or_default();
                    out.push(Rel {
                        id: attr(&e, b"Id").unwrap_or_default(),
                        typ: attr(&e, b"Type").unwrap_or_default(),
                        target: if external {
                            String::new()
                        } else {
                            resolve_target(part, &target)
                        },
                        raw_target: if external { target } else { String::new() },
                        external,
                    });
                }
                Event::Eof => break,
                _ => {}
            }
            buf.clear();
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_resolution() {
        assert_eq!(
            resolve_target("xl/workbook.xml", "worksheets/sheet1.xml"),
            "xl/worksheets/sheet1.xml"
        );
        assert_eq!(
            resolve_target("xl/workbook.xml", "/xl/worksheets/s.xml"),
            "xl/worksheets/s.xml"
        );
        assert_eq!(
            resolve_target("xl/worksheets/sheet1.xml", "../drawings/d1.xml"),
            "xl/drawings/d1.xml"
        );
        assert_eq!(resolve_target("", "xl/workbook.xml"), "xl/workbook.xml");
        assert_eq!(rels_path("xl/workbook.xml"), "xl/_rels/workbook.xml.rels");
        assert_eq!(percent_decode("a%20b").as_deref(), Some("a b"));
    }
}
