#!/usr/bin/env python3
"""Re-take the expected output of the CLI parity tests from the C shell.

usage: regen_cli_expect.py [--write] <C shell> <test file>...

crates/sqliters-cli/tests/cli_c_parity_5j.rs (check(args, stdin, files, out, err, rc)) and
cli_c_parity_5h.rs (run(args, stdin) followed by assert_eq! on err, out and rc) hold the bytes
the C shell printed. This runs every case with the given C shell the way the test runs the
Rust shell, lists the cases whose expectation differs from the C output, and with --write
replaces those expectations with the C bytes. The C shell is target/sqlite-ref/sqlite3_ext, the
reference built with the Rust CLI's options (docs/REFERANS_C.md).
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile


def scan_literal(s, i):
    """s[i] starts a "..." or b"..." literal: return (bytes, is_bytes, end index)."""
    is_bytes = s[i] == 'b'
    if is_bytes:
        i += 1
    assert s[i] == '"', s[i:i + 20]
    i += 1
    out = bytearray()
    while s[i] != '"':
        c = s[i]
        if c == '\\':
            e = s[i + 1]
            if e == 'n':
                out += b'\n'; i += 2
            elif e == 'r':
                out += b'\r'; i += 2
            elif e == 't':
                out += b'\t'; i += 2
            elif e == '0':
                out += b'\0'; i += 2
            elif e in '\\"\'':
                out += e.encode(); i += 2
            elif e == 'x':
                out.append(int(s[i + 2:i + 4], 16)); i += 4
            elif e == 'u':
                j = s.index('}', i)
                out += chr(int(s[i + 3:j], 16)).encode(); i = j + 1
            elif e == '\n':
                i += 2
                while s[i] in ' \t\n':
                    i += 1
            else:
                raise ValueError('escape ' + e)
        else:
            out += c.encode(); i += 1
    return bytes(out), is_bytes, i + 1


def split_args(s, i):
    """s[i] is '(': return the list of (start, end) spans of the top-level arguments and the
    index after ')'."""
    assert s[i] == '('
    i += 1
    depth = 0
    spans = []
    start = i
    while True:
        c = s[i]
        if c == '"' or (c == 'b' and s[i + 1] == '"'):
            _, _, i = scan_literal(s, i)
            continue
        if c in '([{':
            depth += 1
        elif c in ')]}':
            if depth == 0:
                if s[start:i].strip():
                    spans.append((start, i))
                return spans, i + 1
            depth -= 1
        elif c == ',' and depth == 0:
            spans.append((start, i))
            start = i + 1
        i += 1


def literals(s, a, b):
    out = []
    i = a
    while i < b:
        if s[i] == '"' or (s[i] == 'b' and s[i + 1] == '"'):
            v, _, i = scan_literal(s, i)
            out.append(v)
        else:
            i += 1
    return out


def rust_bytes(data, tab):
    r = ['b"']
    for x in data:
        if x == 0x0a:
            r.append('\\n')
        elif x == 0x0d:
            r.append('\\r')
        elif x == 0x09:
            r.append(tab)
        elif x == 0x22:
            r.append('\\"')
        elif x == 0x5c:
            r.append('\\\\')
        elif 0x20 <= x < 0x7f:
            r.append(chr(x))
        else:
            r.append('\\x%02x' % x)
    r.append('"')
    return ''.join(r)


def run_c(cli, args, stdin, files, clean_env):
    d = tempfile.mkdtemp(prefix='regen-cli-')
    try:
        for name, data in files:
            with open(os.path.join(d, name.decode()), 'wb') as f:
                f.write(data)
        env = {'HOME': d, 'PATH': '/usr/bin:/bin', 'TERM': 'dumb'} if clean_env else None
        p = subprocess.run([cli] + [a.decode() for a in args], input=stdin, cwd=d, env=env,
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        norm = lambda b: b.replace(cli.encode(), b'PROG')
        return norm(p.stdout), norm(p.stderr), p.returncode
    finally:
        shutil.rmtree(d, ignore_errors=True)


def test_name(s, i):
    return re.findall(r'fn (\w+)\(\)', s[:i])[-1]


def regen(cli, path, write):
    s = open(path).read()
    edits = []  # (start, end, replacement)
    changed = []
    tab = '\\t' if '5j' in path else '\\x09'
    if '5j' in path:
        for m in re.finditer(r'\bcheck\(', s):
            if s[m.start() - 3:m.start()] == 'fn ':
                continue
            spans, _ = split_args(s, m.end() - 1)
            if len(spans) != 6:
                continue
            args = literals(s, *spans[0])
            stdin = literals(s, *spans[1])[0]
            fl = literals(s, *spans[2])
            files = list(zip(fl[0::2], fl[1::2]))
            out, err, rc = run_c(cli, args, stdin, files, True)
            old_out = literals(s, *spans[3])[0]
            old_err = literals(s, *spans[4])[0]
            old_rc = int(s[spans[5][0]:spans[5][1]].strip())
            if (out, err, rc) != (old_out, old_err, old_rc):
                changed.append(test_name(s, m.start()))
                ws = lambda sp: s[sp[0]:sp[1]][:len(s[sp[0]:sp[1]]) - len(s[sp[0]:sp[1]].lstrip())]
                edits.append((spans[3][0], spans[3][1], ws(spans[3]) + rust_bytes(out, tab)))
                edits.append((spans[4][0], spans[4][1], ws(spans[4]) + rust_bytes(err, tab)))
                edits.append((spans[5][0], spans[5][1], ws(spans[5]) + str(rc)))
    else:
        for m in re.finditer(r'= run\(', s):
            spans, after = split_args(s, m.end() - 1)
            args = literals(s, *spans[0])
            stdin = literals(s, *spans[1])[0]
            out, err, rc = run_c(cli, args, stdin, [], False)
            body_end = s.find('\n}\n', after)
            body = (after, body_end)
            name = test_name(s, m.start())
            diff = False
            me = re.compile(r'assert_eq!\(show\(&err\), show\(').search(s, *body)
            if me:
                v, _, e = scan_literal(s, me.end())
                if v != err:
                    diff = True
                    edits.append((me.end(), e, rust_bytes(err, tab)))
            mo = re.compile(r'assert_eq!\(out, ').search(s, *body)
            if mo:
                v, _, e = scan_literal(s, mo.end())
                if v != out:
                    diff = True
                    edits.append((mo.end(), e, rust_bytes(out, tab)))
            mr = re.compile(r'assert_eq!\(rc, (-?\d+)\)').search(s, *body)
            if mr and int(mr.group(1)) != rc:
                diff = True
                edits.append((mr.start(1), mr.end(1), str(rc)))
            if diff:
                changed.append(name)
    for n in changed:
        print(f'{os.path.basename(path)}: {n}')
    if write and edits:
        for a, b, r in sorted(edits, reverse=True):
            s = s[:a] + r + s[b:]
        open(path, 'w').write(s)


def main():
    argv = sys.argv[1:]
    write = '--write' in argv
    argv = [a for a in argv if a != '--write']
    cli = os.path.abspath(argv[0])
    for path in argv[1:]:
        regen(cli, path, write)


if __name__ == '__main__':
    main()
