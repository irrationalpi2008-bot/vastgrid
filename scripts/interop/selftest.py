#!/usr/bin/env python3
"""Self-test of the validators: they must reject deliberately broken packages.

    python3 scripts/interop/selftest.py [corpus-dir]     # default: builds nothing, needs a corpus

Takes a good file from the corpus (tables.xlsx), applies one mutation at a time and asserts that
structure.py (and the cached-value stripper of run.py) notice it.
"""
import re
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import run  # noqa: E402
import structure  # noqa: E402

CORPUS = Path(sys.argv[1]) if len(sys.argv) > 1 and not sys.argv[1].startswith("-") else None


def mutate(src, dst, fn):
    with zipfile.ZipFile(src) as zi, zipfile.ZipFile(dst, "w", zipfile.ZIP_DEFLATED) as zo:
        for i in zi.infolist():
            data = zi.read(i.filename)
            out = fn(i.filename, data)
            if out is not None:
                zo.writestr(i.filename, out)


@unittest.skipUnless(CORPUS and (CORPUS / "tables.xlsx").exists(), "needs a corpus directory argument")
class Selftest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.src = CORPUS / "tables.xlsx"

    def problems(self, fn):
        dst = self.tmp / "m.xlsx"
        mutate(self.src, dst, fn)
        return structure.check(str(dst))

    def test_clean(self):
        self.assertEqual(structure.check(str(self.src)), [])

    def test_worksheet_order(self):
        def f(n, d):
            if n == "xl/worksheets/sheet1.xml":
                s = d.decode()
                m = re.search(r"<pageMargins[^>]*/>", s)
                s = s.replace(m.group(0), "") .replace("<sheetData>", m.group(0) + "<sheetData>")
                return s.encode()
            return d
        self.assertTrue(any("out of schema order" in p for p in self.problems(f)))

    def test_missing_content_type(self):
        def f(n, d):
            if n == "[Content_Types].xml":
                return re.sub(rb'<Override PartName="/xl/tables/table1.xml"[^>]*/>', b"", d)
            return d
        self.assertTrue(any("no content type" in p or "content type is" in p for p in self.problems(f)))

    def test_duplicate_sheet_name(self):
        def g(n, d):
            if n == "xl/workbook.xml":
                return d.replace(b"</sheets>", b'<sheet name="orders" sheetId="9" r:id="rId1"/></sheets>')
            return d
        self.assertTrue(any("duplicate sheet name" in p for p in self.problems(g)))

    def test_duplicate_table_name(self):
        """A second table part with the same name, registered on the same sheet."""
        dst = self.tmp / "m.xlsx"

        def h(n, d):
            if n == "xl/worksheets/sheet1.xml":
                return d.replace(b"</tableParts>", b'<tablePart r:id="rId77"/></tableParts>').replace(
                    b'tableParts count="1"', b'tableParts count="2"')
            if n == "xl/worksheets/_rels/sheet1.xml.rels":
                return d.replace(b"</Relationships>", b'<Relationship Id="rId77" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/table" Target="../tables/table2.xml"/></Relationships>')
            if n == "[Content_Types].xml":
                return d.replace(b"</Types>", b'<Override PartName="/xl/tables/table2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml"/></Types>')
            return d

        with zipfile.ZipFile(self.src) as zi, zipfile.ZipFile(dst, "w") as zo:
            for i in zi.infolist():
                data = zi.read(i.filename)
                zo.writestr(i.filename, h(i.filename, data))
                if i.filename == "xl/tables/table1.xml":
                    zo.writestr("xl/tables/table2.xml", data)
        ps = structure.check(str(dst))
        self.assertTrue(any("also used by" in p for p in ps), ps)

    def test_not_well_formed(self):
        def f(n, d):
            return d[:-10] if n == "xl/styles.xml" else d
        self.assertTrue(any("not well-formed" in p for p in self.problems(f)))

    def test_shared_string_out_of_range(self):
        def f(n, d):
            if n == "xl/worksheets/sheet1.xml":
                return re.sub(rb'(t="s"[^>]*><v>)\d+', rb"\g<1>999", d, count=1)
            return d
        self.assertTrue(any("shared string" in p for p in self.problems(f)))

    # ---- worksheet extensions

    def test_extended_rules(self):
        src = CORPUS / "x14_rules.xlsx"
        self.assertEqual(structure.check(str(src)), [])
        case = {
            "ext_formats": [{"sheet": "Rules", "sqref": "A1:A7", "type": "dataBar", "formulas": []}],
            "validations": [],
        }

        def broken(old, new):
            dst = self.tmp / "x.xlsx"
            mutate(src, dst, lambda n, d: d.replace(old, new, 1) if n == "xl/worksheets/sheet1.xml" else d)
            return dst

        def says(old, new, what):
            ps = structure.check(str(broken(old, new)))
            self.assertTrue(any(what in p for p in ps), ps)

        says(b"000000000001}</x14:id>", b"000000000009}</x14:id>", "x14:id links")
        says(b"<xm:sqref>B1:B7</xm:sqref>", b"", "x14:conditionalFormatting holds")
        says(b"<xm:sqref>E1:E7</xm:sqref>", b"", "x14:dataValidation holds")
        # A rule left at its old place is not the expected one.
        run.findings.clear()
        run.check_rules("x", broken(b"<xm:sqref>A1:A7<", b"<xm:sqref>A1:A5<"), case)
        self.assertTrue(run.findings)

    def test_strip_cached_removes_formula_values(self):
        dst = self.tmp / "s.xlsx"
        run.strip_cached(self.src, dst)
        with zipfile.ZipFile(self.src) as a, zipfile.ZipFile(dst) as b:
            before = a.read("xl/worksheets/sheet1.xml").decode()
            after = b.read("xl/worksheets/sheet1.xml").decode()
        self.assertTrue(re.search(r"</f><v>", before))
        self.assertFalse(re.search(r"</f>\s*<v>", after))
        # Plain values are untouched.
        self.assertIn("<v>", after)

    # ---- value comparison (validator a / b / c)

    def case_for(self, ref, text):
        return {
            "file": "m.xlsx", "big": False, "sheets": ["Orders"], "tables": [], "names": [],
            "comments": [], "cond_formats": [], "lo_values": True,
            "cells": [{"sheet": "Orders", "ref": ref, "exp": {"t": "s", "v": text}, "formula": None,
                       "is_formula": False, "fmt": None, "date": False, "lo": True}],
        }

    def test_openpyxl_check_accepts_the_right_string_and_rejects_a_wrong_sst_index(self):
        good = self.tmp / "good.xlsx"
        mutate(self.src, good, lambda n, d: d)
        run.findings.clear()
        run.openpyxl_check(good, self.case_for("A2", "Apple"))
        self.assertEqual(run.findings, [])
        # Point A2 at another shared string: the value is wrong and no fallback may excuse it.
        def f(n, d):
            if n == "xl/worksheets/sheet1.xml":
                return re.sub(rb'(<c r="A2"[^>]*t="s"[^>]*><v>)(\d+)', lambda m: m.group(1) + str((int(m.group(2)) + 1) % 4).encode(), d)
            return d
        bad = self.tmp / "bad.xlsx"
        mutate(self.src, bad, f)
        run.findings.clear()
        run.openpyxl_check(bad, self.case_for("A2", "Apple"))
        self.assertTrue(any("A2" in x[2] for x in run.findings), run.findings)
        self.assertEqual(run.compare_values_only(bad, self.case_for("A2", "Apple"), "x") != [], True)

    def test_raw_text_fallback_decodes_escapes_per_cell(self):
        # `_x0001_` is U+0001 for Excel; openpyxl leaves it undecoded.
        def f(n, d):
            if n == "xl/sharedStrings.xml":
                return d.replace(b"Apple", b"A_x0001_pple", 1)
            return d
        p = self.tmp / "esc.xlsx"
        mutate(self.src, p, f)
        self.assertEqual(run.raw_texts(p)[("Orders", "A2")], "A\x01pple")
        run.findings.clear()
        run.openpyxl_check(p, self.case_for("A2", "A\x01pple"))
        self.assertEqual(run.findings, [])
        run.findings.clear()
        run.openpyxl_check(p, self.case_for("A2", "Apple"))
        self.assertTrue(run.findings)

    def test_cmp_value_rejects_mismatches(self):
        n = {"t": "n", "v": 1.5}
        self.assertTrue(run.cmp_value(n, 1.5))
        self.assertFalse(run.cmp_value(n, 1.6))
        self.assertFalse(run.cmp_value(n, True))
        self.assertFalse(run.cmp_value(n, "1.5"))
        self.assertFalse(run.cmp_value({"t": "b", "v": True}, 1))
        self.assertFalse(run.cmp_value({"t": "e", "v": "#N/A"}, "#DIV/0!"))
        self.assertFalse(run.cmp_value({"t": "s", "v": "a"}, "b"))
        self.assertFalse(run.cmp_value({"t": "s", "v": "a"}, "b", raw="b"))
        self.assertFalse(run.cmp_value({"t": "s", "v": "a\r\nb"}, "a\nb"))  # only LibreOffice may fold CRLF
        self.assertTrue(run.cmp_value({"t": "s", "v": "a\r\nb"}, "a\nb", lo=True))

    def test_cmp_csv_rejects_mismatches(self):
        self.assertTrue(run.cmp_csv({"t": "n", "v": 0.5}, "50%"))
        self.assertFalse(run.cmp_csv({"t": "n", "v": 0.5}, "51%"))
        self.assertFalse(run.cmp_csv({"t": "b", "v": True}, "FALSE"))
        self.assertFalse(run.cmp_csv({"t": "e", "v": "#N/A"}, "#VALUE!"))

    def test_missing_xml_declaration_is_not_a_problem(self):
        def f(n, d):
            return d.replace(b'<?xml version="1.0" encoding="UTF-8" standalone="yes"?>', b"") if n == "xl/styles.xml" else d
        self.assertEqual(self.problems(f), [])


if __name__ == "__main__":
    sys.argv = sys.argv[:1] + [a for a in sys.argv[2:] if a.startswith("-")] if CORPUS else sys.argv
    unittest.main()
