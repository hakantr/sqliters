#!/bin/bash
# usage: freeze.sh <label>
# Copies the Rust test binaries of the current build into target/c-ref-runs/bin/<label>/ so that
# a long run is not affected by later builds. tclsuite starts `testfixture` and `sqliters` from
# its own directory for multi-process and shell tests, so all three are copied.
set -eu
ROOT=/home/hakan/github/sqliters
cd $ROOT
cargo build -j 8 -p sqliters-tcltest --bins >/dev/null 2>&1
cargo build -j 8 -p sqliters-cli --bins >/dev/null 2>&1
dir=$ROOT/target/c-ref-runs/bin/$1
mkdir -p "$dir"
cp target/debug/tclsuite target/debug/testfixture target/debug/sqliters \
   target/debug/dbhash target/debug/sqldiff target/debug/sqlite3_analyzer \
   target/debug/sqlite3_rsync target/debug/rbu "$dir"/
echo "$dir"
