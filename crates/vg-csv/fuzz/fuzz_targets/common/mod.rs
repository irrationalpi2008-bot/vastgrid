//! Shared helpers for the vg-csv fuzz targets: an independent reference parser for the
//! canonical grammar documented in `vg-csv/src/scan.rs`, and a tiny control-byte reader.
#![allow(dead_code)]

use std::path::PathBuf;

/// One reference record: its start offset (relative to the parsed buffer) and raw field bytes
/// (quoting already removed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rec {
    pub start: usize,
    pub fields: Vec<Vec<u8>>,
}

/// Byte-at-a-time state machine for the lenient canonical grammar:
/// * records end at `\n`, `\r\n` or a bare `\r` outside a quoted field;
/// * a field is quoted only if its first byte is the quote; inside, a doubled quote is a
///   literal quote and any other quote closes it; bytes after the closing quote are literal;
/// * a quote anywhere else is a literal byte; an unterminated quoted field runs to EOF.
pub fn reference(data: &[u8], delim: u8, quote: u8) -> Vec<Rec> {
    #[derive(PartialEq)]
    enum S {
        Start,
        Unquoted,
        Quoted,
        After,
    }
    let mut recs = Vec::new();
    let mut rec = Vec::new();
    let mut field = Vec::new();
    let mut s = S::Start;
    let mut pending = false;
    let mut start = 0;
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        pending = true;
        if s == S::Quoted {
            if b == quote {
                if data.get(i + 1) == Some(&quote) {
                    field.push(quote);
                    i += 1;
                } else {
                    s = S::After;
                }
            } else {
                field.push(b);
            }
        } else if b == delim {
            rec.push(std::mem::take(&mut field));
            s = S::Start;
        } else if b == b'\n' || b == b'\r' {
            rec.push(std::mem::take(&mut field));
            recs.push(Rec {
                start,
                fields: std::mem::take(&mut rec),
            });
            if b == b'\r' && data.get(i + 1) == Some(&b'\n') {
                i += 1;
            }
            start = i + 1;
            s = S::Start;
            pending = false;
        } else if b == quote && s == S::Start {
            s = S::Quoted;
        } else {
            field.push(b);
            if s == S::Start {
                s = S::Unquoted;
            }
        }
        i += 1;
    }
    if pending {
        rec.push(field);
        recs.push(Rec { start, fields: rec });
    }
    recs
}

/// Reads control values from the front of the fuzz input (zeros once exhausted).
pub struct Ctl<'a> {
    pub data: &'a [u8],
}

impl<'a> Ctl<'a> {
    pub fn u8(&mut self) -> u8 {
        match self.data.split_first() {
            Some((&b, rest)) => {
                self.data = rest;
                b
            }
            None => 0,
        }
    }
    pub fn u16(&mut self) -> u16 {
        u16::from(self.u8()) | (u16::from(self.u8()) << 8)
    }
    pub fn rest(self) -> &'a [u8] {
        self.data
    }
}

/// Per-process scratch file for inputs (the table API opens paths). Transcoded copies go to
/// the same directory.
pub fn scratch_file(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vg-csv-fuzz-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    if std::env::var_os("VASTGRID_TMPDIR").is_none() {
        std::env::set_var("VASTGRID_TMPDIR", &dir);
    }
    dir.join(name)
}

/// Lossy text of a reference cell as `TableSource::read` must hand it out.
pub fn cell_text(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(raw).into_owned())
    }
}

pub fn raw_text(c: &vg_core::Raw<'_>) -> Option<String> {
    match c {
        vg_core::Raw::Empty => None,
        vg_core::Raw::Text(s) => Some(s.to_string()),
        other => panic!("CSV cell is not text: {other:?}"),
    }
}

/// LeakSanitizer suppressions for threads that are still exiting when libFuzzer's per-input
/// leak check runs (`-detect_leaks`, on by default, also in the nightly workflow):
/// * glibc allocates the TLS destructor list of short-lived std threads (scoped search workers)
///   with `calloc` in `__cxa_thread_atexit_impl` and frees it only as the thread ends;
/// * `std::thread::scope` returns once its workers' closures finished, before each worker has
///   dropped its own `Thread` handle in TLS teardown;
/// * a dropped rayon `ThreadPool` (one per background index run) does not join its workers,
///   so their `Thread` handles and names are freed a moment after the input finished.
///
/// Both are freed once the threads exit; nothing is lost per table.
#[no_mangle]
pub extern "C" fn __lsan_default_suppressions() -> *const std::os::raw::c_char {
    c"leak:__cxa_thread_atexit_impl\nleak:rayon_core::registry\nleak:std/src/thread/scoped.rs\n"
        .as_ptr()
}
