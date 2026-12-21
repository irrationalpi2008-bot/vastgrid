#!/usr/bin/env python3
"""Rebuilds the hand-made XLSX fixtures in this directory from the XML sources under src/.

Usage: python3 testdata/xlsx/build_fixtures.py

Each src/<name>/ directory becomes <name>.xlsx (src/macro becomes macro.xlsm). Output is
deterministic (sorted entries, [Content_Types].xml first, fixed timestamps), so rebuilding
without source changes produces byte-identical files. zip64.xlsx forces ZIP64 headers on every
entry. Real Excel-authored files belong in excel/ instead (see excel/README.md).
"""
import os
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = os.path.join(HERE, "src")
STAMP = (1980, 1, 1, 0, 0, 0)


def build(name):
    root = os.path.join(SRC, name)
    files = []
    for d, _, fs in os.walk(root):
        for f in fs:
            p = os.path.join(d, f)
            files.append(os.path.relpath(p, root).replace(os.sep, "/"))
    files.sort(key=lambda n: (n != "[Content_Types].xml", n))
    out = os.path.join(HERE, name + (".xlsm" if name == "macro" else ".xlsx"))
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        for n in files:
            info = zipfile.ZipInfo(n, STAMP)
            info.compress_type = zipfile.ZIP_DEFLATED
            with open(os.path.join(root, n), "rb") as fh:
                data = fh.read()
            with z.open(info, "w", force_zip64=(name == "zip64")) as w:
                w.write(data)
    print(out, os.path.getsize(out), "bytes")


if __name__ == "__main__":
    for name in sorted(os.listdir(SRC)):
        build(name)
