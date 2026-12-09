"""An LSP front-end for Intelephense (stdio) that understands include/require. Runs two Intelephense versions in parallel.

What it does
1. Answers configuration requests: Claude Code does not answer the server's workspace/configuration requests, but Intelephense
   reads settings such as files.associations (index .tpl as PHP) through them, so the proxy intercepts the requests and
   answers with the `settings` of the plugin's .lsp.json.
2. Runs two versions in parallel: Intelephense reports diagnostics for a single PHP version only, so two processes are started.
   - primary (settings from .lsp.json): answers every request (references, definitions, ...) and reports diagnostics for its PHP version
   - secondary (`secondary` in proxy.json, e.g. phpVersion 7.2): receives only file open/close/change notifications and returns only
     diagnostics. Diagnostics identical to the primary's (same range and code) are dropped; the rest (syntax or functions that
     are unavailable in the older version) get a label prefix and are merged into the primary's diagnostics
3. Resolves constants in include expressions with a per-repository mapping file (see inject.py), answers go-to-definition on
   include statements, keeps a reverse include index (index.py) and sorts "undefined variable" diagnostics by variable scope
   inheritance across include boundaries.
Everything else passes through unchanged. stdout is reserved for the LSP protocol; logs go to stderr.

Config directory: $CLAUDE_PLUGIN_ROOT (set by Claude Code) or ~/.config/php-include-lsp, holding .lsp.json and proxy.json.
The Intelephense binary: $INTELEPHENSE_BIN, else `intelephense` on PATH.
Node memory limit: --max-old-space-size=4096 per process unless NODE_OPTIONS is set.
"""
import copy, json, os, re, shutil, subprocess, sys, threading, time
from urllib.parse import unquote, urlparse, quote

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import inject  # resolves constants in include expressions with the per-repository mapping file (.intelephense-inject.json)
import index as incindex  # scope parsing (the reverse include index itself lives in the resident daemon)
import daemon_client  # the resident daemon owns the reverse include index and keeps it current

ROOT = os.environ.get('CLAUDE_PLUGIN_ROOT') or os.path.expanduser('~/.config/php-include-lsp')
INTELEPHENSE = os.environ.get('INTELEPHENSE_BIN') or shutil.which('intelephense') or 'intelephense'

def load_json(name, default):
    try:
        return json.load(open(os.path.join(ROOT, name), encoding='utf-8'))
    except Exception as e:
        sys.stderr.write(f'php-include-lsp: cannot read {name}: {e}\n')
        return default

LSP = next(iter(load_json('.lsp.json', {}).values()), {})  # the first (only) server entry of .lsp.json
PROXY = load_json('proxy.json', {})
SECONDARY = PROXY.get('secondary', {})
# Variable inheritance from includers (scopeInheritance.enabled in proxy.json; enabled when absent).
# When enabled, Intelephense runs with undefinedVariables "on" ("local" never reports global-scope variables), and the
# "undefined variable" diagnostics are sorted by whether the include flow defines the variable.
INHERIT = bool((PROXY.get('scopeInheritance') or {}).get('enabled', True))

def read_message(stream):
    length = None
    while True:
        line = stream.readline()
        if not line:
            return None
        line = line.strip()
        if not line:
            break
        if line.lower().startswith(b'content-length:'):
            length = int(line.split(b':', 1)[1])
    if length is None:
        return None
    return stream.read(length)

class Server:
    """One Intelephense process. Configuration requests are answered with its own settings."""
    def __init__(self, name, settings, args):
        self.name = name
        self.settings = settings
        env = dict(os.environ)
        env.setdefault('NODE_OPTIONS', '--max-old-space-size=4096')
        self.proc = subprocess.Popen([INTELEPHENSE] + args,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env)
        self.lock = threading.Lock()

    def send_bytes(self, body):
        with self.lock:
            try:
                self.proc.stdin.write(b'Content-Length: %d\r\n\r\n' % len(body) + body)
                self.proc.stdin.flush()
            except (BrokenPipeError, ValueError):
                pass

    def send(self, obj):
        self.send_bytes(json.dumps(obj).encode())

    def pick(self, section):
        cur = self.settings
        for part in (section or '').split('.'):
            if part == '':
                continue
            if isinstance(cur, dict) and part in cur:
                cur = cur[part]
            else:
                return None
        return cur

    def answer_configuration(self, msg):
        items = (msg.get('params') or {}).get('items') or []
        self.send({'jsonrpc': '2.0', 'id': msg['id'], 'result': [self.pick(it.get('section')) for it in items]})

def settings_for_server():
    st = copy.deepcopy(LSP.get('settings', {}))
    if INHERIT:
        st.setdefault('intelephense', {}).setdefault('diagnostics', {})['undefinedVariables'] = 'on'
    return st

def main(argv):
    primary = Server('primary', settings_for_server(), argv)
    secondary = None
    if SECONDARY.get('enabled'):
        s2 = settings_for_server()
        s2.setdefault('intelephense', {}).setdefault('environment', {})['phpVersion'] = SECONDARY.get('phpVersion', '7.2.0')
        secondary = Server('secondary', s2, argv)

    out = sys.stdout.buffer
    out_lock = threading.Lock()
    def to_client(body):
        with out_lock:
            out.write(b'Content-Length: %d\r\n\r\n' % len(body) + body)
            out.flush()
    def notify_client(obj):
        to_client(json.dumps(obj).encode())

    state = threading.Lock()
    diag_primary = {}    # uri -> the primary's diagnostics (the latest received)
    diag_secondary = {}  # uri -> the secondary's diagnostics (same)
    last_version = {}    # uri -> the version the primary attached

    def merged(uri):
        p = diag_primary.get(uri, [])
        seen = {(json.dumps(d.get('range'), sort_keys=True), d.get('code')) for d in p}
        extra = []
        for d in diag_secondary.get(uri, []):
            if (json.dumps(d.get('range'), sort_keys=True), d.get('code')) in seen:
                continue
            d = dict(d)
            d['message'] = SECONDARY.get('labelPrefix', '[PHP 7.2] ') + d.get('message', '')
            extra.append(d)
        return p + extra

    # ---- reverse include index and variable scope inheritance (the index lives in the resident daemon) ----
    open_docs = {}      # uri -> path
    pub_seq = {}        # uri -> number of publishes (so that a stale computation cannot overwrite a newer one)
    plain_parse = {}    # path -> (mtime, result of scope.parse), to tell the global scope from function scopes while the index is not ready
    waiting = set()     # repository roots whose readiness is being awaited
    warned = []

    def path_of(uri):
        u = urlparse(uri)
        return unquote(u.path) if u.scheme == 'file' else None

    def ask(method, params, timeout=30):
        """A request to the daemon; None when it cannot be reached."""
        try:
            return daemon_client.call(method, params, timeout)
        except Exception as e:
            if not warned:
                warned.append(1)
                sys.stderr.write(f'php-include-lsp: the daemon is not available: {e}\n')
            return None

    def await_ready(root):
        """Wait in the background until the daemon has indexed the repository, then re-publish the open files' diagnostics."""
        with state:
            if root in waiting:
                return
            waiting.add(root)
        def work():
            try:
                while True:
                    r = ask('wait', {'root': root, 'timeout': 60}, 90)
                    if r is None or r.get('ready') or not r.get('indexed'):
                        break
            finally:
                with state:
                    waiting.discard(root)
                    for uri, p in list(open_docs.items()):
                        if p.startswith(root + os.sep) and uri in diag_primary:
                            publish(uri)
        threading.Thread(target=work, daemon=True).start()

    def open_workspace(params):
        """At `initialize`: have the daemon start indexing the workspace folders, before any file is opened."""
        folders = []
        for f in (params.get('workspaceFolders') or []):
            folders.append(path_of(f.get('uri', '')))
        folders.append(path_of(params.get('rootUri') or '') or params.get('rootPath'))
        def work():
            for folder in dict.fromkeys(f for f in folders if f):
                r = ask('open', {'folder': folder})
                for root in (r or {}).get('roots', []):
                    await_ready(root)
        threading.Thread(target=work, daemon=True).start()

    def heartbeat():
        """Keep the daemon from exiting as idle while this proxy is alive."""
        while True:
            time.sleep(300)
            ask('ping', {}, 10)

    def in_global_scope(path, line):
        try:
            mt = os.stat(path).st_mtime_ns
            c = plain_parse.get(path)
            if not c or c[0] != mt:
                with open(path, encoding='utf-8', errors='replace') as f:
                    c = plain_parse[path] = (mt, incindex.scope.parse(f.read()))
            return incindex.scope.scope_at(c[1]['scopes'], line) == 0
        except Exception:
            return True

    def refine(uri, diags):
        """Sort the "undefined variable" diagnostics (P1008) by the include flow, and add a hint listing the includers."""
        path = path_of(uri)
        if not path:
            return diags
        probe = ask('includers', {'path': path}) if INHERIT else None
        ready = bool(probe and probe.get('ready'))
        if probe and probe.get('indexed') and not ready and probe.get('root'):
            await_ready(probe['root'])  # provisional now; re-published when the daemon has built the index
        root = (probe or {}).get('root')
        out = []
        for d in diags:
            if d.get('code') == 'P1008':
                m = re.search(r'\$([A-Za-z_]\w*)', d.get('message', ''))
                line = d['range']['start']['line']
                if not ready:
                    if in_global_scope(path, line):
                        continue  # until the index is ready (or without a mapping file), stay silent about the global scope, like "local"
                elif m:
                    r = ask('classify', {'path': path, 'line': line, 'name': m.group(1)})
                    kind, info = (r['kind'], r['info']) if r and r.get('ready') else ('drop', None)
                    if kind == 'drop':
                        continue
                    d = dict(d)
                    if kind == 'inherited':
                        d['severity'] = 4
                        d['message'] += f'  [defined via include flow: {os.path.relpath(info[0], root)}:{info[1] + 1}]'
                    elif kind == 'maybe':
                        d['severity'] = 4
                        d['message'] += f'  [possibly defined by a candidate includer (dynamic include or wrapper alternate): {os.path.relpath(info[0], root)}:{info[1] + 1}]'
                    elif kind == 'missing':
                        d['message'] += f'  [not defined in any of the {info} includers]'
            out.append(d)
        if ready:
            refs = probe['includers']
            if refs:
                def fmt(rs):
                    shown = ', '.join(f"{os.path.relpath(r['src'], root)}:{r['line'] + 1}" for r in rs[:5])
                    return shown + (f' and {len(rs) - 5} more' if len(rs) > 5 else '')
                sure = [r for r in refs if r['label'] != 'fuzzy']
                maybe = [r for r in refs if r['label'] == 'fuzzy']
                parts = []
                if sure:
                    parts.append(f'Included by {len(sure)} file(s): {fmt(sure)}')
                if maybe:
                    parts.append(f'possibly by {len(maybe)} more through dynamic includes: {fmt(maybe)}')
                zero = {'start': {'line': 0, 'character': 0}, 'end': {'line': 0, 'character': 0}}
                out.append({'range': zero, 'severity': 4, 'source': 'include-index', 'code': 'include-index',
                            'message': '; '.join(parts)})
        return out

    def publish(uri):
        """Call with `state` held."""
        diags = merged(uri)
        version = last_version.get(uri)
        def send(ds):
            params = {'uri': uri, 'diagnostics': ds}
            if version is not None:
                params['version'] = version
            notify_client({'jsonrpc': '2.0', 'method': 'textDocument/publishDiagnostics', 'params': params})
        if not INHERIT:
            send(diags); return
        # The computation can take a while, so do it in another thread instead of holding `state`, then publish
        pub_seq[uri] = n = pub_seq.get(uri, 0) + 1
        def work():
            try:
                ds = refine(uri, diags)
            except Exception as e:
                sys.stderr.write(f'php-include-lsp: failed to sort diagnostics: {e}\n')
                ds = [d for d in diags if d.get('code') != 'P1008']
            with state:
                if pub_seq.get(uri) == n:
                    send(ds)
        threading.Thread(target=work, daemon=True).start()

    def self_includers_reply(msg):
        """findReferences at line 1, column 1 of a file returns the files that include it (the reverse index)."""
        try:
            params = msg['params']
            pos = params['position']
            if pos['line'] != 0 or pos['character'] != 0:
                return False
            path = path_of(params['textDocument']['uri'])
            if not path or not inject.find_config(path):
                return False
        except Exception:
            return False
        def work():
            try:
                r = ask('wait', {'path': path, 'timeout': 120}, 130)
                r = ask('includers', {'path': path}) if r and r.get('ready') else None
                refs = (r or {}).get('includers') or []
                # An LSP location has no label: return the sure includers (exact / candidate); the fuzzy ones (dynamic
                # includes) only when there is nothing else. The hint diagnostic on line 1 always tells them apart.
                refs = [x for x in refs if x['label'] != 'fuzzy'] or refs
                locs = [{'uri': 'file://' + quote(x['src']), 'range': {'start': {'line': x['line'], 'character': x['col']}, 'end': {'line': x['line'], 'character': x['end']}}}
                        for x in refs]
                if locs:
                    notify_client({'jsonrpc': '2.0', 'id': msg['id'], 'result': locs})
                else:
                    primary.send_bytes(json.dumps(msg).encode())  # no includers: fall back to the normal reference search
            except Exception as e:
                sys.stderr.write(f'php-include-lsp: includer lookup failed: {e}\n')
                primary.send_bytes(json.dumps(msg).encode())
        threading.Thread(target=work, daemon=True).start()
        return True

    def track_document(method, params):
        """Reflect opened, changed and saved files in the reverse index."""
        try:
            uri = params['textDocument']['uri']
            path = path_of(uri)
            if method == 'textDocument/didClose':
                open_docs.pop(uri, None); return
            if not path:
                return
            if method == 'textDocument/didOpen':
                open_docs[uri] = path
            ask('track', {'path': path})
        except Exception as e:
            sys.stderr.write(f'php-include-lsp: failed to update the index: {e}\n')

    def self_include_definition(msg):
        """When the cursor is on an include/require expression (ROOT_PATH . 'x.php' and so on), resolve it with the mapping file and answer."""
        try:
            params = msg['params']
            u = urlparse(params['textDocument']['uri'])
            if u.scheme != 'file':
                return False
            path = unquote(u.path)
            pos = params['position']
            with open(path, encoding='utf-8', errors='replace') as f:
                lines = f.read().split('\n')
            targets = inject.include_paths(path, lines[pos['line']].rstrip('\r'), pos['character'])
            if not targets:
                return False
            zero = {'start': {'line': 0, 'character': 0}, 'end': {'line': 0, 'character': 0}}
            notify_client({'jsonrpc': '2.0', 'id': msg['id'], 'result': [{'uri': 'file://' + quote(t), 'range': zero} for t in targets]})
            return True
        except Exception as e:
            sys.stderr.write(f'php-include-lsp: failed to resolve the include: {e}\n')
            return False

    def client_to_servers():
        stdin = sys.stdin.buffer
        while True:
            body = read_message(stdin)
            if body is None:
                for s in (primary, secondary):
                    if s:
                        try: s.proc.stdin.close()
                        except Exception: pass
                return
            try:
                msg = json.loads(body)
            except Exception:
                primary.send_bytes(body); continue
            method = msg.get('method')
            if method == 'initialize':
                primary.send_bytes(body)
                if INHERIT:
                    open_workspace(msg.get('params') or {})
                if secondary:
                    m2 = copy.deepcopy(msg)
                    opts = (m2.setdefault('params', {}).setdefault('initializationOptions', None) or {})
                    if opts.get('storagePath'):
                        opts['storagePath'] = opts['storagePath'] + SECONDARY.get('storageSuffix', '-php72')
                    m2['params']['initializationOptions'] = opts
                    secondary.send(m2)
            elif method == 'textDocument/definition' and 'id' in msg and self_include_definition(msg):
                pass  # on an include statement: resolved with the mapping file and answered here
            elif method == 'textDocument/references' and 'id' in msg and INHERIT and self_includers_reply(msg):
                pass  # line 1, column 1 of a file: answer with the includers
            elif method in ('shutdown',):
                primary.send_bytes(body)
                if secondary: secondary.send_bytes(body)
            elif method is not None and 'id' not in msg:
                if INHERIT and method in ('textDocument/didOpen', 'textDocument/didChange', 'textDocument/didSave', 'textDocument/didClose'):
                    track_document(method, msg.get('params') or {})
                # Notifications: everything except pushed configuration (didChangeConfiguration) and cancellation goes to both
                if method in ('workspace/didChangeConfiguration', '$/cancelRequest'):
                    primary.send_bytes(body)
                else:
                    primary.send_bytes(body)
                    if secondary: secondary.send_bytes(body)
            else:
                primary.send_bytes(body)  # requests, and replies to the server's requests, go to the primary only

    def primary_to_client():
        while True:
            body = read_message(primary.proc.stdout)
            if body is None:
                return
            try:
                msg = json.loads(body)
            except Exception:
                to_client(body); continue
            if msg.get('method') == 'workspace/configuration' and 'id' in msg:
                primary.answer_configuration(msg); continue
            if msg.get('method') == 'textDocument/publishDiagnostics':
                p = msg['params']; uri = p['uri']
                with state:
                    diag_primary[uri] = p.get('diagnostics', [])
                    if 'version' in p: last_version[uri] = p['version']
                    publish(uri)
                continue
            to_client(body)

    def secondary_loop():
        while True:
            body = read_message(secondary.proc.stdout)
            if body is None:
                return
            try:
                msg = json.loads(body)
            except Exception:
                continue
            method = msg.get('method')
            if method == 'workspace/configuration' and 'id' in msg:
                secondary.answer_configuration(msg)
            elif method == 'textDocument/publishDiagnostics':
                p = msg['params']; uri = p['uri']
                with state:
                    diag_secondary[uri] = p.get('diagnostics', [])
                    if uri in diag_primary:  # wait for the primary's diagnostics so that duplicates do not flash
                        publish(uri)
            elif method is not None and 'id' in msg:
                secondary.send({'jsonrpc': '2.0', 'id': msg['id'], 'result': None})  # accept the secondary's requests (progress creation, capability registration, ...) without doing anything
            # the secondary's responses and progress notifications are dropped

    threading.Thread(target=client_to_servers, daemon=True).start()
    if INHERIT:
        threading.Thread(target=heartbeat, daemon=True).start()
    if secondary:
        threading.Thread(target=secondary_loop, daemon=True).start()
    primary_to_client()
    rc = primary.proc.wait()
    if secondary:
        try: secondary.proc.terminate()
        except Exception: pass
    return rc

if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
