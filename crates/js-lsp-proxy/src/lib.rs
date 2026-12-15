//! A language server proxy that lets a JavaScript language server (`tsc --lsp --stdio`) read the inline scripts and the
//! scripts of a PHP repository. See docs/js-lsp-proxy.md.
//!
//! * `vdoc`: the virtual document of a template, with the line and the column of every character kept
//! * `mirror`: the workspace the server is told about, and the conversion of the paths in both directions
//! * `proxy`: the messages, as pure functions
//! * `sync`: the incremental changes of a document
//! * `pages`: the pages of a repository, from the include graph
//! * `framing`: the base protocol of LSP on a byte stream

pub mod framing;
pub mod mirror;
pub mod pages;
pub mod proxy;
pub mod sync;
pub mod vdoc;
