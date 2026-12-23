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


if __name__ == "__main__":
    sys.argv = sys.argv[:1] + [a for a in sys.argv[2:] if a.startswith("-")] if CORPUS else sys.argv
    unittest.main()
