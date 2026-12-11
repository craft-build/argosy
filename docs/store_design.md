# Argosy store: design

**Argosy will have one store per machine, holding all bundle content, passages and vectors.** It is a directory of immutable files swapped in atomically, so it needs no page allocator, write-ahead log or in-place updates.

This version records your four decisions and describes the first piece of real code, which is in `src/store/`.

## Decisions

| Question | Decision | What follows |
|---|---|---|
| Directory or single file | Directory | One lock file per scope, using only the standard library |
| Where content lives | **All of it in the store**; markdown stays the format that is authored, pulled and shared | The store holds the only local copy, so content and vectors get separate files |
| Project-level imports | Share storage | Every pulled bundle is stored once, whoever imports it |
| Rebuilding global vectors | Any Argosy process may | Safe, because that process writes only derived files |

## What changes from your proposal

| Your idea | Change | Why |
|---|---|---|
| One shared db file, flock on the project's segment | **One store directory, one lock file per scope** | `flock` locks a whole file, not a range |
| One flat row per passage | **A document record plus passage records** | Passages alone cannot rebuild a document |
| Store passage content | **Store the full source file once; passages are byte ranges into it** | Any range can be fetched, with no duplicated text |
| One file holds everything | **Content packs and index segments are separate files** | Rebuilding vectors can never damage the only copy of the content |
| One digest from the integrity sidecar | **Keep it, and add a hash of the embedded text** | The file digest cannot tell you whether a vector is reusable |
| Global scope and project scopes | **Keep both, and share storage for every pulled bundle** | Otherwise project-level imports are still embedded once per project |

## Requirement R.2: your assumption holds

I checked who writes what. MCP tools write only to the project's local argosy. Global argosies change only through the CLI commands `pull`, `update`, `remove` and `sync`. So one lock for shared content and one per project is sound.

### Why not a single file

- **Range locks are awkward.** They need `fcntl` on Unix and `LockFileEx` on Windows. Classic `fcntl` locks belong to the process, and closing any handle to the file drops them all. One Argosy MCP server can hold eight project sessions, so it would hit this. There are workarounds, but the per-platform code is ours to maintain.
- **Two projects growing at once must share a space allocator.** That allocator needs its own lock and crash recovery, which brings back the machine-wide lock you want to avoid.
- **Deleting or compacting one project** means moving other projects' data or leaving holes.

With a directory, Rust's standard `File::lock` is enough on every platform. Users still see one store.

### Layout

```text
<state>/store/
  shared/                     every pulled bundle, stored once
    LOCK
    packs/<pack>.pack         content
    index/<pack>.<spec>.idx   passages and vectors
  global/MANIFEST             bundles every project sees
  projects/<slug>/
    LOCK
    MANIFEST                  this project's imports and local bundle
    packs/  index/            the writable local argosy
```

- A **pack** is one version of a bundle: every file, byte for byte, including skill scripts and images. Its name is a hash of its file list.
- An **index segment** holds one pack's passages and vectors for one embedding model and chunker. Its name comes from the pack and those settings.
- A **manifest** lists which packs a scope uses. It is the only file that changes.

A project sees the global manifest plus its own. **Search opens only those packs, so scoping is structural.** There is no filter to forget, and another project's memory cannot leak into results.

### Who locks what

| Action | Lock | Blocks |
|---|---|---|
| Search or read | None | Nothing |
| MCP write | That project's | Other writers in the same project |
| `pull`, `update`, `remove`, `sync` | Shared, plus the project's for a project import | Other pulls |
| Clean up unused packs | Shared, then each project's in turn | Other pulls; each project's writers, briefly |

Always take the shared lock before a project lock, so two processes cannot deadlock.

Building vectors takes a separate build lock, so two processes never embed the same bundle twice. Searches, content writes and pulls do not wait for it.

### How a local write works

1. Take the project lock and read the current pack.
2. Check each edit against what the caller expects. If another session changed the document first, refuse with a conflict instead of overwriting it.
3. Write a complete new pack, flush it to disk, then read it back and check every file.
4. Write the new manifest to a temporary file, flush it, and rename it over the old one. **The rename is the commit.**
5. Keep the newest three versions and the last version of each day for 14 days, delete older ones, and release the lock.
6. Build the new index segment, reusing every unchanged vector.

A crash before step 4 leaves the old version intact. A crash after it leaves the new content saved, with its vectors built at the next open.

### How pull and update work

1. Clone to a scratch directory under the store, as to a temporary one, and verify it against the integrity sidecar, as today.
2. Read the clone into memory and delete it.
3. Under the shared lock (and the project's, for a project import), write the pack and make it durable, commit the manifest entry by an atomic rename, and write `argosy.lock` back from the manifest.
4. Build the vectors, so the first agent session does not wait. A model that is down is a warning.

A commit compares the manifest entry with the one the command prepared against, under the lock. Two pulls of one name cannot overwrite each other's pin, and an update prepared against one version refuses to replace another.

For an update, the change counts come from the two file lists, digest against digest, and read no stored content. The review diff needs real files, so the stored `skill/` and `styleguide/` are written out beside the clone for `git diff --no-index`. Bundles with no sidecar work the same way, because Argosy hashes the files itself.

`remove` drops the manifest entry, then cleans up the storage no manifest lists. `sync` compares manifest pins with stored packs and fetches what is missing; a pack that is there but does not match its own file list is reported and never replaced, which is the tampering it exists to catch. A carried `argosy.lock` adds imports the scope does not list, and a carried pin that disagrees with the manifest is reported as drift, to move only through an update's review. A missing pack is fetched again before drift is judged, so that review has the stored version to diff against.

## Data shape

Your row is split by what each field depends on.

### In the pack: one record per file

| Field | Notes |
|---|---|
| path | Gives the namespace and concept id used in `argosy://` URIs |
| digest | SHA-256 of the raw file, the same value the integrity sidecar lists |
| content | The exact file, frontmatter included |
| executable | So skill scripts survive an export |

`argosy-id` is not a column. It belongs to the whole pack, and the manifest records the name and source commit.

### In the index segment: one record per passage

| Field | Notes |
|---|---|
| path, ordinal | Together these are your `passage-id` |
| byte start, byte end | Your `passage-location`, as a range into the file. Passage content is read through it |
| line start, line end | Kept for `read` and for display |
| heading path | For example `Setup › Database` |
| embed hash | SHA-256 of the exact text that was embedded |
| vector | Stored in one contiguous block for fast scanning |

Word counts for BM25 and the filter fields (type, tags, language, category, trust) are added here in the search step.

### Three hashes, three jobs

| Hash | Answers |
|---|---|
| File digest | Did this document change since it was pulled or written? |
| Embed hash + model fingerprint | Can I reuse this vector? |
| Pack id | Is this exact bundle version already stored? |

- Compute the file digest ourselves, because **a pulled bundle may ship no sidecar**.
- The embedded text includes the title, description and section, so a change to a description alters every vector in that document. Only the embed hash captures that.
- The model fingerprint must include the weights revision, endpoint and `document_prefix`. Today's model id leaves some of these out. It must not include dimensions: a custom model reports 0 until it has loaded. Each index segment records the width of its vectors instead.

### When a new project is created

It reads the global manifest and finds packs and vectors already there. **Nothing global is copied or embedded.** If it imports a bundle that another project already has at the same content, the pack id matches and nothing is embedded for that either. Both cases are tests in `src/store/tests.rs`.

## Requirement R.3: content in the store

**Passage text as stored today cannot serve content.** It has a `Concept:`/`Section:` prefix added, trailing space trimmed and invisible characters removed, and blank lines between blocks belong to no passage. Keeping the source once and pointing into it avoids all of that.

This makes better partial fetches possible:

| Fetch | Returns |
|---|---|
| Passage | One passage by handle, exactly as written |
| Expand | A passage plus its neighbours |
| Section | Everything under a heading path |
| Outline | Headings with line ranges and sizes, no body |
| Range | Any line range, as `read` does today |

A handle should carry a short piece of the file digest, such as `argosy://acme/document/setup#3@9f1c0b7a`. If the document has changed, Argosy can say so instead of returning the wrong passage.

Search also gets cheaper. Today every hit re-reads and parses its source file just to work out its trust tier; those fields would be in the store.

### What it means that the store is the only copy

For pulled bundles the risk is small, since they can be pulled again. **The local argosy has no upstream**, so a project's memory exists only in the store. The design treats it accordingly:

- Content is never rebuilt, guessed at or overwritten because something looks wrong. Damage is reported.
- A store written by a newer Argosy is refused, not replaced.
- Every read of a file is checked against its digest.
- The newest three local versions stay on disk, and the last version of each day for 14 days.
- `export` writes any bundle back out as ordinary files, for backup, git, hand editing or running a skill's scripts.

History protects against a bad edit, not a lost disk. I suggest shipping `argosy export` and `argosy import` commands in the same release that stops keeping loose files.

**Hand editing changes.** Someone who opens the local markdown files in an editor today will need export and import, or an `argosy edit` command.

**The specification needs a wording change.** It calls an argosy a directory of markdown. That stays true for what is shared and pulled, but not for how an installed one is stored. Its rule that an index must be rebuildable from bundle content (`IDX-1`) still holds.

## Search

- **Vectors:** exact scan over the visible segments. No approximate index is needed at this size.
- **BM25:** each segment stores its own word counts, and the query adds up totals across visible segments only. Rankings then depend only on what the project can see, which a single shared full-text table cannot offer. Index the title, description, section and concept id along with the passage, as FTS5 does today, so exact rule ids still match.
- **Fusion and filters:** keep today's rank fusion. Apply filters before taking the top results, which also removes the current 4,096-passage limit on filtered search.

## Early prototype results

These come from the first throwaway prototype, not from `src/store/`. They show the approach is fast enough.

Measured on a 2-vCPU Linux VM on ext4, with synthetic 384-dimension vectors and 150-word passages. File cache was warm. This is not Argosy's binary.

| Global passages | Project passages | Open and load everything | Vector search | BM25 | Write one document |
|---|---|---|---|---|---|
| 700 | 200 | 4 ms | 0.03 ms | 0.05 ms | 8 ms |
| 5,000 | 1,000 | 27 ms | 0.4 ms | 0.3 ms | 33 ms |
| 20,000 | 5,000 | 97 ms | 1.5 ms | 1.2 ms | 187 ms |
| 100,000 | 5,000 | 590 ms | 20 ms | 5.6 ms | 187 ms |

- **Writes** exclude embedding. They depend on project size, not global size.
- **Opening** is the weak point at large sizes, because the prototype reads and decodes everything into memory. Memory-mapping the vectors should fix most of that.
- **Lock independence:** a project commit took 2 ms while another handle held the global lock, and global reads still worked.
- **Crash test:** for 20 seconds, four project writers (three on one project) and one global writer ran while three readers searched. I killed a random writer 219 times. **All 1,084 acknowledged commits survived, and no reader saw a torn or older version.** Two repeat runs gave the same result, with 221 kills each and no losses.

The prototype used synthetic data only, so ranking quality on real bundles is still unmeasured.

## What is built

`src/store/` holds the format, scopes, locks, atomic writes, cleanup, both search legs, the project engine, pull, update, remove and sync on the store, the migration from the files earlier versions kept, and `import`: about 7,000 lines, plus 7,800 lines of tests under `src/store/tests/`. It needs no new dependency. **The CLI and `argosy mcp` open the store and nothing else**: `argosy::store::Project` opens a project root against the user's store, bringing over what an earlier argosy installed there on first use, and every command works from what it returns.

| Included | Not included yet |
|---|---|
| Packs, index segments, manifests | Partial-fetch tools (the next PR) |
| Scopes, locks, shared storage, cleanup | |
| Local edits with conflict detection and history: `StoredArgosy`, `history`, `read_version` | |
| Vector reuse, batched embedding with a resumable journal, `export`, `import`, sidecar comparison | |
| BM25 and vector search over segments, with SQLite's rankings | |
| The project engine: open, refresh, build, search, status and eval over a project's bundles | |
| Pull, update, remove and sync into the store (`store::imports`), with `argosy.lock` written back from the manifest | |
| The migration: a project's old `default` directory and checkouts, and the old global checkouts, copied, verified against the originals, listed in one commit and renamed aside | |
| The CLI and the MCP server on the engine: `index *`, `mcp`, `catalog` from manifests, `init` into the store | |
| SQLite removed: its results are a fixture under `tests/fixtures/search/`, and `argosy cleanup` deletes what it and the old layout left | |

**Tested in CI on Linux, macOS and Windows:**
- The store tests run on all three, including a run that kills writer and indexer processes at random while readers check every pack and index.
- Flipping any single bit of a pack or index file is detected, and so is a torn or altered journal record.
- Both legs give what SQLite gave on three corpora (the eval corpus, a project with rule imports, and one with accents, CJK, emoji, identifiers and scripts whose marks split a term into a phrase), over every query, every filter and five values of `k`: each leg's whole ranking as a digest, its top ten with scores, and its size under every filter, recorded from SQLite before it was removed (`tests/fixtures/search/`). The tokenizer's vocabulary is recorded the same way, for every BMP code point.
- The engine's reconcile and search scenarios run on all three, including two processes that open a new project together and embed each passage once. Against the recordings, every search is the fusion of exactly its two legs, a small `k` is a prefix of the whole ranking, and a filter leaves hits out without reordering or rescoring the rest. A filtered search over 5,000 passages ranks every match, where SQLite's vector leg capped `k` at 4,096.
- An edit through `StoredArgosy` is visible to a second process's already-open engine on its next search, and 60 edits of one note leave the store within the retention rule: the current pack, the kept previous ones, at most two segments per pack, and no journal of a finished build.
- The migration, against the layout an earlier argosy leaves: an empty project, a local bundle of memory only, checkouts with and without pins, a damaged checkout, a `default` an older argosy writes into again, and globals. A child process is stopped after the local pack is written, before the manifest commit, before the rename and before the lockfile: each time the old layout is intact or the store is complete, never a mix, and the next open finishes the move. Up to four processes migrate one project at once, and exporting the result gives a byte-identical copy of the original files.
- The `pull.rs` and `tests/cli/imports.rs` scenarios run against the store: a verified sidecar, a refused tampered one, a pin that wins over the remote's head, a force-pushed pin, the update's counts and review diff, a pin that moved under a prepared update, carried pins, drift, a pack that went missing and one that was tampered with. An update is stopped at each step in turn (after the clone, after the clone is read, after the pack is written, after the manifest is committed, after the lockfile) and the store holds the old version or the new one every time; updaters and a sync are also killed at random while a reader checks the same.

**Not tested:**
- **Power loss.** The code flushes in the right order, but tests only kill processes.
- **Large stores.** Only the prototype numbers above exist; the timing gate against SQLite at 1,000 and 5,000 passages went with SQLite, and nothing replaced it.

## Remaining risks

- The tokenizer and BM25 match FTS5's ranking as SQLite 3.54.1 computed it: before SQLite was removed, a differential test ran the same corpora through both and got the same hits, scores and order, and a sweep showed the tokenizer's vocabulary equals `fts5vocab`'s for every BMP code point; both are recordings now. A newer SQLite with new Unicode tables would need the tables retranscribed to stay equal to it.
- Each local edit rewrites that project's pack and index. Measured on a 1,000-passage local argosy (release build, mock model, three runs): the commit takes a median of 21 ms (p90 22 ms) and the commit plus the indexing its own call does a median of 66-67 ms (p90 70 ms), against the plan's gate of about 200 ms. A first full build of those 1,000 passages takes 165-190 ms. Of the 45 ms of indexing, some is spent twice: each edit builds a lexical-only segment and then the vectors one, and both chunk the bundle's passages and rebuild its word postings. Letting the vectors build reuse the lexical-only segment's postings is the next cheap step; splitting the local bundle's index, which the segment format allows, is the one after that. Both wait for an argosy that needs them.
- The engine checks each imported pack against its own file table when it first loads it, once per process, so a tampered import is excluded before a segment built for it is served. That is one hash pass over the imports' content at open, which a checkout's integrity check cost at every open before; a bundle that stays loaded is not checked again, and the local bundle is not checked here at all, since each of its writes reads back the whole pack.
- Network drives are not supported, because their locks and renames are unreliable.
- Two argosy versions on one machine: after the rename the older one cannot read the project's bundle, and whatever it writes into `default/` again is merged (files the store lacks) or reported (files that differ) on the next open. It never loses data, but it is not a supported pairing beyond the upgrade.

## Build order

1. **Format, scopes and locks.** Done in `src/store/`; CI passes on all three platforms. The steps after it are planned in `store_impl.md`.
2. **Read bundles from packs.** Skills, style rules, context, resources and packaging all read a directory today. Put one interface in front of both a directory and a pack. *Gate: existing tests pass against both.*
3. **Search.** Vector scan and BM25, run beside SQLite on the retrieval evals. *Gate: recall and MRR no worse.*
4. **Switch writes over.** `pull`, `update` and MCP writes go to the store, with a one-time import of existing argosies that leaves the old files in place. Ship export and import here. *Gate: a second project makes zero embedding calls.*
5. **Partial fetch tools.** Passage, expand, section and outline.
6. **Remove SQLite and the old files**, one release later. Done: `argosy cleanup` lists and deletes them.
