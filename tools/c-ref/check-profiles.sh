#!/usr/bin/env bash
# F3.6 & F3.7: Build and verify Cargo feature profiles (`bare`, `cli-ref`, `full`, `minimal`)
# against matching C SQLite reference builds (`PRAGMA compile_options` + smoke SQL parity).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

# Locate C reference binaries (prefer local worktree target, fall back to primary checkout).
REF_DIR="$ROOT/target/sqlite-ref"
if [[ ! -x "$REF_DIR/sqlite3_ext" && -x "/home/hakan/github/sqliters/target/sqlite-ref/sqlite3_ext" ]]; then
  REF_DIR="/home/hakan/github/sqliters/target/sqlite-ref"
fi
AMALG="$ROOT/sqlite/bld/sqlite3.c"
if [[ ! -f "$AMALG" && -f "/home/hakan/github/sqliters/sqlite/bld/sqlite3.c" ]]; then
  AMALG="/home/hakan/github/sqliters/sqlite/bld/sqlite3.c"
fi

TMPDIR_WORK="$(mktemp -d /tmp/sqliters-profiles-XXXXXX)"
trap 'rm -rf "$TMPDIR_WORK"' EXIT

# Small C probe compiled against sqlite3.c with arbitrary -DSQLITE_* flags.
cat > "$TMPDIR_WORK/c_probe.c" <<'EOF'
#include <stdio.h>
#include <string.h>
#include "sqlite3.h"

static int print_cb(void *unused, int nCol, char **azVal, char **azCol) {
  (void)unused; (void)azCol;
  for (int i = 0; i < nCol; i++) {
    if (i > 0) putchar('|');
    fputs(azVal[i] ? azVal[i] : "", stdout);
  }
  putchar('\n');
  return 0;
}

int main(int argc, char **argv) {
  sqlite3 *db = NULL;
  if (sqlite3_open(":memory:", &db) != SQLITE_OK) {
    fprintf(stderr, "open failed\n");
    return 1;
  }
  if (argc <= 1 || strcmp(argv[1], "--compile-options") == 0) {
    const char *opt;
    for (int i = 0; (opt = sqlite3_compileoption_get(i)) != NULL; i++) {
      puts(opt);
    }
    sqlite3_close(db);
    return 0;
  }
  for (int i = 1; i < argc; i++) {
    char *err = NULL;
    int rc = sqlite3_exec(db, argv[i], print_cb, NULL, &err);
    if (rc != SQLITE_OK) {
      printf("ERR:%s\n", err ? err : sqlite3_errmsg(db));
      sqlite3_free(err);
    }
  }
  sqlite3_close(db);
  return 0;
}
EOF

echo "=== [1/4] Profile: bare (sqliters-cli --no-default-features vs C sqlite3) ==="
nice -n 19 cargo build -j 4 -p sqliters-cli --no-default-features --bin sqliters >/dev/null
diff -u \
  <("$REF_DIR/sqlite3" :memory: "PRAGMA compile_options;") \
  <(./target/debug/sqliters :memory: "PRAGMA compile_options;")
diff -u \
  <("$REF_DIR/sqlite3" -list :memory: "SELECT 1+2, json('[1,2]'), typeof(1.5);") \
  <(./target/debug/sqliters -list :memory: "SELECT 1+2, json('[1,2]'), typeof(1.5);")
echo "PASS bare: compile_options 0 diff + smoke SQL equal"

echo "=== [2/4] Profile: cli-ref (default sqliters-cli vs C sqlite3_ext) ==="
nice -n 19 cargo build -j 4 -p sqliters-cli --bin sqliters >/dev/null
diff -u \
  <("$REF_DIR/sqlite3_ext" :memory: "PRAGMA compile_options;") \
  <(./target/debug/sqliters :memory: "PRAGMA compile_options;")
diff -u \
  <("$REF_DIR/sqlite3_ext" -list :memory: "SELECT ceil(1.2), abs(-5); CREATE VIRTUAL TABLE f USING fts5(x); INSERT INTO f VALUES('hello'); SELECT * FROM f WHERE f MATCH 'hello';") \
  <(./target/debug/sqliters -list :memory: "SELECT ceil(1.2), abs(-5); CREATE VIRTUAL TABLE f USING fts5(x); INSERT INTO f VALUES('hello'); SELECT * FROM f WHERE f MATCH 'hello';")
echo "PASS cli-ref: compile_options 0 diff + smoke SQL equal"

echo "=== [3/4] Profile: full (all portable ENABLE_* vs C gcc -DSQLITE_ENABLE_*) ==="
FULL_RUST_FEATS="dbpage-vtab,fts5,rtree,geopoly,carray,dbstat-vtab,math-functions,fts3,fts4,fts3-parenthesis,fts3-tokenizer,preupdate-hook,session,bytecode-vtab,sandbox-function,unknown-sql-function,ordered-set-aggregates,hidden-columns,offset-sql-func,update-delete-limit,normalize,cursor-hints,null-trim,qpsg,costmult,column-used-mask,column-metadata,stat4,stmt-scanstatus,sorter-references,explain-comments,snapshot,unlock-notify,memory-management,8-3-names,oversize-cell-check,uri-00-error,atomic-write,batch-atomic-write,treetrace,wheretrace,iotrace,api-armor,setlk-timeout,percentile,expensive-assert,internal-functions,module-comments,multithreaded-checks,orderedsetfunc"
nice -n 19 cargo build -j 4 -p sqliters-core --features "$FULL_RUST_FEATS" --bin profile_probe >/dev/null
gcc -O1 -I"$(dirname "$AMALG")" \
  -DSQLITE_ENABLE_DBPAGE_VTAB \
  -DSQLITE_ENABLE_FTS5 \
  -DSQLITE_ENABLE_RTREE \
  -DSQLITE_ENABLE_GEOPOLY \
  -DSQLITE_ENABLE_CARRAY \
  -DSQLITE_ENABLE_DBSTAT_VTAB \
  -DSQLITE_ENABLE_MATH_FUNCTIONS \
  -DSQLITE_ENABLE_FTS3 \
  -DSQLITE_ENABLE_FTS4 \
  -DSQLITE_ENABLE_FTS3_PARENTHESIS \
  -DSQLITE_ENABLE_FTS3_TOKENIZER \
  -DSQLITE_ENABLE_PREUPDATE_HOOK \
  -DSQLITE_ENABLE_SESSION \
  -DSQLITE_ENABLE_BYTECODE_VTAB \
  -DSQLITE_ENABLE_SANDBOX_FUNCTION \
  -DSQLITE_ENABLE_UNKNOWN_SQL_FUNCTION \
  -DSQLITE_ENABLE_ORDERED_SET_AGGREGATES \
  -DSQLITE_ENABLE_HIDDEN_COLUMNS \
  -DSQLITE_ENABLE_OFFSET_SQL_FUNC \
  -DSQLITE_ENABLE_UPDATE_DELETE_LIMIT \
  -DSQLITE_ENABLE_NORMALIZE \
  -DSQLITE_ENABLE_CURSOR_HINTS \
  -DSQLITE_ENABLE_NULL_TRIM \
  -DSQLITE_ENABLE_QPSG \
  -DSQLITE_ENABLE_COSTMULT \
  -DSQLITE_ENABLE_COLUMN_USED_MASK \
  -DSQLITE_ENABLE_COLUMN_METADATA \
  -DSQLITE_ENABLE_STAT4 \
  -DSQLITE_ENABLE_STMT_SCANSTATUS \
  -DSQLITE_ENABLE_SORTER_REFERENCES \
  -DSQLITE_ENABLE_EXPLAIN_COMMENTS \
  -DSQLITE_ENABLE_SNAPSHOT \
  -DSQLITE_ENABLE_UNLOCK_NOTIFY \
  -DSQLITE_ENABLE_MEMORY_MANAGEMENT \
  -DSQLITE_ENABLE_8_3_NAMES=1 \
  -DSQLITE_ENABLE_OVERSIZE_CELL_CHECK \
  -DSQLITE_ENABLE_URI_00_ERROR \
  -DSQLITE_ENABLE_ATOMIC_WRITE \
  -DSQLITE_ENABLE_BATCH_ATOMIC_WRITE \
  -DSQLITE_ENABLE_TREETRACE \
  -DSQLITE_ENABLE_WHERETRACE \
  -DSQLITE_ENABLE_IOTRACE \
  -DSQLITE_ENABLE_SETLK_TIMEOUT=1 \
  -DSQLITE_ENABLE_PERCENTILE \
  -DSQLITE_ENABLE_EXPENSIVE_ASSERT \
  -DSQLITE_ENABLE_INTERNAL_FUNCTIONS \
  -DSQLITE_ENABLE_MODULE_COMMENTS \
  -DSQLITE_ENABLE_MULTITHREADED_CHECKS \
  -DSQLITE_ENABLE_ORDEREDSETFUNC \
  -DSQLITE_ENABLE_API_ARMOR \
  "$AMALG" "$TMPDIR_WORK/c_probe.c" -lm -lpthread -ldl -o "$TMPDIR_WORK/c_full"
diff -u \
  <("$TMPDIR_WORK/c_full" --compile-options) \
  <(./target/debug/profile_probe --compile-options)
diff -u \
  <("$TMPDIR_WORK/c_full" "SELECT 1+2, ceil(1.2), json_valid('{}');") \
  <(./target/debug/profile_probe "SELECT 1+2, ceil(1.2), json_valid('{}');")
echo "PASS full: compile_options 0 diff + smoke SQL equal"

echo "=== [4/4] Profile: minimal (--no-default-features OMIT_* vs C gcc -DSQLITE_OMIT_*) ==="
# Amalgamation-compatible OMIT subset compared 1-to-1 against C sqlite3.c
# (C's amalgamation allows OMIT flags that do not require regenerating parse.c):
MIN_RUST_FEATS="virtual-table,window-func,wal,authorization,subquery,autovacuum,trigger,view,deprecated,floating-point,generated-columns,load-extension,foreign-key,cte,pager-pragmas,diskio,cast,altertable,upsert,decltype,compileoption-diags,blob-literal,complete,check,automatic-index,analyze,vacuum,get-table,compound-select,attach,or-optimization,memorydb,like-optimization,hex-integer,xfer-opt,tempdb,reindex,randomness,pragma,truncate-optimization,tcl-variable,schema-version-pragmas,schema-pragmas,quickbalance,flag-pragmas,between-optimization,autoreset,introspection-pragmas,case-sensitive-like-pragma"
nice -n 19 cargo build -j 4 -p sqliters-core --no-default-features --features "$MIN_RUST_FEATS" --bin profile_probe >/dev/null
gcc -O1 -I"$(dirname "$AMALG")" \
  -DSQLITE_OMIT_AUTOINCREMENT \
  -DSQLITE_OMIT_DATETIME_FUNCS \
  -DSQLITE_OMIT_DESERIALIZE \
  -DSQLITE_OMIT_EXPLAIN \
  -DSQLITE_OMIT_INCRBLOB \
  -DSQLITE_OMIT_INTEGRITY_CHECK \
  -DSQLITE_OMIT_JSON \
  -DSQLITE_OMIT_LOCALTIME \
  -DSQLITE_OMIT_PROGRESS_CALLBACK \
  -DSQLITE_OMIT_SHARED_CACHE \
  -DSQLITE_OMIT_TRACE \
  -DSQLITE_OMIT_UTF16 \
  "$AMALG" "$TMPDIR_WORK/c_probe.c" -lm -lpthread -ldl -o "$TMPDIR_WORK/c_min"
diff -u \
  <("$TMPDIR_WORK/c_min" --compile-options) \
  <(./target/debug/profile_probe --compile-options)
diff -u \
  <("$TMPDIR_WORK/c_min" "SELECT 1+2;" "SELECT json('{}');" "SELECT date('now');") \
  <(./target/debug/profile_probe "SELECT 1+2;" "SELECT json('{}');" "SELECT date('now');")
# Also verify ultra-minimal Rust build (--no-default-features + pragma,compileoption-diags,memorydb)
nice -n 19 cargo build -j 4 -p sqliters-core --no-default-features --features pragma,compileoption-diags,memorydb --bin profile_probe >/dev/null
ULTRA_OUT="$(./target/debug/profile_probe "SELECT 1+2;" "SELECT json('{}');" "SELECT row_number() OVER ();" "WITH c(x) AS (VALUES(1)) SELECT * FROM c;")"
grep -q "ERR:no such function: json" <<< "$ULTRA_OUT"
grep -q 'ERR:near "OVER": syntax error' <<< "$ULTRA_OUT"
grep -q 'ERR:near "WITH": syntax error' <<< "$ULTRA_OUT"
echo "PASS minimal: compile_options 0 diff vs C + ultra-minimal OMIT gates verified"

echo "ALL 4 PROFILES PASSED"
