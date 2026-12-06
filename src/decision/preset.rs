//! Built-in decision-model presets: pinned Hub artifacts argosy fetches on
//! request and lays out in animist's decision-artifact contract, so
//! `decision.model` can name a model with no `decision.tract.decision_models`
//! entry of the user's own.
//!
//! Nothing here downloads implicitly. [`pull`] is the only network path;
//! [`resolve`] and [`list`] are disk lookups. A pull is complete only once
//! the manifest is written — last, after assembly and verification — so a
//! half-assembled directory reads as not downloaded.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use animist::protocol::tract::system_one::Readout;
use animist::provider::tract::TractRuntime;
use hf_hub::progress::{DownloadEvent, Progress, ProgressEvent, ProgressHandler};
use serde::Serialize;
use serde_json::{Value, json};
use snafu::ResultExt;

use super::tract::TractDecider;
use super::{DecisionProvider, DecisionRequest, Question};
use crate::cache_dir;
use crate::config::{DecisionConfig, TractSelection};
use crate::error::{
    Error, IoSnafu, ModelArtifactSnafu, ModelNotDownloadedSnafu, ModelPullSnafu, Result,
};

/// Why the decision cache could not be located, when it could not.
const MISSING_CACHE: &str = "cannot locate the decision-model cache: set ARGOSY_DECISION_CACHE_DIR, XDG_CACHE_HOME, or HOME";

/// The graph under the name animist requires (`model.onnx`, or `model.nnef.tgz`).
const MODEL_ONNX: &str = "model.onnx";
/// The sidecar animist requires beside the graph.
const READOUT: &str = "readout.json";
/// The completion marker, written after everything else.
const MANIFEST: &str = ".argosy-preset.json";

/// One repository file a pull fetches, pinned by size and SHA-256: the
/// repository is third-party, so the artifact is trusted exactly as far as
/// the commit it is pinned to, and no further.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresetFile {
    /// Path in the repository, and under the artifact directory.
    pub path: &'static str,
    /// Size in bytes, as the Hub reports it.
    pub bytes: u64,
    /// Lowercase hex SHA-256 of the content.
    pub sha256: &'static str,
}

/// A decision model argosy knows how to fetch: a pinned Hub revision and
/// the layout animist loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// `convaiinnovations/laya`, the ONNX export with external data.
    Laya,
}

impl Preset {
    /// Every preset, in listing order.
    pub const ALL: &'static [Preset] = &[Preset::Laya];

    /// The preset `name` names; an unknown name is an error that lists them.
    pub fn from_name(name: &str) -> Result<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|preset| preset.name() == name)
            .ok_or_else(|| Error::Validation {
                reason: format!(
                    "unknown decision model `{name}` (presets: {})",
                    Self::listing()
                ),
            })
    }

    /// The preset names, comma-separated.
    pub fn listing() -> String {
        Self::ALL
            .iter()
            .map(|preset| preset.name())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The `decision.model` value that selects it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Laya => "laya",
        }
    }

    /// The readout family: the sidecar's `family` tag.
    pub fn family(self) -> &'static str {
        match self {
            Self::Laya => "laya",
        }
    }

    /// The Hub repository as `(owner, name)`.
    pub fn repo(self) -> (&'static str, &'static str) {
        match self {
            Self::Laya => ("receptron", "laya-onnx"),
        }
    }

    /// `owner/name`, for display.
    pub fn repo_id(self) -> String {
        let (owner, name) = self.repo();
        format!("{owner}/{name}")
    }

    /// The pinned commit.
    pub fn revision(self) -> &'static str {
        match self {
            Self::Laya => "d42786bdff8a7550316339c5fbf8f46caa83ea1b",
        }
    }

    /// The repository files a pull fetches, each pinned by size and digest.
    pub fn files(self) -> &'static [PresetFile] {
        match self {
            Self::Laya => &[
                PresetFile {
                    path: "laya.onnx",
                    bytes: 3_807_291,
                    sha256: "a874eb254b58b0fcb1e7ad56fbb188c29d64e08c9a46b689433e1f52c66dba1e",
                },
                PresetFile {
                    path: "laya.onnx.data",
                    bytes: 1_685_258_240,
                    sha256: "487746363a8da57bcadb4345352997d22a0fb90d70aa22c6856668d023242aba",
                },
                PresetFile {
                    path: "laya_config.json",
                    bytes: 355,
                    sha256: "c4fab3dd16b6ffdb432ae99334c77fca31e1b4beb0b81be76ca45f707709706a",
                },
                PresetFile {
                    path: "tokenizer/tokenizer.json",
                    bytes: 3_583_228,
                    sha256: "6c8aaa9a542084f2457eab775d4eeb51f92a70c0fd9de28d5edb0ddec3c08d30",
                },
            ],
        }
    }

    /// Their total size, as the Hub reports it.
    pub fn size_bytes(self) -> u64 {
        self.files().iter().map(|file| file.bytes).sum()
    }

    /// `<cache>/<name>/<revision>`: where the artifact lives.
    pub fn artifact_dir(self, cache: &Path) -> PathBuf {
        cache.join(self.name()).join(self.revision())
    }

    /// The downloaded graph, copied to animist's `model.onnx`.
    fn graph(self) -> &'static str {
        match self {
            Self::Laya => "laya.onnx",
        }
    }

    /// The graph's external weights. tract-onnx resolves the location the
    /// graph names (a bare filename) inside the canonical model directory,
    /// so they keep their name and sit beside `model.onnx`.
    fn weights(self) -> &'static str {
        match self {
            Self::Laya => "laya.onnx.data",
        }
    }

    /// The repository's readout metadata, synthesized into `readout.json`.
    fn config(self) -> &'static str {
        match self {
            Self::Laya => "laya_config.json",
        }
    }

    /// The tokenizer file, relative to the artifact directory.
    pub(crate) fn tokenizer(self) -> &'static str {
        match self {
            Self::Laya => "tokenizer/tokenizer.json",
        }
    }

    /// Every file animist loads once assembled, relative to the directory.
    fn assembled(self) -> [&'static str; 4] {
        [MODEL_ONNX, self.weights(), READOUT, self.tokenizer()]
    }

    /// The sidecar format id animist's laya readout requires.
    fn format_id(self) -> &'static str {
        match self {
            Self::Laya => "laya-marker-readout-v1",
        }
    }
}

/// Where presets live: `$ARGOSY_DECISION_CACHE_DIR`, else `$XDG_CACHE_HOME`,
/// else `~/.cache` (`AppData\Local` on Windows), each under
/// `argosy/decision`. One directory per preset and revision.
pub fn cache_dir() -> Result<PathBuf> {
    cache_dir::base(std::env::var_os("ARGOSY_DECISION_CACHE_DIR"), MISSING_CACHE)
        .map(|base| base.join("argosy").join("decision"))
}

/// The artifact directory of a downloaded `preset` under `cache`, or
/// [`Error::ModelNotDownloaded`] when the pinned revision is not complete
/// there. A disk lookup only — never the network.
pub fn resolve(cache: &Path, preset: Preset) -> Result<PathBuf> {
    let dir = preset.artifact_dir(cache);
    if !is_complete(&dir, preset) {
        return Err(ModelNotDownloadedSnafu {
            model: preset.name().to_string(),
            cache: cache.to_path_buf(),
        }
        .build());
    }
    Ok(dir)
}

/// One preset's status, as `argosy models list` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PresetStatus {
    /// The `decision.model` value.
    pub name: &'static str,
    /// The readout family.
    pub family: &'static str,
    /// `owner/name`.
    pub repo: String,
    /// The pinned commit.
    pub revision: &'static str,
    /// The download size in bytes.
    pub size_bytes: u64,
    /// Whether the pinned revision is complete under the cache.
    pub downloaded: bool,
    /// The artifact directory, once downloaded.
    pub path: Option<PathBuf>,
}

/// Every preset and whether `cache` holds it.
pub fn list(cache: &Path) -> Vec<PresetStatus> {
    Preset::ALL
        .iter()
        .map(|preset| {
            let dir = preset.artifact_dir(cache);
            let downloaded = is_complete(&dir, *preset);
            PresetStatus {
                name: preset.name(),
                family: preset.family(),
                repo: preset.repo_id(),
                revision: preset.revision(),
                size_bytes: preset.size_bytes(),
                downloaded,
                path: downloaded.then_some(dir),
            }
        })
        .collect()
}

/// What one [`pull`] did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PullReport {
    /// The artifact directory, in animist's contract.
    pub path: PathBuf,
    /// The pinned revision fetched.
    pub revision: String,
    /// The tract runtime the artifact was verified on.
    pub runtime: TractRuntime,
    /// Wall time of the verifying decision — artifact load, graph compile,
    /// and the sample pass. `0` when nothing was verified.
    pub compile_ms: u64,
    /// The sample decision, when one ran.
    pub sample: Option<SampleDecision>,
    /// Whether the artifact was already complete and nothing was fetched.
    pub already_downloaded: bool,
}

/// The model's answer to the pull's sample question.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SampleDecision {
    /// The option it chose.
    pub choice: String,
    /// Its calibrated probability for that option.
    pub confidence: f32,
}

/// The runtime as configuration spells it.
pub fn runtime_name(runtime: TractRuntime) -> &'static str {
    match runtime {
        TractRuntime::Auto => "auto",
        TractRuntime::Cpu => "cpu",
        TractRuntime::Metal => "metal",
        TractRuntime::Cuda => "cuda",
    }
}

/// The provider for a preset that has not been pulled. Enabled, so every
/// decision fails open carrying the pull hint — an `ask` note then says what
/// to run — rather than reading as a disabled provider. For a serving
/// process that starts before the pull.
#[derive(Debug)]
pub struct NotDownloaded {
    model: String,
    cache: PathBuf,
}

impl NotDownloaded {
    /// The stand-in for `model`, naming the `cache` it would live in.
    pub fn new(model: impl Into<String>, cache: impl Into<PathBuf>) -> Self {
        Self {
            model: model.into(),
            cache: cache.into(),
        }
    }

    /// What every decision fails with: the pull hint.
    pub fn reason(&self) -> String {
        self.error().to_string()
    }

    fn error(&self) -> Error {
        ModelNotDownloadedSnafu {
            model: self.model.clone(),
            cache: self.cache.clone(),
        }
        .build()
    }
}

impl DecisionProvider for NotDownloaded {
    fn is_enabled(&self) -> bool {
        true
    }

    fn decide(&self, _request: &DecisionRequest) -> Result<super::DecisionResponse> {
        Err(self.error())
    }
}

/// Fetches `preset` into `cache`, checks every file against its pinned
/// SHA-256, and lays it out for animist, unless the pinned revision is
/// already complete there (then nothing is fetched).
///
/// With `verify`, the artifact is loaded, compiled on `runtime`, and run
/// once, so a broken artifact fails here rather than at the first `ask`;
/// the answer itself is informational. `progress` receives one line per
/// start and per ≥5 % of the download, for a terminal.
pub fn pull(
    cache: &Path,
    preset: Preset,
    runtime: TractRuntime,
    verify: bool,
    progress: impl FnMut(&str) + Send + 'static,
) -> Result<PullReport> {
    let dir = preset.artifact_dir(cache);
    let revision = preset.revision().to_string();
    if is_complete(&dir, preset) {
        return Ok(PullReport {
            path: dir,
            revision,
            runtime,
            compile_ms: 0,
            sample: None,
            already_downloaded: true,
        });
    }
    download(cache, preset, &dir, progress)?;
    assemble(&dir, preset)?;
    let (elapsed, sample) = if verify {
        verify_artifact(&dir, preset, runtime).map(|(elapsed, sample)| (elapsed, Some(sample)))?
    } else {
        (Duration::ZERO, None)
    };
    write_manifest(&dir, preset)?;
    Ok(PullReport {
        path: dir,
        revision,
        runtime,
        compile_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        sample,
        already_downloaded: false,
    })
}

/// Downloads the preset's files into `dir`, skipping those already there
/// whole, and verifies every one against its pinned digest.
fn download(
    cache: &Path,
    preset: Preset,
    dir: &Path,
    mut progress: impl FnMut(&str) + Send + 'static,
) -> Result<()> {
    let (owner, name) = preset.repo();
    let hub_cache = cache.join("_hub");
    std::fs::create_dir_all(&hub_cache).context(IoSnafu {
        path: hub_cache.clone(),
    })?;
    drop_incomplete(dir, preset, &mut progress)?;
    // hf-hub's sync client owns its own background runtime, so a pull is safe
    // from any thread. The files land in `dir` itself (`local_dir`) so the
    // graph and its external data share one real directory — tract-onnx
    // refuses external data behind a symlink, which rules out a view of the
    // Hub cache. `_hub` holds only the client's bookkeeping.
    let client = hf_hub::HFClient::builder()
        .cache_dir(hub_cache)
        .build_sync()
        .context(ModelPullSnafu {
            model: preset.name().to_string(),
        })?;
    client
        .model(owner, name)
        .snapshot_download()
        .revision(preset.revision().to_string())
        .allow_patterns(
            preset
                .files()
                .iter()
                .map(|file| file.path.to_string())
                .collect(),
        )
        .local_dir(dir.to_path_buf())
        .progress(Progress::new(ProgressLines::new(
            preset,
            Box::new(progress),
        )))
        .send()
        .context(ModelPullSnafu {
            model: preset.name().to_string(),
        })?;
    check_digests(dir, preset)
}

/// Removes the files an interrupted pull left incomplete, so the download
/// fetches them again: hf-hub skips whatever already exists under
/// `local_dir`, and its plain-HTTP path streams in place, so a truncated
/// file would otherwise survive every retry. Returns how many it removed.
fn drop_incomplete(dir: &Path, preset: Preset, progress: &mut dyn FnMut(&str)) -> Result<usize> {
    let mut dropped = 0;
    for file in preset.files() {
        let path = dir.join(file.path);
        if std::fs::metadata(&path).is_ok_and(|meta| meta.len() != file.bytes) {
            std::fs::remove_file(&path).context(IoSnafu { path: path.clone() })?;
            progress(&format!(
                "  re-fetching `{}`: an interrupted pull left it incomplete",
                file.path
            ));
            dropped += 1;
        }
    }
    Ok(dropped)
}

/// Verifies every fetched file against its pinned SHA-256. A mismatch is
/// removed, so the next pull fetches it again, and fails this one: a fresh
/// download that still disagrees is a repository or network problem, not a
/// cache to keep.
fn check_digests(dir: &Path, preset: Preset) -> Result<()> {
    for file in preset.files() {
        let path = dir.join(file.path);
        let digest = sha256_file(&path)?;
        if digest != file.sha256 {
            let _ = std::fs::remove_file(&path);
            return Err(ModelArtifactSnafu {
                model: preset.name().to_string(),
                reason: format!(
                    "`{}` from {}@{} does not match its pinned SHA-256 (expected `{}`, got \
                     `{digest}`); it was removed so the next pull fetches it again",
                    file.path,
                    preset.repo_id(),
                    preset.revision(),
                    file.sha256
                ),
            }
            .build());
        }
    }
    Ok(())
}

/// The lowercase hex SHA-256 of `path`, streamed in 1 MiB blocks: the
/// weights file is 1.6 GiB.
fn sha256_file(path: &Path) -> Result<String> {
    use std::io::Read;

    use sha2::{Digest, Sha256};

    let mut file = std::fs::File::open(path).context(IoSnafu {
        path: path.to_path_buf(),
    })?;
    let mut hasher = Sha256::new();
    let mut block = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut block).context(IoSnafu {
            path: path.to_path_buf(),
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&block[..read]);
    }
    Ok(crate::hash::hex(&hasher.finalize()))
}

/// `readout.json` for `preset`, synthesized from its repository config
/// (`laya_config.json`): the readout keys copied and shape-checked, tagged
/// with the family and format animist dispatches on.
///
/// The result is parsed with animist's own `Readout::from_json`, so a sidecar
/// animist would reject fails here with animist's message.
pub(crate) fn readout_json(config_json: &[u8], preset: Preset) -> Result<Vec<u8>> {
    let model = preset.name().to_string();
    let unusable = |reason: String| {
        ModelArtifactSnafu {
            model: model.clone(),
            reason,
        }
        .build()
    };
    let config_file = preset.config();
    let malformed = |what: &str| {
        unusable(format!(
            "`{config_file}` from {}@{} {what}",
            preset.repo_id(),
            preset.revision()
        ))
    };
    let config: Value = serde_json::from_slice(config_json)
        .map_err(|err| malformed(&format!("is not JSON: {err}")))?;
    let temperature = config
        .get("temperature")
        .and_then(Value::as_array)
        .filter(|values| values.len() == 3)
        .ok_or_else(|| {
            malformed("`temperature` must be an array of three numbers (choice, score, noul)")
        })?;
    for (index, value) in temperature.iter().enumerate() {
        if !value
            .as_f64()
            .is_some_and(|value| value.is_finite() && value > 0.0)
        {
            return Err(malformed(&format!(
                "`temperature[{index}]` must be a positive number"
            )));
        }
    }
    let by_options = config
        .get("temperature_by_options")
        .and_then(Value::as_object)
        .ok_or_else(|| malformed("`temperature_by_options` must be an object"))?;
    if by_options
        .iter()
        .any(|(_, value)| !value.as_f64().is_some_and(|v| v.is_finite() && v > 0.0))
    {
        return Err(malformed(
            "`temperature_by_options` values must be positive numbers",
        ));
    }
    let max_len = config
        .get("max_len")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| malformed("`max_len` must be a positive integer"))?;
    let head_max_len = config
        .get("head_max_len")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| malformed("`head_max_len` must be a positive integer"))?;

    let readout = json!({
        "family": preset.family(),
        "format_id": preset.format_id(),
        "temperature": temperature,
        "temperature_by_options": by_options,
        "max_len": max_len,
        "head_max_len": head_max_len,
    });
    let bytes = serde_json::to_vec_pretty(&readout).expect("a serde_json::Value serializes");
    Readout::from_json(&bytes).map_err(|err| {
        unusable(format!(
            "animist rejects the synthesized `readout.json`: {err:#}"
        ))
    })?;
    Ok(bytes)
}

/// Lays a downloaded repository out as animist's artifact directory:
/// `model.onnx` (a copy of the graph, so the external data it names sits
/// beside it) and the synthesized `readout.json`. Idempotent.
pub(crate) fn assemble(dir: &Path, preset: Preset) -> Result<()> {
    let config_path = dir.join(preset.config());
    let config = std::fs::read(&config_path).context(IoSnafu {
        path: config_path.clone(),
    })?;
    let readout = readout_json(&config, preset)?;
    for required in [preset.weights(), preset.tokenizer()] {
        if !dir.join(required).is_file() {
            return Err(ModelArtifactSnafu {
                model: preset.name().to_string(),
                reason: format!("`{required}` is missing from the download"),
            }
            .build());
        }
    }
    write_model_onnx(&dir.join(preset.graph()), &dir.join(MODEL_ONNX), preset)?;
    let readout_path = dir.join(READOUT);
    std::fs::write(&readout_path, readout).context(IoSnafu { path: readout_path })?;
    Ok(())
}

/// The output name animist selects a decision graph's logits by.
const ONNX_LOGITS: &str = "logits";

/// Writes `model.onnx`: the downloaded graph with every node that produces a
/// graph output named after that output.
///
/// The export declares its outputs `logits` and `act_probs` but leaves the
/// producing nodes under their fx names, and tract reports an output under
/// its node's name — so animist, which selects `logits` by name, finds
/// nothing. Nothing else changes: attributes and the external-data
/// references into the weights file round-trip through prost untouched.
fn write_model_onnx(graph: &Path, dest: &Path, preset: Preset) -> Result<()> {
    use prost::Message;
    use tract_onnx::pb::ModelProto;

    let model = preset.name().to_string();
    let unusable = |reason: String| {
        ModelArtifactSnafu {
            model: model.clone(),
            reason,
        }
        .build()
    };
    let bytes = std::fs::read(graph).context(IoSnafu {
        path: graph.to_path_buf(),
    })?;
    let mut proto = ModelProto::decode(bytes.as_slice())
        .map_err(|err| unusable(format!("`{}` is not an ONNX model: {err}", preset.graph())))?;
    let graph = proto
        .graph
        .as_mut()
        .ok_or_else(|| unusable(format!("`{}` has no graph", preset.graph())))?;
    let outputs: Vec<String> = graph
        .output
        .iter()
        .map(|output| output.name.clone())
        .collect();
    if !outputs.iter().any(|output| output == ONNX_LOGITS) {
        return Err(unusable(format!(
            "`{}` declares no `{ONNX_LOGITS}` output; its outputs are: {}",
            preset.graph(),
            outputs.join(", ")
        )));
    }
    for output in &outputs {
        for node in &mut graph.node {
            if node.name != *output && node.output.iter().any(|name| name == output) {
                node.name = output.clone();
            }
        }
    }
    let mut out = Vec::with_capacity(bytes.len());
    proto
        .encode(&mut out)
        .map_err(|err| unusable(format!("cannot re-encode `{}`: {err}", preset.graph())))?;
    std::fs::write(dest, out).context(IoSnafu {
        path: dest.to_path_buf(),
    })
}

/// Loads and compiles the artifact on `runtime` and runs one decision, so a
/// broken artifact fails in the pull rather than at the first `ask`. The
/// sample's answer is reported, never asserted.
fn verify_artifact(
    dir: &Path,
    preset: Preset,
    runtime: TractRuntime,
) -> Result<(Duration, SampleDecision)> {
    let decider = TractDecider::from_selection(
        TractSelection::preset(dir, preset, runtime),
        DecisionConfig::default().max_input_tokens,
    );
    let started = Instant::now();
    let response = decider.decide(&sample_request()).map_err(|err| {
        ModelArtifactSnafu {
            model: preset.name().to_string(),
            reason: format!("the verifying decision failed: {err:#}"),
        }
        .build()
    })?;
    let elapsed = started.elapsed();
    match (
        response.primary(SAMPLE_QUESTION),
        response.answer_confidence(SAMPLE_QUESTION),
    ) {
        (Some(Value::String(choice)), Some(confidence)) => Ok((
            elapsed,
            SampleDecision {
                choice: choice.clone(),
                confidence,
            },
        )),
        _ => Err(ModelArtifactSnafu {
            model: preset.name().to_string(),
            reason: format!(
                "the verifying decision answered without a choice: {}",
                response
                    .answer(SAMPLE_QUESTION)
                    .map(Value::to_string)
                    .unwrap_or_else(|| "no answer".to_string())
            ),
        }
        .build()),
    }
}

/// The name of the pull's sample question.
const SAMPLE_QUESTION: &str = "team";

/// The pull's smoke question: one `choice` with a plain reading, enough to
/// show the readout produces a label and a probability.
fn sample_request() -> DecisionRequest {
    DecisionRequest::new(json!({
        "ticket": "A customer was charged twice for the same order and wants a refund.",
    }))
    .ask(
        SAMPLE_QUESTION,
        Question::choice(
            "Which team should handle a customer charged twice?",
            [
                ("billing", "charges, invoices and refunds"),
                ("technical", "bugs and outages"),
            ],
        ),
    )
}

/// The manifest: which preset and revision the directory holds.
#[derive(Debug, serde::Deserialize)]
struct Manifest {
    preset: String,
    revision: String,
}

/// Writes the completion marker — last, after assembly and verification.
fn write_manifest(dir: &Path, preset: Preset) -> Result<()> {
    let manifest = json!({
        "preset": preset.name(),
        "repo": preset.repo_id(),
        "revision": preset.revision(),
    });
    let path = dir.join(MANIFEST);
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&manifest).expect("a serde_json::Value serializes"),
    )
    .context(IoSnafu { path })
}

/// Whether `dir` holds a complete artifact for `preset`: the manifest names
/// the pinned revision and every file animist loads is present.
fn is_complete(dir: &Path, preset: Preset) -> bool {
    let manifest = std::fs::read(dir.join(MANIFEST))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Manifest>(&bytes).ok());
    manifest.is_some_and(|manifest| {
        manifest.preset == preset.name() && manifest.revision == preset.revision()
    }) && preset
        .assembled()
        .iter()
        .all(|file| dir.join(file).is_file())
}

/// One progress step, in percent of the download.
const PROGRESS_STEP: u64 = 5;

/// Where progress lines go: the caller's callback, taken by `pull`.
type Emit = Box<dyn FnMut(&str) + Send>;

/// hf-hub progress as text lines: one when the download starts and one per
/// ≥[`PROGRESS_STEP`] % of the batch, with bytes and rate.
///
/// Progress is best-effort: the counters are atomic and the emit closure
/// runs behind a lock that is skipped, not forced, if the closure ever
/// panicked — hf-hub calls this from its own threads, where a second panic
/// would only obscure the first.
struct ProgressLines {
    preset: Preset,
    /// Set by the snapshot's `Start`; the per-file downloads inside it emit
    /// their own `Start` afterwards, which are not the whole.
    started: AtomicBool,
    total_bytes: AtomicU64,
    last_percent: AtomicU8,
    emit: Mutex<Emit>,
}

impl ProgressLines {
    fn new(preset: Preset, emit: Emit) -> Self {
        Self {
            preset,
            started: AtomicBool::new(false),
            total_bytes: AtomicU64::new(0),
            last_percent: AtomicU8::new(0),
            emit: Mutex::new(emit),
        }
    }

    fn emit(&self, line: String) {
        if let Ok(mut emit) = self.emit.lock() {
            emit(&line);
        }
    }
}

impl ProgressHandler for ProgressLines {
    fn on_progress(&self, event: &ProgressEvent) {
        let ProgressEvent::Download(event) = event else {
            return;
        };
        match event {
            DownloadEvent::Start {
                total_files,
                total_bytes,
            } => {
                if self.started.swap(true, Ordering::AcqRel) {
                    return;
                }
                self.total_bytes.store(*total_bytes, Ordering::Release);
                self.emit(format!(
                    "downloading {}@{}: {total_files} files, {}",
                    self.preset.repo_id(),
                    short_revision(self.preset.revision()),
                    transfer_size(*total_bytes)
                ));
            }
            DownloadEvent::AggregateProgress {
                bytes_completed,
                total_bytes,
                bytes_per_sec,
            } => {
                // The aggregate covers the in-flight xet batch; the start
                // total is the whole download, and the larger is the right
                // denominator.
                let total = self.total_bytes.load(Ordering::Acquire).max(*total_bytes);
                if total == 0 {
                    return;
                }
                let percent = (bytes_completed * 100 / total).min(100) as u8;
                let last = self.last_percent.load(Ordering::Acquire);
                if percent / PROGRESS_STEP as u8 <= last / PROGRESS_STEP as u8 {
                    return;
                }
                self.last_percent.store(percent, Ordering::Release);
                let rate = bytes_per_sec
                    .map(|rate| format!(" ({})", transfer_size(rate as u64) + "/s"))
                    .unwrap_or_default();
                self.emit(format!(
                    "  {percent:>3}%  {} / {}{rate}",
                    transfer_size(*bytes_completed),
                    transfer_size(total)
                ));
            }
            // Per-file deltas and completion: the aggregate lines carry the
            // download; the pull's summary says it finished.
            DownloadEvent::Progress { .. } | DownloadEvent::Complete => {}
        }
    }
}

/// The first 12 hex digits of a pinned revision, as the CLI shows it.
pub fn short_revision(revision: &str) -> &str {
    revision.get(..12).unwrap_or(revision)
}

/// `bytes` in MiB or GiB, as transfer displays use.
pub fn transfer_size(bytes: u64) -> String {
    const MIB: u64 = 1 << 20;
    if bytes >= 1 << 30 {
        format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    }
}

/// `bytes` as a rounded decimal (`~1.7 GB`), for a listing.
pub fn approx_size(bytes: u64) -> String {
    let tenths = (bytes + 50_000_000) / 100_000_000;
    format!("~{}.{} GB", tenths / 10, tenths % 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use animist::protocol::tract::system_one::Markers;
    use animist::provider::tract::TractRuntime;
    use std::fs;
    use std::sync::Arc;
    use tract_onnx::pb::ModelProto;

    fn config_fixture() -> Vec<u8> {
        std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/laya-onnx/laya_config.json"
        ))
        .expect("fixture is committed")
    }

    /// A minimal ONNX model in the export's shape: graph outputs already
    /// named `logits`/`act_probs`, the producing nodes still under fx names,
    /// one initializer pointing at external data, a doc string.
    fn onnx_fixture(logits_output: &str) -> Vec<u8> {
        use prost::Message;
        use tract_onnx::pb::{
            AttributeProto, GraphProto, NodeProto, StringStringEntryProto, TensorProto, TypeProto,
            ValueInfoProto,
        };

        let output = |name: &str, second_dim: i64| {
            ValueInfoProto {
            name: name.to_string(),
            r#type: Some(TypeProto {
                value: Some(tract_onnx::pb::type_proto::Value::TensorType(
                    tract_onnx::pb::type_proto::Tensor {
                        elem_type: 1,
                        shape: Some(tract_onnx::pb::TensorShapeProto {
                            dim: vec![
                                tract_onnx::pb::tensor_shape_proto::Dimension {
                                    value: Some(
                                        tract_onnx::pb::tensor_shape_proto::dimension::Value::DimParam(
                                            "batch".into(),
                                        ),
                                    ),
                                    ..Default::default()
                                },
                                tract_onnx::pb::tensor_shape_proto::Dimension {
                                    value: Some(
                                        tract_onnx::pb::tensor_shape_proto::dimension::Value::DimValue(
                                            second_dim,
                                        ),
                                    ),
                                    ..Default::default()
                                },
                            ],
                        }),
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        }
        };
        let node = |name: &str, op: &str, output: &str| NodeProto {
            name: name.to_string(),
            op_type: op.to_string(),
            output: vec![output.to_string()],
            attribute: vec![AttributeProto {
                name: "mask".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut proto = tract_onnx::pb::ModelProto {
            ir_version: 10,
            producer_name: "pytorch".into(),
            graph: Some(GraphProto {
                name: "laya".into(),
                doc_string: "doc".into(),
                node: vec![
                    node("node_masked_fill_2", "Where", logits_output),
                    node("node_softmax_1", "Softmax", "act_probs"),
                ],
                initializer: vec![TensorProto {
                    name: "weight".into(),
                    data_type: 1,
                    data_location: Some(4),
                    external_data: vec![StringStringEntryProto {
                        key: "location".into(),
                        value: "laya.onnx.data".into(),
                    }],
                    ..Default::default()
                }],
                output: vec![output(logits_output, 0), output("act_probs", 2)],
                value_info: vec![output(logits_output, 0)],
                ..Default::default()
            }),
            ..Default::default()
        };
        proto.opset_import.push(tract_onnx::pb::OperatorSetIdProto {
            domain: "".into(),
            version: 18,
        });
        let mut bytes = Vec::new();
        proto.encode(&mut bytes).unwrap();
        bytes
    }

    fn decode(path: &Path) -> ModelProto {
        use prost::Message;
        ModelProto::decode(std::fs::read(path).unwrap().as_slice()).unwrap()
    }

    /// A downloaded-but-not-assembled repository layout.
    fn downloaded(dir: &Path) {
        std::fs::create_dir_all(dir.join("tokenizer")).unwrap();
        std::fs::write(dir.join("laya_config.json"), config_fixture()).unwrap();
        std::fs::write(dir.join("laya.onnx"), onnx_fixture("logits")).unwrap();
        std::fs::write(dir.join("laya.onnx.data"), b"weights").unwrap();
        std::fs::write(dir.join("tokenizer/tokenizer.json"), b"{}").unwrap();
    }

    #[test]
    fn the_preset_table_is_laya_only() {
        assert_eq!(Preset::ALL, &[Preset::Laya]);
        let laya = Preset::from_name("laya").unwrap();
        assert_eq!(laya, Preset::Laya);
        assert_eq!(laya.name(), "laya");
        assert_eq!(laya.family(), "laya");
        assert_eq!(laya.repo(), ("receptron", "laya-onnx"));
        let paths: Vec<&str> = laya.files().iter().map(|file| file.path).collect();
        assert_eq!(
            paths,
            [
                "laya.onnx",
                "laya.onnx.data",
                "laya_config.json",
                "tokenizer/tokenizer.json"
            ]
        );
        assert_eq!(laya.size_bytes(), 1_692_649_114);
        for file in laya.files() {
            assert_eq!(file.sha256.len(), 64, "{} is pinned by digest", file.path);
            assert!(
                file.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
                "{}",
                file.path
            );
        }
        // The committed fixture is the pinned config, byte for byte.
        let config = laya
            .files()
            .iter()
            .find(|file| file.path == "laya_config.json")
            .unwrap();
        assert_eq!(crate::hash::sha256_hex(&config_fixture()), config.sha256);
        assert_eq!(config_fixture().len() as u64, config.bytes);
        assert_eq!(
            laya.artifact_dir(Path::new("/c")),
            PathBuf::from(format!("/c/laya/{}", laya.revision()))
        );
    }

    #[test]
    fn an_interrupted_pull_drops_what_does_not_match_the_pinned_size() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        downloaded(dir);
        // laya.onnx.data (8 bytes) is what a killed pull left mid-stream; the
        // others are sized like real downloads of other content (size is all
        // that can be checked before the network).
        std::fs::write(dir.join("laya_config.json"), vec![b'x'; 355]).unwrap();
        std::fs::write(dir.join("laya.onnx"), vec![b'x'; 3_807_291]).unwrap();
        fs::write(dir.join("tokenizer/tokenizer.json"), vec![b'x'; 3_583_228]).unwrap();
        let lines = Mutex::new(Vec::new());
        let dropped = drop_incomplete(dir, Preset::Laya, &mut |line| {
            lines.lock().unwrap().push(line.to_string())
        })
        .unwrap();
        assert_eq!(dropped, 1, "only the truncated file");
        assert!(!dir.join("laya.onnx.data").exists());
        assert!(dir.join("laya_config.json").is_file());
        assert_eq!(
            *lines.lock().unwrap(),
            ["  re-fetching `laya.onnx.data`: an interrupted pull left it incomplete"]
        );
        // Whole files stay: hf-hub skips them.
        assert_eq!(
            drop_incomplete(dir, Preset::Laya, &mut |_| panic!("nothing to report")).unwrap(),
            0
        );
    }

    #[test]
    fn a_fresh_download_is_checked_against_the_pinned_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        downloaded(dir);
        // The synthetic download does not match the pinned bytes: the first
        // mismatch is removed (the next pull fetches it again) and the
        // message carries both digests.
        let err = check_digests(dir, Preset::Laya).unwrap_err();
        assert!(matches!(err, Error::ModelArtifact { .. }), "{err}");
        let message = err.to_string();
        assert!(
            message.contains(
                "`laya.onnx` from receptron/laya-onnx@d42786bdff8a7550316339c5fbf8f46caa83ea1b \
                 does not match its pinned SHA-256 (expected \
                 `a874eb254b58b0fcb1e7ad56fbb188c29d64e08c9a46b689433e1f52c66dba1e`, got `"
            ),
            "{message}"
        );
        assert!(
            message.contains("it was removed so the next pull fetches it again"),
            "{message}"
        );
        assert!(
            !dir.join("laya.onnx").exists(),
            "the mismatch is removed for the next pull"
        );
        assert!(
            dir.join("laya.onnx.data").is_file(),
            "only the first mismatch goes"
        );

        // The committed fixture is the pinned config: the streaming hasher
        // agrees with the in-memory one.
        let config = Preset::Laya
            .files()
            .iter()
            .find(|file| file.path == "laya_config.json")
            .unwrap();
        assert_eq!(
            sha256_file(&dir.join("laya_config.json")).unwrap(),
            config.sha256
        );
    }

    #[test]
    fn an_unknown_name_lists_the_presets() {
        let err = Preset::from_name("nope").unwrap_err();
        assert_eq!(
            err.to_string(),
            "unknown decision model `nope` (presets: laya)"
        );
    }

    #[test]
    fn readout_json_copies_the_config_and_pleases_animist() {
        let fixture = config_fixture();
        let bytes = readout_json(&fixture, Preset::Laya).unwrap();
        let readout = Readout::from_json(&bytes).unwrap();
        let Readout::Laya(laya) = readout else {
            panic!("the sidecar is a laya readout, got {readout:?}");
        };
        // The expected numbers come through the same JSON parser the
        // synthesized sidecar went through (serde_json's best-effort floats
        // can sit 1 ULP from the literal), so compare parsed to parsed.
        let config: Value = serde_json::from_slice(&fixture).unwrap();
        let temperature = |index: usize| config["temperature"][index].as_f64().unwrap();
        assert_eq!(laya.format_id, "laya-marker-readout-v1");
        assert_eq!(
            laya.temperature,
            [temperature(0), temperature(1), temperature(2)]
        );
        let by_options: std::collections::BTreeMap<String, f64> = config["temperature_by_options"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(bucket, value)| (bucket.clone(), value.as_f64().unwrap()))
            .collect();
        assert_eq!(laya.temperature_by_options, by_options);
        assert_eq!(by_options.len(), 6);
        assert_eq!(laya.max_len, 512);
        assert_eq!(laya.head_max_len, 192);
        assert_eq!(laya.markers, Markers::default());
        // The family tag is what animist dispatches on.
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["family"], "laya");
        assert_eq!(
            value.as_object().unwrap().len(),
            6,
            "no repository metadata leaks through"
        );
    }

    #[test]
    fn readout_json_rejects_shapes_animist_would_misread() {
        let base: Value = serde_json::from_slice(&config_fixture()).unwrap();
        for (patch, expected) in [
            (
                json!({"temperature": [1.0, 1.0]}),
                "`temperature` must be an array of three",
            ),
            (
                json!({"temperature": [1.0, -2.0, 1.0]}),
                "`temperature[1]` must be a positive",
            ),
            (
                json!({"temperature": ["a", 1.0, 1.0]}),
                "`temperature[0]` must be a positive",
            ),
            (
                json!({"temperature_by_options": {"choice:2": 0.0}}),
                "values must be positive",
            ),
            (
                json!({"temperature_by_options": []}),
                "`temperature_by_options` must be an object",
            ),
            (
                json!({"max_len": 0}),
                "`max_len` must be a positive integer",
            ),
            (
                json!({"head_max_len": 1.5}),
                "`head_max_len` must be a positive integer",
            ),
        ] {
            let mut config = base.clone();
            for (key, value) in patch.as_object().unwrap() {
                config[key] = value.clone();
            }
            let err = readout_json(config.to_string().as_bytes(), Preset::Laya).unwrap_err();
            assert!(matches!(err, Error::ModelArtifact { .. }), "{err}");
            assert!(err.to_string().contains(expected), "{err}");
        }
        let mut config = base.clone();
        config.as_object_mut().unwrap().remove("max_len");
        let err = readout_json(config.to_string().as_bytes(), Preset::Laya).unwrap_err();
        assert!(err.to_string().contains("`max_len` must be"), "{err}");
        let err = readout_json(b"not json", Preset::Laya).unwrap_err();
        assert!(err.to_string().contains("is not JSON"), "{err}");
    }

    #[test]
    fn assemble_names_the_logit_node_after_its_output_synthesizes_the_sidecar_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        downloaded(dir);
        assemble(dir, Preset::Laya).unwrap();

        // The graph copy differs from the download in exactly the node names
        // tract reports outputs under.
        let outputs = |proto: &ModelProto| -> Vec<String> {
            proto
                .graph
                .as_ref()
                .unwrap()
                .output
                .iter()
                .map(|output| output.name.clone())
                .collect()
        };
        let nodes = |proto: &ModelProto| -> Vec<(String, Vec<String>)> {
            proto
                .graph
                .as_ref()
                .unwrap()
                .node
                .iter()
                .map(|node| (node.name.clone(), node.output.clone()))
                .collect()
        };
        let original = decode(&dir.join("laya.onnx"));
        assert_eq!(outputs(&original), ["logits", "act_probs"]);
        assert_eq!(
            nodes(&original),
            [
                ("node_masked_fill_2".to_string(), vec!["logits".to_string()]),
                ("node_softmax_1".to_string(), vec!["act_probs".to_string()]),
            ]
        );
        let model = decode(&dir.join("model.onnx"));
        assert_eq!(
            outputs(&model),
            ["logits", "act_probs"],
            "the declared outputs stay"
        );
        assert_eq!(
            nodes(&model),
            [
                ("logits".to_string(), vec!["logits".to_string()]),
                ("act_probs".to_string(), vec!["act_probs".to_string()]),
            ],
            "producing nodes are named after their outputs, as animist's `output_name` reads them"
        );
        let graph = model.graph.unwrap();
        assert_eq!(graph.node[0].op_type, "Where");
        assert_eq!(
            graph.node[0].attribute[0].name, "mask",
            "attributes round-trip"
        );
        let weight = &graph.initializer[0];
        assert_eq!(weight.data_location, Some(4), "EXTERNAL");
        assert_eq!(
            weight.external_data[0].value, "laya.onnx.data",
            "the weights reference survives"
        );
        assert_eq!(graph.doc_string, "doc");

        let readout: Value =
            serde_json::from_slice(&std::fs::read(dir.join("readout.json")).unwrap()).unwrap();
        assert_eq!(readout["max_len"], 512);
        assert!(
            !dir.join(MANIFEST).exists(),
            "the manifest is not assemble's to write"
        );

        let before = std::fs::read(dir.join("model.onnx")).unwrap();
        let readout_before = std::fs::read(dir.join("readout.json")).unwrap();
        assemble(dir, Preset::Laya).unwrap();
        assert_eq!(std::fs::read(dir.join("model.onnx")).unwrap(), before);
        assert_eq!(
            std::fs::read(dir.join("readout.json")).unwrap(),
            readout_before
        );

        std::fs::remove_file(dir.join("laya.onnx.data")).unwrap();
        let err = assemble(dir, Preset::Laya).unwrap_err();
        assert!(err.to_string().contains("laya.onnx.data"), "{err}");
    }

    #[test]
    fn assemble_refuses_a_graph_without_a_logits_output_or_a_graph_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        downloaded(dir);
        std::fs::write(dir.join("laya.onnx"), onnx_fixture("something_else")).unwrap();
        let err = assemble(dir, Preset::Laya).unwrap_err();
        assert!(matches!(err, Error::ModelArtifact { .. }), "{err}");
        assert!(
            err.to_string().contains(
                "declares no `logits` output; its outputs are: something_else, act_probs"
            ),
            "{err}"
        );
        std::fs::write(dir.join("laya.onnx"), b"not protobuf").unwrap();
        let err = assemble(dir, Preset::Laya).unwrap_err();
        assert!(err.to_string().contains("is not an ONNX model"), "{err}");
    }

    #[test]
    fn resolve_needs_the_manifest_the_pinned_revision_and_every_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("decision");
        let dir = Preset::Laya.artifact_dir(&cache);
        let not_downloaded = |err: Error| {
            assert!(matches!(err, Error::ModelNotDownloaded { .. }), "{err}");
            assert_eq!(
                err.to_string(),
                format!(
                    "decision.model `laya` is a built-in preset that has not been downloaded; \
                     run `argosy models pull laya` (cache: {})",
                    cache.display()
                )
            );
        };
        // An empty cache.
        not_downloaded(resolve(&cache, Preset::Laya).unwrap_err());
        // Assembled but never completed.
        downloaded(&dir);
        assemble(&dir, Preset::Laya).unwrap();
        not_downloaded(resolve(&cache, Preset::Laya).unwrap_err());
        let status = list(&cache);
        assert_eq!(status.len(), 1);
        assert!(!status[0].downloaded);
        assert_eq!(status[0].path, None);

        // Complete.
        write_manifest(&dir, Preset::Laya).unwrap();
        assert_eq!(resolve(&cache, Preset::Laya).unwrap(), dir);
        assert_eq!(list(&cache)[0].path.as_deref(), Some(dir.as_path()));

        // A stale revision under the preset name is not the pinned one.
        std::fs::write(
            dir.join(MANIFEST),
            serde_json::to_vec_pretty(&json!({"preset": "laya", "revision": "0000000000"}))
                .unwrap(),
        )
        .unwrap();
        not_downloaded(resolve(&cache, Preset::Laya).unwrap_err());
        write_manifest(&dir, Preset::Laya).unwrap();

        // A missing file animist loads.
        std::fs::remove_file(dir.join("model.onnx")).unwrap();
        not_downloaded(resolve(&cache, Preset::Laya).unwrap_err());
    }

    #[test]
    fn progress_lines_report_the_start_and_each_five_percent() {
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let handler = ProgressLines::new(
            Preset::Laya,
            Box::new(move |line: &str| sink.lock().unwrap().push(line.to_string())),
        );
        let aggregate = |done: u64, total: u64, rate: Option<f64>| {
            handler.on_progress(&ProgressEvent::Download(DownloadEvent::AggregateProgress {
                bytes_completed: done,
                total_bytes: total,
                bytes_per_sec: rate,
            }));
        };
        handler.on_progress(&ProgressEvent::Download(DownloadEvent::Start {
            total_files: 4,
            total_bytes: 1_000_000_000,
        }));
        // hf-hub's per-file downloads inside the snapshot each announce
        // themselves; only the snapshot's own start is the whole.
        handler.on_progress(&ProgressEvent::Download(DownloadEvent::Start {
            total_files: 1,
            total_bytes: 0,
        }));
        handler.on_progress(&ProgressEvent::Download(DownloadEvent::Start {
            total_files: 1,
            total_bytes: 3_400_000,
        }));
        aggregate(10_000_000, 1_000_000_000, None);
        aggregate(49_999_999, 1_000_000_000, None);
        aggregate(50_000_000, 1_000_000_000, None);
        aggregate(74_000_000, 1_000_000_000, Some(8_000_000.0));
        aggregate(100_000_000, 1_000_000_000, Some(8_000_000.0));
        aggregate(990_000_000, 1_000_000_000, Some(8_000_000.0));
        aggregate(1_000_000_000, 1_000_000_000, Some(8_000_000.0));
        aggregate(1_000_000_000, 1_000_000_000, Some(8_000_000.0));
        handler.on_progress(&ProgressEvent::Download(DownloadEvent::Complete));
        let lines = lines.lock().unwrap().clone();
        assert_eq!(
            lines,
            [
                "downloading receptron/laya-onnx@d42786bdff8a: 4 files, 953.7 MiB",
                "    5%  47.7 MiB / 953.7 MiB",
                "   10%  95.4 MiB / 953.7 MiB (7.6 MiB/s)",
                "   99%  944.1 MiB / 953.7 MiB (7.6 MiB/s)",
                "  100%  953.7 MiB / 953.7 MiB (7.6 MiB/s)",
            ]
        );
    }

    #[test]
    fn sizes_read_as_rounded_units() {
        assert_eq!(approx_size(1_692_649_114), "~1.7 GB");
        assert_eq!(approx_size(0), "~0.0 GB");
        assert_eq!(transfer_size(1 << 20), "1.0 MiB");
        assert_eq!(transfer_size(1_692_649_114), "1.58 GiB");
        assert_eq!(
            short_revision("d42786bdff8a7550316339c5fbf8f46caa83ea1b"),
            "d42786bdff8a"
        );
        assert_eq!(short_revision("abc"), "abc");
    }

    #[test]
    fn pull_reports_an_already_downloaded_preset_without_the_network() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("decision");
        let dir = Preset::Laya.artifact_dir(&cache);
        downloaded(&dir);
        assemble(&dir, Preset::Laya).unwrap();
        write_manifest(&dir, Preset::Laya).unwrap();
        let report = pull(&cache, Preset::Laya, TractRuntime::Cpu, true, |_| {
            panic!("no progress for a complete artifact")
        })
        .unwrap();
        assert_eq!(
            report,
            PullReport {
                path: dir.clone(),
                revision: Preset::Laya.revision().to_string(),
                runtime: TractRuntime::Cpu,
                compile_ms: 0,
                sample: None,
                already_downloaded: true,
            }
        );
        assert!(dir.join("model.onnx").is_file());
    }

    #[test]
    fn errors_stay_send_and_sync_for_the_executor() {
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<Error>();
        assert_send_sync::<hf_hub::HFError>();
    }

    /// The real download, assembly, and a verifying decision: ~1.7 GB and
    /// a multi-minute fetch. `cargo test --all-features -- --ignored pull_laya`.
    #[test]
    #[ignore = "downloads the laya decision model (needs network)"]
    fn pull_laya_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("decision");
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let report = pull(
            &cache,
            Preset::Laya,
            TractRuntime::Auto,
            true,
            move |line| {
                eprintln!("{line}");
                sink.lock().unwrap().push(line.to_string());
            },
        )
        .unwrap();
        assert!(!report.already_downloaded);
        assert_eq!(report.path, Preset::Laya.artifact_dir(&cache));
        assert!(report.compile_ms > 0);
        let sample = report.sample.expect("the model answered");
        assert!(["billing", "technical"].contains(&sample.choice.as_str()));
        assert!(lines.lock().unwrap().iter().any(|l| l.contains("100%")));
        for file in Preset::Laya.files() {
            assert!(report.path.join(file.path).is_file(), "{}", file.path);
        }
        assert_eq!(resolve(&cache, Preset::Laya).unwrap(), report.path);
        let again = pull(&cache, Preset::Laya, TractRuntime::Auto, true, |_| {
            panic!("no progress for a complete artifact")
        })
        .unwrap();
        assert!(again.already_downloaded);
    }
}
