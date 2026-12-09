"""A small regex-based PHP lexer that extracts variable scopes, variable definitions and include statements from a file.
(It does not need a php binary.)

parse() returns:
  scopes   : [(id, start line, end line)] bodies of functions, methods and closures. Id 0 is the file level (global scope) and is not listed
  defs     : {(scope id, variable name): the first line where it is defined}
             assignments, foreach, global/static, parameters, list(), catch, and variables passed directly to a function call
  includes : [(line, column, scope id)] include/require statements (position of the keyword)
Lines are 0-based. Variable names do not include the `$`.
Definitions are counted generously (errors lean toward hiding a diagnostic). For example, a variable that only appears as an
argument, as in foo($x), may be defined by reference, so it counts as a definition.
"""
import bisect, re

_TOKEN = re.compile(r"""
 (?P<ws>\s+)
|(?P<comment>//[^\n]*?(?=\?>|\n|$)|\#(?!\[)[^\n]*?(?=\?>|\n|$)|/\*.*?\*/)
|(?P<close>\?>)
|(?P<heredoc><<<[ \t]*(?P<q>["']?)(?P<tag>[A-Za-z_]\w*)(?P=q)\r?\n)
|(?P<var>\$[^\W\d]\w*)
|(?P<id>\\?[^\W\d][\w\\]*)
|(?P<num>\d[\w.]*)
|(?P<sq>'(?:[^'\\]|\\.)*')
|(?P<dq>"(?:[^"\\]|\\.)*")
|(?P<op>===|!==|<=>|\*\*=|\.\.\.|\?\?=|<<=|>>=|\+=|-=|\*=|/=|\.=|%=|&=|\|=|\^=|==|!=|<>|<=|>=|&&|\|\||\?\?|\?->|->|::|=>|\+\+|--|<<|>>|[-+*/%=<>!&|^~?:;,.()\[\]{}@\#`])
""", re.X | re.S)
_OPEN = re.compile(r'<\?(?:php\b|=)?', re.I)
_ASSIGN = {'=', '+=', '-=', '*=', '/=', '.=', '%=', '&=', '|=', '^=', '**=', '??=', '<<=', '>>='}
_INCLUDES = {'include', 'include_once', 'require', 'require_once'}
_NOT_CALL = {'if', 'elseif', 'while', 'for', 'foreach', 'switch', 'catch', 'array', 'list', 'isset', 'empty', 'unset', 'echo',
             'print', 'return', 'and', 'or', 'xor', 'fn', 'match', 'declare', 'exit', 'die', 'new', 'use', 'as', 'in'}
_SUPER = {'this', 'GLOBALS', '_GET', '_POST', '_SERVER', '_COOKIE', '_FILES', '_ENV', '_REQUEST', '_SESSION'}


def _tokens(text):
    """[(kind, text, line, column)]. HTML outside PHP tags, comments, string contents and whitespace are dropped
    (a string becomes one 'str' token)."""
    starts = [0] + [m.end() for m in re.finditer(r'\n', text)]
    out, pos, n = [], 0, len(text)

    def at(p):
        ln = bisect.bisect_right(starts, p) - 1
        return ln, p - starts[ln]

    while pos < n:
        m = _OPEN.search(text, pos)  # skip the HTML part
        if not m:
            break
        pos = m.end()
        if m.group(0) == '<?=':
            out.append(('id', 'echo') + at(m.start()))
        while pos < n:
            t = _TOKEN.match(text, pos)
            if not t:
                pos += 1
                continue
            kind = t.lastgroup
            if kind in ('q', 'tag'):
                kind = 'heredoc'
            if kind == 'ws' or kind == 'comment':
                pos = t.end(); continue
            if kind == 'close':
                out.append(('op', ';') + at(pos)); pos = t.end(); break
            if kind == 'heredoc':
                end = re.compile(r'^[ \t]*' + re.escape(t.group('tag')) + r'\b', re.M).search(text, t.end())
                out.append(('str', '') + at(pos))
                pos = end.end() if end else n
                continue
            if kind in ('sq', 'dq'):
                out.append(('str', '') + at(pos))
            else:
                out.append((kind, t.group(0)) + at(pos))
            pos = t.end()
    return out


def parse(text):
    toks = _tokens(text)
    n = len(toks)
    scopes, defs, includes = [], {}, []
    stack = []        # braces: ('func', id) / ('class',) / ('block',)
    parens = []       # parentheses: {'kind': 'call'|'foreach'|'catch'|'other', 'as': bool}
    func_start = {}   # id -> start line
    pending_class = False
    decl = False      # in the middle of a global / static declaration
    next_id = [0]

    def cur():
        for e in reversed(stack):
            if e[0] == 'func':
                return e[1]
            if e[0] == 'class':
                return None  # class body outside a method: property declarations, not variables
        return 0

    def define(name, line, scope=None):
        sc = cur() if scope is None else scope
        if sc is None or name in _SUPER:
            return
        k = (sc, name)
        if k not in defs or line < defs[k]:
            defs[k] = line

    def match_close(i, open_, close):
        d = 0
        for j in range(i, n):
            if toks[j][1] == open_ and toks[j][0] == 'op':
                d += 1
            elif toks[j][1] == close and toks[j][0] == 'op':
                d -= 1
                if d == 0:
                    return j
        return n - 1

    def match_open(k):
        """When toks[k] is ) or ], the position of the matching opener."""
        close = toks[k][1]; open_ = '(' if close == ')' else '['
        d = 0
        for j in range(k, -1, -1):
            if toks[j][0] != 'op':
                continue
            if toks[j][1] == close:
                d += 1
            elif toks[j][1] == open_:
                d -= 1
                if d == 0:
                    return j
        return 0

    i = 0
    while i < n:
        kind, s, line, col = toks[i]
        prev = toks[i - 1] if i else None
        nxt = toks[i + 1] if i + 1 < n else None
        if kind == 'id':
            low = s.lower()
            if low in _INCLUDES:
                includes.append((line, col, cur() or 0))
            elif low == 'function' and not (prev and prev[1] == '::'):
                # function [&] [name] ( parameters ) [use ( ... )] [: type] { ... }
                j = i + 1
                if j < n and toks[j][1] == '&':
                    j += 1
                if j < n and toks[j][0] == 'id':
                    j += 1
                if j < n and toks[j][1] == '(':
                    pe = match_close(j, '(', ')')
                    names = [(t[1][1:], t[2]) for t in toks[j:pe] if t[0] == 'var']
                    k = pe + 1
                    if k < n and toks[k][0] == 'id' and toks[k][1].lower() == 'use' and k + 1 < n and toks[k + 1][1] == '(':
                        ue = match_close(k + 1, '(', ')')
                        names += [(t[1][1:], t[2]) for t in toks[k + 1:ue] if t[0] == 'var']
                        k = ue + 1
                    while k < n and toks[k][1] not in ('{', ';'):
                        k += 1
                    if k < n and toks[k][1] == '{':
                        next_id[0] += 1
                        sid = next_id[0]
                        stack.append(('func', sid)); func_start[sid] = line
                        for nm, ln in names:
                            define(nm, ln, sid)
                        i = k + 1
                        continue
            elif low in ('class', 'interface', 'trait', 'enum') and not (prev and prev[1] in ('::', '->')):
                pending_class = True
            elif low in ('global', 'static') and nxt and nxt[0] == 'var':
                decl = True
            elif low == 'foreach' and nxt and nxt[1] == '(':
                parens.append({'kind': 'foreach', 'as': False}); i += 2; continue
            elif low == 'catch' and nxt and nxt[1] == '(':
                parens.append({'kind': 'catch', 'as': False}); i += 2; continue
            elif low == 'as' and parens and parens[-1]['kind'] == 'foreach':
                parens[-1]['as'] = True
        elif kind == 'var':
            name = s[1:]
            if decl or (parens and parens[-1]['kind'] == 'foreach' and parens[-1]['as']) or \
                    (parens and parens[-1]['kind'] == 'catch'):
                define(name, line)
            else:
                # the `$x[...]->y ... =` form (an assignment)
                j = i + 1
                while j < n:
                    if toks[j][1] == '[' and toks[j][0] == 'op':
                        j = match_close(j, '[', ']') + 1
                    elif toks[j][1] in ('->', '?->') and j + 1 < n and toks[j + 1][0] == 'id':
                        j += 2
                    else:
                        break
                if j < n and toks[j][0] == 'op' and toks[j][1] in _ASSIGN:
                    define(name, line)
                elif parens and parens[-1]['kind'] == 'call' and prev and prev[1] in ('(', ',', '&') and nxt and nxt[1] in (',', ')'):
                    define(name, line)  # a variable passed directly to a call may be defined by reference
        elif kind == 'op':
            if s == '(':
                k = 'other'
                if prev and ((prev[0] == 'id' and prev[1].lower() not in _NOT_CALL) or (prev[0] == 'op' and prev[1] in (')', ']'))
                             or prev[0] == 'var'):
                    k = 'call'
                if prev and prev[0] == 'id' and prev[1].lower() in ('list', 'array'):
                    k = 'other'
                parens.append({'kind': k, 'as': False})
            elif s == ')':
                if parens:
                    parens.pop()
            elif s == '{':
                if pending_class:
                    stack.append(('class',)); pending_class = False
                else:
                    stack.append(('block',))
            elif s == '}':
                if stack:
                    e = stack.pop()
                    if e[0] == 'func':
                        scopes.append((e[1], func_start[e[1]], line))
            elif s == ';':
                decl = False
                pending_class = False
            elif s == '=' and prev and prev[0] == 'op' and prev[1] in (')', ']'):
                # list($a, $b) = ... / [$a, $b] = ...
                m = match_open(i - 1)
                before = toks[m - 1] if m else None
                if toks[m][1] == '(' and before and before[0] == 'id' and before[1].lower() == 'list' or \
                        toks[m][1] == '[' and not (before and (before[0] in ('var', 'id', 'str') or before[1] in (')', ']'))):
                    for t in toks[m:i - 1]:
                        if t[0] == 'var':
                            define(t[1][1:], t[2])
        i += 1
    scopes.sort()
    return {'scopes': scopes, 'defs': defs, 'includes': includes}


def scope_at(scopes, line):
    """The id of the innermost function scope containing `line` (0 if none)."""
    best = None
    for sid, a, b in scopes:
        if a <= line <= b and (best is None or a >= best[1]):
            best = (sid, a)
    return best[0] if best else 0
