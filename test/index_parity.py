#!/usr/bin/env python3
"""Print what bin/index.py computes for a repository, in the format of the Rust `index_probe`.

Parity check of the Rust port (crates/include-index):
  test/index_parity.py ROOT > py.txt; target/release/index_probe ROOT > rs.txt; diff py.txt rs.txt
"""
import os, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'reference'))
import index, scope_ts

def flow(r):
    kind, val = r
    if val is None:
        return '%s|-' % kind
    if isinstance(val, tuple):
        return '%s|%s:%d' % (kind, val[0], val[1])
    return '%s|%d' % (kind, val)

def walk(node, which, depth, path):
    print('T|%s|%s|%d|%s|%s|%s|%d' % (path, which, depth, node['file'], node['label'] or '-', '-' if node['line'] is None else node['line'], node['more']))
    for c in node['children']:
        walk(c, which, depth + 1, path)

root = os.path.realpath(sys.argv[1])
ix = index.Index(root)
ix.build()
files = sorted(ix.list_files())
for n, path in enumerate(files):
    for r in ix.includers_of(path):
        print('A|%s|%s|%d|%d|%s' % (path, r.src, r.inc.line, r.inc.col, r.label))
    for inc in ix.includes_of(path):
        targets, vague = ix.targets_of(inc)
        print('R|%s|%d|%d|%d|%d|%d|%s' % (path, inc.line, inc.col, inc.scope, int(inc.known), int(vague), ','.join('%s|%s' % t for t in targets)))
    if n % 10 == 0:
        for (sc, name), row in sorted(ix.get_parse(path)['defs'].items()):
            print('O|%s|%d|%s|%s' % (path, row, name, flow(ix.origin(path, row, name))))
            print('C|%s|%d|%s|%s' % (path, row, name, flow(ix.classify(path, row, name))))
    if n % 50 == 0:
        t = ix.tree(path, 3)
        walk(t['includes'], 'down', 0, path)
        walk(t['included_by'], 'up', 0, path)
