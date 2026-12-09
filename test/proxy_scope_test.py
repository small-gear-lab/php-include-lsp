#!/usr/bin/env python3
"""The LSP proxy with several workspace folders, against a fake language server (`fake_lsp.py`: no Intelephense, no daemon).

Intelephense treats the folders as one workspace, so a symbol that exists in two of them is listed with the places of both. The
proxy limits the answers to references / definition to the folder of the file that was asked about, keeps what lies in no folder
(a stub), and follows `workspace/didChangeWorkspaceFolders`."""
import json, os, subprocess, tempfile

here = os.path.dirname(os.path.abspath(__file__))
BIN = os.path.join(here, '..', 'target', 'release', 'php-include-lsp')
tmp = tempfile.mkdtemp()
alpha, beta, outside = (os.path.join(tmp, name) for name in ('alpha', 'beta', 'outside'))
for root in (alpha, beta, outside):
    os.makedirs(root)
    open(os.path.join(root, 'x.php'), 'w').write('<?php\n')
plugin = os.path.join(tmp, 'plugin')
os.makedirs(plugin)
json.dump({'scopeInheritance': {'enabled': False}}, open(os.path.join(plugin, 'proxy.json'), 'w'))   # no daemon
json.dump({}, open(os.path.join(plugin, '.lsp.json'), 'w'))
env = dict(os.environ, INTELEPHENSE_BIN=os.path.join(here, 'fake_lsp.py'), CLAUDE_PLUGIN_ROOT=plugin, FAKE_STUB='1', HOME=tmp)
p = subprocess.Popen([BIN, '--stdio'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env)
n = [0]
STUB = 'file:///opt/stubs/core.php'


def uri(path):
    return 'file://' + path


def send(message):
    body = json.dumps(message).encode()
    p.stdin.write(b'Content-Length: %d\r\n\r\n' % len(body) + body)
    p.stdin.flush()


def recv():
    length = None
    while True:
        line = p.stdout.readline().decode().strip()
        if not line:
            break
        name, _, value = line.partition(':')
        if name.lower() == 'content-length':
            length = int(value)
    return json.loads(p.stdout.read(length))


def call(method, params):
    n[0] += 1
    send({'jsonrpc': '2.0', 'id': n[0], 'method': method, 'params': params})
    while True:
        message = recv()
        if message.get('id') == n[0] and 'method' not in message:      # the notifications of the server come first
            return message['result']


def notify(method, params):
    send({'jsonrpc': '2.0', 'method': method, 'params': params})


def places(method, path):
    result = call(method, {'textDocument': {'uri': uri(path)}, 'position': {'line': 0, 'character': 1}, 'context': {'includeDeclaration': True}})
    return sorted(item['uri'] for item in result)


def folder_event(added=(), removed=()):
    notify('workspace/didChangeWorkspaceFolders', {'event': {
        'added': [{'uri': uri(d), 'name': os.path.basename(d)} for d in added],
        'removed': [{'uri': uri(d), 'name': os.path.basename(d)} for d in removed]}})


ALPHA, BETA = uri(alpha) + '/found.php', uri(beta) + '/found.php'
call('initialize', {'processId': None, 'rootUri': uri(alpha), 'capabilities': {},
                    'workspaceFolders': [{'uri': uri(alpha), 'name': 'alpha'}, {'uri': uri(beta), 'name': 'beta'}]})
notify('initialized', {})

# a file of one folder: the places of that folder (and the stub); the other folder's are dropped
for method in ('textDocument/references', 'textDocument/definition'):
    assert places(method, os.path.join(alpha, 'x.php')) == sorted([ALPHA, STUB]), method
    assert places(method, os.path.join(beta, 'x.php')) == sorted([BETA, STUB]), method
# a file of no folder: everything the server says
assert places('textDocument/references', os.path.join(outside, 'x.php')) == sorted([ALPHA, BETA, STUB])

# with one folder left there is nothing to tell apart: the answer is not touched
folder_event(removed=[beta])
assert places('textDocument/references', os.path.join(alpha, 'x.php')) == sorted([ALPHA, BETA, STUB])
folder_event(added=[beta])
assert places('textDocument/references', os.path.join(alpha, 'x.php')) == sorted([ALPHA, STUB])
assert places('textDocument/references', os.path.join(beta, 'x.php')) == sorted([BETA, STUB])

call('shutdown', None)
notify('exit', None)
p.stdin.close()
p.wait(timeout=10)

# the repositories are told apart by their mapping files, whatever the workspace folders are: Claude Code passes only the folder it
# was started in, and the other repository is only seen because a file of it is opened
gamma, delta = os.path.join(tmp, 'gamma'), os.path.join(tmp, 'delta')
for root in (gamma, delta):
    os.makedirs(os.path.join(root, 'src'))
    open(os.path.join(root, 'src', 'x.php'), 'w').write('<?php\n')
    json.dump({'constants': {}}, open(os.path.join(root, '.intelephense-inject.json'), 'w'))
env['FAKE_EXTRA_ROOTS'] = uri(delta)
p = subprocess.Popen([BIN, '--stdio'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env)
n[0] = 0
call('initialize', {'processId': None, 'rootUri': uri(gamma), 'capabilities': {},
                    'workspaceFolders': [{'uri': uri(gamma), 'name': 'gamma'}]})
notify('initialized', {})
GAMMA, DELTA = uri(gamma) + '/found.php', uri(delta) + '/found.php'
assert places('textDocument/references', os.path.join(gamma, 'src', 'x.php')) == sorted([GAMMA, STUB])
assert places('textDocument/references', os.path.join(delta, 'src', 'x.php')) == sorted([DELTA, STUB])
assert places('textDocument/definition', os.path.join(delta, 'src', 'x.php')) == sorted([DELTA, STUB])
call('shutdown', None)
notify('exit', None)
p.stdin.close()
p.wait(timeout=10)
print('OK')
