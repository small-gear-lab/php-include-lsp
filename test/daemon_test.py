#!/usr/bin/env python3
"""Daemon test: build in the background, provisional answers while it builds, lookups, the watcher, replacement of an outdated
daemon and the idle exit, on temporary repositories. Needs `cargo build --release`."""
import json, os, subprocess, sys, tempfile, time
here = os.path.dirname(os.path.abspath(__file__))
tmp = tempfile.mkdtemp()
os.environ.update(XDG_RUNTIME_DIR=os.path.join(tmp, 'run'), PHP_INCLUDE_LSP_IDLE='14', PHP_INCLUDE_LSP_POLL='0.5',
                  PHP_INCLUDE_LSP_BUILD_DELAY_MS='150')  # a slow build, so that the test can ask while it is in progress
os.makedirs(os.environ['XDG_RUNTIME_DIR'])
import daemon_client as c  # the helper next to this test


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
many['part.php'] = "<?php\necho $x;\n?><script src=\"https://cdn.taboola.com/x.js\"></script>\n"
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
# variable_coverage is provisional too (a context may be missing), and refine drops the global-scope diagnostics, so no warning
r = c.call('variable_coverage', {'path': big_part, 'line': 1, 'name': 'x'})
assert r['meta']['provisional'] and r['meta']['state'] == 'indexing', r['meta']
r = c.call('refine', {'path': big_part, 'diagnostics': [{'range': {'start': {'line': 1, 'character': 5}, 'end': {'line': 1, 'character': 7}}, 'severity': 1, 'code': 'P1008', 'message': "Undefined variable '$x'."}]})
assert r['meta']['provisional'] and r['diagnostics'] == [], r
# the script tags are read from the files that the index lists: while it is built the list is not whole, so the warm-up is not done
# (it was marked done at once, and the questions about tags were answered from nothing for the life of the daemon)
r = c.call('find_js_tags', {'path': big_part, 'query': 'taboola'})
assert r['meta']['provisional'] and not r['meta']['js_warm'], r['meta']
# once the edges are in, nothing is provisional any more
assert c.call('wait', {'root': big, 'timeout': 30})['ready']
r = c.call('find_js_tags', {'path': big_part, 'query': 'TABOOLA'})
assert not r['meta']['provisional'] and r['meta']['js_warm'] and r['count'] == 1 and r['matches'][0]['file'] == 'part.php', r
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

# variable_coverage: the include contexts are compared, where variable_origin / classify stop at the first definition
cov = make_repo('cov', {'a.php': "<?php\n$title = 'a';\ninclude ROOT . '/common.tpl';\n", 'b.php': "<?php\n$title = 'b';\ninclude ROOT . '/common.tpl';\n",
                        'c.php': "<?php\ninclude ROOT . '/common.tpl';\n", 'common.tpl': "<?php\necho $title;\n"})
common = os.path.join(cov, 'common.tpl')
assert c.call('open', {'folder': cov})['roots'] == [cov]
assert c.call('wait', {'root': cov, 'timeout': 30})['ready']
assert c.call('classify', {'path': common, 'line': 1, 'name': 'title'})['kind'] == 'inherited'   # unchanged: one path is enough
r = c.call('variable_coverage', {'path': common, 'line': 1, 'name': 'title'})
assert r['state'] == 'partial' and r['complete'] and not r['truncated'], r
assert r['contexts'] == {'total': 3, 'defined': 2, 'defined_possible': 0, 'undefined': 1, 'undefined_confirmed': 1, 'unknown': 0}, r
assert [(h['file'], h['line']) for h in r['undefined'][0]['hops']] == [(os.path.join(cov, 'c.php'), 1)], r
assert r['undefined'][0]['outcome'] == 'undefined' and r['undefined'][0]['label'] == 'exact', r
assert sorted(x['detail']['file'] for x in r['defined']) == [os.path.join(cov, 'a.php'), os.path.join(cov, 'b.php')], r
assert not r['meta']['provisional']
assert c.call('variable_coverage', {'path': common, 'line': 1, 'name': 'nope'})['state'] == 'none_defined'
try:
    c.call('variable_coverage', {'path': common, 'name': 'title'}); assert False, 'line is required'
except c.DaemonError as e:
    assert e.code == 'bad_request', e
# refine: a gap that is confirmed makes the demoted diagnostic a warning that names the includer
r = c.call('refine', {'path': common, 'diagnostics': [diag(1, 'title')], 'hint': False})
d = r['diagnostics'][0]
assert d['severity'] == 2 and 'defined via include flow' in d['message'], d
assert 'title is defined in 2 of 3 include contexts.' in d['message'] and 'Possibly undefined when included from:\n    c.php:2' in d['message'], d
# every includer defines it: the hint stays a hint
open(os.path.join(cov, 'c.php'), 'w').write("<?php\n$title = 'c';\ninclude ROOT . '/common.tpl';\n")
until(lambda: c.call('variable_coverage', {'path': common, 'line': 1, 'name': 'title'})['state'] == 'all_defined', 'the watcher sees c.php')
d = c.call('refine', {'path': common, 'diagnostics': [diag(1, 'title')], 'hint': False})['diagnostics'][0]
assert d['severity'] == 4 and 'include contexts' not in d['message'], d
# an include with an unknown target before the include is not an undefined route
open(os.path.join(cov, 'c.php'), 'w').write("<?php\ninclude UNMAPPED . '/setup.php';\ninclude ROOT . '/common.tpl';\n")
until(lambda: c.call('variable_coverage', {'path': common, 'line': 1, 'name': 'title'})['contexts']['unknown'], 'the watcher sees c.php again')
r = c.call('variable_coverage', {'path': common, 'line': 1, 'name': 'title'})
assert r['state'] == 'all_defined' and not r['complete'] and r['contexts']['unknown'] == 1, r
assert r['unknown'][0]['detail']['reason'] == 'unresolved_include', r
d = c.call('refine', {'path': common, 'diagnostics': [diag(1, 'title')], 'hint': False})['diagnostics'][0]
assert d['severity'] == 4 and '1 of 3 include contexts could not be analysed: unresolved_include' in d['message'], d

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
