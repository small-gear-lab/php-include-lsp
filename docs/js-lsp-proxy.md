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
- Which parts are inline scripts and which are PHP islands comes from `js_tags::inline_scripts`, that is from the syntax tree of the file.

## The mirror workspace

The server finds `tsconfig.json` from the place of a file, not from the workspace root, so the documents have to be below a directory
that has one. The proxy tells the server that its workspace is the **mirror**, a directory that holds nothing but a `tsconfig.json`
(`allowJs`, `checkJs`, `include: ["**/*.js"]`). The files of the repository are opened there with `didOpen`, from memory; nothing is copied.

- `x.js` is shown as `<mirror>/x.js`, `x.tpl` as `<mirror>/x.tpl.js`.
- Everything that comes back is written with the paths of the repository again (`mirror.rs`): locations, symbols, diagnostics.
- A file outside the repository is passed on unchanged.

## What the proxy does with the messages

| from | message | what happens |
|---|---|---|
| client | `initialize` | the repository root is remembered, the server is told the mirror as its workspace and that the client can pull diagnostics |
| client | `initialized` | passed on; then the files of `--preload` are opened in the mirror |
| client | `didOpen` / `didChange` / `didClose` | the document is shown as its virtual document (a script as it is); a change is sent as the whole text |
| client | `didSave`, `didChangeWorkspaceFolders`, `didChangeConfiguration` | dropped: they say nothing about the mirror |
| client | any request with `textDocument.uri` | the uri is the mirror's; the position is the same |
| server | requests (`workspace/configuration`, ...) | answered by the proxy |
| server | `publishDiagnostics` | only for the documents the client opened (the preloaded ones are not its business) |
| server | everything else | the mirror paths are written back |
| server | the answer to `initialize` | `textDocumentSync` is `{openClose: true, change: Full}`, because the virtual document is made from the whole text |

## What the server knows

The server only knows the documents it was told: the ones the client opened and the files of `--preload`. With `--preload js/` the
globals of every script of the directory are known, which is what a legacy page needs (`window` is shared by all scripts).

The scripts of one page are the right set, not the scripts of a directory: two files that define the same global (as
`loan_simulator.js` and `loan_simulator_multi.js` do) make `definition` return both. Choosing the set of a page needs the pages a
script belongs to (`reach` of js-tags) and is the next step.

## Not done yet

- the set of scripts of one page (a mirror project for each page), instead of `--preload`,
- event attributes (`onclick="..."`, `href="javascript:..."`) as part of the virtual document (they fit the same scheme: the value of
  the attribute stays, the rest is written over),
- scripts that are written by a PHP string (`$_header['js'][] = '<script>...'`),
- incremental text synchronization (the client is asked to send the whole text),
- waiting for the project to be loaded: a request that comes too early gets an empty answer (the test repeats it).

## Run and test

```
js-lsp-proxy [--server CMD] [--server-arg ARG ...] [--mirror DIR] [--preload PATH ...]
```

The default server is `tsc --lsp --stdio`. `--mirror` defaults to a directory of the temporary directory that is removed at the end.

- `cargo test -p js-lsp-proxy`: the virtual document, the paths and every message of the proxy, with no language server.
- `test/js_lsp_proxy_e2e.py`: against a real `tsc` (`JS_LSP_TSC=...`; skipped without it): the definition of a script function from the
  inline script of a template, and the references of the script that list the call in the template, at the position in the template.
