#!/usr/bin/env python3
"""
Compiles C `sqlite/test/speedtest1.c` against live C trunk `-O3` (`target/sqlite-ref/sqlite3_o3_bench.o`)
and Rust `examples/speedtest1.rs` (`--release`), verifies 100% byte-for-byte Verification Hash parity
under `--verify`, runs 1 warmup + 3 interleaved timed trials at `--size 100` with `wait4 ru_maxrss`
Peak RSS, writes JSON, and cleans all temporary `.db` files immediately.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

from run_speedbench import C_O3_FLAGS, ensure_c_binaries, ensure_rss_probe, run_cmd, run_wait4_maxrss_kib


TEST_LINE_RE = re.compile(r"^\s*(\d+)\s*-\s*(.+?)\.+\s+(\d+\.\d+)s\s*$")
TOTAL_LINE_RE = re.compile(r"^\s*TOTAL\.+\s+(\d+\.\d+)s\s*$")
HASH_LINE_RE = re.compile(r"^Verification Hash:\s+(\d+)\s+([0-9a-f]+)\s*$")


def ensure_c_speedtest1(repo_root: Path) -> Path:
    ref_dir = repo_root / "target" / "sqlite-ref"
    amalg_dir = ref_dir / "amalg"
    sqlite3_obj = ref_dir / "sqlite3_o3_bench.o"
    ensure_c_binaries(repo_root)

    src_candidates = [
        repo_root / "sqlite" / "test" / "speedtest1.c",
        repo_root.parent / "sqliters" / "sqlite" / "test" / "speedtest1.c",
    ]
    src = next((p for p in src_candidates if p.exists()), None)
    if src is None:
        raise SystemExit("sqlite/test/speedtest1.c not found")

    out_bin = ref_dir / "c_speedtest1"
    cc = os.environ.get("CC", "cc")
    if (
        not out_bin.exists()
        or out_bin.stat().st_mtime < src.stat().st_mtime
        or out_bin.stat().st_mtime < sqlite3_obj.stat().st_mtime
    ):
        run_cmd(
            [
                cc,
                *C_O3_FLAGS,
                f"-I{amalg_dir}",
                str(src),
                str(sqlite3_obj),
                "-lpthread",
                "-ldl",
                "-lm",
                "-o",
                str(out_bin),
            ],
            cwd=ref_dir,
            desc="compile c_speedtest1 (-O3)",
        )
    return out_bin


def ensure_rust_speedtest1(repo_root: Path) -> Path:
    env_bin = os.environ.get("SQLITERS_SPEEDTEST1_RUST_BIN")
    if env_bin:
        p = Path(env_bin)
        if not p.exists():
            raise SystemExit(f"Missing override Rust speedtest1 binary: {p}")
        return p
    run_cmd(
        ["cargo", "build", "--release", "-j", "8", "-p", "sqliters", "--example", "speedtest1"],
        cwd=repo_root,
        desc="cargo build --release --example speedtest1",
    )
    p = repo_root / "target" / "release" / "examples" / "speedtest1"
    if not p.exists():
        raise SystemExit(f"Missing Rust speedtest1 binary: {p}")
    return p


def parse_c_speedtest1_output(stdout: str) -> dict[str, Any]:
    tests: list[dict[str, Any]] = []
    total_ms = 0.0
    verify_bytes = None
    verify_hash = None
    for line in stdout.splitlines():
        m = TEST_LINE_RE.match(line)
        if m:
            tests.append(
                {
                    "id": int(m.group(1)),
                    "name": m.group(2).strip(),
                    "elapsed_ms": round(float(m.group(3)) * 1000.0, 3),
                }
            )
            continue
        m = TOTAL_LINE_RE.match(line)
        if m:
            total_ms = round(float(m.group(1)) * 1000.0, 3)
            continue
        m = HASH_LINE_RE.match(line)
        if m:
            verify_bytes = int(m.group(1))
            verify_hash = m.group(2)
    if not tests:
        raise SystemExit(f"Failed to parse c_speedtest1 output:\n{stdout}")
    return {
        "tests": tests,
        "total_ms": total_ms,
        "verify_bytes": verify_bytes,
        "verify_hash": verify_hash,
    }


def run_c_once(c_bin: Path, size: int, verify: bool, cwd: Path) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="speedtest1_c_") as td:
        db = Path(td) / "speedtest1_c.db"
        cmd = [str(c_bin), "--testset", "main", "--size", str(size)]
        if verify:
            cmd.append("--verify")
        cmd.append(str(db))
        out, maxrss = run_wait4_maxrss_kib(cmd, cwd=cwd)
        parsed = parse_c_speedtest1_output(out)
        parsed["wait4_maxrss_kib"] = maxrss
        return parsed


def run_rust_once(r_bin: Path, size: int, verify: bool, cwd: Path) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="speedtest1_rs_") as td:
        db = Path(td) / "speedtest1_rs.db"
        cmd = [str(r_bin), "--size", str(size), "--json"]
        if verify:
            cmd.append("--verify")
        cmd.append(str(db))
        out, maxrss = run_wait4_maxrss_kib(cmd, cwd=cwd)
        parsed = json.loads(out)
        parsed["wait4_maxrss_kib"] = maxrss
        return parsed


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--size", type=int, default=100)
    ap.add_argument("--warmup", type=int, default=1)
    ap.add_argument("--trials", type=int, default=3)
    ap.add_argument("--output-json", type=Path, required=True)
    args = ap.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    ensure_rss_probe(repo_root)
    c_bin = ensure_c_speedtest1(repo_root)
    r_bin = ensure_rust_speedtest1(repo_root)

    sys.stderr.write(f"[1/2] Verifying 100% speedtest1 --size {args.size} --verify hash parity...\n")
    c_ver = run_c_once(c_bin, args.size, True, repo_root)
    r_ver = run_rust_once(r_bin, args.size, True, repo_root)
    if (
        c_ver["verify_bytes"] != r_ver["verify_bytes"]
        or c_ver["verify_hash"] != r_ver["verify_hash"]
    ):
        raise SystemExit(
            f"VERIFICATION HASH MISMATCH!\n"
            f"  C   : {c_ver['verify_bytes']} {c_ver['verify_hash']}\n"
            f"  Rust: {r_ver['verify_bytes']} {r_ver['verify_hash']}\n"
        )
    sys.stderr.write(
        f"  OK: Verification Hash matched 100% ({r_ver['verify_bytes']} bytes, {r_ver['verify_hash']})\n"
    )

    sys.stderr.write(
        f"[2/2] Running {args.warmup} warmup + {args.trials} interleaved timed trials (--size {args.size})...\n"
    )
    c_runs: list[dict[str, Any]] = []
    r_runs: list[dict[str, Any]] = []
    for idx in range(args.warmup + args.trials):
        is_warmup = idx < args.warmup
        label = f"warmup #{idx + 1}" if is_warmup else f"trial #{idx - args.warmup + 1}"
        rr = run_rust_once(r_bin, args.size, False, repo_root)
        cr = run_c_once(c_bin, args.size, False, repo_root)
        sys.stderr.write(
            f"  - {label:<10}: Rust={rr['total_ms']:8.1f} ms (RSS {rr['wait4_maxrss_kib']:,} KiB) | "
            f"C(-O3)={cr['total_ms']:8.1f} ms (RSS {cr['wait4_maxrss_kib']:,} KiB)\n"
        )
        if not is_warmup:
            r_runs.append(rr)
            c_runs.append(cr)

    n_tests = len(r_runs[0]["tests"])
    rows: list[dict[str, Any]] = []
    ratios: list[float] = []
    for i in range(n_tests):
        tid = r_runs[0]["tests"][i]["id"]
        tname = r_runs[0]["tests"][i]["name"]
        assert c_runs[0]["tests"][i]["id"] == tid
        r_vals = [run["tests"][i]["elapsed_ms"] for run in r_runs]
        c_vals = [run["tests"][i]["elapsed_ms"] for run in c_runs]
        r_med = statistics.median(r_vals)
        c_med = statistics.median(c_vals)
        ratio = (r_med / c_med) if c_med > 0.0 else 0.0
        if ratio > 0.0:
            ratios.append(ratio)
        rows.append(
            {
                "id": tid,
                "name": tname,
                "rust_median_ms": round(r_med, 3),
                "rust_trials_ms": [round(x, 3) for x in r_vals],
                "c_median_ms": round(c_med, 3),
                "c_trials_ms": [round(x, 3) for x in c_vals],
                "rust_over_c_ratio": round(ratio, 2) if c_med > 0.0 else None,
            }
        )

    r_total_med = statistics.median(run["total_ms"] for run in r_runs)
    c_total_med = statistics.median(run["total_ms"] for run in c_runs)
    r_rss_med = int(statistics.median(run["wait4_maxrss_kib"] for run in r_runs))
    c_rss_med = int(statistics.median(run["wait4_maxrss_kib"] for run in c_runs))
    geomean = math.exp(sum(math.log(x) for x in ratios) / len(ratios)) if ratios else 0.0

    doc = {
        "benchmark": "speedtest1",
        "size": args.size,
        "warmup": args.warmup,
        "trials": args.trials,
        "verify_bytes": r_ver["verify_bytes"],
        "verify_hash": r_ver["verify_hash"],
        "verify_matched": True,
        "summary": {
            "task_count": n_tests,
            "rust_total_median_ms": round(r_total_med, 3),
            "c_total_median_ms": round(c_total_med, 3),
            "total_rust_over_c_ratio": round(r_total_med / c_total_med, 3),
            "geomean_nonzero_rust_over_c": round(geomean, 3),
            "rust_peak_rss_kib": r_rss_med,
            "c_peak_rss_kib": c_rss_med,
        },
        "tasks": rows,
    }
    args.output_json.parent.mkdir(parents=True, exist_ok=True)
    args.output_json.write_text(json.dumps(doc, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(doc["summary"], indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
