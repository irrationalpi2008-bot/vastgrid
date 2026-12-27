//! Deterministic XLSX generator: the same rows as the CSV generator ([`crate::RowGen`]), typed
//! (numbers as numbers, words and ISO dates as shared strings) and streamed through vg-xlsx's
//! constant-memory writer. One sheet, header row `c1..cN`, at most 1,048,575 data rows.
use crate::{header_names, Profile, RowGen};
use std::borrow::Cow;
use std::path::Path;
use vg_core::{Cancel, Col, CoreError, DateSystem, OutCell, Raw, Row, SheetFeed, StyleSheet};

/// Largest number of data rows one generated sheet can hold (the header uses one Excel row).
pub const MAX_DATA_ROWS: u64 = vg_core::MAX_ROWS_XLSX - 1;

/// What [`generate_xlsx`] wrote.
#[derive(Clone, Debug, PartialEq)]
pub struct XlsxGenReport {
    /// Data rows (header excluded).
    pub rows: u64,
    /// Columns.
    pub cols: u32,
    /// Size of the `.xlsx` package on disk.
    pub bytes: u64,
    /// Uncompressed size of `xl/worksheets/sheet1.xml` (None if it could not be read back).
    pub sheet_xml_bytes: Option<u64>,
}

/// Streams generated rows into the XLSX writer.
struct GenFeed {
    profile: Profile,
    rows: u64,
    cols: u32,
    seed: u64,
}

/// Whether column `c` of `profile` holds numbers (the rest is text).
fn numeric_col(profile: Profile, c: usize) -> bool {
    match profile {
        Profile::Numeric => !matches!(c % 6, 3 | 4),
        _ => c == 0,
    }
}

impl SheetFeed for GenFeed {
    fn name(&self) -> &str {
        "Data"
    }
    fn cols(&self) -> Col {
        self.cols
    }
    fn rows(&self) -> u64 {
        self.rows
    }
    fn header(&self) -> Option<Vec<String>> {
        Some(header_names(self.cols))
    }
    fn for_each_row(
        &self,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &[OutCell<'_>]),
    ) -> vg_core::Result<()> {
        let mut g = RowGen::new(self.profile, self.cols, self.seed);
        let mut cells: Vec<OutCell<'_>> = Vec::with_capacity(self.cols as usize);
        for r in 0..self.rows {
            if r % 65_536 == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let (line, spans) = g.next_row();
            cells.clear();
            for (c, &(s, e)) in spans.iter().enumerate() {
                let text = std::str::from_utf8(&line[s..e]).unwrap_or("");
                let value = if text.is_empty() {
                    Raw::Empty
                } else if numeric_col(self.profile, c) {
                    match text.parse::<f64>() {
                        Ok(n) => Raw::Number(n),
                        Err(_) => Raw::Text(Cow::Owned(text.to_string())),
                    }
                } else {
                    Raw::Text(Cow::Owned(text.to_string()))
                };
                cells.push(OutCell {
                    value,
                    formula: None,
                    style: 0,
                    array: None,
                });
            }
            f(r, &cells);
        }
        Ok(())
    }
}

/// Writes a deterministic one-sheet workbook of `rows` x `cols` (`numeric` or `wide` profile)
/// to `out` with vg-xlsx's streaming writer (temp file + rename; constant memory apart from the
/// writer's bounded shared-string map).
pub fn generate_xlsx(
    profile: Profile,
    rows: u64,
    cols: u32,
    seed: u64,
    out: &Path,
) -> vg_core::Result<XlsxGenReport> {
    if !matches!(profile, Profile::Numeric | Profile::Wide) {
        return Err(CoreError::Unsupported(format!(
            "xlsx generator supports the numeric and wide profiles, not {}",
            profile.name()
        )));
    }
    if rows > MAX_DATA_ROWS {
        return Err(CoreError::Unsupported(format!(
            "{rows} data rows exceed the XLSX limit of {MAX_DATA_ROWS} (+1 header row)"
        )));
    }
    if cols == 0 || cols > vg_core::MAX_COLS_XLSX {
        return Err(CoreError::Unsupported(format!(
            "{cols} columns (XLSX allows 1..={})",
            vg_core::MAX_COLS_XLSX
        )));
    }
    let feed = GenFeed {
        profile,
        rows,
        cols,
        seed,
    };
    let styles = StyleSheet::default();
    let feeds: [&dyn SheetFeed; 1] = [&feed];
    vg_xlsx::write_workbook(
        out,
        &vg_xlsx::WriteBook {
            sheets: &feeds,
            styles: &styles,
            names: &[],
            tables: &[],
            keep: None,
        },
        &vg_xlsx::WriteOptions {
            full_calc_on_load: false,
            date_system: DateSystem::Y1900,
            split_over_limit: false,
            max_rows: vg_core::MAX_ROWS_XLSX,
            active: None,
        },
        &Cancel::new(),
        &|_| {},
    )?;
    let bytes = std::fs::metadata(out)?.len();
    Ok(XlsxGenReport {
        rows,
        cols,
        bytes,
        sheet_xml_bytes: sheet_xml_bytes(out),
    })
}

/// Uncompressed size of the first worksheet part of an XLSX package.
pub fn sheet_xml_bytes(path: &Path) -> Option<u64> {
    let f = std::fs::File::open(path).ok()?;
    let mut z = zip::ZipArchive::new(f).ok()?;
    let e = z.by_name("xl/worksheets/sheet1.xml").ok()?;
    Some(e.size())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use vg_core::{NoopNotifier, TableSource, WorkbookSource};

    fn cells(t: &dyn TableSource, row: u64, cols: u32) -> Vec<String> {
        let mut out = Vec::new();
        t.read(row..row + 1, 0..cols, &mut |_, cs| {
            out = cs
                .iter()
                .map(|c| match c {
                    Raw::Number(n) => format!("n{n}"),
                    Raw::Text(s) => format!("t{s}"),
                    Raw::Empty => String::new(),
                    other => format!("{other:?}"),
                })
                .collect();
        })
        .unwrap();
        out
    }

    fn part_bytes(path: &Path, part: &str) -> Vec<u8> {
        use std::io::Read;
        let mut z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let mut v = Vec::new();
        z.by_name(part).unwrap().read_to_end(&mut v).unwrap();
        assert!(!v.is_empty());
        v
    }

    #[test]
    fn xlsx_is_deterministic_and_readable() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.xlsx");
        let b = dir.path().join("b.xlsx");
        let ra = generate_xlsx(Profile::Numeric, 3000, 13, 5, &a).unwrap();
        let rb = generate_xlsx(Profile::Numeric, 3000, 13, 5, &b).unwrap();
        // The package carries write timestamps (zip entry times, docProps/core.xml), whose
        // deflated size can differ by a byte between two writes, so the on-disk `bytes` may
        // differ: compare the shape and the parts that hold the data.
        assert_eq!(
            (ra.rows, ra.cols, ra.sheet_xml_bytes),
            (rb.rows, rb.cols, rb.sheet_xml_bytes)
        );
        assert!(ra.bytes.abs_diff(rb.bytes) < 64, "{ra:?} vs {rb:?}");
        for part in ["xl/worksheets/sheet1.xml", "xl/sharedStrings.xml"] {
            assert_eq!(part_bytes(&a, part), part_bytes(&b, part), "{part}");
        }
        assert!(ra.sheet_xml_bytes.unwrap() > ra.bytes);
        let book = vg_xlsx::open_workbook(
            &a,
            &vg_xlsx::ReadOptions::default(),
            &Cancel::new(),
            Arc::new(NoopNotifier),
        )
        .unwrap();
        book.wait_all().unwrap();
        let sheet = book.sheet(0);
        let info = sheet.info();
        // The reader reports the header as a data row.
        assert_eq!(info.rows, 3001);
        assert_eq!(info.cols, 13);
        let head = cells(&*sheet, 0, 13);
        assert_eq!(head[0], "tc1");
        assert_eq!(head[12], "tc13");
        // Row 1 of the sheet = data row 0, the same values as the CSV generator's first row.
        let mut g = RowGen::new(Profile::Numeric, 13, 5);
        let (line, spans) = g.next_row();
        let csv: Vec<&str> = spans
            .iter()
            .map(|&(s, e)| std::str::from_utf8(&line[s..e]).unwrap())
            .collect();
        let row = cells(&*sheet, 1, 13);
        assert_eq!(row[0], "n0");
        assert_eq!(row[1], format!("n{}", csv[1]));
        assert_eq!(row[3], format!("t{}", csv[3]));
        assert_eq!(row[4], format!("t{}", csv[4]));
        let last = cells(&*sheet, 3000, 13);
        assert_eq!(last[0], "n2999");
    }

    #[test]
    fn rejects_unsupported_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.xlsx");
        assert!(generate_xlsx(Profile::Quoted, 10, 3, 1, &p).is_err());
        assert!(generate_xlsx(Profile::Numeric, MAX_DATA_ROWS + 1, 3, 1, &p).is_err());
        assert!(generate_xlsx(Profile::Numeric, 10, 0, 1, &p).is_err());
        assert!(!p.exists());
        let r = generate_xlsx(Profile::Wide, 50, 4, 1, &p).unwrap();
        assert_eq!((r.rows, r.cols), (50, 4));
    }
}
