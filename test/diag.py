#!/usr/bin/env python3
"""Count the diagnostics Intelephense reports when files are opened, per code (for tuning the settings).
usage: diag.py <workspace root> <file>...   (the config is $CLAUDE_PLUGIN_ROOT/.lsp.json, default ~/.config/php-include-lsp/.lsp.json)
Runs through the proxy (bin/php-include-lsp), which answers configuration requests, like Claude Code does."""
import collections, json, os, queue, subprocess, sys, threading, time
root = os.path.realpath(os.path.expanduser(sys.argv[1])); files = sys.argv[2:]
cfgpath = os.path.join(os.environ.get('CLAUDE_PLUGIN_ROOT') or os.path.expanduser('~/.config/php-include-lsp'), '.lsp.json')
cfg = next(iter(json.load(open(cfgpath)).values()))
env = dict(os.environ, CLAUDE_PLUGIN_ROOT=os.path.dirname(cfgpath))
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
diags = {}
def pump(timeout):
    end = time.time() + timeout
    while time.time() < end:
        try: m = inbox.get(timeout=0.5)
        except queue.Empty: continue
        if m is None: return
        if 'method' in m and 'id' in m: send({'jsonrpc': '2.0', 'id': m['id'], 'result': None})
        elif m.get('method') == 'textDocument/publishDiagnostics': diags[m['params']['uri']] = m['params']['diagnostics']
send({'jsonrpc': '2.0', 'id': 1, 'method': 'initialize', 'params': {'processId': os.getpid(), 'rootUri': 'file://' + root,
    'workspaceFolders': [{'uri': 'file://' + root, 'name': 'ws'}], 'initializationOptions': cfg['initializationOptions'],
    'capabilities': {'window': {'workDoneProgress': True}, 'workspace': {'configuration': True}, 'textDocument': {'publishDiagnostics': {}}}}})
pump(5); send({'jsonrpc': '2.0', 'method': 'initialized', 'params': {}})
send({'jsonrpc': '2.0', 'method': 'workspace/didChangeConfiguration', 'params': {'settings': cfg['settings']}})
pump(25)  # indexing
for rel in files:
    path = os.path.join(root, rel); uri = 'file://' + path
    send({'jsonrpc': '2.0', 'method': 'textDocument/didOpen', 'params': {'textDocument': {'uri': uri, 'languageId': 'php', 'version': 1, 'text': open(path, encoding='utf-8', errors='replace').read()}}})
pump(15)
sev = {1: 'error', 2: 'warning', 3: 'info', 4: 'hint'}
for rel in files:
    d = diags.get('file://' + os.path.join(root, rel), [])
    c = collections.Counter((x.get('code'), sev.get(x.get('severity'))) for x in d)
    print(f'== {rel}: {len(d)}'); [print(f'   {k[0]} {k[1]:8s} {v}') for k, v in sorted(c.items(), key=lambda kv: -kv[1])]
    if os.environ.get('FULL'):  # with FULL=1, print every diagnostic (line, code, message)
        for x in sorted(d, key=lambda x: x['range']['start']['line']): print(f"   L{x['range']['start']['line']+1}:{x['range']['start']['character']+1} {x.get('code')} {x['message'][:80]}")
    if os.environ.get('SAMPLE'):  # with SAMPLE=1, print one example message per code
        seen = set()
        for x in d:
            if x.get('code') not in seen:
                seen.add(x.get('code')); print(f"   e.g. {x.get('code')} L{x['range']['start']['line']+1}: {x['message'][:90]}")
proc.terminate()
