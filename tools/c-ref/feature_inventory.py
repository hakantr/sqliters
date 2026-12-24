#!/usr/bin/env python3
"""F3.9: Read-only inventory of SQLITE_ENABLE_* and SQLITE_OMIT_* preprocessor blocks
in sqlite/src/*.c (and sqlite/ext/) mapped against Cargo.toml features in this workspace.
"""

from __future__ import annotations

import argparse
import glob
import os
import re
import sys
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
IF_RE = re.compile(r"^\s*#\s*(?:if|ifdef|ifndef|elif)\b(.*)$")
MACRO_RE = re.compile(r"\b(SQLITE_(?:ENABLE|OMIT)_[A-Z0-9_]+)\b")
FEATURE_KEY_RE = re.compile(r"^([a-z0-9][a-z0-9_-]*)\s*=", re.ASCII)

# Explicit Cargo feature name exceptions where kebab-case differs from raw C macro tail.
EXPLICIT_MAP = {
    "SQLITE_OMIT_VIRTUALTABLE": "virtual-table",
    "SQLITE_OMIT_WINDOWFUNC": "window-func",
}


def c_macro_to_cargo_feature(macro: str) -> str:
    if macro in EXPLICIT_MAP:
        return EXPLICIT_MAP[macro]
    if macro.startswith("SQLITE_ENABLE_"):
        tail = macro[len("SQLITE_ENABLE_") :]
    elif macro.startswith("SQLITE_OMIT_"):
        tail = macro[len("SQLITE_OMIT_") :]
    else:
        tail = macro
    return tail.lower().replace("_", "-")


def load_cargo_features(root: Path) -> set[str]:
    features: set[str] = set()
    toml_paths = [root / "Cargo.toml"] + sorted((root / "crates").glob("*/Cargo.toml"))
    for path in toml_paths:
        if not path.is_file():
            continue
        in_features = False
        for raw_line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            line = raw_line.strip()
            if not line or line.startswith("#"):
                continue
            if line.startswith("["):
                in_features = line == "[features]"
                continue
            if in_features:
                m = FEATURE_KEY_RE.match(line)
                if m:
                    features.add(m.group(1))
    return features


def scan_c_macros(root: Path, include_ext: bool) -> tuple[Counter[str], Counter[str]]:
    enable_counts: Counter[str] = Counter()
    omit_counts: Counter[str] = Counter()
    patterns = [str(root / "sqlite" / "src" / "*.c"), str(root / "sqlite" / "src" / "*.h")]
    if include_ext:
        patterns.append(str(root / "sqlite" / "ext" / "**" / "*.c"))
        patterns.append(str(root / "sqlite" / "ext" / "**" / "*.h"))
    files: list[str] = []
    for pat in patterns:
        files.extend(glob.glob(pat, recursive=True))
    for fpath in sorted(set(files)):
        try:
            text = Path(fpath).read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        for line in text.splitlines():
            m = IF_RE.match(line)
            if not m:
                continue
            expr = m.group(1)
            for macro in set(MACRO_RE.findall(expr)):
                if macro.startswith("SQLITE_ENABLE_"):
                    enable_counts[macro] += 1
                elif macro.startswith("SQLITE_OMIT_"):
                    omit_counts[macro] += 1
    return enable_counts, omit_counts


def print_section(title: str, counts: Counter[str], cargo_features: set[str]) -> tuple[int, int]:
    print(f"\n=== {title} ({len(counts)} macros) ===")
    print(f"{'C Macro':<38} {'Blocks':>6}  {'Cargo Feature':<30} {'Status'}")
    print("-" * 88)
    mapped = 0
    for macro, count in sorted(counts.items(), key=lambda kv: (-kv[1], kv[0])):
        feat = c_macro_to_cargo_feature(macro)
        present = feat in cargo_features
        if present:
            mapped += 1
        status = "mapped" if present else "unmapped"
        print(f"{macro:<38} {count:>6}  {feat:<30} {status}")
    return mapped, len(counts)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--include-ext",
        action="store_true",
        help="Also scan sqlite/ext/**/*.{c,h} in addition to sqlite/src/*.{c,h}",
    )
    args = parser.parse_args()

    src_dir = ROOT / "sqlite" / "src"
    if not src_dir.is_dir():
        print(f"error: C source directory not found: {src_dir}", file=sys.stderr)
        return 1

    cargo_features = load_cargo_features(ROOT)
    enable_counts, omit_counts = scan_c_macros(ROOT, include_ext=args.include_ext)

    en_mapped, en_total = print_section("SQLITE_ENABLE_*", enable_counts, cargo_features)
    om_mapped, om_total = print_section("SQLITE_OMIT_*", omit_counts, cargo_features)

    print(
        f"\nSummary: ENABLE {en_mapped}/{en_total} mapped, "
        f"OMIT {om_mapped}/{om_total} mapped "
        f"(total Cargo features discovered: {len(cargo_features)})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
