# Author and share bundles

A bundle is a directory with an `argosy.md` manifest at its root. Each concept
is a Markdown file with YAML frontmatter. The manifest name, namespace, and
concept ID identify the concept in an `argosy://` URI. See the
[format specification](specification.md) for the full requirements.

| Namespace | What belongs there |
| --- | --- |
| `document/` | Curated knowledge such as runbooks, design decisions, and project architecture. |
| `skill/` | Reusable procedures. A skill needs `type: Skill`, a description, and instructions in its body. |
| `memory/` | Working notes from sessions. Argosy excludes these when packaging a bundle. |
| `styleguide/` | Coding conventions. A rule needs `type: Styleguide Rule` and a description. Optional `## Good` and `## Bad` examples help reviewers apply it. |

## Author a distributable book

Pass a path to `init` when you want to author a bundle independently of a
project's writable state bundle:

```sh
argosy init ./team-handbook --name team-handbook --description "Team engineering guidance"
# Add concepts to ./team-handbook/document/, skill/, or styleguide/.
argosy validate ./team-handbook
argosy package ./team-handbook ./team-handbook-dist
```

The packaged directory includes a SHA-256 integrity sidecar and omits
`memory/`. Publish the contents of that directory at the root of a Git
repository to make it pullable. For a standalone archive instead, use
`argosy package --format tar.gz ./team-handbook ./team-handbook.tar.gz`.

## Import and update

From your consuming project's root, replace the example URL with the published
bundle's repository:

```sh
argosy pull https://github.com/your-org/team-handbook team-handbook
argosy update team-handbook --dry-run
argosy index build
```

Imports are read-only. Use `--global` on the import commands for a book shared
across all your projects. `argosy pull` records the exact commit in `argosy.lock`
in the store, not in the consuming repository. `argosy update` reviews the
changes and moves the pin; `argosy sync` restores missing checkouts at their
pinned commits. `argosy catalog` shows the local and imported bundles in each
project slot.

If a bundle ships an integrity sidecar, Argosy verifies it on pull and checks
the verified content again when it opens the import. Integrity is not approval
to follow instructions: imports are unverified by default, and the client is
responsible for deciding whether to follow imported guidance. See the
[trust requirements](specification.md#12-security-and-trust-considerations).
