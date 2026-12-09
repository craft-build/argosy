//! The animist-backed default [`EmbeddingProvider`], gated behind the
//! `default-index` Cargo feature.
//!
//! One [`EmbeddingProvider`] contract, two backends: the local in-process
//! tract encoder (registry presets download their ONNX weights into
//! [`model_cache_dir`] on first use; custom entries point at files on disk)
//! and remote OpenAI-compatible embedding servers. animist's `embed` is
//! async while argosy's callers are sync (the CLI, tokio's blocking pool),
//! so the process-global `crate::executor` thread owns the runtime every
//! call runs on; remote requests fan out on it, a bounded number in flight
//! per call.
//!
//! Every backend derives its model identity offline ([`ProviderSpec::identity`]:
//! the model, its pinned weights revision, a hash of the endpoint, and the
//! document prefix), so a serving process starts without touching the network;
//! the index compares identities and rebuilds once when the backend changes.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use animist::provider::ProviderError;
use animist::provider::bedrock::EmbeddingProtocol;
use animist::provider::tract::{Pooling, Tract, TractConfig, TractModelConfig, TractRuntime};
use animist::provider::{
    EmbeddingModel, EmbeddingProvider as AnimistBackend, EmbeddingRequest, EmbeddingResponse,
};
use snafu::ResultExt;

use crate::config::{Config, RemoteEmbeddingConfig};
use crate::error::{EmbeddingSnafu, IndexSnafu, IoSnafu, Result};
use crate::executor::{BoxFuture, ExecutorError};
use crate::store::ModelIdentity;

use super::EmbeddingProvider;

/// The animist release the recorded model identity is tied to; bump it with
/// the `animist` dependency so a backend upgrade rebuilds indexes once.
const ANIMIST_BACKEND_VERSION: &str = "0.10";

/// The Hugging Face repo holding the default MiniLM model's weights.
const MODEL_REPO: &str = "sentence-transformers/all-MiniLM-L6-v2";

/// The exact weights revision downloaded from [`MODEL_REPO`].
const MODEL_REVISION: &str = "1110a243fdf4706b3f48f1d95db1a4f5529b4d41";

/// The ONNX graph file within a registry repo; it emits the encoder's raw
/// `last_hidden_state` `(batch, seq, hidden)` — animist pools in Rust.
const MODEL_ONNX_FILE: &str = "onnx/model.onnx";

/// The Hugging Face `tokenizer.json` within a registry repo.
const TOKENIZER_FILE: &str = "tokenizer.json";

/// The MiniLM model's configured `max_seq_length` (`sentence_bert_config.json`).
const MAX_SEQ_TOKENS: u32 = 256;

/// all-MiniLM-L6-v2's vector width (the BERT `hidden_size`).
const MODEL_DIMENSIONS: usize = 384;

/// The Hugging Face repo of the BGE-small model in the registry.
const BGE_SMALL_REPO: &str = "BAAI/bge-small-en-v1.5";

/// The exact weights revision of [`BGE_SMALL_REPO`].
const BGE_SMALL_REVISION: &str = "5c38ec7c405ec4b44b94cc5a9bb96e735b38267a";

/// bge-small-en-v1.5's `max_seq_length`.
const BGE_SMALL_MAX_SEQ_TOKENS: u32 = 512;

/// The instruction prefixed to *query-side* text for the BGE v1.5 family
/// (documents are embedded bare); omitting it silently degrades recall.
const BGE_QUERY_INSTRUCTION: &str = "represent this sentence for searching relevant passages: ";

/// bge-small-en-v1.5's vector width (same BERT hidden size as MiniLM).
const BGE_SMALL_DIMENSIONS: usize = 384;

/// Texts per animist request; 32 bounds peak memory while keeping the CPU busy.
const EMBED_BATCH: usize = 32;

/// Texts per tract forward pass: grouped by length so short ones are not
/// padded to the batch's longest.
const TRACT_SUB_BATCH: usize = 8;

/// The vector width the default model produces.
pub const DEFAULT_DIMENSIONS: usize = MODEL_DIMENSIONS;

/// A vetted embedding model the default index can use, selected by name
/// ([`ModelSpec::from_name`]); every property is compile-time pinned so
/// embeddings stay comparable within one `model_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModelSpec {
    /// `sentence-transformers/all-MiniLM-L6-v2` at the pinned revision: 384-dim, ~90 MB.
    #[default]
    AllMinilmL6V2,
    /// `BAAI/bge-small-en-v1.5` at the pinned revision: 384-dim, CLS pooling.
    BgeSmallEnV15,
}

impl ModelSpec {
    /// Every selectable model, for listing in errors and help.
    pub const ALL: &'static [ModelSpec] = &[ModelSpec::AllMinilmL6V2, ModelSpec::BgeSmallEnV15];

    /// The configuration name of this model.
    pub fn name(self) -> &'static str {
        match self {
            ModelSpec::AllMinilmL6V2 => "all-minilm-l6-v2",
            ModelSpec::BgeSmallEnV15 => "bge-small-en-v1.5",
        }
    }

    /// The Hugging Face repo holding the weights.
    fn repo(self) -> &'static str {
        match self {
            ModelSpec::AllMinilmL6V2 => MODEL_REPO,
            ModelSpec::BgeSmallEnV15 => BGE_SMALL_REPO,
        }
    }

    /// The exact weights revision downloaded from the repo.
    pub fn revision(self) -> &'static str {
        match self {
            ModelSpec::AllMinilmL6V2 => MODEL_REVISION,
            ModelSpec::BgeSmallEnV15 => BGE_SMALL_REVISION,
        }
    }

    /// The model's configured `max_seq_length`; texts truncate to it.
    fn max_seq_tokens(self) -> NonZeroU32 {
        let tokens = match self {
            ModelSpec::AllMinilmL6V2 => MAX_SEQ_TOKENS,
            ModelSpec::BgeSmallEnV15 => BGE_SMALL_MAX_SEQ_TOKENS,
        };
        NonZeroU32::new(tokens).expect("registry max_seq_lengths are nonzero")
    }

    /// The vector width every `embed` call produces.
    pub fn dimensions(self) -> usize {
        match self {
            ModelSpec::AllMinilmL6V2 => MODEL_DIMENSIONS,
            ModelSpec::BgeSmallEnV15 => BGE_SMALL_DIMENSIONS,
        }
    }

    /// How the model's embeddings are pooled from the encoder output.
    fn pooling(self) -> Pooling {
        match self {
            ModelSpec::AllMinilmL6V2 => Pooling::Mean,
            ModelSpec::BgeSmallEnV15 => Pooling::Cls,
        }
    }

    /// The instruction prefixed to query-side text, if the model is asymmetric.
    fn query_instruction(self) -> Option<&'static str> {
        match self {
            ModelSpec::AllMinilmL6V2 => None,
            ModelSpec::BgeSmallEnV15 => Some(BGE_QUERY_INSTRUCTION),
        }
    }

    /// The model id recorded in (and compared against) index stores:
    /// `animist/<repo>@animist-<ANIMIST_BACKEND_VERSION>`. The weights
    /// revision travels beside it in [`ModelSpec::identity`].
    pub fn model_id(self) -> String {
        format!("animist/{}@animist-{ANIMIST_BACKEND_VERSION}", self.repo())
    }

    /// Everything that changes a document vector under this preset: the
    /// model id and the pinned weights revision. Presets embed passages bare,
    /// so there is no prefix, and nothing is remote.
    pub fn identity(self) -> ModelIdentity {
        ModelIdentity {
            model: self.model_id(),
            revision: self.revision().to_string(),
            endpoint_hash: String::new(),
            document_prefix: String::new(),
        }
    }

    /// Resolves a configuration name to a spec; unknown names are the caller's error.
    pub fn from_name(name: &str) -> Option<Self> {
        ModelSpec::ALL
            .iter()
            .copied()
            .find(|spec| spec.name() == name)
    }

    /// The animist `TractConfig.models` entry for the downloaded artifacts.
    fn tract_model_config(self, onnx: PathBuf, tokenizer: PathBuf) -> TractModelConfig {
        TractModelConfig::builder()
            .onnx(onnx)
            .tokenizer(tokenizer)
            .max_sequence_length(self.max_seq_tokens())
            .pooling(self.pooling())
            .normalize(true)
            .build()
    }
}

/// One local model: a registry preset, or a custom
/// `index.embedding.tract.models` entry.
#[derive(Debug, Clone, PartialEq)]
pub enum TractEntry {
    /// A vetted preset whose weights download into the cache on first use.
    Registry(ModelSpec),
    /// A user-supplied ONNX export plus tokenizer, keyed by `id` in
    /// `index.embedding.tract.models`; relative paths resolve against
    /// `models_dir`.
    Custom {
        id: String,
        config: TractModelConfig,
        models_dir: Option<PathBuf>,
    },
}

/// The local backend's selection: which entry, on which runtime, cached where.
#[derive(Debug, Clone, PartialEq)]
pub struct TractSpec {
    /// The model to load.
    pub entry: TractEntry,
    /// The execution backend handed to tract.
    pub runtime: TractRuntime,
    /// Explicit cache override for registry downloads; `None` resolves
    /// [`model_cache_dir`] when the model loads.
    pub cache: Option<PathBuf>,
    /// Prefix for query-side text (custom entries only).
    pub query_prefix: Option<String>,
    /// Prefix for passages (custom entries only).
    pub document_prefix: Option<String>,
}

/// A remote embedding server plus the model it is asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteSpec {
    remote: RemoteEmbeddingConfig,
    model: EmbeddingModel,
    /// Prefix for query-side text.
    pub query_prefix: Option<String>,
    /// Prefix for passages.
    pub document_prefix: Option<String>,
}

impl RemoteSpec {
    /// Pins `remote`'s model and width; prefixes are applied verbatim.
    pub fn new(
        remote: RemoteEmbeddingConfig,
        query_prefix: Option<String>,
        document_prefix: Option<String>,
    ) -> Self {
        let dimensions = u32::try_from(remote.dimensions())
            .ok()
            .and_then(NonZeroU32::new);
        let model = EmbeddingModel::builder()
            .id(remote.model())
            .provider(remote.provider_name())
            .maybe_expected_dimensions(dimensions)
            .build();
        Self {
            remote,
            model,
            query_prefix,
            document_prefix,
        }
    }

    /// The remote selection this spec was built from.
    pub fn remote(&self) -> &RemoteEmbeddingConfig {
        &self.remote
    }

    /// The pinned output width.
    pub fn dimensions(&self) -> usize {
        self.remote.dimensions()
    }

    /// `animist/<provider-name>/<model>:<dimensions>`, ending in
    /// `:cohere-<input_type>` for Bedrock Cohere: the model id, the model
    /// part of [`RemoteSpec::identity`].
    pub fn model_id(&self) -> String {
        let model = format!(
            "animist/{}/{}:{}",
            self.remote.provider_name(),
            self.remote.model(),
            self.remote.dimensions()
        );
        match self.remote.cohere_input_type() {
            Some(input_type) => format!("{model}:cohere-{input_type}"),
            None => model,
        }
    }

    /// Everything that changes a document vector under this selection: the
    /// model id (which carries Bedrock Cohere's input type), a hash of the
    /// endpoint, and the document prefix. Credentials are read at load and
    /// take no part; neither does the query prefix.
    pub fn identity(&self) -> ModelIdentity {
        ModelIdentity {
            model: self.model_id(),
            revision: String::new(),
            endpoint_hash: endpoint_hash(self.remote.endpoint()),
            document_prefix: prefix_of(self.document_prefix.as_deref()),
        }
    }

    /// Texts per request: Bedrock's Titan dialect embeds one text per
    /// `InvokeModel` call (animist loops over a batch serially), every other
    /// backend takes the whole batch.
    pub fn request_size(&self) -> usize {
        match &self.remote {
            RemoteEmbeddingConfig::Bedrock(remote)
                if matches!(remote.client.embedding_protocol, EmbeddingProtocol::Titan) =>
            {
                1
            }
            _ => EMBED_BATCH,
        }
    }

    /// Requests kept in flight per embed call.
    pub fn concurrency(&self) -> usize {
        self.remote.concurrency()
    }

    /// Builds the animist client as a job for the executor thread. This is
    /// where construction can fail: `api_key`/`api_key_env` resolve
    /// synchronously, and Bedrock runs the async AWS default credential chain.
    fn backend(&self) -> BoxFuture<std::result::Result<AnimistBackend, EmbedFailure>> {
        use animist::provider::{
            bedrock::Bedrock, llama_cpp::LlamaCpp, ollama::Ollama, omlx::Omlx, synthetic::Synthetic,
        };
        match &self.remote {
            RemoteEmbeddingConfig::LlamaCpp(remote) => {
                let config = remote.client.clone();
                Box::pin(async move {
                    LlamaCpp::new(config)
                        .map(AnimistBackend::new)
                        .map_err(|err| EmbedFailure::Provider(Box::new(err)))
                })
            }
            RemoteEmbeddingConfig::Ollama(remote) => {
                let config = remote.client.clone();
                Box::pin(async move { Ok(AnimistBackend::new(Ollama::new(config))) })
            }
            RemoteEmbeddingConfig::Omlx(remote) => {
                let config = remote.client.clone();
                Box::pin(async move {
                    Omlx::new(config)
                        .map(AnimistBackend::new)
                        .map_err(|err| EmbedFailure::Provider(Box::new(err)))
                })
            }
            RemoteEmbeddingConfig::Synthetic(remote) => {
                let config = remote.client.clone();
                Box::pin(async move {
                    Synthetic::new(config)
                        .map(AnimistBackend::new)
                        .map_err(|err| EmbedFailure::Provider(Box::new(err)))
                })
            }
            RemoteEmbeddingConfig::Bedrock(remote) => {
                let config = remote.client.clone();
                Box::pin(async move {
                    Bedrock::new(config)
                        .await
                        .map(AnimistBackend::new)
                        .map_err(|err| EmbedFailure::Provider(Box::new(err)))
                })
            }
        }
    }
}

/// Which embedding backend a configuration selects, fully resolved from
/// configuration alone — no model loads, no network, no credentials.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderSpec {
    /// The local tract encoder.
    Tract(TractSpec),
    /// A remote OpenAI-compatible `/embeddings` server (boxed: it carries a
    /// whole animist provider config).
    Remote(Box<RemoteSpec>),
}

impl ProviderSpec {
    /// Resolves `config`'s `index.model` / `index.embedding` into a spec;
    /// `cache` overrides the registry download location when no
    /// `$ARGOSY_EMBED_CACHE_DIR` is set.
    pub fn from_config(config: &Config, cache: Option<PathBuf>) -> Result<Self> {
        let embedding = &config.index.embedding;
        if let Some(remote) = &embedding.remote {
            return Ok(Self::Remote(Box::new(RemoteSpec::new(
                remote.clone(),
                embedding.query_prefix.clone(),
                embedding.document_prefix.clone(),
            ))));
        }
        // Registry presets carry their own instruction and embed passages
        // bare; only custom entries take the configured prefixes.
        let mut custom_prefixes = None;
        let entry = match config.index.model.as_deref() {
            None => TractEntry::Registry(ModelSpec::default()),
            Some(name) => match ModelSpec::from_name(name) {
                Some(spec) => TractEntry::Registry(spec),
                None => match embedding.tract.models.get(name) {
                    Some(model) => {
                        custom_prefixes = Some((
                            embedding.query_prefix.clone(),
                            embedding.document_prefix.clone(),
                        ));
                        TractEntry::Custom {
                            id: name.to_string(),
                            config: model.clone(),
                            models_dir: embedding.tract.models_dir.clone(),
                        }
                    }
                    None => {
                        return Err(crate::error::Error::Validation {
                            reason: format!(
                                "unknown embedding model `{name}` (known models: {}; custom \
                                 index.embedding.tract.models entries: {})",
                                ModelSpec::ALL
                                    .iter()
                                    .map(|spec| spec.name())
                                    .collect::<Vec<_>>()
                                    .join(", "),
                                listing(embedding.tract.models.keys())
                            ),
                        });
                    }
                },
            },
        };
        let (query_prefix, document_prefix) = custom_prefixes.unwrap_or((None, None));
        Ok(Self::Tract(TractSpec {
            entry,
            runtime: embedding.tract.runtime,
            cache,
            query_prefix,
            document_prefix,
        }))
    }

    /// Everything that changes a document vector under this selection. The
    /// store builds its index spec from it, and vectors are shared only
    /// between segments whose identities are equal.
    pub fn identity(&self) -> ModelIdentity {
        match self {
            ProviderSpec::Tract(spec) => spec.identity(),
            ProviderSpec::Remote(spec) => spec.identity(),
        }
    }

    /// The identity recorded in (and compared against) today's index stores,
    /// rendered as one string by [`ModelIdentity::model_id`]: it changes with
    /// the weights, the endpoint and the document prefix — each of those
    /// rebuilds the index — and never with credentials or the query prefix.
    pub fn model_id(&self) -> String {
        self.identity().model_id()
    }

    /// The vector width every `embed` call produces; `0` for custom tract
    /// entries, which only learn it when the ONNX graph loads.
    pub fn dimensions(&self) -> usize {
        match self {
            ProviderSpec::Tract(TractSpec {
                entry: TractEntry::Registry(spec),
                ..
            }) => spec.dimensions(),
            ProviderSpec::Tract(_) => 0,
            ProviderSpec::Remote(spec) => spec.dimensions(),
        }
    }

    /// True when embedding loads a local model (registry presets download
    /// ~90 MB on first use); remote backends load nothing.
    pub fn loads_model(&self) -> bool {
        matches!(self, ProviderSpec::Tract(_))
    }

    /// The backend's name: `"tract"`, or the remote provider's name.
    pub fn backend(&self) -> &'static str {
        match self {
            ProviderSpec::Tract(_) => "tract",
            ProviderSpec::Remote(spec) => spec.remote.provider_name(),
        }
    }
}

impl TractSpec {
    /// The model id recorded for this entry: a preset's, or the custom
    /// entry's digest of its artifact paths and readout policy.
    pub fn model_id(&self) -> String {
        match &self.entry {
            TractEntry::Registry(spec) => spec.model_id(),
            TractEntry::Custom { id, config, .. } => custom_model_id(id, config),
        }
    }

    /// Everything that changes a document vector under this entry, as
    /// configured: the model id, a preset's weights revision, and the
    /// document prefix `embed` prepends. The query prefix and the runtime
    /// take no part. A custom entry is identified by its configured artifact
    /// paths, never by the files' contents: a model file replaced in place
    /// keeps the identity and the old vectors, so that change needs the index
    /// rebuilt by hand (delete the index db, then `index build`).
    pub fn identity(&self) -> ModelIdentity {
        let mut identity = match &self.entry {
            TractEntry::Registry(spec) => spec.identity(),
            TractEntry::Custom { id, config, .. } => {
                ModelIdentity::simple(custom_model_id(id, config))
            }
        };
        identity.document_prefix = prefix_of(self.document_prefix.as_deref());
        identity
    }
}

/// Lists map keys for an error, or `none`.
fn listing<'a>(keys: impl Iterator<Item = &'a String>) -> String {
    let mut keys: Vec<&str> = keys.map(String::as_str).collect();
    keys.sort_unstable();
    if keys.is_empty() {
        "none".to_string()
    } else {
        keys.join(", ")
    }
}

/// `animist-tract/<entry-id>@<16 hex of sha256(serde_json(config))>`: the
/// identity follows the configured artifact paths and readout policy, never
/// the files' contents, so identical entries keep one index wherever they
/// live, and a file replaced in place keeps the old vectors.
fn custom_model_id(id: &str, config: &TractModelConfig) -> String {
    let canonical =
        serde_json::to_vec(config).unwrap_or_else(|_| format!("{config:?}").into_bytes());
    let digest = crate::hash::sha256_hex(&canonical);
    format!("animist-tract/{id}@{}", &digest[..16])
}

/// The document prefix as an identity holds it: empty for `None` and for
/// `Some("")`, which `embed_with` treats the same way; any other prefix,
/// whitespace included, is kept verbatim because it changes the vectors.
fn prefix_of(prefix: Option<&str>) -> String {
    prefix.unwrap_or_default().to_string()
}

/// 16 hex of an endpoint, with any `user:password@` removed first so a
/// credential in the URL neither moves the identity nor can be recovered
/// from it; empty when there is no endpoint. Everything else is hashed as
/// configured.
fn endpoint_hash(endpoint: Option<&str>) -> String {
    let Some(endpoint) = endpoint.filter(|endpoint| !endpoint.is_empty()) else {
        return String::new();
    };
    crate::hash::sha256_hex(strip_userinfo(endpoint).as_bytes())[..16].to_string()
}

/// `endpoint` without the `user:password@` ahead of its host, when it has
/// one. The authority is what follows the scheme, if any, up to the first
/// `/`, `?` or `#`: an `@` past it stays, and a spelling without a scheme
/// loses its userinfo too.
fn strip_userinfo(endpoint: &str) -> Cow<'_, str> {
    let after_scheme = endpoint.find("://").map_or(0, |at| at + 3);
    let rest = &endpoint[after_scheme..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) if at > 0 => Cow::Owned(format!(
            "{}{}",
            &endpoint[..after_scheme],
            &endpoint[after_scheme + at + 1..]
        )),
        _ => Cow::Borrowed(endpoint),
    }
}

/// Maps any embedding-backend failure into the crate error.
fn embedding_failed(reason: impl fmt::Display) -> crate::error::Error {
    EmbeddingSnafu {
        reason: reason.to_string(),
    }
    .build()
}

/// A failed animist exchange, or the executor that was supposed to run it.
#[derive(Debug)]
enum EmbedFailure {
    Provider(Box<ProviderError>),
    /// The executor never ran the job to completion.
    Executor(ExecutorError),
}

impl fmt::Display for EmbedFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EmbedFailure::Provider(err) => write!(f, "{err:#}"),
            EmbedFailure::Executor(err) => write!(f, "{err}"),
        }
    }
}

/// One animist `embed` call (or client construction), run on the executor.
type Job<T> = BoxFuture<std::result::Result<T, EmbedFailure>>;

/// Runs one [`Job`] on the executor, folding an executor-level failure and
/// the job's own failure into one [`EmbedFailure`].
fn run_job<T: Send + 'static>(job: Job<T>) -> std::result::Result<T, EmbedFailure> {
    crate::executor::run(job).map_err(EmbedFailure::Executor)?
}

/// Why the embedding cache could not be located, when it could not.
const MISSING_CACHE: &str =
    "cannot locate the embedding-model cache: set ARGOSY_EMBED_CACHE_DIR, XDG_CACHE_HOME, or HOME";

/// Where the model weights are cached: `$ARGOSY_EMBED_CACHE_DIR` (the legacy
/// `$FASTEMBED_CACHE_DIR` is still honored), else
/// `$XDG_CACHE_HOME/argosy/embeddings`, else `~/.cache/argosy/embeddings`
/// (`AppData\Local` on Windows).
pub fn model_cache_dir() -> Result<PathBuf> {
    crate::cache_dir::base(env_cache_dir(), MISSING_CACHE)
        .map(|base| base.join("argosy").join("embeddings"))
}

/// The env-var cache override, when set.
fn env_cache_dir() -> Option<OsString> {
    std::env::var_os("ARGOSY_EMBED_CACHE_DIR").or_else(|| std::env::var_os("FASTEMBED_CACHE_DIR"))
}

/// The caller's cache override, or the resolved default, when the caller
/// gave none.
///
/// `$ARGOSY_EMBED_CACHE_DIR` / `$FASTEMBED_CACHE_DIR` outrank the caller's
/// explicit path: an env-pinned cache must never be silently relocated.
fn resolve_cache(cache: Option<&Path>) -> Result<PathBuf> {
    if env_cache_dir().is_some() {
        return model_cache_dir();
    }
    match cache {
        Some(dir) => Ok(dir.to_path_buf()),
        None => model_cache_dir(),
    }
}

/// Expands a leading `~` in a configured model path.
fn expand_home(path: &Path) -> PathBuf {
    crate::config::expand_home(path).unwrap_or_else(|| path.to_path_buf())
}

/// Downloads the preset's ONNX export and tokenizer into `cache`, returning
/// absolute paths animist can load; later runs hit the pinned cache offline.
fn download(cache: &Path, spec: ModelSpec) -> Result<(PathBuf, PathBuf)> {
    // hf-hub's sync client owns its own background runtime, so calls from
    // inside another tokio runtime (the MCP blocking pool) are safe.
    let client = hf_hub::HFClient::builder()
        .cache_dir(cache)
        .build_sync()
        .map_err(embedding_failed)?;
    let (owner, name) = hf_hub::split_id(spec.repo());
    let repo = client.model(owner, name);
    let fetch = |file: &'static str| {
        repo.download_file()
            .filename(file)
            .revision(spec.revision())
            .send()
            .map_err(embedding_failed)
    };
    Ok((fetch(MODEL_ONNX_FILE)?, fetch(TOKENIZER_FILE)?))
}

/// A loaded animist embedding backend: the local tract encoder or a remote
/// server, behind argosy's sync [`EmbeddingProvider`].
pub struct AnimistProvider {
    backend: AnimistBackend,
    model: EmbeddingModel,
    model_id: String,
    /// The static width, or `0` for custom tract entries until the first
    /// embed reports what the ONNX graph emits.
    dimensions: usize,
    learned_dimensions: AtomicUsize,
    /// Tract runs in length-grouped sub-batches, one request at a time; a
    /// remote backend sends `request_size` texts per request with
    /// `concurrency` requests in flight (see [`fan_out`]).
    local: bool,
    request_size: usize,
    concurrency: usize,
    /// Registry presets' built-in query instruction (BGE); takes precedence
    /// over `query_prefix`.
    query_instruction: Option<&'static str>,
    query_prefix: Option<String>,
    document_prefix: Option<String>,
    /// Remote vectors are L2-normalized here: vec0 ranks by L2 distance, and
    /// unit vectors make that order coincide with cosine order.
    normalize: bool,
}

impl fmt::Debug for AnimistProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnimistProvider")
            .field("model_id", &self.model_id)
            .field("dimensions", &self.dimensions())
            .finish_non_exhaustive()
    }
}

impl AnimistProvider {
    /// Loads the backend `spec` selects: downloads a registry preset's
    /// weights on first use, resolves a custom entry's files, or builds the
    /// remote client (which is where credentials are read).
    pub fn load(spec: &ProviderSpec) -> Result<Self> {
        match spec {
            ProviderSpec::Tract(tract) => Self::load_tract(tract),
            ProviderSpec::Remote(remote) => Self::load_remote(remote),
        }
    }

    /// The identity [`ProviderSpec::model_id`] recorded for this backend.
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    /// The vector width every `embed` call produces.
    pub fn dimensions(&self) -> usize {
        match self.dimensions {
            0 => self.learned_dimensions.load(Ordering::Relaxed),
            known => known,
        }
    }

    fn load_tract(tract: &TractSpec) -> Result<Self> {
        crate::executor::prepare_tract_cpu();
        let (id, entry, models_dir, dimensions, query_instruction) = match &tract.entry {
            TractEntry::Registry(spec) => {
                let cache = resolve_cache(tract.cache.as_deref())?;
                // Create before the download touches it: a clear, early error for an
                // unwritable cache location instead of a mid-download failure.
                fs::create_dir_all(&cache).context(IoSnafu {
                    path: cache.clone(),
                })?;
                let (onnx, tokenizer) = download(&cache, *spec)?;
                (
                    spec.name().to_string(),
                    spec.tract_model_config(onnx, tokenizer),
                    None,
                    spec.dimensions(),
                    spec.query_instruction(),
                )
            }
            TractEntry::Custom {
                id,
                config,
                models_dir,
            } => {
                // `~` expands at load, after the identity hash: the recorded
                // identity follows the entry as written, not the machine.
                let config = TractModelConfig {
                    onnx: expand_home(&config.onnx),
                    tokenizer: expand_home(&config.tokenizer),
                    ..config.clone()
                };
                (
                    id.clone(),
                    config,
                    models_dir.as_deref().map(expand_home),
                    0,
                    None,
                )
            }
        };
        let config = TractConfig::builder()
            .models(BTreeMap::from([(id.clone(), entry)]))
            .maybe_models_dir(models_dir)
            .runtime(tract.runtime)
            .build();
        let model = EmbeddingModel::builder()
            .id(id)
            .provider("tract")
            .maybe_expected_dimensions(u32::try_from(dimensions).ok().and_then(NonZeroU32::new))
            .build();
        Ok(Self {
            backend: AnimistBackend::new(Tract::new(config)),
            model,
            model_id: tract.identity().model_id(),
            dimensions,
            learned_dimensions: AtomicUsize::new(0),
            local: true,
            request_size: TRACT_SUB_BATCH,
            concurrency: 1,
            query_instruction,
            query_prefix: tract.query_prefix.clone(),
            document_prefix: tract.document_prefix.clone(),
            normalize: false,
        })
    }

    fn load_remote(remote: &RemoteSpec) -> Result<Self> {
        let backend = run_job(remote.backend()).map_err(embedding_failed)?;
        Ok(Self {
            backend,
            model: remote.model.clone(),
            model_id: remote.identity().model_id(),
            dimensions: remote.dimensions(),
            learned_dimensions: AtomicUsize::new(0),
            local: false,
            request_size: remote.request_size(),
            concurrency: remote.concurrency(),
            query_instruction: None,
            query_prefix: remote.query_prefix.clone(),
            document_prefix: remote.document_prefix.clone(),
            normalize: true,
        })
    }

    /// Document-side embedding: passages carry the configured
    /// `document_prefix` (custom and remote models) and come back in order.
    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.embed_with(texts, self.document_prefix.as_deref())
    }

    /// Embeds `texts` with `prefix` prepended to each, in input order.
    fn embed_with(&self, texts: &[String], prefix: Option<&str>) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let prepared: Vec<String> = match prefix {
            Some(prefix) => texts.iter().map(|text| format!("{prefix}{text}")).collect(),
            None => texts.to_vec(),
        };
        if !self.local {
            return self.embed_remote(&prepared);
        }
        let mut vectors = Vec::with_capacity(prepared.len());
        for batch in prepared.chunks(EMBED_BATCH) {
            vectors.extend(self.embed_grouped(batch)?);
        }
        Ok(vectors)
    }

    /// Remote backends: `request_size` texts per request, up to
    /// `concurrency` requests in flight, answers reassembled in input order.
    fn embed_remote(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let requests = Arc::new(
            texts
                .chunks(self.request_size)
                .map(|chunk| EmbeddingRequest::builder().input(chunk.to_vec()).build())
                .collect::<Vec<_>>(),
        );
        let count = requests.len();
        let run = {
            let backend = self.backend.clone();
            let model = self.model.clone();
            move |index: usize| {
                let backend = backend.clone();
                let model = model.clone();
                let requests = Arc::clone(&requests);
                async move {
                    backend
                        .embed(&model, &requests[index])
                        .await
                        .map_err(|err| EmbedFailure::Provider(Box::new(err)))
                }
            }
        };
        let job: Job<Vec<EmbeddingResponse>> = Box::pin(fan_out(count, self.concurrency, run));
        let responses = run_job(job).map_err(embedding_failed)?;
        let mut vectors = Vec::with_capacity(texts.len());
        for (response, chunk) in responses.into_iter().zip(texts.chunks(self.request_size)) {
            vectors.extend(self.finish(response, chunk.len())?);
        }
        Ok(vectors)
    }

    /// Groups texts by whitespace-token count — a tokenizer-free proxy for
    /// the old token-length grouping — so short passages are not padded to
    /// the batch's longest; returned vectors keep input order.
    fn embed_grouped(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut order: Vec<usize> = (0..texts.len()).collect();
        order.sort_by_key(|&index| texts[index].split_whitespace().count());
        let mut vectors = vec![Vec::new(); texts.len()];
        for group in order.chunks(TRACT_SUB_BATCH) {
            let inputs: Vec<String> = group.iter().map(|&index| texts[index].clone()).collect();
            for (&index, vector) in group.iter().zip(self.embed_batch(&inputs)?) {
                vectors[index] = vector;
            }
        }
        Ok(vectors)
    }

    /// One animist exchange, then [`finish`](Self::finish) on the response.
    fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let request = EmbeddingRequest::builder().input(texts.to_vec()).build();
        let backend = self.backend.clone();
        let model = self.model.clone();
        let job: Job<EmbeddingResponse> = Box::pin(async move {
            backend
                .embed(&model, &request)
                .await
                .map_err(|err| EmbedFailure::Provider(Box::new(err)))
        });
        let response = run_job(job).map_err(embedding_failed)?;
        self.finish(response, texts.len())
    }

    /// Checks the count, normalizes when the backend does not, and learns a
    /// custom entry's width from the result.
    fn finish(&self, mut response: EmbeddingResponse, expected: usize) -> Result<Vec<Vec<f32>>> {
        if response.embeddings.len() != expected {
            return Err(IndexSnafu {
                reason: format!(
                    "provider `{}` returned {} vectors for a batch of {} texts",
                    self.model_id,
                    response.embeddings.len(),
                    expected
                ),
            }
            .build());
        }
        if self.normalize {
            for vector in &mut response.embeddings {
                l2_normalize(vector);
            }
        }
        if self.dimensions == 0
            && let Some(width) = response.embeddings.first().map(Vec::len)
        {
            self.learned_dimensions.store(width, Ordering::Relaxed);
        }
        Ok(response.embeddings)
    }
}

impl EmbeddingProvider for AnimistProvider {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimensions(&self) -> usize {
        AnimistProvider::dimensions(self)
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.embed_documents(texts)
    }

    fn embed_query(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        // The query-side prefix replaces the document-side one: BGE queries
        // carry the instruction while passages stay bare.
        self.embed_with(
            texts,
            self.query_instruction.or(self.query_prefix.as_deref()),
        )
    }
}

/// Scales `vector` to unit L2 norm; a zero or non-finite norm leaves it alone
/// (animist already rejects non-finite components).
fn l2_normalize(vector: &mut [f32]) {
    let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm > 0.0 && norm.is_finite() {
        for value in vector {
            *value /= norm;
        }
    }
}

/// Runs `run(index)` for every index in `0..count` with at most
/// `concurrency` calls in flight, and returns the results in index order.
/// The first failure — or a panicking call — cancels the calls still in
/// flight: returning drops the `JoinSet`, which aborts its tasks.
async fn fan_out<T, Fut, F>(
    count: usize,
    concurrency: usize,
    run: F,
) -> std::result::Result<Vec<T>, EmbedFailure>
where
    F: Fn(usize) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::result::Result<T, EmbedFailure>> + Send + 'static,
    T: Send + 'static,
{
    let run = Arc::new(run);
    let next = Arc::new(AtomicUsize::new(0));
    let mut workers = tokio::task::JoinSet::new();
    // A zero concurrency (only reachable from a programmatic config) still
    // runs every call, one at a time.
    for _ in 0..concurrency.max(1).min(count) {
        let run = Arc::clone(&run);
        let next = Arc::clone(&next);
        workers.spawn(async move {
            let mut done = Vec::new();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= count {
                    break;
                }
                done.push((index, run(index).await?));
            }
            Ok::<_, EmbedFailure>(done)
        });
    }
    let mut results: Vec<Option<T>> = Vec::new();
    results.resize_with(count, || None);
    while let Some(joined) = workers.join_next().await {
        match joined {
            Ok(Ok(done)) => {
                for (index, result) in done {
                    results[index] = Some(result);
                }
            }
            Ok(Err(failure)) => return Err(failure),
            Err(_) => return Err(EmbedFailure::Executor(ExecutorError::Panicked)),
        }
    }
    Ok(results
        .into_iter()
        .map(|result| result.expect("every index ran to completion"))
        .collect())
}

/// A [`ProviderSpec`] that defers construction — and the first-run ~90 MB
/// download — to the first [`EmbeddingProvider::embed`] call.
///
/// Identity and dimensions derive from the spec, so a serving process starts
/// instantly; embedding-dependent ops fail with an actionable hint.
pub struct LazyAnimistProvider {
    spec: ProviderSpec,
    model_id: String,
    dimensions: usize,
    provider: Mutex<Option<Arc<AnimistProvider>>>,
}

impl LazyAnimistProvider {
    /// A lazy provider over a resolved configuration (see [`ProviderSpec::from_config`]).
    pub fn from_config(config: &Config, cache: Option<PathBuf>) -> Result<Self> {
        Ok(Self::new(ProviderSpec::from_config(config, cache)?))
    }

    /// A lazy provider over a spec; nothing loads until the first embed.
    pub fn new(spec: ProviderSpec) -> Self {
        Self {
            model_id: spec.model_id(),
            dimensions: spec.dimensions(),
            spec,
            provider: Mutex::new(None),
        }
    }

    /// The resolved selection this provider will load.
    pub fn spec(&self) -> &ProviderSpec {
        &self.spec
    }

    /// True when the first embed loads a local model (registry presets
    /// download ~90 MB first); remote backends load nothing.
    pub fn loads_model(&self) -> bool {
        self.spec.loads_model()
    }

    /// The loaded backend, constructing it on first use.
    fn provider(&self) -> Result<Arc<AnimistProvider>> {
        let mut slot = lock(&self.provider)?;
        if slot.is_none() {
            *slot = Some(Arc::new(self.load()?));
        }
        Ok(Arc::clone(
            slot.as_ref().expect("populated above when empty"),
        ))
    }

    /// Loads the backend, adding the download hint registry presets earn.
    fn load(&self) -> Result<AnimistProvider> {
        AnimistProvider::load(&self.spec).map_err(|err| match &self.spec {
            ProviderSpec::Tract(TractSpec {
                entry: TractEntry::Registry(_),
                ..
            }) => IndexSnafu {
                reason: format!(
                    "embedding model unavailable: {err:#}; run `argosy index build` once \
                     while online to download it (~90 MB), then retry"
                ),
            }
            .build(),
            ProviderSpec::Tract(_) | ProviderSpec::Remote(_) => err,
        })
    }
}

/// Locks a mutex, mapping poisoning to the crate error.
fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    mutex.lock().map_err(|_| -> crate::error::Error {
        IndexSnafu {
            reason: "embedding model mutex poisoned by a panicking caller".to_string(),
        }
        .build()
    })
}

impl EmbeddingProvider for LazyAnimistProvider {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.provider()?.embed(texts)
    }

    fn embed_query(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.provider()?.embed_query(texts)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::{Duration, Instant};

    use animist::provider::bedrock::CohereInputType;
    use animist::provider::ollama::OllamaConfig;
    use serde_json::{Value, json};

    use super::*;
    use crate::config::{DEFAULT_REMOTE_CONCURRENCY, RemoteProviderConfig};

    /// Opt-in provider microbenchmark. Example:
    /// `ARGOSY_BENCH_DOCS=target/embedding-bench/mixed
    ///  cargo test --release --lib index::animist::tests::embedding_provider_benchmark
    ///  -- --ignored --nocapture`
    #[test]
    #[ignore = "loads model; explicitly opt in for inference benchmarking"]
    fn embedding_provider_benchmark() {
        let docs = std::env::var("ARGOSY_BENCH_DOCS").expect("set ARGOSY_BENCH_DOCS");
        let repetitions: usize = std::env::var("ARGOSY_BENCH_REPS")
            .unwrap_or_else(|_| "5".into())
            .parse()
            .unwrap();
        let mut paths: Vec<_> = fs::read_dir(&docs)
            .unwrap()
            .map(|item| item.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "md"))
            .collect();
        paths.sort();
        let texts: Vec<String> = paths
            .iter()
            .map(|path| {
                let file = fs::read_to_string(path).unwrap();
                file.splitn(3, "---\n").nth(2).unwrap().to_string()
            })
            .collect();

        // `ARGOSY_BENCH_RUNTIME=cpu|metal|cuda|auto` compares runtimes on one host.
        let mut config = Config::default();
        if let Ok(runtime) = std::env::var("ARGOSY_BENCH_RUNTIME") {
            config.index.embedding.tract.runtime =
                serde_json::from_value(serde_json::json!(runtime))
                    .expect("ARGOSY_BENCH_RUNTIME is auto|cpu|metal|cuda");
        }
        println!(
            "BENCH runtime={:?} opt={}",
            config.index.embedding.tract.runtime,
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
        );
        let spec = ProviderSpec::from_config(&config, None).unwrap();
        let start = Instant::now();
        let provider = AnimistProvider::load(&spec).unwrap();
        println!(
            "BENCH concepts={} load_ms={:.2}",
            texts.len(),
            start.elapsed().as_secs_f64() * 1e3,
        );
        let reference: Vec<Vec<f32>> = provider.embed(&texts).unwrap();
        for batch in [1usize, 8, 32] {
            let mut total = std::time::Duration::ZERO;
            let mut minimum_cosine = 1.0f32;
            for _ in 0..repetitions {
                let start = Instant::now();
                let produced: Vec<Vec<f32>> = texts
                    .chunks(batch)
                    .flat_map(|chunk| provider.embed(chunk).unwrap())
                    .collect();
                total += start.elapsed();
                for (actual, expected) in produced.iter().zip(&reference) {
                    let cosine: f32 = actual.iter().zip(expected).map(|(a, b)| a * b).sum();
                    minimum_cosine = minimum_cosine.min(cosine);
                }
            }
            println!(
                "BENCH batch={batch} embed_ms={:.2} min_cosine={minimum_cosine:.7}",
                total.as_secs_f64() * 1e3 / repetitions as f64,
            );
            assert!(
                minimum_cosine > 0.9999,
                "embedding drift across batch sizes"
            );
        }
    }

    #[test]
    fn model_identity_is_offline_derivable_and_stable() {
        let default = ProviderSpec::from_config(&Config::default(), None).unwrap();
        assert_eq!(
            model_part(&default.model_id()),
            "animist/sentence-transformers/all-MiniLM-L6-v2@animist-0.10"
        );
        assert_eq!(default.identity(), ModelSpec::default().identity());
        assert_eq!(default.dimensions(), 384);
        assert_eq!(default.backend(), "tract");
        assert!(default.loads_model(), "the default preset downloads ~90 MB");
        assert_eq!(
            LazyAnimistProvider::from_config(&Config::default(), None)
                .unwrap()
                .model_id(),
            default.model_id(),
            "the lazy provider reports the identity before anything loads"
        );
    }

    /// The model id without the `+<16 hex>` digest of its other identity
    /// fields, checking that the digest has that shape.
    fn model_part(id: &str) -> &str {
        let (model, digest) = id
            .split_once('+')
            .expect("the identity carries its extras digest");
        assert_eq!(digest.len(), 16, "{id}");
        assert!(digest.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        model
    }

    #[test]
    fn registry_identity_carries_the_pinned_weights_revision() {
        for spec in ModelSpec::ALL {
            let identity = spec.identity();
            assert_eq!(identity.model, spec.model_id());
            assert_eq!(identity.revision, spec.revision());
            assert_eq!(identity.endpoint_hash, "");
            assert_eq!(identity.document_prefix, "");
        }
        // A re-pin of the same repo is a different model as far as vectors
        // go: the revision moves the rendered id with it.
        let pinned = ModelSpec::default().identity();
        let repinned = ModelIdentity {
            revision: format!("{}0", MODEL_REVISION),
            ..pinned.clone()
        };
        assert_ne!(repinned.model_id(), pinned.model_id());
        assert_eq!(model_part(&repinned.model_id()), pinned.model);
        assert_eq!(
            ModelIdentity::simple(pinned.model.clone()).model_id(),
            pinned.model,
            "without a revision the model id renders alone"
        );
    }

    #[test]
    fn registry_entries_resolve_by_name_and_carry_distinct_identities() {
        assert_eq!(ModelSpec::ALL.len(), 2);
        for spec in ModelSpec::ALL {
            assert_eq!(ModelSpec::from_name(spec.name()), Some(*spec));
        }
        assert_eq!(
            ModelSpec::from_name("bge-small-en-v1.5"),
            Some(ModelSpec::BgeSmallEnV15)
        );
        assert_eq!(ModelSpec::from_name("no-such-model"), None);

        let bge = ModelSpec::BgeSmallEnV15;
        assert_eq!(bge.dimensions(), 384);
        assert_eq!(bge.pooling(), Pooling::Cls);
        assert!(
            bge.model_id()
                .contains("BAAI/bge-small-en-v1.5@animist-0.10")
        );
        assert_ne!(bge.model_id(), ModelSpec::default().model_id());
        // Query-side asymmetry: BGE prefixes an instruction, MiniLM does not.
        let instruction = bge
            .query_instruction()
            .expect("bge queries carry an instruction");
        assert!(instruction.starts_with("represent this sentence"));
        assert!(instruction.ends_with(' '));
        assert_eq!(ModelSpec::default().query_instruction(), None);

        let mut config = Config::default();
        config.index.model = Some("bge-small-en-v1.5".into());
        let spec = ProviderSpec::from_config(&config, None).unwrap();
        assert_eq!(spec.identity(), bge.identity());
        assert_eq!(spec.dimensions(), 384);
    }

    fn custom_entry() -> TractModelConfig {
        TractModelConfig::builder()
            .onnx(PathBuf::from("m.onnx"))
            .tokenizer(PathBuf::from("tok.json"))
            .pooling(Pooling::Cls)
            .build()
    }

    #[test]
    fn custom_entry_identity_hashes_config() {
        let id = custom_model_id("mine", &custom_entry());
        let (scheme, digest) = id.split_once('@').expect("identity carries a digest");
        assert_eq!(scheme, "animist-tract/mine");
        assert_eq!(digest.len(), 16);
        assert!(
            digest.chars().all(|c| c.is_ascii_hexdigit()),
            "the digest is hex: {digest}"
        );
        // Stable for the same entry, distinct for another readout policy,
        // artifact, or id.
        assert_eq!(id, custom_model_id("mine", &custom_entry()));
        let longer = TractModelConfig {
            max_sequence_length: NonZeroU32::new(128).unwrap(),
            ..custom_entry()
        };
        assert_ne!(id, custom_model_id("mine", &longer));
        let elsewhere = TractModelConfig {
            onnx: PathBuf::from("elsewhere.onnx"),
            ..custom_entry()
        };
        assert_ne!(id, custom_model_id("mine", &elsewhere));
        assert_ne!(id, custom_model_id("yours", &custom_entry()));

        // Selected through `index.model`, with prefixes and runtime carried along.
        let mut config = Config::default();
        config
            .index
            .embedding
            .tract
            .models
            .insert("mine".into(), custom_entry());
        config.index.embedding.tract.models_dir = Some(PathBuf::from("~/models"));
        config.index.embedding.tract.runtime = TractRuntime::Cpu;
        config.index.embedding.query_prefix = Some("q: ".into());
        config.index.embedding.document_prefix = Some("d: ".into());
        config.index.model = Some("mine".into());
        config.validate().unwrap();
        let ProviderSpec::Tract(spec) = ProviderSpec::from_config(&config, None).unwrap() else {
            panic!("a custom entry selects the tract backend");
        };
        let identity = spec.identity();
        assert_eq!(
            identity.model, id,
            "the identity ignores the machine-specific dir"
        );
        assert_eq!(identity.document_prefix, "d: ");
        assert_eq!(identity.revision, "", "a custom entry pins no revision");
        assert_eq!(model_part(&spec.identity().model_id()), id);
        assert_eq!(spec.runtime, TractRuntime::Cpu);
        assert_eq!(spec.query_prefix.as_deref(), Some("q: "));
        assert_eq!(spec.document_prefix.as_deref(), Some("d: "));
        let selected = ProviderSpec::from_config(&config, None).unwrap();
        assert!(selected.loads_model());
        let width = selected.dimensions();
        assert_eq!(
            width, 0,
            "a custom entry's width is learned when the ONNX loads"
        );

        // Registry presets never take the configured prefixes.
        config.index.model = Some("bge-small-en-v1.5".into());
        let ProviderSpec::Tract(preset) = ProviderSpec::from_config(&config, None).unwrap() else {
            panic!("a registry name selects the tract backend");
        };
        assert_eq!(preset.query_prefix, None);
        assert_eq!(preset.document_prefix, None);
    }

    /// What the fake server does with one request.
    #[derive(Clone, Copy, Default)]
    struct Reply {
        /// Hold the response this long, so overlapping requests show up.
        delay: Duration,
        /// Answer `500` instead of embeddings.
        fail: bool,
    }

    /// Request counts a fake server (or a recording `run`) observed.
    #[derive(Default)]
    struct InFlight {
        current: AtomicUsize,
        peak: AtomicUsize,
        finished: AtomicUsize,
    }

    type FakeReply = Arc<dyn Fn(&Value) -> Reply + Send + Sync>;

    /// A loopback OpenAI-compatible `/embeddings` server: one thread per
    /// connection, each request answered per `reply(&body)` and recorded.
    /// The `data` entries come back shuffled, every embedding `[n + 1, 1]`
    /// for input `"t<n>"` (its position across requests), else
    /// `[position + 1, 1]`; a client that hangs up early ends silently.
    struct FakeServer {
        base_url: String,
        in_flight: Arc<InFlight>,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<Vec<Value>>>,
    }

    impl FakeServer {
        fn start(reply: impl Fn(&Value) -> Reply + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let in_flight = Arc::new(InFlight::default());
            let stop = Arc::new(AtomicBool::new(false));
            let reply: FakeReply = Arc::new(reply);
            let thread = {
                let in_flight = Arc::clone(&in_flight);
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    let bodies = Arc::new(Mutex::new(Vec::new()));
                    let mut handlers = Vec::new();
                    while !stop.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let reply = Arc::clone(&reply);
                                let in_flight = Arc::clone(&in_flight);
                                let bodies = Arc::clone(&bodies);
                                handlers.push(thread::spawn(move || {
                                    serve(stream, reply, in_flight, bodies)
                                }));
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(2));
                            }
                            Err(err) => panic!("fake server accept failed: {err}"),
                        }
                    }
                    for handler in handlers {
                        handler.join().unwrap();
                    }
                    Arc::try_unwrap(bodies)
                        .expect("handlers are joined")
                        .into_inner()
                        .unwrap()
                })
            };
            Self {
                base_url: format!("http://{address}/v1"),
                in_flight,
                stop,
                thread: Some(thread),
            }
        }

        /// The most requests handled at once.
        fn peak(&self) -> usize {
            self.in_flight.peak.load(Ordering::SeqCst)
        }

        /// Stops accepting and returns the recorded bodies in completion order.
        fn stop(mut self) -> Vec<Value> {
            self.stop.store(true, Ordering::SeqCst);
            self.thread.take().unwrap().join().unwrap()
        }
    }

    fn serve(
        mut stream: TcpStream,
        reply: FakeReply,
        in_flight: Arc<InFlight>,
        bodies: Arc<Mutex<Vec<Value>>>,
    ) {
        stream.set_nonblocking(false).unwrap();
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let Ok(read) = stream.read(&mut chunk) else {
                return;
            };
            if read == 0 {
                return;
            }
            bytes.extend_from_slice(&chunk[..read]);
            if let Some(position) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let length = std::str::from_utf8(&bytes[..header_end])
            .ok()
            .and_then(|head| {
                head.lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
            })
            .and_then(|value| value.trim().parse::<usize>().ok());
        let Some(length) = length else {
            return;
        };
        while bytes.len() < header_end + length {
            let Ok(read) = stream.read(&mut chunk) else {
                return;
            };
            if read == 0 {
                return;
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
        let Ok(request) = serde_json::from_slice::<Value>(&bytes[header_end..header_end + length])
        else {
            return;
        };
        let Some(inputs) = request["input"].as_array() else {
            return;
        };
        let Reply { delay, fail } = reply(&request);
        let current = in_flight.current.fetch_add(1, Ordering::SeqCst) + 1;
        in_flight.peak.fetch_max(current, Ordering::SeqCst);
        thread::sleep(delay);
        in_flight.current.fetch_sub(1, Ordering::SeqCst);
        in_flight.finished.fetch_add(1, Ordering::SeqCst);
        // Shuffled: the entries come back in reverse order, each tagged with
        // its request position.
        let data: Vec<Value> = inputs
            .iter()
            .enumerate()
            .rev()
            .map(|(index, input)| {
                let n = input
                    .as_str()
                    .and_then(|text| text.strip_prefix('t'))
                    .and_then(|n| n.parse::<f64>().ok())
                    .unwrap_or(index as f64);
                json!({"index": index, "embedding": [n + 1.0, 1.0]})
            })
            .collect();
        let body = if fail {
            "{\"error\":{\"message\":\"boom\"}}".to_string()
        } else {
            json!({
                "model": request["model"],
                "data": data,
                "usage": {"prompt_tokens": 3, "total_tokens": 3},
            })
            .to_string()
        };
        let status = if fail {
            "500 Internal Server Error"
        } else {
            "200 OK"
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.flush();
        bodies.lock().unwrap().push(request);
    }

    fn ollama_config(base_url: String, dimensions: usize) -> RemoteEmbeddingConfig {
        RemoteEmbeddingConfig::Ollama(RemoteProviderConfig {
            model: "tiny".into(),
            dimensions,
            client: OllamaConfig {
                base_url,
                catalog: None,
            },
            concurrency: DEFAULT_REMOTE_CONCURRENCY,
        })
    }

    /// An ollama selection with a chosen in-flight bound.
    fn ollama_config_concurrency(
        base_url: String,
        dimensions: usize,
        concurrency: usize,
    ) -> RemoteEmbeddingConfig {
        let RemoteEmbeddingConfig::Ollama(mut remote) = ollama_config(base_url, dimensions) else {
            unreachable!("ollama_config builds the ollama variant")
        };
        remote.concurrency = concurrency;
        RemoteEmbeddingConfig::Ollama(remote)
    }

    #[test]
    fn remote_provider_prefixes_normalizes_and_restores_order() {
        let server = FakeServer::start(|_| Reply::default());
        let mut config = Config::default();
        config.index.embedding.remote = Some(ollama_config(server.base_url.clone(), 2));
        config.index.embedding.query_prefix = Some("q: ".into());
        config.index.embedding.document_prefix = Some("d: ".into());
        config.validate().unwrap();
        let spec = ProviderSpec::from_config(&config, None).unwrap();
        assert_eq!(model_part(&spec.model_id()), "animist/ollama/tiny:2");
        assert_eq!(spec.dimensions(), 2);
        assert_eq!(spec.backend(), "ollama");
        assert!(!spec.loads_model());

        let provider = AnimistProvider::load(&spec).unwrap();
        assert_eq!(provider.model_id(), spec.model_id());
        assert_eq!(provider.dimensions(), 2);
        let vectors = provider
            .embed(&["one".to_string(), "two".to_string(), "three".to_string()])
            .unwrap();
        assert_eq!(vectors.len(), 3);
        for (index, vector) in vectors.iter().enumerate() {
            assert_eq!(vector.len(), 2, "width is validated against `dimensions`");
            let norm: f32 = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
            assert!(
                (norm - 1.0).abs() < 1e-6,
                "remote vectors are unit: {vector:?}"
            );
            // `[index + 1, 1]` normalized: the shuffled `data` came back in request order.
            let expected = (index as f32 + 1.0) / ((index as f32 + 1.0).powi(2) + 1.0).sqrt();
            assert!(
                (vector[0] - expected).abs() < 1e-6,
                "position {index}: {vector:?}"
            );
            assert!((vector[1] - 1.0 / ((index as f32 + 1.0).powi(2) + 1.0).sqrt()).abs() < 1e-6);
        }
        let queries = provider.embed_query(&["one".to_string()]).unwrap();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0], vectors[0]);

        let bodies = server.stop();
        assert_eq!(bodies[0]["model"], "tiny");
        assert_eq!(bodies[0]["input"], json!(["d: one", "d: two", "d: three"]));
        assert!(
            bodies[0].get("dimensions").is_none(),
            "native width, validated here"
        );
        assert_eq!(bodies[1]["input"], json!(["q: one"]));
    }

    #[test]
    fn remote_width_mismatch_is_an_embedding_error() {
        // The server answers width 2; the config pins 3.
        let server = FakeServer::start(|_| Reply::default());
        let mut config = Config::default();
        config.index.embedding.remote = Some(ollama_config(server.base_url.clone(), 3));
        let spec = ProviderSpec::from_config(&config, None).unwrap();
        let provider = AnimistProvider::load(&spec).unwrap();
        let err = provider.embed(&["one".to_string()]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("embedding model failed"), "{msg}");
        assert!(msg.to_lowercase().contains("dimension"), "{msg}");
        drop(server.stop());
    }

    #[test]
    fn remote_requests_fan_out_within_the_bound_and_keep_input_order() {
        // 70 texts → three requests (32/32/6), answered quickest last so they
        // complete out of order; two may overlap, never three.
        let server = FakeServer::start(|body| {
            let first = body["input"][0].as_str().unwrap();
            let request = first.trim_start_matches('t').parse::<usize>().unwrap() / EMBED_BATCH;
            Reply {
                delay: Duration::from_millis(40) * (2 - request) as u32,
                fail: false,
            }
        });
        let mut config = Config::default();
        config.index.embedding.remote =
            Some(ollama_config_concurrency(server.base_url.clone(), 2, 2));
        config.validate().unwrap();
        let spec = ProviderSpec::from_config(&config, None).unwrap();
        let provider = AnimistProvider::load(&spec).unwrap();
        let texts: Vec<String> = (0..70).map(|n| format!("t{n}")).collect();
        let vectors = provider.embed(&texts).unwrap();
        assert_eq!(
            server.peak(),
            2,
            "two requests overlap; a third never starts"
        );
        let mut lengths: Vec<usize> = server
            .stop()
            .into_iter()
            .map(|body| body["input"].as_array().unwrap().len())
            .collect();
        lengths.sort_unstable();
        assert_eq!(lengths, vec![6, 32, 32], "one request per 32-text chunk");
        assert_eq!(vectors.len(), 70);
        for (n, vector) in vectors.iter().enumerate() {
            // `[n + 1, 1]` normalized: each vector sits at its text's position.
            let expected = (n as f32 + 1.0) / ((n as f32 + 1.0).powi(2) + 1.0).sqrt();
            assert!(
                (vector[0] - expected).abs() < 1e-6,
                "position {n}: {vector:?}"
            );
        }
    }

    #[test]
    fn remote_request_size_is_one_text_for_bedrock_titan_and_a_batch_elsewhere() {
        let bedrock = |embedding_protocol| {
            RemoteSpec::new(
                RemoteEmbeddingConfig::Bedrock(RemoteProviderConfig {
                    model: "m".into(),
                    dimensions: 8,
                    client: animist::provider::bedrock::BedrockConfig {
                        embedding_protocol,
                        ..Default::default()
                    },
                    concurrency: DEFAULT_REMOTE_CONCURRENCY,
                }),
                None,
                None,
            )
        };
        assert_eq!(bedrock(EmbeddingProtocol::Titan).request_size(), 1);
        assert_eq!(
            bedrock(EmbeddingProtocol::Cohere {
                input_type: animist::provider::bedrock::CohereInputType::SearchDocument,
            })
            .request_size(),
            EMBED_BATCH
        );
        let ollama = RemoteSpec::new(ollama_config("http://127.0.0.1:9/v1".into(), 8), None, None);
        assert_eq!(ollama.request_size(), EMBED_BATCH);
        assert_eq!(ollama.concurrency(), DEFAULT_REMOTE_CONCURRENCY);
    }

    /// A recording `run` for [`fan_out`], run through the executor: each
    /// call counts itself in flight for `plan(index).delay`, then answers
    /// `Ok(index)` — or `Err` when `plan(index).fail`.
    type TrackedRun = Box<dyn Fn(usize) -> Job<usize> + Send + Sync>;

    fn tracking_run(
        plan: impl Fn(usize) -> Reply + Send + Sync + 'static,
    ) -> (TrackedRun, Arc<InFlight>) {
        let in_flight = Arc::new(InFlight::default());
        let run = {
            let in_flight = Arc::clone(&in_flight);
            move |index| -> Job<usize> {
                let reply = plan(index);
                let in_flight = Arc::clone(&in_flight);
                Box::pin(async move {
                    let Reply { delay, fail } = reply;
                    let current = in_flight.current.fetch_add(1, Ordering::SeqCst) + 1;
                    in_flight.peak.fetch_max(current, Ordering::SeqCst);
                    tokio::time::sleep(delay).await;
                    in_flight.current.fetch_sub(1, Ordering::SeqCst);
                    in_flight.finished.fetch_add(1, Ordering::SeqCst);
                    if fail {
                        Err(EmbedFailure::Executor(ExecutorError::Stopped))
                    } else {
                        Ok(index)
                    }
                })
            }
        };
        (Box::new(run), in_flight)
    }

    fn run_fan_out(
        count: usize,
        concurrency: usize,
        run: TrackedRun,
    ) -> std::result::Result<Vec<usize>, EmbedFailure> {
        run_job(Box::pin(fan_out(count, concurrency, run)))
    }

    #[test]
    fn fan_out_bounds_in_flight_work_and_restores_order() {
        // Ten calls, three workers; earlier calls answer later, so results
        // arrive out of order.
        let (run, in_flight) = tracking_run(|index| Reply {
            delay: Duration::from_millis(20) * (10 - index) as u32,
            fail: false,
        });
        assert_eq!(
            run_fan_out(10, 3, run).unwrap(),
            (0..10).collect::<Vec<_>>()
        );
        assert_eq!(
            in_flight.peak.load(Ordering::SeqCst),
            3,
            "reached, never exceeded"
        );

        // Fewer calls than workers, none at all, and a zero bound (which
        // degrades to one worker) all work.
        let (run, in_flight) = tracking_run(|_| Reply::default());
        assert_eq!(run_fan_out(2, 8, run).unwrap(), vec![0, 1]);
        assert_eq!(in_flight.peak.load(Ordering::SeqCst), 2);
        assert!(
            run_fan_out(0, 8, tracking_run(|_| Reply::default()).0)
                .unwrap()
                .is_empty()
        );
        let (run, in_flight) = tracking_run(|_| Reply::default());
        assert_eq!(run_fan_out(3, 0, run).unwrap(), vec![0, 1, 2]);
        assert_eq!(in_flight.peak.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn fan_out_surfaces_the_first_failure_and_cancels_the_rest() {
        // Call 0 fails at once; the others would take 2 s each.
        let (run, in_flight) = tracking_run(|index| Reply {
            delay: if index == 0 {
                Duration::ZERO
            } else {
                Duration::from_secs(2)
            },
            fail: index == 0,
        });
        let failure = run_fan_out(10, 2, run).unwrap_err();
        assert!(
            matches!(failure, EmbedFailure::Executor(ExecutorError::Stopped)),
            "{failure:?}"
        );
        // The other worker's call was aborted mid-flight: nothing else finished.
        assert_eq!(in_flight.finished.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn fan_out_reports_a_panicking_call_and_the_executor_keeps_serving() {
        let run: TrackedRun = Box::new(|index| {
            Box::pin(async move {
                if index == 0 {
                    panic!("worker panicked");
                }
                Ok(index)
            })
        });
        let failure = run_fan_out(4, 2, run).unwrap_err();
        assert!(
            matches!(failure, EmbedFailure::Executor(ExecutorError::Panicked)),
            "{failure:?}"
        );
        assert_eq!(
            run_fan_out(3, 2, tracking_run(|_| Reply::default()).0).unwrap(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn bedrock_spec_resolves_offline_and_names_amazon_bedrock() {
        // Resolution touches no AWS API: the identity and width come from the
        // configuration, and the credential chain only runs on load.
        let mut config = Config::default();
        config.index.embedding.remote =
            Some(RemoteEmbeddingConfig::Bedrock(RemoteProviderConfig {
                model: "amazon.titan-embed-text-v2:0".into(),
                dimensions: 1024,
                client: animist::provider::bedrock::BedrockConfig {
                    region: Some("us-east-1".into()),
                    ..Default::default()
                },
                concurrency: DEFAULT_REMOTE_CONCURRENCY,
            }));
        config.validate().unwrap();
        let spec = ProviderSpec::from_config(&config, None).unwrap();
        assert_eq!(
            spec.model_id(),
            "animist/amazon-bedrock/amazon.titan-embed-text-v2:0:1024"
        );
        assert_eq!(spec.dimensions(), 1024);
        assert_eq!(spec.backend(), "amazon-bedrock");
        assert!(!spec.loads_model());
        assert_eq!(
            spec.identity().endpoint_hash,
            "",
            "the SDK's default endpoint is none"
        );
        let lazy = LazyAnimistProvider::from_config(&config, None).unwrap();
        assert_eq!(
            lazy.model_id(),
            "animist/amazon-bedrock/amazon.titan-embed-text-v2:0:1024"
        );
    }

    /// A spec over one remote selection, validated, the way the CLI builds it.
    fn remote_spec(remote: RemoteEmbeddingConfig) -> ProviderSpec {
        let mut config = Config::default();
        config.index.embedding.remote = Some(remote);
        config.validate().unwrap();
        ProviderSpec::from_config(&config, None).unwrap()
    }

    fn llama_cpp(url: &str, api_key: Option<&str>, api_key_env: Option<&str>) -> ProviderSpec {
        use animist::provider::llama_cpp::LlamaCppConfig;
        remote_spec(RemoteEmbeddingConfig::LlamaCpp(RemoteProviderConfig {
            model: "tiny".into(),
            dimensions: 2,
            client: LlamaCppConfig {
                base_url: url.to_string(),
                api_key: api_key.map(str::to_string),
                api_key_env: api_key_env.map(str::to_string),
                catalog: None,
            },
            concurrency: DEFAULT_REMOTE_CONCURRENCY,
        }))
    }

    fn bedrock(endpoint_url: Option<&str>, profile: Option<&str>) -> ProviderSpec {
        remote_spec(RemoteEmbeddingConfig::Bedrock(RemoteProviderConfig {
            model: "amazon.titan-embed-text-v2:0".into(),
            dimensions: 1024,
            client: animist::provider::bedrock::BedrockConfig {
                endpoint_url: endpoint_url.map(str::to_string),
                profile: profile.map(str::to_string),
                ..Default::default()
            },
            concurrency: DEFAULT_REMOTE_CONCURRENCY,
        }))
    }

    #[test]
    fn remote_identity_hashes_the_endpoint_and_leaves_credentials_out() {
        let here = remote_spec(ollama_config("http://127.0.0.1:11434/v1".into(), 2));
        let there = remote_spec(ollama_config("http://127.0.0.1:11435/v1".into(), 2));
        assert_ne!(
            here.model_id(),
            there.model_id(),
            "another endpoint is another model"
        );
        assert_ne!(
            here.identity().endpoint_hash,
            there.identity().endpoint_hash
        );
        assert_eq!(model_part(&here.model_id()), "animist/ollama/tiny:2");
        assert_eq!(here.identity().endpoint_hash.len(), 16);
        assert_eq!(here.identity().revision, "");
        assert!(
            !here.model_id().contains("127.0.0.1"),
            "the endpoint is hashed: {}",
            here.model_id()
        );

        // Credentials take no part: an explicit key, a key env var, a password
        // in the URL, or an AWS profile.
        let bare = llama_cpp("http://127.0.0.1:11434/v1", None, None).identity();
        assert_eq!(bare.endpoint_hash, here.identity().endpoint_hash);
        assert_eq!(
            llama_cpp("http://127.0.0.1:11434/v1", Some("sk-secret"), None).identity(),
            bare
        );
        assert_eq!(
            llama_cpp("http://127.0.0.1:11434/v1", None, Some("LLAMA_KEY")).identity(),
            bare
        );
        let with_user = llama_cpp("http://alice:sk-secret@127.0.0.1:11434/v1", None, None);
        assert_eq!(with_user.identity(), bare, "userinfo is not the endpoint");
        assert!(!with_user.model_id().contains("sk-secret"));
        assert_eq!(
            llama_cpp("http://alice@127.0.0.1:11434/v1", None, None).identity(),
            bare,
            "a bare user is userinfo too"
        );
        assert_ne!(
            llama_cpp("http://127.0.0.1:11434/v1/@scope", None, None).identity(),
            bare,
            "an `@` past the authority is part of the endpoint"
        );
        assert_ne!(
            llama_cpp("http://127.0.0.1:11434/v2", None, None).identity(),
            bare
        );

        let default = bedrock(None, None).identity();
        assert_eq!(default.endpoint_hash, "");
        assert_eq!(bedrock(None, Some("prod")).identity(), default);
        assert_ne!(
            bedrock(Some("http://127.0.0.1:8000"), None).identity(),
            default
        );

        // No scheme, no exception: validation lets such an endpoint through,
        // and the printed id must not carry a digest of the password.
        let schemeless = llama_cpp("alice:hunter2@127.0.0.1:11434/v1", None, None);
        assert_eq!(
            schemeless.identity().endpoint_hash,
            llama_cpp("127.0.0.1:11434/v1", None, None)
                .identity()
                .endpoint_hash,
            "userinfo goes before the host with or without a scheme"
        );
    }

    #[test]
    fn strip_userinfo_keeps_the_authority_boundary_with_or_without_a_scheme() {
        for (endpoint, stripped) in [
            ("http://u:p@h:1/v?q#f", "http://h:1/v?q#f"),
            ("u:p@h:1/v?q#f", "h:1/v?q#f"),
            ("u@h", "h"),
            ("http://h:1/v/u@scope", "http://h:1/v/u@scope"),
            ("h:1/v/u@scope", "h:1/v/u@scope"),
            ("http://u:p@h?q=u@scope", "http://h?q=u@scope"),
            ("http://@h", "http://@h"),
            ("http://h:1", "http://h:1"),
            ("", ""),
        ] {
            assert_eq!(strip_userinfo(endpoint), stripped, "{endpoint}");
        }
    }

    fn bedrock_cohere(input_type: CohereInputType) -> ProviderSpec {
        remote_spec(RemoteEmbeddingConfig::Bedrock(RemoteProviderConfig {
            model: "cohere.embed-english-v3".into(),
            dimensions: 1024,
            client: animist::provider::bedrock::BedrockConfig {
                embedding_protocol: EmbeddingProtocol::Cohere { input_type },
                ..Default::default()
            },
            concurrency: DEFAULT_REMOTE_CONCURRENCY,
        }))
    }

    #[test]
    fn bedrock_cohere_input_type_moves_the_identity() {
        // Cohere embeds each input type in its own space and sends it on
        // every request, so a change must read as a model change: otherwise
        // `reconcile` keeps the old vectors and embeds new documents in the
        // other space.
        let documents = bedrock_cohere(CohereInputType::SearchDocument);
        assert_eq!(
            documents.model_id(),
            "animist/amazon-bedrock/cohere.embed-english-v3:1024:cohere-search_document",
            "spelled as configured"
        );
        assert_eq!(documents.identity().endpoint_hash, "");
        assert_eq!(documents.backend(), "amazon-bedrock");
        for other in [
            CohereInputType::SearchQuery,
            CohereInputType::Classification,
            CohereInputType::Clustering,
        ] {
            let other = bedrock_cohere(other);
            assert_ne!(other.model_id(), documents.model_id());
        }
        // Titan takes no input type: its id stays as it was.
        assert_eq!(
            bedrock(None, None).model_id(),
            "animist/amazon-bedrock/amazon.titan-embed-text-v2:0:1024"
        );
    }

    #[test]
    fn document_prefix_moves_the_identity_and_the_query_prefix_does_not() {
        // The bug this closes: `reconcile` compares model ids, so a prefix
        // that changes vectors must change the id with them.
        let remote = |query_prefix: Option<&str>, document_prefix: Option<&str>| {
            let mut config = Config::default();
            config.index.embedding.remote =
                Some(ollama_config("http://127.0.0.1:11434/v1".into(), 2));
            config.index.embedding.query_prefix = query_prefix.map(str::to_string);
            config.index.embedding.document_prefix = document_prefix.map(str::to_string);
            config.validate().unwrap();
            ProviderSpec::from_config(&config, None).unwrap()
        };
        let bare = remote(None, None);
        assert_eq!(model_part(&bare.model_id()), "animist/ollama/tiny:2");
        assert_eq!(bare.identity().document_prefix, "");
        let prefixed = remote(None, Some("search_document: "));
        assert_ne!(prefixed.model_id(), bare.model_id());
        assert_eq!(prefixed.identity().document_prefix, "search_document: ");
        assert_ne!(
            remote(None, Some("passage: ")).model_id(),
            prefixed.model_id()
        );
        assert_eq!(
            remote(Some("search_query: "), None).model_id(),
            bare.model_id(),
            "the query prefix changes no document vector"
        );
        assert_eq!(
            LazyAnimistProvider::from_config(
                &Config {
                    index: crate::config::IndexConfig {
                        embedding: crate::config::EmbeddingConfig {
                            remote: Some(ollama_config("http://127.0.0.1:11434/v1".into(), 2)),
                            document_prefix: Some("search_document: ".into()),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    ..Default::default()
                },
                None
            )
            .unwrap()
            .model_id(),
            prefixed.model_id(),
            "the provider reports the same id as its spec"
        );

        // Custom entries take the document prefix too; presets never do.
        let custom = |document_prefix: Option<&str>| {
            let mut config = Config::default();
            config
                .index
                .embedding
                .tract
                .models
                .insert("mine".into(), custom_entry());
            config.index.embedding.document_prefix = document_prefix.map(str::to_string);
            config.index.model = Some("mine".into());
            config.validate().unwrap();
            ProviderSpec::from_config(&config, None).unwrap()
        };
        let bare = custom(None);
        assert_eq!(bare.model_id(), custom_model_id("mine", &custom_entry()));
        let prefixed = custom(Some("d: "));
        assert_ne!(prefixed.model_id(), bare.model_id());
        assert_eq!(prefixed.identity().document_prefix, "d: ");
        assert_eq!(model_part(&prefixed.model_id()), bare.model_id());
    }

    #[test]
    fn remote_credentials_are_read_at_load_not_before() {
        // `synthetic` requires a key: the spec resolves without it, the load fails.
        let mut config = Config::default();
        config.index.embedding.remote =
            Some(RemoteEmbeddingConfig::Synthetic(RemoteProviderConfig {
                model: "model".into(),
                dimensions: 3,
                client: animist::provider::synthetic::SyntheticConfig {
                    api_key: None,
                    api_key_env: "ARGOSY_TEST_UNSET_SYNTHETIC_KEY".into(),
                    base_url: "http://127.0.0.1:9/v1".into(),
                    max_output_tokens: 8192,
                },
                concurrency: DEFAULT_REMOTE_CONCURRENCY,
            }));
        let spec = ProviderSpec::from_config(&config, None).unwrap();
        assert_eq!(model_part(&spec.model_id()), "animist/synthetic/model:3");
        let lazy = LazyAnimistProvider::new(spec);
        assert_eq!(model_part(lazy.model_id()), "animist/synthetic/model:3");
        let err = lazy.embed(&["one".to_string()]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("ARGOSY_TEST_UNSET_SYNTHETIC_KEY"), "{msg}");
        assert!(!msg.contains("index build"), "no download hint: {msg}");
    }

    #[test]
    fn run_job_serves_concurrent_callers_and_maps_executor_failures() {
        let handles: Vec<_> = (0..8)
            .map(|n| {
                std::thread::spawn(move || {
                    // Jobs carry their own output type, like client construction does.
                    let job: Job<f32> = Box::pin(async move { Ok(n as f32) });
                    run_job(job).unwrap()
                })
            })
            .collect();
        for (n, handle) in handles.into_iter().enumerate() {
            assert_eq!(handle.join().unwrap(), n as f32);
        }

        // A panicking job is reported (the test's stderr shows its panic), and
        // the executor keeps serving.
        let job: Job<()> = Box::pin(async move { panic!("boom") });
        let failure = run_job(job).unwrap_err();
        assert!(
            matches!(failure, EmbedFailure::Executor(ExecutorError::Panicked)),
            "{failure:?}"
        );
        let job: Job<()> = Box::pin(async move { Ok(()) });
        assert!(run_job(job).is_ok(), "the thread survives a panicking job");

        // An executor-level failure reads as an embedding error with the
        // executor's actionable text.
        let err = embedding_failed(EmbedFailure::Executor(ExecutorError::Stopped));
        assert!(err.to_string().contains("executor thread stopped"), "{err}");
    }

    #[test]
    fn l2_normalize_leaves_zero_and_rescales_the_rest() {
        let mut vector = vec![3.0, 4.0];
        l2_normalize(&mut vector);
        assert!((vector[0] - 0.6).abs() < 1e-6 && (vector[1] - 0.8).abs() < 1e-6);
        let mut zero = vec![0.0, 0.0];
        l2_normalize(&mut zero);
        assert_eq!(zero, vec![0.0, 0.0]);
    }

    #[test]
    fn registry_load_failures_carry_the_download_hint() {
        let mut config = Config::default();
        // A cache path that cannot exist: the failure surfaces with the hint,
        // before any network is touched.
        config.index.embedding.remote = None;
        let file = tempfile::NamedTempFile::new().unwrap();
        let cache = file.path().join("embeddings");
        let spec = ProviderSpec::from_config(&config, Some(cache)).unwrap();
        let err = LazyAnimistProvider::new(spec)
            .embed(&["borrow checker basics".to_string()])
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("run `argosy index build` once while online"),
            "{msg}"
        );
    }

    /// Needs network on a cold model cache, so it never runs in default `cargo test`.
    #[test]
    #[ignore = "downloads the model weights; run with --ignored"]
    fn default_model_embeds_384_dims_and_reports_a_stable_identity() {
        let a =
            AnimistProvider::load(&ProviderSpec::from_config(&Config::default(), None).unwrap())
                .unwrap();
        let b =
            AnimistProvider::load(&ProviderSpec::from_config(&Config::default(), None).unwrap())
                .unwrap();
        assert_eq!(
            a.model_id(),
            b.model_id(),
            "IDX-5: two instances of the same model report identical ids"
        );
        assert_eq!(a.dimensions(), 384);

        let vectors = a.embed(&["borrow checker basics".to_string()]).unwrap();
        assert_eq!(vectors.len(), 1);
        assert_eq!(vectors[0].len(), 384);
        // Unit L2 norm: the downstream cosine search assumes it.
        let norm: f32 = vectors[0].iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!(
            (norm - 1.0).abs() < 1e-3,
            "expected a unit vector, got {norm}"
        );
    }

    /// Same contract as above for the BGE entry (network on a cold cache).
    #[test]
    #[ignore = "downloads the model weights; run with --ignored"]
    fn bge_small_embeds_384_dims_and_reports_a_stable_identity() {
        let mut config = Config::default();
        config.index.model = Some("bge-small-en-v1.5".into());
        let provider =
            AnimistProvider::load(&ProviderSpec::from_config(&config, None).unwrap()).unwrap();
        assert_eq!(provider.dimensions(), 384);
        assert!(provider.model_id().contains("bge-small-en-v1.5"));

        let vectors = provider
            .embed(&["borrow checker basics".to_string()])
            .unwrap();
        assert_eq!(vectors.len(), 1);
        assert_eq!(vectors[0].len(), 384);
        let norm: f32 = vectors[0].iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!(
            (norm - 1.0).abs() < 1e-3,
            "expected a unit vector, got {norm}"
        );
    }
}
