#!/usr/bin/env python3
"""Test file list and result reports for tools/c-ref runs.

  report.py list                      test files, one per line (repo-relative)
  report.py summary <label> [<c-label>]
                                      TSV per file: file status passed total secs failed-names
                                      [class kind]  (class/kind columns only with <c-label>:
                                      class is eşit|sapma|fark (kapsam eksik)|fark, kind from sapmalar.tsv or empty)
  report.py classify <c-label> <label>
                                      Markdown: files by class against the C run: "C ile eşit",
                                      "bilinçli sapma (tanıma uyuyor)" (only `kalıcı` records), "fark (kapsam eksik)"
                                      (`geçici` records), "fark" (rules: sapmalar.tsv)
  report.py compare <ref> <label>...  Markdown: totals and files whose result differs from <ref>
  report.py routes <label>            Markdown: statements that ran on the engine, by reason
                                      (runs made with SQLITERS_ROUTE_STATS=1)

Results live in target/c-ref-runs/<label>/ (see run-all.sh).
"""
import glob
import os
import re
import sys

ROOT = '/home/hakan/github/sqliters'
RUNS = os.path.join(ROOT, 'target', 'c-ref-runs')

# Files that only source other test files (suite drivers), not tests themselves.
META = {
    'all', 'extraquick', 'full', 'mallocAll', 'permutations', 'quick', 'veryquick',
    'fts3', 'rbu', 'rtree', 'session',
}


def list_files():
    files = []
    for path in sorted(glob.glob(os.path.join(ROOT, 'sqlite', 'test', '*.test'))):
        if os.path.basename(path)[:-5] not in META:
            files.append(os.path.relpath(path, ROOT))
    for path in sorted(glob.glob(os.path.join(ROOT, 'sqlite', 'ext', '**', '*.test'), recursive=True)):
        rel = os.path.relpath(path, ROOT)
        if '/jni/' not in rel:
            files.append(rel)
    return files


C_TOTAL = re.compile(r'^(\d+) errors out of (\d+) tests')
C_FAILS = re.compile(r'^Failures on these tests: (.*)$')
RS_TOTAL = re.compile(r'^Subtests: (\d+)/(\d+) passed')
RS_FAIL = re.compile(r'^\s+! (\S+)')
RS_FILES = re.compile(r'(\d+) with script errors')


def parse(path):
    """Return (status, passed, total, secs, failed-names) for one result file."""
    text = open(path, errors='replace').read()
    rc = re.search(r'^rc=(\d+)$', text, re.M)
    rc = int(rc.group(1)) if rc else None
    secs = re.search(r'^secs=(\d+)$', text, re.M)
    secs = int(secs.group(1)) if secs else 0
    passed = total = None
    failed = []
    script_error = False
    for line in text.splitlines():
        m = C_TOTAL.match(line)
        if m:
            # tester.tcl finalize_testing counts itself (`set nTest [incr_ntest]`);
            # tclsuite does not, so drop that one test to compare like with like.
            total = max(int(m.group(2)) - 1, 0)
            passed = max(total - int(m.group(1)), 0)
            continue
        m = C_FAILS.match(line)
        if m:
            failed = m.group(1).split()
            continue
        m = RS_TOTAL.match(line)
        if m:
            passed, total = int(m.group(1)), int(m.group(2))
            continue
        m = RS_FAIL.match(line)
        if m:
            failed.append(m.group(1))
            continue
        m = RS_FILES.search(line)
        if m and line.startswith('Files:') and int(m.group(1)) > 0:
            script_error = True
    if rc == 124:
        status = 'timeout'
    elif total is None:
        status = 'no-result'
    elif script_error:
        status = 'script-error'
    elif total == 0:
        status = 'empty'
    elif passed == total:
        status = 'pass'
    else:
        status = 'fail'
    return status, passed or 0, total or 0, secs, failed


def results(label):
    out = {}
    for path in glob.glob(os.path.join(RUNS, label, '*.txt')):
        name = os.path.basename(path)[:-4]
        if name == 'files':
            continue
        out[name.replace('__', '/')] = parse(path)
    return out


SAPMALAR = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'sapmalar.tsv')


def load_sapmalar():
    """file -> (kind, allowed, status). Columns: file, kind, allowed, reason, commit, status.
    status is `kalıcı` (permanent deliberate deviation) or `geçici` (provisional: the
    difference exists because C's allocation sites are not yet all on the budget;
    AGENTS.md "Kapsam eksikliği sapma değildir"). A missing status counts as `geçici`.
    `allowed` for bellek-bayt, limit-uzunluk-ayirici and bellek-adres is a space/comma separated list of subtest names
    (fnmatch patterns); for bellek-sayi it is descriptive text only."""
    out = {}
    if not os.path.exists(SAPMALAR):
        return out
    for line in open(SAPMALAR, encoding='utf-8'):
        if not line.strip() or line.startswith('#'):
            continue
        cols = line.rstrip('\n').split('\t')
        if len(cols) < 3 or cols[0] == 'file':
            continue
        out[cols[0]] = (cols[1], cols[2], cols[5] if len(cols) > 5 and cols[5] else 'geçici')
    return out


def classify_one(c, r, rec):
    """Return 'eşit', 'sapma' or 'fark' for one file (c, r: parse() tuples)."""
    if c is not None and r is not None and (c[0], c[1], c[2]) == (r[0], r[1], r[2]):
        return 'eşit'
    if c is None or r is None or rec is None:
        return 'fark'
    kind, allowed, status = rec
    ok = False
    if kind == 'bellek-sayi':
        # both pass, no failing subtest, only the total differs
        ok = c[0] == 'pass' and r[0] == 'pass' and not c[4] and not r[4]
    elif kind == 'c-alt-katman':
        # C low-level raw pointer pool/table omitted by user decision (K-2):
        # zero failures on both sides, and Rust passed/total matches `allowed` (e.g. "0/0" or "13/13").
        ok = (c[0] in ('pass', 'empty') and r[0] in ('pass', 'empty')
              and not c[4] and not r[4] and f'{r[1]}/{r[2]}' == allowed.strip())
    elif kind in ('bellek-bayt', 'limit-uzunluk-ayirici', 'bellek-adres'):
        import fnmatch
        pats = [x for x in re.split(r'[\s,]+', allowed) if x]
        extra = [f for f in r[4] if not any(fnmatch.fnmatchcase(f, p) for p in pats)]
        # C's own failures must be a subset of Rust's (same status class), Rust may
        # additionally fail only the named subtests; totals must match.
        ok = (r[0] in ('pass', 'fail') and c[0] in ('pass', 'fail') and not extra
              and r[2] == c[2] and set(c[4]) <= set(r[4]))
    if ok:
        # a provisional record is never a deliberate deviation: it is a difference
        return 'sapma' if status == 'kalıcı' else 'fark-kapsam'
    return 'fark'


def summary(label, c_label=None):
    cres = results(c_label) if c_label else None
    sap = load_sapmalar()
    for name, r in sorted(results(label).items()):
        status, passed, total, secs, failed = r
        row = [name, status, str(passed), str(total), str(secs), ' '.join(failed[:20])]
        if cres is not None:
            cl = classify_one(cres.get(name), r, sap.get(name))
            row.append('fark (kapsam eksik)' if cl == 'fark-kapsam' else cl)
            row.append(sap[name][0] if name in sap else '')
        print('\t'.join(row))


def classify(c_label, label):
    cres, res = results(c_label), results(label)
    sap = load_sapmalar()
    groups = {'eşit': [], 'sapma': [], 'fark-kapsam': [], 'fark': []}
    for name, r in sorted(res.items()):
        groups[classify_one(cres.get(name), r, sap.get(name))].append(name)
    print(f'- C ile eşit: {len(groups["eşit"])}')
    print(f'- bilinçli sapma (tanıma uyuyor): {len(groups["sapma"])}')
    print(f'- fark (kapsam eksik, geçici kayıt): {len(groups["fark-kapsam"])}')
    print(f'- fark: {len(groups["fark"])}')
    for key, title in (('sapma', 'Bilinçli sapma'), ('fark-kapsam', 'Fark (kapsam eksik)'), ('fark', 'Fark')):
        if groups[key]:
            print(f'\n## {title}\n')
            print('| Dosya | C | Rust | Tür |')
            print('|---|---|---|---|')
            for n in groups[key]:
                c, r = cres.get(n), res[n]
                cc = f'{c[1]}/{c[2]} {c[0]}' if c else '—'
                print(f'| {n} | {cc} | {r[1]}/{r[2]} {r[0]} | {sap[n][0] if n in sap else ""} |')
    stale = [n for n in sap if n not in res]
    if stale:
        print('\nsapmalar.tsv kayıtları bu koşuda yok: ' + ', '.join(stale))


def totals(res):
    files = len(res)
    clean = sum(1 for r in res.values() if r[0] == 'pass')
    passed = sum(r[1] for r in res.values())
    total = sum(r[2] for r in res.values())
    return files, clean, passed, total


def compare(ref, labels):
    base = results(ref)
    runs = [(label, results(label)) for label in labels]
    print('| Koşu | Dosya | Tam geçen | Geçen alt test | Toplam alt test |')
    print('|---|---|---|---|---|')
    for label, res in [(ref, base)] + runs:
        files, clean, passed, total = totals(res)
        print(f'| `{label}` | {files} | {clean} | {passed} | {total} |')
    print()
    header = '| Dosya | `' + ref + '` | ' + ' | '.join('`' + l + '`' for l, _ in runs) + ' |'
    print(header)
    print('|' + '---|' * (2 + len(runs)))
    for name in sorted(set(base) | {n for _, r in runs for n in r}):
        b = base.get(name)
        cells = []
        differs = False
        for _, res in runs:
            r = res.get(name)
            if r is None:
                cells.append('—')
                differs = True
                continue
            cells.append(f'{r[1]}/{r[2]} {r[0]}')
            if b is None or (r[0], r[1], r[2]) != (b[0], b[1], b[2]):
                differs = True
        if differs:
            bc = f'{b[1]}/{b[2]} {b[0]}' if b else '—'
            print(f'| {name} | {bc} | ' + ' | '.join(cells) + ' |')


def routes(label):
    by_reason = {}
    files_by_reason = {}
    for path in glob.glob(os.path.join(RUNS, label, '*.txt')):
        name = os.path.basename(path)[:-4].replace('__', '/')
        for line in open(path, errors='replace'):
            if not line.startswith('route-stats\t'):
                continue
            _, count, reason = line.rstrip('\n').split('\t', 2)
            by_reason[reason] = by_reason.get(reason, 0) + int(count)
            files_by_reason.setdefault(reason, set()).add(name)
    print('| Neden | Deyim | Dosya | Örnek dosyalar |')
    print('|---|---|---|---|')
    for reason, count in sorted(by_reason.items(), key=lambda kv: (-len(files_by_reason[kv[0]]), -kv[1])):
        files = sorted(files_by_reason[reason])
        sample = ', '.join(os.path.basename(f)[:-5] for f in files[:6])
        print(f'| {reason.replace("|", "/")} | {count} | {len(files)} | {sample} |')


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    cmd = sys.argv[1]
    if cmd == 'list':
        print('\n'.join(list_files()))
    elif cmd == 'summary' and len(sys.argv) in (3, 4):
        summary(sys.argv[2], sys.argv[3] if len(sys.argv) == 4 else None)
    elif cmd == 'classify' and len(sys.argv) == 4:
        classify(sys.argv[2], sys.argv[3])
    elif cmd == 'routes' and len(sys.argv) == 3:
        routes(sys.argv[2])
    elif cmd == 'compare' and len(sys.argv) >= 4:
        compare(sys.argv[2], sys.argv[3:])
    else:
        sys.exit(__doc__)


if __name__ == '__main__':
    main()
