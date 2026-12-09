"""Resolve constants inside include/require expressions with a per-repository mapping file.

Intelephense does not evaluate constants inside an include expression, so `include ROOT_PATH . 'check.php'`
cannot be followed when ROOT_PATH is defined dynamically (for example, to a production path that does not exist locally).
The mapping file lives at the repository root as .intelephense-inject.json (keep it out of git):

  {
    "constants": { "ROOT_PATH": "webroot/", "MODULES_PATH": "webroot/modules/" },
    "scopes": [ { "path": "webroot/admin/", "constants": { "TPL_PATH": "webroot/admin/tpl/" } } ],
    "wrappers": [ { "match": "Finder::get_path", "alternates": [["/tpl/", "/tpl_m/"]] } ]
  }

Values are paths relative to the repository root. `scopes` override `constants` only for files under `path`
(the longest matching path wins). `wrappers` describe helpers that wrap the path in an include, such as
`include Finder::get_path(TPL_PATH . 'x.tpl')`: when the wrapper call contains `match`, files obtained by replacing the
first occurrence of each `alternates` pair [from, to] are added as extra candidates when they exist.
"""
import glob, json, os, re

CONFIG_NAME = '.intelephense-inject.json'
MAX_CANDIDATES = 30  # when a variable turns into a glob and matches more files than this, the target is too vague to return

# What follows `include`. Anything wrapped in Class::method( or ->method( (nested wrappers and call chains included)
# is skipped, and the expression inside is read.
_WRAP = r'[A-Za-z_]\w*(?:(?:::|->)[A-Za-z_]\w*\(\s*\)\s*)*(?:::|->)[A-Za-z_]\w*\(\s*'
_STMT = re.compile(r'\b(?:include|require)(?:_once)?\b\s*\(?\s*(?:' + _WRAP + r')*')
# One element of the expression: CONSTANT / 'literal' / "literal (may contain {$var} or $var)" / $variable (subscripts and ->prop
# allowed) / __DIR__, __FILE__, dirname(__FILE__), dirname(__DIR__, 2), dirname(dirname(__FILE__)) ...
_DIRNAME = r'((?:dirname\s*\(\s*)*(?:__DIR__|__FILE__)(?:\s*,\s*\d+)?(?:\s*\))*)'
_PART = re.compile(r"""\s*(?:([A-Z][A-Z0-9_]*)(?![\w(:])|'((?:[^'\\]|\\.)*)'|"((?:[^"\\]|\\.)*)"|(\$[A-Za-z_]\w*(?:\[[^\]]*\]|->\w+)*)|""" + _DIRNAME + r""")\s*""")
_INTERP = re.compile(r'\{\$[^}]*\}|\$[A-Za-z_]\w*(?:\[[^\]]*\]|->\w+)*')


def find_config(file_path):
    """Walk up from file_path to find the mapping file. Returns (repository root, parsed JSON), or None."""
    d = os.path.dirname(os.path.abspath(file_path))
    while True:
        p = os.path.join(d, CONFIG_NAME)
        if os.path.isfile(p):
            try:
                with open(p, encoding='utf-8') as f:
                    return d, json.load(f)
            except Exception:
                return None
        parent = os.path.dirname(d)
        if parent == d:
            return None
        d = parent


def constants_for(root, cfg, file_path):
    consts = dict(cfg.get('constants') or {})
    rel = os.path.relpath(os.path.abspath(file_path), root).replace(os.sep, '/')
    best = None
    for sc in cfg.get('scopes') or []:
        p = (sc.get('path') or '').rstrip('/') + '/'
        if rel.startswith(p) and (best is None or len(p) > len(best[0])):
            best = (p, sc)
    if best:
        consts.update(best[1].get('constants') or {})
    return consts


def _with_alternates(root, paths, alternates):
    """Add same-named files found by replacing the first `from` with `to` in each path (the original path comes first)."""
    out = []
    for p in paths:
        if p not in out:
            out.append(p)
        rel = '/' + os.path.relpath(p, root).replace(os.sep, '/')
        if rel.startswith('/../'):
            continue
        for frm, to in alternates:
            if frm in rel:
                v = os.path.join(root, rel.replace(frm, to, 1).lstrip('/'))
                if os.path.isfile(v) and v not in out:
                    out.append(v)
    return out


_UNRESOLVED = object()  # a constant in the expression is not in the mapping


def _dir_of(expr, file_path):
    """The path that a __DIR__ / __FILE__ / dirname(...) expression stands for, or None without a file path."""
    if not file_path:
        return None
    path = os.path.abspath(file_path)
    k = expr.count('dirname')
    num = re.search(r',\s*(\d+)', expr)
    levels = k + (int(num.group(1)) - 1 if num else 0)
    if '__DIR__' in expr:
        path = os.path.dirname(path)
    for _ in range(levels):
        path = os.path.dirname(path)
    return path


def _parse(line, m, consts, root, file_path=None):
    """Read the expression of include statement m.
    Returns (end column, joined path, whether a variable became '*'), None if the expression cannot be read,
    or _UNRESOLVED if a constant is not in the mapping."""
    pos, parts, dynamic = m.end(), [], False
    while True:
        pm = _PART.match(line, pos)
        if not pm:
            break
        const, s1, s2, var, dirx = pm.groups()
        if const is not None:
            if const not in consts or root is None:
                return _UNRESOLVED
            parts.append(os.path.join(root, consts[const]))
        elif dirx is not None:
            d = _dir_of(dirx, file_path)
            if d is None:
                return _UNRESOLVED
            parts.append(d)
        elif var is not None:
            parts.append('*'); dynamic = True
        elif s1 is not None:
            parts.append(s1)
        else:
            if _INTERP.search(s2):
                s2 = _INTERP.sub('*', s2); dynamic = True
            parts.append(s2)
        pos = pm.end()
        if line.startswith('.', pos):
            pos += 1
        else:
            break
    if not parts:
        return None
    return pos, ''.join(parts), dynamic  # joined as-is, like PHP's `.` (constant values usually end with a slash)


def _targets(file_path, m, path, dynamic, root, wrappers):
    """Absolute paths of the existing files the joined path points to."""
    if dynamic and not re.sub(r'[*/.]', '', path):
        return []  # only variables: nothing to go on
    bases = [path] if os.path.isabs(path) else [os.path.join(os.path.dirname(file_path), path)] + (
        [os.path.join(root, path)] if root else [])
    out = []
    for b in bases:
        b = os.path.normpath(b)
        if dynamic:
            hits = sorted(h for h in glob.glob(b) if os.path.isfile(h))
        else:
            hits = [b] if os.path.isfile(b) else []
        for h in hits:
            if h not in out:
                out.append(h)
        if out:
            break  # prefer the first base that finds something (the directory of the file itself)
    if root:
        for w in wrappers or ():
            if w.get('match') and w['match'] in m.group(0):
                out = _with_alternates(root, out, w.get('alternates') or [])
    return out if len(out) <= MAX_CANDIDATES else []


def config_for(file_path):
    """(repository root, constants for this file, wrappers). (None, {}, []) when there is no mapping file."""
    found = find_config(file_path)
    if not found:
        return None, {}, []
    root, cfg = found
    return root, constants_for(root, cfg, file_path), cfg.get('wrappers') or []


def include_paths(file_path, line, col, consts=None, root=None, wrappers=None):
    """Absolute paths of the existing files the include statement at `col` (0-based, in characters) of `line` points to
    (empty if it cannot be resolved). A variable in the expression ({$x}, . $x .) becomes `*` and matching files are listed
    (empty if there are more than MAX_CANDIDATES). Literal relative paths resolve even without a mapping file."""
    if consts is None:
        root, consts, wrappers = config_for(file_path)
    for m in _STMT.finditer(line):
        r = _parse(line, m, consts, root, file_path)
        if r is _UNRESOLVED:
            return []
        if r is None:
            continue
        end, path, dynamic = r
        # only when the cursor is inside this statement (from the keyword to the end of the expression)
        if not (m.start() <= col <= end):
            continue
        return _targets(file_path, m, path, dynamic, root, wrappers)
    return []


def _bases(file_path, path, root):
    """Candidate absolute paths for a joined path: relative to the including file's directory, then to the repository root."""
    if os.path.isabs(path):
        return [os.path.normpath(path)]
    out = [os.path.normpath(os.path.join(os.path.dirname(file_path), path))]
    if root:
        out.append(os.path.normpath(os.path.join(root, path)))
    return out


def scan_line(file_path, line, consts, root, wrappers=None):
    """Every include statement in `line`, for the reverse index: [(start col, end col, exact, patterns)].

    exact    : [(absolute path, label)] of existing files for an include without variables. The label is 'exact', or
               'candidate' for a file found through a wrapper's `alternates`
    patterns : [(absolute glob pattern, label 'fuzzy')] for an include with variables. Nothing is expanded here; matching
               against a concrete file is done lazily by the caller, so files added later are picked up without re-scanning
    A statement that cannot be resolved (unknown constant, unreadable expression, only variables) comes back with both lists
    empty, so that callers can tell there is an include whose target is unknown."""
    out = []
    for m in _STMT.finditer(line):
        r = _parse(line, m, consts, root, file_path)
        if r is None or r is _UNRESOLVED:
            out.append((m.start(), m.end(), [], []))
            continue
        end, path, dynamic = r
        alts = []
        if root:
            for w in wrappers or ():
                if w.get('match') and w['match'] in m.group(0):
                    alts += w.get('alternates') or []
        if dynamic:
            if not re.sub(r'[*/.]', '', path):
                out.append((m.start(), end, [], []))  # only variables: nothing to go on
                continue
            pats = []
            for b in _bases(file_path, path, root):
                for cand in [b] + [b.replace(frm, to, 1) for frm, to in alts if frm in b]:
                    if cand not in pats:
                        pats.append(cand)
            out.append((m.start(), end, [], [(p, 'fuzzy') for p in pats]))
            continue
        exact = []
        for b in _bases(file_path, path, root):
            if os.path.isfile(b):
                exact.append((b, 'exact'))
                for frm, to in alts:
                    rel = '/' + os.path.relpath(b, root).replace(os.sep, '/')
                    if frm in rel:
                        v = os.path.join(root, rel.replace(frm, to, 1).lstrip('/'))
                        if os.path.isfile(v) and (v, 'candidate') not in exact:
                            exact.append((v, 'candidate'))
                break  # prefer the first base that finds something
        out.append((m.start(), end, exact, []))
    return out


def include_path(file_path, line, col, consts=None, root=None, wrappers=None):
    """The first result of include_paths, or None."""
    r = include_paths(file_path, line, col, consts, root, wrappers)
    return r[0] if r else None
