# argosy

Knowledge book system for coding harnesses. Argosy manages **OKF knowledge
bundles** — directories of markdown concepts with YAML frontmatter — and
serves them to any MCP-compatible harness (OpenCode, Claude Code, editors)
as searchable, referenceable knowledge: `argosy://<name>/<namespace>/<id>`.
The bundle format follows the [Open Knowledge Format][okf]
([spec][okf-spec]); argosy's own requirements are in
[`docs/specification.md`](docs/specification.md).

[Website](https://craft-build.github.io/argosy/) ·
[Documentation](https://craft-build.github.io/argosy/docs/) ·
[Build the site locally](site/README.md)

[okf]: https://github.com/GoogleCloudPlatform/open-knowledge-format
[okf-spec]: https://github.com/GoogleCloudPlatform/knowledge-catalog/blob/main/okf/SPEC.md

Argosy data never lives in the project tree — agents working the tree
would read the markdown directly, bypassing the argosy MCP tools.
Everything lives under the user's argosy state dir (`$XDG_STATE_HOME/argosy`,
default `~/.local/state/argosy`):

```
<state>/
├── global/                   user-wide read-only imports (argosy pull --global)
│   └── <name>/
├── README.md                 generated global catalog (argosy catalog --write)
└── projects/<slug>/          one slot per project, keyed by its root path
    ├── .project-root         the slot's canonical project root (sidecar)
    ├── default/              the local, writable bundle (argosy init)
    ├── <name>/               pulled read-only imports (argosy pull)
    └── index.db              the derived hybrid index (argosy index build)
```

`<slug>` is the project directory's name plus a short hash of its
absolute path (e.g. `craft-1a2b3c4d`), so same-named projects never
collide. The `.project-root` sidecar is written when the slot is created
(`argosy init`, a project-scoped `argosy pull`), letting the catalog map
each slot back to its project and flag stale slots.

Each bundle holds four reserved namespaces — `document/` (curated prose),
`skill/` (harness skills), `memory/` (session learnings, never packaged),
and `styleguide/` (lintable rules) — plus any producer-defined custom ones.

## Install

From crates.io:

```sh
cargo install argosy
```

Or from a checkout:

```sh
cargo install --path .
```

## Quickstart

```sh
# 1. Create this project's local bundle (named after the directory).
argosy init

# 2. Add knowledge (or let your harness do it via MCP, below).
argosy pull https://github.com/your-org/shared-argosy company-rules

# 3. Build the search index (hybrid BM25 + vectors).
#    FIRST RUN downloads the embedding model (~90 MB) into the argosy
#    cache ($ARGOSY_EMBED_CACHE_DIR or the platform cache dir); later runs
#    are offline.
argosy index build

# 4. (Optional) Fetch the decision model that lets `ask` pick an answer
#    (~1.7 GB, once, into $ARGOSY_DECISION_CACHE_DIR or the platform cache
#    dir) and select it with `decision { provider = "tract"  model = "laya" }`.
argosy models pull laya

# 5. Serve the MCP server on stdio.
argosy mcp
```

Wire it into a harness. OpenCode (`opencode.json`):

```json
{
  "mcp": {
    "servers": {
      "argosy": { "type": "local", "command": ["argosy", "mcp"] }
    }
  }
}
```

Claude Code:

```sh
claude mcp add argosy -- argosy mcp
```

or in an `.mcp.json` at the project root (or `~/.claude.json` for all
projects):

```json
{
  "mcpServers": {
    "argosy": { "command": "argosy", "args": ["mcp"] }
  }
}
```

The same `mcpServers` shape works for Cursor and ZCode; any MCP client that
can spawn a stdio server can host argosy.

### Toolsets

The advertised surface splits into three toolsets: `knowledge` (search,
`search_rules`, reads, skills, and the local-argosy write tools — the
core), `review` (the four review-session tools), and `code` (the seven
code-intelligence tools below). By default the server advertises
everything it was built with; a host that wants a smaller context
footprint restricts it, either on the command line or in the user
config:

```json
{
  "mcpServers": {
    "argosy": { "command": "argosy", "args": ["mcp", "--toolsets", "knowledge,review"] }
  }
}
```

```bml
# ~/.config/argosy/argosy.bml — the flag above overrides this
mcp {
    toolsets = "knowledge"
}
```

Unknown spellings are startup errors, tools of a disabled toolset are
rejected as unknown tools, and the server instructions name the live
sets. Compile-time features still apply: a build without `code-tools`
never serves the `code` or `review` tools regardless of the selection.

Every tool also declares an `outputSchema` describing its
`structuredContent` — the tools-spec contract — and the resources
side advertises one RFC 6570 template,
`argosy://{argosy}/{namespace}/{+id}`, covering every concept in every
active argosy (browse an argosy's `argosy://<name>/_index` listing to
discover ids).

The server exposes hybrid `search` / `search_rules` tools (exact-term BM25
fused with vector similarity by reciprocal rank, so identifiers and rule
IDs rank next to paraphrases), `argosy://`
resources (including the global `argosy://catalog`), a `read` tool for
concepts in any active argosy (including
read-only imports), skill listing with trust tiers, and write tools for the
local argosy's `document/`, `memory/`, and `styleguide/` namespaces. `search`
hits carry the matched passage: long concepts are chunked by heading, and each
hit returns the passage text, its heading breadcrumb, and a 1-based body line
range that `read` accepts (`start_line`/`end_line`) to widen without fetching
the whole concept. `search_rules` hits
additionally carry the rule's `## Good` / `## Bad` sections and its
`priority` (`error`/`warn`/`info`) when set, so a review sees the examples
and their weight in one call. Writes
reconcile the index immediately — a concept written through MCP is
searchable in the same session. The embedding model loads lazily: until the
first `search`, startup is instant and works offline. It also serves
a `dream` prompt: a guided memory-consolidation pass (merge, update,
delete, deduplicate) that harnesses can run whenever the local memory
feels redundant — and a `scan` prompt: a project-documentation pass that
investigates the codebase and writes the core document set (`summary`,
`architecture`, `tech`, `development`) into the local argosy, updating
existing documents in place.
It also serves a `review` prompt with arguments for the project root and
working-tree base or commit. The workflow snapshots the diff, runs a
deterministic pre-pass (styleguide rules with a `pattern` regex are matched
against the added lines and recorded as `origin: "pattern"` findings at
confidence 1.0), reads the affected code and its blast radius, grounds
verified findings in qualified styleguide-rule URIs — rejecting paths,
lines, or rules the snapshot does not contain — records them as structured
review findings, and returns a prioritized verdict without modifying files.

Agents reach all of this through the tools and `argosy://` resources, never by
reading the argosy state directory on disk — the on-disk layout is an
implementation detail, not a supported interface.

When a decision provider is configured (the optional `decision { ... }`
section in `argosy.bml` — a self-hosted `laya-serve`, any Jev-compatible
endpoint, or a local tract model), three advisory capabilities turn on. The
`ask` tool retrieves candidate concepts, asks the provider which candidate
answers the question, and returns the selection with its calibrated
confidence. `search_rules` reranks candidate rules by applicability to the code
under review, writing an `applicability` probability onto each hit. And
`report_finding` records an advisory `assessment` on each finding (whether the
code supports it and what severity it reads as), visible through
`review_findings`. Every decision request is fitted to a token budget
(`decision.max_input_tokens`, default 512 — the smallest context laya's
checkpoints read): over-budget requests are trimmed before inference, longest
fields first and marked in place, so a long question, rule set, or diff hunk
neither errors at the provider nor gets silently cut past its questions.
All three are fail-open: when decisions are disabled or the provider is
unavailable, `ask` returns the embedding hits, rules keep their embedding
order, and findings are recorded unassessed. None of it ever filters or drops
a finding. argosy ships no model weights for this — the endpoint is the
user's to run or subscribe to, or the model is fetched on request.

`provider = "tract"` decides in-process instead: a decision model runs on
[tract](https://github.com/craft-build/animist/blob/main/docs/tract.md#decision-models)
through animist 0.10, the way `index.embedding.tract` runs embeddings — no
server, no API key, no endpoint to validate. `decision.model` names the
model. `laya` is a built-in preset: `argosy models pull laya` fetches it once
(~1.7 GB from `receptron/laya-onnx`, a pinned ONNX export of
`convaiinnovations/laya`) into `$ARGOSY_DECISION_CACHE_DIR` (else the
platform cache dir), checks every file against its pinned SHA-256, compiles
it, and runs one sample decision, so a broken artifact fails there and not
at the first `ask`; `argosy models list` shows what is on disk. Until then the configuration still validates: `argosy mcp`
starts, every decision fails open to search, and the note carries the pull
command. With a preset the `tract` block is optional — only its `runtime` is
read. Any other `decision.model` is a `decision.tract.decision_models` entry
pointing at a directory you exported yourself — `readout.json` plus
`model.onnx` (or `model.nnef.tgz`), and the `tokenizer.json` it names.
`decision.timeout_ms` does not apply: a graph compile or forward pass cannot
be interrupted. Artifacts load and compile on first use.

```bml
decision {
    enabled = true
    provider = "tract"                 # laya-serve (default) | jev | tract
    model = "laya"                     # a built-in preset, or a decision_models entry
    max_input_tokens = 512             # still applied before inference
    tract { runtime = "auto" }         # auto | cpu | metal | cuda — all a preset reads
    # A custom entry instead, selected through `model = "mine"`:
    # tract {
    #     models_dir = "~/models"        # base for relative artifact/tokenizer paths; `~` expands at load
    #     decision_models {
    #         "mine" { artifact = "laya-onnx"  tokenizer = "laya-onnx/tokenizer.json" }
    #     }
    # }
}
```

`endpoint`, `api_key_env` and `timeout_ms` are ignored for `provider = "tract"`.

### Trust and integrity of imported argosys

Imported books are shared content, so they are never taken at their word:

- **Integrity sidecar.** `argosy package` emits an `argosy-integrity.txt`
  sidecar (one SHA-256 per file). `argosy pull` verifies it after cloning —
  a book whose sidecar disagrees with its contents is refused and leaves no
  checkout — and records what it verified in a stamp beside the checkout
  (`<name>.import-integrity`, outside the cloned tree). Every later open
  re-verifies against that stamp: content tampered with after the pull, a
  deleted sidecar, or a rewritten "self-consistent" one all fail closed.
  A tampered import is *excluded* from the session (never served) and
  reported under `excluded` in the `argosy://_argosys` resource and as
  `INTEGRITY FAILED` in the catalog; `argosy remove` it and re-pull. A
  book that ships no sidecar was never packaged and simply has nothing to
  verify.
- **Pinned, reproducible imports.** Every pull records a pin in
  `argosy.lock` beside the checkouts — source URL, tracked ref, and the
  exact commit whose integrity was verified — so a book can never silently
  change underneath you: re-pulling a pinned import reproduces the pinned
  commit, and a pin that can no longer be checked out upstream (a rug pull
  by force-push) fails loudly instead of falling back to the new HEAD.
  `argosy update` is the only thing that moves a pin, and it shows the
  unified diff of `skill/` and `styleguide/` — the namespaces that steer
  agents — plus per-namespace change counts, verifies the new commit with
  the same pull-time checks, and asks before replacing anything (the old
  checkout survives any refusal untouched). `argosy sync` materializes a
  whole lockfile at its pins (from another machine with `--from`), which is
  how a team reproduces one store on many machines without argosy ever
  writing into the project tree.
- **Provenance-capped trust tiers.** A skill's `verified` frontmatter is
  relayed verbatim only for your local book. An import's self-claim is
  capped at what *you* configured for it, defaulting to `unverified` —
  `list_skills` and `get_skill` surface the capped tier:

  ```bml
  # ~/.config/argosy/argosy.bml
  trust {
      "acme-shared" = "machine-confirmed"   # unverified | machine-confirmed | human-reviewed
  }
  ```

  Keys are manifest names (the `argosy://` URI spelling); an import with no
  entry reads as `unverified` whatever it claims. Treat imported content as
  untrusted input regardless of tier: confirmation policy is your harness's
  decision (the spec's SEC-1/SEC-2/SEC-3).

### Code-intelligence tools

The same server also serves read-mostly **code-intelligence tools** over
the workspace directory it was spawned in (the `code` toolset; the review
tools are the `review` toolset — see [Toolsets](#toolsets)), ported from Craft:

| Tool | What it does |
|---|---|
| `outline` | Structural outline of a file or directory (nested symbol tree with signatures and line ranges, or a flat file table). |
| `zoom` | The body of one symbol (or a line range) in a file, with a numbered gutter. |
| `astgrep` | AST search/replace with `$VAR` / `$$$BODY` metavariables — dry-run diffs by default; `apply` writes, with syntax validation and rollback. |
| `conflicts` | Find (and optionally resolve `@ours` / `@theirs` / `@base`) git merge-conflict markers. |
| `inspect` | Quick health check: TODO/FIXME/HACK/XXX scan plus `git status`. |
| `callgraph` | Intra-file call graph: `call_tree`, `callers`, `impact` (blast radius). |
| `repomap` | Token-budgeted, PageRank-ranked map of a repository's definitions. |
| `start_review` | Snapshot tracked repository changes or one specific committed revision into an in-process review session; runs a deterministic pre-pass over the added lines (styleguide rules with a `pattern` become `origin: "pattern"` findings immediately); returns an ID for reading the diff and recording findings without opening a network port. |
| `review_diff` | List changed files in a review session or read one file's immutable snapshotted patch. |
| `report_finding` | Attach one validated, P0–P3 automated finding—with confidence, line range, suggestion, and qualified rule URIs—to a review session; the path must be a changed file, the lines inside its changed hunks, and each rule URI a resolvable styleguide rule; identical retries deduplicate. |
| `review_findings` | Read or filter the structured automated finding set for a review session (pattern pre-pass findings carry `origin: "pattern"`). |

Every path argument resolves inside that workspace (set
`code_tools { allow_external_paths = true }` in the user config to opt
out). `astgrep` (with `rewrite` + `apply`) and `conflicts` (with
`resolve`) are the only ones that write files, and both refuse to write a
file that was never read through these tools — or that changed since the
last read. The tools pull in
~35 tree-sitter grammars; builds that don't need them can drop the
default `code-tools` feature (`--no-default-features` plus the features
you want) for a much faster, smaller compile.

## Reviewer subagent

`argosy agent reviewer <harness>` writes a read-only `reviewer` subagent
definition into the harness's agent directory (`.opencode/agents/`,
`.claude/agents/`, or `.kiro/agents/`). The reviewer reads the code,
grounds findings in the project's styleguide rules via the argosy MCP
tools, records structured findings in the review session, and reports
prioritized findings (P0–P3) with a final verdict —
adapted from Craft's built-in reviewer. Harnesses with MCP prompt support can
invoke the same process through the `review` prompt without installing a
subagent. Register the argosy MCP server with the harness to enable rule
grounding and structured findings.

## Configuration

User configuration is BarkML under `$XDG_CONFIG_HOME/argosy/` (default
`~/.config/argosy/`): the single file `argosy.bml` plus every `*.bml` in
that directory, combined in sorted name order (a key set twice is an
error, never a silent override). [`example.bml`](example.bml) documents
every supported option with its default; `argosy config` prints the
resolved configuration and `argosy config --json` prints it as JSON.

## Commands

| Command | What it does |
|---|---|
| `argosy init [path]` | Create a bundle (manifest + reserved namespaces). |
| `argosy validate <path>` | Structural + namespace-contract validation with requirement IDs (`--namespace` scopes one namespace). |
| `argosy pull <url> <name>` | `git clone` an external argosy into the project's argosy store under the state dir (`--global` for the user-wide store) and record its pin in `argosy.lock`; a pinned-but-missing checkout is re-cloned at its pinned commit, not at whatever the remote serves now. |
| `argosy update <name>` | Move one import's pin to what its tracked ref resolves to now — after showing the `skill/`/`styleguide/` diff and re-verifying integrity (`--dry-run` previews, `--yes` applies unattended, `--reference` follows another branch or tag). Update candidates and swap backups live under `<store>/.updates/`, where checkout discovery never enumerates them. |
| `argosy remove <name>` | Delete one import's checkout (and its integrity stamp and pin). |
| `argosy sync` | Bring the store in line with its pins: clone missing checkouts at their pinned commit, report drifted ones (`--from <lockfile>` adopts pins carried from another machine first). |
| `argosy index build` / `status` / `query` / `eval` | Build/diff/search the hybrid index (BM25 + vectors) at `<state>/projects/<slug>/index.db`; embeddings come from the local animist/tract backend by default (see [Embedding backends](#embedding-backends)) or a remote server configured in `index.embedding.remote`; with `index.search_mode = "lexical"` in the user config the model is never downloaded and search is BM25-only. `eval` scores a labeled dataset (recall@k, MRR) and exits 1 below its floors. |
| `argosy package <src> <dest>` | Distributable copy (`--format tar.gz`), integrity sidecar, `memory/` always excluded. |
| `argosy convert styleguide <yaml-dir>` | Import legacy YAML rule sets as styleguide concepts (additive, re-runnable). |
| `argosy catalog` | Generate the global catalog of every project slot (markdown; `--json` for machine output, `--write` to `<state>/README.md`, `--redact-home` to rewrite home paths as `~`). |
| `argosy agent reviewer <harness>` | Install the read-only `reviewer` subagent definition into a harness (`opencode`, `claude`, `kiro-cli`); `--force` replaces an existing one. |
| `argosy mcp` | Serve argosys over MCP on stdio; every tool call selects its project with `cwd` (no argosy needed at startup), sessions open lazily and are cached under a TTL/LRU bound (so an idle project session reopens and picks up new imports). |
| `argosy models list` | The built-in decision models (`laya`) and whether the pinned revision is in `$ARGOSY_DECISION_CACHE_DIR` (else the platform cache dir); `--json` for the record per model. |
| `argosy models pull <name>` | Fetch a built-in decision model once (~1.7 GB for `laya`, into the cache above), verify each file against its pinned SHA-256, lay it out for animist, compile it on `decision.tract.runtime`, and run one sample decision so a broken artifact fails here (`--no-verify` skips the compile); a complete pull is a no-op, and a pull interrupted mid-file resumes by re-fetching the incomplete file. |

Most commands print machine-readable JSON with `--json` and quiet down
with `--quiet`; exit codes: `0` success, `1` failure, `2` usage.

## Catalog

With many repositories and worktrees, the state dir is hard to reason
about. `argosy catalog` regenerates a read-only index of every project
slot — never hand-edit it:

```sh
argosy catalog            # markdown to stdout
argosy catalog --json     # machine-readable
argosy catalog --write    # materialize <state>/README.md
```

For each project it reports the canonical root, slug and path hash, the
local (writable) bundle and its read-only imports, the active global
argosies, per-namespace content counts, semantic-index status, and
duplicate concept ids across active bundles. A slot whose recorded
project directory has disappeared is flagged stale. `--redact-home`
(or `catalog.redact_home` in `argosy.bml`) rewrites home-directory
prefixes as `~`. Coding agents can read the same document through MCP at
`argosy://catalog`. The catalog file lives outside every bundle, so
packaging never includes it.

## Embedding backends

The hybrid index embeds through [animist](https://github.com/craft-build/animist).
By default that is the local in-process backend: `index.model` picks a
registry preset (`all-minilm-l6-v2`, the default, or `bge-small-en-v1.5`),
whose ONNX weights download once (~90 MB) into `$ARGOSY_EMBED_CACHE_DIR`
or the platform cache dir and then run offline. (The decision model has the
same arrangement under `$ARGOSY_DECISION_CACHE_DIR`; see
[Toolsets](#toolsets).) `index.embedding.tract`
is animist's `TractConfig` verbatim — `runtime = "auto" | "cpu" | "metal" |
"cuda"`, plus custom `models` entries pointing at your own ONNX export and
tokenizer:

```bml
index {
    # A key of tract.models below; unset it when a remote server is configured.
    model = "mine"
    embedding {
        tract {
            runtime = "auto"
            models_dir = "~/models"
            models {
                "mine" { onnx = "mine.onnx"  tokenizer = "tokenizer.json"
                          pooling = "cls"  max_sequence_length = 256u32 }
            }
        }
        # Optional prefixes for custom and remote models (registry presets carry their own):
        # query_prefix = "search_query: "
        # document_prefix = "search_document: "
    }
}
```

`index.embedding.remote` swaps the local backend for a remote server — an
OpenAI-compatible `/embeddings` host (`ollama`, `llama_cpp` (also any
generic `/v1` host with optional bearer auth), `omlx`, or `synthetic`) or
AWS Bedrock (`bedrock`: Titan by default, Cohere through
`client.embedding_protocol`; credentials come from the AWS default chain at
load time, so set `client.region` unless the environment already provides
one) — with the model id and its output width pinned in argosy
(`dimensions`) and everything else reused from animist's provider config
under `client`. Remote vectors are L2-normalized before they reach the
index, and `index.model` must be unset when a remote server is configured:

```bml
index {
    embedding {
        remote {
            ollama { model = "nomic-embed-text"  dimensions = 768
                      client { base_url = "http://127.0.0.1:11434/v1" } }
        }
        query_prefix = "search_query: "
    }
}
```

Every backend records a model identity in the index (`animist/<repo>@animist-0.10`
for presets, `animist-tract/<entry>@<hash>` for custom entries,
`animist/<provider>/<model>:<dimensions>` for remote, ending in
`:cohere-<input_type>` for Bedrock Cohere, whose input type selects the vector
space). Where more than the name tells the vectors apart — a preset's pinned
weights revision, a remote model's endpoint (hashed; credentials are never part
of it), or a `document_prefix` — the id ends in `+<hash>` of those, so each of
them is an ordinary identity mismatch too: `index status` reports it and the
next `index build` performs one full rebuild. Switching backend or model works
the same way. A custom entry's `<hash>` follows its configured paths, not the
files' contents: replacing a model file in place keeps the old vectors, so
delete the index db and run `index build` again. Integer fields argosy owns
(`dimensions`) take plain literals; fields typed by animist inside custom
`tract.models` entries need BarkML's suffix (`256u32`).

## Retrieval eval

Argosy ships its own labeled search-quality benchmark
([`evals/`](evals/)): a checked-in corpus book plus a JSON dataset of
queries mapped to expected `argosy://` URIs, scored with recall@k and
MRR. CI runs it in two modes — the full hybrid path (embedding model
cached by its pinned revision) and a network-free lexical leg — and fails
below the dataset's floors, so every retrieval change lands with a
measurable score.

```sh
# against any project whose index is built, with any dataset:
argosy index eval evals/retrieval.json            # human report
argosy index eval evals/retrieval.json --json     # machine-readable
argosy index eval evals/retrieval.json --report-only    # always exits 0
```

Labels must name concepts that exist in the built index, may expect
several URIs per query, and may carry `absent` challenge URIs that must
not surface — see [`evals/README.md`](evals/README.md) for the format,
the corpus provenance, and the label-pruning policy.

## Library

Everything above is a thin wrapper over the `argosy` crate
(`Argosy`, `LocalArgosy`, `ProjectContext`, `Index`); custom embedding
and vector-store backends implement the `EmbeddingProvider` /
`VectorStore` traits. See `docs/specification.md` for the format and
requirement IDs.
