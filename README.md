# vastgrid

A fast, cross-platform (Windows, macOS, Linux) desktop spreadsheet written in Rust.

- Opens multi-GB CSV/TSV files (100M+ rows) near-instantly, with smooth scrolling and low RAM use: the file is memory-mapped and indexed in the background, never fully loaded.
- Reads and writes XLSX.
- Excel-compatible formulas, date serials and number formats.
- One small native binary. No Electron, no webview.

**Status:** early development. The workspace skeleton and interfaces are in place; the engines are being built.

## Build

```
cargo run --release -p vg-app -- path/to/file.csv
```

Linux needs `libxkbcommon-dev libwayland-dev libx11-dev libgl1-mesa-dev`.

## Layout

See [ARCHITECTURE.md](ARCHITECTURE.md) for the design and [AGENTS.md](AGENTS.md) for contributor rules.

## License

MIT OR Apache-2.0
