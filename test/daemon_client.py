"""Client of the resident daemon (the Rust `php-include-daemon`): starts it on demand and replaces an outdated one.

A reply is {"id", "ok": true, "result", "meta"} or {"id", "ok": false, "error": {"code", "message"}}. `call` returns the
result with the `meta` of the reply under the key "meta": {"root", "state": "indexing"|"ready", "provisional", "progress"}.
`meta["provisional"]` is true while the index is still being built: the answer is made of the files read so far."""
import json, os, socket, subprocess, threading, time

PROTOCOL = 1  # the shape of the requests and replies; the daemon reports its own in `ping`
_HERE = os.path.dirname(os.path.abspath(__file__))
BINARY = os.path.normpath(os.path.join(_HERE, '..', 'target', 'release', 'php-include-daemon'))
_lock = threading.Lock()
_checked = False


class DaemonError(RuntimeError):
    def __init__(self, code, message):
        super().__init__(f'{code}: {message}')
        self.code, self.message = code, message


def runtime_dir():
    base = os.environ.get('XDG_RUNTIME_DIR') or f'/tmp/php-include-lsp-{os.getuid()}-run'
    d = os.path.join(base, 'php-include-lsp')
    os.makedirs(d, mode=0o700, exist_ok=True)
    return d


def _sock_path():
    return os.path.join(runtime_dir(), 'daemon.sock')


def _request(method, params, timeout):
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(timeout)
    try:
        s.connect(_sock_path())
        s.sendall(json.dumps({'id': 1, 'method': method, 'params': params}).encode() + b'\n')
        buf = b''
        while not buf.endswith(b'\n'):
            chunk = s.recv(65536)
            if not chunk:
                break
            buf += chunk
    finally:
        s.close()
    res = json.loads(buf)
    if 'ok' not in res:  # the reply of the Python daemon of an older version
        raise DaemonError('outdated_daemon', 'the daemon speaks an older protocol')
    if not res.get('ok'):
        e = res.get('error') or {}
        raise DaemonError(e.get('code', 'unknown'), e.get('message', ''))
    result = res.get('result') or {}
    result['meta'] = res.get('meta')
    return result


def _spawn():
    if not os.access(BINARY, os.X_OK):
        raise RuntimeError(f'{BINARY} is missing; run `cargo build --release` in {os.path.dirname(_HERE)}')
    log = open(os.path.join(runtime_dir(), 'daemon.log'), 'ab')
    subprocess.Popen([BINARY], stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
    for _ in range(100):
        time.sleep(0.05)
        try:
            return _request('ping', {}, 2)
        except OSError:
            continue
    raise RuntimeError('the daemon did not start; see ' + os.path.join(runtime_dir(), 'daemon.log'))


def _up_to_date(info):
    try:
        return info.get('protocol') == PROTOCOL and info['binary']['mtime_ns'] == str(os.stat(BINARY).st_mtime_ns)
    except OSError:
        return False


def ensure():
    """Make sure an up-to-date daemon is running."""
    global _checked
    with _lock:
        if _checked:
            return
        try:
            info = _request('ping', {}, 2)
        except OSError:
            info = _spawn()
        except DaemonError as e:
            if e.code != 'outdated_daemon':
                raise
            info = {}
        if not _up_to_date(info):  # the daemon was started from an older build, or speaks another protocol
            try:
                _request('shutdown', {}, 2)
            except (OSError, DaemonError):  # (an older daemon answers `shutdown` in its own format, and stops)
                pass
            for _ in range(100):  # wait for the socket to go away
                if not os.path.exists(_sock_path()):
                    break
                time.sleep(0.05)
            _spawn()
        _checked = True


def call(method, params=None, timeout=30):
    ensure()
    try:
        return _request(method, params or {}, timeout)
    except OSError:  # the daemon exited in the meantime (idle): start it again once
        global _checked
        _checked = False
        ensure()
        return _request(method, params or {}, timeout)
