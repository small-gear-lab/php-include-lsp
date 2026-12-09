#!/usr/bin/env python3
"""Daemon test: build in the background, lookups, watcher, version replacement and idle exit, on a temporary repository."""
import json, os, subprocess, sys, tempfile, time
here = os.path.dirname(os.path.abspath(__file__))
tmp = tempfile.mkdtemp()
os.environ.update(XDG_RUNTIME_DIR=os.path.join(tmp, 'run'), PHP_INCLUDE_LSP_IDLE='12', PHP_INCLUDE_LSP_POLL='0.5')
os.makedirs(os.environ['XDG_RUNTIME_DIR'])
sys.path.insert(0, os.path.join(here, '..', 'bin'))
import daemon_client as c, daemon

# the parser is shared between the background parse and request threads: concurrent parses must agree
import threading, index as incindex
text = "<?php\nfunction f($a) { $b = $a; include 'x.php'; }\n$y = 1;\ninclude 'z.php';\n" * 20
want = incindex.scope.parse(text); bad = []
def hammer():
    for _ in range(100):
        if incindex.scope.parse(text) != want: bad.append(1)
ts = [threading.Thread(target=hammer) for _ in range(4)]
[t.start() for t in ts]; [t.join() for t in ts]
assert not bad, 'concurrent parses disagree'

repo = os.path.join(tmp, 'repo'); os.makedirs(repo)
subprocess.run(['git', '-C', repo, 'init', '-q'], check=True)
json.dump({'constants': {'ROOT': '.'}}, open(os.path.join(repo, '.intelephense-inject.json'), 'w'))
def w(name, text):
    with open(os.path.join(repo, name), 'w') as f: f.write(text)
w('main.php', "<?php\n$x = 1;\ninclude ROOT . '/part.php';\n")
w('part.php', "<?php\necho $x;\n")
part = os.path.join(repo, 'part.php')

def until(cond, what, limit=15):
    t = time.time()
    while not cond():
        assert time.time() - t < limit, what
        time.sleep(0.2)

assert c.call('open', {'folder': repo})['roots'] == [repo]
assert c.call('wait', {'root': repo, 'timeout': 30})['ready']
r = c.call('includers', {'path': part})
assert [(x['src'], x['label']) for x in r['includers']] == [(os.path.join(repo, 'main.php'), 'exact')], r
r = c.call('classify', {'path': part, 'line': 1, 'name': 'x'})
assert r['kind'] == 'inherited', r
until(lambda: c.call('ping')['roots'][0]['parsed_all'], 'background parse')

# refine: the diagnostics of a front-end go through one request
def diag(line, name):
    return {'range': {'start': {'line': line, 'character': 5}, 'end': {'line': line, 'character': 7}}, 'severity': 1,
            'code': 'P1008', 'message': f"Undefined variable '${name}'."}
r = c.call('refine', {'path': part, 'diagnostics': [diag(1, 'x'), diag(1, 'nope')]})
assert r['ready'] and r['root'] == repo
msgs = [d['message'] for d in r['diagnostics']]
assert any('defined via include flow' in m for m in msgs), msgs
assert any(d.get('code') == 'include-index' for d in r['diagnostics']), msgs
assert not any(d.get('code') == 'include-index' for d in c.call('refine', {'path': part, 'diagnostics': [], 'hint': False})['diagnostics'])

# watcher: edits and new files are picked up without any request telling the daemon
w('other.php', "<?php\ninclude ROOT . '/part.php';\n")
until(lambda: len(c.call('includers', {'path': part})['includers']) == 2, 'new file')
os.unlink(os.path.join(repo, 'other.php'))
until(lambda: len(c.call('includers', {'path': part})['includers']) == 1, 'removed file')

# a client replaces a daemon that runs outdated code
pid = c.call('ping')['pid']
os.utime(os.path.join(here, '..', 'bin', 'daemon.py'))
c._checked = False
c.ensure()
assert c.call('ping')['pid'] != pid
assert c.call('wait', {'root': repo, 'timeout': 30})['ready']

# idle exit
until(lambda: not os.path.exists(os.path.join(daemon.runtime_dir(), 'daemon.sock')), 'idle exit', 40)
print('OK')
