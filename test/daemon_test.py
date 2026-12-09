#!/usr/bin/env python3
"""Daemon test: build in the background, provisional answers while it builds, lookups, the watcher, replacement of an outdated
daemon and the idle exit, on temporary repositories. Needs `cargo build --release`."""
import json, os, subprocess, sys, tempfile, time
here = os.path.dirname(os.path.abspath(__file__))
tmp = tempfile.mkdtemp()
os.environ.update(XDG_RUNTIME_DIR=os.path.join(tmp, 'run'), PHP_INCLUDE_LSP_IDLE='14', PHP_INCLUDE_LSP_POLL='0.5',
                  PHP_INCLUDE_LSP_BUILD_DELAY_MS='150')  # a slow build, so that the test can ask while it is in progress
os.makedirs(os.environ['XDG_RUNTIME_DIR'])
sys.path.insert(0, os.path.join(here, '..', 'bin'))
import daemon_client as c


def make_repo(name, files):
    repo = os.path.join(tmp, name); os.makedirs(repo)
    subprocess.run(['git', '-C', repo, 'init', '-q'], check=True)
    json.dump({'constants': {'ROOT': '.'}}, open(os.path.join(repo, '.intelephense-inject.json'), 'w'))
    for n, text in files.items():
        with open(os.path.join(repo, n), 'w') as f: f.write(text)
    return repo

def until(cond, what, limit=15):
    t = time.time()
    while not cond():
        assert time.time() - t < limit, what
        time.sleep(0.1)

def repo_state(root):
    return [r for r in c.call('ping')['repos'] if r['root'] == root][0]


# ---- provisional answers while the index is being built ----
many = {f'f{i}.php': '<?php\n$v = 1;\n' for i in range(400)}
many['main.php'] = "<?php\n$x = 1;\ninclude ROOT . '/part.php';\n"
many['part.php'] = "<?php\necho $x;\n"
big = make_repo('big', many)
big_part = os.path.join(big, 'part.php')
assert c.call('open', {'folder': big})['roots'] == [big]
until(lambda: repo_state(big)['progress']['total'] > 0, 'the build started')
r = c.call('includers', {'path': big_part})
m = r['meta']
assert m['provisional'] and m['state'] == 'indexing' and m['root'] == big, m
assert 0 <= m['progress']['done'] < m['progress']['total'] == 402, m
# the file asked about is read at once: its own include is there although the build is not done
r = c.call('resolve_include', {'path': os.path.join(big, 'main.php'), 'line': 2})
assert r['meta']['provisional'] and [t['file'] for t in r['includes'][0]['targets']] == [big_part], r
# refine works too, and says that it is provisional
r = c.call('refine', {'path': big_part, 'diagnostics': []})
assert r['meta']['provisional'], r
# once the edges are in, nothing is provisional any more
assert c.call('wait', {'root': big, 'timeout': 30})['ready']
r = c.call('includers', {'path': big_part})
assert not r['meta']['provisional'] and r['meta']['state'] == 'ready' and r['meta']['progress']['done'] == 402, r['meta']
assert [(x['src'], x['label']) for x in r['includers']] == [(os.path.join(big, 'main.php'), 'exact')], r
until(lambda: repo_state(big)['warm'], 'the syntax trees are read in the background')

# ---- lookups ----
repo = make_repo('repo', {'main.php': "<?php\n$x = 1;\ninclude ROOT . '/part.php';\n", 'part.php': "<?php\necho $x;\n"})
part = os.path.join(repo, 'part.php')
assert c.call('open', {'folder': repo})['roots'] == [repo]
assert c.call('wait', {'root': repo, 'timeout': 30})['ready']
r = c.call('classify', {'path': part, 'line': 1, 'name': 'x'})
assert r['kind'] == 'inherited' and r['info'] == {'file': os.path.join(repo, 'main.php'), 'line': 1}, r
r = c.call('variable_origin', {'path': part, 'line': 1, 'name': 'nope'})
assert r['kind'] == 'missing' and r['info'] == 1, r
t = c.call('include_tree', {'path': part, 'depth': 2})['tree']
assert t['included_by']['children'][0]['file'] == os.path.join(repo, 'main.php'), t
try:
    c.call('includers', {'path': '/etc/hostname'}); assert False, 'no mapping file'
except c.DaemonError as e:
    assert e.code == 'no_mapping_file', e

# refine: the diagnostics of a front-end go through one request
def diag(line, name):
    return {'range': {'start': {'line': line, 'character': 5}, 'end': {'line': line, 'character': 7}}, 'severity': 1,
            'code': 'P1008', 'message': f"Undefined variable '${name}'."}
r = c.call('refine', {'path': part, 'diagnostics': [diag(1, 'x'), diag(1, 'nope')]})
assert not r['meta']['provisional'] and r['meta']['root'] == repo
msgs = [d['message'] for d in r['diagnostics']]
assert any('defined via include flow' in m for m in msgs), msgs
assert any('not defined in any of the 1 includers' in m for m in msgs), msgs
assert any(d.get('code') == 'include-index' for d in r['diagnostics']), msgs
assert not any(d.get('code') == 'include-index' for d in c.call('refine', {'path': part, 'diagnostics': [], 'hint': False})['diagnostics'])
# without a mapping file the global-scope P1008 are dropped
plain = os.path.join(tmp, 'plain.php'); open(plain, 'w').write('<?php\n$a = $b;\n')
r = c.call('refine', {'path': plain, 'diagnostics': [diag(1, 'b')]})
assert r['diagnostics'] == [] and r['meta']['state'] == 'no_mapping_file', r

# ---- watcher: edits and new files are picked up without any request telling the daemon ----
def w(name, text):
    with open(os.path.join(repo, name), 'w') as f: f.write(text)
w('other.php', "<?php\ninclude ROOT . '/part.php';\n")
until(lambda: len(c.call('includers', {'path': part})['includers']) == 2, 'new file')
os.unlink(os.path.join(repo, 'other.php'))
until(lambda: len(c.call('includers', {'path': part})['includers']) == 1, 'removed file')

# ---- a client replaces a daemon that was started from an older build ----
pid = c.call('ping')['pid']
os.utime(c.BINARY)
c._checked = False
c.ensure()
assert c.call('ping')['pid'] != pid
assert c.call('wait', {'root': repo, 'timeout': 30})['ready']

# ---- idle exit ----
until(lambda: not os.path.exists(os.path.join(c.runtime_dir(), 'daemon.sock')), 'idle exit', 40)
print('OK')
