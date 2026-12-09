"""A tree-sitter based replacement for scope.py: extracts variable scopes, variable definitions and include statements
from the PHP syntax tree. parse() returns the same structure as scope.parse().

Requires the `tree-sitter` and `tree-sitter-php` packages (see requirements.txt; install them with
`pip install --target lib -r requirements.txt` in the repository root, or anywhere on sys.path). Importing this module
raises ImportError when they are missing, so callers can fall back to scope.py.

The work is done by one tree-sitter query (in C); Python only sorts the captured nodes by position and tracks which function
each of them is in, so the cost is proportional to the number of interesting nodes, not to the size of the tree.
"""
import os, sys

_LIB = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), 'lib')
if os.path.isdir(_LIB) and _LIB not in sys.path:
    sys.path.insert(0, _LIB)

import tree_sitter_php
import threading
from tree_sitter import Language, Parser, Query, QueryCursor

from scope import scope_at  # noqa: F401  (same helper for both backends)

_LANG = Language(tree_sitter_php.language_php())
_PARSER = Parser(_LANG)
_LOCK = threading.Lock()
_QUERY = Query(_LANG, r'''
[(function_definition) (method_declaration) (anonymous_function) (arrow_function)] @func
(assignment_expression left: (_) @assign)
(augmented_assignment_expression left: (_) @assign)
(reference_assignment_expression left: (_) @assign)
(foreach_statement) @foreach
(global_declaration) @global
(static_variable_declaration name: (variable_name) @static)
(catch_clause name: (variable_name) @catch)
(arguments (argument (variable_name) @argvar))
[(include_expression) (include_once_expression) (require_expression) (require_once_expression)] @include
''')

_SUPER = {'this', 'GLOBALS', '_GET', '_POST', '_SERVER', '_COOKIE', '_FILES', '_ENV', '_REQUEST', '_SESSION'}
_ACCESS = ('subscript_expression', 'member_access_expression', 'nullsafe_member_access_expression')
_PARAMS = ('simple_parameter', 'variadic_parameter', 'property_promotion_parameter')


def _name(node):
    return node.text.decode('utf-8', 'replace')[1:]  # drop the $


def _base_var(n):
    """The variable an assignment target ultimately writes to ($a, $a[...], $a->b ...), or None."""
    while n is not None and n.type in _ACCESS:
        n = n.named_children[0] if n.named_children else None
    return n if n is not None and n.type == 'variable_name' else None


def _all_vars(n):
    """Every variable_name in the subtree (destructuring targets, foreach targets)."""
    out, stack = [], [n]
    while stack:
        x = stack.pop()
        if x.type == 'variable_name':
            out.append(x)
        else:
            stack.extend(x.children)
    return out


def parse(text):
    data = text.encode('utf-8', 'replace')
    with _LOCK:  # the parser and the query are shared; the daemon parses in the background while requests parse too
        tree = _PARSER.parse(data)
        caps = QueryCursor(_QUERY).captures(tree.root_node)
    defs, includes, scopes = {}, [], []

    def define(node, sc):
        name = _name(node)
        if name in _SUPER:
            return
        k = (sc, name)
        row = node.start_point.row
        if k not in defs or row < defs[k]:
            defs[k] = row

    # events sorted by position; a function comes before anything that starts at the same byte
    events = []
    for n in caps.get('func', ()):
        if n.type == 'method_declaration' and n.child_by_field_name('body') is None:
            continue  # abstract / interface method: no body, no scope
        events.append((n.start_byte, 0, 'func', n))
    for kind in ('assign', 'foreach', 'global', 'static', 'catch', 'argvar', 'include'):
        for n in caps.get(kind, ()):
            events.append((n.start_byte, 1, kind, n))
    events.sort(key=lambda e: (e[0], e[1]))

    stack = []   # [(end byte, scope id)] of the functions that contain the current position
    next_id = 0
    lines = None
    for start, _, kind, n in events:
        while stack and stack[-1][0] <= start:
            stack.pop()
        sc = stack[-1][1] if stack else 0
        if kind == 'func':
            next_id += 1
            scopes.append((next_id, n.start_point.row, n.end_point.row))
            params = n.child_by_field_name('parameters')
            if params is not None:
                for p in params.named_children:
                    if p.type in _PARAMS:
                        v = p.child_by_field_name('name')
                        if v is not None:
                            define(v, next_id)
            for c in n.children:
                if c.type == 'anonymous_function_use_clause':
                    for c2 in c.children:
                        by_ref = c2.type == 'by_ref'
                        for v in _all_vars(c2):
                            define(v, next_id)
                            if by_ref:
                                define(v, sc)  # `use (&$x)` can create $x in the enclosing scope
            stack.append((n.end_byte, next_id))
        elif kind == 'assign':
            if n.type in ('list_literal', 'array_creation_expression'):
                for v in _all_vars(n):
                    define(v, sc)
            else:
                v = _base_var(n)
                if v is not None:
                    define(v, sc)
        elif kind == 'foreach':
            after = False
            for c in n.children:
                if c.type == 'as':
                    after = True
                elif c.type == ')':
                    break
                elif after:
                    for v in _all_vars(c):
                        define(v, sc)
        elif kind == 'global':
            for c in n.children:
                if c.type == 'variable_name':
                    define(c, sc)
        elif kind == 'argvar':
            call = n.parent.parent.parent if n.parent is not None and n.parent.parent is not None else None
            fn = call.child_by_field_name('function') if call is not None and call.type == 'function_call_expression' else None
            if fn is None or fn.text.lower() not in (b'isset', b'empty', b'unset'):
                define(n, sc)  # a variable passed directly to a call may be defined by reference
        elif kind in ('static', 'catch'):
            define(n, sc)
        else:  # include
            if lines is None:
                lines = data.split(b'\n')
            row, col = n.start_point.row, n.start_point.column
            includes.append((row, len(lines[row][:col].decode('utf-8', 'replace')), sc))
    return {'scopes': scopes, 'defs': defs, 'includes': includes}
