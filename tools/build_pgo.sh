#!/usr/bin/env bash
# Reproducible two-stage LLVM PGO + target-cpu build pipeline for sqliters (F7.3).
#
# Usage:
#   bash tools/build_pgo.sh [--target-cpu native] [--out-dir target/pgo-use] [--jobs 8]
#
# Stages:
#   1. Build instrumented binaries in target/pgo-gen with -Cprofile-generate.
#   2. Train on representative speedbench, speedtest1 (--size 20), and CLI SQL scripts.
#   3. Merge .profraw via llvm-profdata and build final binaries in --out-dir with
#      -Cprofile-use and -Ctarget-cpu=<cpu>.
#   4. Clean up all temporary .profraw, .profdata, training DBs, and target/pgo-gen.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_CPU="native"
OUT_DIR="${REPO_ROOT}/target/pgo-use"
JOBS=8

while [[ $# -gt 0 ]]; do
  case "$1" in
    --target-cpu)
      TARGET_CPU="$2"
      shift 2
      ;;
    --out-dir)
      OUT_DIR="$2"
      shift 2
      ;;
    --jobs|-j)
      JOBS="$2"
      shift 2
      ;;
    -h|--help)
      sed -n '2,15p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

HOST_TRIPLE="$(rustc -vV | awk '/^host:/ { print $2 }')"
SYSROOT="$(rustc --print sysroot)"
LLVM_PROFDATA="${LLVM_PROFDATA:-${SYSROOT}/lib/rustlib/${HOST_TRIPLE}/bin/llvm-profdata}"
if [[ ! -x "${LLVM_PROFDATA}" ]]; then
  echo "ERROR: llvm-profdata not found at ${LLVM_PROFDATA}" >&2
  echo "Install it via: rustup component add llvm-tools-preview" >&2
  exit 1
fi

GEN_DIR="${REPO_ROOT}/target/pgo-gen"
WORK_TMP="$(mktemp -d /tmp/sqliters-pgo-XXXXXX)"
PROF_DIR="${WORK_TMP}/profraw"
PROF_DATA="${WORK_TMP}/merged.profdata"
mkdir -p "${PROF_DIR}"

cleanup() {
  rm -rf "${WORK_TMP}" "${GEN_DIR}"
}
trap cleanup EXIT

cd "${REPO_ROOT}"

CPU_FLAG=""
if [[ -n "${TARGET_CPU}" && "${TARGET_CPU}" != "none" ]]; then
  CPU_FLAG="-Ctarget-cpu=${TARGET_CPU}"
fi

echo "[1/4] Building PGO-instrumented binaries (${CPU_FLAG:-generic}) in ${GEN_DIR}..."
GEN_RUSTFLAGS="-Cprofile-generate=${PROF_DIR} ${CPU_FLAG}"
RUSTFLAGS="${GEN_RUSTFLAGS}" cargo build --release --target-dir "${GEN_DIR}" -j "${JOBS}" \
  -p sqliters --features fts5,rtree,dbstat-vtab,math-functions --example speedbench
RUSTFLAGS="${GEN_RUSTFLAGS}" cargo build --release --target-dir "${GEN_DIR}" -j "${JOBS}" \
  -p sqliters --example speedtest1
RUSTFLAGS="${GEN_RUSTFLAGS}" cargo build --release --target-dir "${GEN_DIR}" -j "${JOBS}" \
  -p sqliters-cli --bin sqliters

echo "[2/4] Collecting PGO training profiles (speedbench, speedtest1 --size 20, CLI batch)..."
LLVM_PROFILE_FILE="${PROF_DIR}/speedbench-%p-%m.profraw" \
  "${GEN_DIR}/release/examples/speedbench" --no-cli >/dev/null

LLVM_PROFILE_FILE="${PROF_DIR}/speedtest1-%p-%m.profraw" \
  "${GEN_DIR}/release/examples/speedtest1" --size 20 --verify "${WORK_TMP}/st1_train.db" >/dev/null
rm -f "${WORK_TMP}/st1_train.db" "${WORK_TMP}/st1_train.db-wal" "${WORK_TMP}/st1_train.db-shm"

# Representative CLI training script (bulk DML + queries + aggregates + joins)
python3 - "${WORK_TMP}/cli_train.sql" << 'PY'
import sys
out = sys.argv[1]
with open(out, "w", encoding="utf-8") as f:
    f.write("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;\n")
    f.write("CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, v TEXT, x REAL);\n")
    f.write("CREATE INDEX idx_k ON t(k);\n")
    f.write("BEGIN;\n")
    for i in range(1, 2001):
        f.write(f"INSERT INTO t VALUES({i}, {(i * 37) % 500}, 'row-{i}-payload-text', {i * 0.25});\n")
    f.write("COMMIT;\n")
    for k in range(0, 200):
        f.write(f"SELECT count(*), sum(x) FROM t WHERE k={k};\n")
    f.write("SELECT k, count(*), avg(x) FROM t GROUP BY k ORDER BY count(*) DESC LIMIT 20;\n")
    f.write("SELECT count(*) FROM t WHERE v LIKE '%payload%';\n")
PY
LLVM_PROFILE_FILE="${PROF_DIR}/cli-%p-%m.profraw" \
  "${GEN_DIR}/release/sqliters" "${WORK_TMP}/cli_train.db" < "${WORK_TMP}/cli_train.sql" >/dev/null
rm -f "${WORK_TMP}/cli_train.db" "${WORK_TMP}/cli_train.db-wal" "${WORK_TMP}/cli_train.db-shm" "${WORK_TMP}/cli_train.sql"

echo "[3/4] Merging raw profiles with ${LLVM_PROFDATA}..."
"${LLVM_PROFDATA}" merge -o "${PROF_DATA}" "${PROF_DIR}"/*.profraw

echo "[4/4] Building PGO-optimized binaries in ${OUT_DIR}..."
USE_RUSTFLAGS="-Cprofile-use=${PROF_DATA} ${CPU_FLAG} -Cllvm-args=-pgo-warn-missing-function"
RUSTFLAGS="${USE_RUSTFLAGS}" cargo build --release --target-dir "${OUT_DIR}" -j "${JOBS}" \
  -p sqliters --features fts5,rtree,dbstat-vtab,math-functions --example speedbench
RUSTFLAGS="${USE_RUSTFLAGS}" cargo build --release --target-dir "${OUT_DIR}" -j "${JOBS}" \
  -p sqliters --example speedtest1
RUSTFLAGS="${USE_RUSTFLAGS}" cargo build --release --target-dir "${OUT_DIR}" -j "${JOBS}" \
  -p sqliters-cli --bin sqliters

echo "Done! PGO binaries:"
ls -lh "${OUT_DIR}/release/sqliters" \
       "${OUT_DIR}/release/examples/speedbench" \
       "${OUT_DIR}/release/examples/speedtest1"
