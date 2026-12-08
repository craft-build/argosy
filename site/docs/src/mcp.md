# Connect an MCP client

`argosy mcp` serves the [Model Context Protocol](https://modelcontextprotocol.io/)
over stdio. The client launches it; there is no HTTP port to configure. Run the
following setup from the same project root used with `argosy init`.

## Claude Code

```sh
claude mcp add argosy -- argosy mcp
```

For clients that use an `mcpServers` configuration, such as Cursor, the equivalent
entry is:

```json
{
  "mcpServers": {
    "argosy": { "command": "argosy", "args": ["mcp"] }
  }
}
```

If the client can't find `argosy`, supply the absolute path to the installed
binary.

## OpenCode

Use the [local MCP server setup](https://opencode.ai/docs/mcp-servers/#local):

```sh
opencode mcp add argosy -- argosy mcp
opencode mcp list
```

## Use the knowledge tools

Ask the agent to search Argosy for a known topic, such as “how do I verify
changes?” from the [quick start](quick-start.md). Tool calls take the absolute
project root in `cwd`. MCP resources, which don't take tool arguments, use the
server's working directory instead. Browse `argosy://_argosys` for the active
bundles and `argosy://<name>/_index` for a bundle's contents.

Use `search` to find passages, `read` to expand one, and `list_skills` to see
what procedures are available. MCP writes go to the local bundle and update the
index in the same session. If your client supports prompts, `scan` can document
a project and `dream` can consolidate working memory.

## Select toolsets

By default the server advertises all compiled-in toolsets. Run
`argosy mcp --toolsets knowledge,review` to limit what the client sees, or set
`mcp.toolsets` in [user configuration](cli.md#configuration). The command-line
option takes precedence.

| Toolset | What it provides |
| --- | --- |
| `knowledge` | Search and read concepts, discover skills, and write local knowledge. |
| `review` | Snapshot a Git diff, inspect the changes, and record findings grounded in styleguide rules. |
| `code` | Code navigation and inspection, including `outline`, `zoom`, and `repomap`. |

`review` and `code` require the default `code-tools` build feature. Clients with
prompt support can use the `review` prompt; alternatively, install a reviewer
definition with `argosy agent reviewer <opencode|claude|kiro-cli>`.

[Craft](https://craft-build.github.io/craft/docs/argosy.html) uses Argosy in
process and doesn't need a separate MCP setup.
