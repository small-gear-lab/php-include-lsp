#!/usr/bin/env python3
"""`js-lsp-proxy` against a real `tsc --lsp --stdio` (TypeScript 7): a function of a script is found from the inline script of a
template, and the positions are those of the template. Needs `tsc` of TypeScript 7: `JS_LSP_TSC=/path/to/tsc` (or `tsc` in PATH);
without it the test is skipped. Run `cargo build --release -p js-lsp-proxy` first."""
import json, os, queue, shutil, subprocess, sys, tempfile, threading, time

here = os.path.dirname(os.path.abspath(__file__))
BIN = os.path.join(here, '..', 'target', 'release', 'js-lsp-proxy')
TSC = os.environ.get('JS_LSP_TSC') or shutil.which('tsc')
if not TSC:
    print('skipped: no tsc (set JS_LSP_TSC)')
    sys.exit(0)

repo = tempfile.mkdtemp()
mirror = tempfile.mkdtemp()
os.makedirs(os.path.join(repo, 'js'))
os.makedirs(os.path.join(repo, 'tpl'))
open(os.path.join(repo, 'js', 'lib.js'), 'w').write('function show_chart(id) {\n\treturn id;\n}\n')
tpl = ('<p>日本語 😀</p>\n<script type="text/javascript">\n\tvar n = <?php echo json_encode($n); ?>;\n'
       '\t<?php if ($a) { ?>show_chart("x<?php echo $id; ?>");<?php } ?>\n</script>\n')
open(os.path.join(repo, 'tpl', 'page.tpl'), 'w').write(tpl)

p = subprocess.Popen([BIN, '--server', TSC, '--preload', 'js', '--mirror', mirror], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
replies, notes = queue.Queue(), []

def reader():
    while True:
        n = None
        while True:
            line = p.stdout.readline()
            if not line:
                return
            if line in (b'\r\n', b'\n'):
                break
            if line.lower().startswith(b'content-length:'):
                n = int(line.split(b':')[1])
        msg = json.loads(p.stdout.read(n))
        if 'id' in msg and 'method' not in msg:
            replies.put(msg)
        else:
            notes.append(msg)

threading.Thread(target=reader, daemon=True).start()
ids = [0]

def send(obj):
    body = json.dumps(obj).encode()
    p.stdin.write(b'Content-Length: %d\r\n\r\n' % len(body) + body)
    p.stdin.flush()

def request(method, params, timeout=30):
    ids[0] += 1
    send({'jsonrpc': '2.0', 'id': ids[0], 'method': method, 'params': params})
    end = time.time() + timeout
    while time.time() < end:
        try:
            msg = replies.get(timeout=1)
        except queue.Empty:
            continue
        if msg['id'] == ids[0]:
            return msg.get('result')
    return None

def uri(rel):
    return 'file://' + os.path.join(repo, rel)

fails = []
def check(name, ok, detail=''):
    print(('ok   ' if ok else 'FAIL ') + name + ('' if ok else '  ' + str(detail)))
    if not ok:
        fails.append(name)

init = request('initialize', {'processId': os.getpid(), 'rootUri': 'file://' + repo, 'capabilities': {}})
check('the client is told the text is synchronized in full', init['capabilities']['textDocumentSync'] == {'openClose': True, 'change': 1}, init['capabilities'].get('textDocumentSync'))
send({'jsonrpc': '2.0', 'method': 'initialized', 'params': {}})
time.sleep(3)  # the preloaded scripts are opened after `initialized`
send({'jsonrpc': '2.0', 'method': 'textDocument/didOpen', 'params': {'textDocument': {'uri': uri('tpl/page.tpl'), 'languageId': 'php', 'version': 1, 'text': tpl}}})

line = tpl.split('\n')[3]
col = len(line[:line.index('show_chart')].encode('utf-16-le')) // 2   # LSP counts UTF-16 units
position = {'line': 3, 'character': col}
result = None
for _ in range(8):
    result = request('textDocument/definition', {'textDocument': {'uri': uri('tpl/page.tpl')}, 'position': position})
    if result:
        break
    time.sleep(1.5)
found = [(loc['uri'].replace('file://' + repo + '/', ''), loc['range']['start']['line'], loc['range']['start']['character']) for loc in (result or [])]
check('definition from the inline script of a template reaches the script', found == [('js/lib.js', 0, 9)], found)

refs = request('textDocument/references', {'textDocument': {'uri': uri('js/lib.js')}, 'position': {'line': 0, 'character': 10}, 'context': {'includeDeclaration': True}}) or []
places = sorted((loc['uri'].replace('file://' + repo + '/', ''), loc['range']['start']['line'], loc['range']['start']['character']) for loc in refs)
check('references of the script list the call in the template, at the position in the template', ('tpl/page.tpl', 3, col) in places, places)

p.stdin.close()
time.sleep(0.5)
p.kill()
shutil.rmtree(repo, ignore_errors=True)
shutil.rmtree(mirror, ignore_errors=True)
sys.exit(1 if fails else 0)
