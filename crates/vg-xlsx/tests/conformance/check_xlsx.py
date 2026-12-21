#!/usr/bin/env python3
"""Load an .xlsx with openpyxl and dump its cells as JSON (conformance oracle for vg-xlsx).

Usage:
    python3 check_xlsx.py FILE.xlsx                # JSON on stdout
    python3 check_xlsx.py A.xlsx --compare B.xlsx  # exit 1 if values/formulas/formats differ

Output: {"date1904": bool, "sheets": [{"name", "hidden", "cells": {"A1": {"v", "f", "fmt"}}}]}
"v" is the cached value (numbers as floats, dates as Excel serials, errors as "#N/A" ...),
"f" the formula text without "=", "fmt" the number format code. Requires `pip install openpyxl`.
Used by the Phase 2 conformance workflow together with the `roundtrip` example:
    cargo run -p vg-xlsx --example roundtrip -- in.xlsx out.xlsx
    python3 check_xlsx.py in.xlsx --compare out.xlsx
"""
import datetime
import json
import sys

try:
    import openpyxl
    from openpyxl.utils.datetime import to_excel
except ImportError:  # pragma: no cover
    sys.exit("openpyxl is required: pip install openpyxl")


def dump(path):
    wb_f = openpyxl.load_workbook(path, data_only=False)
    wb_v = openpyxl.load_workbook(path, data_only=True)
    epoch = wb_v.epoch
    out = {"date1904": epoch == openpyxl.utils.datetime.MAC_EPOCH, "sheets": []}
    for ws_f, ws_v in zip(wb_f.worksheets, wb_v.worksheets):
        cells = {}
        for row in ws_f.iter_rows():
            for c in row:
                v = ws_v[c.coordinate].value
                f = c.value if c.data_type == "f" else None
                if v is None and f is None:
                    continue
                if isinstance(v, (datetime.datetime, datetime.date, datetime.time)):
                    v = float(to_excel(v, epoch))
                elif isinstance(v, bool):
                    pass
                elif isinstance(v, (int, float)):
                    v = float(v)
                if f is not None and not isinstance(f, str):
                    f = getattr(f, "text", str(f))
                if isinstance(f, str) and f.startswith("="):
                    f = f[1:]
                cells[c.coordinate] = {"v": v, "f": f, "fmt": c.number_format}
        out["sheets"].append(
            {"name": ws_f.title, "hidden": ws_f.sheet_state != "visible", "cells": cells}
        )
    return out


def main(argv):
    if len(argv) == 2:
        json.dump(dump(argv[1]), sys.stdout, indent=1, ensure_ascii=False, sort_keys=True)
        print()
        return 0
    if len(argv) == 4 and argv[2] == "--compare":
        a, b = dump(argv[1]), dump(argv[3])
        if a == b:
            print("identical")
            return 0
        for sa, sb in zip(a["sheets"], b["sheets"]):
            keys = sorted(set(sa["cells"]) | set(sb["cells"]))
            for k in keys:
                if sa["cells"].get(k) != sb["cells"].get(k):
                    print(f"{sa['name']}!{k}: {sa['cells'].get(k)} != {sb['cells'].get(k)}")
        if len(a["sheets"]) != len(b["sheets"]) or a["date1904"] != b["date1904"]:
            print("sheet count or date system differs")
        return 1
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
