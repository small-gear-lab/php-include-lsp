#!/usr/bin/env python3
"""Include expression resolution: __DIR__ / __FILE__ / dirname(...) forms, on a temporary repository."""
import os, sys, tempfile
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'reference'))
import inject

root = os.path.realpath(tempfile.mkdtemp())
for f in ('batch/sub/job.php', 'batch/x.php', 'batch/sub/y.php', 'batch/lib/z.php', 'a.php', 'batch/b/1.php'):
    os.makedirs(os.path.dirname(os.path.join(root, f)), exist_ok=True)
    open(os.path.join(root, f), 'w').write('<?php\n')
job = os.path.join(root, 'batch/sub/job.php')

def exact(line):
    (_, _, ex, pats), = inject.scan_line(job, line, {}, root)
    return sorted(os.path.relpath(p, root) for p, _ in ex), sorted(os.path.relpath(p, root) for p, _ in pats)

cases = [
    ("require_once dirname(__FILE__) . '/../x.php';", (['batch/x.php'], [])),
    ("include(__DIR__.'/y.php');", (['batch/sub/y.php'], [])),
    ("require dirname(dirname(__FILE__)).'/lib/z.php';", (['batch/lib/z.php'], [])),
    ("require dirname(__DIR__, 2) . '/a.php';", (['a.php'], [])),
    ("require dirname(__FILE__, 3) . '/a.php';", (['a.php'], [])),
    ("include dirname(__FILE__, 2) . \"/b/$n.php\";", ([], ['batch/b/*.php'])),
    ("require __DIR__ . '/../nothing.php';", ([], [])),
]
for line, want in cases:
    got = exact(line)
    assert got == want, (line, got, want)
# go to definition
assert inject.include_paths(job, cases[0][0], 3) == [os.path.join(root, 'batch/x.php')]
print('OK')
