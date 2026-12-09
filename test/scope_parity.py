#!/usr/bin/env python3
"""Print what scope_ts.parse returns for each given file, in the format of the Rust `scope_scan`.

Parity check of the Rust port (crates/php-scope):
  test/scope_parity.py FILE... > py.txt; target/release/scope_scan FILE... > rs.txt; diff py.txt rs.txt
"""
import os, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'reference'))
import scope_ts

for path in sys.argv[1:]:
    try:
        with open(path, 'rb') as f:
            text = f.read().decode('utf-8', errors='replace')
    except OSError:
        continue
    r = scope_ts.parse(text)
    for sid, a, b in r['scopes']:
        print('%s|S|%d|%d|%d' % (path, sid, a, b))
    for (sc, name), row in sorted(r['defs'].items()):
        print('%s|D|%d|%s|%d' % (path, sc, name, row))
    for row, col, sc in r['includes']:
        print('%s|I|%d|%d|%d' % (path, row, col, sc))
