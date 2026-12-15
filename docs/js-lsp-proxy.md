# js-lsp-proxy (design)

A language server for the JavaScript of a legacy PHP repository: the inline `<script>` of `.tpl` / `.php` files and the scripts they
load. It stands between an LSP client (an editor, `lsp-mcp`) and a JavaScript language server (`tsc --lsp --stdio` of TypeScript 7),
and lets the second one read what it cannot read by itself.

```
client ──LSP──▶ js-lsp-proxy ──LSP──▶ tsc --lsp --stdio
                    │
                    └─ js-tags (the inline scripts of a template)
```

## The boundary is the protocol

The proxy and the language server talk **standard LSP only**: `initialize`, `textDocument/didOpen|didChange|didClose`,
`definition`, `references`, `documentSymbol`, `workspace/symbol` and the pull diagnostics of LSP 3.17 (`textDocument/diagnostic`).
Nothing of `tsc` itself is used: not its `--api` protocol (MessagePack / JSON-RPC, no promise of stability), not
`--runExternalCode`, not its Go packages. A server that speaks LSP can take its place (`--server`, `--server-arg`).

What differs between servers stays in the proxy's own start-up code (`Proxy::start`), not in the messages that are forwarded:

- the client capabilities that the server needs (pull diagnostics are only available to a client that says it can ask),
- the answers to the requests of the server (`workspace/configuration`, `client/registerCapability`, ...): the proxy answers them
  itself and the client never sees them,
- the command and its arguments.

## The virtual document

`tsc` reads JavaScript, not a template. For a `.tpl` / `.php` file the proxy shows it a **virtual document**: the file itself with
everything but the bodies of the inline scripts written over with spaces (`vdoc.rs`).

- Every character keeps its line and its column (UTF-16 units, as LSP counts them). A position in the virtual document is the
  same position in the file, so **no position is mapped, in either direction**.
- A PHP island inside a script is written over too: with `0` and spaces when it prints something (`var a = <?= $x ?>;` stays valid
  JavaScript, also inside a string), with spaces when it is code (`<?php if ($a) { ?>`).
- Event attributes (`onclick="..."`, `href="javascript:..."`) are part of the virtual document too: the value stays where it is, HTML
  entities in it are written back as characters (`&quot;` becomes `"` and spaces, so the length is kept), and `;` takes the place of
  the closing quote so that two handlers cannot run together.
- Which parts are scripts, handlers and PHP islands comes from `js_tags::inline_scripts`, that is from the syntax tree of the file.

## The mirror workspace

The server finds `tsconfig.json` from the place of a file, not from the workspace root, so the documents have to be below a directory
that has one. The proxy tells the server that its workspace is the **mirror**. The mirror has one directory for each **project**
(`p0`, `p1`, ... for the pages, or the mirror itself for `--preload`), each with a `tsconfig.json` and nothing else (`allowJs`,
`checkJs`, `include: ["**/*.js"]`). The files of the repository are opened there with `didOpen`, from memory; nothing is copied.

- `x.js` is shown as `<project>/x.js`, `x.tpl` as `<project>/x.tpl.js`.
- Everything that comes back is written with the paths of the repository again (`mirror.rs`): locations, symbols, diagnostics.
- A file outside the repository is passed on unchanged.

## What the proxy does with the messages

| from | message | what happens |
|---|---|---|
| client | `initialize` | the repository root is remembered, the server is told the mirror as its workspace and that the client can pull diagnostics |
| client | `initialized` | passed on; then the files of `--preload` are opened in the mirror |
| client | `workspace/executeCommand` | `js-lsp-proxy.setPage` and `js-lsp-proxy.pages` (below) are answered by the proxy |
| client | `didOpen` / `didChange` / `didClose` | the document is shown as its virtual document (a script as it is) in every project that has the file. The proxy keeps the text the client has open and applies the ranges of a change to it (`sync.rs`; UTF-16 columns, `\n` / `\r\n` / `\r`); the server is sent the whole virtual document |
| client | `didSave` | a template that is saved makes the pages be asked again (below); nothing is sent to the server |
| client | `workspace/didChangeWatchedFiles` | the files of the projects are compared with the disk now (below) |
| client | `didChangeWorkspaceFolders`, `didChangeConfiguration` | dropped: they say nothing about the mirror |
| client | any request with `textDocument.uri` | the file is shown in the project of its page (opened there with the whole page if it is not yet); the uri is the project's, the position is the same |
| server | requests (`workspace/configuration`, ...) | answered by the proxy |
| server | `publishDiagnostics` | only for the documents the client opened, and only from the project they are shown in |
| server | everything else | the mirror paths are written back |
| server | the answer to `initialize` | `textDocumentSync` is `{openClose: true, change: Incremental, save}`, because the proxy keeps the whole text and makes the virtual document from it; `executeCommandProvider` lists the two commands |

## Pages

With `--pages` the proxy makes one project for each page. A page is an entry point (a file that nothing includes) and everything it
includes: the scripts that the files load (`<script src>` and the tags PHP pushes onto arrays), the scripts that PHP includes into an inline
script (`<script><?php include 'x.js'; ?></script>`), and the files that have inline scripts or event attributes (`js_tags::PageCache`).
The globals of a legacy page are one scope, so the project of a page is exactly the files the browser would run, whatever their order.

The same global defined by two scripts is then ambiguous only where it really is: the page that loads `loan_simulator.js` is shown that
one, the page that loads `loan_simulator_multi.js` the other, and a page that loads both gets both answers. With `--preload` (one
project for a directory) every duplicate is ambiguous.

Which page a file is shown in:

1. the page the client chose with `js-lsp-proxy.setPage` (a file that the page does not list is opened in it, so that it can be asked
   about from there);
2. otherwise the first entry point above the file (a template is in many pages: the first of `reach.entries`), or the first page of
   the files that load the script.

The commands (`workspace/executeCommand`, answered by the proxy, not by the server):

| command | arguments | result |
|---|---|---|
| `js-lsp-proxy.setPage` | `[entry]` (a repository-relative path or a uri; `""` clears the choice) | `{"page": entry}` |
| `js-lsp-proxy.pages` | `[file]` (a uri or a path) | `{"entries": [...], "shown": entry or null, "chosen": entry or null}` |

Where the pages come from: the include graph is the one of the resident daemon of php-include-lsp (the same index as the PHP proxy
and the MCP tools use; it is started on demand and starts indexing the repository when the client starts). The proxy asks it for the
entry points of a file (`js_entries`) and for the scripts of a page (`page_scripts`).

**Provisional answers.** While the daemon is still building the index, its answers are provisional (`meta.provisional`), as for the
PHP side: a page may lack files, and a template that nothing is known to include is taken as its own page. A question waits up to
`JS_LSP_PROXY_READY_WAIT` seconds (default 1) for the index, then it is answered from what is there, and:

- the diagnostics of the documents that are shown in a provisional page carry a hint on the first line (severity Hint, source
  `js-lsp-proxy`: "[provisional: the include index is still being built (3000 of 14000 files read), ...]"), both in the answers to
  `textDocument/diagnostic` and in `publishDiagnostics`;
- when the index is ready the pages are made again with all their files, the page of a file may be another one, and the client is
  asked to ask for the diagnostics again (`workspace/diagnostic/refresh`); the hint is gone then.

The answers to definition and references carry no mark (LSP has no place for one): the hint of the diagnostics and the log tell. The
language server itself needs no such mark: `tsc` (7.0.2) holds a request until its project is loaded, and does not report progress.

Limits of the pages:

- the workspace of the client must be the repository that has the mapping file (`.intelephense-inject.json`): the paths of the include
  graph and of the client have to be the same;
- every include is followed, also the ones in the branches of an `if`: a page may get more scripts than it runs;
- an include with a variable is not followed (it is counted in `PageSet::fuzzy_skipped`);
- `workspace/symbol` is asked of the server as a whole, so it lists the symbols of every project that is open.

## What changes on disk and in a page

- **A file the client has not open** (the scripts of a page, the templates of its other files) is read from the disk when it is opened in the
  mirror, with its modification time and size. When a request comes, and at most every 500 ms, the proxy compares them with the disk and
  sends a `didChange` for what changed (a file that is gone is closed). It needs no file watcher of the client; `workspace/didChangeWatchedFiles`
  makes the proxy compare at once. A file the client has open is what its changes say: the disk is not read for it.
- **The scripts a page loads** are in the include graph of the daemon, which reads the disk every few seconds (`PHP_INCLUDE_LSP_POLL`).
  A file of the page (the daemon tells all of them, `members`: the entry point and everything it includes, not only the files with inline
  code) that changed on disk, or a template that is saved, makes the proxy ask for the pages again **4 seconds later** (on the next request after
  that): a script that the template loads now is opened in the project of its page, one it does not load any more is closed (unless the client
  has it open there), and the client is asked to ask for the diagnostics again (`workspace/diagnostic/refresh`). Only the pages that have the changed file as a member are made again.

## Not done yet

- scripts that are written by a PHP string (`$tags[] = '<script>...'`) are not part of the virtual document,
- the server is sent the whole virtual document at every change (it is made from the whole text; a script could be sent as ranges),
- a template that the client has open and that changed on disk is not read again (the client's text is the truth until it closes it),
- the includes in the branches of an `if` are not told apart.

## Run and test

```
js-lsp-proxy [--server CMD] [--server-arg ARG ...] [--mirror DIR] [--pages | --preload PATH ...]
```

The default server is `tsc --lsp --stdio`. `--mirror` defaults to a directory of the temporary directory that is removed at the end.

- `cargo test -p js-lsp-proxy`: the virtual document, the paths and every message of the proxy, with no language server.
- `test/js_lsp_proxy_e2e.py`: against a real `tsc` (`JS_LSP_TSC=...`; skipped without it): the definition of a script function from the
  inline script and from an event attribute of a template, the references of the script at the positions in the template, and, with
  `--pages`, two scripts that define the same global: each page is shown its own, and `js-lsp-proxy.setPage` switches.
