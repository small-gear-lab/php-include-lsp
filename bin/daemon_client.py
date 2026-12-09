"""Client of the resident daemon (daemon.py): starts it on demand and replaces an outdated one."""
import json, os, socket, subprocess, sys, threading, time

import daemon

_HERE = os.path.dirname(os.path.abspath(__file__))
_lock = threading.Lock()
_checked = False


def _sock_path():
    return os.path.join(daemon.runtime_dir(), 'daemon.sock')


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
    if 'error' in res:
        raise RuntimeError(res['error'])
    return res['result']


def _spawn():
    log = open(os.path.join(daemon.runtime_dir(), 'daemon.log'), 'ab')
    subprocess.Popen([sys.executable, os.path.join(_HERE, 'daemon.py')], stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                     start_new_session=True)
    for _ in range(100):
        time.sleep(0.05)
        try:
            return _request('ping', {}, 2)
        except OSError:
            continue
    raise RuntimeError('the daemon did not start; see ' + os.path.join(daemon.runtime_dir(), 'daemon.log'))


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
        if info.get('version') != daemon.version():  # the code changed since the daemon started
            try:
                _request('shutdown', {}, 2)
            except OSError:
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
