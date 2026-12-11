# Argosy store: implementation plan

This plan takes the store from the foundation in `src/store/` to the point where SQLite is gone. It is ten pull requests. **Users see almost no change until PR 8, the cutover.** PRs 1 to 7 add and test library code beside the current code, so `main` stays releasable throughout and no feature flag is needed. The one exception is a bug fix in PR 3 that triggers a single index rebuild.

It is based on Argosy v0.9.3 and on `Argosy store design.md`, and it replaces that document's "Build order" section.

## What finished looks like

- One store per machine holds all installed content, passages and vectors.
- A new project embeds nothing for global argosies, or for imports another project already has.
- Agents edit memory through MCP without overwriting each other, and a bad edit can be undone.
- Agents can fetch a passage, a section or an outline instead of a whole document.
- Each project's search results match today's, apart from the order of exact ties.
- `rusqlite` and `sqlite-vec` are removed.

## Decisions this plan relies on

| Decision | Consequence |
|---|---|
| The store is a directory with one lock per scope | Already in the foundation |
| Installed content lives only in the store | Needs export, import, history and a careful migration |
| Pulled bundles share storage | Already in the foundation |
| Any process may rebuild vectors | An MCP server can repair a global index itself |
| Nobody hand-edits the installed local argosy | No `argosy edit` command |
| **Edits arrive through MCP, mostly to memory** | Small, frequent, concurrent writes are the main case to design for |
| An agent may overwrite a note it has not read in that session | The write goes through, and the old version stays in history |
| History keeps the newest 3 versions, plus the last one of each day for 14 days | Set in PR 1, shown by `argosy history` in PR 8 |

**Directories do not disappear.** `argosy init <path>`, `validate` and `package` work on bundles people author in a git repository. That stays. Only the *installed* copy moves into the store.

## Sequence

| PR | Delivers | Needs | Size |
|---|---|---|---|
| 1 | Foundation merged and amended | – | M |
| 2 | Bundles readable from a directory or a pack | 1 | L |
| 3 | Byte-exact passages and correct model identity | – | M |
| 4 | Vector and BM25 search over segments | 1, 3 | L |
| 5 | Project engine: open, refresh, index, search | 2, 4 | M |
| 6 | Local edits: conflicts, history | 2, 5 | M |
| 7 | Pull, update, remove and sync into the store | 2 | M |
| **8** | **Cutover: CLI, MCP, migration, export and import** | 5, 6, 7 | L |
| 9 | Partial fetch and targeted edit tools | 8 | M |
| 10 | SQLite removed | 8, plus one release | S |

PRs 2 and 3 can run in parallel, as can 6 and 7.

## PR 1: merge and amend the foundation

First get the foundation passing in CI on Linux, macOS and Windows. **That gate comes before everything else**, because the lock and rename behaviour on Windows is unproven.

Planning against the real call sites showed six things the foundation should change. They are cheap now, because no released version has written the format.

| Change | Why |
|---|---|
| `commit_local` takes a closure that sees the current pack | An edit such as "replace this sentence" must be computed under the lock, against the latest version |
| Keep previous versions by age as well as count: the newest 3, plus the last one of each day for 14 days | With agents editing memory often, "the last three" may cover only a few minutes |
| The manifest stores the whole pin: URL, ref, commit, integrity | Today the pin is in `argosy.lock`. Two files cannot be updated atomically |
| Vector width is recorded in the segment, not part of `IndexSpec`; lexical-only becomes an explicit mode | Custom ONNX models report width 0 until they load, which the foundation read as "no vectors" |
| Embedding runs in batches, with progress and saved partial results | `ensure_index` embeds everything in one call. Today an interrupted build resumes, and that must not regress |
| Cleanup also removes index segments for unused models and chunkers, after 30 days | Otherwise each model change leaves a full set of vectors behind |

**Done when:** the store tests pass on all three platforms, including a 30-second kill run; an interrupted index build resumes without re-embedding finished batches.

## PR 2: read bundles from a directory or a pack

Today `Argosy` is a root path, and callers join paths onto it. Give it a private source with two forms, directory and pack, and a small set of operations: list files, read a file, check whether a path exists.

| File | Work |
|---|---|
| `bundle/argosy.rs`, `bundle/walk.rs` | Open, list namespaces, list concepts and validate through the source |
| `concept.rs` | Parse from bytes; `from_file` becomes a wrapper |
| `context/mod.rs` | `resolve` reads through the source; its symlink checks stay for directories |
| `skill.rs`, `styleguide.rs` | List and validate through the source |
| `package/payload.rs`, `package/archive.rs` | Build the payload from either form |
| `mcp/session.rs` | `_index` resources stop joining onto `root()` |

- `Argosy::root()` becomes optional. Let the compiler find every caller.
- Add a `directory → pack` function that reuses packaging's symlink rules: links inside the bundle are stored as their target's content, and links that escape are refused. Unlike packaging, it must keep `memory/`.
- A pack stores files, not empty directories. Check that a fresh local argosy with no concepts still opens and lists correctly.

**Done when:** every fixture bundle gives the same concepts, skills, rules and validation findings from both forms, checked by running the existing tests over each.

## PR 3: passages and model identity

**Passages.** Extend `Chunk` in `index/chunk.rs` with a byte range into the source file. Do not change where it splits or what text it embeds, or every vector changes. Give the chunker a version string that includes `chunk_max_tokens`.

**Model identity.** Vectors will now be shared between projects, so the identity must cover everything that affects a document vector:

| Backend | Missing today |
|---|---|
| Registry models | The pinned weights revision |
| Remote models | Endpoint, document prefix |
| Custom models | Document prefix |

Hash the endpoint instead of storing it, and leave credentials out of the hash. Query-only settings, such as the query prefix, stay out of the identity.

This also fixes a bug users have now: changing `document_prefix` does not rebuild the index, so old and new vectors mix. Each user will have one full rebuild when it ships, so mention it in the changelog.

**Done when:** for every passage in the eval corpus and fixtures, slicing the source by byte range gives the same text as slicing by line range, with CRLF and non-ASCII cases included; each identity input has a test showing that changing it changes the identity.

## PR 4: search

Add word postings and filter fields (namespace, type, description, tags, language, category, trust) to the index segment. Then implement both search legs in `store/search.rs`.

- **Vector leg:** exact scan with a dot product. Argosy normalizes vectors already, so this gives the same order as today's L2 distance.
- **BM25 leg:** copy FTS5's behaviour: its formula, its default parameters, the same two indexed columns (passage and concept id), the same 32-term query cap, and the default `unicode61` tokenizer, including case folding and accent removal.
- **Totals are summed over visible segments only.** Today's per-project database covers exactly the same set, so **scores should match SQLite's, not just resemble them**.
- **Filters** apply before taking the top results. This removes the 4,096-passage failure on filtered search.
- Break ties by bundle, path and passage number, so results are repeatable.
- Keep `rrf_fuse` unchanged.

**Done when:**
- A differential test builds the same corpus in SQLite and in the store, runs every query in `evals/retrieval.json` plus generated ones with each filter, and gets the same hits in both legs, ignoring tie order.
- The existing retrieval eval passes its floors in hybrid and lexical modes.
- Fresh-process open plus one search is no slower than SQLite at 1,000 and 5,000 passages. If it is, memory-map the vectors in this PR.

## PR 5: project engine

Replace `Index<P, S>` and the `VectorStore` trait. The trait assumes one model and one `clear()` for a whole database, which no longer fits.

The new type holds a project's snapshot and loaded segments, and offers `open`, `refresh`, `ensure_indexed`, `search` and `status`.

- **Refresh before every call.** Compare the manifests and reload only what changed. Today an MCP session keeps its list of imports until it expires after 30 minutes, so a `pull` in another terminal goes unseen. This fixes that.
- **Reuse vectors** from the bundle's previous segment and the project's other segments.
- **If embedding fails**, content stays readable and BM25 still works. Keep today's `index_error` reporting. Segments never change, so this means building a lexical-only segment first and a full one beside it later.
- **Never mix models in one query** (`IDX-13`). A bundle without vectors for the current model takes part in BM25 only.

**Done when:** the reconcile and search tests are ported; a counting embedder shows **zero calls** for a second project, for a shared import and for reopening; two processes opening a new project together embed each passage once.

## PR 6: local edits

This is the path your answer makes most important. `LocalArgosy` keeps its validation rules and writes through `commit_local` instead of the filesystem.

### How an MCP memory edit behaves

1. `read` and `read_memory` return the document's digest.
2. `write_*` and `delete_*` accept an optional `expected_digest`. If the document has changed since, the call fails with the current digest and a message to re-read it.
3. If the agent does not send one, the server uses the digest it last returned for that document in this session. **Agents get protection without changing how they call the tools.**
4. If the session never read the document, the write goes through as it does today. The old version stays in history.
5. Content is committed first, then indexed. A failed embedding never loses the edit.
6. `promote` requires that the target does not exist, as today.

Indexing happens outside the project lock. If a newer edit lands while one is being embedded, index the newest version and skip the superseded one.

### History

Add `history` and `read_version` to the library, backed by the versions kept in PR 1. The CLI commands come in PR 8.

**Done when:**
- Two sessions that read the same note and both write it: one succeeds, the other gets a conflict, and nothing is lost.
- Sessions writing different notes at the same time both succeed.
- A write is searchable when the call returns, and visible to another process on its next call.
- The `mcp/tests/writes.rs` and `promote.rs` tests pass against the store.
- 1,000 edits to a 1,000-passage local argosy leave the store's size bounded by the retention rule. Record the median time per edit, not counting embedding.

## PR 7: pull, update, remove and sync

Git still does the fetching. What changes is where an accepted clone ends up.

| Command | New behaviour |
|---|---|
| `pull` | Clone to a temporary directory, verify the sidecar, store as a pack, commit the pin, delete the clone |
| `update` | Clone the candidate, compare digests with the stored pack, show the review, commit on confirmation |
| `remove` | Drop the manifest entry, then clean up unused storage |
| `sync` | Compare manifest pins with stored packs and fetch what is missing |

- **Change counts** come from comparing digests, replacing `file_hashes` on two trees.
- **The review diff** uses `git diff --no-index`, which needs real files. Export the stored `skill/` and `styleguide/` files to a temporary directory for it.
- **Do not trust the sidecar alone.** Verify it against the clone first, as today, then compare. A bundle without a sidecar uses digests Argosy computes.
- **Integrity stamps go away.** The pack id does that job: altered content fails its digest check when read. Keep the rule that one damaged import is excluded and reported, while the rest of the project still opens. `Store::snapshot` currently fails as a whole in that case.
- **`argosy.lock`** stays as the portable file for `sync --from`. Argosy writes it out from the manifest after each change, and the manifest is authoritative.
- **Vectors:** build them at the end of `pull` and `update`, so the first agent session does not wait. If the model is unavailable, warn and succeed; a later session builds them.

**Done when:** the `pull.rs` and `tests/cli/imports.rs` scenarios pass, including force-pushed commits, tampering and interrupted updates; killing the process at any step leaves either the old version or the new one.

## PR 8: cutover

This is the one release where behaviour changes. It is mostly wiring, plus migration.

### Commands

| Command | Change |
|---|---|
| `init` (no path) | Creates the local argosy in the store. `--json` can no longer report a bundle directory |
| `argosy export <name> <dir>` | **New.** Writes any installed bundle out as files; `--version` picks an older local one |
| `argosy import <dir>` | **New.** Loads files into the local argosy, refusing to overwrite unless told to |
| `argosy history` | **New.** Lists kept versions of the local argosy |
| `index build`, `status`, `query`, `eval` | Use the project engine |
| `package`, `validate`, `convert` | Default to the project's local argosy; still accept a directory |
| `catalog` | Reads manifests instead of scanning directories and opening SQLite |
| `mcp` | Uses the project engine |

`package --include-index` copies `.argosy/index.db` from inside the bundle, but Argosy now writes its index elsewhere, so the option appears to ship nothing. Confirm that, then drop it or have it ship an index segment.

Tests and the CI eval job copy files straight into the bundle directory. Change them to use `argosy import`.

### Migration

Migration is the riskiest part, because local memory has no other copy.

1. On first open of a project, take its lock and look for an old `default/` directory with no local pack in the store.
2. Read every file, write the pack, read it back, and **compare each file with the original on disk**.
3. Import pulled checkouts the same way, taking pins from `argosy.lock`. A checkout that fails its integrity check is reported and left where it is.
4. Commit the manifest.
5. Rename the old directory to `default.pre-store`. **Never delete it in this release.**

Global bundles migrate once, under the shared lock. Their old checkouts stay where they are, so an older Argosy that is still running keeps its rules.

- **An older Argosy may still be running.** After the rename it cannot read the bundle, but a write could recreate `default/`. If that directory reappears, import files the store does not have, and report any that differ instead of choosing one.
- **Any failure stops before step 4**, leaving the old layout untouched and in use by the older version.
- **Going back:** downgrading means exporting the local argosy and restoring it to the old location. Document it.
- **Vectors are re-embedded once per machine.** Reusing vectors from old `index.db` files is possible, but the model identity changes in PR 3, so I would not build it.

### Documentation

- **README:** state layout, commands, backup.
- **`reference-implementation.md`:** the vector store choice.
- **Specification:** say that an argosy is a directory when authored and distributed, and that a harness may store an installed one differently if it can reproduce the files exactly.

**Done when:**
- Migration tests cover an empty project, memory only, imports, a damaged checkout, a kill at every step, and two processes migrating at once.
- Exporting a migrated argosy gives a byte-identical copy of the original files.
- All CLI and MCP end-to-end tests pass.
- You have run it on your own machine's state, from a backup, before release.

## PR 9: partial fetch and targeted edits

| Tool | Does |
|---|---|
| `read` with `passage` | Returns one passage by the handle a search hit carries, optionally with neighbours |
| `read` with `section` | Returns everything under a heading path |
| `get_outline` | Returns headings with line ranges and sizes, no body. Not `outline`: the code tools already ship one |
| `edit_memory` | Replaces one exact piece of text in a memory document |

- Search hits gain a handle containing the start of the document's digest. If the document has changed, the server says so instead of returning a different passage.
- Parse sections and outlines from the stored file on request. They need no new storage.
- **`edit_memory` is worth having for memory.** Agents stop resending whole documents, and because the edit is applied under the lock, two agents changing different parts of one note both succeed. It fails if the text is missing or appears more than once.
- Imported content keeps its `<untrusted-content>` wrapping in every new form.

**Done when:** joining an outline's sections reproduces the document body exactly; an outdated handle gives a clear error; concurrent edits to different parts of one note both survive.

## PR 10: remove SQLite

One release after the cutover, remove `index/sqlite/`, both dependencies, the old checkout and stamp code, and `paths.index_db_name` (accept and ignore it, with a warning). Move the differential test's expected results into a fixture first, so search stays pinned without SQLite.

Offer an `argosy cleanup` command for `*.pre-store` directories and old `index.db` files. It should list what it will delete and ask first.

## Risks

| Risk | Answer |
|---|---|
| Migration loses memory | Byte comparison before commit, originals kept, kill tests at each step |
| Windows file semantics | Gate on PR 1; nothing else starts until it passes |
| BM25 differs from FTS5 on unusual text | Differential test with accents, CJK, code and emoji |
| Frequent edits on a large local argosy get slow | Measured in PR 6. If an edit exceeds about 200 ms without embedding, split the local index into several segments; the format allows this without touching content |
| Lost disk | Not solved by the store. `argosy export` makes backups possible; document it at cutover |
| PR 8 is too big to review | Keep library work in 5 to 7, so 8 is wiring and migration only |
