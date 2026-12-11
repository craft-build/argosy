# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- *(mcp)* `read` fetches one search hit's passage by its `handle` (`passage`, with `neighbours` on each side) or everything under a heading path (`section`); `get_outline` lists a document's headings with their line ranges and sizes and no body; `edit_memory` replaces one exact piece of text in a memory document — the text must occur exactly once in the body — under the project lock, so two agents editing different parts of one note both succeed, and an edit whose text another edit rewrote fails instead of landing in the wrong place
- *(index)* passages carry a byte range into their source file and the chunker has a version string, groundwork for the store's index segments; chunking and embedded text are unchanged
- *(store)* index segments carry word postings (with positions) and the filter fields; vector and BM25 search over segments reproduce SQLite's vec0 and FTS5 rankings, with FTS5's `unicode61` tokenizer ported, checked by a differential test against SQLite. No behaviour change yet
- *(store)* the project engine: opens a project's bundles from the store, refreshes when a manifest moves, builds a lexical-only segment before any embedding so content stays searchable when the model is down, reuses vectors from a bundle's previous version and from other bundles, and searches with both legs. Not wired into the CLI or MCP yet, so no behaviour change
- *(local)* `StoredArgosy`: the local argosy's write surface through the store, where an edit's expectation is checked under the project lock
- *(store)* `Store::history` and `Store::read_version`: the local bundle's kept versions and what each changed, and a file as an older version held it
- *(store)* pull, update, remove and sync into the store (`argosy::store::imports`): git still fetches, and an accepted clone becomes a pack and a manifest entry; a commit finds the scope as it left it; `argosy.lock` is written back from the manifest, which is authoritative; a damaged import is excluded and reported while the rest of the project still opens; vectors are built at the end of a pull or an update, and a model that is down is a warning. Not wired into the CLI yet, so no behaviour change

- *(store)* `argosy export`, `argosy import` and `argosy history`: write an installed bundle out as files (a kept older version of the local bundle with `--version`), load a bundle directory's files into the local bundle (added where absent, skipped where identical, refused where they differ unless `--overwrite`, and refused whole if the bundle as it would be left fails `validate`), and list the local bundle's kept versions
- *(store)* the migration: the first command that opens a project copies its old `default` directory into the store file by file, reads the copy back and compares every file with the original, stores its checkouts with their pins, commits one manifest, and renames the directory to `default.pre-store`, never deleting it; a checkout that fails its integrity check is reported and left where it is; global checkouts are brought over the first time any command opens the global scope
- *(store)* `argosy::store::Project` opens a project root against the user's store, records its root for the catalog and runs the migration; `Store::at`, `Store::open_default`, `Store::export`, `Store::has_index`, `Store::segments`, `StoredArgosy::init`, `StoredArgosy::import`, `Argosy::validate_opened`, `import_styleguide_yaml_stored`

### Changed

- *(mcp)* search hits carry a `handle` (`uri#<passage>@<digest prefix>`) that `read` takes as `passage`; a handle whose document changed since the search fails the read with a clear error instead of returning a different passage. For the same reason `read`'s `path` is optional in the schema: a handle names its concept, and a call with neither is an argument error. `read`'s `passage`, `section` and `start_line`/`end_line` are mutually exclusive: passing more than one is an argument error
- *(store)* [**breaking**] the CLI and `argosy mcp` open the store and nothing else: `init` with no path creates the project's local bundle in the store and its `--json` no longer reports a `path`; `validate`, `package` and `convert styleguide` default to the project's local bundle; `pull`, `update`, `remove` and `sync` store packs and manifest entries instead of git checkouts, so `pull` reports the pack and not a directory; `index build`/`status`/`query`/`eval` run on the project engine and report no database path, and `build` exits 1 when a bundle could not be indexed; `catalog` is built from the store's manifests, names each bundle's pack, reports index state per bundle against the configured model, and lists slots from before the store that have not been opened yet as not migrated
- *(store)* [**breaking**] `argosy.lock` lives beside the manifest it is written from: `<state>/store/projects/<slug>/argosy.lock`, or `<state>/store/global/argosy.lock`. The manifest is authoritative; editing the lockfile changes nothing
- *(store)* `package --include-index` and `package.include_index` have no effect, since the index is kept outside the bundle; setting either draws a warning. `paths.index_db_name` has no effect either. Both are accepted so an existing configuration still loads, and removed in a coming release
- *(mcp)* [**breaking**] a search hit's `passage` is the file's own text for the hit's line range, as `read` returns it, instead of the embedded text with its `Concept:`/`Description:` prefix; the hit still carries `description`, `heading_path` and the line range
- *(mcp)* a session indexes the project when it opens, so content committed by a process that died before its build is found by the next session; what the first open brought over from the old layout is logged on stderr
- *(mcp)* [**breaking**] for Rust callers: `ProjectSession<P>`, `McpState<P>`, `ArgosyMcpServer<P>` and `SessionFactory<P>` lose their store type parameter, and `ProjectSession::new` takes a `ProjectEngine` (`ProjectSession::on_store` is gone); `store::imports::PreparedUpdate::UpToDate` is a struct variant with `plan` and `lockfile_rewritten`; `store::History::version` carries `since` and `saved`; `catalog::Catalog` gains `unmigrated`, `BundleInfo::root` becomes `pack` with an `index` state, and `IndexStatus` counts bundles by segment instead of reporting a database
- *(mcp)* [**breaking**] `read` and `read_memory` return the stored file's `digest`, and `write_*`/`delete_*` take an optional `expected_digest`. An edit to a document that changed since the session read it now fails with a conflict naming the current digest instead of overwriting it; an agent gets that protection without changing how it calls the tools. A path the session never read is overwritten as before, and the old version stays in history
- *(mcp)* [**breaking**] for Rust callers: `ProjectSession`'s `context` and `index` fields become `review_rules()`, and the delete tools take `DeleteParams`

### Fixed

- *(index)* the recorded model identity now covers the pinned weights revision, the remote endpoint (hashed, credentials excluded), a Bedrock Cohere `input_type` and `document_prefix`, so changing any of them rebuilds the index instead of mixing old and new vectors; every index built with a preset, a remote endpoint or a `document_prefix` rebuilds once, while a Bedrock selection on the SDK's default endpoint and a custom entry without a prefix keep their identity and their vectors

## [0.9.3](https://github.com/craft-build/argosy/compare/v0.9.2...v0.9.3) - 2026-12-08

### Fixed

- *(decision)* put rule text in the question and name the fields it reads

### Other

- *(fmt)* fix formatting
- *(deps)* update dependencies

## [0.9.2](https://github.com/craft-build/argosy/compare/v0.9.1...v0.9.2) - 2026-12-07

### Added

- *(decision)* add the built-in laya preset and `argosy models pull`
- *(decision)* decide in-process on tract models (animist 0.10)

### Other

- *(deps)* animist 0.10 — recorded embedding identities move to `…@animist-0.10`, so an existing index rebuilds once
- *(index)* an unlocatable embedding cache (no `ARGOSY_EMBED_CACHE_DIR`, `XDG_CACHE_HOME`, or `HOME`) is reported as a validation error with the same instruction, no longer prefixed as an index operation failure

## [0.9.1](https://github.com/craft-build/argosy/compare/v0.9.0...v0.9.1) - 2026-12-04

### Fixed

- *(index)* run remote embedding requests concurrently, not serially

## [0.9.0](https://github.com/craft-build/argosy/compare/v0.8.3...v0.9.0) - 2026-12-04

### Added

- *(index)* [**breaking**] embed through animist with remote and custom models

### Fixed

- *(tests)* negotiate 2026-07-28 in the SEP-2549 cache hint e2e tests

### Other

- *(deps)* bump dependencies

## [0.8.3](https://github.com/craft-build/argosy/compare/v0.8.2...v0.8.3) - 2026-11-20

### Other

- *(deps)* update dependencies

## [0.8.2](https://github.com/craft-build/argosy/compare/v0.8.1...v0.8.2) - 2026-11-09

### Other

- update Cargo.lock dependencies

## [0.8.1](https://github.com/craft-build/argosy/compare/v0.8.0...v0.8.1) - 2026-11-02

### Fixed

- *(review)* allow review past strict diffs

## [0.8.0](https://github.com/craft-build/argosy/compare/v0.7.0...v0.8.0) - 2026-10-29

### Added

- *(pull)* pin imports to commits with update, remove, and sync
- *(mcp)* add toolsets, outputSchema, and resource templates
- *(review)* export findings as SARIF 2.1.0 and reviewdog rdjsonl
- *(review)* run a deterministic pattern pre-pass and ground report_finding in the snapshot
- *(index)* add a labeled retrieval eval (recall@k, MRR) gated in CI
- *(index)* fuse FTS5 BM25 with vector search via reciprocal rank fusion
- *(index)* chunk concepts by heading and return passages in search hits

### Fixed

- *(tests)* handle diverging git branch defaults in test
- *(tests)* test feature gate issues fixed
- *(mcp)* dedupe search_rules hits to one per rule
- *(pull)* include peeled tag refs when resolving a pin
- *(mcp)* always serialize fields the output schema marks required
- *(mcp)* bound project and review session caches with TTL/LRU
- *(mcp)* tag hits with provenance and delimit imported content
- *(pull)* verify the integrity sidecar on import and cap trust tiers by provenance
- *(code-tools)* confine paths to the workspace root and fail the write guard closed
- *(review)* reject option-shaped start_review revisions, keep ranges and trees

### Other

- *(docs)* fix changelog for release-plz
- *(style)* apply rust-review styleguide findings
- *(deps)* bump dependencies
- drop narrative comments and simplify doc comments

## [0.7.0](https://github.com/craft-build/argosy/compare/v0.6.0...v0.7.0) - 2026-10-10

### Other

- *(deps)* move to tree-sitter 0.27 and drop perl support

## [0.6.0](https://github.com/craft-build/argosy/compare/v0.5.0...v0.6.0) - 2026-10-01

### Added

- *(decision)* fit decision requests to a configurable input-token budget
  (`decision.max_input_tokens`, default 512): over-budget requests are trimmed
  before sending — longest fields first, each cut marked in place — so a large
  question, rule set, or diff hunk can no longer overflow the endpoint's
  context window

## [0.5.0](https://github.com/craft-build/argosy/compare/v0.4.0...v0.5.0) - 2026-09-29

### Added

- *(decision)* add generic Jev decision endpoint with ask, rule rerank, and finding scoring

### Other

- *(deps)* update dependencies
- *(mcp)* direct agents to the argosy tools and resources, not the state dir

## [0.4.0](https://github.com/craft-build/argosy/compare/v0.3.1...v0.4.0) - 2026-09-26

### Added

- *(catalog)* generate a global project catalog
- *(index)* add bge-small-en-v1.5 to the embedding model registry
- *(config)* add user-level BarkML configuration and model registry

### Fixed

- *(error)* box large barkml Config source to shrink Error
- *(index)* apply BGE query-side instruction via embed_query
- *(index)* refuse search when store width is unrecorded but vectors exist
- *(index)* fail search with a rebuild hint on model width mismatch

### Other

- *(deps)* update dependencies
- *(sqlite+tract)* enable multithreaded embedding and synchronous db

### Added

- *(catalog)* `argosy catalog` regenerates a global catalog of every project
  slot (`--json`, `--write` to `<state>/README.md`, `--redact-home`); the
  same document is served over MCP as `argosy://catalog`, which honors the
  `catalog.redact_home` config (redacting when the config cannot be read).
- *(catalog)* project slots record their canonical root in a `.project-root`
  sidecar (`argosy init` / project-scoped `argosy pull`), so slots whose
  project directory is gone are flagged stale and duplicate concept ids
  across a slot's active bundles are reported.

## [0.3.1](https://github.com/craft-build/argosy/compare/v0.3.0...v0.3.1) - 2026-09-24

### Fixed

- *(tract)* simplify with to_vec

### Other

- *(tract)* use default tract interface with auto-select runtime

## [0.3.0](https://github.com/craft-build/argosy/compare/v0.2.4...v0.3.0) - 2026-09-24

### Added

- *(index)* group tract inference by token length
- *(index)* show embedding progress during CLI builds

### Other

- *(deps)* update dependencies
- *(review)* remove browser server and status tool
- *(index)* replace candle with tract-onnx embedding backend
- *(deps)* update dependencies

### Changed

- *(index)* replace the candle embedding backend with pure-Rust `tract-onnx` running the ONNX export of `all-MiniLM-L6-v2`; `model_id()` is now `tract/...@tract-1`, which triggers one full index rebuild

## [0.2.4](https://github.com/craft-build/argosy/compare/v0.2.3...v0.2.4) - 2026-09-08

### Fixed

- *(review)* gate rmcp schema derives behind the mcp feature

### Other

- *(deps)* upgrade hf-hub to 1.0
- bump dependencies

### Fixed

- *(review)* gate rmcp schema derives behind the mcp feature so `code-tools` compiles without mcp
- *(cli)* gate index imports behind the default-index feature

## [0.2.3](https://github.com/craft-build/argosy/compare/v0.2.2...v0.2.3) - 2026-09-03

### Added

- *(review)* add structured MCP review workflow
- *(mcp)* add one-time browser code reviews

### Fixed

- *(mcp)* avoid review HTTP close race

### Other

- *(mcp)* make review HTTP test deterministic

## [0.2.2](https://github.com/craft-build/argosy/compare/v0.2.1...v0.2.2) - 2026-09-02

### Added

- *(mcp)* more thorough scan prompt: two-pass investigation, fact ownership, audit pass

### Other

- ignore .lab/ and run.log for research sessions
- *(index)* replace fastembed with pure-Rust candle backend

## [0.2.1](https://github.com/craft-build/argosy/compare/v0.2.0...v0.2.1) - 2026-08-31

### Added

- add MCP read tool, fix tool/conflict edge cases, add CI
- *(mcp)* add `scan` project-documentation prompt

### Fixed

- assorted small robustness cleanups
- *(local)* error on non-list promote sources; name the directory in skill delete
- refuse option-like clone urls; fall back to USERPROFILE for home
- *(zoom,inspect)* clearer ambiguity candidates; scoped, honest git status
- *(callgraph)* mark recursive edges and cap the rendered tree
- *(conflicts)* surface conflicted files that are not valid UTF-8
- *(repomap)* parse tsx and jsx files with the tsx grammar
- *(outline)* call a Rust function a method only inside impl or trait
- *(outline)* size-check before reading, track reads, cap single files
- *(outline)* markdown headings span their sections; html headings are h1-h6 only
- *(concept)* unique staging files and clean them up on failed renames
- *(convert)* reconcile the index after a styleguide import
- *(repomap)* saturate the token budget instead of overflowing
- *(astgrep)* roll back only rewrites that introduce new syntax errors
- *(astgrep)* skip stale or unwritable files per-file in apply
- reject .argosy path segments in concept ids
- *(conflicts)* handle diff3/zdiff3 base sections in resolve
- *(outline)* floor the 30KB truncation cut to a char boundary
- never read bundle concepts through symlinks

### Other

- update stale-read e2e to per-file skip contract; fmt
- *(mcp)* collapse the triplicated write and delete handlers
- restructure crate into per-module directories

## [0.2.0](https://github.com/craft-build/argosy/compare/v0.1.2...v0.2.0) - 2026-08-29

### Added

- [**breaking**] move argosy data out of project tree into XDG state dir

## [0.1.2](https://github.com/craft-build/argosy/compare/v0.1.1...v0.1.2) - 2026-08-29

### Added

- *(memory)* auto-fill `type: Memory` on writes instead of rejecting
- *(mcp)* multi-project server — tools select their project via cwd

### Fixed

- *(harness)* require cwd on every argosy MCP tool call in prompt
- *(mcp)* send SEP-2549 cache hints on list/read results

### Other

- *(cli)* trim help text to concise one-liners

## [0.1.1](https://github.com/craft-build/argosy/compare/v0.1.0...v0.1.1) - 2026-08-29

### Fixed

- *(index)* cache the fastembed model under XDG, not the CWD
- *(tests)* untrack fixture .argosy placeholder that dirtied release-plz

### Other

- ignore test argosy
