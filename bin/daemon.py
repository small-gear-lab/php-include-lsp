#!/usr/bin/env python3
"""The resident daemon: owns the reverse include index of every repository and keeps it current.

One daemon is shared by all front-ends (LSP proxy, MCP server, editor clients). It listens on a Unix socket and
speaks one JSON object per line: request {"id", "method", "params"} -> reply {"id", "result"} or {"id", "error"}.
A client may open one connection per request. The daemon is started on demand (see daemon_client.py) and exits
after IDLE seconds without a request.

Methods
  ping                       -> {pid, version, roots}
  open {folder}              start building the indexes for the repositories at / above / just below folder
  wait {path|root, timeout}  block until the include edges of that repository are indexed -> {ready}
  includers {path}           -> {ready, includers: [{src, line, col, end, label}]}
  classify {path, line, name}-> {ready, kind, info}   (see Index.classify)
  resolve_include {path, line}          -> the files each include statement on that (0-based) line points to
  variable_origin {path, line, name}    -> where a variable comes from through the include flow (see Index.origin)
  include_tree {path, depth}            -> includes and includers as trees
  refine {path, diagnostics, hint}      -> {ready, root, diagnostics}: P1008 sorted by the include flow (+ an includers hint)
  track {path}               re-read one file now (an editor buffer was saved or changed)
  shutdown
"""
import json, os, socket, socketserver, sys, threading, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import inject
import index as incindex
import refine as refiner

IDLE = float(os.environ.get('PHP_INCLUDE_LSP_IDLE', 900))      # seconds without a request before exiting
POLL = float(os.environ.get('PHP_INCLUDE_LSP_POLL', 3))        # watcher interval (mtime scan)
RELIST = 10                                                    # every RELIST polls, also look for new files
MAX_CHILD_ROOTS = 10                                           # repositories picked up below a workspace folder


def runtime_dir():
    base = os.environ.get('XDG_RUNTIME_DIR') or f'/tmp/php-include-lsp-{os.getuid()}-run'
    d = os.path.join(base, 'php-include-lsp')
    os.makedirs(d, mode=0o700, exist_ok=True)
    return d


def version():
    """Changes when any module of the daemon changes, so that clients can replace an outdated daemon."""
    here = os.path.dirname(os.path.abspath(__file__))
    return str(max(os.stat(os.path.join(here, f)).st_mtime_ns for f in os.listdir(here) if f.endswith('.py')))


STARTED = version()  # the code version this process was started with


class Daemon:
    def __init__(self):
        self.indexes = {}  # repository root -> Index
        self.lock = threading.RLock()
        self.last = time.time()
        self.stop = threading.Event()

    # ---- indexes ----
    def ensure(self, root):
        with self.lock:
            ix = self.indexes.get(root)
            if ix is None:
                ix = self.indexes[root] = incindex.Index(root)
                threading.Thread(target=self._build, args=(ix,), daemon=True).start()
            return ix

    def _build(self, ix):
        try:
            ix.build(parse_all=True)
        except Exception as e:
            sys.stderr.write(f'daemon: failed to build {ix.root}: {e}\n')
            ix.ready.set()
        sys.stderr.write(f'daemon: {ix.root}: {len(ix.mtimes)} files indexed\n')

    def index_for(self, path):
        found = inject.find_config(path)
        return self.ensure(found[0]) if found else None

    def roots_for(self, folder):
        """The mapping-file repository at or above folder; else the ones directly below it."""
        found = inject.find_config(os.path.join(folder, 'x'))
        if found:
            return [found[0]]
        out = []
        try:
            for name in sorted(os.listdir(folder)):
                d = os.path.join(folder, name)
                if os.path.isfile(os.path.join(d, inject.CONFIG_NAME)):
                    out.append(d)
        except OSError:
            pass
        return out[:MAX_CHILD_ROOTS]

    # ---- watcher ----
    def watch(self):
        n = 0
        while not self.stop.wait(POLL):
            n += 1
            with self.lock:
                items = list(self.indexes.values())
            for ix in items:
                if ix.ready.is_set():
                    try:
                        ix.poll(relist=(n % RELIST == 0))
                    except Exception as e:
                        sys.stderr.write(f'daemon: watcher failed for {ix.root}: {e}\n')
            if time.time() - self.last > IDLE:
                sys.stderr.write('daemon: idle, exiting\n')
                self.stop.set()

    # ---- requests ----
    def handle(self, method, p):
        self.last = time.time()
        if method == 'ping':
            with self.lock:
                roots = [{'root': r, 'ready': ix.ready.is_set(), 'parsed_all': ix.parsed_all.is_set(), 'files': len(ix.mtimes)}
                         for r, ix in self.indexes.items()]
            return {'pid': os.getpid(), 'version': STARTED, 'backend': incindex.BACKEND, 'roots': roots}
        if method == 'open':
            return {'roots': [self.ensure(r).root for r in self.roots_for(p['folder'])]}
        if method == 'shutdown':
            self.stop.set()
            return {}
        if method == 'refine':  # works before the index is ready, and without a mapping file
            ix = self.index_for(p['path'])
            ready = bool(ix and ix.ready.is_set())
            return {'indexed': ix is not None, 'ready': ready, 'root': ix.root if ix else None,
                    'diagnostics': refiner.refine(ix, p['path'], p.get('diagnostics') or [], p.get('hint', True))}
        path = p.get('path') or (os.path.join(p['root'], 'x') if p.get('root') else None)
        ix = self.index_for(path) if path else None
        if method == 'wait':
            return {'ready': bool(ix and ix.ready.wait(float(p.get('timeout', 60)))), 'indexed': ix is not None}
        if ix is None:
            return {'indexed': False, 'ready': False}
        if method == 'track':
            if ix.ready.is_set():
                ix.update(path)
                if ix.parsed_all.is_set():
                    ix.get_parse(path)
            return {'indexed': True, 'ready': ix.ready.is_set()}
        if not ix.ready.is_set():
            return {'indexed': True, 'ready': False, 'root': ix.root}
        if method == 'includers':
            refs = ix.includers_of(path)
            return {'indexed': True, 'ready': True, 'root': ix.root,
                    'includers': [{'src': r.src, 'line': r.inc.line, 'col': r.inc.col, 'end': r.inc.end, 'label': r.label, 'scope': r.inc.scope} for r in refs]}
        if method == 'classify':
            kind, info = ix.classify(path, p['line'], p['name'])
            return {'indexed': True, 'ready': True, 'root': ix.root, 'kind': kind, 'info': info}
        if method == 'resolve_include':
            return {'indexed': True, 'ready': True, 'root': ix.root, 'includes': ix.resolve(path, p['line'])}
        if method == 'variable_origin':
            kind, info = ix.origin(path, p['line'], p['name'])
            return {'indexed': True, 'ready': True, 'root': ix.root, 'kind': kind, 'info': info}
        if method == 'include_tree':
            return {'indexed': True, 'ready': True, 'root': ix.root, 'tree': ix.tree(path, int(p.get('depth', 2)))}
        raise ValueError(f'unknown method {method}')


def serve():
    d = runtime_dir()
    import fcntl
    lock = open(os.path.join(d, 'daemon.lock'), 'w')
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        return 0  # another daemon is already running
    sock_path = os.path.join(d, 'daemon.sock')
    try:
        os.unlink(sock_path)
    except OSError:
        pass
    daemon = Daemon()

    class Handler(socketserver.StreamRequestHandler):
        def handle(self):
            for line in self.rfile:
                try:
                    req = json.loads(line)
                    res = {'id': req.get('id'), 'result': daemon.handle(req['method'], req.get('params') or {})}
                except Exception as e:
                    res = {'id': None, 'error': f'{type(e).__name__}: {e}'}
                    sys.stderr.write(f'daemon: request failed: {e}\n')
                self.wfile.write(json.dumps(res).encode() + b'\n')
                self.wfile.flush()

    class Server(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
        daemon_threads = True

    srv = Server(sock_path, Handler)
    os.chmod(sock_path, 0o600)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    sys.stderr.write(f'daemon: listening on {sock_path} (pid {os.getpid()}, {incindex.BACKEND})\n')
    daemon.watch()
    srv.shutdown()
    try:
        os.unlink(sock_path)
    except OSError:
        pass
    return 0


if __name__ == '__main__':
    sys.exit(serve())
