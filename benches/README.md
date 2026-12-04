# CPU embedding benchmark

The ignored `index::animist::tests::embedding_provider_benchmark` test in
[`src/index/animist.rs`](../src/index/animist.rs) drives the loaded
`AnimistProvider` directly: it reports model load time (`load_ms`) and, for
batch sizes 1, 8, and 32, the warm embed time per 40 concepts (`embed_ms`)
and the lowest cosine against a reference embedding, so a batch size that
shifts vectors is caught rather than merely timed. The model is downloaded
on first use; subsequent runs reuse the pinned cache.

On macOS, from the repository root:

```sh
python3 benches/embedding_fixture.py target/embedding-bench/mixed --kind mixed
ARGOSY_BENCH_DOCS=target/embedding-bench/mixed \
  ARGOSY_BENCH_REPS=5 \
  cargo test --release --lib index::animist::tests::embedding_provider_benchmark \
    -- --ignored --nocapture
```

Measure peak resident memory by running the already built test executable
under `/usr/bin/time -l`; do not include Cargo compilation in the timing.
Run it from a release build (`--release`): a debug build leaves the
CPU-side glue around every GPU dispatch unoptimized, which hides most of
Metal's advantage. `ARGOSY_BENCH_RUNTIME=cpu|metal|cuda|auto` overrides
`index.embedding.tract.runtime` to compare runtimes on one host. Use the
`short` and `long` fixture kinds as well as `mixed`, and compare on real
concept texts before generalizing these results. `--kind repository` samples
40 longer passages from the repository's README, changelog, and docs.
`load_ms` is independent of the batch sweep; the CLI also does parsing and
SQLite work.

The provider batches at most 32 texts per request and runs the local encoder
in length-grouped sub-batches of 8, so the sweep above measures the
end-to-end provider path, not the raw forward pass.
[embedding-results.md](embedding-results.md) records a pre-animist sweep of
the previous in-house tract pipeline; its figures predate the animist
backend and are kept for historical comparison only.

Do not deploy a different graph or lower the 256-token truncation limit on
throughput alone: compare retrieval rankings on representative queries and
change the model identity before rebuilding the index.
