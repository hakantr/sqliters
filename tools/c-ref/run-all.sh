#!/bin/bash
# usage: run-all.sh <c|rs> <label> [list file]
# Runs every test file (or those in the list file, one path per line relative
# to the repo root) and writes target/c-ref-runs/<label>/<path with / -> __>.txt.
# Parallelism: JOBS (default 6). Extra Rust environment: RS_ENV.
set -u
kind=$1 label=$2 list=${3:-}
ROOT=/home/hakan/github/sqliters
cd $ROOT
out=$ROOT/target/c-ref-runs/$label
mkdir -p "$out"
if [ -z "$list" ]; then
  list=$out/files.txt
  python3 -I tools/c-ref/report.py list > "$list"
fi
grep -v '^\s*$' "$list" | while read -r f; do
  echo "$f $out/$(echo "$f" | sed 's#/#__#g').txt"
done | nice xargs -P ${JOBS:-6} -L 1 bash tools/c-ref/run-one.sh "$kind"
echo "done $(date -Is)" > "$out/DONE"
