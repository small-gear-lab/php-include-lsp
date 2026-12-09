"""MCP server (stdio, newline-delimited JSON-RPC) exposing the include index of the resident daemon as tools.
Hand-written and dependency free: initialize, ping, tools/list, tools/call. The index itself lives in the daemon."""
import json, os, sys, threading

import daemon_client

PROTOCOL = '2025-06-18'
READY_WAIT = 20  # seconds a tool call waits for the index to be built; after that it answers provisionally

FILE = {'type': 'string', 'description': 'PHP / template file, absolute or relative to the working directory'}
TOOLS = [
    {'name': 'who_includes',
     'description': 'Files that include the given file (reverse include index). Each includer has a label: exact (static include), '
                    'candidate (a same-named file reached through a wrapper alternate) or fuzzy (an include with variables whose pattern matches).',
     'inputSchema': {'type': 'object', 'properties': {'file': FILE}, 'required': ['file']}},
    {'name': 'resolve_include',
     'description': 'The files that the include/require statement(s) on a line point to (constants resolved through the repository mapping file).',
     'inputSchema': {'type': 'object', 'properties': {'file': FILE, 'line': {'type': 'integer', 'description': '1-based line number'}},
                     'required': ['file', 'line']}},
    {'name': 'variable_origin',
     'description': 'Where a variable comes from at a line, through the include flow (earlier definitions in the file, files included earlier, '
                    'and the including files up to their include line), and how reliable the path is (exact edges are statically resolved; '
                    'that is a statement about the include edges, not a guarantee that the variable is set at run time).',
     'inputSchema': {'type': 'object', 'properties': {'file': FILE, 'line': {'type': 'integer', 'description': '1-based line number'},
                                                      'name': {'type': 'string', 'description': 'variable name, with or without $'}},
                     'required': ['file', 'line', 'name']}},
    {'name': 'include_tree',
     'description': 'What a file includes and what includes it, as trees of the given depth (default 2).',
     'inputSchema': {'type': 'object', 'properties': {'file': FILE, 'depth': {'type': 'integer', 'description': 'default 2, at most 5'}},
                     'required': ['file']}},
]


class ToolError(Exception):
    pass


_tl = threading.local()  # the meta of the reply that a tool call is answering from (each call runs in its own thread)


def _ask(method, params):
    """A request to the daemon. It waits a little for the index of the file's repository; if the index is still being built
    the answer is provisional (see `_provisional`)."""
    try:
        daemon_client.call('wait', {'path': params['path'], 'timeout': READY_WAIT}, READY_WAIT + 10)
        r = daemon_client.call(method, params, 120)
    except daemon_client.DaemonError as e:
        if e.code == 'no_mapping_file':
            raise ToolError('No .intelephense-inject.json was found at or above this file, so there is no include index for it '
                            '(create one with `php-include-lsp init`).')
        raise
    _tl.meta = r['meta']
    return r


def _provisional(meta):
    p = meta['progress']
    return (f"\n\n[provisional: the include index is still being built ({p['done']} of {p['total']} files read), so includers "
            f"and include flows may be missing from this answer; ask again shortly]")


def _file(args):
    f = args.get('file')
    if not f:
        raise ToolError('`file` is required')
    return os.path.realpath(os.path.expanduser(f))


def _line(args):
    n = args.get('line')
    if not isinstance(n, int) or n < 1:
        raise ToolError('`line` must be a 1-based integer')
    return n - 1


def _rel(root, p):
    return os.path.relpath(p, root)


def who_includes(args):
    path = _file(args)
    r = _ask('includers', {'path': path})
    root, refs = r['meta']['root'], r['includers']
    if not refs:
        return f'No file includes {_rel(root, path)}.'
    lines = [f"{x['label']:<9} {_rel(root, x['src'])}:{x['line'] + 1}" + ('' if x['scope'] == 0 else '  (inside a function)') for x in refs]
    sure = sum(1 for x in refs if x['label'] != 'fuzzy')
    return f'{len(refs)} include statement(s) reach {_rel(root, path)} ({sure} exact/candidate, {len(refs) - sure} fuzzy):\n' + '\n'.join(lines)


def resolve_include(args):
    path, line = _file(args), _line(args)
    r = _ask('resolve_include', {'path': path, 'line': line})
    root, incs = r['meta']['root'], r['includes']
    if not incs:
        return f'No include statement on {_rel(root, path)}:{line + 1}.'
    out = []
    for i in incs:
        head = f"include at column {i['col'] + 1}"
        if not i['known']:
            out.append(head + ': target unknown (an unmapped constant, only variables, or a file that does not exist)')
        elif i['vague']:
            out.append(head + ': pattern too vague (matches more than 30 files)')
        elif not i['targets']:
            out.append(head + ': matches no existing file')
        else:
            out.append(head + ':\n' + '\n'.join(f"  {t['label']:<9} {_rel(root, t['file'])}" for t in i['targets']))
    return '\n'.join(out)


def variable_origin(args):
    path, line = _file(args), _line(args)
    name = (args.get('name') or '').lstrip('$')
    if not name:
        raise ToolError('`name` is required')
    r = _ask('variable_origin', {'path': path, 'line': line, 'name': name})
    root, kind, info = r['meta']['root'], r['kind'], r['info']
    where = f'${name} at {_rel(root, path)}:{line + 1}'
    if kind == 'own':
        return f'{where} is defined earlier in the same file (line {info['line'] + 1}).'
    if kind == 'inherited':
        return f'{where} is defined in {_rel(root, info['file'])}:{info['line'] + 1}, reached through exact include edges only (statically resolved; not a guarantee that it is set at run time).'
    if kind == 'maybe':
        return f'{where} may be defined in {_rel(root, info['file'])}:{info['line'] + 1}, but only through a candidate or fuzzy include edge (less reliable).'
    if kind == 'missing':
        return f'{where} is not defined in any of the {info} includers.'
    if kind == 'undefined':
        return f'{where} is not defined in this function (functions do not inherit variables through includes).'
    return f'{where}: the include flow cannot be followed (no includers, or an include with an unknown target), so the origin is unknown.'


def _render(root, node, indent, out, top=False):
    if top:
        out.append(_rel(root, node['file']))
    for c in node['children']:
        out.append('  ' * indent + f"{_rel(root, c['file'])}:{c['line'] + 1} [{c['label']}]")
        _render(root, c, indent + 1, out)
    if node['more']:
        out.append('  ' * indent + f"... {node['more']} more")


def include_tree(args):
    path = _file(args)
    depth = max(1, min(int(args.get('depth') or 2), 5))
    r = _ask('include_tree', {'path': path, 'depth': depth})
    root, t = r['meta']['root'], r['tree']
    out = ['Includes:']
    _render(root, t['includes'], 1, out, top=False)
    if len(out) == 1:
        out.append('  (nothing)')
    out.append('Included by:')
    n = len(out)
    _render(root, t['included_by'], 1, out, top=False)
    if len(out) == n:
        out.append('  (nothing)')
    return '\n'.join(out)


HANDLERS = {'who_includes': who_includes, 'resolve_include': resolve_include, 'variable_origin': variable_origin, 'include_tree': include_tree}


def respond(msg):
    method, mid, params = msg.get('method'), msg.get('id'), msg.get('params') or {}
    if method == 'initialize':
        return {'protocolVersion': params.get('protocolVersion') or PROTOCOL, 'capabilities': {'tools': {}},
                'serverInfo': {'name': 'php-include-lsp', 'version': '0.1.0'}}
    if method == 'ping':
        return {}
    if method == 'tools/list':
        return {'tools': TOOLS}
    if method == 'tools/call':
        fn = HANDLERS.get(params.get('name'))
        if fn is None:
            raise KeyError(f"unknown tool {params.get('name')}")
        _tl.meta = None
        try:
            text, err = fn(params.get('arguments') or {}), False
            if _tl.meta and _tl.meta.get('provisional'):
                text += _provisional(_tl.meta)
        except ToolError as e:
            text, err = str(e), True
        except Exception as e:
            text, err = f'{type(e).__name__}: {e}', True
        return {'content': [{'type': 'text', 'text': text}], 'isError': err}
    raise KeyError(method)


def main():
    out_lock = threading.Lock()

    def send(obj):
        with out_lock:
            sys.stdout.write(json.dumps(obj) + '\n')
            sys.stdout.flush()

    def handle(msg):
        mid = msg.get('id')
        try:
            res = respond(msg)
            if mid is not None:
                send({'jsonrpc': '2.0', 'id': mid, 'result': res})
        except KeyError as e:
            if mid is not None:
                send({'jsonrpc': '2.0', 'id': mid, 'error': {'code': -32601, 'message': f'method not found: {e}'}})
        except Exception as e:
            if mid is not None:
                send({'jsonrpc': '2.0', 'id': mid, 'error': {'code': -32603, 'message': f'{type(e).__name__}: {e}'}})

    # start indexing the working directory right away, so that the first tool call finds the index (nearly) ready
    threading.Thread(target=lambda: _quiet(daemon_client.call, 'open', {'folder': os.getcwd()}), daemon=True).start()
    def heartbeat():  # keep the daemon from exiting as idle while this server is alive
        import time
        while True:
            time.sleep(300)
            _quiet(daemon_client.call, 'ping', {})
    threading.Thread(target=heartbeat, daemon=True).start()
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        # tool calls can wait for the index: handle each request in its own thread
        threading.Thread(target=handle, args=(msg,), daemon=True).start()
    return 0


def _quiet(fn, *a):
    try:
        fn(*a)
    except Exception as e:
        sys.stderr.write(f'php-include-lsp mcp: {e}\n')
