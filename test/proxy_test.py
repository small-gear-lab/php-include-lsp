#!/usr/bin/env python3
"""LSP proxy test: what the proxy answers itself (go to definition on an include statement, the includers of a file at line 1,
column 1) and what it passes through, on a real repository with a real Intelephense.
usage: proxy_test.py <plugin dir with .lsp.json and proxy.json> <scenario.json>
The scenario names the repository and the files to ask about (so that nothing of a particular repository is in this script):

  {
    "root": "/path/to/the/workspace",
    "include": {"file": "a.php", "contains": ["ROOT_PATH", "check.php"], "expect": ["check.php"]},
    "call": {"file": "a.php", "contains": "someFunction(", "character": 11, "expect_definition": ["lib/some.php"], "min_references": 100},
    "includers": {"file": "tpl/x.tpl", "expect_count": 3}
  }

  include    a file with an include statement that the mapping file resolves: "contains" are strings that the line has;
             "expect" (optional) are the files it is expected to resolve to, relative to the root
  call       a function call that Intelephense answers: "character" is the column to ask at (0-based); "expect_definition"
             (optional) and "min_references" (optional) are what is expected
  includers  a file that other files include: "expect_count" (optional) is the number of include statements expected
Paths are relative to "root". The output is deterministic: run it with two proxies and diff the outputs."""
import json, os, queue, subprocess, sys, threading, time
plugin, scenario = os.path.realpath(sys.argv[1]), json.load(open(sys.argv[2]))
root = os.path.realpath(scenario['root'])
cfg = next(iter(json.load(open(os.path.join(plugin, '.lsp.json'))).values()))
env = dict(os.environ, CLAUDE_PLUGIN_ROOT=plugin)
proc = subprocess.Popen([cfg['command']] + cfg['args'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env)
inbox = queue.Queue()
def reader():
    f = proc.stdout
    while True:
        n = None
        while True:
            h = f.readline()
            if not h: inbox.put(None); return
            h = h.strip()
            if not h: break
            if h.lower().startswith(b'content-length:'): n = int(h.split(b':')[1])
        inbox.put(json.loads(f.read(n)))
threading.Thread(target=reader, daemon=True).start()
def send(m):
    b = json.dumps(m).encode(); proc.stdin.write(b'Content-Length: %d\r\n\r\n' % len(b) + b); proc.stdin.flush()
nid = [0]
def request(method, params, timeout=180):
    nid[0] += 1; i = nid[0]; send({'jsonrpc': '2.0', 'id': i, 'method': method, 'params': params})
    end = time.time() + timeout
    while time.time() < end:
        try: m = inbox.get(timeout=1)
        except queue.Empty: continue
        if m is None: raise SystemExit('the proxy exited')
        if 'method' in m and 'id' in m: send({'jsonrpc': '2.0', 'id': m['id'], 'result': None}); continue
        if m.get('id') == i and 'method' not in m: return m
    raise SystemExit(f'{method} timed out')
def rel(uri): return uri.replace('file://', '').replace(root, '').lstrip('/')
def lines_of(rel_path): return open(os.path.join(root, rel_path), encoding='utf-8', errors='replace').read().split('\n')
def line_with(rel_path, *needles):
    return next(i for i, l in enumerate(lines_of(rel_path)) if all(n in l for n in needles))
def check(what, got, want):
    if want is not None and got != sorted(want):
        raise SystemExit(f'{what}: expected {sorted(want)}, got {got}')

r = request('initialize', {'processId': os.getpid(), 'rootUri': 'file://' + root, 'workspaceFolders': [{'uri': 'file://' + root, 'name': 'ws'}],
    'initializationOptions': cfg['initializationOptions'],
    'capabilities': {'window': {'workDoneProgress': True}, 'workspace': {'configuration': True}, 'textDocument': {'definition': {}, 'references': {}}}})
print('initialize: ok' if 'capabilities' in r['result'] else 'initialize: failed')
send({'jsonrpc': '2.0', 'method': 'initialized', 'params': {}})
send({'jsonrpc': '2.0', 'method': 'workspace/didChangeConfiguration', 'params': {'settings': cfg['settings']}})

def open_doc(rel_path):
    path = os.path.join(root, rel_path)
    send({'jsonrpc': '2.0', 'method': 'textDocument/didOpen', 'params': {'textDocument': {'uri': 'file://' + path, 'languageId': 'php', 'version': 1, 'text': open(path, encoding='utf-8', errors='replace').read()}}})
    return 'file://' + path

# go to definition on an include statement: answered by the proxy with the mapping file
inc = scenario['include']
doc = open_doc(inc['file'])
line = line_with(inc['file'], *inc['contains'])
for col in (0, 12):
    r = request('textDocument/definition', {'textDocument': {'uri': doc}, 'position': {'line': line, 'character': col}})
    got = sorted(rel(x['uri']) for x in (r.get('result') or []))
    print('definition on the include (col %d):' % col, got)
    check('definition on the include', got, inc.get('expect'))
# a position that is not on an include statement goes to Intelephense
call = scenario['call']
call_doc = open_doc(call['file'])
call_pos = {'line': line_with(call['file'], call['contains']), 'character': call['character']}
r = request('textDocument/definition', {'textDocument': {'uri': call_doc}, 'position': call_pos})
got = sorted(rel(x['uri']) for x in (r.get('result') or []))
print('definition on a function call (Intelephense):', got)
check('definition on a function call', got, call.get('expect_definition'))

# findReferences at line 1, column 1: the includers (the proxy asks the daemon); elsewhere it is Intelephense's own answer
who = scenario['includers']
r = request('textDocument/references', {'textDocument': {'uri': 'file://' + os.path.join(root, who['file'])}, 'position': {'line': 0, 'character': 0}, 'context': {'includeDeclaration': True}})
locs = r.get('result') or []
print('includers of %s:' % os.path.basename(who['file']), len(locs), sorted({rel(x['uri']) for x in locs}))
if 'expect_count' in who and len(locs) != who['expect_count']:
    raise SystemExit(f"includers: expected {who['expect_count']}, got {len(locs)}")
r = request('textDocument/references', {'textDocument': {'uri': call_doc}, 'position': call_pos, 'context': {'includeDeclaration': True}})
n = len(r.get('result') or [])
print('references of the call (Intelephense):', n >= call.get('min_references', 1))
if n < call.get('min_references', 1):
    raise SystemExit(f"references: expected at least {call['min_references']}, got {n}")

request('shutdown', None, 30); send({'jsonrpc': '2.0', 'method': 'exit'})
try: proc.wait(timeout=15); print('exit code:', proc.returncode)
except subprocess.TimeoutExpired: proc.terminate(); print('exit: had to terminate')
