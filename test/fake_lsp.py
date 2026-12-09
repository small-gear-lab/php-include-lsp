#!/usr/bin/env python3
"""A language server that does just enough for the tests of `php-lsp-mcp`: usage `fake_lsp.py LOG [INDEX_SECONDS]` (the index of the workspace `alpha` takes that long).

It writes one JSON line to LOG when it starts (its pid, root and index directory), answers `hover` with its root, and
`workspace/symbol` with `found.php` of its root, `textDocument/references` and `definition` with `found.php` of every workspace folder, so that a test can tell which workspace answered."""
import json, os, sys, threading

args = [a for a in sys.argv[1:] if not a.startswith('-')]      # `--stdio` and the like are not ours
log = args[0] if args else None
folders = []
root = None
storage = None


def read():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.decode().strip()
        if not line:
            break
        name, _, value = line.partition(':')
        if name.lower() == 'content-length':
            length = int(value)
    return json.loads(sys.stdin.buffer.read(length))


lock = threading.Lock()
indexed = True


def send(message):
    body = json.dumps(message).encode()
    with lock:
        sys.stdout.buffer.write(b'Content-Length: %d\r\n\r\n' % len(body) + body)
        sys.stdout.buffer.flush()


def say(text):
    send({'jsonrpc': '2.0', 'method': 'window/logMessage', 'params': {'type': 3, 'message': text}})


def finish():
    global indexed
    indexed = True
    say('Indexer: Indexing finished. 3 of 3 files indexed in 0.0 s.')


def place(base):
    zero = {'line': 0, 'character': 0}
    return {'uri': base + '/found.php', 'range': {'start': zero, 'end': zero}}


def location():
    return place(root)


def everywhere():
    """One place in every workspace folder (and a stub outside them when FAKE_STUB is set), like a symbol that exists in several."""
    extra = [u for u in os.environ.get('FAKE_EXTRA_ROOTS', '').split(',') if u]       # roots that are not workspace folders
    places = [place(f) for f in folders + extra]
    if os.environ.get('FAKE_STUB'):
        places.append({'uri': 'file:///opt/stubs/core.php', 'range': place('')['range']})
    return places


while True:
    message = read()
    if message is None:
        break
    method, ident = message.get('method'), message.get('id')
    if method == 'initialize':
        root = message['params']['rootUri']
        folders = [f['uri'] for f in message['params'].get('workspaceFolders') or []] or [root]
        storage = message['params'].get('initializationOptions', {}).get('storagePath')
        if log:
            with open(log, 'a') as f:
                f.write(json.dumps({'pid': os.getpid(), 'root': root, 'storage': storage}) + '\n')
        send({'jsonrpc': '2.0', 'id': ident, 'result': {'capabilities': {}}})
    elif method == 'initialized':
        delay = float(args[1]) if len(args) > 1 and root.endswith('/alpha') else 0
        if delay:
            # like Intelephense: two lines at the start, nothing while the queue is worked through, one line at the end
            indexed = False
            say('Indexer: Starting whole workspace indexing.')
            say('Indexer: Processing queue. 3 items currently queued.')
            timer = threading.Timer(delay, finish)
            timer.daemon = True
            timer.start()
        else:
            say('Indexing ended')
    elif method == 'workspace/symbol':
        send({'jsonrpc': '2.0', 'id': ident, 'result': [{'name': message['params']['query'], 'kind': 12, 'location': location()}] if indexed else []})
    elif method in ('textDocument/references', 'textDocument/definition'):
        send({'jsonrpc': '2.0', 'id': ident, 'result': everywhere() if indexed else []})
    elif method == 'textDocument/hover':
        send({'jsonrpc': '2.0', 'id': ident, 'result': {'contents': {'kind': 'plaintext', 'value': 'root=' + root}}})
    elif method == 'textDocument/documentSymbol':
        send({'jsonrpc': '2.0', 'id': ident, 'result': []})
    elif ident is not None:
        send({'jsonrpc': '2.0', 'id': ident, 'result': None})
