"""Sort "undefined variable" diagnostics (Intelephense P1008) by the include flow, and add a hint listing the includers.
Shared by every front-end through the daemon's `refine` method (the LSP proxy, the Neovim client)."""
import os, re

import index as incindex

_plain = {}  # path -> (mtime, result of scope.parse): to tell the global scope from function scopes without an index


def in_global_scope(path, line):
    try:
        mt = os.stat(path).st_mtime_ns
        c = _plain.get(path)
        if not c or c[0] != mt:
            with open(path, encoding='utf-8', errors='replace') as f:
                c = _plain[path] = (mt, incindex.scope.parse(f.read()))
        return incindex.scope.scope_at(c[1]['scopes'], line) == 0
    except Exception:
        return True


def refine(ix, path, diags, hint=True):
    """ix is the Index of the file's repository, or None (no mapping file). Returns the new diagnostics (LSP objects).
    Until the index is ready (or without a mapping file) the global-scope P1008 are dropped, like intelephense's "local"."""
    ready = ix is not None and ix.ready.is_set()
    root = ix.root if ix is not None else None
    out = []
    for d in diags:
        if d.get('code') == 'P1008':
            m = re.search(r'\$([A-Za-z_]\w*)', d.get('message', ''))
            line = d['range']['start']['line']
            if not ready:
                if in_global_scope(path, line):
                    continue
            elif m:
                kind, info = ix.classify(path, line, m.group(1))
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
    if ready and hint:
        refs = ix.includers_of(path)
        if refs:
            def fmt(rs):
                shown = ', '.join(f'{os.path.relpath(r.src, root)}:{r.inc.line + 1}' for r in rs[:5])
                return shown + (f' and {len(rs) - 5} more' if len(rs) > 5 else '')
            sure = [r for r in refs if r.label != 'fuzzy']
            maybe = [r for r in refs if r.label == 'fuzzy']
            parts = []
            if sure:
                parts.append(f'Included by {len(sure)} file(s): {fmt(sure)}')
            if maybe:
                parts.append(f'possibly by {len(maybe)} more through dynamic includes: {fmt(maybe)}')
            zero = {'start': {'line': 0, 'character': 0}, 'end': {'line': 0, 'character': 0}}
            out.append({'range': zero, 'severity': 4, 'source': 'include-index', 'code': 'include-index', 'message': '; '.join(parts)})
    return out
