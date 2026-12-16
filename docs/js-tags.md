# JS tag index (design)

Finds every `<script>` / `<link>` / inline script in a legacy PHP repository, resolves where it loads from, and classifies it.
The tool reports **static facts of the current tree only**. It never reads git history: "when was it added" is answered by
running `git log -S'<search key>'` on the output (see "Using it with git").

## Record (one JSON object per tag site, JSON Lines)

```json
{
  "id": "tpl/tpl/header.tpl:253#0",
  "site": {"file": "tpl/tpl/header.tpl", "line": 253, "col": 4},
  "site_scope": "product",
  "route": "tpl_script_tag",
  "route_note": null,
  "kind": "script",
  "src": {
    "raw": "<?php echo $_root['url'] ?>js/script.js",
    "resolved": "https://www.mansion-review.jp/js/script.js",
    "local_path": "js/script.js",
    "host": "www.mansion-review.jp",
    "search_keys": ["js/script.js"],
    "confidence": "exact"
  },
  "class": "in-house",
  "class_reason": "local_path_exists",
  "target_status": "exists",
  "attrs": {"type": "text/javascript", "async": false, "defer": false},
  "inline": null,
  "emitted_by": null,
  "reach": {"pages": 312, "fuzzy_pages": 0, "entries": ["mansion/id/index.php"]}
}
```

One record per `site` (the place the tag is written). A tag in a shared header that appears on hundreds of pages is **one**
record; the number of pages goes to `reach`. Per-page expansion belongs to `page_scripts`, not to this index.

### `site_scope` (where the tag is written)

| value | meaning |
|---|---|
| `product` | the file is part of the product |
| `sample` | the file is under a directory of `jsSamplePaths`: designer samples and templates the product does not use |
| `vendor` | the file is under a directory of `jsVendorPaths`: third-party code that is part of the repository (libraries such as Zend, mpdf, a WordPress copy) |

It is a separate axis from `class`: a third-party tag inside a sample is still `third-party`, and `sample` tells you it does not run.
Filter on it first (`site_scope == "product"`), then look at `class`.

### `route` (how the tag gets into the page)

The values are meant to be read as they are. The MCP tool description and the JSON Schema `enum` carry the same text.

| value | meaning |
|---|---|
| `php_array_push` | PHP code writes the tag as a string and pushes it onto an array (`$tags[] = '<script ...>'`, `$x['k'] = array('<link ...>')`); `push_target` is the array (`$_header['js']`). Templates usually print such an array in a loop (that template is `emitted_by`, not done yet) |
| `tpl_script_tag` | written directly in a `.tpl` / `.php` as `<script src=...>` |
| `helper_returns_tag` | a function or method returns the tag string (`getJavaScriptTag()`, `fGetHighchartsScriptTags()`); the record is the call, and `helper_tags` lists the tags that the function writes (see below) |
| `php_string_tag` | PHP code writes the tag as a string (`$tags[] = '<script src="' . $base . '"></script>'`, `echo "<script ..."`); `function` names the function or method whose body writes it |
| `php_file_contents` | PHP reads a file into the page (`file_get_contents(G_TPL_PATH . 'x.js')`, also inside `sprintf('<script>%s</script>', ...)`): the file is part of the page, as when it is included. `src.local_path` is the file |
| `document_write` | `document.write('<script src=...>')` inside JavaScript |
| `dom_create_element` | `document.createElement('script')` |
| `tpl_beacon_pixel` | a measurement pixel written directly in a template: an `<img>` that is 1x1 or 0x0 (`width` and `height`) or hidden (`display:none`, `visibility:hidden`, a width and a height of 0 or 1px style), with `kind: "beacon-pixel"`. Only a pixel of another host (or one whose URL is not known) is a record; a 1x1 image of this site is a spacer. In PHP strings the route is the usual `php_string_tag` / `php_array_push`, the `kind` is still `beacon-pixel`. It has `src` (`host`, `search_keys`) like a script, so `find_js_tags` finds it by host |
| `inline_script` | `<script>` without `src` |
| `event_attr` | `on*=` attributes and `href="javascript:..."` |
| `dynamic_js_file` | the JS file is itself PHP/tpl (`x.js.php`, `x.js.tpl`) |

New values may be added; consumers must tolerate unknown ones. `route_note` is a short free-text hint for such cases.
For `php_array_push`, `site` is where the tag is pushed; the template that prints the array is `emitted_by` (below).

External URLs are not a route: they are `src.host` plus `class`.

### `src`

| field | meaning |
|---|---|
| `raw` | the source text of the URL expression, as written |
| `resolved` | URL with constants and known variables substituted; `null` when it cannot be resolved |
| `local_path` | repository-relative path when the target is a file in the repository; otherwise `null` |
| `host` | host of `resolved`, or `null` |
| `search_keys` | fixed substrings, **as written in the source**, that can be given to `git log -S` / `rg`. Every variable is a gap and none is substituted, so `<?= $_root['url'] ?>js/a.js` gives `js/a.js` even when `$_root['url']` is `/admin/`. The scheme, the query and one leading `/` are dropped (`["code.highcharts.com/", "/highcharts.js"]`). Empty when nothing fixed is left |
| `confidence` | `exact` (static), `candidate` (same file name, other path), `fuzzy` (variable parts, pattern match) |

`confidence: fuzzy` together with empty `search_keys` means: check by hand.

### `class` (who wrote it)

| value | meaning |
|---|---|
| `in-house` | inline scripts, and files under the repository's own paths |
| `library` | JS libraries (jQuery, Prototype, Highcharts, colorbox, bxslider, ...) |
| `third-party` | external tags: advertising, measurement, affiliate, tag managers |
| `unknown` | no rule matched; fix it by adding a rule |

`class_reason` is the name of the rule that decided (`inline`, `local_path_exists`, or a rule name from the mapping file).
Rules are evaluated top to bottom and the first match wins.

### `target_status` (does the file the tag loads exist)

| value | meaning |
|---|---|
| `exists` | the file is in the repository (also when found as `x.php` for a missing `x.js`, see `route_note`) |
| `missing` | the URL is of this site and fully known, but no such file is in the repository: a dead reference |
| `external` | the file is on another host; not checked |
| `proxied` | the URL is of this site, but its prefix is one that another system serves (`jsProxyPrefixes`): there is no file to look for here |
| `partial` | the URL has several candidate values (`jsVars` arrays) and only some of the files exist; see `src.candidates` |
| `unresolved` | the URL has an unknown variable or the helper's result is not visible, so it cannot be told |
| `inline` | no file |

It is separate from `class`: a `library` rule can match a path whose file is gone. `class: unknown` with `target_status != missing`
is the set that needs a rule.

### `target_reason` (why a URL is not resolved)

`null` unless `target_status` is `unresolved` or `partial`; then `{"code": ..., "detail": ...}`. Every `unresolved` has one.

| code | when | detail |
|---|---|---|
| `unknown_variable` | a PHP variable of the URL has no value in `jsVars` | the variables (add them to `jsVars` to resolve the URL) |
| `too_many_candidates` | the candidates of the variables give more than 32 combinations | the variables |
| `relative_url` | `../js/x.js`: the file is found from the URL of the page that loads it, which is not known here | the relative path |
| `ambiguous_relative` | a relative URL names several files | the files |
| `some_candidates_missing` | (`partial`) some of the candidates exist and some do not | the candidates that do not exist |
| `helper_call` | a helper function returns the tag (`helper_tags` has the tags that function writes) | the function |
| `captured_output` | what is pushed is the output of the page captured since an output buffer was started (`m_capture::end()`, a function that returns `ob_get_clean()`); the tags are the ones written in the page, not by a function | the function |
| `no_tag_in_expression` | the expression pushed onto an array of `jsPushArrays` holds no tag (a variable that cannot be read) | |
| `empty` | the URL is empty | |
| `other` | none of the above fits | the state of the URL |

`other` is never left out: a repository with many of them has a reason that is not named yet. Consumers must tolerate codes they do
not know. A relative URL that is not found is `unresolved`, never `missing`: `missing` is for a URL that is complete and has no file.

### `emitted_by` (the template that prints the array)

For a tag that is pushed onto an array (`push_target`), `emitted_by` lists the templates that print that array: a loop over it
(`foreach ($_header['js'] as $js)`, found in the files of the repository) in a template that the pages of the tag's file include.
Different pages can have different printers (a header for each kind of page: PC, mobile, admin), so the list can have several
`{"file", "line"}` (at most five, in the order of the file names). `null` when the tag is not pushed onto an array, when no template
prints the array in those pages, or when `jsPushArrays` does not name the array: **the arrays that are looked for are the ones of
`jsPushArrays`**, the tool knows no name. The pages are those of `reach`; a file that nothing includes is its own page. The files have to
have been read (the daemon reads them all before it answers `js_tags`).

### `inline`

`null` for external references. For `inline_script`:

```json
{"bytes": 812, "has_php": true, "php_exprs": ["json_encode($x)"],
 "urls": ["//static.ads-twitter.com/uwt.js"], "hosts": ["static.ads-twitter.com"],
 "globals": ["twq"], "calls": ["twq"], "search_keys": ["static.ads-twitter.com/uwt.js", "twq"]}
```

The body itself is not part of the record. What it says without being parsed as JavaScript (`jsfacts.rs`, a lexical reading of the strings, the
comments and the brackets; at most 20 of each):

- `urls` / `hosts`: the URLs in its strings (`https://…`, `//host/…` that opens a string; `\/` is read as `/`; a PHP expression in one is `*`; no
  fragment) and their hosts.
- `globals`: what it defines as globals: `var`, `let`, `const`, `function` and `class` at the top level, `NAME = …` at the top level, and
  `window.NAME = …` / `window['NAME'] = …` at any depth (`window._taboola = window._taboola || []`, `var yads_ad_ds = …`).
- `calls`: what it calls at the top level (`NAME(…)`, `NAME.method(…)`, `window.NAME(…)`), without the names of the language, the browser and
  jQuery (`twq('config', …)`, `_taboola.push(…)`).
- `search_keys`: for `git log -S`: the URLs as written (no scheme, no query) and the globals of four characters or more.

It is made for the snippets that the advertising and measurement services give, which are mostly inline: the host and the global they leave
are what a person greps for. It is not a model of JavaScript (no regular expression literals, no scope below the top level).

### Finding tags by what they say (`find_js_tags`)

`js_tags::find_tags` (the daemon's `find_js_tags`, the MCP tool of the same name) answers "where are the tags of this host / this global / this
path": every record whose URL (`url`, `raw`, `host`, `key`) or inline script (`inline_url`, `inline_host`, `global`, `call`) has the text in it,
matched without case. `scope` (default `product`; `sample`, `vendor`, `any`) and `class` (`third-party`, ...) narrow it, `limit` (default 100)
caps the list, and `count`, `files` and `by_file` are of all the matches. Every match has the file, the line, the route, the class, the
status, what matched, the search keys to give to `git log -S`, and `reach` (the pages the file belongs to, as in `js_tags`: a template that is
included by many pages answers "this tag is written here, and these pages show it"). It needs every file to have been read; the daemon reads them when the
index is whole (while the index is being built the answer is provisional).

### `reach`

The pages the file of the tag (`site.file`) belongs to. A page is an entry point: a file that nothing includes. The include graph
is read backwards from the tag's file up to those entry points (the include index of the repository is built for this).

| field | meaning |
|---|---|
| `pages` | entry points reached through exact and candidate edges |
| `fuzzy_pages` | further entry points reached only when fuzzy edges (includes with variables whose pattern matches) are followed too |
| `entries` | the first 10 of the `pages` entry points by name, repository-relative |

- `pages: 0` with `fuzzy_pages > 0`: the file is included only through variable includes, so the pages are probable, not certain.
- `pages: 0` and `fuzzy_pages: 0` means no page was found at all (an include cycle, or a file nothing reaches).
- An include whose pattern matches its own file is not an includer (it would hide the page that holds it).
- `reach` is `null` with `--no-reach`.
- It is about the file where the tag is written. For `php_array_push` that is the file that pushes, not the template that prints
  the array (see `emitted_by`).

## Settings (mapping file)

Added to the existing `.intelephense-inject.json`:

```json
{
  "jsWebRoot": "var/www/html/rmansion_nuko/",
  "jsOwnHosts": ["www.mansion-review.jp"],
  "jsSamplePaths": ["var/www/html/rmansion_nuko/_sample_for_designer/"],
  "jsVars": { "$_root['url']": "/", "$_root['pru']": "/" },
  "scopes": [ { "path": "var/www/html/rmansion_nuko/admin/", "jsVars": { "$_root['url']": "/admin/" } } ],
  "jsClasses": [
    { "name": "highcharts-cdn",   "class": "library",     "host": "code.highcharts.com" },
    { "name": "highcharts-local", "class": "library",     "path": "js/highcharts/" },
    { "name": "yahoo-ad",         "class": "third-party", "host": "yahoo.co.jp" }
  ]
}
```

- `jsWebRoot`: the repository-relative directory that the URL `/` maps to. Needed to find the local file of a tag.
- `jsOwnHosts`: absolute URLs of these hosts (and their subdomains) are the site's own and are resolved to local files.
- `jsVars`: the value a PHP variable holds (`$_root['url']`). A value may be an array of candidates (`"$_g_autocomplete_version": ["1.4.11", "1.1.3"]`):
  every combination is tried (up to 32), each result is in `src.candidates`, and `target_status` is `exists` / `missing` when all agree, `partial` otherwise.
  `confidence` is `candidate`, and `search_keys` are still taken from the form with the variable as `*`, because history may hold other values. `$_root[url]`, `$_root["url"]` and `{$_root['url']}` are the same key.
  `scopes[].jsVars` overrides it below that path (the longest path wins), as `constants` do. A variable that is not listed becomes `*`
  in `resolved`, the record is `fuzzy`, and `search_keys` hold the fixed parts only.
- `jsHtaccess`: the `.htaccess` files whose `RewriteRule`s say which file serves a URL that is not a file (repository-relative paths;
  by default `<jsWebRoot>.htaccess`). Only what a rule does to the path is read (see "How a URL is resolved"). The files are read when
  the settings are loaded, so a long-lived process (the daemon) needs a restart after a change.
- `jsProxyPrefixes`: URL prefixes of the site (no leading slash, e.g. `knowhow/column/`) that the web server hands to another system, such
  as WordPress or another repository behind a proxy. A URL of the site that has no file and starts with one is `proxied`, not `missing`
  (a file that exists is still `exists`). The settings of the web server are not read: the prefixes are told here.
- `jsUrlPrefix`: the part of the URL that comes before what `jsWebRoot` holds, for a site that is served below a path (`shinchiku/`: the web
  root is `https://www.example.jp/shinchiku/`). A URL of the site that starts with it is looked for in the web root with the prefix taken off
  (`/shinchiku/js/form.js` is `<jsWebRoot>js/form.js`), and one that does not start with it (`/js/form.js`, or the same under the host of the
  site) is **another system's**: `target_status: proxied`, whatever file of that name the web root has. It is the reverse of `jsProxyPrefixes`
  (the prefixes that are another system's below this web root). A path that starts with a variable is looked for as it is (the variable may
  hold the prefix: `jsVars` can then say `$_root['url']` is `/shinchiku/`). `search_keys` stay as written, with the prefix.
- `jsSamplePaths`: repository-relative directories (prefixes) that hold samples the product does not use; every tag below them gets
  `site_scope: "sample"`.
- `jsPushArrays`: the arrays that PHP code collects tags in and a template prints (`["$_header['js']", "$_header['style']"]` in a repository
  that does so; the names are only what the repository calls them, the tool knows none). Tags written as strings are found wherever they are
  pushed, with the array as `push_target`; the list is for what is pushed onto them that is **not** a tag string: a call of a helper
  (`helper_returns_tag`), or a file that is read in (`php_file_contents`). A call that is pushed onto an array that is not named is not a record.
- `jsVendorPaths`: directories (prefixes) of third-party code that is part of the repository; every tag below them gets `site_scope: "vendor"`
  (they are used, but they are not the product's own scripts: a `<script>` in the mail library is not a script of a page).
- `jsClasses`: rules with `name`, `class`, and `host` and/or `path`. The first rule whose fields all match decides.
  `host` matches the host or a subdomain of it. `path` is a prefix of the path **relative to the web root** (`js/highcharts/`),
  not of the repository path. A rule with neither is ignored.

Without a rule: an inline script is `in-house` (`inline`), a tag whose file exists in the repository is `in-house`
(`local_path_exists`), a tag of this site whose file does not exist is `unknown` (`local_file_not_found`: a dead reference),
and any other is `unknown` (`no_rule`).

A missing `x.js` is looked up as `x.js.php`, `x.php`, `x.js.tpl` (a RewriteRule may serve it). If one exists it becomes `local_path`,
the record is `candidate`, and `route_note` says so.

## Suggested settings (`--suggest`)

The settings above are facts about one repository, and finding them by hand is the longest part of using the tool on a new one.
`js-tags-scan --root <repository> --suggest` reads the tags with the settings that are there (none is needed) and prints one JSON object:

```json
{
  "settings": { "jsPushArrays": ["$tags"], "jsVars": { "$_u['cdn']": null }, "jsProxyPrefixes": ["blog/"], "jsVendorPaths": ["app/libs/"], "jsHtaccess": ["web/.htaccess", "web/blog/.htaccess"], "jsClasses": [{ "name": "ad.example", "host": "ad.example", "class": null }] },
  "evidence": { "jsVars": [{ "value": "$_u['cdn']", "count": 2, "places": [{ "file": "a.tpl", "line": 3 }] }] },
  "product_targets": { "exists": 912, "missing": 25, "external": 203 }
}
```

`settings` can be pasted into the mapping file, and is only a list of what to look at: a value that only a person knows is `null`
(`jsVars` value, `jsClasses[].class`), and the settings reader skips it, so pasting changes nothing until it is filled in. `evidence`
gives for every key the values with their count (the top 20) and up to three places. Only product tags (`site_scope: "product"`) are
counted, except for the two directory keys.

| key | what is suggested | how |
|---|---|---|
| `jsPushArrays` | arrays that two or more tags are pushed onto (`push_target`) that the settings do not name | counted from the records |
| `jsVars` | the variables of a URL that have no value (`target_reason: unknown_variable`) | counted from the records; a call such as `Finder::path('x')` is not a variable and is under `evidence.unresolved_calls` |
| `jsProxyPrefixes` | a directory (one or two deep) of the site where two or more files are missing and no file exists | counted from the records |
| `jsVendorPaths` | the directory of a tag file that is called `vendor`, `vendors`, `lib`, `libs`, `third_party`, `thirdparty`, `3rdparty`, `node_modules`, `external` or `bower_components` | by the name of the directory |
| `jsSamplePaths` | the directory of a tag file whose name starts with `sample`, `_sample`, `demo` or `example` | by the name of the directory |
| `jsHtaccess` | the `.htaccess` files with a `RewriteRule` that the settings do not read (the whole list: the setting replaces the default) | `git ls-files` |
| `jsClasses` | a rule without a class for each host of an external tag that no rule names | counted from the records |

The directory names are the only guess that is made without the records, and they are guesses: look at the evidence before taking them.
What the tool cannot suggest: `jsWebRoot`, `jsOwnHosts`, the values of `jsVars` and the class of a host.

## How a URL is resolved

For a URL of the site, in this order:

1. the file exists at the web root (`jsWebRoot` + the path): `exists`;
2. a `RewriteRule` of the `.htaccess` takes the path to a file that exists (`js/tc/tracking.js` to `js/tc/tracking.php`): `exists`,
   and `route_note` says which rule (`.htaccess:844`). The confidence is `exact`, or `candidate` when a `RewriteCond` stands before the
   rule (the condition is not evaluated). A rule that takes the URL to a file that does not exist leaves it `missing`, with the note;
3. a URL with a variable that has no value, or a relative URL, that a rule can take when the variable is replaced by a sample (`1`, `a`)
   and a relative URL is tried from the literal beginning of the rule (`<?= $id ?>/js/index.js` from `mansion/` is
   `mansion/1/js/index.js`): `exists` with the confidence `candidate`. A rule whose group would take all of the URL (`^a1/(.*)$`) does not
   count: it matches anything;
4. a missing `x.js` that has `x.js.php`, `x.php` or `x.js.tpl` beside it, when no rule was found: `exists`, `candidate` (a guess).

Redirects (`R`), `F`, `G`, `P` and a target with `%{...}` are not rules of this kind. What is after `?` or `#` is not part of the file,
so a variable there does not matter.

## Status of the first version

Done: `php_array_push`, `php_string_tag`, `php_file_contents`, `tpl_script_tag` (also for `<link>` of stylesheet / preload / modulepreload / prefetch), `inline_script`,
`document_write`, `helper_returns_tag` (name of the called function in `search_keys`), classification, the settings above, `reach`.

Notes:
- The PHP and HTML parts of a file are told apart by the syntax tree (tree-sitter-php), so a `?>` inside a PHP string or comment (`/* ... ?> ... */`) does not end the block. A file whose tree has errors falls back to a plain scan for `<?php` and `?>`.
- When one variable appears several times in a URL it takes the same candidate value in each place.
- A tag inside an HTML comment (`<!-- ... -->`) is not loaded and gets no record. IE conditional comments (`<!--[if ...]>`) are kept.
- Hosts are compared without case and port; `/../x.js` cannot leave the web root.
- A URL of this site written without a host takes the first of `jsOwnHosts` when the `jsClasses` rules are matched.


### All the pages of a file (`pages_of`)

`reach.entries` lists ten pages, and `find_js_tags` up to thirty. `js_tags::pages_of` (the daemon's `pages_of`, the MCP tool of the same
name) lists every page of a file, sorted by path: `{"file", "fuzzy", "pages", "fuzzy_pages", "matching", "remaining", "entries", "next_cursor"}`.
`contains` (without case) and `prefix` narrow the paths; `limit` (default 200) caps one answer, and `next_cursor` is the path of its last page
(`null` at the end): ask again with `cursor` set to it to get the pages that sort after it. The cursor is a path, not a position, and the daemon
keeps nothing between two questions, so pages that appear or go in between cannot repeat or skip another one. `fuzzy: true` lists the pages that
are reached only through includes with variables, instead of those reached through exact and candidate edges. It needs the include index only,
not the script tags.

### Helper functions

A function that returns script tags writes them as strings in its body. Those tags are records of their own (`php_string_tag`, with
`function`). A call of the function pushed onto an array of `jsPushArrays` (`$tags[] = $w->getJavaScriptTag()`) is a `helper_returns_tag` record whose `helper_tags`
are the tags written by the functions of that name anywhere in the repository (a method that several classes define is tied to the
tags of all of them). A tag that a function writes belongs to the pages that call the function, not to every page that includes the file
that defines it: `PageCache` leaves it out of a page unless the page calls the function. Resolving a call needs every file to have been
read: the daemon does it before it answers `js_tags` and `page_scripts`, and `js-tags-scan` reads all files first.

A helper that returns what another helper writes (`function plugins() { $all = tags(); ...; return implode(..., $list); }`) is tied to the
tags of the function it calls: for each function, the calls in its body are read, and a function that writes no tag itself takes the
tags of the functions it calls (up to three deep). Such a tag has `via`, the function it comes through; it is **what the outer function
may return**: it can drop, filter or reorder the tags (`array_shift` in the example), and the tool does not read what it does. Only
the files that also have a tag, a push or an output buffer are read for these calls: a forwarding function in a file with none of them
is not found. A function that returns `ob_get_clean()` and the like is a **capture**: a call of it is `captured_output`, not `helper_call`.

`src.raw` is the text of the URL as written: a PHP tag that is a whole island (`<?php echo $a['u']; ?>`, `<?= $_root[url] ?>`) is as it
is in the file. In a tag that PHP writes as a string, each variable is shown as `<?= expr ?>` (the string is not a template).

Known gaps (not fixed yet):
- the line of a tag in concatenated strings is taken from the first literal.

Not yet:
- `event_attr` (`on*=`, `href="javascript:"`), `dom_create_element`, `dynamic_js_file` as a route of its own.
- `sprintf(...)`, `file_get_contents(...)` and the like around a tag string.
- the body of an inline script is read lexically only (`inline`): there is no JavaScript parser, so no scopes below the top level.

Library: besides the index,
- `js_tags::inline_scripts(src)` returns the JavaScript of a file as byte ranges of the source: the bodies of inline scripts, the values
  of event attributes (`onclick="..."`) and the code of `href="javascript:..."`, each with its PHP islands and whether an island
  prints something. `js-lsp-proxy` builds its virtual documents from it (see docs/js-lsp-proxy.md).
- `js_tags::PageCache::page_set(entry)` returns the scripts of one page: the scripts that the files it includes load, the scripts that
  PHP includes into an inline script (`<script><?php include 'x.js'; ?></script>`), and the files that have inline code. The order is not
  kept (the globals of a page are one scope); includes with a variable are counted, not followed.

- `js_tags::Store` keeps what is read from the files (the records and whether a file has inline code) until a file's modification
  time or size changes. The daemon holds one for each repository and fills it right after the include index, so the questions below
  are answered from memory: `js_tags::file_tags`, `js_tags::who_loads` and `js_tags::page_scripts` are what the MCP tools `js_tags`,
  `who_loads_js` and `page_scripts` ask (see the README).

Run: `js-tags-scan --root <repository> [--no-reach]` (JSON Lines on stdout; files are those of `git ls-files '*.php' '*.tpl'`). Reading
the files takes most of the time (the tree-sitter parser: about 7 s for the 1.5k files with tags of mansion-review.jp); the include index
for `reach` and `emitted_by` adds about 10 s, and `--no-reach` skips it. `--suggest` prints the settings the tags suggest instead of the tags (next section).

## Using it with git

The tool does not know history. To answer "since when":

1. take `search_keys` of a record,
2. run `git log -S'<key>' --reverse -- <site.file>` (and without `--` for moved or duplicated trees),
3. join the result with the record by `id`.

Tags with empty `search_keys` are listed as "needs manual check".

## Out of scope (for now)

- git history, purpose of a tag (a human decides; the tool only gives the evidence).
- parsing inline script bodies and symbol tracking (next phase, built on this index).
- external JS contents.
