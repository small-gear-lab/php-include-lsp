#!/usr/bin/env python3
"""Smoke test: start the server over LSP and try the licence, indexing, symbol search and reference search.
usage: smoke.py <workspace root> <file> <line (1-based)> <column (1-based)> <symbol name>
example: smoke.py ~/src/example-site/webroot modules/logic.php 120 10 calculate_total
The config comes from $CLAUDE_PLUGIN_ROOT/.lsp.json (default ~/.config/php-include-lsp/.lsp.json)."""
import json, os, subprocess, sys, threading, time, queue
root, rel, line, col, sym = os.path.realpath(os.path.expanduser(sys.argv[1])), sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), sys.argv[5]
cfg = next(iter(json.load(open(os.path.join(os.environ.get('CLAUDE_PLUGIN_ROOT') or os.path.expanduser('~/.config/php-include-lsp'), '.lsp.json'))).values()))
proc = subprocess.Popen([cfg['command']] + cfg['args'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
inbox = queue.Queue(); nid = [0]
def reader():
    f = proc.stdout
    while True:
        length = None
        while True:
            h = f.readline()
            if not h: inbox.put(None); return
            h = h.strip()
            if not h: break
            if h.lower().startswith(b'content-length:'): length = int(h.split(b':')[1])
        inbox.put(json.loads(f.read(length)))
threading.Thread(target=reader, daemon=True).start()
def send(msg):
    b = json.dumps(msg).encode(); proc.stdin.write(b'Content-Length: %d\r\n\r\n' % len(b) + b); proc.stdin.flush()
def request(method, params, timeout=300):
    nid[0] += 1; i = nid[0]; send({'jsonrpc': '2.0', 'id': i, 'method': method, 'params': params})
    end = time.time() + timeout
    while time.time() < end:
        try: m = inbox.get(timeout=1)
        except queue.Empty: continue
        if m is None: raise SystemExit('the server exited')
        handle(m)
        if m.get('id') == i and 'method' not in m: return m
    raise SystemExit(f'{method} timed out')
progress = {}
def handle(m):
    if 'method' in m and 'id' in m:  # a request from the server to the client
        res = None
        if m['method'] == 'workspace/configuration':
            # With NO_PULL=1, configuration requests from the server are not answered (reproduces Claude Code, which does not answer them)
            res = [None for it in m['params']['items']] if os.environ.get('NO_PULL') else [cfg['settings'].get('intelephense') if it.get('section') == 'intelephense' else None for it in m['params']['items']]
        send({'jsonrpc': '2.0', 'id': m['id'], 'result': res})
    elif m.get('method') == '$/progress':
        v = m['params']['value']; progress[m['params']['token']] = v.get('kind'); 
        if v.get('title') or v.get('message'): print('  progress:', v.get('kind'), v.get('title') or '', v.get('message') or '', flush=True)
t0 = time.time()
r = request('initialize', {'processId': os.getpid(), 'rootUri': 'file://' + root, 'workspaceFolders': [{'uri': 'file://' + root, 'name': 'ws'}],
    'initializationOptions': cfg['initializationOptions'],
    'capabilities': {'window': {'workDoneProgress': True}, 'workspace': {'configuration': True, 'workspaceFolders': True, 'symbol': {}},
                     'textDocument': {'references': {}, 'definition': {}, 'callHierarchy': {}, 'documentSymbol': {}}}})
caps = r['result']['capabilities']
print('features enabled by the licence (paid):', {k: bool(caps.get(k)) for k in ('implementationProvider', 'renameProvider', 'declarationProvider', 'typeDefinitionProvider')})
send({'jsonrpc': '2.0', 'method': 'initialized', 'params': {}})
send({'jsonrpc': '2.0', 'method': 'workspace/didChangeConfiguration', 'params': {'settings': cfg['settings']}})
# wait for indexing (until the progress notifications stop)
quiet_since = time.time(); idx_end = time.time() + 280
while time.time() < idx_end:
    try: m = inbox.get(timeout=2); handle(m); quiet_since = time.time()
    except queue.Empty:
        if time.time() - quiet_since > 8 and progress and all(v == 'end' for v in progress.values()): break
        if time.time() - quiet_since > 40: break
print(f'indexing took {time.time()-t0:.0f}s')
path = os.path.join(root, rel); text = open(path, encoding='utf-8', errors='replace').read()
uri = 'file://' + path
send({'jsonrpc': '2.0', 'method': 'textDocument/didOpen', 'params': {'textDocument': {'uri': uri, 'languageId': 'php', 'version': 1, 'text': text}}})
t1 = time.time(); r = request('workspace/symbol', {'query': sym}); res = r.get('result') or []
print(f'workspace/symbol "{sym}": {len(res)} ({time.time()-t1:.1f}s)', [(s["name"], s["location"]["uri"].split("/")[-1]) for s in res[:3]])
t1 = time.time(); r = request('textDocument/references', {'textDocument': {'uri': uri}, 'position': {'line': line - 1, 'character': col - 1}, 'context': {'includeDeclaration': True}}); res = r.get('result') or []
print(f'references: {len(res)} ({time.time()-t1:.1f}s)'); 
for x in res[:12]: print('  ', x['uri'].replace('file://' + root, ''), x['range']['start']['line'] + 1)
request('shutdown', None, 30); send({'jsonrpc': '2.0', 'method': 'exit'}); proc.terminate()
