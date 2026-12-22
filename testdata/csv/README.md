# CSV fixtures (wp1-csv)

Tiny hand-made files exercised by `crates/vg-csv/src/tests.rs`.

| file | what it covers |
|------|----------------|
| bom_utf8.csv | UTF-8 BOM, CRLF, quoted field with delimiter and doubled quotes |
| utf16le_bom.csv / utf16be_bom.csv | UTF-16 with BOM, transcoded to a temp UTF-8 map |
| utf16le_nobom.csv | UTF-16LE without BOM (NUL-pattern heuristic) |
| cp1252.csv | invalid UTF-8 -> windows-1252 fallback (euro sign, curly quotes) |
| semicolon.csv / tab.tsv / pipe.csv | delimiter sniffing |
| quoted_multiline.csv | embedded newline, doubled quotes, embedded delimiter |
| mixed_eol.csv | LF, CRLF and bare CR in one file |
| ragged.csv | missing/extra fields, blank line |
| no_header.csv / text_header.csv | header heuristic (numeric data; all-text data stays headerless) |
| semicolon_decimal_comma.csv | `;` delimiter with decimal-comma numbers (European locale export) |
| stray_quote.csv | quote inside an unquoted field and text after a closing quote (lenient, warns) |
| unterminated.csv | quoted field that runs to EOF (warns) |
| empty.csv / header_only.csv / no_trailing_newline.csv | degenerate shapes |
| leading_zero_ids.csv | leading-zero strings stay text (col_hint) |
| enc_utf8_nobom.csv | UTF-8 without BOM: accented letters, euro sign, CJK, an emoji, no trailing newline |
| enc_utf16le_bom_crlf.csv / enc_utf16be_bom_crlf.csv | UTF-16 with BOM, CRLF, quoted CRLF inside a field, surrogate pair, doubled quotes |
| enc_cp1252_smart.csv | windows-1252 bytes 0x80 (euro), 0x93/0x94 (smart quotes), 0xE9, 0x85, 0x96 and a quoted field |

The `enc_*` files and every other fixture are also exercised by
`crates/vg-csv/tests/save_roundtrip.rs` (open -> save -> reopen; saves are always UTF-8).
`.gitattributes` marks the directory `-text` so line endings stay byte-exact on Windows checkouts.

`unverified`: all-text files get no header row (text_header.csv; Excel never promotes one, the
user can override), and lenient stray-quote
handling (stray_quote.csv: `"x"y` reads `xy`) follow common spreadsheet behaviour but have not
been checked against an Excel-authored fixture.

Fuzzing findings that are spec ambiguities rather than bugs are listed in `UNVERIFIED.md`.
