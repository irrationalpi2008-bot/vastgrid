"""Package- and XML-level sanity checks of an .xlsx (validator d).

Not a full XSD validation (see crates/vg-xlsx/tests/conformance/validate_xsd.sh for that): checks
well-formedness, ECMA-376 child ordering of the worksheet / workbook / styleSheet roots,
[Content_Types].xml and relationship consistency, and uniqueness of sheet / table / name ids.
`check(path)` returns a list of problem strings (empty = clean).
"""
import posixpath
import re
import zipfile
import xml.etree.ElementTree as ET

M = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
R = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
PR = "http://schemas.openxmlformats.org/package/2006/relationships"
CT = "http://schemas.openxmlformats.org/package/2006/content-types"
X14 = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"

WORKSHEET_ORDER = """sheetPr dimension sheetViews sheetFormatPr cols sheetData sheetCalcPr sheetProtection
protectedRanges scenarios autoFilter sortState dataConsolidate customSheetViews mergeCells phoneticPr
conditionalFormatting dataValidations hyperlinks printOptions pageMargins pageSetup headerFooter rowBreaks
colBreaks customProperties cellWatches ignoredErrors smartTags drawing legacyDrawing legacyDrawingHF
drawingHF picture oleObjects controls webPublishItems tableParts extLst""".split()
WORKBOOK_ORDER = """fileVersion fileSharing workbookPr workbookProtection bookViews sheets functionGroups
externalReferences definedNames calcPr oleSize customWorkbookViews pivotCaches smartTagPr smartTagTypes
webPublishing fileRecoveryPr webPublishObjects extLst""".split()
STYLES_ORDER = """numFmts fonts fills borders cellStyleXfs cellXfs cellStyles dxfs tableStyles colors
extLst""".split()
TABLE_ORDER = "autoFilter sortState tableColumns tableStyleInfo extLst".split()
CELL_TYPES = {"b", "d", "e", "inlineStr", "n", "s", "str"}
BAD_SHEET_CHARS = set("[]:*?/\\")
# Parts that may legitimately have no <?xml?> declaration (VML is not strict XML in the wild).
CT_NS = "{%s}" % CT


def local(tag):
    return tag.rsplit("}", 1)[-1] if "}" in tag else tag


def col_to_n(letters):
    n = 0
    for ch in letters:
        n = n * 26 + ord(ch) - 64
    return n


def split_ref(ref):
    m = re.fullmatch(r"([A-Z]{1,3})([0-9]+)", ref or "")
    return (col_to_n(m.group(1)), int(m.group(2))) if m else None


def check_order(root, order, what, problems):
    last = -1
    seen = set()
    for ch in root:
        name = local(ch.tag)
        if name not in order:
            problems.append(f"{what}: unexpected element <{name}>")
            continue
        i = order.index(name)
        if i < last:
            problems.append(f"{what}: <{name}> is out of schema order")
        if i == last and name not in ("conditionalFormatting", "extLst") and name in seen:
            pass
        last = max(last, i)
        seen.add(name)


def child_count(parent, name):
    el = parent.find(f"{{{M}}}{name}")
    return len(el) if el is not None else 0


def resolve(base_part, target):
    if target.startswith("/"):
        return target.lstrip("/")
    return posixpath.normpath(posixpath.join(posixpath.dirname(base_part), target))


def rels_of(z, names, part, problems):
    """Returns {rId: (type, resolved target)} for `part`'s relationships."""
    d, b = posixpath.split(part)
    rp = posixpath.join(d, "_rels", b + ".rels") if part else "_rels/.rels"
    if rp not in names:
        return {}
    out = {}
    try:
        root = ET.fromstring(z.read(rp))
    except ET.ParseError as e:
        problems.append(f"{rp}: not well-formed: {e}")
        return {}
    for rel in root:
        rid = rel.get("Id")
        if rid in out:
            problems.append(f"{rp}: duplicate relationship id {rid}")
        if rel.get("TargetMode") == "External":
            out[rid] = (rel.get("Type"), None)
            continue
        tgt = resolve(part or "x", rel.get("Target", "")) if part else rel.get("Target", "").lstrip("/")
        if tgt not in names:
            problems.append(f"{rp}: {rid} targets missing part {tgt}")
        out[rid] = (rel.get("Type"), tgt)
    return out


def worksheets(z):
    """(sheet name, root element) of every worksheet of an open package, in tab order."""
    nameset = set(z.namelist())
    wb_part = next(t for (ty, t) in rels_of(z, nameset, "", []).values() if ty and ty.endswith("/officeDocument"))
    rels = rels_of(z, nameset, wb_part, [])
    for sh in ET.fromstring(z.read(wb_part)).iter(f"{{{M}}}sheet"):
        tgt = rels.get(sh.get(f"{{{R}}}id"), (None, None))[1]
        if tgt in nameset:
            yield sh.get("name"), ET.fromstring(z.read(tgt))


def check_extensions(ws, part, problems):
    """Worksheet extensions: children in schema order, areas present, and the two halves of an
    extended data bar name each other."""
    links = {e.text for e in ws.iter(f"{{{X14}}}id")}
    halves = set()
    for cf in ws.iter(f"{{{X14}}}conditionalFormatting"):
        kids = [local(k.tag) for k in cf]
        if kids[-1:] != ["sqref"] or not (cf[-1].text or "").strip() or set(kids[:-1]) != {"cfRule"}:
            problems.append(f"{part}: x14:conditionalFormatting holds {kids}")
        halves |= {r.get("id") for r in cf if local(r.tag) == "cfRule" and r.get("priority") is None}
    if links != halves:
        problems.append(f"{part}: x14:id links {sorted(links)} != extended data bars {sorted(map(str, halves))}")
    for dvs in ws.iter(f"{{{X14}}}dataValidations"):
        if dvs.get("count") and int(dvs.get("count")) != len(dvs):
            problems.append(f"{part}: x14:dataValidations count mismatch")
        for dv in dvs:
            kids = [local(k.tag) for k in dv]
            if kids not in (["sqref"], ["formula1", "sqref"], ["formula1", "formula2", "sqref"]):
                problems.append(f"{part}: x14:dataValidation holds {kids}")


def check(path):
    problems = []
    try:
        z = zipfile.ZipFile(path)
    except zipfile.BadZipFile as e:
        return [f"not a zip: {e}"]
    infos = z.infolist()
    names = [i.filename for i in infos]
    if len(set(names)) != len(names):
        problems.append("duplicate zip entry names")
    lower = [n.lower() for n in names]
    if len(set(lower)) != len(lower):
        problems.append("zip entry names differ only by case")
    for n in names:
        if n.startswith("/") or "\\" in n or n.endswith("/"):
            problems.append(f"bad zip entry name {n!r}")
    bad = z.testzip()
    if bad:
        problems.append(f"CRC error in {bad}")
    nameset = set(names)
    names_all = names

    # --- every XML part parses
    trees = {}
    for n in names:
        if n.endswith((".xml", ".rels", ".vml")):
            data = z.read(n)
            try:
                trees[n] = ET.fromstring(data)
            except ET.ParseError as e:
                problems.append(f"{n}: not well-formed: {e}")
                continue

    # --- content types
    if "[Content_Types].xml" not in trees:
        problems.append("[Content_Types].xml missing or unreadable")
        return problems
    defaults, overrides = {}, {}
    for e in trees["[Content_Types].xml"]:
        if e.tag == CT_NS + "Default":
            ext = e.get("Extension", "").lower()
            if ext in defaults:
                problems.append(f"[Content_Types].xml: duplicate Default {ext}")
            defaults[ext] = e.get("ContentType")
        elif e.tag == CT_NS + "Override":
            pn = e.get("PartName", "")
            if pn in overrides:
                problems.append(f"[Content_Types].xml: duplicate Override {pn}")
            overrides[pn] = e.get("ContentType")
            if pn.lstrip("/") not in nameset:
                problems.append(f"[Content_Types].xml: Override for missing part {pn}")
    for n in names:
        if n == "[Content_Types].xml":
            continue
        ext = n.rsplit(".", 1)[-1].lower() if "." in n else ""
        if "/" + n not in overrides and ext not in defaults:
            problems.append(f"{n}: no content type")

    # --- package relationships
    root_rels = rels_of(z, nameset, "", problems)
    wb_part = next((t for (ty, t) in root_rels.values() if ty and ty.endswith("/officeDocument")), None)
    if not wb_part:
        problems.append("no officeDocument relationship")
        return problems
    if overrides.get("/" + wb_part, "").endswith("sheet.main+xml") is False:
        problems.append(f"{wb_part}: workbook content type is {overrides.get('/' + wb_part)}")
    wb = trees.get(wb_part)
    if wb is None:
        return problems
    check_order(wb, WORKBOOK_ORDER, wb_part, problems)
    wb_rels = rels_of(z, nameset, wb_part, problems)
    for part in names:
        if part.endswith(".rels") and part not in ("_rels/.rels",):
            d, b = posixpath.split(part)
            owner = posixpath.join(posixpath.dirname(d), b[: -len(".rels")])
            if owner not in nameset:
                problems.append(f"{part}: relationships for missing part {owner}")

    # --- sheets
    sheets = []
    seen_names, seen_ids, seen_rids = set(), set(), set()
    for sh in wb.iter(f"{{{M}}}sheet"):
        nm = sh.get("name", "")
        sid = sh.get("sheetId")
        rid = sh.get(f"{{{R}}}id")
        if not nm or len(nm) > 31 or any(c in BAD_SHEET_CHARS for c in nm) or nm[0] == "'" or nm[-1] == "'":
            problems.append(f"invalid sheet name {nm!r}")
        if nm.lower() in seen_names:
            problems.append(f"duplicate sheet name {nm!r}")
        if sid in seen_ids:
            problems.append(f"duplicate sheetId {sid}")
        if rid in seen_rids:
            problems.append(f"duplicate sheet r:id {rid}")
        seen_names.add(nm.lower())
        seen_ids.add(sid)
        seen_rids.add(rid)
        tgt = wb_rels.get(rid, (None, None))[1]
        if tgt is None:
            problems.append(f"sheet {nm!r}: r:id {rid} has no relationship")
        sheets.append((nm, tgt))
    nsheets = len(sheets)
    seen_dn = set()
    for dn in wb.iter(f"{{{M}}}definedName"):
        key = (dn.get("name", "").lower(), dn.get("localSheetId"))
        if key in seen_dn:
            problems.append(f"duplicate definedName {dn.get('name')!r} (localSheetId={key[1]})")
        seen_dn.add(key)
        ls = dn.get("localSheetId")
        if ls is not None and not (ls.isdigit() and int(ls) < nsheets):
            problems.append(f"definedName {dn.get('name')!r}: localSheetId {ls} out of range")
        if not (dn.text or "").strip():
            problems.append(f"definedName {dn.get('name')!r} is empty")

    # --- styles
    xf_count = 0
    styles_part = next((t for (ty, t) in wb_rels.values() if ty and ty.endswith("/styles")), None)
    if styles_part and styles_part in trees:
        st = trees[styles_part]
        check_order(st, STYLES_ORDER, styles_part, problems)
        for ch in st:
            cnt = ch.get("count")
            if cnt is not None and int(cnt) != len(ch):
                problems.append(f"{styles_part}: <{local(ch.tag)}> count={cnt} but has {len(ch)} children")
        cx = st.find(f"{{{M}}}cellXfs")
        xf_count = len(cx) if cx is not None else 0
        fonts = child_count(st, "fonts")
        fills = child_count(st, "fills")
        borders = child_count(st, "borders")
        if cx is not None:
            for i, xf in enumerate(cx):
                for attr, lim in (("fontId", fonts), ("fillId", fills), ("borderId", borders)):
                    v = xf.get(attr)
                    if v is not None and int(v) >= lim:
                        problems.append(f"cellXfs[{i}] {attr}={v} out of range (< {lim})")
    # --- shared strings
    sst_part = next((t for (ty, t) in wb_rels.values() if ty and ty.endswith("/sharedStrings")), None)
    sst_n = None
    if sst_part and sst_part in trees:
        sst = trees[sst_part]
        sst_n = len(sst)
        uc = sst.get("uniqueCount")
        if uc is not None and int(uc) != sst_n:
            problems.append(f"{sst_part}: uniqueCount={uc} but {sst_n} <si>")

    # --- worksheets
    table_ids, table_names = {}, {}
    for nm, part in sheets:
        if not part or part not in trees:
            continue
        ws = trees[part]
        if local(ws.tag) != "worksheet":
            problems.append(f"{part}: root is <{local(ws.tag)}>")
            continue
        check_order(ws, WORKSHEET_ORDER, f"{part} ({nm})", problems)
        singles = [local(c.tag) for c in ws if local(c.tag) not in ("conditionalFormatting",)]
        for tag in set(singles):
            if singles.count(tag) > 1:
                problems.append(f"{part}: <{tag}> appears {singles.count(tag)} times")
        check_extensions(ws, part, problems)
        srels = rels_of(z, nameset, part, problems)
        for el in ws.iter():
            rid = el.get(f"{{{R}}}id")
            if rid is not None and rid not in srels:
                problems.append(f"{part}: <{local(el.tag)}> r:id={rid} not in relationships")
        sd = ws.find(f"{{{M}}}sheetData")
        last_row = 0
        merged = []
        for row in sd if sd is not None else []:
            r = int(row.get("r", last_row + 1))
            if r <= last_row:
                problems.append(f"{part}: row {r} not ascending (after {last_row})")
            last_row = r
            if r > 1048576:
                problems.append(f"{part}: row {r} past the limit")
            last_col = 0
            for c in row:
                ref = c.get("r")
                sp = split_ref(ref)
                if not sp:
                    problems.append(f"{part}: bad cell ref {ref!r}")
                    continue
                if sp[1] != r:
                    problems.append(f"{part}: cell {ref} inside row {r}")
                if sp[0] <= last_col:
                    problems.append(f"{part}: cell {ref} not in column order")
                if sp[0] > 16384:
                    problems.append(f"{part}: cell {ref} past column XFD")
                last_col = sp[0]
                t = c.get("t", "n")
                if t not in CELL_TYPES:
                    problems.append(f"{part}: {ref} has t={t!r}")
                s = c.get("s")
                if s is not None and styles_part and int(s) >= max(xf_count, 1):
                    problems.append(f"{part}: {ref} style s={s} >= cellXfs {xf_count}")
                kids = [local(k.tag) for k in c]
                order = {"f": 0, "v": 1, "is": 2, "extLst": 3}
                if [order.get(k, 9) for k in kids] != sorted(order.get(k, 9) for k in kids):
                    problems.append(f"{part}: {ref} children out of order {kids}")
                v = c.find(f"{{{M}}}v")
                if t == "s":
                    if v is None or not (v.text or "").strip().isdigit():
                        problems.append(f"{part}: {ref} t=s without index")
                    elif sst_n is not None and int(v.text) >= sst_n:
                        problems.append(f"{part}: {ref} shared string {v.text} >= {sst_n}")
                elif t == "b" and v is not None and (v.text or "") not in ("0", "1"):
                    problems.append(f"{part}: {ref} bad bool {v.text!r}")
                elif t == "n" and v is not None:
                    try:
                        float(v.text)
                    except (TypeError, ValueError):
                        problems.append(f"{part}: {ref} bad number {v.text!r}")
                elif t == "e" and v is not None and (v.text or "") not in (
                    "#NULL!", "#DIV/0!", "#VALUE!", "#REF!", "#NAME?", "#NUM!", "#N/A",
                    "#GETTING_DATA", "#SPILL!", "#CALC!", "#FIELD!", "#BLOCKED!", "#UNKNOWN!", "#CONNECT!",
                ):
                    problems.append(f"{part}: {ref} bad error {v.text!r}")
                if c.get("cm") is not None and not any(n.endswith("metadata.xml") for n in names_all):
                    problems.append(f"{part}: {ref} has cm={c.get('cm')} but the package has no metadata part")
                f = c.find(f"{{{M}}}f")
                if f is not None and f.get("t") in ("shared",) and f.get("si") is None:
                    problems.append(f"{part}: {ref} shared formula without si")
        for mc in ws.iter(f"{{{M}}}mergeCell"):
            merged.append(mc.get("ref"))
        if len(set(merged)) != len(merged):
            problems.append(f"{part}: duplicate mergeCell")
        mc = ws.find(f"{{{M}}}mergeCells")
        if mc is not None and mc.get("count") and int(mc.get("count")) != len(mc):
            problems.append(f"{part}: mergeCells count mismatch")
        tp = ws.find(f"{{{M}}}tableParts")
        if tp is not None:
            if tp.get("count") and int(tp.get("count")) != len(tp):
                problems.append(f"{part}: tableParts count={tp.get('count')} but {len(tp)}")
            for t in tp:
                rid = t.get(f"{{{R}}}id")
                tpart = srels.get(rid, (None, None))[1]
                if not tpart or tpart not in trees:
                    problems.append(f"{part}: table r:id {rid} unresolved")
                    continue
                check_table(trees[tpart], tpart, ws, nm, table_ids, table_names, problems, overrides)
        cols = ws.find(f"{{{M}}}cols")
        prev_max = 0
        for c in cols if cols is not None else []:
            lo, hi = int(c.get("min", 0)), int(c.get("max", 0))
            if lo > hi or lo <= prev_max or hi > 16384:
                problems.append(f"{part}: <col min={lo} max={hi}> overlaps / out of order")
            prev_max = max(prev_max, hi)
        dim = ws.find(f"{{{M}}}dimension")
        if dim is not None and sd is not None and len(sd):
            ref = dim.get("ref", "")
            last_cell = None
            for row in sd:
                for c in row:
                    last_cell = c.get("r")
            if ref and ":" in ref:
                _, br = ref.split(":")
                a, b = split_ref(br), split_ref(last_cell or "")
                if a and b and (a[1] < b[1]):
                    problems.append(f"{part}: dimension {ref} ends above the last row ({last_cell})")
    return problems


def check_table(t, part, ws, sheet, ids, names, problems, overrides):
    if local(t.tag) != "table":
        problems.append(f"{part}: root is <{local(t.tag)}>")
        return
    if overrides.get("/" + part) != "application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml":
        problems.append(f"{part}: content type is {overrides.get('/' + part)}")
    check_order(t, TABLE_ORDER, part, problems)
    tid, name, dn = t.get("id"), t.get("name", ""), t.get("displayName", "")
    if tid in ids:
        problems.append(f"{part}: table id {tid} also used by {ids[tid]}")
    ids[tid] = part
    for n in (name, dn):
        if n.lower() in names:
            problems.append(f"{part}: table name {n!r} also used by {names[n.lower()]}")
    names[name.lower()] = part
    names[dn.lower()] = part
    if name != dn:
        problems.append(f"{part}: name {name!r} != displayName {dn!r}")
    if not re.fullmatch(r"[A-Za-z_\\][A-Za-z0-9_.]*", dn):
        problems.append(f"{part}: displayName {dn!r} is not a valid defined-name token")
    ref = t.get("ref", "")
    m = re.fullmatch(r"([A-Z]+)([0-9]+):([A-Z]+)([0-9]+)", ref)
    if not m:
        problems.append(f"{part}: bad ref {ref!r}")
        return
    c0, r0, c1, r1 = col_to_n(m.group(1)), int(m.group(2)), col_to_n(m.group(3)), int(m.group(4))
    tcs = t.find(f"{{{M}}}tableColumns")
    cols = list(tcs) if tcs is not None else []
    if len(cols) != c1 - c0 + 1:
        problems.append(f"{part}: ref {ref} is {c1 - c0 + 1} wide but has {len(cols)} tableColumns")
    if tcs is not None and tcs.get("count") and int(tcs.get("count")) != len(cols):
        problems.append(f"{part}: tableColumns count mismatch")
    cn = [c.get("name") for c in cols]
    if len({(n or "").lower() for n in cn}) != len(cn):
        problems.append(f"{part}: duplicate column names {cn}")
    cids = [c.get("id") for c in cols]
    if len(set(cids)) != len(cids):
        problems.append(f"{part}: duplicate tableColumn ids")
    # Header cells must hold the column names as text.
    if int(t.get("headerRowCount", "1")) >= 1:
        sd = ws.find(f"{{{M}}}sheetData")
        header = {}
        for row in sd:
            if int(row.get("r")) == r0:
                for c in row:
                    sp = split_ref(c.get("r"))
                    header[sp[0]] = c
        for i, name in enumerate(cn):
            c = header.get(c0 + i)
            if c is None:
                problems.append(f"{part}: header cell for column {name!r} missing")
            elif c.get("t") not in ("s", "str", "inlineStr"):
                problems.append(f"{part}: header cell {c.get('r')} is not text (t={c.get('t')})")
    af = t.find(f"{{{M}}}autoFilter")
    if af is not None and af.get("ref"):
        am = re.fullmatch(r"([A-Z]+)([0-9]+):([A-Z]+)([0-9]+)", af.get("ref"))
        if not am or (col_to_n(am.group(1)), int(am.group(2)), col_to_n(am.group(3))) != (c0, r0, c1) or int(am.group(4)) > r1:
            problems.append(f"{part}: autoFilter ref {af.get('ref')} not inside table {ref}")


if __name__ == "__main__":
    import sys
    rc = 0
    for p in sys.argv[1:]:
        pr = check(p)
        print(p, "OK" if not pr else f"{len(pr)} problem(s)")
        for x in pr:
            print("  -", x)
        rc |= bool(pr)
    sys.exit(rc)
