# php-include-lsp

A front-end for [Intelephense](https://intelephense.com/) that understands `include` / `require`, for legacy PHP codebases that pull
files together with include expressions built from constants (`include ROOT_PATH . 'check.php'`), where the constants are defined
dynamically (for example, to production paths that do not exist on a developer machine).

It is written in Rust, and it is made of a few small programs that share one resident index of the repository:

```
 editor / Claude Code ──LSP──►  php-include-lsp lsp ──────────────►  Intelephense (primary: PHP 8.x)
                                  │  (the LSP proxy)  └────────────►  Intelephense (secondary: PHP 7.2, diagnostics only)
                                  │
 Claude Code / Codex ─MCP──►  php-include-lsp mcp   ─┐
 Codex ───────────────MCP──►  php-include-lsp lsp-mcp │  a Unix socket, one JSON object per line
 Neovim (Lua client) ─────────────────────────────────┤
                                                       ▼
                                             php-include-daemon   the reverse include index of every repository,
                                             (resident, started on demand)   built in the background and kept current
```

What it adds on top of a plain Intelephense:

- **Constant resolution in include expressions.** A per-repository mapping file turns `ROOT_PATH . 'x.php'` into a real path, so
  go to definition works on include statements. A variable in the expression becomes a glob and lists every matching file.
- **A reverse include index.** "Which files include this file?", for the whole repository, built in the background in about a
  second (see [Performance](#performance)).
- **Variable scope inheritance across includes.** An included file shares the variable scope of the include statement, but
  Intelephense analyses files one by one, so every variable a template inherits is reported as undefined. The proxy sorts those
  diagnostics by the include flow.
- **Two PHP versions at once.** Intelephense reports diagnostics for one PHP version only; the proxy runs two processes (for
  example 8.x and 7.2) and merges the diagnostics, labelling the ones that appear only for the older version.
- **Configuration requests.** Some LSP clients (Claude Code) do not answer `workspace/configuration`, which Intelephense uses to
  receive settings such as `files.associations`; the proxy answers them from the `settings` of `.lsp.json`.
- **MCP tools** for clients that work through tools: the include index (`who_includes`, `resolve_include`, `variable_origin`,
  `include_tree`) and, for clients without LSP support such as Codex, definitions, references, hover and diagnostics.

Everything else is passed through to Intelephense untouched.

## Contents

- [Install](#install) · [Quick start](#quick-start) · [Configuration](#configuration)
- [The mapping file](#the-mapping-file) · [What the LSP proxy does](#what-the-lsp-proxy-does)
- [MCP: the include index](#mcp-the-include-index) · [MCP: LSP for Codex](#mcp-lsp-for-codex) · [Editor clients (Neovim)](#editor-clients-neovim)
- [The resident daemon](#the-resident-daemon) · [Performance](#performance)
- [Development](#development) · [Tests](#tests) · [Troubleshooting](#troubleshooting)

## Install

Requirements: Linux (the only platform that is developed and tested: the daemon talks over a Unix socket, and paths are Unix paths; macOS and Windows are not supported), a Rust toolchain (1.90 or later, edition 2024) and the `intelephense` npm package (a Premium licence key is optional;
it enables the paid features: implementation, declaration and type definition, rename).

```sh
cargo build --release
```

This puts every program into `target/release/`:

| binary | what it is |
|---|---|
| `php-include-lsp` | the entry point: `lsp` (the default), `mcp`, `daemon`, `ensure`, `init`, `lsp-mcp` |
| `php-include-daemon` | the resident daemon that owns the indexes (started on demand) |
| `php-include-mcp` | the MCP server for the include index (started by `php-include-lsp mcp`) |
| `php-lsp-mcp` | the read-only MCP adapter for an LSP server (started by `php-include-lsp lsp-mcp`) |

`mcp`, `daemon` and `lsp-mcp` start the binary that sits next to `php-include-lsp`, so keep them in the same directory. There is no
wrapper script: the configuration below names `target/release/php-include-lsp` itself. Rebuild after a `git pull`; a running daemon
from an older build is replaced by the next client that talks to it.

```
php-include-lsp [lsp] [args]          the LSP proxy (stdio); args go to Intelephense, for example --stdio
php-include-lsp mcp                   the MCP server for the include index (stdio)
php-include-lsp lsp-mcp --workspace DIR... [args]   the MCP adapter for an LSP server (stdio)
php-include-lsp daemon                run the daemon in the foreground (normally it is started on demand)
php-include-lsp ensure                make sure an up-to-date daemon is running (for editor clients)
php-include-lsp init --root-const NAME ...       generate the mapping file of a repository
```

## Quick start

1. **Write the mapping file** at the root of the repository (see [The mapping file](#the-mapping-file)); `init` generates it from the
   repository's own `define()` calls and keeps it out of git:

   ```sh
   php-include-lsp init --root-const ROOT_PATH [--root-const PRODUCT_ROOT_PATH] /path/to/repository
   ```

2. **Register the LSP proxy and the MCP server** in a Claude Code plugin (a directory with `.lsp.json` and `.mcp.json`).
   `.lsp.json`:

   ```json
   {
     "intelephense": {
       "command": "/path/to/php-include-lsp/target/release/php-include-lsp",
       "args": ["--stdio"],
       "extensionToLanguage": { ".php": "php", ".tpl": "php", ".phtml": "php", ".inc": "php" },
       "initializationOptions": { "licenceKey": "/path/to/licence.txt", "storagePath": "/path/to/index-cache" },
       "settings": { "intelephense": { "environment": { "phpVersion": "8.4.0" } } },
       "startupTimeout": 120000,
       "requestTimeout": 120000
     }
   }
   ```

   `.mcp.json`:

   ```json
   { "mcpServers": { "php-include": { "command": "/path/to/php-include-lsp/target/release/php-include-lsp", "args": ["mcp"] } } }
   ```

   Optionally add `proxy.json` next to `.lsp.json` (see [Configuration](#configuration)). Then reload the plugins in Claude Code.

3. **Try it.** Open a PHP or template file of the repository: "undefined variable" diagnostics of included templates are sorted by the
   include flow, and go to definition works on an `include` line. `findReferences` at line 1, column 1 of a file lists the files that
   include it. Ask the MCP tools, for example `who_includes` on a shared template.

For Codex, see [MCP: LSP for Codex](#mcp-lsp-for-codex); for Neovim, see [Editor clients](#editor-clients-neovim).

## Configuration

The proxy reads its configuration from `$CLAUDE_PLUGIN_ROOT` (set by Claude Code) or `~/.config/php-include-lsp/`:

- **`.lsp.json`**: one server entry. `command` is the binary and `args` is `["--stdio"]`; `initializationOptions` has the licence key
  (the key itself or the path of a file that holds it) and `storagePath`, the directory of the Intelephense index;
  `settings` are the `intelephense.*` settings, which the proxy hands to Intelephense when it asks (see
  [What the LSP proxy does](#what-the-lsp-proxy-does)); `env` is passed by Claude Code (for example `INTELEPHENSE_BIN`).
- **`proxy.json`** (optional):

  ```json
  {
    "secondary": { "enabled": true, "phpVersion": "7.2.0", "storageSuffix": "-php72", "labelPrefix": "[PHP 7.2] " },
    "scopeInheritance": { "enabled": true }
  }
  ```

  `secondary` runs a second Intelephense for another PHP version (off when absent). `scopeInheritance` turns the include flow on
  (the default) or off; when it is off, Intelephense runs with the settings of `.lsp.json` as they are.

Environment variables:

| variable | meaning | default |
|---|---|---|
| `CLAUDE_PLUGIN_ROOT` | the directory with `.lsp.json` and `proxy.json` | `~/.config/php-include-lsp` |
| `INTELEPHENSE_BIN` | the Intelephense binary | `intelephense` on `PATH` |
| `NODE_OPTIONS` | Node options of each Intelephense process | `--max-old-space-size=4096` when unset |
| `XDG_RUNTIME_DIR` | where the daemon's socket and log live (`php-include-lsp/daemon.sock`, `daemon.log`) | `/tmp/php-include-lsp-<uid>-run` |
| `PHP_INCLUDE_DAEMON_BIN` | the daemon binary a client starts | `php-include-daemon` next to the running binary |
| `PHP_INCLUDE_LSP_IDLE` | seconds without a request before the daemon exits | `900` |
| `PHP_INCLUDE_LSP_POLL` | seconds between the daemon's checks for changed files | `3` |
| `PHP_INCLUDE_LSP_READY_WAIT` | seconds an MCP tool call waits for an index that is being built | `20` |
| `PHP_INCLUDE_LSP_BUILD_DELAY_MS` | slows the build down, per batch of files (for tests) | off |

## The mapping file

`include ROOT_PATH . 'check.php'` cannot be followed unless `ROOT_PATH` is known. Put `.intelephense-inject.json` at the root of the
repository (keep it out of git; `init` adds it to `.git/info/exclude`):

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
- Relative literal paths (`include '../src/config.php'`) and `__DIR__`, `__FILE__`, `dirname(...)` resolve against the file itself,
  with or without a mapping file.
- A variable in the expression (`{$x}`, `. $x .`) becomes `*` and every existing file that matches is returned. More than 30
  matches means the target is too vague and nothing is returned.

`php-include-lsp init --root-const NAME [--root-const NAME ...] [--config-pattern REGEX] [repository]` generates the file from the
repository's own `define()` calls. The main web root is the parent of the `src` directory of the shallowest config file that defines
a root constant (`--config-pattern` finds those files; the default is `(^|/)src/[^/]*config[^/]*\.php$`). Root constants map to the
main web root, and `define('X_PATH', ROOT_PATH . 'relative/')` chains are resolved over several passes. Definitions that differ from
the main one and live in another web root go to `scopes`. Only defines that contain at least one constant are kept, so literals
such as keys and addresses never end up in the file. A hand-written `wrappers` section is kept (with its key order), and the file is
appended to `.git/info/exclude`.

## What the LSP proxy does

`php-include-lsp` (the `lsp` subcommand) sits between the client and Intelephense:

- **Configuration requests** from Intelephense (`workspace/configuration`) are answered from `settings` of `.lsp.json`, for each
  of the two processes with its own settings.
- **Two PHP versions.** The primary answers every request and reports diagnostics for its PHP version. The secondary (`proxy.json`)
  receives only file open, change and close notifications and returns only diagnostics: those identical to the primary's (same
  range and code) are dropped, the rest get the label prefix and are merged into the primary's.
- **Go to definition on an include statement** is answered with every resolved file (several when variables became globs).
  Anywhere else the request goes to Intelephense.
- **findReferences at line 1, column 1** of a file returns the include statements that include it: exact and candidate ones, or the
  fuzzy ones when there is nothing else (an LSP location cannot carry a label). The normal search runs when there are none.
- **Includers hint**: line 1 of an included file gets a hint diagnostic, "Included by N file(s): a.php:12, ...; possibly by M more
  through dynamic includes: ..." (exact and candidate first, fuzzy separately).
- **Variable inheritance.** Intelephense runs with `undefinedVariables: "on"` (`"local"` never reports global-scope variables) and
  each "undefined variable" diagnostic (P1008) is sorted by the include flow:

  | include flow | result |
  |---|---|
  | defined earlier in the file, in a file included earlier, or (global scope) in an includer up to its include line, through exact edges | demoted to a hint: `[defined via include flow: file:line]` |
  | the same, but only through a candidate or fuzzy edge | demoted to a hint: `[possibly defined by a candidate includer ...]` |
  | includers are known, but none defines it | stays a warning: `[not defined in any of the N includers]` |
  | no includers, or an include with an unknown target is part of the flow | dropped (as with `undefinedVariables: "local"`) |
  | inside a function | Intelephense's verdict (includes inside the function are inherited) |

- **Answers limited to one repository.** Intelephense treats everything it has seen as one workspace, so a function that exists in two
  products of one code base (two repositories, each with a mapping file) would list the places of both. The answers to references,
  definition, declaration, implementation and type definition are limited to the repository of the file that was asked about: the
  nearest directory above it that holds a mapping file (else its workspace folder, when there are several of them). A place that
  lies in no repository (a stub of Intelephense) stays. The repository is found from the mapping file, not from the workspace folders,
  because a client such as Claude Code passes only the folder it was started in.
- **Index updates**: opened, changed and saved files are reported to the daemon (`track`); a closed file is only forgotten by the proxy.
- Everything else (requests, responses, notifications) passes through unchanged. stdout is reserved for the LSP protocol; logs go
  to stderr.

### Edge labels and limits

- **Edge labels.** `exact`: an include without variables. `candidate`: a same-named file found through a wrapper's `alternates`.
  `fuzzy`: an include with variables; it is kept as a glob pattern and matched when a reverse lookup arrives, so files added later
  are picked up without re-scanning and a pattern with many matches does not blow up the index.
- Variable definitions are read from the syntax tree (tree-sitter-php): assignments, `foreach`, `global`/`static`, parameters,
  `list()`, `catch`, and variables passed directly to a call (they may be defined by reference). Errors lean toward hiding a
  diagnostic: the goal is to hide false positives, not to analyse control flow.
- A definition is found by the first path that has one (it does not say which definition applies), and one path is enough:
  "defined" does not mean every includer defines it. Conditional includes and execution order are not considered (only line order).
- A pattern with several matches counts a definition in any of the first 5. A pattern that matches more than 30 files, or none,
  makes the flow unknown, and so does a file with more than 300 includers (a shared part).
- Include statements are read line by line, so an include whose expression spans several lines is not followed.
- The daemon reads files from disk, so changes in an unsaved editor buffer are not reflected until it is saved.

## MCP: the include index

`php-include-lsp mcp` runs `php-include-mcp`, a stdio MCP server that asks the resident daemon, so the index is shared with the LSP
proxy. Run it from the repository (it starts indexing its working directory right away). Tools (lines are 1-based, files are
absolute or relative to the working directory):

- `who_includes(file)`: the includers with their label (`exact` / `candidate` / `fuzzy`), file and line; `(inside a function)` marks an include in a function
- `resolve_include(file, line)`: the files the include statement(s) on that line point to
- `variable_origin(file, line, name)`: where a variable comes from through the include flow, and how reliable that path is (exact
  edges are statically resolved; that is a statement about the include edges, not a guarantee that the variable is set at run time)
- `include_tree(file, depth)`: what a file includes and what includes it, as trees (depth 2 by default, at most 5)

A tool call waits up to 20 seconds (`PHP_INCLUDE_LSP_READY_WAIT`) for the index of the file's repository. If the index is still being
built the answer is **provisional**: it is made of the files read so far and ends with a note that says how many. A file without a
mapping file above it is an error (`no_mapping_file`): create the file with `php-include-lsp init`.

## MCP: LSP for Codex

Codex has no LSP support. `php-include-lsp lsp-mcp` runs `php-lsp-mcp`, a read-only MCP server in front of the LSP proxy, with the
tools `references`, `definition`, `hover`, `document_symbols`, `workspace_symbol` and `diagnostics` (it has no tool that changes a
file). It opens only the files a call asks about: a generic LSP-to-MCP bridge opens every file of the workspace, and the language
server dies of it. `references` takes a symbol name, or a position; a position of line 1, column 1 returns the files that include
that file. The first call waits for the Intelephense index.

```sh
codex mcp add php-lsp --env CLAUDE_PLUGIN_ROOT=<dir with .lsp.json> -- \
  /path/to/target/release/php-include-lsp lsp-mcp --workspace <repository>/webroot --workspace <another repository>/webroot
codex mcp add php-include -- /path/to/target/release/php-include-lsp mcp
```

`lsp-mcp` fills in what a client such as Codex does not pass: `INTELEPHENSE_BIN` and its directory in `PATH`, the licence file
(`~/.config/intelephense/licence.txt` when it exists), a separate index directory (`~/.cache/php-lsp-mcp`, so that it does not
collide with another Intelephense), and `php-include-lsp lsp --stdio` as the language server. `CLAUDE_PLUGIN_ROOT` is still needed: the
proxy reads `.lsp.json` and `proxy.json` from it. The flags of `php-lsp-mcp` itself are `--workspace` (more than once for several
workspaces), `--lsp-command`, `--storage-path`, `--licence-key`, `--idle-secs` and, after `--`, the arguments of the language server.

With several workspaces (the first one is the default), a call picks its workspace by its `workspace` argument (the whole path of the
root, or the name of its directory). Without it, the `file` decides: an absolute path belongs to the deepest workspace above it, a
relative path to the first workspace where the file exists. A call with neither (`references` with only a `symbol`) goes to the default
workspace. The language server of the default workspace starts with the server; the others start with the first call that concerns
them. Every one is stopped after `--idle-secs` (900 by default, 0 keeps them) without a call, and started again by the next one; its
index stays on disk. Each workspace has an index directory of its own below `--storage-path`. The tool `workspaces` lists the
workspaces and what their language servers are doing.

The workspaces can also come from a configuration file, which gives them names: `--config PATH`, or `~/.config/php-include-lsp/workspaces.json`
when that exists.

```json
{
  "idle_secs": 900,
  "workspaces": [
    {"name": "app", "root": "~/work/app/web", "default": true},
    {"root": "/srv/other/web"}
  ]
}
```

A root starts with `~/` for the home directory, or is relative to the directory of the file. A workspace without a name is named after its
directory; the one with `"default": true` is the default (else the first one). `--workspace` adds to the workspaces of the file, and
`--idle-secs` overrides its `idle_secs`. The `workspace` argument of a call takes a name, the whole path of a root, or the name of a
directory, in that order. Unknown keys, repeated names and more than one default are errors.

## Editor clients (Neovim)

An editor that talks to Intelephense directly can still use the index through the daemon. `php-include-lsp ensure` starts (or replaces
an outdated) daemon, and the `refine` request sorts a list of diagnostics the way the LSP proxy does. A Neovim client
(`lua/php/includes.lua` in the author's config) speaks the daemon's protocol from a `textDocument/publishDiagnostics` handler, and
adds `:PhpIncluders` (a quickfix list of the includers, `[exact]` / `[candidate]` / `[fuzzy]`) and `:PhpVarOrigin`. Intelephense must
then run with `diagnostics.undefinedVariables = "on"`.

## The resident daemon

The index lives in a daemon, not in the LSP proxy, so that it is built once and shared by every front-end (the proxy of every
editor session, the MCP servers, the Neovim client).

**Life cycle.** A client starts the daemon on demand (`php-include-daemon`, detached, in its own session) and tells it the workspace
folders. The daemon looks for the mapping file at or above each folder, else directly below it (up to 10 repositories). It exits
after 15 minutes without a request (`PHP_INCLUDE_LSP_IDLE`); the proxy and the MCP server ping it while they are alive. `ping`
reports the protocol number and the modification time of the binary: a client replaces a daemon that has another protocol or was
started from an older build.

**The build.** The include edges of every file are read on several threads and put into the index in batches under a short lock. When
they are all in the index is `ready`; then the syntax trees are read in the background, on several threads, each file once, the
biggest files first (`warm` when done). A request for a file whose tree is not read yet reads it itself.

**Provisional answers.** Requests are answered while the index is being built. The answer is made of the files read so far (the file
that a request is about is read first, so its own includes are in the answer), and it says so: `meta.provisional` is true and
`meta.progress` is `{done, total}`. The LSP proxy keeps the global-scope "undefined variable" diagnostics hidden until the index is ready
and then publishes them again; the MCP tools add a note to their answer. Once the edges are in, nothing is provisional.

**The watcher.** Every 3 seconds (`PHP_INCLUDE_LSP_POLL`) the daemon re-reads the files whose mtime changed or that are gone, and every
tenth round also lists the repository for new files. The proxy also reports opened, changed and saved files (`track`).

**Protocol.** One JSON object per line over a Unix socket (`$XDG_RUNTIME_DIR/php-include-lsp/daemon.sock`, mode 0600; the log is
`daemon.log` next to it). A request is `{id, method, params}`; a reply is `{id, ok: true, result, meta}` or
`{id, ok: false, error: {code, message}}` with the codes `no_mapping_file`, `bad_request`, `unknown_method`.
`meta` is `{root, state: "indexing"|"ready", provisional, progress: {done, total}, warm}`.

| method | params | result |
|---|---|---|
| `ping` | | `{pid, protocol, binary: {path, mtime_ns}, repos: [{root, state, warm, files, progress}]}` (no `meta`) |
| `open` | `folder` | `{roots}`: the repositories at, above or directly below the folder; their build starts |
| `wait` | `path` or `root`, `timeout` (seconds) | `{ready}`: waits until the edges are indexed |
| `track` | `path` | `{}`: re-reads the file now (an editor buffer was saved or changed) |
| `includers` | `path` | `{includers: [{src, line, col, end, label, scope}]}`, ordered by label, file and line |
| `classify` | `path`, `line`, `name` | `{kind, info}`: what the include flow says about an "undefined variable" (`inherited`, `maybe`, `missing`, `drop`, `keep`) |
| `variable_origin` | `path`, `line`, `name` | `{kind, info}`: `own`, `inherited`, `maybe`, `missing`, `unknown`, `undefined`; `info` is `{file, line}`, or the number of includers for `missing` |
| `resolve_include` | `path`, `line` | `{includes: [{col, scope, known, vague, targets: [{file, label}]}]}` |
| `include_tree` | `path`, `depth` | `{tree: {includes, included_by}}`; a node is `{file, label, line, more, children}` |
| `refine` | `path`, `diagnostics`, `hint` | `{diagnostics}`: P1008 sorted by the include flow, plus the includers hint; works before the index is ready and without a mapping file |
| `shutdown` | | `{}` |

Lines and columns are 0-based in the protocol. See `crates/include-daemon/src/handlers.rs`.

## Performance

Measured on a repository of about 14,000 PHP and template files, 16 threads:

- the include edges of every file are read and put into the index in about 0.5 to 0.6 seconds;
- the syntax trees of every file are read in 7 to 10 seconds in the background (about 24 seconds on one thread; all of the time is
  in tree-sitter);
- a reverse lookup of a fuzzy include scans every dynamic include pattern: about 0.07 ms per file for about 2,000 patterns.

## Development

`cargo build --release`, `cargo test --workspace`. The code is formatted with `cargo fmt` (`rustfmt.toml`: tabs) and has to pass
`cargo clippy --workspace --all-targets -- -D warnings`; the lints (clippy's `all`, `pedantic`, `nursery` and `cargo` groups) are set
once, in `[workspace.lints]` of the root `Cargo.toml`, and every crate takes them. CI (`.github/workflows/ci.yml`) runs both, the tests, and
the daemon and MCP tests on the oldest supported compiler. The few `allow`s in the code say why in their `reason`. The crates:

| crate | what it is |
|---|---|
| `php-include-lsp` | the entry point and the LSP proxy (`proxy.rs`), and `init` (`init.rs`) |
| `include-daemon` | the resident daemon: `repo.rs` (the build), `handlers.rs` (the methods and the reply shape), `refine.rs` (the diagnostics) |
| `include-client` | the client of the daemon: starts it, replaces an outdated one, sends requests; also the protocol number and the runtime directory |
| `include-index` | the reverse include index, the variable flow (`classify`, `origin`) and the include trees |
| `include-resolver` | the mapping file and the include expression resolver |
| `php-scope` | variable scopes, variable definitions and include statements of a PHP file, from its tree-sitter syntax tree |
| `include-mcp` | the MCP server for the include index (`php-include-mcp`) |
| `lsp-client`, `lsp-mcp` | a small LSP client that opens files on demand, and the read-only MCP adapter built on it (`php-lsp-mcp`) |

`reference/` holds the Python code that `include-resolver`, `php-scope` and `include-index` were ported from (`inject.py`,
`scope_ts.py`, `scope.py`, `index.py`). Nothing runs it; the parity scripts use it as the reference that the Rust output is compared
with. It needs Python 3.11+ and [uv](https://docs.astral.sh/uv/). `pyproject.toml` lists the tree-sitter packages, `uv.lock` pins them, and the grammar
(tree-sitter-php) is the version of `Cargo.lock`:

```sh
uv sync     # in the repository root: creates .venv/ (git-ignored); `uv run` does it by itself when it is missing
```

The parity checks print the same lines from the Python code and from a Rust tool, so that the outputs can be diffed:

```sh
uv run test/inject_parity.py FILE... > py.txt;  target/release/inject_scan FILE... > rs.txt;  diff py.txt rs.txt    # the include statements of lines
uv run test/scope_parity.py  FILE... > py.txt;  target/release/scope_scan  FILE... > rs.txt;  diff py.txt rs.txt    # scopes, definitions, includes
uv run test/index_parity.py  ROOT    > py.txt;  target/release/index_probe ROOT     > rs.txt;  diff py.txt rs.txt    # includers, targets, origins, trees
```

`index_probe` takes `PROBE_THREADS` (the number of threads of the parse, 0 for one per CPU) and `PROBE_PARSE_ONLY`.

### Before anything is published

Run `scripts/check-publishable.sh` (it needs `gitleaks` and `ripgrep`). It scans the tree and the whole history with gitleaks
(`.gitleaks.toml`; findings that were looked at and are fine go in `.gitleaksignore`), looks for the home directory of whoever runs it
and for private key blocks, checks that every commit's author and committer address is a GitHub noreply address, and looks for the
strings listed in a local file that is kept out of the repository (`$SGL_CHECK_PATTERNS`, or `~/.config/sgl-check-publishable.patterns`;
`scripts/check-publishable.patterns.example` shows the format). It prints only the file and the line of a match, never the text. Put
there the names of whatever repository the tools were developed against: nothing of it belongs in this tree or in its history.

## Tests

```sh
cargo test --workspace                       # the unit tests (the glob matcher, the layout of init's output, the scope reader, ...)
test/daemon_test.py                          # the daemon: provisional answers during the build, lookups, watcher, replacement, idle exit
test/mcp_test.py                             # the MCP server over stdio, including a provisional answer
test/proxy_test.py <plugin dir> <scenario.json>   # the LSP proxy on a real repository: what it answers itself and what it passes through
test/diag.py <root> <file>...                # diagnostics per code through the proxy (FULL=1 lists all, SAMPLE=1 shows examples)
test/smoke.py <root> <file> <line> <col> <symbol>   # Intelephense through the proxy: licence, indexing, symbol and reference search
test/scope_test.py, test/inject_test.py      # the reference code
```

`daemon_test.py` and `mcp_test.py` build their own temporary repositories. `proxy_test.py`, `diag.py` and `smoke.py` need a real
repository and Intelephense; their configuration is `$CLAUDE_PLUGIN_ROOT/.lsp.json` (or the plugin directory given as an argument).
`proxy_test.py` prints the same lines for any proxy, so two builds can be compared with `diff`. It takes the files to ask about from a
scenario JSON (the format is in its docstring), so that no repository's names are in the script: keep the scenario of a real
repository outside this repository.

## Troubleshooting

- **`... is missing; run cargo build --release`**: a binary that `php-include-lsp` starts is not next to it. Build everything with
  `cargo build --release` and keep the binaries in one directory.
- **`the daemon did not start; see daemon.log`**: read `$XDG_RUNTIME_DIR/php-include-lsp/daemon.log`. A daemon that is already running
  holds `daemon.lock`; `php-include-lsp ensure` replaces one from an older build.
- **No include features for a repository** (`no_mapping_file`): there is no `.intelephense-inject.json` at or above the file. Create it
  with `php-include-lsp init`.
- **Answers end with "provisional"**: the index is still being built; ask again in a moment. The log says when the edges are in
  (`N files indexed in ...`) and when the trees are read.
- **Template variables are reported as undefined, or `.tpl` files are not analysed**: Intelephense did not get its settings. Check
  that `settings` (with `files.associations` for `.tpl`) is in `.lsp.json` and that the client reads it from `$CLAUDE_PLUGIN_ROOT`.
- **Intelephense runs out of memory**: raise `--max-old-space-size` through `NODE_OPTIONS` (there are two Intelephense processes when the secondary is on).
- **Changes in an unsaved buffer are not seen** by the include index (the daemon reads from disk); save the file.
