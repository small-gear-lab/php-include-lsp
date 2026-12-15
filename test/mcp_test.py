#!/usr/bin/env python3
"""MCP server test: drive `php-include-lsp mcp` over stdio against a temporary repository."""
import json, os, subprocess, sys, tempfile
here = os.path.dirname(os.path.abspath(__file__))
BIN = os.path.join(here, '..', 'target', 'release', 'php-include-lsp')
tmp = tempfile.mkdtemp()
env = dict(os.environ, XDG_RUNTIME_DIR=os.path.join(tmp, 'run'), PHP_INCLUDE_LSP_POLL='0.5', PHP_INCLUDE_LSP_IDLE='20',
           PHP_INCLUDE_LSP_BUILD_DELAY_MS='300', PHP_INCLUDE_LSP_READY_WAIT='1')  # a slow build, to see a provisional answer
os.makedirs(env['XDG_RUNTIME_DIR'])
repo = os.path.join(tmp, 'repo'); os.makedirs(repo)
subprocess.run(['git', '-C', repo, 'init', '-q'], check=True)
json.dump({'constants': {'ROOT': '.'}}, open(os.path.join(repo, '.intelephense-inject.json'), 'w'))
def w(name, text):
    with open(os.path.join(repo, name), 'w') as f: f.write(text)
w('main.php', "<?php\n$x = 1;\ninclude ROOT . '/part.php';\n")
w('part.php', "<?php\necho $x;\ninclude ROOT . '/leaf.php';\n")
w('leaf.php', "<?php\necho $x, $nope;\n")
w('other.php', "<?php\ninclude ROOT . '/part.php';\n")   # includes part.php without setting $x
# a page with script tags: index.php includes head.tpl, which loads js/lib.js and has an inline script
os.makedirs(os.path.join(repo, 'js'))
w('index.php', "<?php\ninclude ROOT . '/head.tpl';\n")
w('head.tpl', "<script src=\"/js/lib.js\"></script>\n<script>var inline_value = 1;</script>\n<script src=\"/js/missing.js\"></script>\n<script src=\"../js/rel.js\"></script>\n<script src=\"<?= $_item['key'] ?>/x.js\"></script>\n")
w('js/lib.js', "function lib() {}\n")
w('js/unused.js', "function unused() {}\n")

p = subprocess.Popen([BIN, 'mcp'], cwd=repo, env=env,
                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
n = [0]
INIT = {'protocolVersion': '2025-06-18', 'capabilities': {}, 'clientInfo': {'name': 'test', 'version': '0'}}
def rpc(method, params=None):
    n[0] += 1
    p.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': n[0], 'method': method, 'params': params or {}}) + '\n'); p.stdin.flush()
    r = json.loads(p.stdout.readline()); assert r['id'] == n[0], r
    return r
def hello():
    r = rpc('initialize', INIT)
    p.stdin.write(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/initialized'}) + '\n'); p.stdin.flush()
    return r
def tool(tool_name, **args):
    r = rpc('tools/call', {"name": tool_name, "arguments": args})['result']
    return r['isError'], r['content'][0]['text']

assert hello()['result']['serverInfo']['name'] == 'php-include-lsp'
assert sorted(t['name'] for t in rpc('tools/list')['result']['tools']) == ['find_js_tags', 'include_tree', 'js_tags', 'page_scripts', 'pages_of', 'resolve_include', 'variable_coverage', 'variable_origin', 'who_includes', 'who_loads_js']
err, t = tool('who_includes', file='part.php'); assert not err and 'exact     main.php:3' in t, t
err, t = tool('resolve_include', file='main.php', line=3); assert not err and 'part.php' in t, t
err, t = tool('variable_origin', file='leaf.php', line=2, name='$x'); assert 'main.php:2' in t and 'exact include edges' in t, t
err, t = tool('variable_origin', file='leaf.php', line=2, name='nope'); assert 'not defined in any' in t, t
# variable_origin stops at the first definition; variable_coverage compares the include contexts
err, t = tool('variable_coverage', file='leaf.php', line=2, name='$x')
assert not err and 'defined in 1 of 2 include contexts' in t and 'other.php:2 via part.php:3' in t and 'main.php:3 via part.php:3' in t, t
err, t = tool('variable_coverage', file='leaf.php', line=2, name='nope')
assert not err and 'not defined in any of the 2 analysed' in t and 'main.php:3 via part.php:3' in t, t
err, t = tool('variable_coverage', file='main.php', line=2, name='nope')
assert not err and 'nothing includes this file' in t, t
err, t = tool('variable_coverage', file='leaf.php', line=0, name='x'); assert err and '1-based' in t, t
# the script tags: what a file loads, who loads a script, the scripts of a page
err, t = tool('js_tags', file='head.tpl')
assert not err and '5 tag(s) in head.tpl' in t and '1 page(s): index.php' in t, t
# a URL that is not resolved says why: a relative URL depends on the page, a variable has no value
assert 'unresolved' in t and '<relative_url: ../js/rel.js>' in t and "<unknown_variable: $_item['key']>" in t, t
assert 'tpl_script_tag' in t and '-> js/lib.js' in t and 'exists' in t and 'inline_script' in t and 'missing' in t, t
err, t = tool('js_tags', file='main.php'); assert not err and 'No script or link tags' in t, t
err, t = tool('who_loads_js', file='js/lib.js')
assert not err and 'is loaded from 1 place(s), on 1 page(s): index.php' in t and 'head.tpl:1' in t and 'tpl_script_tag' in t, t
err, t = tool('who_loads_js', file='js/unused.js'); assert not err and 'Nothing loads js/unused.js' in t, t
# where the tags that say something are: by a URL, and by the global of an inline script
err, t = tool('find_js_tags', file='head.tpl', query='LIB.JS'); assert not err and '1 tag(s) match "LIB.JS"' in t and 'head.tpl:1' in t, t
err, t = tool('find_js_tags', file='head.tpl', query='inline_value'); assert not err and 'global=inline_value' in t and 'inline_script' in t, t
err, t = tool('find_js_tags', file='head.tpl', query='nothing-like-this'); assert not err and 'No tag matches' in t, t
err, t = tool('find_js_tags', **{'file': 'head.tpl', 'query': 'lib.js', 'class': 'third-party'}); assert not err and 'No tag matches' in t and 'class third-party' in t, t
# the pages of a template, all of them, and the filters
err, t = tool('pages_of', file='head.tpl'); assert not err and 'head.tpl: 1 page(s)' in t and '  index.php' in t and 'cursor' not in t, t
err, t = tool('pages_of', file='head.tpl', contains='NOPE'); assert not err and '0 match the filter' in t, t
err, t = tool('pages_of', file='head.tpl', cursor='index.php'); assert not err and '0 listed' in t, t
err, t = tool('page_scripts', file='index.php')
assert not err and 'Page index.php' in t and '  js/lib.js' in t and '  head.tpl' in t and 'branches of an `if`' in t, t
err, t = tool('include_tree', file='part.php', depth=2); assert 'leaf.php:3' in t and 'main.php:3' in t, t
err, t = tool('who_includes', file='/etc/hostname'); assert err and 'intelephense-inject' in t, t
err, t = tool('variable_origin', file='leaf.php', line=0, name='x'); assert err and '1-based' in t, t
p.stdin.close(); p.wait(timeout=10)

# a repository that takes a while to index: the first answer is provisional, and a later one is not
import time
big = os.path.join(tmp, 'big'); os.makedirs(big)
subprocess.run(['git', '-C', big, 'init', '-q'], check=True)
json.dump({'constants': {'ROOT': '.'}}, open(os.path.join(big, '.intelephense-inject.json'), 'w'))
for i in range(400):
    open(os.path.join(big, f'f{i}.php'), 'w').write('<?php\n$v = 1;\n')
open(os.path.join(big, 'main.php'), 'w').write("<?php\ninclude ROOT . '/part.php';\n")
open(os.path.join(big, 'part.php'), 'w').write("<?php\n")
p = subprocess.Popen([BIN, 'mcp'], cwd=big, env=env,
                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
n[0] = 0
hello()
err, t = tool('who_includes', file='part.php')
assert not err and 'provisional' in t and 'files read' in t, t
t0 = time.time()
while True:
    err, t = tool('who_includes', file='part.php')
    if 'provisional' not in t:
        break
    assert time.time() - t0 < 20, 'the answer stays provisional'
assert not err and 'exact     main.php:2' in t, t
p.stdin.close(); p.wait(timeout=10)
subprocess.run([BIN, 'help'], check=True, stdout=subprocess.DEVNULL)
os.environ.update(env)
import daemon_client as c
# the pages a file belongs to (the proxy of the JavaScript language server asks for them)
r = c.call('js_entries', {'path': os.path.join(repo, 'head.tpl')}); assert r['entries'] == ['index.php'], r
r = c.call('js_entries', {'path': os.path.join(repo, 'js/lib.js')}); assert r['entries'] == ['index.php'], r
c.call('shutdown')
print('OK')
