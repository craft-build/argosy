# Argosy

Argosy is a knowledge book system for coding harnesses. It stores project
documentation, working memory, reusable skills, and styleguide rules as Markdown
with YAML frontmatter. Agents can search that knowledge across sessions and cite
it by URI, for example `argosy://acme/document/architecture`.

A project has one writable local bundle and can use read-only imports. The
bundles are the source of truth; search uses a rebuildable index. By default,
Argosy embeds passages locally and combines vector similarity with keyword
search. Use lexical mode if you want to run without downloading a model.

## Where to start

- [Quick start](quick-start.md): install Argosy, create a bundle, and run a search.
- [Connect an MCP client](mcp.md): use Argosy from a coding agent.
- [Author and share bundles](bundles.md): write concepts and import pinned books.
- [Bundle format specification](specification.md): see the requirements for
  producers and harness authors.

[Back to the Argosy website](../) · [Rust API reference](https://docs.rs/argosy)
