#!/bin/bash
# usage: run-one.sh <c|rs> <test file> <output file>
# Runs one Tcl test file with the C testfixture or the Rust tclsuite in the
# environment described in docs/REFERANS_C.md ("Test ortamı").
# Extra environment for the Rust run can be given in RS_ENV ("NAME=value ...").
set -u
kind=$1 test=$2 out=$3
ROOT=/home/hakan/github/sqliters
case $kind in
  c)  bin=$ROOT/target/sqlite-ref/testfixture; extra=""; verbose="" ;;
  rs) bin=${TCLSUITE:-$ROOT/target/debug/tclsuite}; extra=${RS_ENV:-}; verbose=--verbose ;;
  *)  echo "unknown runner $kind" >&2; exit 2 ;;
esac
case $test in /*) ;; *) test=$ROOT/$test ;; esac
case $out in /*) ;; *) out=$PWD/$out ;; esac
mkdir -p "$(dirname "$out")" "$ROOT/target/c-ref-runs/tmp"
tmp=$(mktemp -d "$ROOT/target/c-ref-runs/tmp/run-XXXXXX")
start=$(date +%s)
(ulimit -n 1024; cd "$tmp" && env -i PATH=$ROOT/target/sqlite-ref/cbin:/usr/bin:/bin HOME=$HOME LC_ALL=C TZ=UTC \
   TMPDIR="$tmp" CARGO_MANIFEST_DIR=$ROOT $extra timeout ${TIMEOUT:-1500} "$bin" $verbose "$test" > "$out" 2>&1
 echo "rc=$?" >> "$out")
echo "secs=$(( $(date +%s) - start ))" >> "$out"
rm -rf "$tmp"
