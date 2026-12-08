# CLI and configuration

Run `argosy --help` for all commands and `argosy <command> --help` for
command-specific flags. Most commands support `--json` for scripting.

| What you want to do | Commands |
| --- | --- |
| Create and check a bundle | `argosy init [path]`, `argosy validate <path>` |
| Share a bundle without working memory | `argosy package <src> <dest>` |
| Manage pinned imports | `argosy pull <url> <name>`, `argosy update <name>`, `argosy remove <name>`, `argosy sync` |
| Find project slots and imports | `argosy catalog` |
| Build or diagnose search | `argosy index build`, `argosy index status`, `argosy index query <text>`, `argosy index eval <dataset>` |
| Serve tools or install a reviewer | `argosy mcp`, `argosy agent reviewer <harness>` |
| Inspect settings | `argosy config`, `argosy config --json` |

See the [full command list](https://github.com/craft-build/argosy#commands) for
additional commands and flags, and the
[retrieval eval guide](https://github.com/craft-build/argosy/tree/main/evals)
for dataset format and scoring.

## Configuration

Argosy reads BarkML (`.bml`) files under `$XDG_CONFIG_HOME/argosy/`, which
defaults to `~/.config/argosy/`. Put settings in `argosy.bml` or split them
across `.bml` files in that directory. Files are combined in sorted name
order, but duplicate keys are errors, not overrides. Explicit CLI flags
override their corresponding settings.

Start from the annotated [`example.bml`](https://github.com/craft-build/argosy/blob/main/example.bml)
for defaults and examples, then run `argosy config` to confirm the settings and
their sources. Use environment variables for any API keys.
