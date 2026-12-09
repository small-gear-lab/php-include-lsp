# php-include-lsp

A front-end for [Intelephense](https://intelephense.com/) that understands `include` / `require`, for legacy PHP codebases that
pull files together with include expressions built from constants (`include ROOT_PATH . 'check.php'`), where the constants are
defined dynamically (for example, to production paths that do not exist on a developer machine).

What it adds on top of a plain Intelephense:

- **Constant resolution in include expressions.** A per-repository mapping file turns `ROOT_PATH . 'x.php'` into a real path, so
  go-to-definition works on include statements. Variables in the expression become globs and list every matching file.
- **A reverse include index.** Built in the background for the whole repository: "which files include this file?"
- **Variable scope inheritance across includes.** An included file shares the variable scope of the include statement, but
  Intelephense analyses files one by one, so every variable a template inherits is reported as undefined. The proxy sorts those
  diagnostics by the include flow.
- **Two PHP versions at once.** Intelephense reports diagnostics for one PHP version only; the proxy runs two processes
  (for example 8.4 and 7.2) and merges the diagnostics, labelling the ones that appear only for the older version.
- **Configuration requests.** Some LSP clients (Claude Code) do not answer `workspace/configuration`, which Intelephense uses to
  receive settings such as `files.associations`; the proxy answers them from the `settings` of `.lsp.json`.

Everything else is passed through to Intelephense untouched.

## Layout

- `bin/php-include-lsp`: the LSP proxy (Python, stdio). Starts Intelephense, answers configuration requests, runs the second version
- `bin/php-include-lsp-init`: generates the mapping file of a repository from its `define()` calls
- `bin/inject.py`: the mapping file and the include expression resolver
- `bin/index.py`: the reverse include index and variable scope inheritance
- `bin/scope.py`: a small PHP lexer that extracts variable definitions, scopes and include statements
- `test/`: `scope_test.py` (no dependencies), `diag.py` (diagnostic counts per code), `smoke.py` (LSP smoke test)

Requires Python 3.9+ and the `intelephense` npm package (a Premium licence key is optional; it enables the paid features).

## Setup

The proxy reads its configuration from `$CLAUDE_PLUGIN_ROOT` (set by Claude Code) or `~/.config/php-include-lsp/`:

- `.lsp.json`: one server entry whose `command` is `bin/php-include-lsp`; `initializationOptions` (licence key or path to a
  file holding it, `storagePath`), `settings` (the `intelephense.*` settings), `env` (for example `INTELEPHENSE_BIN`)
- `proxy.json` (optional):
  ```json
  {
    "secondary": { "enabled": true, "phpVersion": "7.2.0", "storageSuffix": "-php72", "labelPrefix": "[PHP 7.2] " },
    "scopeInheritance": { "enabled": true }
  }
  ```

The Intelephense binary is `$INTELEPHENSE_BIN`, or `intelephense` on `PATH`.

## The mapping file

`include ROOT_PATH . 'check.php'` cannot be followed unless `ROOT_PATH` is known. Put `.intelephense-inject.json` at the root of the
repository (keep it out of git):

```json
{
  "constants": { "ROOT_PATH": "webroot/", "MODULES_PATH": "webroot/modules/" },
  "scopes": [ { "path": "webroot/admin/", "constants": { "TPL_PATH": "webroot/admin/tpl/" } } ],
  "wrappers": [ { "match": "Finder::get_path", "alternates": [["/tpl/", "/tpl_m/"]] } ]
}
```

- Values are paths relative to the repository root.
- `scopes` override `constants` for files under `path` only (the longest matching path wins).
- `wrappers` describe helpers around the path, as in `include Finder::get_path(TPL_PATH . 'x.tpl')`. Wrapper calls of the form
  `Class::method(` and `->method(` are skipped (nesting is fine) and the expression inside is read. When a wrapper call contains
  `match`, files obtained by replacing the first occurrence of each `[from, to]` pair are added as candidates if they exist
  (here, a mobile template).
- Relative literal paths (`include '../src/config.php'`) resolve against the directory of the file, with or without a mapping file.
- A variable in the expression (`{$x}`, `. $x .`) becomes `*` and every existing file that matches is returned. More than 30 matches
  means the target is too vague and nothing is returned.

Generate the file from the repository's own `define()` calls:

```
bin/php-include-lsp-init --root-const ROOT_PATH [--root-const PRODUCT_ROOT_PATH] [--config-pattern REGEX] [repository]
```

It finds the config file that defines the root constant, maps `define('X_PATH', ROOT_PATH . 'relative/')` chains, puts differing
definitions in other web roots into `scopes`, keeps a hand-written `wrappers` section, and appends the file to `.git/info/exclude`.
Only defines that contain at least one constant are kept, so literals such as keys and addresses never end up in the file.

## Go to definition

On an include/require expression, `textDocument/definition` is answered by the proxy with every resolved file (several when
variables became globs). Anywhere else, the request goes to Intelephense.

## Reverse index and scope inheritance

For a repository with a mapping file, the proxy reads every include in the background after start-up and builds the reverse index
(about 6 seconds for 14,000 files). The index is updated when files are opened, changed or saved.

LSP clients such as Claude Code cannot call custom requests, so the index is exposed through standard features:

- **Includers hint**: line 1 of an included file gets a hint diagnostic, "Included by N file(s): a.php:12, ...".
- **findReferences at line 1, column 1** of a file returns the include statements that include it (the normal search when there are none).
- **Variable inheritance.** Intelephense runs with `undefinedVariables: "on"` (`"local"` never reports global-scope variables) and
  each "undefined variable" diagnostic (P1008) is sorted by the include flow:

  | include flow | result |
  |---|---|
  | defined earlier in the file, in a file included earlier, or (global scope) in an includer up to its include line | demoted to a hint: `[defined via include flow: file:line]` |
  | includers are known, but none defines it | stays a warning: `[not defined in any of the N includers]` |
  | no includers, or an include with an unknown target is part of the flow | dropped (as with `undefinedVariables: "local"`) |
  | inside a function | Intelephense's verdict (includes inside the function are inherited) |

- Variable definitions are read by `bin/scope.py`: assignments, `foreach`, `global`/`static`, parameters, `list()`, `catch`, and
  variables passed directly to a call (they may be defined by reference). Errors lean toward hiding a diagnostic.
- Conditional includes and execution order are not considered (only line order). With several candidates (globs), a definition in
  any of the first 5 counts. A file with more than 300 includers (a shared part) has an unknown flow.
- Turn it off with `"scopeInheritance": {"enabled": false}` in `proxy.json`.

## Tests

```
test/scope_test.py                       # lexer and inheritance, no dependencies
test/diag.py <root> <file>...            # diagnostics per code through the proxy (FULL=1 lists all, SAMPLE=1 shows examples)
test/smoke.py <root> <file> <line> <col> <symbol>
```
