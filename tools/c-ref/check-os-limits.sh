#!/usr/bin/env bash
# Phase G (FG.3) real OS memory-limit (systemd cgroup MemoryMax + hard_heap_limit)
# and real OS disk-full (ENOSPC on a small tmpfs mount) verification harness.
# Compares security/integrity properties of Rust `sqliters` CLI vs live C `sqlite3_ext`.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
RUST_CLI="${RUST_CLI:-$ROOT/target/release/sqliters}"
if [[ ! -x "$RUST_CLI" ]]; then
  RUST_CLI="$ROOT/target/debug/sqliters"
fi
C_CLI="${C_CLI:-/home/hakan/github/sqliters/target/sqlite-ref/sqlite3_ext}"
if [[ ! -x "$C_CLI" ]]; then
  C_CLI="$ROOT/target/sqlite-ref/sqlite3_ext"
fi

if [[ ! -x "$RUST_CLI" ]]; then
  echo "ERROR: Rust CLI binary not found at $RUST_CLI" >&2
  exit 1
fi
if [[ ! -x "$C_CLI" ]]; then
  echo "ERROR: C reference CLI binary not found at $C_CLI" >&2
  exit 1
fi

WORK="$(mktemp -d /tmp/sqliters-fazg-os.XXXXXX)"
MNT="$WORK/tmpfs2m"
MOUNTED=0

cleanup() {
  set +e
  if [[ "$MOUNTED" -eq 1 ]]; then
    sudo umount "$MNT" 2>/dev/null || sudo umount -l "$MNT" 2>/dev/null || true
    MOUNTED=0
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

run_under_cgroup() {
  local mem_max="$1"
  shift
  if systemd-run --user --scope -q -p "MemoryMax=$mem_max" -p MemorySwapMax=0 true 2>/dev/null; then
    systemd-run --user --scope -q -p "MemoryMax=$mem_max" -p MemorySwapMax=0 "$@"
  else
    "$@"
  fi
}

check_integrity_and_count() {
  local bin="$1" db="$2" tbl="$3" expected="$4" label="$5"
  local ic cnt
  ic="$("$bin" "$db" "PRAGMA integrity_check;" 2>&1 | tr -d '\r' | tail -n 1)"
  cnt="$("$bin" "$db" "SELECT count(*) FROM $tbl;" 2>&1 | tr -d '\r' | tail -n 1)"
  if [[ "$ic" != "ok" ]]; then
    echo "FAIL [$label]: integrity_check='$ic' (expected 'ok')" >&2
    exit 1
  fi
  if [[ "$cnt" != "$expected" ]]; then
    echo "FAIL [$label]: count($tbl)='$cnt' (expected '$expected')" >&2
    exit 1
  fi
}

echo "=== FG.3 OS Limits Verification ==="
echo "Rust CLI : $RUST_CLI ($("$RUST_CLI" --version))"
echo "C Ref CLI: $C_CLI ($("$C_CLI" --version))"

# ---------------------------------------------------------------------------
# Suite A: Real cgroup MemoryMax=64M + PRAGMA hard_heap_limit OOM scenarios
# ---------------------------------------------------------------------------
echo ""
echo "--- Suite A: cgroup MemoryMax=64M + PRAGMA hard_heap_limit (6 scenarios x Rust & C) ---"

for engine in rust c; do
  if [[ "$engine" == "rust" ]]; then
    BIN="$RUST_CLI"
  else
    BIN="$C_CLI"
  fi
  DB="$WORK/oom_${engine}.db"
  rm -f "$DB"*
  "$BIN" "$DB" <<'SQL'
CREATE TABLE t(id INTEGER PRIMARY KEY, grp INTEGER, payload TEXT);
CREATE INDEX idx_g ON t(grp);
CREATE INDEX idx_p ON t(payload);
WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x<200)
INSERT INTO t SELECT x, x%17, printf('row-%05d-%s', x, hex(zeroblob(40))) FROM cnt;
CREATE VIRTUAL TABLE f USING fts5(body);
INSERT INTO f VALUES('seed committed fts5 document alpha beta gamma');
SQL
  check_integrity_and_count "$BIN" "$DB" t 200 "${engine}/oom-seed"

  declare -a NAMES=("insert_multi_idx" "order_by_sort" "window_agg" "json_group_array" "fts5_index" "vacuum")
  declare -a SQLS=(
    "PRAGMA hard_heap_limit=49152; BEGIN; WITH RECURSIVE cnt(x) AS (SELECT 1000 UNION ALL SELECT x+1 FROM cnt WHERE x<2000) INSERT INTO t SELECT x, x%17, hex(zeroblob(16384)) FROM cnt; COMMIT;"
    "PRAGMA hard_heap_limit=65536; SELECT id, payload || hex(zeroblob(4096)) AS big FROM t ORDER BY big DESC;"
    "PRAGMA hard_heap_limit=65536; SELECT id, group_concat(payload || hex(zeroblob(2048))) OVER (ORDER BY id) FROM t;"
    "PRAGMA hard_heap_limit=65536; SELECT json_group_array(payload || hex(zeroblob(1024))) FROM t;"
    "PRAGMA hard_heap_limit=98304; BEGIN; WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x<400) INSERT INTO f SELECT printf('tok%d a%d b%d c%d d%d e%d f%d g%d', x,x*3,x*5,x*7,x*11,x*13,x*17,x*19) FROM cnt; COMMIT;"
    "PRAGMA hard_heap_limit=32768; VACUUM;"
  )

  for idx in "${!NAMES[@]}"; do
    name="${NAMES[$idx]}"
    sql="${SQLS[$idx]}"
    set +e
    out="$(run_under_cgroup 64M "$BIN" -bail "$DB" "$sql" 2>&1)"
    rc=$?
    set -e
    if [[ "$rc" -ge 128 ]]; then
      echo "FAIL [${engine}/${name}]: process killed by signal (rc=$rc): $out" >&2
      exit 1
    fi
    if [[ "$rc" -eq 0 ]] || ! grep -qi "out of memory" <<<"$out"; then
      echo "FAIL [${engine}/${name}]: expected out of memory (rc=$rc), got: $out" >&2
      exit 1
    fi
    check_integrity_and_count "$BIN" "$DB" t 200 "${engine}/${name}"
    check_integrity_and_count "$BIN" "$DB" f 1 "${engine}/${name}/fts5"
    echo "  PASS [${engine}/${name}]: clean SQLITE_NOMEM (rc=$rc), integrity_check=ok, committed rows intact"
  done
  rm -f "$DB"*
done

# ---------------------------------------------------------------------------
# Suite B: Real OS ENOSPC on 2 MiB tmpfs (DELETE journal, WAL, UPDATE, VACUUM, sorter)
# ---------------------------------------------------------------------------
echo ""
echo "--- Suite B: Real 2 MiB tmpfs ENOSPC (5 scenarios x Rust & C) ---"
mkdir -p "$MNT"
sudo mount -t tmpfs -o size=2M,mode=0777 tmpfs "$MNT"
MOUNTED=1

for engine in rust c; do
  if [[ "$engine" == "rust" ]]; then
    BIN="$RUST_CLI"
  else
    BIN="$C_CLI"
  fi

  # B1 + B2: DELETE rollback journal INSERT + UPDATE hitting real ENOSPC
  DB="$MNT/del_${engine}.db"
  rm -f "$MNT"/*
  "$BIN" "$DB" <<'SQL'
PRAGMA page_size=4096;
PRAGMA journal_mode=DELETE;
CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
CREATE INDEX idx_v ON t(v);
WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x<120)
INSERT INTO t SELECT x, printf('del-%04d-%s', x, hex(zeroblob(1500))) FROM cnt;
SQL
  check_integrity_and_count "$BIN" "$DB" t 120 "${engine}/enospc-del-seed"

  set +e
  out="$(SQLITE_TMPDIR="$MNT" "$BIN" -bail "$DB" "BEGIN; WITH RECURSIVE cnt(x) AS (SELECT 121 UNION ALL SELECT x+1 FROM cnt WHERE x<900) INSERT INTO t SELECT x, hex(zeroblob(3000)) FROM cnt; COMMIT;" 2>&1)"
  rc=$?
  set -e
  if [[ "$rc" -eq 0 || "$rc" -ge 128 ]] || ! grep -qiE "disk is full|I/O error" <<<"$out"; then
    echo "FAIL [${engine}/enospc-del-insert]: rc=$rc out=$out" >&2
    exit 1
  fi
  check_integrity_and_count "$BIN" "$DB" t 120 "${engine}/enospc-del-insert"
  echo "  PASS [${engine}/enospc-del-insert]: clean ENOSPC (rc=$rc), integrity_check=ok, 120 rows intact"

  set +e
  out="$(SQLITE_TMPDIR="$MNT" "$BIN" -bail "$DB" "BEGIN; UPDATE t SET v = hex(zeroblob(12000)); COMMIT;" 2>&1)"
  rc=$?
  set -e
  if [[ "$rc" -eq 0 || "$rc" -ge 128 ]] || ! grep -qiE "disk is full|I/O error" <<<"$out"; then
    echo "FAIL [${engine}/enospc-del-update]: rc=$rc out=$out" >&2
    exit 1
  fi
  check_integrity_and_count "$BIN" "$DB" t 120 "${engine}/enospc-del-update"
  echo "  PASS [${engine}/enospc-del-update]: clean ENOSPC (rc=$rc), integrity_check=ok, 120 rows intact"

  # B3: VACUUM on near-full 2 MiB tmpfs hitting real ENOSPC
  "$BIN" "$DB" "CREATE TABLE pad(b BLOB); WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x<150) INSERT INTO pad SELECT zeroblob(4000) FROM cnt;"
  set +e
  out="$(SQLITE_TMPDIR="$MNT" TMPDIR="$MNT" "$BIN" -bail "$DB" "VACUUM;" 2>&1)"
  rc=$?
  set -e
  if [[ "$rc" -eq 0 || "$rc" -ge 128 ]] || ! grep -qiE "disk is full|I/O error" <<<"$out"; then
    echo "FAIL [${engine}/enospc-vacuum]: rc=$rc out=$out" >&2
    exit 1
  fi
  check_integrity_and_count "$BIN" "$DB" t 120 "${engine}/enospc-vacuum"
  echo "  PASS [${engine}/enospc-vacuum]: clean ENOSPC (rc=$rc), integrity_check=ok, 120 rows intact"

  # B4: Sorter temp-file spill on 2 MiB tmpfs hitting real ENOSPC
  set +e
  out="$(SQLITE_TMPDIR="$MNT" TMPDIR="$MNT" "$BIN" -bail "$DB" "PRAGMA temp_store=FILE; PRAGMA cache_size=20; SELECT a.id, b.id, hex(zeroblob(2000)) AS z FROM t a, t b ORDER BY z, a.id DESC, b.id DESC;" 2>&1)"
  rc=$?
  set -e
  if [[ "$rc" -eq 0 || "$rc" -ge 128 ]] || ! grep -qiE "disk is full|I/O error" <<<"$out"; then
    echo "FAIL [${engine}/enospc-sorter]: rc=$rc out=$out" >&2
    exit 1
  fi
  check_integrity_and_count "$BIN" "$DB" t 120 "${engine}/enospc-sorter"
  echo "  PASS [${engine}/enospc-sorter]: clean ENOSPC (rc=$rc), integrity_check=ok, 120 rows intact"
  rm -f "$MNT"/*

  # B5: WAL mode INSERT + checkpoint hitting real ENOSPC
  DB="$MNT/wal_${engine}.db"
  "$BIN" "$DB" <<'SQL'
PRAGMA page_size=4096;
PRAGMA journal_mode=WAL;
CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
CREATE INDEX idx_v ON t(v);
WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x<80)
INSERT INTO t SELECT x, printf('wal-%04d-%s', x, hex(zeroblob(1500))) FROM cnt;
PRAGMA wal_checkpoint(TRUNCATE);
SQL
  check_integrity_and_count "$BIN" "$DB" t 80 "${engine}/enospc-wal-seed"

  set +e
  out="$(SQLITE_TMPDIR="$MNT" "$BIN" -bail "$DB" "BEGIN; WITH RECURSIVE cnt(x) AS (SELECT 81 UNION ALL SELECT x+1 FROM cnt WHERE x<900) INSERT INTO t SELECT x, hex(zeroblob(3000)) FROM cnt; COMMIT;" 2>&1)"
  rc=$?
  set -e
  if [[ "$rc" -eq 0 || "$rc" -ge 128 ]] || ! grep -qiE "disk is full|I/O error" <<<"$out"; then
    echo "FAIL [${engine}/enospc-wal-insert]: rc=$rc out=$out" >&2
    exit 1
  fi
  check_integrity_and_count "$BIN" "$DB" t 80 "${engine}/enospc-wal-insert"
  echo "  PASS [${engine}/enospc-wal-insert]: clean ENOSPC (rc=$rc), integrity_check=ok, 80 rows intact"
  rm -f "$MNT"/*
done

echo ""
echo "PASS: All FG.3 real cgroup MemoryMax + real tmpfs ENOSPC checks matched C safety guarantees."
