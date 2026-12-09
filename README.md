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

- `bin/php-include-lsp`: the single entry point, `php-include-lsp {lsp|mcp|daemon|init}` (without a subcommand: `lsp`)
- `bin/lsp_proxy.py`: the LSP proxy (Python, stdio). Starts Intelephense, answers configuration requests, runs the second version
- `bin/php-include-lsp-init`: (`php-include-lsp init`) generates the mapping file of a repository from its `define()` calls
- `bin/inject.py`: the mapping file and the include expression resolver
- `bin/index.py`: the reverse include index and variable scope inheritance
- `bin/daemon_client.py`: the client of the resident daemon (the Rust `php-include-daemon`); starts it on demand and replaces an outdated one
- `bin/scope_ts.py`: the same extraction (variable definitions, scopes, include statements) from the tree-sitter syntax tree
- `bin/scope.py`: a small regex lexer with the same output, used when tree-sitter is not installed
- `crates/`: the Rust workspace (`cargo build --release`), which is replacing the Python code step by step. Each crate is a port that
  is checked against the Python code on a real repository (`test/*_parity.py` next to the crate's `*_scan` / `*_probe` tool):
  - `include-resolver` (port of `inject.py`), `php-scope` (port of `scope_ts.py`), `include-index` (port of `index.py`: the reverse
    index, the variable flow, the include trees; the syntax trees are read on several threads, each file once, the biggest first)
  - `include-daemon` (`php-include-daemon`): the resident daemon, see below
  - `include-client`: the client of the daemon (starts it on demand, replaces an outdated one); `include-mcp` (`php-include-mcp`): the MCP server
    that exposes the index as tools, see "MCP server" (a port of the Python `mcp_server.py`, which is gone)
  - `lsp-client` and `lsp-mcp` (`php-lsp-mcp`): the MCP adapter for clients without LSP support (Codex), see below
- `test/`: `scope_test.py` (no dependencies), `diag.py` (diagnostic counts per code), `smoke.py` (LSP smoke test)

Requires Python 3.9+ and the `intelephense` npm package (a Premium licence key is optional; it enables the paid features).

Variable scopes are read with [tree-sitter-php](https://github.com/tree-sitter/tree-sitter-php) when it is installed, and with a
regex lexer (`bin/scope.py`, no dependencies, less accurate) otherwise:

```
pip install --target lib -r requirements.txt     # run in the repository root; lib/ is git-ignored and found automatically
```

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

## Codex (MCP adapter)

Codex has no LSP support, so `crates/lsp-mcp` (a Rust workspace; `php-lsp-mcp`) turns the proxy into a read-only MCP server with the tools
`references`, `definition`, `hover`, `document_symbols`, `workspace_symbol` and `diagnostics`. It opens only the files a call asks
about (a generic LSP-to-MCP bridge opened every file of the workspace, and the language server died). `references` takes a symbol
name, or a position; a position of line 1, column 1 returns the files that include that file.

```sh
cargo build --release          # target/release/php-lsp-mcp
codex mcp add php-lsp --env CLAUDE_PLUGIN_ROOT=<dir with .lsp.json> -- \
  /path/to/bin/php-include-lsp lsp-mcp --workspace <repository>/webroot
```

`lsp-mcp` fills in `INTELEPHENSE_BIN` / `PATH`, the licence file (`~/.config/intelephense/licence.txt`) and a separate index
directory (`~/.cache/php-lsp-mcp`, so that it does not collide with another Intelephense). `CLAUDE_PLUGIN_ROOT` is still needed: the proxy
reads `.lsp.json` and `proxy.json` from it.

The include index tools (`who_includes`, `include_tree`, ...) are a separate MCP server: `php-include-lsp mcp`.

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

- **Edge labels.** `exact`: an include without variables. `candidate`: a same-named file found through a wrapper's `alternates`.
  `fuzzy`: an include with variables; it is kept as a glob pattern and matched lazily when a reverse lookup arrives, so files added
  later are picked up without re-scanning and a pattern with many matches does not blow up the index.
- **Includers hint**: line 1 of an included file gets a hint diagnostic, "Included by N file(s): a.php:12, ...; possibly by M more
  through dynamic includes: ..." (exact and candidate first, fuzzy separately).
- **findReferences at line 1, column 1** of a file returns the include statements that include it: exact and candidate ones, or
  the fuzzy ones when there is nothing else (an LSP location cannot carry a label). The normal search runs when there are none.
- **Variable inheritance.** Intelephense runs with `undefinedVariables: "on"` (`"local"` never reports global-scope variables) and
  each "undefined variable" diagnostic (P1008) is sorted by the include flow:

  | include flow | result |
  |---|---|
  | defined earlier in the file, in a file included earlier, or (global scope) in an includer up to its include line, through exact edges | demoted to a hint: `[defined via include flow: file:line]` |
  | the same, but only through a candidate or fuzzy edge | demoted to a hint: `[possibly defined by a candidate includer ...]` |
  | includers are known, but none defines it | stays a warning: `[not defined in any of the N includers]` |
  | no includers, or an include with an unknown target is part of the flow | dropped (as with `undefinedVariables: "local"`) |
  | inside a function | Intelephense's verdict (includes inside the function are inherited) |

- Variable definitions are read by `bin/scope.py`: assignments, `foreach`, `global`/`static`, parameters, `list()`, `catch`, and
  variables passed directly to a call (they may be defined by reference). Errors lean toward hiding a diagnostic.
- Limits, by design (the goal is to hide false positives, not to analyse control flow):
  - a definition is found by the first path that has one (it does not say which definition applies), and one path is enough:
    "defined" does not mean every includer defines it
  - include statements are read line by line, so an include whose expression spans several lines is not followed
  - the daemon reads files from disk, so changes in an unsaved editor buffer are not reflected until it is saved
  - a fuzzy lookup scans every pattern, so its cost grows with the number of dynamic includes (a few ms for about 1,600 patterns)
- Conditional includes and execution order are not considered (only line order). A pattern with several matches counts a definition
  in any of the first 5. A pattern that matches more than 30 files, or none, makes the flow unknown, and so does a file with more
  than 300 includers (a shared part).
- Turn it off with `"scopeInheritance": {"enabled": false}` in `proxy.json`.

## MCP server

`php-include-lsp mcp` runs `php-include-mcp` (Rust, `cargo build --release`), a stdio MCP server that asks the resident daemon, so the
index is shared with the LSP proxy. Run it from the repository (it starts indexing its working directory right away). Tools (lines
are 1-based):

- `who_includes(file)`: the includers with their label (`exact` / `candidate` / `fuzzy`), file and line
- `resolve_include(file, line)`: the files the include statement(s) on that line point to
- `variable_origin(file, line, name)`: where a variable comes from through the include flow, and how reliable that path is (exact edges are statically resolved; not a guarantee at run time)
- `include_tree(file, depth)`: includes and includers as trees

A tool call waits up to 20 seconds (`PHP_INCLUDE_LSP_READY_WAIT`) for the index of the file's repository. If the index is still being
built the answer is **provisional** and ends with a note that says how many files have been read.

Register it, for example in a Claude Code plugin's `.mcp.json`, or with `claude mcp add`:

```json
{"mcpServers": {"php-include": {"command": "/path/to/php-include-lsp/bin/php-include-lsp", "args": ["mcp"]}}}
```

## Editor clients (Neovim)

An editor that talks to Intelephense directly can still use the index through the daemon. `php-include-lsp ensure` starts (or
replaces an outdated) daemon, and the `refine` request sorts a list of diagnostics the way the LSP proxy does. A Neovim client
(`lua/php/includes.lua` in the author's config) uses it from a `textDocument/publishDiagnostics` handler, and adds `:PhpIncluders`
(a quickfix list of the includers, `[exact]` / `[candidate]` / `[fuzzy]`) and `:PhpVarOrigin`. Intelephense must then run with
`diagnostics.undefinedVariables = "on"`.

## The resident daemon

The index lives in a daemon, not in the LSP proxy, so that it is built once and shared by every front-end.

- The proxy starts it on demand (`target/release/php-include-daemon`, detached) and, at `initialize`, tells it the workspace folders.
  The daemon looks for the mapping file at or above each folder, else directly below it (up to 10 repositories). It builds the
  include edges (read on several threads, put into the index in batches), then reads the syntax trees in the background.
- **Answers while the index is being built are provisional.** The daemon answers at once from the files read so far (the file that
  a request is about is read first), and says so: `meta.provisional` is true and `meta.progress` is `{done, total}`. The LSP proxy
  keeps the global-scope "undefined variable" diagnostics hidden and re-publishes them when the edges are ready; the MCP tools add a
  note to their answer. Once the edges are in, nothing is provisional (the syntax trees are read on demand while they are not warm).
- A watcher thread re-reads files whose mtime changed every 3 s and lists the repository for new or removed files every 30 s
  (`PHP_INCLUDE_LSP_POLL` changes the interval). The proxy also reports saved files to the daemon.
- Protocol: one JSON object per line over a Unix socket (`$XDG_RUNTIME_DIR/php-include-lsp/daemon.sock`, mode 0600). A request is
  `{id, method, params}`; a reply is `{id, ok: true, result, meta}` or `{id, ok: false, error: {code, message}}` (`no_mapping_file`,
  `bad_request`, `unknown_method`). `meta` is `{root, state: "indexing"|"ready", provisional, progress: {done, total}, warm}`.
  Methods: `ping`, `open`, `wait`, `track`, `includers`, `classify`, `variable_origin`, `resolve_include`, `include_tree`, `refine`,
  `shutdown` (see `crates/include-daemon/src/handlers.rs`). Log: `daemon.log` next to the socket.
- The daemon exits after 15 minutes without a request (`PHP_INCLUDE_LSP_IDLE`; the proxy pings it while it is alive). `ping` reports
  the protocol number and the modification time of the binary; a client replaces a daemon that has another protocol or was started
  from an older build. `PHP_INCLUDE_LSP_BUILD_DELAY_MS` slows the build down (for tests).

## Tests

```
test/scope_test.py                       # lexer and inheritance, no dependencies
test/daemon_test.py                      # daemon: provisional answers during the build, lookups, watcher, replacement, idle exit
test/mcp_test.py                         # the MCP server over stdio
test/inject_parity.py / scope_parity.py / index_parity.py   # Python output in the format of the Rust tools (diff them)
test/diag.py <root> <file>...            # diagnostics per code through the proxy (FULL=1 lists all, SAMPLE=1 shows examples)
test/smoke.py <root> <file> <line> <col> <symbol>
```
