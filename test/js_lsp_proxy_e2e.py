#!/usr/bin/env python3
"""`js-lsp-proxy` against a real `tsc --lsp --stdio` (TypeScript 7), in the two modes:

* `--preload js`: one project with every script. A function of a script is found from the inline script and from an event
  attribute of a template, and the positions are those of the template.
* `--pages`: one project for each page. Two scripts define the same global; the page that loads one of them is shown that one,
  and the client can choose the other page with `js-lsp-proxy.setPage`.

Needs `tsc` of TypeScript 7: `JS_LSP_TSC=/path/to/tsc` (or `tsc` in PATH); without it the test is skipped.
Run `cargo build --release -p js-lsp-proxy` first."""
import json, os, queue, shutil, subprocess, sys, tempfile, threading, time

here = os.path.dirname(os.path.abspath(__file__))
BIN = os.path.join(here, '..', 'target', 'release', 'js-lsp-proxy')
TSC = os.environ.get('JS_LSP_TSC') or shutil.which('tsc')
if not TSC:
    print('skipped: no tsc (set JS_LSP_TSC)')
    sys.exit(0)

repo = os.path.realpath(tempfile.mkdtemp())
for d in ('js', 'tpl'):
    os.makedirs(os.path.join(repo, d))


def write(rel, text):
    open(os.path.join(repo, rel), 'w').write(text)


write('.intelephense-inject.json', '{}')
write('js/lib.js', 'function show_chart(id) {\n\treturn id;\n}\n')
write('js/other.js', 'function show_chart(id) {\n\treturn id + 1;\n}\n')
tpl = ('<p>日本語 😀</p>\n<script type="text/javascript">\n\tvar n = <?php echo json_encode($n); ?>;\n'
       '\t<?php if ($a) { ?>show_chart("x<?php echo $id; ?>");<?php } ?>\n</script>\n'
       '<a href="#" onclick="show_chart(&quot;y&quot;); return false;">go</a>\n')
write('tpl/page.tpl', tpl)
# two pages that load the two scripts, and the template of the first page
write('index.php', '<?php include __DIR__ . "/tpl/page.tpl";\n?><script src="/js/lib.js"></script>\n')
write('other_index.php', '<script src="/js/other.js"></script>\n<?php include __DIR__ . "/tpl/page.tpl";\n')
subprocess.run(['git', 'init', '-q'], cwd=repo, check=True)


class Proxy:
    def __init__(self, *args):
        self.mirror = tempfile.mkdtemp()
        self.p = subprocess.Popen([BIN, '--server', TSC, '--mirror', self.mirror, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.replies, self.notes, self.id = queue.Queue(), [], 0
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        while True:
            n = None
            while True:
                line = self.p.stdout.readline()
                if not line:
                    return
                if line in (b'\r\n', b'\n'):
                    break
                if line.lower().startswith(b'content-length:'):
                    n = int(line.split(b':')[1])
            msg = json.loads(self.p.stdout.read(n))
            if 'id' in msg and 'method' not in msg:
                self.replies.put(msg)
            else:
                self.notes.append(msg)

    def send(self, obj):
        body = json.dumps(obj).encode()
        self.p.stdin.write(b'Content-Length: %d\r\n\r\n' % len(body) + body)
        self.p.stdin.flush()

    def request(self, method, params, timeout=60):
        self.id += 1
        self.send({'jsonrpc': '2.0', 'id': self.id, 'method': method, 'params': params})
        end = time.time() + timeout
        while time.time() < end:
            try:
                msg = self.replies.get(timeout=1)
            except queue.Empty:
                continue
            if msg['id'] == self.id:
                return msg.get('result')
        return None

    def start(self):
        init = self.request('initialize', {'processId': os.getpid(), 'rootUri': 'file://' + repo, 'capabilities': {}})
        self.send({'jsonrpc': '2.0', 'method': 'initialized', 'params': {}})
        time.sleep(3)  # what is preloaded is opened after `initialized`
        return init

    def open(self, rel, text):
        self.send({'jsonrpc': '2.0', 'method': 'textDocument/didOpen', 'params': {'textDocument': {'uri': 'file://' + os.path.join(repo, rel), 'languageId': 'php', 'version': 1, 'text': text}}})

    def locations(self, method, rel, position, extra=None):
        params = {'textDocument': {'uri': 'file://' + os.path.join(repo, rel)}, 'position': position}
        params.update(extra or {})
        result = None
        for _ in range(8):
            result = self.request(method, params)
            if result:
                break
            time.sleep(1.5)
        return sorted((loc['uri'].replace('file://' + repo + '/', ''), loc['range']['start']['line'], loc['range']['start']['character']) for loc in (result or []))

    def stop(self):
        self.p.stdin.close()
        time.sleep(0.5)
        self.p.kill()
        shutil.rmtree(self.mirror, ignore_errors=True)


fails = []


def check(name, ok, detail=''):
    print(('ok   ' if ok else 'FAIL ') + name + ('' if ok else '  ' + str(detail)))
    if not ok:
        fails.append(name)


def column(line, needle):
    return len(line[:line.index(needle)].encode('utf-16-le')) // 2  # LSP counts UTF-16 units


lines = tpl.split('\n')
inline_at = {'line': 3, 'character': column(lines[3], 'show_chart')}
attribute_at = {'line': 5, 'character': column(lines[5], 'show_chart')}

# ---- one project with every script ----
proxy = Proxy('--preload', 'js')
init = proxy.start()
check('the client is told the text is synchronized in full', init['capabilities']['textDocumentSync'] == {'openClose': True, 'change': 1}, init['capabilities'].get('textDocumentSync'))
proxy.open('tpl/page.tpl', tpl)
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', inline_at)
check('preload: definition from an inline script (the two scripts both define the function)', found == [('js/lib.js', 0, 9), ('js/other.js', 0, 9)], found)
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', attribute_at)
check('preload: definition from an event attribute, after HTML entities', found == [('js/lib.js', 0, 9), ('js/other.js', 0, 9)], found)
refs = proxy.locations('textDocument/references', 'js/lib.js', {'line': 0, 'character': 10}, {'context': {'includeDeclaration': False}})
check('preload: references list the inline call and the attribute call at their positions in the template',
      ('tpl/page.tpl', 3, inline_at['character']) in refs and ('tpl/page.tpl', 5, attribute_at['character']) in refs, refs)
proxy.stop()

# ---- one project for each page ----
proxy = Proxy('--pages')
init = proxy.start()
check('pages: the client is told about the commands', init['capabilities']['executeCommandProvider']['commands'] == ['js-lsp-proxy.setPage', 'js-lsp-proxy.pages'], init['capabilities'].get('executeCommandProvider'))
proxy.open('tpl/page.tpl', tpl)
shown = proxy.request('workspace/executeCommand', {'command': 'js-lsp-proxy.pages', 'arguments': ['file://' + os.path.join(repo, 'tpl/page.tpl')]})
check('pages: the template belongs to both pages', shown and shown['entries'] == ['index.php', 'other_index.php'], shown)
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', inline_at)
check('pages: the first page is shown: only its own script defines the function', found == [('js/lib.js', 0, 9)], found)
proxy.request('workspace/executeCommand', {'command': 'js-lsp-proxy.setPage', 'arguments': ['other_index.php']})
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', attribute_at)
check('pages: after choosing the other page the other script defines it', found == [('js/other.js', 0, 9)], found)
proxy.stop()

shutil.rmtree(repo, ignore_errors=True)
sys.exit(1 if fails else 0)
