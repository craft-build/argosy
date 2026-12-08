# Search project knowledge

Argosy's default search ranks both exact matches (BM25) and semantically similar
passages (vector search). A long concept is split by heading and, when needed,
by paragraph. An MCP hit includes its URI, matched text, heading breadcrumb,
and 1-based body line range. Pass that range to `read` to retrieve more context
without pulling the full concept.

From the project root:

```sh
argosy index status
argosy index build
argosy index query "cache invalidation" --namespace document -k 5
```

`status` reports whether the index is missing or stale. Use `build` after
editing Markdown by hand or changing the active bundles. Writes through MCP
reconcile the index automatically.

## Run without an embedding model

Set the following in a [user configuration file](cli.md#configuration):

```bml
index {
    search_mode = "lexical"
}
```

Run `argosy index build` to rebuild in BM25-only mode. This mode does not
download an embedding model and works well for identifiers and exact terms.

## Choose where embeddings run

Hybrid mode defaults to local, in-process embeddings. The default weights are
downloaded once and then used offline. Use `ARGOSY_EMBED_CACHE_DIR` to change
where weights are cached. Configuring a remote embedding backend sends the
text being embedded to that backend; local storage does not imply local
inference when a remote backend is selected.

See [embedding backend options](https://github.com/craft-build/argosy#embedding-backends)
for alternate models, custom artifacts, and remote providers.

## Ask a question with a source

The MCP `ask` tool retrieves candidate passages. With an optional decision
provider enabled, it selects a passage that answers the question, if one
exists, and returns a confidence score. It does not generate an answer. If
decisions are disabled or unavailable, it returns the retrieval hits instead.
See [`example.bml`](https://github.com/craft-build/argosy/blob/main/example.bml)
for providers and local model options.
