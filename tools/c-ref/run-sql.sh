#!/usr/bin/env bash
# Run the CLI test scripts sqlite/test/*.sql the way testrunner.tcl does
# ("<cli> --noinit FILE .q", add_sql_jobs) with one CLI and summarise each script.
#
# usage: run-sql.sh <c|rs> <label>
#   c   uses sqlite/bld/sqlite3, the CLI testrunner.tcl uses ("make sqlite3" of the default
#       configure build: math functions, dbstat, recover, percentile ...)
#   rs  uses $SQLITERS_CLI (default: target/debug/sqliters)
#
# Each script runs in its own empty directory under target/c-ref-runs/<label>/work/<name>
# (the scripts create files next to the current directory). Output goes to
# target/c-ref-runs/<label>/<name>.txt; target/c-ref-runs/<label>.tsv holds
# "file<TAB>status<TAB>run<TAB>errors<TAB>last line", where status is "ok" when the CLI's
# summary line reports 0 errors, "fail" when it reports errors, and "abort" when no
# summary line was written (crash, timeout, unknown dot command ...).
set -u
kind=$1 label=$2
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
case $kind in
  c) cli=$ROOT/sqlite/bld/sqlite3 ;;
  rs) cli=${SQLITERS_CLI:-$ROOT/target/debug/sqliters} ;;
  *) echo "kind must be c or rs" >&2; exit 2 ;;
esac
out=$ROOT/target/c-ref-runs/$label
rm -rf "$out"
mkdir -p "$out/work"
tsv=$ROOT/target/c-ref-runs/$label.tsv
printf 'file\tstatus\trun\terrors\tlast\n' > "$tsv"
for f in "$ROOT"/sqlite/test/*.sql; do
  name=$(basename "$f" .sql)
  mkdir -p "$out/work/$name"
  (cd "$out/work/$name" && timeout 300 "$cli" --noinit "$f" .q) > "$out/$name.txt" 2>&1
  summary=$(grep -aE '^[0-9]+ tests? run with [0-9]+ errors?$' "$out/$name.txt" | tail -1)
  last=$(tail -n 1 "$out/$name.txt" | tr -d '\t\r' | cut -c1-120)
  if [ -n "$summary" ]; then
    run=${summary%% *}
    errors=$(echo "$summary" | sed -E 's/.* with ([0-9]+) errors?$/\1/')
    if [ "$errors" = 0 ]; then status=ok; else status=fail; fi
  else
    run=0 errors=0 status=abort
  fi
  printf 'sqlite/test/%s.sql\t%s\t%s\t%s\t%s\n' "$name" "$status" "$run" "$errors" "$last" >> "$tsv"
done
echo "done $(date -Is)" > "$out/DONE"
