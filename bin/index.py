"""A reverse include index and variable scope inheritance across include boundaries.

One Index per repository (the directory that holds .intelephense-inject.json).
  out : file -> its include statements [(line, column, end column, target files, whether a variable became a glob)]  (read with regexes; fast)
  inc : target file -> the set of files that include it (the reverse index)
Variable definitions and scopes are read with scope.py only for the files that need them (the cache is invalidated by mtime).

How inheritance works (PHP expands an included file into the variable scope of the include statement):
  - A variable in a file is defined by (1) an earlier definition in the file itself, (2) a definition in a file included earlier,
    or (3) for the global scope, a variable available in an including file up to its include line
  - Conditional includes and execution order are not considered (only the line order). When an include has several
    candidates (a variable became a glob), a variable defined by any of them counts as defined
"""
import os, re, subprocess, threading
from collections import namedtuple

import inject, scope

_QUICK = re.compile(r'\b(?:include|require)(?:_once)?\b')
PATTERNS = ('*.php', '*.tpl', '*.inc', '*.phtml')
MAX_TARGETS = 5       # when one include has more candidates than this, only the first ones are examined
MAX_INCLUDERS = 300   # a file with more includers than this (a shared part) has an "unknown" inheritance flow

Inc = namedtuple('Inc', 'line col end scope targets dynamic')


class Index:
    def __init__(self, root):
        self.root = root
        self.lock = threading.RLock()
        found = inject.find_config(os.path.join(root, 'x'))
        self.cfg = found[1] if found else {}
        self.wrappers = self.cfg.get('wrappers') or []
        self.out = {}      # path -> [(line, col, end, targets, dynamic)]
        self.inc = {}      # target -> set(src)
        self.parsed = {}   # path -> (mtime_ns, result of scope.parse)
        self.incs = {}     # path -> (mtime_ns, [Inc])
        self.ready = threading.Event()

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

    def build(self):
        for p in self.list_files():
            self.update(p)
        self.ready.set()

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
            for col, end, targets, dyn in inject.scan_line(path, line, consts, self.root, self.wrappers):
                out.append((ln, col, end, targets, dyn))
        return out

    def update(self, path):
        """Re-read path and replace its entries in the reverse index (remove them if the file is gone)."""
        outs = self._scan(path)
        with self.lock:
            for _, _, _, targets, _ in self.out.get(path, ()):
                for t in targets:
                    self.inc.get(t, set()).discard(path)
            self.parsed.pop(path, None); self.incs.pop(path, None)
            if outs is None:
                self.out.pop(path, None)
                return
            self.out[path] = outs
            for _, _, _, targets, _ in outs:
                for t in targets:
                    self.inc.setdefault(t, set()).add(path)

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
            r = {'scopes': [], 'defs': {}, 'includes': []}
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
        for line, col, end, targets, dyn in outs:
            sc = pos.get((line, col))
            if sc is not None:
                res.append(Inc(line, col, end, sc, targets, dyn))
        with self.lock:
            self.incs[path] = (mt, res)
        return res

    def includers_of(self, path):
        """[(including file, Inc)], ordered by file name and line."""
        with self.lock:
            srcs = sorted(self.inc.get(path, ()))
        res = []
        for s in srcs:
            for inc in self.includes_of(s):
                if path in inc.targets:
                    res.append((s, inc))
        return res

    # ---- variable scope inheritance ----
    def _included_defines(self, path, name, seen):
        """Whether including path defines `name` in its global scope (includes inside it count too) -> (file, line) or None."""
        if ('i', path) in seen:
            return None
        seen.add(('i', path))
        line = self.get_parse(path)['defs'].get((0, name))
        if line is not None:
            return (path, line)
        for inc in self.includes_of(path):
            if inc.scope == 0:
                for t in inc.targets[:MAX_TARGETS]:
                    r = self._included_defines(t, name, seen)
                    if r:
                        return r
        return None

    def find_var(self, path, sc, line, name, seen, own=True):
        """Whether `name` is already defined at `line` of scope `sc` of path -> (defining file, line) or None.
        With own=False, definitions in path itself are skipped (Intelephense already looked at them and said "undefined")."""
        if own:
            l = self.get_parse(path)['defs'].get((sc, name))
            if l is not None and l <= line:
                return (path, l)
        for inc in self.includes_of(path):
            if inc.scope == sc and inc.line <= line:
                for t in inc.targets[:MAX_TARGETS]:
                    r = self._included_defines(t, name, seen)
                    if r:
                        return r
        if sc == 0:
            for src, inc in self.includers_of(path)[:MAX_INCLUDERS]:
                if ('u', src, inc.line) in seen:
                    continue
                seen.add(('u', src, inc.line))
                r = self.find_var(src, inc.scope, inc.line, name, seen)
                if r:
                    return r
        return None

    def _target_uncertain(self, path, seen):
        if ('t', path) in seen:
            return False
        seen.add(('t', path))
        for inc in self.includes_of(path):
            if inc.scope == 0:
                if not inc.targets:
                    return True
                if any(self._target_uncertain(t, seen) for t in inc.targets[:MAX_TARGETS]):
                    return True
        return False

    def uncertain(self, path, sc, line, seen):
        """Whether the flow up to `line` of scope `sc` of path contains an include whose target is unknown (unmapped constant, too dynamic)."""
        for inc in self.includes_of(path):
            if inc.scope == sc and inc.line <= line:
                if not inc.targets:
                    return True
                if any(self._target_uncertain(t, seen) for t in inc.targets[:MAX_TARGETS]):
                    return True
        if sc == 0:
            ers = self.includers_of(path)
            if len(ers) > MAX_INCLUDERS:
                return True
            for src, inc in ers:
                if ('u', src, inc.line) in seen:
                    continue
                seen.add(('u', src, inc.line))
                if self.uncertain(src, inc.scope, inc.line, seen):
                    return True
        return False

    def classify(self, path, line, name):
        """When Intelephense says "$name is undefined" at `line` (0-based) of path, what the include flow says:
        ('inherited', (file, line)) : defined in another file (inherited through the include flow)
        ('missing', count)          : the includers are known, but none of them defines it
        ('drop', None)              : the flow is unknown (no includers, or an include with an unknown target); stay silent
        ('keep', None)              : inside a function; leave Intelephense's verdict as it is"""
        sc = scope.scope_at(self.get_parse(path)['scopes'], line)
        r = self.find_var(path, sc, line, name, set(), own=False)
        if r:
            return 'inherited', r
        if self.uncertain(path, sc, line, set()):
            return 'drop', None
        if sc == 0:
            n = len(self.includers_of(path))
            return ('missing', n) if n else ('drop', None)
        return 'keep', None
