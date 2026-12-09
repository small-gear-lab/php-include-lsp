#!/usr/bin/env python3
"""Print what inject.scan_line returns for every include line of the given files, in the format of the Rust `inject-scan`.

Parity check of the Rust port (crates/include-resolver):
  test/inject_parity.py FILE... > py.txt; target/release/inject-scan FILE... > rs.txt; diff py.txt rs.txt
"""
import os, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'reference'))
import inject

for path in sys.argv[1:]:
    try:
        with open(path, 'rb') as f:
            text = f.read().decode('utf-8', errors='replace')
    except OSError:
        continue
    root, consts, wrappers = inject.config_for(path)
    for number, line in enumerate(text.split('\n')):
        line = line.rstrip('\r')
        if 'include' not in line and 'require' not in line:
            continue
        for start, end, exact, patterns in inject.scan_line(path, line, consts, root, wrappers):
            fmt = lambda items: ','.join('%s|%s' % (p, l) for p, l in items)
            print('%s:%d:%d:%d:E[%s]:P[%s]' % (path, number, start, end, fmt(exact), fmt(patterns)))
