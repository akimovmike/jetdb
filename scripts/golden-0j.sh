#!/usr/bin/env bash
# Golden master of the read path: runs every read-only CLI command over every
# test database and records stdout, stderr and exit status. Write support must
# leave this output unchanged (see docs/write-plan.md, step 0j).
#
#   scripts/golden-0j.sh <jetdb-binary> <out-dir>   capture
#   scripts/golden-0j.sh --diff <dir-a> <dir-b>     compare two captures
#   scripts/golden-0j.sh --check <out-dir>          compare a capture with the
#                                                   committed scripts/golden-0j.sha256
#
# The manifest was captured on upstream commit 56f3317 (read-only code); a
# mismatch in --check means read behavior changed. To see what changed, capture
# a baseline with a binary built from 56f3317 and use --diff.
#
# Output layout: <out-dir>/<db path with / replaced by __>/<command>.txt, each
# file holding one or more "=== args" blocks followed by output and "rc=N".
set -u

if [ "${1:-}" = "--diff" ]; then
  diff -r "${2:?dir-a}" "${3:?dir-b}" && echo "golden-0j: identical"
  exit $?
fi

if [ "${1:-}" = "--check" ]; then
  manifest="$(cd "$(dirname "$0")" && pwd)/golden-0j.sha256"
  cd "${2:?out-dir}" && shasum -a 256 -c --quiet "$manifest" && echo "golden-0j: matches manifest"
  exit $?
fi

BIN=${1:?usage: golden-0j.sh <jetdb-binary> <out-dir>}
OUT=${2:?usage: golden-0j.sh <jetdb-binary> <out-dir>}
cd "$(dirname "$0")/.."
rm -rf "$OUT"
mkdir -p "$OUT"

# Appends one command's stdout, stderr and exit status to a capture file.
run() {
  local file=$1
  shift
  {
    echo "=== $*"
    "$BIN" "$@" 2>&1
    echo "rc=$?"
  } >>"$file"
}

# Runs "<cmd> show"-style subcommands for every name a list command prints.
each() {
  local file=$1 list=$2 db=$3
  shift 3
  "$BIN" $list "$db" 2>/dev/null | while IFS= read -r name; do
    run "$file" "$@" "$db" "$name"
  done
}

find testdata \( -name '*.mdb' -o -name '*.accdb' \) | LC_ALL=C sort | while IFS= read -r db; do
  d="$OUT/$(printf '%s' "$db" | sed 's#/#__#g')"
  mkdir -p "$d"
  run "$d/ver.txt" ver "$db"
  run "$d/tables.txt" tables -s -T "$db"
  run "$d/schema.txt" schema "$db"
  run "$d/ddl.txt" schema --ddl access "$db"
  run "$d/ddl.txt" schema --ddl sqlite "$db"
  each "$d/export.txt" "tables -s" "$db" export
  run "$d/queries.txt" queries list "$db"
  each "$d/queries.txt" "queries list" "$db" queries show
  run "$d/vba.txt" vba list "$db"
  each "$d/vba.txt" "vba list" "$db" vba show
  run "$d/form.txt" form list "$db"
  each "$d/form.txt" "form list" "$db" form controls
  each "$d/form.txt" "form list" "$db" form props
  each "$d/form.txt" "form list" "$db" macro embedded
  run "$d/macro.txt" macro list "$db"
  each "$d/macro.txt" "macro list" "$db" macro show
  each "$d/macro.txt" "tables" "$db" macro data
  each "$d/prop.txt" "tables -s" "$db" prop
done
echo "golden-0j: captured $(find "$OUT" -type f | wc -l | tr -d ' ') files into $OUT"
