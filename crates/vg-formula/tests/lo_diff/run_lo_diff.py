#!/usr/bin/env python3
"""LibreOffice differential for the vastgrid formula golden corpus.

Pipeline (run by the conformance CI job in a LibreOffice container, or locally):

    cargo run -p vg-formula --example dump_golden golden.tsv
    /usr/bin/python3 crates/vg-formula/tests/lo_diff/run_lo_diff.py golden.tsv \
        --known testdata/formula/known-excel-diffs.toml --report lo_report.tsv

For every case an .xlsx with sheets Sheet1, Sheet2 and "My Sheet" is written with openpyxl
(inputs as typed cells, the formula in Excel syntax at the case's cell). LibreOffice loads it
headless over UNO, recalculates everything and the formula cell's result is compared with the
golden expectation. Cases listed in known-excel-diffs.toml (LibreOffice is known to differ from
Excel there) are reported but do not fail the run. Exit status 1 = unexpected differences.

Needs: soffice on PATH, the `uno` module (python3-uno) and openpyxl.
"""
import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time

import openpyxl
from openpyxl.cell.cell import TYPE_STRING

SHEETS = ["Sheet1", "Sheet2", "My Sheet"]


def parse_known(path):
    """Reads the `[[diff]]` tables of known-excel-diffs.toml: returns {(file, formula)}."""
    known = set()
    if not path or not os.path.exists(path):
        return known
    cur = {}
    for line in open(path, encoding="utf-8"):
        line = line.strip()
        if line == "[[diff]]":
            if "formula" in cur:
                known.add((cur.get("file", ""), cur["formula"]))
            cur = {}
            continue
        m = re.match(r'^(\w+)\s*=\s*"((?:[^"\\]|\\.)*)"', line)
        if m:
            cur[m.group(1)] = json.loads('"' + m.group(2) + '"')
    if "formula" in cur:
        known.add((cur.get("file", ""), cur["formula"]))
    return known


def typed(kind, text):
    if kind == "num":
        return float(text)
    if kind == "bool":
        return text == "TRUE"
    return text  # text and error literals


# Functions newer than Excel 2007 are stored in xlsx with an `_xlfn.` prefix; readers
# (LibreOffice included) report #NAME? for them without it.
XLFN = {
    "AGGREGATE", "CEILING.MATH", "CONCAT", "DAYS", "FLOOR.MATH", "IFNA", "IFS", "ISOWEEKNUM",
    "MAXIFS", "MINIFS", "MODE.SNGL", "NETWORKDAYS.INTL", "NUMBERVALUE", "PERCENTILE.EXC",
    "PERCENTILE.INC", "QUARTILE.EXC", "QUARTILE.INC", "RANK.AVG", "RANK.EQ", "STDEV.P",
    "STDEV.S", "SWITCH", "TEXTAFTER", "TEXTBEFORE", "TEXTJOIN", "UNICHAR", "UNICODE", "VAR.P",
    "VAR.S", "WORKDAY.INTL", "XLOOKUP", "XMATCH", "XOR",
}
XLFN_RE = re.compile(
    r'("(?:[^"]|"")*")|(?<![\w.])(' + "|".join(re.escape(n) for n in sorted(XLFN, key=len, reverse=True)) + r")\(",
    re.IGNORECASE,
)


def to_xlsx_formula(formula):
    """Adds the `_xlfn.` storage prefix to post-2007 function names outside string literals."""
    return XLFN_RE.sub(lambda m: m.group(1) or "_xlfn." + m.group(2).upper() + "(", formula)


def write_case(path, case):
    wb = openpyxl.Workbook()
    wb.active.title = SHEETS[0]
    for name in SHEETS[1:]:
        wb.create_sheet(name)
    for item in case["inputs"]:
        key, rest = item.split("=", 1)
        kind, text = rest.split(":", 1)
        sheet = SHEETS[0]
        if "!" in key:
            sheet, key = key.rsplit("!", 1)
            sheet = next(s for s in SHEETS if s.lower() == sheet.strip("'").lower())
        cell = wb[sheet][key]
        cell.value = typed(kind, text)
        if kind == "text":
            cell.data_type = TYPE_STRING
    target = case["cell"]
    sheet = SHEETS[0]
    if "!" in target:
        sheet, target = target.rsplit("!", 1)
    wb[sheet][target] = "=" + to_xlsx_formula(case["formula"])
    wb.save(path)


def connect(port):
    import uno  # noqa: F401  (python3-uno)

    local = uno.getComponentContext()
    resolver = local.ServiceManager.createInstanceWithContext(
        "com.sun.star.bridge.UnoUrlResolver", local
    )
    for _ in range(100):
        try:
            ctx = resolver.resolve(
                f"uno:socket,host=localhost,port={port};urp;StarOffice.ComponentContext"
            )
            return ctx.ServiceManager.createInstanceWithContext(
                "com.sun.star.frame.Desktop", ctx
            )
        except Exception:  # LibreOffice still starting
            time.sleep(0.3)
    raise SystemExit("could not connect to soffice")


def prop(name, value):
    import uno
    from com.sun.star.beans import PropertyValue

    p = PropertyValue()
    p.Name = name
    p.Value = value
    return p


def evaluate(desktop, path, cell):
    import uno

    url = uno.systemPathToFileUrl(path)
    doc = desktop.loadComponentFromURL(url, "_blank", 0, (prop("Hidden", True),))
    try:
        doc.calculateAll()
        sheet_name = SHEETS[0]
        if "!" in cell:
            sheet_name, cell = cell.rsplit("!", 1)
        c = doc.Sheets.getByName(sheet_name).getCellRangeByName(cell)
        rt = c.FormulaResultType2  # 1 value, 2 string, 4 error
        if c.getError() != 0 or rt == 4:
            s = c.getString()
            return ("error", s if s.startswith("#") else "#VALUE!" if s.startswith("Err:") else s)
        if rt == 2:
            return ("text", c.getString())
        s = c.getString()
        if s in ("TRUE", "FALSE"):
            return ("bool", s)
        return ("num", repr(c.getValue()))
    finally:
        doc.close(True)


def same(kind, want, got):
    gk, gv = got
    if kind == "num" and gk == "num":
        a, b = float(want), float(gv)
        return abs(a - b) <= 1e-9 * max(1.0, abs(a))
    if kind == "bool" and gk == "num":  # LibreOffice booleans are numbers
        return float(gv) == (1.0 if want == "TRUE" else 0.0)
    return kind == gk and want == gv


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("tsv")
    ap.add_argument("--known", default="testdata/formula/known-excel-diffs.toml")
    ap.add_argument("--report", default="lo_report.tsv")
    ap.add_argument("--port", type=int, default=2389)
    ap.add_argument("--limit", type=int, default=0)
    args = ap.parse_args()

    rows = []
    with open(args.tsv, encoding="utf-8") as f:
        header = f.readline().rstrip("\n").split("\t")
        for line in f:
            vals = line.rstrip("\n").split("\t")
            case = dict(zip(header, vals))
            case["inputs"] = [x for x in case.get("inputs", "").split("\x1f") if x]
            rows.append(case)
    if args.limit:
        rows = rows[: args.limit]
    known = parse_known(args.known)

    profile = tempfile.mkdtemp(prefix="lo_profile_")
    proc = subprocess.Popen(
        [
            "soffice",
            "--headless",
            "--invisible",
            "--nologo",
            "--norestore",
            f"-env:UserInstallation=file://{profile}",
            f"--accept=socket,host=localhost,port={args.port};urp;",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    unexpected = known_hits = ok = 0
    try:
        desktop = connect(args.port)
        work = tempfile.mkdtemp(prefix="lo_cases_")
        with open(args.report, "w", encoding="utf-8") as rep:
            rep.write("id\tfile\tline\tstatus\tformula\texpected\tlibreoffice\tknown\n")
            for case in rows:
                if case["expected_kind"] == "array":
                    # Spilled results need a dynamic-array sheet; not compared yet.
                    continue
                path = os.path.join(work, f"c{case['id']}.xlsx")
                try:
                    write_case(path, case)
                    got = evaluate(desktop, path, case["cell"])
                except Exception as e:  # report, keep going
                    got = ("exception", str(e).replace("\t", " ")[:200])
                if same(case["expected_kind"], case["expected"], got):
                    ok += 1
                    continue
                is_known = (case["file"], case["formula"]) in known
                known_hits += is_known
                unexpected += not is_known
                rep.write(
                    "\t".join(
                        [
                            case["id"],
                            case["file"],
                            case["line"],
                            case["status"],
                            case["formula"],
                            f"{case['expected_kind']}:{case['expected']}",
                            f"{got[0]}:{got[1]}",
                            "known" if is_known else "NEW",
                        ]
                    )
                    + "\n"
                )
    finally:
        proc.terminate()
    print(f"LibreOffice differential: {ok} agree, {known_hits} known diffs, {unexpected} new diffs")
    sys.exit(1 if unexpected else 0)


if __name__ == "__main__":
    main()
