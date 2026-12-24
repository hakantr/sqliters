#!/usr/bin/env python3
"""F6.5: Workspace memory-safety and zero-external-dependency audit.

Verifies three binding project invariants:
  1. Zero external crates across all Cargo.toml manifests (std + workspace crates only).
  2. Workspace `unsafe_code = "forbid"` is intact, and zero `unsafe` tokens or
     `allow(unsafe_code)` attributes appear anywhere outside `crates/sqliters-vfs/src/sys/`.
  3. Every `unsafe` block / `unsafe impl` / `unsafe fn` / `unsafe extern` inside
     `crates/sqliters-vfs/src/sys/` is documented with a `// SAFETY:` justification comment.

Exits 0 iff all three invariants pass with zero violations.
"""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SYS_PREFIX = Path("crates/sqliters-vfs/src/sys")


def strip_rust_comments_and_strings(src: str) -> str:
    """Replace Rust comments and string/char/raw-string literals with spaces, preserving newlines.

    Preserves line numbers 1:1 so regex token scans never match comments or literals.
    """
    out: list[str] = []
    n = len(src)
    i = 0
    while i < n:
        c = src[i]
        # Line comment
        if c == "/" and i + 1 < n and src[i + 1] == "/":
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        # Block comment (supports nesting)
        if c == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        # Raw string literal: r"...", r#"..."#, br"...", cr"..."
        raw_start = None
        if c == "r":
            raw_start = i + 1
        elif c in ("b", "c") and i + 1 < n and src[i + 1] == "r":
            raw_start = i + 2
        if raw_start is not None:
            # Ensure not part of an identifier (e.g. `err"..."` doesn't exist, `for` etc.)
            prev_is_ident = i > 0 and (src[i - 1].isalnum() or src[i - 1] == "_")
            if not prev_is_ident:
                j = raw_start
                while j < n and src[j] == "#":
                    j += 1
                if j < n and src[j] == '"':
                    hashes = j - raw_start
                    out.append(" " * (j - i + 1))
                    i = j + 1
                    closing = '"' + ("#" * hashes)
                    while i < n:
                        if src.startswith(closing, i):
                            out.append(" " * len(closing))
                            i += len(closing)
                            break
                        out.append("\n" if src[i] == "\n" else " ")
                        i += 1
                    continue
        # Byte/C/normal string literal
        if c == '"' or (c in ("b", "c") and i + 1 < n and src[i + 1] == '"'):
            if c != '"':
                prev_is_ident = i > 0 and (src[i - 1].isalnum() or src[i - 1] == "_")
                if prev_is_ident:
                    out.append(c)
                    i += 1
                    continue
                out.append("  ")
                i += 2
            else:
                out.append(" ")
                i += 1
            while i < n:
                ch = src[i]
                if ch == "\\" and i + 1 < n:
                    out.append("\n" if src[i + 1] == "\n" else "  ")
                    i += 2
                    continue
                if ch == '"':
                    out.append(" ")
                    i += 1
                    break
                out.append("\n" if ch == "\n" else " ")
                i += 1
            continue
        # Char / byte-char literal (distinguish from lifetimes `'a` / `'static`)
        if c == "'":
            if i + 2 < n and src[i + 1] == "\\":
                j = i + 2
                while j < n and src[j] != "'" and src[j] != "\n":
                    j += 1
                if j < n and src[j] == "'":
                    out.append(" " * (j - i + 1))
                    i = j + 1
                    continue
            elif i + 2 < n and src[i + 2] == "'" and src[i + 1] != "\n":
                out.append("   ")
                i += 3
                continue
        out.append(c)
        i += 1
    return "".join(out)


def audit_cargo_manifests() -> tuple[int, list[str]]:
    """Check all Cargo.toml manifests for zero external crates and workspace unsafe_code=forbid."""
    errors: list[str] = []
    manifests = [ROOT / "Cargo.toml"] + sorted((ROOT / "crates").glob("*/Cargo.toml"))
    root_text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")

    # Verify workspace-level `unsafe_code = "forbid"`
    if not re.search(
        r'\[workspace\.lints\.rust\][^\[]*\bunsafe_code\s*=\s*"forbid"',
        root_text,
        re.DOTALL,
    ):
        errors.append('Cargo.toml: missing `[workspace.lints.rust]` `unsafe_code = "forbid"`')

    for manifest in manifests:
        rel = manifest.relative_to(ROOT)
        text = manifest.read_text(encoding="utf-8")
        in_dep_section = False
        section_name = ""
        has_workspace_lints = False
        for lineno, raw_line in enumerate(text.splitlines(), 1):
            line = raw_line.split("#", 1)[0].strip()
            if not line:
                continue
            if line.startswith("["):
                section_name = line
                in_dep_section = bool(
                    re.match(
                        r"^\[(workspace\.)?(target\.[^]]+\.)?(dev-|build-)?dependencies(\.[^]]+)?\]$",
                        line,
                    )
                )
                continue
            if section_name == "[lints]" and re.match(r"^workspace\s*=\s*true$", line):
                has_workspace_lints = True
            if in_dep_section:
                # Allow only workspace/path local dependencies; reject crates.io/git versions.
                if "path =" not in line and "path=" not in line and "workspace = true" not in line and "workspace=true" not in line:
                    errors.append(f"{rel}:{lineno}: external dependency not allowed: {raw_line.strip()}")
        if rel != Path("Cargo.toml") and rel != Path("crates/sqliters-vfs/Cargo.toml"):
            if not has_workspace_lints:
                errors.append(f"{rel}: missing `[lints] workspace = true` (inherits unsafe_code = forbid)")

    # Verify sqliters-vfs explicitly denies unsafe_code at crate root
    vfs_lib = (ROOT / "crates/sqliters-vfs/src/lib.rs").read_text(encoding="utf-8")
    if not re.search(r"#!\[deny\([^)]*\bunsafe_code\b", vfs_lib):
        errors.append("crates/sqliters-vfs/src/lib.rs: missing crate-level `#![deny(unsafe_code, ...)]`")

    return len(manifests), errors


def audit_rust_sources() -> tuple[int, int, int, list[str]]:
    """Check unsafe isolation and // SAFETY: comments in crates/sqliters-vfs/src/sys/."""
    errors: list[str] = []
    rs_files: list[Path] = []
    for base in ("src", "crates", "tests"):
        base_dir = ROOT / base
        if not base_dir.exists():
            continue
        for dirpath, _, filenames in os.walk(base_dir):
            for fn in sorted(filenames):
                if fn.endswith(".rs"):
                    rs_files.append(Path(dirpath) / fn)

    sys_unsafe_count = 0
    sys_file_count = 0
    outside_checked = 0

    for path in sorted(rs_files):
        rel = path.relative_to(ROOT)
        src = path.read_text(encoding="utf-8")
        stripped = strip_rust_comments_and_strings(src)
        raw_lines = src.splitlines()
        code_lines = stripped.splitlines()

        is_in_sys = rel.parts[: len(SYS_PREFIX.parts)] == SYS_PREFIX.parts
        if is_in_sys:
            sys_file_count += 1
            for idx, code_line in enumerate(code_lines):
                if re.search(r"\bunsafe\b", code_line):
                    # Ignore `#![allow(unsafe_code)]` / `#[allow(unsafe_code)]` attributes
                    if re.search(r"\ballow\s*\([^)]*\bunsafe_code\b", code_line):
                        continue
                    sys_unsafe_count += 1
                    # Verify a `// SAFETY:` comment precedes this `unsafe` (within the attached
                    # comment/attribute window above the line, up to 12 lines back).
                    window_start = max(0, idx - 12)
                    has_safety = any(
                        "SAFETY:" in raw_lines[k]
                        for k in range(window_start, idx + 1)
                    )
                    if not has_safety:
                        errors.append(
                            f"{rel}:{idx + 1}: `unsafe` without `// SAFETY:` comment: {raw_lines[idx].strip()}"
                        )
        else:
            outside_checked += 1
            for idx, code_line in enumerate(code_lines):
                if re.search(r"\ballow\s*\([^)]*\bunsafe_code\b", code_line):
                    errors.append(
                        f"{rel}:{idx + 1}: `allow(unsafe_code)` outside {SYS_PREFIX}/: {raw_lines[idx].strip()}"
                    )
                elif re.search(r"\bunsafe\b", code_line):
                    # Allow `#![forbid(unsafe_code)]` / `#![deny(unsafe_code, ...)]` attributes
                    if re.search(r"#!\[(?:forbid|deny)\s*\([^)]*\bunsafe_code\b", code_line):
                        continue
                    errors.append(
                        f"{rel}:{idx + 1}: `unsafe` outside {SYS_PREFIX}/: {raw_lines[idx].strip()}"
                    )

    return outside_checked, sys_file_count, sys_unsafe_count, errors


def main() -> int:
    n_manifests, dep_errors = audit_cargo_manifests()
    outside_files, sys_files, sys_unsafe_count, code_errors = audit_rust_sources()
    all_errors = dep_errors + code_errors

    print(f"F6.5 Safety & Dependency Audit ({ROOT.name})")
    print(f"  Cargo manifests checked : {n_manifests} (external crates: {'0' if not dep_errors else 'VIOLATION'})")
    print(f"  Non-sys Rust files      : {outside_files} (unsafe/allow(unsafe_code) outside sys/: {sum(1 for e in code_errors if 'outside' in e)})")
    print(f"  sys/ Rust files         : {sys_files} (unsafe sites: {sys_unsafe_count}, missing SAFETY: {sum(1 for e in code_errors if 'SAFETY:' in e)})")

    if all_errors:
        print(f"FAIL: {len(all_errors)} violation(s) found:", file=sys.stderr)
        for err in all_errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print("PASS: 0 external crates, unsafe strictly confined to crates/sqliters-vfs/src/sys/, 100% // SAFETY: documented.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
