//! Subcommand argument definitions.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};

use argosy::Namespace;
use argosy::config::PackageFormatConfig;
use argosy::package::PackageFormat;

#[derive(Args)]
/// Serve argosys over the Model Context Protocol (stdio; diagnostics on
/// stderr). Tools select the project per call via `cwd`; each project's
/// first use opens it and downloads the embedding model (~90 MB).
pub(super) struct McpArgs {
    /// Toolsets to advertise, comma-separated among `knowledge`,
    /// `review`, and `code` (default: the configured `mcp.toolsets`,
    /// else every compiled-in toolset).
    #[arg(long, value_delimiter = ',')]
    pub(super) toolsets: Option<Vec<String>>,
}

/// Clone an external argosy into this project's imports in the store (under
/// the user state dir, outside the project tree).
#[derive(Args)]
pub(super) struct PullArgs {
    /// Git URL or local path of the argosy repository.
    pub(super) url: String,

    /// The name the import goes by.
    pub(super) name: String,

    /// Install into the user-wide global argosy store instead of this
    /// project's (default: the configured `pull.default_global`).
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    pub(super) global: Option<bool>,
}

/// Move one import's pin to what its tracked ref resolves to now, after
/// reviewing the `skill/` and `styleguide/` diff.
#[derive(Args)]
pub(super) struct UpdateArgs {
    /// The name of the import to update.
    pub(super) name: String,

    /// Operate on the user-wide global store instead of this project's
    /// (default: the configured `pull.default_global`).
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    pub(super) global: Option<bool>,

    /// Follow this branch or tag instead of the recorded one; the pin keeps
    /// following it afterwards.
    #[arg(long)]
    pub(super) reference: Option<String>,

    /// Show the change and exit without moving the pin.
    #[arg(long)]
    pub(super) dry_run: bool,

    /// Apply without asking (required when stdin is not a terminal).
    #[arg(long)]
    pub(super) yes: bool,
}

/// Remove one pulled import: its manifest entry and its pin. Content another
/// project still lists stays stored.
#[derive(Args)]
pub(super) struct RemoveArgs {
    /// The name of the import to remove.
    pub(super) name: String,

    /// Operate on the user-wide global store instead of this project's
    /// (default: the configured `pull.default_global`).
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    pub(super) global: Option<bool>,
}

/// Bring the scope in line with its pins: fetch imports whose pack is missing
/// at their pinned commit, report a carried lockfile that disagrees with the
/// manifest.
#[derive(Args)]
pub(super) struct SyncArgs {
    /// Operate on the user-wide global store instead of this project's
    /// (default: the configured `pull.default_global`).
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    pub(super) global: Option<bool>,

    /// Adopt pins from this lockfile first (for example one carried over
    /// from another machine); its entries replace matching local pins.
    #[arg(long)]
    pub(super) from: Option<PathBuf>,
}

/// Create a new, empty argosy: the `argosy.md` manifest. With a path, an
/// authored bundle in a directory (plus the reserved namespace directories);
/// without one, this project's local bundle in the store.
#[derive(Args)]
pub(super) struct InitArgs {
    /// Directory to initialize (default: this project's local argosy in the
    /// store, under the user state dir).
    pub(super) path: Option<PathBuf>,

    /// Manifest name (default: the target directory's basename).
    #[arg(long)]
    pub(super) name: Option<String>,

    /// Initial manifest description.
    #[arg(long)]
    pub(super) description: Option<String>,
}

/// Validate a bundle and print findings.
#[derive(Args)]
pub(super) struct ValidateArgs {
    /// Directory to validate (default: this project's local argosy in the
    /// store).
    pub(super) path: Option<PathBuf>,

    /// Run only one namespace's checks.
    #[arg(long, value_enum)]
    pub(super) namespace: Option<Ns>,
}

/// Package a bundle into a distributable artifact (validated first). The
/// `memory/` namespace is NEVER included.
#[derive(Args)]
pub(super) struct PackageArgs {
    /// `[SOURCE] DEST`: with one path, that is the destination and the
    /// bundle is this project's local argosy in the store; with two, the
    /// first is a bundle directory to package.
    #[arg(num_args = 1..=2)]
    pub(super) targets: Vec<PathBuf>,

    /// The artifact format (default: the configured `package.format`).
    #[arg(long, value_enum)]
    pub(super) format: Option<Format>,

    /// Also ship the `.argosy/` index cache in the artifact (default:
    /// the configured `package.include_index`).
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    pub(super) include_index: Option<bool>,
}

/// Operate on the project's semantic index (in the store under the user
/// state dir, outside the project tree).
#[derive(Args)]
pub(super) struct IndexArgs {
    #[command(subcommand)]
    pub(super) verb: IndexVerb,
}

#[derive(Subcommand)]
pub(super) enum IndexVerb {
    /// Bring the index in line with the bundles. The first run downloads
    /// the embedding model (~90 MB).
    Build,

    /// Read-only index status and staleness preview.
    Status,

    /// Hybrid retrieval over the index (BM25 + vector similarity, fused).
    Query(QueryArgs),

    /// Score a labeled retrieval dataset against the index (recall@k, MRR);
    /// exits 1 below the dataset's floors unless `--report-only`.
    Eval(EvalArgs),
}

/// A semantic query; repeatable flags allow several values.
#[derive(Args)]
pub(super) struct QueryArgs {
    /// The natural-language query text.
    pub(super) text: String,

    /// Return at most this many hits (default: the configured
    /// `index.default_k`).
    #[arg(short = 'k')]
    pub(super) k: Option<usize>,

    /// Only hits in these namespaces.
    #[arg(long, value_enum)]
    pub(super) namespace: Vec<Ns>,

    /// Only hits from these argosies, by manifest name.
    #[arg(long)]
    pub(super) argosy: Vec<String>,

    /// Only hits whose frontmatter `language` matches exactly.
    #[arg(long)]
    pub(super) language: Option<String>,

    /// Only hits whose frontmatter `category` matches exactly.
    #[arg(long)]
    pub(super) category: Option<String>,

    /// Only hits carrying at least one of these tags.
    #[arg(long)]
    pub(super) tag: Vec<String>,

    /// Only hits whose frontmatter `type` is one of these.
    #[arg(long = "type")]
    pub(super) concept_type: Vec<String>,
}

/// `index eval` parameters: one labeled dataset, optional floor overrides.
#[derive(Args)]
pub(super) struct EvalArgs {
    /// Path to the labeled JSON dataset: `{"k": […], "min": {…}, "queries":
    /// [{"query": …, "expected": ["argosy://…"], "absent": […]}]}`.
    pub(super) dataset: PathBuf,

    /// Override or add a recall floor, formatted `<k>=<floor>`; repeatable.
    #[arg(long = "min-recall", value_name = "K=FLOOR")]
    pub(super) min_recall: Vec<String>,

    /// Override the dataset's MRR floor.
    #[arg(long = "min-mrr", value_name = "FLOOR")]
    pub(super) min_mrr: Option<f32>,

    /// Report scores but exit 0 even below the floors — the calibration escape.
    #[arg(long)]
    pub(super) report_only: bool,
}

/// Convert external material into argosy concepts.
#[derive(Args)]
pub(super) struct ConvertArgs {
    #[command(subcommand)]
    pub(super) format: ConvertFormat,
}

#[derive(Subcommand)]
pub(super) enum ConvertFormat {
    /// Convert legacy YAML styleguide rules into OKF Styleguide Rule
    /// concepts; existing rules are skipped, never overwritten.
    Styleguide(ConvertStyleguideArgs),
}

/// Convert a legacy YAML styleguide directory into OKF rules.
#[derive(Args)]
pub(super) struct ConvertStyleguideArgs {
    /// Directory of legacy YAML rule files.
    pub(super) yaml_dir: PathBuf,

    /// Argosy directory that receives the rules (default: this project's
    /// local argosy in the store).
    pub(super) argosy_path: Option<PathBuf>,
}

/// Load the files of a bundle directory into this project's local argosy.
/// Files the bundle lacks are added; ones already there, byte for byte, are
/// left alone; ones there with other content are refused unless told to
/// replace them. Nothing is deleted.
#[derive(Args)]
pub(super) struct ImportArgs {
    /// The directory to load.
    pub(super) dir: PathBuf,

    /// Replace files that differ from the stored bundle.
    #[arg(long)]
    pub(super) overwrite: bool,
}

/// Write an installed bundle out as ordinary files: a backup, a copy for
/// git, or files to hand-edit and `argosy import` back.
#[derive(Args)]
pub(super) struct ExportArgs {
    /// The local bundle's manifest name, or an import's name.
    pub(super) name: String,

    /// The directory to write, which must not exist.
    pub(super) dest: PathBuf,

    /// Write a kept older version of the local bundle, by the digest
    /// `argosy history` lists.
    #[arg(long, value_name = "DIGEST")]
    pub(super) version: Option<String>,
}

/// List the kept versions of this project's local argosy.
#[derive(Args)]
pub(super) struct HistoryArgs {}

/// Show the resolved user configuration and where it was loaded from.
#[derive(Args)]
pub(super) struct ConfigArgs {}

/// Delete what earlier versions left under the state directory and nothing
/// reads any more: the local bundle directories the migration renamed aside
/// (`default.pre-store`) and the SQLite `index.db` files. Lists what it
/// found first; with a terminal, asks before deleting any of it, and
/// without one deletes nothing unless `--yes` is passed.
#[derive(Args)]
pub(super) struct CleanupArgs {
    /// Delete without asking.
    #[arg(long)]
    pub(super) yes: bool,
}

/// Generate the global catalog of every project the store holds under the
/// argosy state dir (read-only; regenerate rather than hand-edit).
#[derive(Args)]
pub(super) struct CatalogArgs {
    /// Write the markdown catalog to `<state>/README.md`.
    #[arg(long)]
    pub(super) write: bool,

    /// Rewrite home-directory path prefixes as `~` (default: the configured
    /// `catalog.redact_home`).
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    pub(super) redact_home: Option<bool>,
}

/// Install agent definitions for a coding harness.
#[derive(Args)]
pub(super) struct AgentArgs {
    #[command(subcommand)]
    pub(super) verb: AgentVerb,
}

#[derive(Subcommand)]
pub(super) enum AgentVerb {
    /// Write the read-only `reviewer` subagent into the current project's
    /// harness agent directory.
    Reviewer(ReviewerArgs),
}

/// Install the reviewer subagent for one harness.
#[derive(Args)]
pub(super) struct ReviewerArgs {
    /// The coding harness to install the reviewer for.
    pub(super) harness: HarnessOpt,

    /// Replace an existing reviewer definition instead of failing.
    #[arg(long)]
    pub(super) force: bool,
}

/// The built-in decision models `decision.model` can name by preset.
#[cfg(feature = "decision-tract")]
#[derive(Args)]
pub(super) struct ModelsArgs {
    #[command(subcommand)]
    pub(super) verb: ModelsVerb,
}

#[cfg(feature = "decision-tract")]
#[derive(Subcommand)]
pub(super) enum ModelsVerb {
    /// List the built-in decision models and whether they are downloaded.
    List,
    /// Download a built-in decision model into the cache (`laya` is
    /// ~1.7 GB), check every file against its pinned SHA-256, then compile
    /// it and run one sample decision so a broken artifact fails here, not
    /// at the first `ask`.
    Pull(ModelsPullArgs),
}

#[cfg(feature = "decision-tract")]
#[derive(Args)]
pub(super) struct ModelsPullArgs {
    /// The model to pull: a name from `argosy models list`.
    pub(super) name: String,

    /// Skip compiling the graph and running the sample decision.
    #[arg(long)]
    pub(super) no_verify: bool,
}

/// CLI-only selector for the four reserved namespaces (clap-parseable;
/// custom namespaces are not addressable here).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(super) enum Ns {
    Document,
    Skill,
    Memory,
    Styleguide,
}

impl From<Ns> for Namespace {
    fn from(ns: Ns) -> Self {
        match ns {
            Ns::Document => Self::Document,
            Ns::Skill => Self::Skill,
            Ns::Memory => Self::Memory,
            Ns::Styleguide => Self::Styleguide,
        }
    }
}

/// Packaging artifact format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(super) enum Format {
    /// A plain directory tree.
    Dir,
    /// A gzipped tar archive.
    #[value(name = "tar.gz")]
    TarGz,
}

impl From<Format> for PackageFormat {
    fn from(format: Format) -> Self {
        match format {
            Format::Dir => Self::Directory,
            Format::TarGz => Self::TarGz,
        }
    }
}

impl From<PackageFormatConfig> for Format {
    fn from(format: PackageFormatConfig) -> Self {
        match format {
            PackageFormatConfig::Dir => Self::Dir,
            PackageFormatConfig::TarGz => Self::TarGz,
        }
    }
}

/// A coding harness argosy can install agent definitions into. Explicit
/// value names: clap's default kebab-casing would spell OpenCode
/// `open-code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(super) enum HarnessOpt {
    /// OpenCode (`.opencode/agents/`).
    #[value(name = "opencode")]
    OpenCode,
    /// Claude Code (`.claude/agents/`).
    Claude,
    /// Kiro IDE or kiro-cli (`.kiro/agents/`).
    #[value(name = "kiro-cli")]
    KiroCli,
}

impl From<HarnessOpt> for argosy::Harness {
    fn from(opt: HarnessOpt) -> Self {
        match opt {
            HarnessOpt::OpenCode => Self::OpenCode,
            HarnessOpt::Claude => Self::Claude,
            HarnessOpt::KiroCli => Self::KiroCli,
        }
    }
}
