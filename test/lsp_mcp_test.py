#!/usr/bin/env python3
"""`php-lsp-mcp` with several workspaces, against a fake language server (`fake_lsp.py`; no Intelephense needed):
which workspace answers, the lazy start, a separate index directory for each, and the stop and restart of an idle one."""
import json, os, subprocess, sys, tempfile, time

here = os.path.dirname(os.path.abspath(__file__))
BIN = os.path.join(here, '..', 'target', 'release', 'php-lsp-mcp')
tmp = tempfile.mkdtemp()
log = os.path.join(tmp, 'lsp.log')
storage = os.path.join(tmp, 'storage')
alpha, beta = os.path.join(tmp, 'alpha'), os.path.join(tmp, 'beta')
for root in (alpha, beta):
    os.makedirs(root)
    for name in ('found.php', 'x.php'):
        open(os.path.join(root, name), 'w').write('<?php\nfunction sym() {}\n')
open(os.path.join(beta, 'only_beta.php'), 'w').write('<?php\n')

IDLE = 3
p = subprocess.Popen([BIN, '--workspace', alpha, '--workspace', beta, '--lsp-command', sys.executable, '--storage-path', storage,
                      '--idle-secs', str(IDLE), '--', os.path.join(here, 'fake_lsp.py'), log, '4'],
                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                     env=dict(os.environ, HOME=tmp))      # not the configuration file of whoever runs the test
n = [0]


def rpc(method, params=None):
    n[0] += 1
    p.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': n[0], 'method': method, 'params': params or {}}) + '\n')
    p.stdin.flush()
    reply = json.loads(p.stdout.readline())
    assert reply['id'] == n[0], reply
    return reply


def tool(name, **args):
    reply = rpc('tools/call', {'name': name, 'arguments': args})
    if 'error' in reply:                      # a protocol error: the arguments are not usable
        return True, reply['error']['message']
    result = reply['result']
    return result.get('isError', False), result['content'][0]['text']


def starts():
    return [json.loads(line) for line in open(log)] if os.path.exists(log) else []


def wait_for(condition, what, seconds=15):
    end = time.time() + seconds
    while not condition():
        assert time.time() < end, what
        time.sleep(0.1)


def alive(pid):
    try:
        return open(f'/proc/{pid}/stat').read().rsplit(')', 1)[1].split()[0] != 'Z'
    except (FileNotFoundError, ProcessLookupError):   # a process that exits while its file is read raises the second one
        return False


init = rpc('initialize', {'protocolVersion': '2025-06-18', 'capabilities': {}, 'clientInfo': {'name': 'test', 'version': '0'}})
assert 'alpha（' + alpha + '・既定）' in init['result']['instructions'] and 'beta（' + beta + '）' in init['result']['instructions'], init
p.stdin.write(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/initialized'}) + '\n')
p.stdin.flush()
names = sorted(t['name'] for t in rpc('tools/list')['result']['tools'])
assert names == ['definition', 'diagnostics', 'document_symbols', 'hover', 'references', 'workspace_symbol', 'workspaces'], names

# only the default workspace is started at once; the other one waits for a question
wait_for(lambda: len(starts()) == 1, 'the default workspace did not start')
assert starts()[0]['root'] == 'file://' + alpha, starts()
err, text = tool('workspaces')
assert not err and f'alpha（既定） {alpha} ' in text and f'beta {beta} 停止中' in text, text

# the first question that needs the index waits for it: the index of alpha takes 4 s, and says nothing in between
began = time.time()
err, text = tool('references', symbol='sym')
assert not err and text == '1 件\nfound.php:1:1', text
assert time.time() - began > 2, f'answered after {time.time() - began:.1f}s: the index was not waited for'

# which workspace answers
err, text = tool('hover', file=os.path.join(alpha, 'x.php'), line=1, column=1)
assert not err and text == f'root=file://{alpha}', text
assert len(starts()) == 1
err, text = tool('hover', file=os.path.join(beta, 'x.php'), line=1, column=1)          # an absolute path
assert not err and text == f'root=file://{beta}', text
assert [s['root'] for s in starts()] == ['file://' + alpha, 'file://' + beta], starts()
err, text = tool('hover', file='only_beta.php', line=1, column=1)                      # a relative path that exists in beta only
assert not err and text == f'root=file://{beta}', text
err, text = tool('hover', file='x.php', line=1, column=1)                              # in both: the first
assert not err and text == f'root=file://{alpha}', text
err, text = tool('hover', file=os.path.join(alpha, 'x.php'), line=1, column=1, workspace='beta')   # a name beats the path
assert not err and text == f'root=file://{beta}', text
err, text = tool('hover', file='x.php', line=1, column=1, workspace=beta)              # the whole path
assert not err and text == f'root=file://{beta}', text
err, text = tool('hover', file='x.php', line=1, column=1, workspace='nope')
assert err and '不明なワークスペース' in text and alpha in text, text
err, text = tool('references', symbol='sym')                                           # no file: the default workspace
assert not err and text == '1 件\nfound.php:1:1', text
err, text = tool('references', symbol='sym', workspace='beta')
assert not err and text == '1 件\nfound.php:1:1', text
err, text = tool('workspace_symbol', query='sym', workspace='beta')
assert not err and 'function sym found.php:1:1' in text, text
assert len(starts()) == 2                                                              # nothing was started twice

# each workspace has an index directory of its own below the one that was given
dirs = [s['storage'] for s in starts()]
assert len(set(dirs)) == 2 and all(d.startswith(storage + '/') for d in dirs), dirs

# an idle workspace is stopped, and started again by the next question
pids = [s['pid'] for s in starts()]
wait_for(lambda: not any(alive(pid) for pid in pids), 'the idle language servers were not stopped', seconds=IDLE + 12)
err, text = tool('workspaces')
assert not err and text.count('停止中') == 2, text
err, text = tool('hover', file=os.path.join(beta, 'x.php'), line=1, column=1)
assert not err and text == f'root=file://{beta}', text
assert len(starts()) == 3 and starts()[2]['root'] == 'file://' + beta, starts()
err, text = tool('workspaces')
assert not err and f'alpha（既定） {alpha} 停止中' in text and f'beta {beta} 動作中' in text, text

p.stdin.close()
p.wait(timeout=10)
wait_for(lambda: not any(alive(s['pid']) for s in starts()), 'a language server outlived the server')

# the same workspaces from a configuration file: names, `~`, the default one first, and the errors
cfg = os.path.join(tmp, 'workspaces.json')
json.dump({'idle_secs': 600, 'workspaces': [{'name': 'first', 'root': '~/alpha'}, {'name': 'second', 'root': '~/beta', 'default': True}]}, open(cfg, 'w'))
log2 = os.path.join(tmp, 'lsp2.log')
home = dict(os.environ, HOME=tmp)
p = subprocess.Popen([BIN, '--config', cfg, '--lsp-command', sys.executable, '--', os.path.join(here, 'fake_lsp.py'), log2],
                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=home)
n[0] = 0
rpc('initialize', {'protocolVersion': '2025-06-18', 'capabilities': {}, 'clientInfo': {'name': 'test', 'version': '0'}})
p.stdin.write(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/initialized'}) + '\n')
p.stdin.flush()
log_before, log = log, log2                      # starts() reads the global `log`
wait_for(lambda: len(starts()) == 1, 'the default workspace did not start')
assert starts()[0]['root'] == 'file://' + beta, starts()        # `default: true` made the second one the default
err, text = tool('workspaces')
assert not err and text.splitlines()[0].startswith(f'second（既定） {beta} ') and f'first {alpha} 停止中' in text, text
err, text = tool('hover', file='x.php', line=1, column=1, workspace='first')            # a configured name
assert not err and text == f'root=file://{alpha}', text
err, text = tool('hover', file='x.php', line=1, column=1, workspace='beta')             # the name of the directory
assert not err and text == f'root=file://{beta}', text
err, text = tool('hover', file='x.php', line=1, column=1, workspace='alpha')
assert not err and text == f'root=file://{alpha}', text
p.stdin.close()
p.wait(timeout=10)
bad = os.path.join(tmp, 'bad.json')
open(bad, 'w').write('{"workspace": []}')
r = subprocess.run([BIN, '--config', bad, '--lsp-command', 'true'], capture_output=True, text=True, env=home)
assert r.returncode != 0 and '設定ファイル' in r.stderr, r
r = subprocess.run([BIN, '--lsp-command', 'true'], capture_output=True, text=True, env=home)        # no workspace at all
assert r.returncode != 0 and 'ワークスペースが無い' in r.stderr, r
print('OK')
