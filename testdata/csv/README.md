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

`unverified`: all-text files get no header row (text_header.csv; Excel never promotes one, the
user can override), and lenient stray-quote
handling (stray_quote.csv: `"x"y` reads `xy`) follow common spreadsheet behaviour but have not
been checked against an Excel-authored fixture.

Fuzzing findings that are spec ambiguities rather than bugs are listed in `UNVERIFIED.md`.
