#!/usr/bin/env bash
# Validates every XML part of an .xlsx against the ECMA-376 (transitional) XSDs with xmllint.
#
# Usage: validate_xsd.sh FILE.xlsx SCHEMA_DIR
#   SCHEMA_DIR must contain the ECMA-376 Part 1 transitional schemas (sml.xsd and the files it
#   imports) and the OPC schemas from Part 2 (opc-contentTypes.xsd, opc-relationships.xsd,
#   opc-coreProperties.xsd). The Phase 2 conformance workflow downloads them; they are not
#   committed. Requires xmllint (libxml2-utils) and unzip.
# Exits non-zero on the first invalid part.
set -euo pipefail
file="${1:?usage: validate_xsd.sh FILE.xlsx SCHEMA_DIR}"
schemas="${2:?usage: validate_xsd.sh FILE.xlsx SCHEMA_DIR}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
unzip -q "$file" -d "$work"

schema_for() {
  case "$1" in
    "[Content_Types].xml") echo "opc-contentTypes.xsd" ;;
    *.rels) echo "opc-relationships.xsd" ;;
    docProps/core.xml) echo "opc-coreProperties.xsd" ;;
    docProps/app.xml) echo "shared-documentPropertiesExtended.xsd" ;;
    xl/workbook.xml|xl/worksheets/*.xml|xl/styles.xml|xl/sharedStrings.xml) echo "sml.xsd" ;;
    *) echo "" ;;
  esac
}

status=0
while IFS= read -r -d '' part; do
  rel="${part#"$work"/}"
  xsd="$(schema_for "$rel")"
  if [ -z "$xsd" ]; then
    echo "skip   $rel (no schema mapping)"
    continue
  fi
  if xmllint --noout --schema "$schemas/$xsd" "$part" 2>"$work/err.txt"; then
    echo "valid  $rel"
  else
    echo "INVALID $rel against $xsd:"
    cat "$work/err.txt"
    status=1
    break
  fi
done < <(find "$work" -type f \( -name '*.xml' -o -name '*.rels' \) -print0 | sort -z)
exit $status
