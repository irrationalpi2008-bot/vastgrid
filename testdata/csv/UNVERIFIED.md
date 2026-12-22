# Unverified CSV behaviour (found while fuzzing vg-csv)

Cases where the fuzz targets in `crates/vg-csv/fuzz` hit a spec ambiguity. vg-csv picks the
behaviour below, consistent with its docs; none of it has been checked against Excel yet.

| case | vg-csv behaviour | status |
|------|------------------|--------|
| Saving without a BOM when the first cell of the file starts with U+FEFF (zero-width no-break space) | The writer quotes that field (`"\u{FEFF}text"`), because a reader, Excel included, takes unquoted leading `EF BB BF` bytes for a byte-order mark and drops them. With `bom: true` nothing changes (the reader strips exactly one BOM). | `unverified` |
| Numbers whose shortest round-trip text needs 16 or 17 significant digits (e.g. `0.30000000000000004`, `2.052027465057548E+236`) | The writer keeps all digits so the value re-parses exactly; on reopening, `is_number` / `col_hint` classify such text as Text (the "more than 15 significant digits is Text" rule). Excel writes at most 15 significant digits in CSV and would read the long form as a (rounded) number. | `unverified` |
