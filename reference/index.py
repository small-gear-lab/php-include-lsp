"""A reverse include index and variable scope inheritance across include boundaries.

One Index per repository (the directory that holds .intelephense-inject.json).
  out : file -> its include edges (read with regexes; fast)
  inc : exact target file -> the set of files that include it (hash index)
  fz  : including file -> its fuzzy edges (includes with variables, kept as glob patterns and matched lazily)
Variable definitions and scopes are read with the scope backend only for the files that need them (cached by mtime).

Edges and labels
  exact     an include without variables (`include ROOT . 'a.php'`)
  candidate a same-named file found through a wrapper's `alternates` (for example a mobile template)
  fuzzy     an include with variables (`include "parts/{$name}.tpl"`). It is NOT expanded when the index is built; a
            reverse lookup matches the queried path against the pattern. Files added later are picked up without re-scanning,
            and a pattern with many matches does not blow up the edge count

How inheritance works (PHP expands an included file into the variable scope of the include statement):
  - A variable in a file is defined by (1) an earlier definition in the file itself, (2) a definition in a file included earlier,
    or (3) for the global scope, a variable available in an including file up to its include line
  - A definition found only through candidate / fuzzy edges is reported as weaker ("maybe") than one found through exact edges
  - Conditional includes and execution order are not considered (only the line order)
"""
import glob, os, re, subprocess, threading
from collections import namedtuple

import inject
try:
    import scope_ts as scope  # tree-sitter based (accurate); see requirements.txt
except ImportError:
    import scope          # regex based fallback, no dependencies

BACKEND = scope.__name__
PATTERNS = ('*.php', '*.tpl', '*.inc', '*.phtml')
MAX_TARGETS = 5       # when one include has more candidates than this, only the first ones are examined
MAX_MATCHES = 30      # a pattern that matches more files than this is too vague to follow
MAX_INCLUDERS = 300   # a file with more includers than this (a shared part) has an "unknown" inheritance flow
STRENGTH = {'exact': 2, 'candidate': 1, 'fuzzy': 0}
_QUICK = re.compile(r'\b(?:include|require)(?:_once)?\b')


class Inc(namedtuple('Inc', 'line col end scope exact patterns')):
    """An include statement in PHP code. exact: ((path, label), ...); patterns: ((glob pattern, label), ...)"""
    __slots__ = ()

    @property
    def known(self):
        """False when nothing is known about the target (unmapped constant, only variables, a file that does not exist)"""
        return bool(self.exact or self.patterns)


Ref = namedtuple('Ref', 'src inc label')  # an includer of a file: the including file, its include statement, and the edge label


def _glob_regex(pattern):
    """A glob pattern in which `*` does not cross a slash, as a compiled regex."""
    return re.compile('[^/]*'.join(re.escape(p) for p in pattern.split('*')) + r'\Z')


class Index:
    def __init__(self, root):
        self.root = root
        self.lock = threading.RLock()
        found = inject.find_config(os.path.join(root, 'x'))
        self.cfg = found[1] if found else {}
        self.wrappers = self.cfg.get('wrappers') or []
        self.out = {}      # path -> [(line, col, end, exact, patterns)]
        self.inc = {}      # exact target -> set(src)
        self.fz = {}       # src -> [(prefix, regex, label, line, col)]
        self.parsed = {}   # path -> (mtime_ns, result of scope.parse)
        self.incs = {}     # path -> (mtime_ns, [Inc])
        self.globs = {}    # pattern -> [matching files] (cleared on every update)
        self.mtimes = {}   # path -> mtime_ns when the file was last read (for the watcher)
        self.ready = threading.Event()       # include edges are indexed
        self.parsed_all = threading.Event()  # variable definitions of every file are parsed

    # ---- build and update ----
    def list_files(self):
        try:
            r = subprocess.run(['git', '-C', self.root, 'ls-files', '-z', '--cached', '--others', '--exclude-standard', '--'] + list(PATTERNS),
                               capture_output=True, text=True, timeout=60)
            if r.returncode == 0:
                return [os.path.join(self.root, f) for f in r.stdout.split('\0') if f]
        except Exception:
            pass
        out = []
        for d, _, fs in os.walk(self.root):
            if '/.git' in d:
                continue
            out += [os.path.join(d, f) for f in fs if f.endswith(('.php', '.tpl', '.inc', '.phtml'))]
        return out

    def build(self, parse_all=False):
        files = self.list_files()
        for p in files:
            self.update(p)
        self.ready.set()
        if parse_all:  # a request then only reads the finished index
            for p in files:
                self.get_parse(p)
            self.parsed_all.set()

    def poll(self, relist=False):
        """Watcher step: re-read the files whose mtime changed or that are gone; with relist, also pick up new files.
        -> number of files touched."""
        n = 0
        for p, mt in list(self.mtimes.items()):
            try:
                cur = os.stat(p).st_mtime_ns
            except OSError:
                cur = None
            if cur != mt:
                self.update(p); n += 1
                if self.parsed_all.is_set() and cur is not None:
                    self.get_parse(p)
        if relist:
            known = set(self.mtimes)
            files = set(self.list_files())
            for p in files - known:
                self.update(p); n += 1
                if self.parsed_all.is_set():
                    self.get_parse(p)
        return n

    def _scan(self, path):
        try:
            with open(path, encoding='utf-8', errors='replace') as f:
                text = f.read()
        except OSError:
            return None
        if not _QUICK.search(text):
            return []
        consts = inject.constants_for(self.root, self.cfg, path)
        out, done = [], set()
        for m in _QUICK.finditer(text):
            a = text.rfind('\n', 0, m.start()) + 1
            if a in done:
                continue
            done.add(a)
            b = text.find('\n', m.end())
            line = text[a:b if b >= 0 else len(text)].rstrip('\r')
            ln = text.count('\n', 0, a)
            for col, end, exact, patterns in inject.scan_line(path, line, consts, self.root, self.wrappers):
                out.append((ln, col, end, tuple(exact), tuple(patterns)))
        return out

    def update(self, path):
        """Re-read path and replace its entries in the index (remove them if the file is gone)."""
        try:
            mt = os.stat(path).st_mtime_ns
        except OSError:
            mt = None
        outs = self._scan(path)
        with self.lock:
            if mt is None or outs is None:
                self.mtimes.pop(path, None)
            else:
                self.mtimes[path] = mt
            for _, _, _, exact, _ in self.out.get(path, ()):
                for t, _ in exact:
                    self.inc.get(t, set()).discard(path)
            self.fz.pop(path, None)
            self.parsed.pop(path, None); self.incs.pop(path, None)
            self.globs.clear()
            if outs is None:
                self.out.pop(path, None)
                return
            self.out[path] = outs
            for line, col, _, exact, patterns in outs:
                for t, _ in exact:
                    self.inc.setdefault(t, set()).add(path)
                for pat, label in patterns:
                    self.fz.setdefault(path, []).append((pat.split('*', 1)[0], _glob_regex(pat), label, line, col))

    def sync(self):
        """Reflect added, removed and modified files across the whole repository."""
        files = set(self.list_files())
        with self.lock:
            for p in list(self.out):
                if p not in files:
                    self.update(p)
        for p in files:
            if p not in self.out:
                self.update(p)

    # ---- lookups ----
    def get_parse(self, path):
        try:
            mt = os.stat(path).st_mtime_ns
        except OSError:
            return {'scopes': [], 'defs': {}, 'includes': []}
        with self.lock:
            c = self.parsed.get(path)
            if c and c[0] == mt:
                return c[1]
        try:
            with open(path, encoding='utf-8', errors='replace') as f:
                r = scope.parse(f.read())
        except Exception:
            return {'scopes': [], 'defs': {}, 'includes': []}  # not cached: a failure may be transient
        with self.lock:
            self.parsed[path] = (mt, r)
        return r

    def includes_of(self, path):
        """The include statements of path (only those in PHP code; the word in comments or HTML is ignored)."""
        with self.lock:
            outs = self.out.get(path)
        if not outs:
            return []
        try:
            mt = os.stat(path).st_mtime_ns
        except OSError:
            return []
        with self.lock:
            c = self.incs.get(path)
            if c and c[0] == mt:
                return c[1]
        pos = {(l, c): sc for l, c, sc in self.get_parse(path)['includes']}
        res = []
        for line, col, end, exact, patterns in outs:
            sc = pos.get((line, col))
            if sc is not None:
                res.append(Inc(line, col, end, sc, exact, patterns))
        with self.lock:
            self.incs[path] = (mt, res)
        return res

    def includers_of(self, path):
        """[Ref] for every file that includes `path`: exact / candidate edges from the hash index, then fuzzy edges
        matched lazily against their patterns. Ordered by label strength, file name and line."""
        refs = {}
        with self.lock:
            srcs = sorted(self.inc.get(path, ()))
            fuzzy = [(s, items) for s, items in self.fz.items()]
        for s in srcs:
            for inc in self.includes_of(s):
                for p, label in inc.exact:
                    if p == path:
                        refs[(s, inc.line, inc.col)] = Ref(s, inc, label)
        for s, items in fuzzy:
            hits = [(line, col, label) for prefix, rx, label, line, col in items if path.startswith(prefix) and rx.match(path)]
            if hits:
                by_pos = {(i.line, i.col): i for i in self.includes_of(s)}
                for line, col, label in hits:
                    if (line, col) in by_pos and (s, line, col) not in refs:
                        refs[(s, line, col)] = Ref(s, by_pos[(line, col)], label)
        return sorted(refs.values(), key=lambda r: (-STRENGTH[r.label], r.src, r.inc.line))

    def targets_of(self, inc):
        """([(file, label)], vague): the files an include may pull in. Patterns are expanded lazily here.
        vague is True when a pattern matches more than MAX_MATCHES files."""
        out, vague = list(inc.exact), False
        for pat, label in inc.patterns:
            with self.lock:
                hits = self.globs.get(pat)
            if hits is None:
                hits = sorted(h for h in glob.glob(pat) if os.path.isfile(h))
                with self.lock:
                    self.globs[pat] = hits
            if len(hits) > MAX_MATCHES:
                vague = True
                continue
            out += [(h, label) for h in hits if (h, label) not in out]
        return out, vague

    # ---- variable scope inheritance ----
    def _included_defines(self, path, name, seen):
        """Whether including path defines `name` in its global scope (includes inside it count too)
        -> (file, line, strength) or None."""
        if ('i', path) in seen:
            return None
        seen.add(('i', path))
        line = self.get_parse(path)['defs'].get((0, name))
        if line is not None:
            return (path, line, 2)
        for inc in self.includes_of(path):
            if inc.scope == 0:
                for t, label in self.targets_of(inc)[0][:MAX_TARGETS]:
                    r = self._included_defines(t, name, seen)
                    if r:
                        return (r[0], r[1], min(r[2], STRENGTH[label]))
        return None

    def find_var(self, path, sc, line, name, seen, own=True):
        """Whether `name` is already defined at `line` of scope `sc` of path -> (defining file, line, strength) or None.
        strength is 2 when found through exact edges only, less when a candidate / fuzzy edge was needed.
        With own=False, definitions in path itself are skipped (Intelephense already looked at them and said "undefined")."""
        if own:
            l = self.get_parse(path)['defs'].get((sc, name))
            if l is not None and l <= line:
                return (path, l, 2)
        for inc in self.includes_of(path):
            if inc.scope == sc and inc.line <= line:
                for t, label in self.targets_of(inc)[0][:MAX_TARGETS]:
                    r = self._included_defines(t, name, seen)
                    if r:
                        return (r[0], r[1], min(r[2], STRENGTH[label]))
        if sc == 0:
            for ref in self.includers_of(path)[:MAX_INCLUDERS]:
                if ('u', ref.src, ref.inc.line) in seen:
                    continue
                seen.add(('u', ref.src, ref.inc.line))
                r = self.find_var(ref.src, ref.inc.scope, ref.inc.line, name, seen)
                if r:
                    return (r[0], r[1], min(r[2], STRENGTH[ref.label]))
        return None

    def _target_uncertain(self, path, seen):
        if ('t', path) in seen:
            return False
        seen.add(('t', path))
        for inc in self.includes_of(path):
            if inc.scope == 0 and self._include_uncertain(inc, seen):
                return True
        return False

    def _include_uncertain(self, inc, seen):
        if not inc.known:
            return True
        targets, vague = self.targets_of(inc)
        if vague or not targets:
            return True  # a vague pattern, or a pattern / path that matches no existing file
        return any(self._target_uncertain(t, seen) for t, _ in targets[:MAX_TARGETS])

    def uncertain(self, path, sc, line, seen):
        """Whether the flow up to `line` of scope `sc` of path contains an include whose target is unknown
        (unmapped constant, a vague or empty pattern)."""
        for inc in self.includes_of(path):
            if inc.scope == sc and inc.line <= line and self._include_uncertain(inc, seen):
                return True
        if sc == 0:
            refs = self.includers_of(path)
            if len(refs) > MAX_INCLUDERS:
                return True
            for ref in refs:
                if ('u', ref.src, ref.inc.line) in seen:
                    continue
                seen.add(('u', ref.src, ref.inc.line))
                if self.uncertain(ref.src, ref.inc.scope, ref.inc.line, seen):
                    return True
        return False

    def classify(self, path, line, name):
        """When Intelephense says "$name is undefined" at `line` (0-based) of path, what the include flow says:
        ('inherited', (file, line)) : defined in another file, reached through exact edges only
        ('maybe', (file, line))     : defined in another file, but only through a candidate or fuzzy edge
        ('missing', count)          : the includers are known, but none of them defines it
        ('drop', None)              : the flow is unknown (no includers, or an include with an unknown target); stay silent
        ('keep', None)              : inside a function; leave Intelephense's verdict as it is"""
        sc = scope.scope_at(self.get_parse(path)['scopes'], line)
        r = self.find_var(path, sc, line, name, set(), own=False)
        if r:
            return ('inherited' if r[2] == 2 else 'maybe'), (r[0], r[1])
        if self.uncertain(path, sc, line, set()):
            return 'drop', None
        if sc == 0:
            n = len(self.includers_of(path))
            return ('missing', n) if n else ('drop', None)
        return 'keep', None

    # ---- queries for explicit tools (MCP) ----
    def resolve(self, path, line):
        """The include statements on `line` (0-based) of path and what each points to:
        [{col, scope, known, vague, targets: [(file, label)]}]"""
        out = []
        for inc in self.includes_of(path):
            if inc.line == line:
                targets, vague = self.targets_of(inc)
                out.append({'col': inc.col, 'scope': inc.scope, 'known': inc.known, 'vague': vague, 'targets': targets})
        return out

    def origin(self, path, line, name):
        """Where `name` comes from at `line` (0-based) of path:
        ('own', (file, line)) defined earlier in the file itself / ('inherited', ...) through exact edges /
        ('maybe', ...) only through a candidate or fuzzy edge / ('missing', n) none of the n includers defines it /
        ('unknown', None) the flow cannot be followed / ('undefined', None) inside a function: no inheritance"""
        sc = scope.scope_at(self.get_parse(path)['scopes'], line)
        r = self.find_var(path, sc, line, name, set(), own=True)
        if r:
            kind = 'own' if r[0] == path else ('inherited' if r[2] == 2 else 'maybe')
            return kind, (r[0], r[1])
        if self.uncertain(path, sc, line, set()):
            return 'unknown', None
        if sc == 0:
            n = len(self.includers_of(path))
            return ('missing', n) if n else ('unknown', None)
        return 'undefined', None

    def tree(self, path, depth, breadth=30, budget=300):
        """{'includes': node, 'included_by': node}; node = {file, label, line, children, more}. Cycles are cut."""
        left = [budget]

        def down(p, label, line, d, seen):
            node = {'file': p, 'label': label, 'line': line, 'children': [], 'more': 0}
            if d == 0 or p in seen:
                return node
            kids = []
            for inc in self.includes_of(p):
                for t, lb in self.targets_of(inc)[0][:MAX_TARGETS]:
                    kids.append((t, lb, inc.line))
            for t, lb, ln in kids[:breadth]:
                if left[0] <= 0:
                    break
                left[0] -= 1
                node['children'].append(down(t, lb, ln, d - 1, seen | {p}))
            node['more'] = len(kids) - len(node['children'])
            return node

        def up(p, label, line, d, seen):
            node = {'file': p, 'label': label, 'line': line, 'children': [], 'more': 0}
            if d == 0 or p in seen:
                return node
            refs = self.includers_of(p)
            for r in refs[:breadth]:
                if left[0] <= 0:
                    break
                left[0] -= 1
                node['children'].append(up(r.src, r.label, r.inc.line, d - 1, seen | {p}))
            node['more'] = len(refs) - len(node['children'])
            return node

        return {'includes': down(path, None, None, depth, frozenset()), 'included_by': up(path, None, None, depth, frozenset())}
