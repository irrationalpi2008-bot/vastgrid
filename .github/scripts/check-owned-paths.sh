#!/usr/bin/env bash
# Fails a wp/<id> PR that touches files outside its owned paths (see .github/wp-paths.txt).
set -euo pipefail
branch="${1:?head branch}"; base="${2:?base branch}"
[[ "$branch" == wp/* ]] || { echo "not a wp/* branch, skipping"; exit 0; }
id="${branch#wp/}"
line="$(grep -E "^${id}:" .github/wp-paths.txt || true)"
[ -n "$line" ] || { echo "unknown work package '$id' (see .github/wp-paths.txt)"; exit 1; }
allowed="${line#*:} Cargo.lock"
bad=0
while read -r f; do
  ok=0
  for p in $allowed; do case "$f" in "$p"*) ok=1 ;; esac; done
  if [ "$ok" = 0 ]; then echo "outside ownership of $id: $f"; bad=1; fi
done < <(git diff --name-only "origin/${base}...HEAD")
exit $bad
