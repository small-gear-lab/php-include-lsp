#!/usr/bin/env python3
"""Checks bin/scope.py (variable definitions, scopes, include statements) and bin/index.py (reverse index, inheritance).
usage: scope_test.py   (no dependencies; builds a small repository in a temporary directory)"""
import os, sys, tempfile
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'reference'))
import scope, index
backends = [scope]
try:
    import scope_ts
    backends.append(scope_ts)
except ImportError:
    print('tree-sitter not installed: testing the regex backend only')

SRC = '''<html>
<?php
$a = 1;
foreach ($rows as $k => $v) { $b[] = $v; }
list($x, $y) = foo();
[$p, $q] = bar();
preg_match('/x/', $s, $m);
global $g;
include 'a.php';
function f($arg, &$ref = null) {
    $loc = 1;
    include 'b.php';
}
class C { public $prop; function m($z) { $w = 1; } }
$fn = function($e) use ($a) { $in = 1; };
try { } catch (Exception $ex) { }
$h = <<<EOT
  $notvar = 1
EOT;
?>
<p><?= $a ?></p>
<?php require_once 'c.php'; ?>
'''
for scope in backends:
    print('backend:', scope.__name__)
    r = scope.parse(SRC)
    d = {k: v for k, v in r['defs'].items()}
    for name in 'a k v b x y p q s m g h fn ex'.split():
        assert (0, name) in d, f'{name} should be defined in the global scope'
    for name in 'rows prop notvar z w'.split():
        assert (0, name) not in d, f'{name} should not be defined in the global scope'
    assert [(l, c, s) for l, c, s in r['includes']] == [(8, 0, 0), (11, 4, 1), (21, 6, 0)], r['includes']
    assert len(r['scopes']) == 3 and scope.scope_at(r['scopes'], 10) == 1 and scope.scope_at(r['scopes'], 3) == 0

# Inheritance: main.php includes config.php, defines $title, then includes part.tpl, which uses $title and $conf
with tempfile.TemporaryDirectory() as t:
    t = os.path.realpath(t)
    w = lambda n, s: open(os.path.join(t, n), 'w').write(s)
    w('.intelephense-inject.json', '{"constants": {}}')
    w('config.php', '<?php\n$conf = 1;\n')
    w('main.php', "<?php\ninclude 'config.php';\n$title = 'x';\ninclude 'part.tpl';\nfunction g() {\n    $local = 1;\n    include 'inner.tpl';\n}\n")
    w('part.tpl', '<?php echo $title, $conf, $nothing;\n')
    w('inner.tpl', '<?php echo $local;\n')
    ix = index.Index(t); ix.build()
    P = os.path.join(t, 'part.tpl')
    assert [(os.path.basename(r.src), r.inc.line, r.label) for r in ix.includers_of(P)] == [('main.php', 3, 'exact')]
    assert ix.classify(P, 0, 'title')[0] == 'inherited'
    assert ix.classify(P, 0, 'conf') == ('inherited', (os.path.join(t, 'config.php'), 1))
    assert ix.classify(P, 0, 'nothing') == ('missing', 1)
    assert ix.classify(os.path.join(t, 'inner.tpl'), 0, 'local')[0] == 'inherited'  # an include inside a function inherits that function's locals
    assert ix.classify(os.path.join(t, 'main.php'), 1, 'x') == ('drop', None)        # the global scope of a file without includers stays silent

# Fuzzy (dynamic) includes are kept as patterns and matched lazily; wrappers give candidate edges
with tempfile.TemporaryDirectory() as t:
    t = os.path.realpath(t)
    def w(n, s):
        os.makedirs(os.path.dirname(os.path.join(t, n)) or t, exist_ok=True)
        open(os.path.join(t, n), 'w').write(s)
    w('.intelephense-inject.json', '{"constants": {}, "wrappers": [{"match": "Wrap::get", "alternates": [["/tpl/", "/tpl_m/"]]}]}')
    w('dyn.php', '<?php\n$n = "a";\ninclude "parts/{$n}.tpl";\ninclude Wrap::get("tpl/x.tpl");\n')
    w('parts/a.tpl', '<?php echo $n;\n')
    w('tpl/x.tpl', 'x'); w('tpl_m/x.tpl', 'x')
    ix = index.Index(t); ix.build()
    refs = ix.includers_of(os.path.join(t, 'parts/a.tpl'))
    assert [(os.path.basename(r.src), r.inc.line, r.label) for r in refs] == [('dyn.php', 2, 'fuzzy')], refs
    w('parts/b.tpl', '<?php echo $n;\n')  # added after the index was built, nothing re-scanned
    assert [r.label for r in ix.includers_of(os.path.join(t, 'parts/b.tpl'))] == ['fuzzy']
    assert [r.label for r in ix.includers_of(os.path.join(t, 'tpl/x.tpl'))] == ['exact']
    assert [r.label for r in ix.includers_of(os.path.join(t, 'tpl_m/x.tpl'))] == ['candidate']
    assert ix.classify(os.path.join(t, 'parts/a.tpl'), 0, 'n')[0] == 'maybe'   # defined only through a fuzzy edge
print('OK')
