#!/usr/bin/env python3
"""`js-lsp-proxy` against a real `tsc --lsp --stdio` (TypeScript 7), in the two modes:

* `--preload js`: one project with every script. A function of a script is found from the inline script and from an event
  attribute of a template, and the positions are those of the template.
* `--pages`: one project for each page. Two scripts define the same global; the page that loads one of them is shown that one,
  and the client can choose the other page with `js-lsp-proxy.setPage`. The pages come from the resident daemon (started on demand,
  in a private runtime directory here).
* `--pages` while the daemon is still building the include index (a slow build of a larger repository): the diagnostics carry a
  hint that says the answer is provisional; when the index is ready the client is asked to ask again, and the page is complete.

Needs `tsc` of TypeScript 7: `JS_LSP_TSC=/path/to/tsc` (or `tsc` in PATH); without it the test is skipped.
Run `cargo build --release --workspace` first (the daemon is a binary of its own)."""
import json, os, queue, shutil, subprocess, sys, tempfile, threading, time

here = os.path.dirname(os.path.abspath(__file__))
BIN = os.path.join(here, '..', 'target', 'release', 'js-lsp-proxy')
TSC = os.environ.get('JS_LSP_TSC') or shutil.which('tsc')
if not TSC:
    print('skipped: no tsc (set JS_LSP_TSC)')
    sys.exit(0)

# the daemon of the pages runs in a directory of its own, with a slow build so that a question can come while it is being built
RUN = os.path.realpath(tempfile.mkdtemp())
ENV = dict(os.environ, XDG_RUNTIME_DIR=os.path.join(RUN, 'run'), PHP_INCLUDE_LSP_IDLE='60', PHP_INCLUDE_LSP_BUILD_DELAY_MS='300', PHP_INCLUDE_LSP_POLL='1')
os.makedirs(ENV['XDG_RUNTIME_DIR'])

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
    def __init__(self, *args, root=None, **env):
        self.root = root or repo
        self.mirror = tempfile.mkdtemp()
        self.p = subprocess.Popen([BIN, '--server', TSC, '--mirror', self.mirror, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=dict(ENV, **env))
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
                if 'id' in msg:  # a request of the proxy (workspace/diagnostic/refresh): answered
                    self.send({'jsonrpc': '2.0', 'id': msg['id'], 'result': None})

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

    def start(self, settle=3):
        init = self.request('initialize', {'processId': os.getpid(), 'rootUri': 'file://' + self.root, 'capabilities': {}})
        self.send({'jsonrpc': '2.0', 'method': 'initialized', 'params': {}})
        time.sleep(settle)  # what is preloaded is opened after `initialized`
        return init

    def open(self, rel, text):
        self.send({'jsonrpc': '2.0', 'method': 'textDocument/didOpen', 'params': {'textDocument': {'uri': 'file://' + os.path.join(self.root, rel), 'languageId': 'php', 'version': 1, 'text': text}}})

    def locations(self, method, rel, position, extra=None):
        params = {'textDocument': {'uri': 'file://' + os.path.join(self.root, rel)}, 'position': position}
        params.update(extra or {})
        result = None
        for _ in range(8):
            result = self.request(method, params)
            if result:
                break
            time.sleep(1.5)
        return sorted((loc['uri'].replace('file://' + self.root + '/', ''), loc['range']['start']['line'], loc['range']['start']['character']) for loc in (result or []))

    def diagnostics(self, rel):
        result = self.request('textDocument/diagnostic', {'textDocument': {'uri': 'file://' + os.path.join(self.root, rel)}})
        return (result or {}).get('items', [])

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
check('the client is told the text is synchronized by ranges', init['capabilities']['textDocumentSync'] == {'openClose': True, 'change': 2, 'save': {}}, init['capabilities'].get('textDocumentSync'))
proxy.open('tpl/page.tpl', tpl)
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', inline_at)
check('preload: definition from an inline script (the two scripts both define the function)', found == [('js/lib.js', 0, 9), ('js/other.js', 0, 9)], found)
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', attribute_at)
check('preload: definition from an event attribute, after HTML entities', found == [('js/lib.js', 0, 9), ('js/other.js', 0, 9)], found)
refs = proxy.locations('textDocument/references', 'js/lib.js', {'line': 0, 'character': 10}, {'context': {'includeDeclaration': False}})
check('preload: references list the inline call and the attribute call at their positions in the template',
      ('tpl/page.tpl', 3, inline_at['character']) in refs and ('tpl/page.tpl', 5, attribute_at['character']) in refs, refs)
# a script that changed on disk (the client does not have it open): the server is told when the next question comes
lib_text = open(os.path.join(repo, 'js/lib.js')).read()
write('js/lib.js', lib_text.replace('show_chart', 'show_chart_renamed'))
time.sleep(1)
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', attribute_at)
check('changes: a script that changed on disk is shown as it is now', found == [('js/other.js', 0, 9)], found)
write('js/lib.js', lib_text)
time.sleep(1)
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', attribute_at)
check('changes: ... and again when it changed back', found == [('js/lib.js', 0, 9), ('js/other.js', 0, 9)], found)
# an edit by a range (the client has the template open): a function defined in the inline script, on a line that is new
proxy.send({'jsonrpc': '2.0', 'method': 'textDocument/didChange', 'params': {
    'textDocument': {'uri': 'file://' + os.path.join(repo, 'tpl/page.tpl'), 'version': 2},
    'contentChanges': [{'range': {'start': {'line': 2, 'character': 0}, 'end': {'line': 2, 'character': 0}}, 'text': 'function local_fn() {}\nlocal_fn();\n'}]}})
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', {'line': 3, 'character': 1})
check('changes: an edit by a range is in the virtual document (a new function is found, at its line)', found == [('tpl/page.tpl', 2, 9)], found)
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', {'line': attribute_at['line'] + 2, 'character': attribute_at['character']})
check('changes: ... and the lines after it have moved', found == [('js/lib.js', 0, 9), ('js/other.js', 0, 9)], found)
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
# the page changes on disk: the entry point loads the other script now. The daemon reads it within a second, and the proxy asks again after 4 s
index_text = open(os.path.join(repo, 'index.php')).read()
write('index.php', index_text.replace('/js/lib.js', '/js/other.js'))
found, waited = None, 0
while waited < 30:
    found = sorted((loc['uri'].replace('file://' + repo + '/', ''), loc['range']['start']['line'], loc['range']['start']['character'])
                   for loc in (proxy.request('textDocument/definition', {'textDocument': {'uri': 'file://' + os.path.join(repo, 'tpl/page.tpl')}, 'position': inline_at}) or []))
    if found == [('js/other.js', 0, 9)]:
        break
    time.sleep(1)
    waited += 1
check('pages: a template of the page that changed on disk makes the page be made again (the daemon\'s answer)', found == [('js/other.js', 0, 9)], (found, waited))
write('index.php', index_text)
proxy.request('workspace/executeCommand', {'command': 'js-lsp-proxy.setPage', 'arguments': ['other_index.php']})
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', attribute_at)
check('pages: after choosing the other page the other script defines it', found == [('js/other.js', 0, 9)], found)
proxy.stop()

# ---- the daemon is still building the include index ----
slow = os.path.realpath(tempfile.mkdtemp())
for d in ('js', 'tpl'):
    os.makedirs(os.path.join(slow, d))
open(os.path.join(slow, '.intelephense-inject.json'), 'w').write('{}')
open(os.path.join(slow, 'js/lib.js'), 'w').write('function show_chart(id) {\n\treturn id;\n}\n')
open(os.path.join(slow, 'tpl/page.tpl'), 'w').write(tpl)
# the page loads the script itself, outside the template: the template alone does not know it
open(os.path.join(slow, 'index.php'), 'w').write('<?php include __DIR__ . "/tpl/page.tpl";\n?><script src="/js/lib.js"></script>\n')
for i in range(1500):  # many files: the build takes seconds with the delay of the test (a batch of 64 files, 0.3 s)
    open(os.path.join(slow, 'f%d.php' % i), 'w').write('<?php\n$v = 1;\n')
subprocess.run(['git', 'init', '-q'], cwd=slow, check=True)

proxy = Proxy('--pages', root=slow, JS_LSP_PROXY_READY_WAIT='0.05')
proxy.start(settle=0)  # ask while the index is built
proxy.open('tpl/page.tpl', tpl)
early = proxy.diagnostics('tpl/page.tpl')
hint = [d for d in early if d.get('source') == 'js-lsp-proxy']
check('provisional: a question while the index is built gets the hint', len(hint) == 1 and 'provisional' in hint[0]['message'], early)
end = time.time() + 40
refresh = None
while time.time() < end and not refresh:
    refresh = next((n for n in proxy.notes if n.get('method') == 'workspace/diagnostic/refresh'), None)
    time.sleep(0.3)
check('provisional: the client is asked to ask again when the index is ready', refresh is not None)
late = proxy.diagnostics('tpl/page.tpl')
check('provisional: the hint is gone', not [d for d in late if d.get('source') == 'js-lsp-proxy'], late)
found = proxy.locations('textDocument/definition', 'tpl/page.tpl', inline_at)
check('provisional: the page is complete (the script that only the page loads is found)', found == [('js/lib.js', 0, 9)], found)
proxy.stop()

try:  # the daemon of the test
    os.environ.update(ENV)
    sys.path.insert(0, here)
    import daemon_client
    daemon_client.call('shutdown')
except Exception:
    pass
for d in (repo, slow, RUN):
    shutil.rmtree(d, ignore_errors=True)
sys.exit(1 if fails else 0)
