#!/usr/bin/env python3
"""Interop validation harness: vastgrid's XLSX output vs openpyxl and LibreOffice.

    python3 scripts/interop/run.py [--corpus DIR] [--no-generate] [--big] [--soffice PATH]
                                   [--report FILE] [--known FILE] [--only NAME[,NAME]]

Pipeline (see README.md):
  generate  cargo run -p vg-doc --example interop_corpus  -> DIR/*.xlsx + DIR/manifest.json
  (d) structure   package / XML sanity checks (structure.py)
  (a) openpyxl    loads with warnings as errors; values / formulas / formats vs the manifest
  (b) libreoffice recalculates a copy whose cached values were stripped and exports CSV per sheet;
                  values vs the manifest
  (c) reload      LibreOffice's re-saved xlsx is loaded and saved by vastgrid through Document
                  (`interop_corpus --resave`), and both are compared with the manifest through openpyxl

Exit status 1 when a finding is not listed in --known (one substring per line, '#' comments).
"""
import argparse
import csv
import datetime
import io
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
import warnings
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
sys.path.insert(0, str(HERE))
import structure  # noqa: E402

try:
    import openpyxl
    from openpyxl.utils.datetime import to_excel
except ImportError:  # pragma: no cover
    sys.exit("openpyxl is required: pip install openpyxl")

findings = []  # (file, validator, message)


def finding(file, validator, msg):
    findings.append((file, validator, msg))


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


# ------------------------------------------------------------------ value comparison

def num_eq(a, b):
    if a == b:
        return True
    return math.isclose(a, b, rel_tol=1e-9, abs_tol=1e-12)


def describe(v):
    return repr(v)


ESC = re.compile(r"_x([0-9A-Fa-f]{4})_")


def ooxml_unescape(s):
    """ECMA-376 18.4.6: `_xHHHH_` encodes a UTF-16 code unit (so `_x005F_` is a literal underscore)."""
    return ESC.sub(lambda m: chr(int(m.group(1), 16)), s)


def raw_texts(path):
    """{(sheet name, ref): text} of every text cell, decoded from the package itself (shared
    strings, formula strings, inline strings) per ECMA-376 18.4.6 -- an independent reader that
    does not share openpyxl's partial `_xHHHH_` handling."""
    import xml.etree.ElementTree as ET
    m = "{http://schemas.openxmlformats.org/spreadsheetml/2006/main}"
    rn = "{http://schemas.openxmlformats.org/officeDocument/2006/relationships}"
    out = {}
    try:
        with zipfile.ZipFile(path) as z:
            names = z.namelist()
            sst = []
            sp = next((n for n in names if n.endswith("sharedStrings.xml")), None)
            if sp:
                for si in ET.fromstring(z.read(sp)):
                    sst.append(ooxml_unescape("".join(x.text or "" for x in si.iter(m + "t"))))
            wb = ET.fromstring(z.read("xl/workbook.xml"))
            rels = {r.get("Id"): r.get("Target") for r in ET.fromstring(z.read("xl/_rels/workbook.xml.rels"))}
            for sh in wb.iter(m + "sheet"):
                tgt = rels.get(sh.get(rn + "id"), "")
                part = tgt.lstrip("/") if tgt.startswith("/") else "xl/" + tgt
                if part not in names:
                    continue
                for _, c in ET.iterparse(io.BytesIO(z.read(part))):
                    if c.tag != m + "c":
                        continue
                    ty = c.get("t")
                    if ty == "s":
                        v = c.find(m + "v")
                        if v is not None and (v.text or "").isdigit() and int(v.text) < len(sst):
                            out[(sh.get("name"), c.get("r"))] = sst[int(v.text)]
                    elif ty == "str":
                        v = c.find(m + "v")
                        out[(sh.get("name"), c.get("r"))] = ooxml_unescape(v.text or "") if v is not None else ""
                    elif ty == "inlineStr":
                        out[(sh.get("name"), c.get("r"))] = ooxml_unescape(
                            "".join(x.text or "" for x in c.iter(m + "t")))
                    c.clear()
    except Exception:  # noqa: BLE001
        return out
    return out


def cmp_value(exp, got, raw=None, lo=False):
    """exp: {"t","v"}; got: python value from openpyxl (data_only) / csv string handled elsewhere."""
    t = exp["t"]
    if t == "n":
        if isinstance(got, bool) or not isinstance(got, (int, float)):
            return False
        return num_eq(float(got), float(exp["v"]))
    if t == "s":
        if isinstance(got, str) and got == exp["v"]:
            return True
        if lo and isinstance(got, str) and got == exp["v"].replace("\r\n", "\n").replace("\r", "\n"):
            return True  # LibreOffice normalises line breaks to LF
        # openpyxl does not decode `_xHHHH_` escapes (or decodes them twice): fall back to the
        # text of the string entry THIS cell references, decoded by `raw_texts`.
        return raw is not None and isinstance(got, str) and raw == exp["v"]
    if t == "b":
        return isinstance(got, bool) and got == exp["v"]
    if t == "e":
        return isinstance(got, str) and got == exp["v"]
    return False


# ------------------------------------------------------------------ (a) openpyxl

def cell_getter(path, big, data_only):
    kw = {"data_only": data_only}
    if big:
        kw["read_only"] = True
    wb = openpyxl.load_workbook(path, **kw)
    cache = {}

    def get(sheet, ref):
        if sheet not in wb.sheetnames:
            return None, "no such sheet"
        ws = wb[sheet]
        if big:
            col = openpyxl.utils.cell.coordinate_from_string(ref)
            ci = openpyxl.utils.column_index_from_string(col[0])
            rows = list(ws.iter_rows(min_row=col[1], max_row=col[1], min_col=ci, max_col=ci))
            c = rows[0][0] if rows and rows[0] else None
            return c, None
        return ws[ref], None

    return wb, get


def norm_formula(f):
    if f is None:
        return None
    if not isinstance(f, str):
        f = getattr(f, "text", None) or str(f)
    return f[1:] if f.startswith("=") else f


def chart_series_vals(chart):
    """The value formula of each series of an openpyxl chart (Y values for a scatter chart),
    those of every plot group of a combination chart."""
    out = []
    # A combination chart holds one chart per plot group, itself included.
    for s in (s for c in chart._charts for s in c.series):
        ref = getattr(s, "val", None) or getattr(s, "yVal", None)
        num = getattr(ref, "numRef", None) if ref is not None else None
        out.append(num.f if num is not None else None)
    return out


def check_charts(name, validator, wb, expected):
    """Charts of each sheet, in drawing order: type and series formulas."""
    by_sheet = {}
    for c in expected:
        by_sheet.setdefault(c["sheet"], []).append(c)
    for sheet, want in by_sheet.items():
        got = list(getattr(wb[sheet], "_charts", []))
        if len(got) != len(want):
            finding(name, validator, f"{sheet}: {len(got)} charts != expected {len(want)}")
            continue
        for i, (g, w) in enumerate(zip(got, want)):
            if g.tagname != w["type"]:
                finding(name, validator, f"{sheet} chart {i + 1}: type {g.tagname} != {w['type']}")
            vals = chart_series_vals(g)
            if vals != w["vals"]:
                finding(name, validator, f"{sheet} chart {i + 1}: series {vals} != {w['vals']}")


def check_pivots(name, validator, wb, expected):
    """Pivot tables of each sheet: location and source range (in any order)."""
    by_sheet = {}
    for p in expected:
        by_sheet.setdefault(p["sheet"], []).append((p["location"], p["source"]))
    for sheet, want in by_sheet.items():
        got = []
        for p in getattr(wb[sheet], "_pivots", []):
            src = p.cache.cacheSource.worksheetSource
            got.append((p.location.ref, src.ref if src is not None else None))
        if sorted(got) != sorted(want):
            finding(name, validator, f"{sheet}: pivot tables {sorted(got)} != expected {sorted(want)}")


X14 = "{http://schemas.microsoft.com/office/spreadsheetml/2009/9/main}"
XM = "{http://schemas.microsoft.com/office/excel/2006/main}"
MAIN = "{http://schemas.openxmlformats.org/spreadsheetml/2006/main}"


def sheet_rules(path):
    """{sheet name: (extended formats, validations)} read from the package itself (openpyxl does
    not read worksheet extensions): formats as (sqref, type, formulas), validations as
    (extended, sqref, formulas)."""
    out = {}
    with zipfile.ZipFile(path) as z:
        for name, ws in structure.worksheets(z):
            formats, vals = [], []
            for cf in ws.iter(X14 + "conditionalFormatting"):
                sq = cf.findtext(XM + "sqref")
                for r in cf.iter(X14 + "cfRule"):
                    formats.append((sq, r.get("type"), [f.text for f in r.iter(XM + "f")]))
            for dv in ws.iter(MAIN + "dataValidation"):
                fs = [f.text for f in dv if f.tag in (MAIN + "formula1", MAIN + "formula2")]
                vals.append((False, dv.get("sqref"), fs))
            for dv in ws.iter(X14 + "dataValidation"):
                vals.append((True, dv.findtext(XM + "sqref"), [f.text for f in dv.iter(XM + "f")]))
            out[name] = (formats, vals)
    return out


def check_rules(name, path, case):
    """Extended conditional formats and all validations, exactly, on each sheet that expects some."""
    want = {}
    for f in case.get("ext_formats", []):
        want.setdefault(f["sheet"], ([], []))[0].append((f["sqref"], f["type"], f["formulas"]))
    for v in case.get("validations", []):
        want.setdefault(v["sheet"], ([], []))[1].append((v["ext"], v["sqref"], v["formulas"]))
    if not want:
        return
    got = sheet_rules(path)
    for sheet, (formats, vals) in want.items():
        gf, gv = got.get(sheet, ([], []))
        if gf != formats:
            finding(name, "rules", f"{sheet}: extended formats {gf} != expected {formats}")
        if gv != vals:
            finding(name, "rules", f"{sheet}: validations {gv} != expected {vals}")


def rule_summary(path, sheet):
    """What LibreOffice must keep: areas and kinds of extended formats, areas and formulas of
    validations (it chooses itself which of these are extended ones, and gives a list an unused
    second formula, so only the first counts)."""
    formats, vals = sheet_rules(path).get(sheet, ([], []))
    return sorted((s, t) for s, t, _ in formats), sorted((s, f[:1]) for _, s, f in vals)


def pivot_parts(path):
    """Number of pivot table parts in a package."""
    with zipfile.ZipFile(path) as z:
        return sum(1 for n in z.namelist() if n.startswith("xl/pivotTables/pivotTable") and n.endswith(".xml"))


def chart_parts(path):
    """Number of chart parts in a package."""
    with zipfile.ZipFile(path) as z:
        return sum(1 for n in z.namelist() if n.startswith("xl/charts/chart") and n.endswith(".xml"))


def openpyxl_check(path, case):
    name = case["file"]
    big = case["big"]
    with warnings.catch_warnings(record=True) as w:
        warnings.simplefilter("always")
        try:
            wb_v, getv = cell_getter(path, big, True)
            wb_f, getf = cell_getter(path, big, False)
        except Exception as e:  # noqa: BLE001
            finding(name, "openpyxl", f"load failed: {type(e).__name__}: {e}")
            return None
    for x in w:
        # openpyxl says that it does not read worksheet extensions; `check_rules` does.
        if (case.get("ext_formats") or case.get("validations")) and "extension is not supported" in str(x.message):
            continue
        finding(name, "openpyxl", f"load warning: {x.category.__name__}: {x.message}")
    raws = raw_texts(path) if not big else {}
    if case["sheets"] and wb_v.sheetnames != case["sheets"]:
        finding(name, "openpyxl", f"sheet names {wb_v.sheetnames} != expected {case['sheets']}")
    for c in case["cells"]:
        sheet, ref, exp = c["sheet"], c["ref"], c["exp"]
        cv, err = getv(sheet, ref)
        if err:
            finding(name, "openpyxl", f"{sheet}!{ref}: {err}")
            continue
        got = cv.value if cv is not None else None
        if isinstance(got, (datetime.datetime, datetime.date, datetime.time)):
            is_date = True
            got = float(to_excel(got, wb_v.epoch)) if not isinstance(got, datetime.time) else (
                got.hour * 3600 + got.minute * 60 + got.second + got.microsecond / 1e6) / 86400
        else:
            is_date = bool(cv is not None and getattr(cv, "is_date", False))
        if not cmp_value(exp, got, raw=raws.get((sheet, ref))):
            finding(name, "openpyxl", f"{sheet}!{ref}: value {describe(got)} != expected {describe(exp.get('v'))}")
        if c["date"] and not is_date:
            finding(name, "openpyxl", f"{sheet}!{ref}: not recognised as a date (format {getattr(cv, 'number_format', None)!r})")
        if c["fmt"] is not None and cv is not None and cv.number_format != c["fmt"]:
            finding(name, "openpyxl", f"{sheet}!{ref}: number_format {cv.number_format!r} != {c['fmt']!r}")
        cf, _ = getf(sheet, ref)
        f = None
        if cf is not None:
            if getattr(cf, "data_type", None) == "f":
                f = norm_formula(cf.value)
            elif big and isinstance(cf.value, str) and cf.value.startswith("="):
                f = norm_formula(cf.value)
        if c["is_formula"] and f is None:
            finding(name, "openpyxl", f"{sheet}!{ref}: formula expected, found none")
        if c["formula"] is not None and f is not None and f != c["formula"]:
            finding(name, "openpyxl", f"{sheet}!{ref}: formula {f!r} != expected {c['formula']!r}")
        if not c["is_formula"] and f is not None and exp["t"] != "s":
            finding(name, "openpyxl", f"{sheet}!{ref}: unexpected formula {f!r}")
    if not big:
        for t in case["tables"]:
            ws = wb_f[t["sheet"]]
            tb = ws.tables.get(t["name"])
            if tb is None:
                finding(name, "openpyxl", f"table {t['name']} missing on {t['sheet']}")
            elif tb.ref != t["ref"]:
                finding(name, "openpyxl", f"table {t['name']} ref {tb.ref} != {t['ref']}")
        for n in case["names"]:
            if n["sheet"] is None:
                dn = wb_f.defined_names.get(n["name"])
            else:
                dn = wb_f[n["sheet"]].defined_names.get(n["name"])
            if dn is None:
                finding(name, "openpyxl", f"defined name {n['name']} (scope {n['sheet']}) missing")
            elif dn.attr_text != n["refers_to"]:
                finding(name, "openpyxl", f"defined name {n['name']}: {dn.attr_text!r} != {n['refers_to']!r}")
        for cm in case["comments"]:
            c = wb_f[cm["sheet"]][cm["ref"]].comment
            if c is None:
                finding(name, "openpyxl", f"comment on {cm['sheet']}!{cm['ref']} missing")
            elif c.text != cm["text"]:
                finding(name, "openpyxl", f"comment {cm['sheet']}!{cm['ref']}: {c.text!r} != {cm['text']!r}")
        check_charts(name, "openpyxl", wb_f, case.get("charts", []))
        check_pivots(name, "openpyxl", wb_f, case.get("pivots", []))
        for cf in case["cond_formats"]:
            ws = wb_f[cf["sheet"]]
            have = {str(r.sqref) for r in ws.conditional_formatting}
            if cf["sqref"] not in have:
                finding(name, "openpyxl", f"conditional format {cf['sqref']} missing on {cf['sheet']} (have {sorted(have)})")
    return wb_v


# ------------------------------------------------------------------ LibreOffice

def lo_profile(tmp):
    """A user profile that always recalculates on load (OOXMLRecalcMode 0 = always)."""
    prof = tmp / "lo-profile"
    (prof / "user").mkdir(parents=True, exist_ok=True)
    (prof / "user" / "registrymodifications.xcu").write_text(
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<oor:items xmlns:oor="http://openoffice.org/2001/registry" xmlns:xs="http://www.w3.org/2001/XMLSchema" '
        'xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">\n'
        '<item oor:path="/org.openoffice.Office.Calc/Formula/Load"><prop oor:name="OOXMLRecalcMode" oor:op="fuse"><value>0</value></prop></item>\n'
        '<item oor:path="/org.openoffice.Office.Calc/Formula/Load"><prop oor:name="ODFRecalcMode" oor:op="fuse"><value>0</value></prop></item>\n'
        "</oor:items>\n"
    )
    return prof


def soffice(soffice_bin, prof, args, timeout):
    cmd = [soffice_bin, f"-env:UserInstallation={prof.as_uri()}", "--headless", "--norestore", "--nolockcheck"] + args
    return run(cmd, timeout=timeout)


STRIP = re.compile(rb"(<c\b[^>]*>\s*<f\b[^>]*?(?:/>|>.*?</f>))\s*<v>.*?</v>", re.S)


def strip_cached(src, dst):
    """Copy of an xlsx whose formula cells carry no cached value, so LibreOffice must compute."""
    with zipfile.ZipFile(src) as zi, zipfile.ZipFile(dst, "w", zipfile.ZIP_DEFLATED) as zo:
        for info in zi.infolist():
            data = zi.read(info.filename)
            if info.filename.startswith("xl/worksheets/sheet") and info.filename.endswith(".xml"):
                data = STRIP.sub(rb"\1", data)
            zo.writestr(info.filename, data)


CSV_FILTER = "csv:Text - txt - csv (StarCalc):44,34,76,1,,0,false,false,false,false,false,-1"


def read_csv_sheet(path):
    with open(path, newline="", encoding="utf-8") as fh:
        return list(csv.reader(fh))


def csv_cell(rows, ref):
    col, row = openpyxl.utils.cell.coordinate_from_string(ref)
    ci = openpyxl.utils.column_index_from_string(col) - 1
    if row - 1 >= len(rows) or ci >= len(rows[row - 1]):
        return ""
    return rows[row - 1][ci]


DATE_FORMATS = ["%m/%d/%Y", "%Y-%m-%d", "%m/%d/%Y %H:%M:%S", "%Y-%m-%d %H:%M:%S", "%H:%M:%S", "%I:%M:%S %p", "%d/%m/%Y"]


def displayed_number(text):
    """CSV text of a formatted number cell -> number (percent, dates, times), else None."""
    try:
        return float(text)
    except ValueError:
        pass
    if text.endswith("%"):
        try:
            return float(text[:-1]) / 100
        except ValueError:
            return None
    for fmt in DATE_FORMATS:
        try:
            d = datetime.datetime.strptime(text, fmt)
        except ValueError:
            continue
        if "%d" not in fmt and "%Y" not in fmt:
            return (d.hour * 3600 + d.minute * 60 + d.second) / 86400
        return float(to_excel(d))
    return None


def cmp_csv(exp, text):
    t = exp["t"]
    if t == "n":
        v = displayed_number(text)
        return v is not None and num_eq(v, float(exp["v"]))
    if t == "s":
        return text == exp["v"] or text == exp["v"].replace("\r\n", "\n").replace("\r", "\n")
    if t == "b":
        return text == ("TRUE" if exp["v"] else "FALSE")
    if t == "e":
        return text == exp["v"]
    return False


def lo_csv_check(bin_, prof, path, case, tmp, timeout):
    name = case["file"]
    work = tmp / "lo" / Path(name).stem
    work.mkdir(parents=True, exist_ok=True)
    stripped = work / name
    strip_cached(path, stripped)
    out = work / "csv"
    out.mkdir(exist_ok=True)
    try:
        r = soffice(bin_, prof, ["--convert-to", CSV_FILTER, "--outdir", str(out), str(stripped)], timeout)
    except subprocess.TimeoutExpired:
        finding(name, "libreoffice", f"csv conversion timed out after {timeout}s")
        return
    # Same input, saved as xlsx: LibreOffice's recalculated values as cached values (exact numbers).
    recalc = work / "recalc"
    recalc.mkdir(exist_ok=True)
    try:
        r2 = soffice(bin_, prof, ["--convert-to", "xlsx:Calc MS Excel 2007 XML", "--outdir", str(recalc), str(stripped)], timeout)
        if r2.returncode != 0 or not (recalc / name).exists():
            finding(name, "libreoffice", f"xlsx conversion of the stripped copy failed: {r2.stderr.strip()[:200]}")
        elif case["lo_values"] and not case["big"]:
            for x in compare_values_only(recalc / name, case, "LibreOffice recalculated", lo=True):
                finding(name, "libreoffice", x)
    except subprocess.TimeoutExpired:
        finding(name, "libreoffice", f"xlsx conversion of the stripped copy timed out after {timeout}s")
    files = sorted(out.glob("*.csv"))
    if r.returncode != 0 or not files:
        finding(name, "libreoffice", f"csv conversion failed (rc={r.returncode}): {r.stderr.strip()[:300]}")
        return
    stem = Path(name).stem
    by_sheet = {}
    for sh in case["sheets"]:
        cand = out / f"{stem}-{sh}.csv"
        if cand.exists():
            by_sheet[sh] = read_csv_sheet(cand)
    missing = [s for s in case["sheets"] if s not in by_sheet]
    if missing:
        finding(name, "libreoffice", f"no csv for sheet(s) {missing}; got {[f.name for f in files]}")
    if not case["lo_values"]:
        return
    for c in case["cells"]:
        if not c["lo"] or c["sheet"] not in by_sheet:
            continue
        got = csv_cell(by_sheet[c["sheet"]], c["ref"])
        if not cmp_csv(c["exp"], got):
            finding(name, "libreoffice", f"{c['sheet']}!{c['ref']}: recalculated {got!r} != expected {c['exp'].get('v')!r}")


def lo_resave_check(bin_, prof, path, case, tmp, timeout, corpus_bin):
    name = case["file"]
    out = tmp / "resave" / Path(name).stem
    out.mkdir(parents=True, exist_ok=True)
    try:
        r = soffice(bin_, prof, ["--convert-to", "xlsx:Calc MS Excel 2007 XML", "--outdir", str(out), str(path)], timeout)
    except subprocess.TimeoutExpired:
        finding(name, "libreoffice", f"xlsx re-save timed out after {timeout}s")
        return
    lo_xlsx = out / name
    if r.returncode != 0 or not lo_xlsx.exists():
        finding(name, "libreoffice", f"xlsx re-save failed (rc={r.returncode}): {r.stderr.strip()[:300]}")
        return
    # (c) vastgrid loads LibreOffice's file and writes it back.
    again = out / ("vg-" + name)
    if corpus_bin:
        # Through the real save path: Document::open + Document::save.
        rr = run([str(corpus_bin), "--resave", str(lo_xlsx), str(again)], timeout=timeout)
        if rr.returncode != 0:
            finding(name, "reload", f"vastgrid failed to load/save (Document) LibreOffice's xlsx: {rr.stderr.strip()[:300]}")
            again = None
    else:
        again = None
    want = len(case.get("charts", []))
    if want:
        # LibreOffice understood every chart (it writes back the ones it read), and vastgrid
        # keeps the charts of LibreOffice's file.
        for label, p in (("LibreOffice re-save", lo_xlsx), ("vastgrid re-save of it", again)):
            if p is None or not Path(p).exists():
                continue
            if chart_parts(p) != want:
                finding(name, "reload", f"{label}: {chart_parts(p)} charts != expected {want}")
            else:
                # The same types over the same cells.
                check_charts(name, f"reload ({label})", openpyxl.load_workbook(p), case["charts"])
    want = len(case.get("pivots", []))
    if want:
        # LibreOffice understood every pivot table (it writes back the ones it read), and
        # vastgrid keeps the pivot tables of LibreOffice's file.
        for label, p in (("LibreOffice re-save", lo_xlsx), ("vastgrid re-save of it", again)):
            if p is not None and Path(p).exists() and pivot_parts(p) != want:
                finding(name, "reload", f"{label}: {pivot_parts(p)} pivot tables != expected {want}")
    for sheet in sorted({x["sheet"] for x in case.get("ext_formats", []) + case.get("validations", [])}):
        # LibreOffice understood the extended rules, and vastgrid keeps those LibreOffice writes.
        want = rule_summary(path, sheet)
        for label, p in (("LibreOffice re-save", lo_xlsx), ("vastgrid re-save of it", again)):
            if p is not None and Path(p).exists() and rule_summary(p, sheet) != want:
                finding(name, "reload", f"{label}: rules of {sheet} {rule_summary(p, sheet)} != {want}")
    if case["big"]:
        return
    for label, p in (("LibreOffice re-save", lo_xlsx), ("vastgrid re-save of it", again)):
        if p is None or not Path(p).exists():
            continue
        for x in compare_values_only(p, case, label, lo=True):
            finding(name, "reload", x)


def compare_values_only(path, case, label, lo=False):
    """Cached values of `path` vs the manifest (cells flagged lo only)."""
    problems = []
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        try:
            wb = openpyxl.load_workbook(path, data_only=True)
        except Exception as e:  # noqa: BLE001
            return [f"{label}: openpyxl load failed: {e}"]
    raws = raw_texts(path)
    if case["sheets"] and wb.sheetnames != case["sheets"]:
        problems.append(f"{label}: sheet names {wb.sheetnames} != {case['sheets']}")
    for c in case["cells"]:
        if not c["lo"] or c["sheet"] not in wb.sheetnames:
            continue
        cv = wb[c["sheet"]][c["ref"]]
        got = cv.value
        if isinstance(got, (datetime.datetime, datetime.date, datetime.time)):
            got = float(to_excel(got, wb.epoch)) if not isinstance(got, datetime.time) else (
                got.hour * 3600 + got.minute * 60 + got.second) / 86400
        if not cmp_value(c["exp"], got, raw=raws.get((c["sheet"], c["ref"])), lo=lo):
            problems.append(f"{label}: {c['sheet']}!{c['ref']}: {got!r} != expected {c['exp'].get('v')!r}")
    return problems


# ------------------------------------------------------------------ driver

def load_known(path):
    if not path or not Path(path).exists():
        return []
    return [l.strip() for l in Path(path).read_text().splitlines() if l.strip() and not l.startswith("#")]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--corpus", help="corpus directory (default: a temp dir)")
    ap.add_argument("--no-generate", action="store_true", help="reuse --corpus as it is")
    ap.add_argument("--big", action="store_true", help="include the 1,048,576-row sheet (slow in LibreOffice)")
    ap.add_argument("--soffice", default=shutil.which("soffice") or shutil.which("libreoffice"))
    ap.add_argument("--report", help="write a markdown report here")
    ap.add_argument("--known", default=str(HERE / "known_issues.txt"), help="known findings (substring per line)")
    ap.add_argument("--only", help="comma separated file stems to check")
    ap.add_argument("--timeout", type=int, default=120)
    ap.add_argument("--no-libreoffice", action="store_true")
    ap.add_argument("--release", action="store_true", help="build the Rust tools in release mode")
    args = ap.parse_args()

    tmp = Path(tempfile.mkdtemp(prefix="vg-interop-"))
    corpus = Path(args.corpus) if args.corpus else tmp / "corpus"
    corpus.mkdir(parents=True, exist_ok=True)
    prof_flag = ["--release"] if args.release else []
    # One build of the corpus tool: it generates the corpus and, with --resave, loads and saves
    # a file through Document (the real save path) for validator (c).
    corpus_bin = ROOT / "target" / ("release" if args.release else "debug") / "examples" / "interop_corpus"
    b = subprocess.run(["cargo", "build", "-q", *prof_flag, "-p", "vg-doc", "--example", "interop_corpus"], cwd=ROOT)
    if b.returncode != 0 or not corpus_bin.exists():
        sys.exit("cargo build of the interop_corpus example failed")
    if not args.no_generate:
        cmd = [str(corpus_bin), str(corpus)]
        if not args.big:
            cmd.append("--no-big")
        r = subprocess.run(cmd, cwd=ROOT)
        if r.returncode:
            sys.exit("corpus generation failed")
    manifest = json.loads((corpus / "manifest.json").read_text())
    cases = manifest["cases"]
    if args.only:
        want = set(args.only.split(","))
        cases = [c for c in cases if Path(c["file"]).stem in want]

    lo_ok = bool(args.soffice) and not args.no_libreoffice
    prof = lo_profile(tmp) if lo_ok else None
    if not lo_ok and not args.no_libreoffice:
        print("warning: soffice not found; skipping the LibreOffice validators", file=sys.stderr)

    rows = []
    for case in cases:
        path = corpus / case["file"]
        before = len(findings)
        if not path.exists():
            finding(case["file"], "generate", "file missing from the corpus")
            continue
        for p in structure.check(str(path)):
            finding(case["file"], "structure", p)
        check_rules(case["file"], path, case)
        openpyxl_check(path, case)
        if lo_ok and (not case["big"] or args.big):
            lo_csv_check(args.soffice, prof, path, case, tmp, args.timeout)
            lo_resave_check(args.soffice, prof, path, case, tmp, args.timeout, corpus_bin)
        rows.append((case["file"], len(findings) - before))

    known = load_known(args.known)
    new, old = [], []
    for f in findings:
        line = f"{f[0]} [{f[1]}] {f[2]}"
        (old if any(k in line for k in known) else new).append(line)

    out = io.StringIO()
    out.write("# Interop report\n\n| file | findings |\n|---|---|\n")
    for n, c in rows:
        out.write(f"| {n} | {'ok' if c == 0 else c} |\n")
    out.write(f"\n{len(new)} new finding(s), {len(old)} known.\n")
    for title, lst in (("New findings", new), ("Known findings", old)):
        if lst:
            out.write(f"\n## {title}\n\n")
            for l in lst:
                out.write(f"- {l}\n")
    text = out.getvalue()
    print(text)
    if args.report:
        Path(args.report).write_text(text)
    if not args.corpus:
        shutil.rmtree(tmp, ignore_errors=True)
    sys.exit(1 if new else 0)


if __name__ == "__main__":
    main()
