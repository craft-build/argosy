//! User-level configuration, loaded from `~/.config/argosy` (BarkML).
//!
//! A key set in more than one file is a collision, never a silent override.
//!
//! ```bml
//! output {
//!     quiet = false
//!     json = false
//! }
//! paths {
//!     embed_cache_dir = "~/.cache/argosy-embeddings"
//! }
//! pull {
//!     default_global = false
//! }
//! index {
//!     # Local registry preset (unchanged key); must be unset with `embedding.remote`.
//!     model = "all-minilm-l6-v2"
//!     embedding {
//!         # animist TractConfig: runtime = auto | cpu | metal | cuda
//!         tract { runtime = "auto" }
//!         # Custom local ONNX entries, selected through `index.model = "mine"`
//!         # (animist-typed integers need their suffix, e.g. `256u32`):
//!         # tract { models_dir = "~/models"
//!         #         models { "mine" { onnx = "m.onnx"  tokenizer = "tok.json"
//!         #                              pooling = "cls"  max_sequence_length = 256u32 } } }
//!         # A remote OpenAI-compatible `/embeddings` server replaces the local
//!         # backend; plain integers are fine in argosy's own fields:
//!         # remote { ollama { model = "nomic-embed-text"  dimensions = 768
//!         #                  client { base_url = "http://127.0.0.1:11434/v1" } } }
//!         # remote { llama_cpp { model = "bge-m3"  dimensions = 1024
//!         #                  client { base_url = "http://host:9931/v1"  api_key_env = "LLAMA_API_KEY" } } }
//!         # remote { bedrock { model = "amazon.titan-embed-text-v2:0"  dimensions = 1024
//!         #                client { region = "us-east-1"  profile = "work"
//!         #                         embedding_protocol = "titan" } } }
//!         # Remote requests kept in flight per embed call (default 8, min 1);
//!         # lower it if the provider throttles: concurrency = 4
//!         # Optional prefixes for custom or remote models (registry presets carry their own):
//!         # query_prefix = "search_query: "
//!         # document_prefix = "search_document: "
//!     }
//!     # "hybrid" or "lexical": BM25-only, zero model download
//!     search_mode = "hybrid"
//!     default_k = 5
//!     mcp_default_k = 8
//!     chunk_max_tokens = 220
//! }
//! package {
//!     format = "dir"        // or "tar.gz"
//!     include_index = false
//! }
//! catalog {
//!     redact_home = false
//! }
//! code_tools {
//!     allow_external_paths = false
//! }
//! mcp {
//!     // Comma-separated subset of knowledge, review, code; unset = all.
//!     toolsets = "knowledge,review"
//! }
//! session {
//!     project_ttl_secs = 1800
//!     project_max = 8
//!     review_ttl_secs = 7200
//!     review_max = 16
//! }
//! trust {
//!     // Per-import max tier; an import with no entry is capped at "unverified".
//!     "acme-shared" = "machine-confirmed"
//! }
//! decision {
//!     enabled = false                    // Jev-compatible endpoint, off by default
//!     provider = "laya-serve"            // or "jev" for a hosted/other endpoint
//!     endpoint = "http://127.0.0.1:8000"
//!     api_key_env = "LAYA_API_KEY"       // name of an env var, never the secret
//!     timeout_ms = 3000
//!     model = "english"                  // optional passthrough
//!     max_input_tokens = 512             // trim over-budget requests (estimated)
//!     # Or decide in-process on a tract model; the endpoint keys above
//!     # are then ignored and `model` names the model: a built-in preset
//!     # (fetched once by `argosy models pull laya`, ~1.7 GB; `tract` is
//!     # then optional and only its `runtime` is read) —
//!     # provider = "tract"  model = "laya"
//!     # tract { runtime = "auto" }
//!     # — or a `decision_models` entry you exported:
//!     # tract { models_dir = "~/models"  runtime = "auto"
//!     #         decision_models { "mine" { artifact = "laya-onnx"
//!     #                                   tokenizer = "laya-onnx/tokenizer.json" } } }
//! }
//! ```

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use barkml::{Loader, StandardLoader};
use serde::{Deserialize, Deserializer, Serialize};
use snafu::ResultExt;

#[cfg(feature = "decision-tract")]
use crate::decision::preset::{self, Preset};
#[cfg(feature = "default-index")]
use animist::provider::bedrock::{CohereInputType, EmbeddingProtocol};
#[cfg(feature = "decision-tract")]
use animist::provider::tract::TractRuntime;

/// Deserializes a `usize` from any BarkML integer: plain literals lex as
/// signed (`5`), suffixed ones as unsigned (`5u64`).
fn flex_uint<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<usize, D::Error> {
    struct V;
    impl serde::de::Visitor<'_> for V {
        type Value = usize;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a non-negative integer")
        }
        fn visit_i64<E: serde::de::Error>(self, n: i64) -> std::result::Result<usize, E> {
            usize::try_from(n).map_err(|_| E::custom("must be a non-negative integer"))
        }
        fn visit_u64<E: serde::de::Error>(self, n: u64) -> std::result::Result<usize, E> {
            usize::try_from(n).map_err(|_| E::custom("must be a non-negative integer"))
        }
    }
    deserializer.deserialize_any(V)
}

use crate::error::{ConfigSnafu, Result};
use crate::trust::{TrustPolicy, TrustTier};

/// The user-level configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Default output behavior of the CLI.
    pub output: OutputConfig,
    /// Filesystem locations argosy uses.
    pub paths: PathsConfig,
    /// Defaults for `argosy pull`.
    pub pull: PullConfig,
    /// Defaults for indexing and search.
    pub index: IndexConfig,
    /// Defaults for `argosy package`.
    pub package: PackageConfig,
    /// Defaults for `argosy catalog`.
    pub catalog: CatalogConfig,
    /// Defaults for the code-intelligence tools.
    pub code_tools: CodeToolsConfig,
    /// Defaults for the MCP server (`argosy mcp`).
    pub mcp: McpConfig,
    /// Session-cache bounds for MCP project and review sessions.
    pub session: SessionConfig,
    /// Per-import maximum OKF trust tiers (see [`TrustPolicy`]).
    pub trust: HashMap<String, TrustTier>,
    /// Defaults for the optional decision layer: a Jev-compatible endpoint
    /// or an in-process tract model.
    pub decision: DecisionConfig,
}

/// Output defaults for the CLI (`--quiet` / `--json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    /// Suppress non-error human output by default.
    pub quiet: bool,
    /// Emit machine-readable JSON on stdout by default.
    pub json: bool,
}

/// Filesystem locations argosy uses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PathsConfig {
    /// Where the embedding model weights are cached; same effect as
    /// `$ARGOSY_EMBED_CACHE_DIR`.
    pub embed_cache_dir: Option<PathBuf>,
    /// Whether the configuration names `paths.index_db_name`. The key has
    /// had no effect since the index moved into the store; it is accepted,
    /// whatever its value, so an existing configuration still loads, and
    /// [`Config::warnings`] says so.
    #[serde(
        rename = "index_db_name",
        default,
        skip_serializing,
        deserialize_with = "present"
    )]
    index_db_name: bool,
}

/// Records that a key is present without reading its value.
fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer)?;
    Ok(true)
}

/// Defaults for `argosy pull`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PullConfig {
    /// Install into the user-wide global store instead of the project's.
    pub default_global: bool,
}

/// Defaults for indexing and search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IndexConfig {
    /// The embedding model for semantic indexing, by registry name
    /// (e.g. `"all-minilm-l6-v2"`) or by key of
    /// [`EmbeddingConfig::tract`]'s custom `models`.
    ///
    /// Changing it invalidates existing indexes: the next `index build`
    /// performs a full rebuild. Must be unset when
    /// [`EmbeddingConfig::remote`] selects a remote server.
    pub model: Option<String>,
    /// How passages and queries are embedded; see [`EmbeddingConfig`].
    pub embedding: EmbeddingConfig,
    /// How `search` ranks; see [`SearchModeConfig`].
    pub search_mode: SearchModeConfig,
    /// Default hit count for `argosy index query`.
    #[serde(deserialize_with = "flex_uint")]
    pub default_k: usize,
    /// Default hit count for the MCP `search`/`search_rules` tools.
    #[serde(deserialize_with = "flex_uint")]
    pub mcp_default_k: usize,
    /// Token budget for one embedded passage.
    ///
    /// Changing it re-chunks and re-embeds affected concepts on the next
    /// reconcile.
    #[serde(deserialize_with = "flex_uint")]
    pub chunk_max_tokens: usize,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            model: None,
            embedding: EmbeddingConfig::default(),
            search_mode: SearchModeConfig::Hybrid,
            default_k: 5,
            mcp_default_k: 8,
            chunk_max_tokens: crate::index::chunk::DEFAULT_MAX_TOKENS,
        }
    }
}

/// `index.embedding`: how passages and queries are embedded.
///
/// The local backend is the default; `remote` swaps it for an
/// OpenAI-compatible `/embeddings` server. Both sides record a model identity
/// in the index, so switching between them (or between remote models) is an
/// ordinary identity-mismatch full rebuild.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmbeddingConfig {
    /// The local in-process backend: animist's `TractConfig` verbatim
    /// (`runtime`, `models_dir`, custom `models` entries).
    ///
    /// Integer fields inside custom entries are animist-typed, so BarkML
    /// needs a suffix (`max_sequence_length = 256u32`).
    #[cfg(feature = "default-index")]
    pub tract: animist::provider::tract::TractConfig,
    /// A remote embedding server; unset uses the local backend. Externally
    /// tagged in BarkML: `remote { ollama { … } }`. Providers: `ollama`,
    /// `llama_cpp`, `omlx`, `synthetic`, `bedrock`.
    #[cfg(feature = "default-index")]
    pub remote: Option<RemoteEmbeddingConfig>,
    /// Text prepended to query-side input for custom or remote models
    /// (e.g. `"search_query: "`); registry presets carry their own instruction.
    pub query_prefix: Option<String>,
    /// Text prepended to passages for custom or remote models
    /// (e.g. `"search_document: "`); registry presets embed passages bare.
    pub document_prefix: Option<String>,
}

/// `index.embedding.remote`: which embedding server to call — an
/// OpenAI-compatible `/v1/embeddings` host or AWS Bedrock — wrapping the
/// reused animist provider config (`client`) verbatim.
#[cfg(feature = "default-index")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteEmbeddingConfig {
    /// llama.cpp's server (also any generic `/v1/embeddings` host with
    /// optional bearer auth); `client` is animist's `LlamaCppConfig`.
    LlamaCpp(RemoteProviderConfig<animist::provider::llama_cpp::LlamaCppConfig>),
    /// Ollama's OpenAI-compatible surface; `client` is animist's `OllamaConfig`.
    Ollama(RemoteProviderConfig<animist::provider::ollama::OllamaConfig>),
    /// oMLX with optional bearer auth; `client` is animist's `OmlxConfig`.
    Omlx(RemoteProviderConfig<animist::provider::omlx::OmlxConfig>),
    /// Synthetic's hosted API; `client` is animist's `SyntheticConfig`.
    Synthetic(RemoteProviderConfig<animist::provider::synthetic::SyntheticConfig>),
    /// AWS Bedrock `InvokeModel` embeddings (Titan by default, Cohere via
    /// `client.embedding_protocol`); `client` is animist's `BedrockConfig`.
    /// Credentials come from the AWS default chain at load time.
    Bedrock(RemoteProviderConfig<animist::provider::bedrock::BedrockConfig>),
}

#[cfg(feature = "default-index")]
impl RemoteEmbeddingConfig {
    /// The provider's stable name, spelled as animist reports it.
    pub fn provider_name(&self) -> &'static str {
        match self {
            RemoteEmbeddingConfig::LlamaCpp(_) => "llama-cpp",
            RemoteEmbeddingConfig::Ollama(_) => "ollama",
            RemoteEmbeddingConfig::Omlx(_) => "omlx",
            RemoteEmbeddingConfig::Synthetic(_) => "synthetic",
            RemoteEmbeddingConfig::Bedrock(_) => "amazon-bedrock",
        }
    }

    /// The wire model id sent to the server.
    pub fn model(&self) -> &str {
        match self {
            RemoteEmbeddingConfig::LlamaCpp(remote) => &remote.model,
            RemoteEmbeddingConfig::Ollama(remote) => &remote.model,
            RemoteEmbeddingConfig::Omlx(remote) => &remote.model,
            RemoteEmbeddingConfig::Synthetic(remote) => &remote.model,
            RemoteEmbeddingConfig::Bedrock(remote) => &remote.model,
        }
    }

    /// The pinned output width every vector is validated against.
    pub fn dimensions(&self) -> usize {
        match self {
            RemoteEmbeddingConfig::LlamaCpp(remote) => remote.dimensions,
            RemoteEmbeddingConfig::Ollama(remote) => remote.dimensions,
            RemoteEmbeddingConfig::Omlx(remote) => remote.dimensions,
            RemoteEmbeddingConfig::Synthetic(remote) => remote.dimensions,
            RemoteEmbeddingConfig::Bedrock(remote) => remote.dimensions,
        }
    }

    /// The endpoint the server is asked at, as configured: `client.base_url`
    /// for the HTTP providers, Bedrock's optional `endpoint_url` (`None` is
    /// the SDK's region default). Part of the model identity, as a hash.
    pub fn endpoint(&self) -> Option<&str> {
        match self {
            RemoteEmbeddingConfig::LlamaCpp(remote) => Some(&remote.client.base_url),
            RemoteEmbeddingConfig::Ollama(remote) => Some(&remote.client.base_url),
            RemoteEmbeddingConfig::Omlx(remote) => Some(&remote.client.base_url),
            RemoteEmbeddingConfig::Synthetic(remote) => Some(&remote.client.base_url),
            RemoteEmbeddingConfig::Bedrock(remote) => remote.client.endpoint_url.as_deref(),
        }
    }

    /// The input type Bedrock's Cohere protocol asks for, spelled as
    /// configured (`search_document`): it prefixes task-specific tokens to
    /// every text, so it selects the vector space and belongs to the model
    /// identity. `None` for Titan and every other selection.
    pub fn cohere_input_type(&self) -> Option<&'static str> {
        match self {
            RemoteEmbeddingConfig::Bedrock(remote) => match &remote.client.embedding_protocol {
                EmbeddingProtocol::Cohere { input_type } => Some(match input_type {
                    CohereInputType::SearchDocument => "search_document",
                    CohereInputType::SearchQuery => "search_query",
                    CohereInputType::Classification => "classification",
                    CohereInputType::Clustering => "clustering",
                }),
                EmbeddingProtocol::Titan => None,
            },
            _ => None,
        }
    }

    /// Remote requests kept in flight per embed call.
    pub fn concurrency(&self) -> usize {
        match self {
            RemoteEmbeddingConfig::LlamaCpp(remote) => remote.concurrency,
            RemoteEmbeddingConfig::Ollama(remote) => remote.concurrency,
            RemoteEmbeddingConfig::Omlx(remote) => remote.concurrency,
            RemoteEmbeddingConfig::Synthetic(remote) => remote.concurrency,
            RemoteEmbeddingConfig::Bedrock(remote) => remote.concurrency,
        }
    }
}

/// Default [`RemoteProviderConfig::concurrency`]: fast enough to hide
/// per-request latency, modest enough not to trip hosted-API throttling.
pub const DEFAULT_REMOTE_CONCURRENCY: usize = 8;

fn default_remote_concurrency() -> usize {
    DEFAULT_REMOTE_CONCURRENCY
}

/// Model selection for one remote provider plus the reused animist provider
/// config under `client`.
///
/// `Debug` prints the model and width only: the client config may hold an
/// `api_key`, which animist also keeps out of its own `Debug`/`Serialize`.
#[cfg(feature = "default-index")]
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteProviderConfig<C> {
    /// The wire model id sent to the server.
    pub model: String,
    /// The pinned output width; the server's vectors are validated against it.
    #[serde(deserialize_with = "flex_uint")]
    pub dimensions: usize,
    /// The animist provider config (base URL, credentials, catalog), verbatim.
    #[serde(default)]
    pub client: C,
    /// Requests kept in flight per embed call (at least 1). One request
    /// carries a batch of texts, except Bedrock's Titan dialect, which sends
    /// one text per request and relies on this for throughput.
    #[serde(default = "default_remote_concurrency", deserialize_with = "flex_uint")]
    pub concurrency: usize,
}

#[cfg(feature = "default-index")]
impl<C> std::fmt::Debug for RemoteProviderConfig<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteProviderConfig")
            .field("model", &self.model)
            .field("dimensions", &self.dimensions)
            .finish_non_exhaustive()
    }
}

/// The `index.search_mode` selector: how search ranks.
///
/// Switching between modes invalidates existing indexes, forcing a full
/// rebuild.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchModeConfig {
    /// Hybrid retrieval: BM25 fused with vector similarity; the default.
    /// (`"Hybrid"` is accepted as a legacy alias of the documented `"hybrid"`.)
    #[default]
    #[serde(rename = "hybrid", alias = "Hybrid")]
    Hybrid,
    /// Lexical-only retrieval: BM25 alone, no embedding model is ever
    /// downloaded.
    #[serde(rename = "lexical")]
    Lexical,
}

/// Defaults for `argosy package`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PackageConfig {
    /// The default artifact format: `"dir"` or `"tar.gz"`.
    pub format: PackageFormatConfig,
    /// No effect: the index is kept in the store, outside the bundle, since
    /// the cutover. Accepted so an existing configuration still loads, and
    /// warned about; removed in a coming release.
    pub include_index: bool,
}

impl Default for PackageConfig {
    fn default() -> Self {
        Self {
            format: PackageFormatConfig::Dir,
            include_index: false,
        }
    }
}

/// Defaults for `argosy catalog`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CatalogConfig {
    /// Rewrite home-directory path prefixes as `~` in generated catalogs.
    pub redact_home: bool,
}

/// Defaults for the code-intelligence tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodeToolsConfig {
    /// Let the code tools resolve absolute paths outside the workspace
    /// directory the server was spawned in.
    ///
    /// Off by default so a confused or injected caller cannot read — or,
    /// through `astgrep apply` and `conflicts resolve`, write — files
    /// outside the workspace.
    pub allow_external_paths: bool,
}

/// Defaults for the MCP server (`argosy mcp`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// Toolsets the server advertises: a comma-separated subset of
    /// `knowledge`, `review`, and `code`. Unset means every toolset
    /// this build compiled in.
    ///
    /// The `--toolsets` CLI flag overrides this value.
    pub toolsets: Option<String>,
}

impl McpConfig {
    /// The configured toolset names, split and trimmed; `None` when
    /// unset. Empty segments survive so [`crate::mcp::Toolsets::from_names`]
    /// rejects them.
    pub fn toolsets_names(&self) -> Option<Vec<String>> {
        self.toolsets
            .as_deref()
            .map(|spec| spec.split(',').map(str::trim).map(str::to_string).collect())
    }
}

/// Session-cache bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionConfig {
    /// Project-session idle TTL, in seconds.
    #[serde(deserialize_with = "flex_uint")]
    pub project_ttl_secs: usize,
    /// Maximum cached project sessions.
    #[serde(deserialize_with = "flex_uint")]
    pub project_max: usize,
    /// Review-session idle TTL, in seconds.
    #[serde(deserialize_with = "flex_uint")]
    pub review_ttl_secs: usize,
    /// Maximum review sessions.
    #[serde(deserialize_with = "flex_uint")]
    pub review_max: usize,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            project_ttl_secs: 1800,
            project_max: 8,
            review_ttl_secs: 7200,
            review_max: 16,
        }
    }
}

impl SessionConfig {
    /// The project-session idle TTL.
    pub fn project_ttl(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.project_ttl_secs as u64)
    }

    /// The review-session idle TTL.
    pub fn review_ttl(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.review_ttl_secs as u64)
    }
}

/// The optional decision layer: a Jev-compatible HTTP endpoint (the
/// default) or a local tract model run in-process (`provider = "tract"`).
///
/// When disabled, every decision-backed feature degrades to its non-decision behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecisionConfig {
    /// Enable the decision layer.
    pub enabled: bool,
    /// Which backend this configuration targets.
    pub provider: DecisionProviderConfig,
    /// Base URL of the endpoint; `None` uses the provider's default.
    /// Ignored for `provider = "tract"`.
    pub endpoint: Option<String>,
    /// Name of the environment variable holding the bearer token, never
    /// the secret itself. Ignored for `provider = "tract"`.
    pub api_key_env: Option<String>,
    /// Per-request timeout in milliseconds; endpoint providers only — a
    /// tract graph compiles and runs for as long as it takes.
    #[serde(deserialize_with = "flex_uint")]
    pub timeout_ms: usize,
    /// Checkpoint/model passthrough honored by servers that support it;
    /// for `provider = "tract"`, the model to run (required): a
    /// `decision.tract.decision_models` key or a built-in preset name such
    /// as `laya` (fetched by `argosy models pull laya`).
    pub model: Option<String>,
    /// Approximate input-token budget for one decision request.
    ///
    /// Over-budget requests are trimmed before sending; the estimate is a
    /// heuristic, not a tokenizer.
    #[serde(deserialize_with = "flex_uint")]
    pub max_input_tokens: usize,
    /// The in-process tract backend; required when `provider = "tract"`
    /// selects a `decision_models` entry. Optional for a built-in preset,
    /// whose artifact argosy fetches itself: then only `runtime` is read.
    #[cfg(feature = "decision-tract")]
    pub tract: Option<DecisionTractConfig>,
}

impl Default for DecisionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: DecisionProviderConfig::LayaServe,
            endpoint: None,
            api_key_env: None,
            timeout_ms: 3000,
            model: None,
            max_input_tokens: 512,
            #[cfg(feature = "decision-tract")]
            tract: None,
        }
    }
}

impl DecisionConfig {
    /// The base URL to call; `None` when neither config nor provider
    /// supplies one.
    pub fn endpoint(&self) -> Option<&str> {
        self.endpoint
            .as_deref()
            .or_else(|| self.provider.default_endpoint())
    }

    /// The environment variable name to read the bearer token from.
    pub fn api_key_env(&self) -> &str {
        self.api_key_env
            .as_deref()
            .unwrap_or_else(|| self.provider.default_api_key_env())
    }

    /// The per-request timeout (endpoint providers only).
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms as u64)
    }

    /// The tract runtime a preset runs and verifies on: `decision.tract.runtime`
    /// when configured, else `auto`. (`argosy models pull` uses it too.)
    #[cfg(feature = "decision-tract")]
    pub fn tract_runtime(&self) -> TractRuntime {
        self.tract
            .as_ref()
            .map_or(TractRuntime::Auto, |tract| tract.runtime)
    }

    /// Which tract model the configuration selects, from configuration
    /// alone: a `decision_models` key `model` names, or a built-in preset.
    ///
    /// [`Config::validate`] applies this to an enabled configuration, so a
    /// preset that has not been pulled yet is still a valid configuration.
    #[cfg(feature = "decision-tract")]
    pub(crate) fn tract_model(&self) -> Result<TractModel<'_>> {
        let tract = self.tract.as_ref();
        if tract.is_none() && self.model.is_none() {
            return Err(crate::error::Error::Validation {
                reason: format!(
                    "configuration: decision.tract is required when provider is tract, unless \
                 decision.model names a built-in preset (presets: {})",
                    Preset::listing()
                ),
            });
        }
        let configured = listing(
            tract
                .into_iter()
                .flat_map(|tract| tract.decision_models.keys()),
        );
        let Some(model) = self.model.as_deref() else {
            return Err(crate::error::Error::Validation {
                reason: format!(
                    "configuration: decision.model is required when provider is tract (selects a \
                 decision_models entry or a built-in preset; configured: {configured}; \
                 presets: {})",
                    Preset::listing()
                ),
            });
        };
        if let Some(tract) = tract
            && tract.decision_models.contains_key(model)
        {
            return Ok(TractModel::Configured { tract, model });
        }
        if let Ok(preset) = preset::Preset::from_name(model) {
            return Ok(TractModel::Preset {
                runtime: self.tract_runtime(),
                preset,
            });
        }
        Err(crate::error::Error::Validation {
            reason: format!(
                "configuration: decision.model `{model}` is not a decision.tract.decision_models \
                 entry (configured: {configured}; presets: {})",
                Preset::listing()
            ),
        })
    }

    /// The selection a `provider = "tract"` configuration names, with a
    /// preset resolved to its artifact on disk.
    ///
    /// [`Config::validate`] does not come here (cache state is not
    /// configuration); the provider's constructor does, so library callers
    /// get the same [`crate::error::Error::ModelNotDownloaded`] as the CLI.
    #[cfg(feature = "decision-tract")]
    pub(crate) fn tract_selection(&self) -> Result<TractSelection> {
        match self.tract_model()? {
            TractModel::Configured { tract, model } => Ok(TractSelection {
                tract: tract.clone(),
                model: model.to_string(),
            }),
            TractModel::Preset { runtime, preset } => {
                let cache = preset::cache_dir()?;
                Ok(TractSelection::preset(
                    &preset::resolve(&cache, preset)?,
                    preset,
                    runtime,
                ))
            }
        }
    }
}

/// The tract model a `provider = "tract"` configuration selects, resolved:
/// the tract block animist is configured from (holding the selected entry)
/// and the key animist knows that entry by.
#[cfg(feature = "decision-tract")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TractSelection {
    /// `decision.tract` as written for a configured entry; for a preset, a
    /// synthesized block holding the preset's artifact alone.
    pub(crate) tract: DecisionTractConfig,
    /// The selected entry's key in `tract.decision_models`.
    pub(crate) model: String,
}

#[cfg(feature = "decision-tract")]
impl TractSelection {
    /// The selection for a built-in preset's artifact directory: the entry
    /// alone, under the preset's name, with absolute paths (no `models_dir`).
    pub(crate) fn preset(artifact: &Path, preset: Preset, runtime: TractRuntime) -> Self {
        let mut decision_models = std::collections::BTreeMap::new();
        decision_models.insert(
            preset.name().to_string(),
            TractDecisionModelConfig {
                artifact: artifact.to_path_buf(),
                tokenizer: artifact.join(preset.tokenizer()),
            },
        );
        Self {
            tract: DecisionTractConfig {
                models_dir: None,
                runtime,
                decision_models,
            },
            model: preset.name().to_string(),
        }
    }
}

/// How a `provider = "tract"` configuration names its model: configuration
/// alone, nothing on disk. [`Config::validate`] accepts a preset it has
/// never pulled; the provider constructor is where the cache is consulted.
#[cfg(feature = "decision-tract")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TractModel<'a> {
    /// A `decision.tract.decision_models` key.
    Configured {
        tract: &'a DecisionTractConfig,
        model: &'a str,
    },
    /// A built-in preset ([`crate::decision::preset`]), on the configured
    /// runtime.
    Preset {
        runtime: TractRuntime,
        preset: Preset,
    },
}

/// `decision.tract`: the in-process decision backend, mirroring
/// `index.embedding.tract`. argosy-owned rather than animist's `TractConfig`
/// so an embedding `models` map — never read here — cannot be configured.
#[cfg(feature = "decision-tract")]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecisionTractConfig {
    /// Base directory for relative `artifact`/`tokenizer` paths; `~`
    /// expands at load.
    pub models_dir: Option<PathBuf>,
    /// Execution backend handed to tract.
    pub runtime: animist::provider::tract::TractRuntime,
    /// Decision artifact entries, keyed by the `decision.model` that
    /// selects them: directories the user exported. Built-in presets need
    /// no entry — `decision.model` names them directly.
    pub decision_models: std::collections::BTreeMap<String, TractDecisionModelConfig>,
}

/// One `decision.tract.decision_models` entry: a directory holding
/// `readout.json` plus `model.onnx` (or `model.nnef.tgz`), and the
/// `tokenizer.json` its labels resolve with.
#[cfg(feature = "decision-tract")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TractDecisionModelConfig {
    /// Decision artifact directory; relative paths resolve against `models_dir`.
    pub artifact: PathBuf,
    /// Hugging Face `tokenizer.json` for the artifact.
    pub tokenizer: PathBuf,
}

/// Lists map keys for an error, or `none`.
#[cfg(feature = "decision-tract")]
fn listing<'a>(keys: impl Iterator<Item = &'a String>) -> String {
    let mut keys: Vec<&str> = keys.map(String::as_str).collect();
    keys.sort_unstable();
    if keys.is_empty() {
        "none".to_string()
    } else {
        keys.join(", ")
    }
}

/// The decision backends argosy knows a default for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DecisionProviderConfig {
    /// A local `laya-serve` HTTP server.
    #[default]
    LayaServe,
    /// Any other Jev-compatible endpoint; requires an explicit `endpoint`.
    Jev,
    /// A local decision model run in-process on tract; `decision.model`
    /// replaces the endpoint — a `decision.tract.decision_models` entry or
    /// a built-in preset.
    #[cfg(feature = "decision-tract")]
    Tract,
}

impl DecisionProviderConfig {
    /// The provider's default base URL, if it has one.
    fn default_endpoint(self) -> Option<&'static str> {
        match self {
            Self::LayaServe => Some("http://127.0.0.1:8000"),
            // No known default for the hosted Jev API.
            Self::Jev => None,
            // In-process: there is no endpoint.
            #[cfg(feature = "decision-tract")]
            Self::Tract => None,
        }
    }

    /// The provider's default API-key environment variable name; empty for
    /// the in-process backend, which reads no credentials.
    fn default_api_key_env(self) -> &'static str {
        match self {
            Self::LayaServe => "LAYA_API_KEY",
            Self::Jev => "JEV_API_KEY",
            #[cfg(feature = "decision-tract")]
            Self::Tract => "",
        }
    }
}

/// The configurable artifact format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PackageFormatConfig {
    /// A plain directory tree.
    #[default]
    Dir,
    /// A gzipped tar archive.
    #[serde(rename = "tar.gz")]
    TarGz,
}

/// The configuration search root: `$XDG_CONFIG_HOME/argosy`, falling
/// back to `~/.config/argosy` (`%USERPROFILE%\.config\argosy` on
/// Windows).
///
/// A sibling single file `argosy.bml` is also part of the search.
pub fn config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && !p.as_os_str().is_empty())
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".config"))
        })?;
    Some(base.join("argosy"))
}

impl Config {
    /// Loads the user configuration, or the all-defaults [`Config`] when none exists.
    pub fn load() -> Result<Self> {
        let dir = config_dir();
        Self::load_from(dir.as_deref())
    }

    /// [`Config::load`] against an explicit search root: the single file
    /// `<root>.bml`, then every `*.bml` under `<root>/`, in sorted name
    /// order.
    pub fn load_from(root: Option<&Path>) -> Result<Self> {
        let Some(root) = root else {
            return Ok(Self::default());
        };
        let mut loader = StandardLoader::default();
        let mut found = false;

        let single = root.with_extension("bml");
        if single.is_file() {
            loader.add_file(&single).context(ConfigSnafu)?;
            found = true;
        }

        if root.is_dir() {
            let mut files: Vec<PathBuf> = fs::read_dir(root)
                .map_err(|source| crate::error::Error::Io {
                    path: root.to_path_buf(),
                    source,
                })?
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_file()
                        && path
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("bml"))
                })
                .collect();
            files.sort();
            for file in files {
                loader.add_file(&file).context(ConfigSnafu)?;
                found = true;
            }
        }

        if !found {
            return Ok(Self::default());
        }
        let statement = loader.load().context(ConfigSnafu)?;
        let config = barkml::de::from_statement::<Self>(&statement).context(ConfigSnafu)?;
        config.validate()?;
        Ok(config)
    }

    /// Rejects values that would silently corrupt later operations.
    pub fn validate(&self) -> Result<()> {
        if self.index.default_k == 0 || self.index.mcp_default_k == 0 {
            return Err(crate::error::Error::Validation {
                reason: "configuration: index.default_k and index.mcp_default_k must be >= 1"
                    .to_string(),
            });
        }
        // The default embedder truncates at 256 tokens; a chunk budget above
        // that would silently re-introduce the unsearchable tail chunking is
        // meant to remove.
        if !(1..=256).contains(&self.index.chunk_max_tokens) {
            return Err(crate::error::Error::Validation {
                reason: "configuration: index.chunk_max_tokens must be between 1 and 256 \
                         (the default embedder's truncation limit)"
                    .to_string(),
            });
        }
        #[cfg(feature = "default-index")]
        self.validate_embedding()?;
        #[cfg(feature = "mcp")]
        if let Some(names) = self.mcp.toolsets_names() {
            crate::mcp::Toolsets::from_names(&names)?;
        }
        if self.session.project_ttl_secs == 0 || self.session.review_ttl_secs == 0 {
            return Err(crate::error::Error::Validation {
                reason: "configuration: session.project_ttl_secs and session.review_ttl_secs must be >= 1"
                    .to_string(),
            });
        }
        if self.session.project_max == 0 || self.session.review_max == 0 {
            return Err(crate::error::Error::Validation {
                reason: "configuration: session.project_max and session.review_max must be >= 1"
                    .to_string(),
            });
        }
        if self.decision.timeout_ms == 0 {
            return Err(crate::error::Error::Validation {
                reason: "configuration: decision.timeout_ms must be >= 1".to_string(),
            });
        }
        if self.decision.max_input_tokens == 0 {
            return Err(crate::error::Error::Validation {
                reason: "configuration: decision.max_input_tokens must be >= 1".to_string(),
            });
        }
        // The endpoint rules cover the HTTP providers; tract runs in-process
        // against artifacts on disk and has its own requirements instead —
        // configuration only, so a preset still to be pulled validates.
        #[cfg(feature = "decision-tract")]
        if self.decision.enabled && self.decision.provider == DecisionProviderConfig::Tract {
            self.decision.tract_model()?;
        }
        #[cfg(feature = "decision-tract")]
        let endpoint_backed = self.decision.provider != DecisionProviderConfig::Tract;
        #[cfg(not(feature = "decision-tract"))]
        let endpoint_backed = true;
        if endpoint_backed {
            if self.decision.enabled && self.decision.endpoint().is_none() {
                return Err(crate::error::Error::Validation {
                    reason:
                        "configuration: decision.endpoint is required when decision.enabled is set \
                         and the provider has no default (provider `jev`)"
                            .to_string(),
                });
            }
            if let Some(endpoint) = self.decision.endpoint()
                && !(endpoint.starts_with("http://") || endpoint.starts_with("https://"))
            {
                return Err(crate::error::Error::Validation {
                    reason: format!(
                        "configuration: decision.endpoint must be an http(s) URL, not `{endpoint}`"
                    ),
                });
            }
        }
        for name in self.trust.keys() {
            if !crate::bundle::is_safe_bundle_name(name) {
                return Err(crate::error::Error::Validation {
                    reason: format!(
                        "configuration: trust key `{name}` is not a valid argosy manifest name \
                         (only [A-Za-z0-9._-] are allowed — the key must spell the import's \
                         manifest name, the `argosy://` URI spelling)"
                    ),
                });
            }
        }
        Ok(())
    }

    /// The `index.embedding` rules: one model selection, resolvable names,
    /// and no custom entry shadowing the registry.
    #[cfg(feature = "default-index")]
    fn validate_embedding(&self) -> Result<()> {
        use crate::index::animist::ModelSpec;

        let embedding = &self.index.embedding;
        let registry: Vec<&str> = ModelSpec::ALL.iter().map(|spec| spec.name()).collect();
        let mut custom: Vec<&str> = embedding.tract.models.keys().map(String::as_str).collect();
        custom.sort_unstable();
        for key in &custom {
            if ModelSpec::from_name(key).is_some() {
                return Err(crate::error::Error::Validation {
                    reason: format!(
                        "configuration: index.embedding.tract.models entry `{key}` shadows a \
                         registry model name; rename the entry"
                    ),
                });
            }
        }
        let custom = if custom.is_empty() {
            "none".to_string()
        } else {
            custom.join(", ")
        };
        match (&self.index.model, &embedding.remote) {
            // Ambiguity is an error, never a silently ignored side.
            (Some(model), Some(remote)) => Err(crate::error::Error::Validation {
                reason: format!(
                    "configuration: index.model `{model}` conflicts with index.embedding.remote \
                     ({} model `{}`); set one or the other",
                    remote.provider_name(),
                    remote.model()
                ),
            }),
            (Some(model), None) => {
                if ModelSpec::from_name(model).is_none()
                    && !embedding.tract.models.contains_key(model)
                {
                    return Err(crate::error::Error::Validation {
                        reason: format!(
                            "configuration: unknown index.model `{model}` (known models: {}; \
                             custom index.embedding.tract.models entries: {custom})",
                            registry.join(", ")
                        ),
                    });
                }
                Ok(())
            }
            (None, Some(remote)) if remote.dimensions() == 0 => {
                Err(crate::error::Error::Validation {
                    reason: format!(
                        "configuration: index.embedding.remote.{}.dimensions must be >= 1",
                        remote.provider_name()
                    ),
                })
            }
            (None, Some(remote)) if remote.concurrency() == 0 => {
                Err(crate::error::Error::Validation {
                    reason: format!(
                        "configuration: index.embedding.remote.{}.concurrency must be >= 1",
                        remote.provider_name()
                    ),
                })
            }
            (None, Some(_)) | (None, None) => Ok(()),
        }
    }

    /// The embedding backend the configuration selects: `"local"`, or the
    /// remote provider's name (`"ollama"`, `"llama-cpp"`, …).
    #[cfg(feature = "default-index")]
    pub fn embedding_backend(&self) -> &'static str {
        self.index
            .embedding
            .remote
            .as_ref()
            .map_or("local", RemoteEmbeddingConfig::provider_name)
    }

    /// The provenance trust policy derived from the `trust` section;
    /// imports with no entry are capped at `unverified` whatever their
    /// concepts claim.
    pub fn trust_policy(&self) -> TrustPolicy {
        TrustPolicy::from_caps(self.trust.clone())
    }

    /// The configured embedding model's name: `index.model`, else the
    /// remote backend's model, else the default registry preset.
    pub fn model_name(&self) -> &str {
        if let Some(model) = &self.index.model {
            return model;
        }
        #[cfg(feature = "default-index")]
        if let Some(remote) = &self.index.embedding.remote {
            return remote.model();
        }
        "all-minilm-l6-v2"
    }

    /// The configured embedding cache, with `~` expanded.
    pub fn embed_cache_dir(&self) -> Option<PathBuf> {
        self.paths.embed_cache_dir.as_deref().and_then(expand_home)
    }

    /// What the configuration says that has no effect: each names a key an
    /// earlier release read. The command line prints each as a warning.
    pub fn warnings(&self) -> Vec<String> {
        self.paths
            .index_db_name
            .then(|| {
                "paths.index_db_name has no effect: the index is kept in the store, under the \
                 state directory; remove the key"
                    .to_string()
            })
            .into_iter()
            .collect()
    }

    /// The per-passage token budget (`index.chunk_max_tokens`).
    pub fn chunk_config(&self) -> crate::index::ChunkConfig {
        crate::index::ChunkConfig {
            max_tokens: self.index.chunk_max_tokens,
        }
    }
}

/// Expands a leading `~` to the user's home directory.
pub(crate) fn expand_home(path: &Path) -> Option<PathBuf> {
    let text = path.to_str()?;
    if text == "~" {
        return home();
    }
    let rest = text.strip_prefix("~/")?;
    Some(home()?.join(rest))
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// The user's home directory (`$HOME`, falling back to `%USERPROFILE%`).
pub fn home_dir() -> Option<PathBuf> {
    home()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(feature = "default-index")]
    use animist::provider::tract::{Pooling, TractModelConfig, TractRuntime};

    fn write(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn load(root: &Path) -> Config {
        Config::load_from(Some(root)).unwrap()
    }

    #[test]
    fn missing_config_is_all_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load(tmp.path()), Config::default());
        assert_eq!(Config::load_from(None).unwrap(), Config::default());
    }

    #[test]
    fn single_file_overrides_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            r#"
            output { quiet = true }
            pull { default_global = true }
            "#,
        );
        let config = load(&tmp.path().join("argosy"));
        assert!(config.output.quiet);
        assert!(config.pull.default_global);
        assert_eq!(config.index.default_k, 5);
        assert_eq!(config.index.mcp_default_k, 8);
    }

    #[test]
    fn directory_files_combine_into_one_config() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("argosy");
        write(&root.join("a.bml"), "index { default_k = 9 }");
        write(&root.join("b.bml"), "output { json = true }");
        let config = load(&root);
        assert_eq!(config.index.default_k, 9);
        assert!(config.output.json);
    }

    #[test]
    fn single_file_and_directory_files_all_load() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("argosy");
        write(&tmp.path().join("argosy.bml"), "index { default_k = 1 }");
        write(&root.join("z.bml"), "output { quiet = true }");
        let config = load(&root);
        assert_eq!(config.index.default_k, 1);
        assert!(config.output.quiet);
    }

    #[test]
    fn the_same_key_in_two_files_is_a_collision() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("argosy");
        write(&root.join("a.bml"), "index { default_k = 1 }");
        write(&root.join("b.bml"), "index { default_k = 7 }");
        assert!(Config::load_from(Some(&root)).is_err());
    }

    #[test]
    fn all_sections_parse() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("argosy");
        write(
            &root.join("argosy.bml"),
            r#"
            paths {
                embed_cache_dir = "~/.cache/custom-embeds"
            }
            index { default_k = 12
                mcp_default_k = 20
                chunk_max_tokens = 128 }
            package { format = "tar.gz"
                include_index = true }

            "#,
        );
        let config = load(&root);
        assert_eq!(
            config.embed_cache_dir(),
            Some(home().unwrap().join(".cache/custom-embeds"))
        );
        assert!(config.warnings().is_empty(), "{:?}", config.warnings());
        assert_eq!(config.index.default_k, 12);
        assert_eq!(config.index.mcp_default_k, 20);
        assert_eq!(config.index.chunk_max_tokens, 128);
        assert_eq!(config.chunk_config().max_tokens, 128);
        assert_eq!(config.package.format, PackageFormatConfig::TarGz);
        assert!(config.package.include_index);
    }

    #[test]
    fn session_defaults_are_bounded() {
        let session = Config::default().session;
        assert_eq!(session.project_ttl_secs, 1800);
        assert_eq!(session.project_max, 8);
        assert_eq!(session.review_ttl_secs, 7200);
        assert_eq!(session.review_max, 16);
    }

    #[test]
    fn session_section_parses() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            r#"
            session {
                project_ttl_secs = 60
                project_max = 2
                review_ttl_secs = 120
                review_max = 4
            }
            "#,
        );
        let config = load(&tmp.path().join("argosy"));
        assert_eq!(config.session.project_ttl_secs, 60);
        assert_eq!(config.session.project_max, 2);
        assert_eq!(config.session.review_ttl_secs, 120);
        assert_eq!(config.session.review_max, 4);
        assert_eq!(
            config.session.project_ttl(),
            std::time::Duration::from_secs(60)
        );
        assert_eq!(
            config.session.review_ttl(),
            std::time::Duration::from_secs(120)
        );
    }

    #[test]
    fn zero_session_bounds_are_rejected() {
        let mut config = Config::default();
        config.session.project_ttl_secs = 0;
        assert!(config.validate().is_err());
        config.session.project_ttl_secs = 1;
        config.session.review_ttl_secs = 0;
        assert!(config.validate().is_err());
        config.session.review_ttl_secs = 1;
        config.session.project_max = 0;
        assert!(config.validate().is_err());
        config.session.project_max = 1;
        config.session.review_max = 0;
        assert!(config.validate().is_err());
        config.session.review_max = 1;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp.path().join("argosy.bml"), "outputs { quiet = true }");
        let err = Config::load_from(Some(&tmp.path().join("argosy"))).unwrap_err();
        assert!(format!("{err:#}").contains("configuration"));
    }

    #[test]
    fn zero_k_is_rejected() {
        let mut config = Config::default();
        config.index.default_k = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn search_mode_parses_from_config_and_names_its_invariants() {
        // Unknown values are a config error, never a silent default.
        assert_eq!(
            Config::default().index.search_mode,
            SearchModeConfig::Hybrid
        );
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("argosy");
        // The documented spelling, and the capitalized legacy alias.
        for hybrid in ["hybrid", "Hybrid"] {
            write(
                &root.join("a.bml"),
                &format!("index {{ search_mode = \"{hybrid}\" }}"),
            );
            let config = load(&root);
            assert_eq!(config.index.search_mode, SearchModeConfig::Hybrid);
            assert_eq!(
                serde_json::to_value(config.index.search_mode).unwrap(),
                serde_json::json!("hybrid"),
                "JSON spells it as documented"
            );
        }
        write(&root.join("a.bml"), "index { search_mode = \"lexical\" }");
        let config = load(&root);
        assert_eq!(config.index.search_mode, SearchModeConfig::Lexical);
        write(
            &tmp.path().join("argosy.bml"),
            "index { search_mode = \"vector\" }",
        );
        let err = Config::load_from(Some(&tmp.path().join("argosy"))).unwrap_err();
        assert!(
            format!("{err:#}").contains("search_mode"),
            "the error names the unknown value: {err:#}"
        );
    }

    #[test]
    fn chunk_budget_is_bounded_by_the_embedder_limit() {
        assert_eq!(Config::default().index.chunk_max_tokens, 220);
        assert_eq!(
            Config::default().chunk_config(),
            crate::index::ChunkConfig { max_tokens: 220 }
        );

        let mut config = Config::default();
        config.index.chunk_max_tokens = 0;
        assert!(config.validate().is_err(), "0 is not a budget");
        config.index.chunk_max_tokens = 257;
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("chunk_max_tokens"),
            "names the key: {err}"
        );
        config.index.chunk_max_tokens = 256;
        assert!(config.validate().is_ok(), "the truncation limit is allowed");
    }

    #[test]
    fn model_name_parses_and_unknown_models_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            "index { model = \"all-minilm-l6-v2\" }",
        );
        let config = load(&tmp.path().join("argosy"));
        assert_eq!(config.model_name(), "all-minilm-l6-v2");
        assert_eq!(Config::default().model_name(), "all-minilm-l6-v2");

        let mut config = Config::default();
        config.index.model = Some("giant-lm-9000".into());
        let err = config.validate().unwrap_err();
        assert!(format!("{err}").contains("unknown index.model"));
    }

    #[test]
    fn index_db_name_is_accepted_whatever_it_says_and_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("argosy");
        write(
            &root.join("argosy.bml"),
            "paths { embed_cache_dir = \"~/.cache/x\"  index_db_name = \"nested/index.db\" }",
        );
        let config = load(&root);
        // Still the cache it names, and nothing else from the key.
        assert_eq!(
            config.embed_cache_dir(),
            Some(home().unwrap().join(".cache/x"))
        );
        let warnings = config.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("paths.index_db_name"), "{warnings:?}");
        // The key is gone from the serialized configuration, and a
        // configuration without it has nothing to say.
        assert!(
            !serde_json::to_string(&config)
                .unwrap()
                .contains("index_db_name")
        );
        assert!(Config::default().warnings().is_empty());
    }

    #[cfg(feature = "default-index")]
    fn embedding_config(body: &str) -> Config {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp.path().join("argosy.bml"), body);
        Config::load_from(Some(&tmp.path().join("argosy"))).unwrap()
    }

    #[cfg(feature = "default-index")]
    #[test]
    fn embedding_section_parses_tract_runtime_and_a_remote_ollama_client() {
        let config = embedding_config(
            r#"
            index {
                embedding {
                    tract { runtime = "metal" }
                    remote {
                        ollama {
                            model = "nomic-embed-text"
                            dimensions = 768
                            client { base_url = "http://127.0.0.1:11434/v1" }
                        }
                    }
                    query_prefix = "search_query: "
                    document_prefix = "search_document: "
                }
            }
            "#,
        );
        let embedding = &config.index.embedding;
        assert_eq!(embedding.tract.runtime, TractRuntime::Metal);
        assert_eq!(embedding.tract.models_dir, None);
        assert!(embedding.tract.models.is_empty());
        let Some(RemoteEmbeddingConfig::Ollama(remote)) = &embedding.remote else {
            panic!(
                "the ollama block selects the ollama variant: {:?}",
                embedding.remote
            );
        };
        assert_eq!(remote.model, "nomic-embed-text");
        assert_eq!(remote.dimensions, 768);
        assert_eq!(remote.client.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(embedding.query_prefix.as_deref(), Some("search_query: "));
        assert_eq!(
            embedding.document_prefix.as_deref(),
            Some("search_document: ")
        );
        assert_eq!(config.embedding_backend(), "ollama");
        assert_eq!(Config::default().embedding_backend(), "local");
        assert_eq!(remote.concurrency, DEFAULT_REMOTE_CONCURRENCY, "defaulted");
        // `argosy config` names the model actually in use, remote included.
        assert_eq!(config.model_name(), "nomic-embed-text");
    }

    #[cfg(feature = "default-index")]
    #[test]
    fn remote_concurrency_parses_and_must_be_positive() {
        let config = embedding_config(
            r#"
            index {
                embedding {
                    remote { ollama { model = "m"  dimensions = 8  concurrency = 2u32 } }
                }
            }
            "#,
        );
        config.validate().unwrap();
        assert_eq!(config.index.embedding.remote.unwrap().concurrency(), 2);

        // Load validates, so a zero is refused with the setting's full path.
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            "index { embedding { remote { bedrock { model = \"m\"  dimensions = 8  concurrency = 0 } } } }",
        );
        let err = Config::load_from(Some(&tmp.path().join("argosy"))).unwrap_err();
        assert!(
            format!("{err}")
                .contains("index.embedding.remote.amazon-bedrock.concurrency must be >= 1"),
            "{err}"
        );
    }
    #[cfg(feature = "default-index")]
    #[test]
    fn llama_cpp_variant_parses_with_credentials() {
        let config = embedding_config(
            r#"
            index {
                embedding {
                    remote {
                        llama_cpp {
                            model = "bge-m3"
                            dimensions = 1024
                            client { base_url = "http://host:9931/v1"  api_key = "sk-test-secret"
                                      api_key_env = "LLAMA_API_KEY" }
                        }
                    }
                }
            }
            "#,
        );
        config.validate().unwrap();
        let Some(RemoteEmbeddingConfig::LlamaCpp(remote)) = &config.index.embedding.remote else {
            panic!("llama_cpp selects the llama.cpp variant");
        };
        assert_eq!(remote.model, "bge-m3");
        assert_eq!(remote.dimensions, 1024);
        assert_eq!(remote.client.base_url, "http://host:9931/v1");
        assert_eq!(remote.client.api_key_env.as_deref(), Some("LLAMA_API_KEY"));
        assert_eq!(config.embedding_backend(), "llama-cpp");
        assert_eq!(
            config
                .index
                .embedding
                .remote
                .as_ref()
                .unwrap()
                .provider_name(),
            "llama-cpp"
        );

        // Every remaining variant parses with a default client block.
        for (block, provider) in [
            ("omlx", "omlx"),
            ("synthetic", "synthetic"),
            ("ollama", "ollama"),
            ("bedrock", "amazon-bedrock"),
        ] {
            let config = embedding_config(&format!(
                "index {{ embedding {{ remote {{ {block} {{ model = \"m\"  dimensions = 8 }} }} }} }}"
            ));
            config.validate().unwrap();
            let remote = config.index.embedding.remote.as_ref().unwrap();
            assert_eq!(remote.provider_name(), provider);
            assert_eq!(remote.model(), "m");
            assert_eq!(remote.dimensions(), 8);
        }
    }

    #[cfg(feature = "default-index")]
    #[test]
    fn bedrock_variant_parses_region_credentials_and_both_dialects() {
        use animist::provider::bedrock::{CohereInputType, EmbeddingProtocol, ListingMode};

        let config = embedding_config(
            r#"
            index {
                embedding {
                    remote {
                        bedrock {
                            model = "amazon.titan-embed-text-v2:0"
                            dimensions = 1024
                            client {
                                region = "us-east-1"
                                profile = "work"
                                endpoint_url = "https://bedrock-runtime.us-east-1.amazonaws.com"
                                listing_mode = "catalog"
                                embedding_protocol = "titan"
                                max_attempts = 5u32
                                max_output_tokens = 1024u32
                            }
                        }
                    }
                }
            }
            "#,
        );
        config.validate().unwrap();
        let Some(RemoteEmbeddingConfig::Bedrock(remote)) = &config.index.embedding.remote else {
            panic!("bedrock selects the amazon-bedrock variant");
        };
        assert_eq!(remote.model, "amazon.titan-embed-text-v2:0");
        assert_eq!(remote.dimensions, 1024);
        assert_eq!(remote.client.region.as_deref(), Some("us-east-1"));
        assert_eq!(remote.client.profile.as_deref(), Some("work"));
        assert_eq!(remote.client.max_attempts, 5);
        assert_eq!(remote.client.max_output_tokens, 1024);
        assert_eq!(remote.client.listing_mode, ListingMode::Catalog);
        assert!(matches!(
            remote.client.embedding_protocol,
            EmbeddingProtocol::Titan
        ));
        assert_eq!(
            config
                .index
                .embedding
                .remote
                .as_ref()
                .unwrap()
                .provider_name(),
            "amazon-bedrock"
        );
        assert_eq!(config.embedding_backend(), "amazon-bedrock");
        assert_eq!(config.model_name(), "amazon.titan-embed-text-v2:0");

        // Cohere: the dialect is a struct variant, written as a nested block.
        let config = embedding_config(
            r#"
            index {
                embedding {
                    remote {
                        bedrock {
                            model = "cohere.embed-english-v3"
                            dimensions = 1024
                            client {
                                region = "eu-west-1"
                                embedding_protocol { cohere { input_type = "search_document" } }
                            }
                        }
                    }
                }
            }
            "#,
        );
        config.validate().unwrap();
        let Some(RemoteEmbeddingConfig::Bedrock(remote)) = &config.index.embedding.remote else {
            panic!("bedrock selects the amazon-bedrock variant");
        };
        assert!(matches!(
            remote.client.embedding_protocol,
            EmbeddingProtocol::Cohere {
                input_type: CohereInputType::SearchDocument
            }
        ));
        assert_eq!(remote.client.region.as_deref(), Some("eu-west-1"));
    }

    #[cfg(feature = "default-index")]
    #[test]
    fn unknown_provider_block_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            r#"
            index {
                embedding { remote { openai { model = "m"  dimensions = 8 } } }
            }
            "#,
        );
        let err = Config::load_from(Some(&tmp.path().join("argosy"))).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("openai") || msg.contains("unknown"), "{msg}");

        // Two provider blocks in one `remote` are an ambiguity, never a pick.
        write(
            &tmp.path().join("argosy.bml"),
            r#"
            index {
                embedding {
                    remote {
                        ollama { model = "a"  dimensions = 8 }
                        omlx { model = "b"  dimensions = 8 }
                    }
                }
            }
            "#,
        );
        assert!(Config::load_from(Some(&tmp.path().join("argosy"))).is_err());

        // Unknown keys inside a provider block are rejected too.
        write(
            &tmp.path().join("argosy.bml"),
            r#"
            index { embedding { remote { ollama { model = "m"  dimensions = 8  timeout_ms = 1 } } } }
            "#,
        );
        let err = Config::load_from(Some(&tmp.path().join("argosy"))).unwrap_err();
        assert!(format!("{err:#}").contains("timeout_ms"), "{err:#}");
    }

    #[cfg(feature = "default-index")]
    #[test]
    fn remote_requires_model_and_dimensions() {
        for (body, needle) in [
            (
                r#"index { embedding { remote { ollama { dimensions = 8 } } } }"#,
                "model",
            ),
            (
                r#"index { embedding { remote { ollama { model = "m" } } } }"#,
                "dimensions",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            write(&tmp.path().join("argosy.bml"), body);
            let err = Config::load_from(Some(&tmp.path().join("argosy"))).unwrap_err();
            assert!(format!("{err:#}").contains(needle), "{body}: {err:#}");
        }
        // Plain integer literals lex as signed; `dimensions` accepts them.
        let config = embedding_config(
            r#"index { embedding { remote { ollama { model = "m"  dimensions = 8 } } } }"#,
        );
        assert_eq!(
            config.index.embedding.remote.as_ref().unwrap().dimensions(),
            8
        );
        let mut zero = config.clone();
        if let Some(RemoteEmbeddingConfig::Ollama(remote)) = &mut zero.index.embedding.remote {
            remote.dimensions = 0;
        }
        let err = zero.validate().unwrap_err();
        assert!(err.to_string().contains("dimensions must be >= 1"), "{err}");
    }

    #[cfg(feature = "default-index")]
    #[test]
    fn index_model_conflicts_with_remote() {
        let mut config = Config::default();
        config.index.model = Some("all-minilm-l6-v2".into());
        config.index.embedding.remote = Some(RemoteEmbeddingConfig::Ollama(RemoteProviderConfig {
            model: "nomic-embed-text".into(),
            dimensions: 768,
            client: Default::default(),
            concurrency: DEFAULT_REMOTE_CONCURRENCY,
        }));
        let err = config.validate().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("index.model `all-minilm-l6-v2` conflicts"),
            "{msg}"
        );
        assert!(msg.contains("ollama model `nomic-embed-text`"), "{msg}");
        config.index.model = None;
        assert!(config.validate().is_ok());
    }

    #[cfg(feature = "default-index")]
    #[test]
    fn custom_entries_parse_select_through_index_model_and_cannot_shadow_the_registry() {
        // Block form, with an animist-typed integer spelled with its suffix.
        let config = embedding_config(
            r#"
            index {
                model = "mine"
                embedding {
                    tract {
                        runtime = "cpu"
                        models_dir = "~/models"
                        models {
                            "mine" {
                                onnx = "mine.onnx"
                                tokenizer = "tok.json"
                                pooling = "cls"
                                max_sequence_length = 256u32
                            }
                        }
                    }
                }
            }
            "#,
        );
        config.validate().unwrap();
        let tract = &config.index.embedding.tract;
        assert_eq!(tract.runtime, TractRuntime::Cpu);
        assert_eq!(tract.models_dir.as_deref(), Some(Path::new("~/models")));
        let mine = &tract.models["mine"];
        assert_eq!(mine.onnx, PathBuf::from("mine.onnx"));
        assert_eq!(mine.tokenizer, PathBuf::from("tok.json"));
        assert_eq!(mine.pooling, Pooling::Cls);
        assert_eq!(mine.max_sequence_length.get(), 256);
        assert!(mine.normalize);
        assert_eq!(config.model_name(), "mine");

        // Inline table form, with the integer fields left at their defaults.
        let config = embedding_config(
            r#"
            index {
                embedding {
                    tract { models = { "tiny" = { onnx = "t.onnx", tokenizer = "t.json" } } }
                }
                model = "tiny"
            }
            "#,
        );
        config.validate().unwrap();
        let tiny = &config.index.embedding.tract.models["tiny"];
        assert_eq!(tiny.pooling, Pooling::Mean);
        assert_eq!(tiny.max_sequence_length.get(), 512);
        assert_eq!(config.model_name(), "tiny");

        // Unknown names list both registries; registry names cannot be shadowed.
        let mut config = Config::default();
        config.index.model = Some("giant-lm-9000".into());
        let err = config.validate().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unknown index.model `giant-lm-9000`"), "{msg}");
        assert!(msg.contains("all-minilm-l6-v2, bge-small-en-v1.5"), "{msg}");
        assert!(msg.contains("entries: none"), "{msg}");
        config.index.embedding.tract.models.insert(
            "mine".into(),
            TractModelConfig::builder()
                .onnx("m.onnx")
                .tokenizer("t.json")
                .build(),
        );
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("entries: mine"), "{err}");
        config.index.embedding.tract.models.insert(
            "bge-small-en-v1.5".into(),
            TractModelConfig::builder()
                .onnx("m.onnx")
                .tokenizer("t.json")
                .build(),
        );
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("shadows a registry model name"),
            "{err}"
        );
        config.index.embedding.tract.models.clear();
        config.index.model = Some("all-minilm-l6-v2".into());
        assert!(config.validate().is_ok());
    }

    #[cfg(feature = "default-index")]
    #[test]
    fn remote_config_debug_and_json_omit_the_client_secret() {
        use animist::provider::llama_cpp::LlamaCppConfig;

        let secret = "sk-test-secret";
        let mut config = Config::default();
        config.index.embedding.remote =
            Some(RemoteEmbeddingConfig::LlamaCpp(RemoteProviderConfig {
                model: "bge-m3".into(),
                dimensions: 1024,
                client: LlamaCppConfig {
                    base_url: "http://host:9931/v1".into(),
                    api_key: Some(secret.into()),
                    api_key_env: Some("LLAMA_API_KEY".into()),
                    catalog: None,
                },
                concurrency: DEFAULT_REMOTE_CONCURRENCY,
            }));
        config.validate().unwrap();
        let debug = format!("{config:?}");
        assert!(
            !debug.contains(secret),
            "Debug never prints the key: {debug}"
        );
        assert!(debug.contains("bge-m3"), "{debug}");
        let json = serde_json::to_string(&config).unwrap();
        assert!(
            !json.contains(secret),
            "Serialize never prints the key: {json}"
        );
        assert!(
            !json.contains("\"api_key\":"),
            "the key field itself is skipped: {json}"
        );
        assert!(
            json.contains("\"llama_cpp\":{\"model\":\"bge-m3\",\"dimensions\":1024"),
            "{json}"
        );
        // Round-trips back into the same configuration (minus the skipped key).
        if let Some(RemoteEmbeddingConfig::LlamaCpp(remote)) = &mut config.index.embedding.remote {
            remote.client.api_key = None;
        }
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back, config);
    }

    #[test]
    fn malformed_bml_is_a_config_error() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp.path().join("argosy.bml"), "this is { not barkml");
        assert!(Config::load_from(Some(&tmp.path().join("argosy"))).is_err());
    }

    #[test]
    fn decision_defaults_are_disabled_laya_serve() {
        let config = Config::default();
        assert!(!config.decision.enabled);
        assert_eq!(config.decision.provider, DecisionProviderConfig::LayaServe);
        assert_eq!(config.decision.endpoint(), Some("http://127.0.0.1:8000"));
        assert_eq!(config.decision.api_key_env(), "LAYA_API_KEY");
        assert_eq!(config.decision.timeout_ms, 3000);
        assert_eq!(config.decision.max_input_tokens, 512);
    }

    #[test]
    fn code_tools_section_parses_and_defaults_to_confined() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            "code_tools { allow_external_paths = true }",
        );
        let config = load(&tmp.path().join("argosy"));
        assert!(config.code_tools.allow_external_paths);
        assert!(!Config::default().code_tools.allow_external_paths);
    }

    #[test]
    fn mcp_section_parses_toolsets_and_defaults_to_everything() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            "mcp { toolsets = \"knowledge, review\" }",
        );
        let config = load(&tmp.path().join("argosy"));
        assert_eq!(
            config.mcp.toolsets_names(),
            Some(vec!["knowledge".to_string(), "review".to_string()]),
            "split on commas, trimmed"
        );
        // Unset means every compiled-in toolset.
        assert_eq!(Config::default().mcp.toolsets_names(), None);
    }

    #[test]
    fn mcp_toolsets_reject_unknown_and_empty_names() {
        let mut config = Config::default();
        config.mcp.toolsets = Some("knowledge,nope".into());
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("unknown toolset `nope`"),
            "names the bad value: {err}"
        );
        config.mcp.toolsets = Some("knowledge,".into());
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("unknown toolset"),
            "an empty segment is not silently dropped: {err}"
        );
        config.mcp.toolsets = Some("review".into());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn trust_section_parses_into_provenance_caps() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            r#"
            trust {
                "acme-shared" = "machine-confirmed"
                "acme-vetted" = "human-reviewed"
            }
            "#,
        );
        let config = load(&tmp.path().join("argosy"));
        let policy = config.trust_policy();
        assert_eq!(policy.cap("acme-shared"), TrustTier::MachineConfirmed);
        assert_eq!(policy.cap("acme-vetted"), TrustTier::HumanReviewed);
        // No configured entry caps at unverified; the default grants nothing.
        assert_eq!(policy.cap("anything-else"), TrustTier::Unverified);
        assert_eq!(
            Config::default().trust_policy().cap("acme-shared"),
            TrustTier::Unverified
        );
    }

    #[test]
    fn trust_rejects_unknown_tier_values() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            r#"trust { "acme-shared" = "trust-me" }"#,
        );
        let err = Config::load_from(Some(&tmp.path().join("argosy"))).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("trust") || msg.contains("tier"), "{msg}");
    }

    #[test]
    fn trust_rejects_keys_that_cannot_be_manifest_names() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            r#"trust { "acme shared" = "human-reviewed" }"#,
        );
        let err = Config::load_from(Some(&tmp.path().join("argosy"))).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("trust key"), "{msg}");
    }

    #[test]
    fn decision_section_parses() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            r#"
            decision {
                enabled = true
                provider = "jev"
                endpoint = "https://jev.example.com/"
                api_key_env = "JEV_KEY"
                timeout_ms = 5000
                model = "typed-decisions"
                max_input_tokens = 2048
            }
            "#,
        );
        let config = load(&tmp.path().join("argosy"));
        assert!(config.decision.enabled);
        assert_eq!(config.decision.provider, DecisionProviderConfig::Jev);
        assert_eq!(config.decision.endpoint(), Some("https://jev.example.com/"));
        assert_eq!(config.decision.api_key_env(), "JEV_KEY");
        assert_eq!(config.decision.timeout_ms, 5000);
        assert_eq!(config.decision.model.as_deref(), Some("typed-decisions"));
        assert_eq!(config.decision.max_input_tokens, 2048);
    }

    #[cfg(feature = "decision-tract")]
    #[test]
    fn decision_tract_section_parses_without_an_endpoint() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            r#"
            decision {
                enabled = true
                provider = "tract"
                model = "laya"
                max_input_tokens = 512
                tract {
                    models_dir = "~/models"
                    runtime = "auto"
                    decision_models {
                        "laya" { artifact = "laya-onnx"  tokenizer = "laya-onnx/tokenizer.json" }
                    }
                }
            }
            "#,
        );
        let config = load(&tmp.path().join("argosy"));
        let decision = &config.decision;
        assert!(decision.enabled);
        assert_eq!(decision.provider, DecisionProviderConfig::Tract);
        assert_eq!(decision.model.as_deref(), Some("laya"));
        assert_eq!(decision.max_input_tokens, 512);
        // In-process: no endpoint to resolve, none required.
        assert_eq!(decision.endpoint(), None);
        assert_eq!(decision.api_key_env(), "");
        let tract = decision.tract.as_ref().unwrap();
        assert_eq!(tract.models_dir.as_deref(), Some(Path::new("~/models")));
        assert_eq!(tract.runtime, animist::provider::tract::TractRuntime::Auto);
        let entry = &tract.decision_models["laya"];
        assert_eq!(entry.artifact, PathBuf::from("laya-onnx"));
        assert_eq!(entry.tokenizer, PathBuf::from("laya-onnx/tokenizer.json"));
        let selection = decision.tract_selection().unwrap();
        assert_eq!(selection.model, "laya");
        assert_eq!(
            selection.tract.models_dir.as_deref(),
            Some(Path::new("~/models"))
        );
        assert_eq!(
            selection.tract.decision_models.len(),
            1,
            "every configured entry, as today"
        );
    }

    #[cfg(feature = "decision-tract")]
    #[test]
    fn decision_tract_accepts_a_preset_with_no_block_and_no_pull() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("argosy");
        write(
            &path.join("argosy.bml"),
            r#"
            decision { enabled = true  provider = "tract"  model = "laya" }
            "#,
        );
        let config = load(&path);
        // Validation is configuration only: nothing has been pulled, and it
        // never looks (the cache is consulted by the provider constructor).
        assert!(config.validate().is_ok());
        assert_eq!(config.decision.tract, None);
        assert_eq!(
            config.decision.tract_model().unwrap(),
            TractModel::Preset {
                runtime: TractRuntime::Auto,
                preset: Preset::Laya,
            }
        );

        // A block still contributes its runtime; its other keys are ignored.
        write(
            &path.join("argosy.bml"),
            r#"
            decision {
                enabled = true  provider = "tract"  model = "laya"
                tract { runtime = "cpu"  models_dir = "~/ignored" }
            }
            "#,
        );
        let config = load(&path);
        assert_eq!(
            config.decision.tract_model().unwrap(),
            TractModel::Preset {
                runtime: TractRuntime::Cpu,
                preset: Preset::Laya,
            }
        );

        // A configured entry of the same name as a preset wins: the user's
        // own artifact, not the download.
        write(
            &path.join("argosy.bml"),
            r#"
            decision {
                enabled = true  provider = "tract"  model = "laya"
                tract { decision_models { "laya" { artifact = "a"  tokenizer = "t" } } }
            }
            "#,
        );
        let config = load(&path);
        let TractModel::Configured { tract, model } = config.decision.tract_model().unwrap() else {
            panic!("a configured entry is selected over the preset");
        };
        assert_eq!(tract.decision_models[model].artifact, PathBuf::from("a"));
    }

    #[cfg(feature = "decision-tract")]
    #[test]
    fn decision_tract_errors_list_both_configured_entries_and_presets() {
        let mut config = Config::default();
        config.decision.provider = DecisionProviderConfig::Tract;
        config.decision.enabled = true;
        config.decision.model = Some("nope".into());
        let msg = config.validate().unwrap_err().to_string();
        assert!(
            msg.contains("`nope` is not a decision.tract.decision_models entry"),
            "{msg}"
        );
        assert!(msg.contains("configured: none; presets: laya"), "{msg}");

        let mut tract = DecisionTractConfig::default();
        tract.decision_models.insert(
            "mine".into(),
            TractDecisionModelConfig {
                artifact: "a".into(),
                tokenizer: "t".into(),
            },
        );
        config.decision.tract = Some(tract);
        let msg = config.validate().unwrap_err().to_string();
        assert!(msg.contains("configured: mine; presets: laya"), "{msg}");

        config.decision.model = None;
        let msg = config.validate().unwrap_err().to_string();
        assert!(msg.contains("decision.model is required"), "{msg}");
        assert!(msg.contains("configured: mine; presets: laya"), "{msg}");
    }

    #[cfg(feature = "decision-tract")]
    #[test]
    fn decision_tract_validation_requires_block_model_and_entry() {
        let mut config = Config::default();
        config.decision.provider = DecisionProviderConfig::Tract;
        config.decision.enabled = true;
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("decision.tract is required"),
            "{err}"
        );

        // A disabled tract provider is inert: nothing is required of it.
        config.decision.enabled = false;
        assert!(config.validate().is_ok());
        config.decision.enabled = true;

        let mut tract = DecisionTractConfig::default();
        tract.decision_models.insert(
            "laya".to_string(),
            TractDecisionModelConfig {
                artifact: "laya-onnx".into(),
                tokenizer: "laya-onnx/tokenizer.json".into(),
            },
        );
        config.decision.tract = Some(tract);
        let err = config.validate().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("decision.model is required"), "{msg}");
        assert!(msg.contains("laya"), "lists the configured entries: {msg}");

        config.decision.model = Some("nope".into());
        let err = config.validate().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("`nope`"), "{msg}");
        assert!(msg.contains("laya"), "{msg}");

        config.decision.model = Some("laya".into());
        assert!(config.validate().is_ok());
        // The endpoint keys are ignored for tract, scheme checks included.
        config.decision.endpoint = Some("ftp://ignored".into());
        assert!(config.validate().is_ok());
        // The library-facing check is independent of `enabled`.
        config.decision.enabled = false;
        assert!(config.decision.tract_selection().is_ok());
        config.decision.model = None;
        assert!(config.decision.tract_selection().is_err());

        // Unknown keys inside an entry are refused rather than ignored.
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("argosy.bml"),
            r#"
            decision { tract { decision_models { "laya" { artifact = "a"  tokenizer = "t"  onnx = "x" } } } }
            "#,
        );
        assert!(Config::load_from(Some(&tmp.path().join("argosy"))).is_err());
    }

    #[test]
    fn decision_validation_requires_endpoint_scheme_for_jev_and_positive_timeout() {
        let mut config = Config::default();
        config.decision.enabled = true;
        config.decision.provider = DecisionProviderConfig::Jev;
        // An enabled `jev` has no default endpoint.
        assert!(config.validate().is_err());
        config.decision.endpoint = Some("ftp://nope".into());
        assert!(config.validate().is_err());
        config.decision.endpoint = Some("https://ok.example.com".into());
        assert!(config.validate().is_ok());
        config.decision.timeout_ms = 0;
        assert!(config.validate().is_err());
        config.decision.timeout_ms = 3000;
        config.decision.max_input_tokens = 0;
        assert!(config.validate().is_err());
    }
}
