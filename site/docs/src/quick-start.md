# Quick start

## Install the CLI

With a Rust toolchain installed:

```sh
cargo install argosy
argosy --help
```

To install from a checkout, run `cargo install --path .` from the Argosy
repository root.

## Create a project bundle

From the root of the **project you want to document**, run:

```sh
argosy init
```

Argosy creates a writable bundle under `$XDG_STATE_HOME/argosy` (by default
`~/.local/state/argosy`), outside the project tree. The command prints the
bundle path. From that path, add the following example as `document/development.md`,
or connect your harness and ask it to write a document through MCP:

```markdown
---
type: Development Guide
description: How to verify changes before opening a pull request.
---

# Verify changes

Run the unit tests and the formatter check before opening a pull request.
```

## Build and search the index

Back in the project root, run:

```sh
argosy index build
argosy index query "unit tests" --namespace document
```

The result should include the development concept you just wrote. The default
hybrid mode downloads an embedding model (about 90 MB) on first use. For a
model-free setup or to inspect the index, see [Search project knowledge](search.md).

Next, [connect an MCP client](mcp.md) so your coding agent can search and update
the same knowledge. Register `argosy mcp` as the command the client starts
rather than keeping a separate server running in your terminal.
