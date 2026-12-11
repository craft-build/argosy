//! Subcommand handlers: argument parsing + one library call + output
//! formatting. Any real logic here is a bug — it belongs in the library.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::SystemTime;

#[cfg(feature = "default-index")]
use argosy::index::{EvalDataset, Filter};
use argosy::package::{PackageOptions, PackageReport};
#[cfg(feature = "default-index")]
use argosy::store::IndexState;
use argosy::store::imports::{Change, Scope, SyncStatus};
use argosy::store::{EnsureReport, Project, Store};
use argosy::{Argosy, LocalArgosy, Namespace, StoredArgosy, ValidationReport};

use crate::cli::args::*;
#[cfg(feature = "default-index")]
use crate::cli::embed_cache_override;
use crate::cli::{Output, current_dir};
use argosy::Config;
use argosy::Result;

pub(super) fn cmd_init(out: &Output, args: &InitArgs) -> Result<ExitCode> {
    let Some(path) = &args.path else {
        return init_in_store(out, args);
    };
    // An authored bundle in a directory: the name defaults to the directory's.
    let local = LocalArgosy::init(path, args.name.as_deref(), args.description.as_deref())?;
    let manifest = local.manifest();
    if out.json {
        out.json(&serde_json::json!({
            "name": manifest.name(),
            "argosy_version": manifest.argosy_version(),
            "path": path,
        }))?;
    } else {
        out.note(&format!(
            "created {} {} at {}",
            manifest.name(),
            manifest.argosy_version(),
            path.display()
        ));
    }
    Ok(ExitCode::SUCCESS)
}

/// `argosy init` with no path: this project's local bundle in the store,
/// named after the project directory.
fn init_in_store(out: &Output, args: &InitArgs) -> Result<ExitCode> {
    let root = current_dir()?;
    let project = project(out)?;
    let name = match &args.name {
        Some(name) => name.clone(),
        None => root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| argosy::Error::Validation {
                reason: format!(
                    "cannot derive a bundle name from `{}` (no final directory component); \
                     pass `--name`",
                    root.display()
                ),
            })?,
    };
    let local = StoredArgosy::init(
        project.store(),
        project.slug(),
        &name,
        args.description.as_deref(),
    )?;
    let argosy = local.argosy()?;
    let manifest = argosy.manifest();
    if out.json {
        out.json(&serde_json::json!({
            "name": manifest.name(),
            "argosy_version": manifest.argosy_version(),
            "slug": project.slug(),
        }))?;
    } else {
        out.note(&format!(
            "created {} {} in the store (project `{}`)",
            manifest.name(),
            manifest.argosy_version(),
            project.slug()
        ));
    }
    Ok(ExitCode::SUCCESS)
}

/// What opening a project brought over from before the store, said once on
/// stderr: the JSON contract on stdout stays whole.
fn note_migration(out: &Output, project: &Project) {
    for note in project.migration().notes() {
        out.info(&format!("argosy: {note}"));
    }
}

/// The project at the process working directory, opened against the user's
/// store. Its first open brings over whatever an earlier argosy installed
/// there; it fails before anything is listed if that cannot be done.
fn project(out: &Output) -> Result<Project> {
    let root = current_dir()?;
    let project = Project::open(&root)?;
    note_migration(out, &project);
    Ok(project)
}

/// The project and its local bundle, or the instruction to create one.
fn local(out: &Output) -> Result<(Project, StoredArgosy)> {
    let project = project(out)?;
    let local = StoredArgosy::open(project.store(), project.slug())?;
    Ok((project, local))
}

/// The store and the scope a pull, update, remove or sync acts on. The
/// global scope first takes over the checkouts an earlier argosy left
/// beside it.
fn scope(out: &Output, global: bool) -> Result<(Store, Scope)> {
    if !global {
        let project = project(out)?;
        return Ok((project.store().clone(), Scope::project(project.slug())));
    }
    let state = argosy::pull::state_dir()?;
    let store = Store::at(&state)?;
    for note in store.migrate_globals(&state)?.notes() {
        out.info(&format!("argosy: {note}"));
    }
    Ok((store, Scope::Global))
}

/// What a project's index is built with, from the configuration.
#[cfg(feature = "default-index")]
fn settings(config: &Config) -> argosy::store::EngineSettings {
    argosy::store::EngineSettings {
        chunk: config.chunk_config(),
        namespaces: None,
    }
}

/// Indexes a project after a pull, an update or a sync changed what it can
/// see. The caller reports a failure as a warning: the bundle is stored.
#[cfg(feature = "default-index")]
fn build(store: &Store, slug: &str, config: &Config) -> Result<EnsureReport> {
    let mut engine = argosy::store::ProjectEngine::open(
        store,
        slug,
        runtime_provider(config)?,
        settings(config),
    )?;
    engine.ensure_indexed(|_| {})
}

#[cfg(not(feature = "default-index"))]
fn build(_store: &Store, _slug: &str, _config: &Config) -> Result<EnsureReport> {
    Err(argosy::Error::Validation {
        reason: "this `argosy` binary was built without the `default-index` feature".to_string(),
    })
}

/// The specs still in use, so a `remove` cleaning up storage keeps every
/// segment a session could load: the two the configuration builds.
#[cfg(feature = "default-index")]
fn wanted_specs(config: &Config) -> Result<std::collections::HashSet<argosy::store::Digest>> {
    use argosy::index::LEXICAL_ONLY_MODEL_ID;
    use argosy::store::specs;
    use std::collections::HashSet;

    let model = match config.index.search_mode {
        argosy::config::SearchModeConfig::Hybrid => provider_spec(config)?.model_id(),
        argosy::config::SearchModeConfig::Lexical => LEXICAL_ONLY_MODEL_ID.to_string(),
    };
    let (vectors, lexical) = specs(&model, &config.chunk_config());
    Ok(HashSet::from([vectors.id(), lexical.id()]))
}

#[cfg(not(feature = "default-index"))]
fn wanted_specs(config: &Config) -> Result<std::collections::HashSet<argosy::store::Digest>> {
    // No model here to name the vectors spec; the lexical one is known.
    Ok(std::collections::HashSet::from([argosy::store::specs(
        "",
        &config.chunk_config(),
    )
    .1
    .id()]))
}

pub(super) fn cmd_pull(out: &Output, config: &Config, args: &PullArgs) -> Result<ExitCode> {
    let global = args.global.unwrap_or(config.pull.default_global);
    let (store, scope) = scope(out, global)?;
    let pulled =
        argosy::store::imports::pull(&store, &scope, &args.name, &args.url, |store, slug| {
            build(store, slug, config)
        })?;
    for warning in &pulled.warnings {
        out.warn(warning);
    }
    if out.json {
        out.json(&serde_json::json!({
            "name": pulled.name,
            "argosy_version": pulled.argosy_version,
            "import": args.name,
            "pack": pulled.pack,
            "commit": pulled.pin.commit,
            "reference": pulled.pin.reference,
            "url": pulled.pin.url,
            "integrity": pulled.pin.integrity.to_string(),
            "global": global,
            "change": match pulled.change {
                Change::Added => "added",
                Change::Moved => "moved",
                Change::Unchanged => "unchanged",
            },
            "warnings": pulled.warnings,
            "index": pulled.index,
        }))?;
    } else {
        out.note(&format!(
            "pulled {} {} into {} as `{}` (integrity: {}, commit: {})",
            pulled.name,
            pulled.argosy_version,
            in_words(&scope),
            args.name,
            pulled.pin.integrity,
            short(&pulled.pin.commit),
        ));
    }
    Ok(ExitCode::SUCCESS)
}

/// Where a scope is, for messages.
fn in_words(scope: &Scope) -> &'static str {
    match scope {
        Scope::Global => "the global store",
        Scope::Project(_) => "this project's imports",
    }
}

/// The first 12 hex digits of a commit.
fn short(commit: &str) -> &str {
    &commit[..12.min(commit.len())]
}

/// One line of the change summary shared by update's human and JSON faces.
fn update_summary_line(plan: &argosy::pull::UpdatePlan) -> String {
    format!(
        "{}: {} → {} (skill: {}, styleguide: {}, other: {} file{})",
        plan.name,
        plan.from_commit
            .as_deref()
            .map(short)
            .unwrap_or("no commit"),
        short(&plan.to_commit),
        plan.counts.skill,
        plan.counts.styleguide,
        plan.counts.other,
        if plan.counts.total() == 1 { "" } else { "s" },
    )
}

/// Asks a yes-or-no question on the terminal; reads one line.
fn confirm() -> Result<bool> {
    let mut stdin = std::io::stdin().lock();
    let mut answer = String::new();
    let read = std::io::BufRead::read_line(&mut stdin, &mut answer).map_err(|source| {
        argosy::Error::Io {
            path: "<stdin>".into(),
            source,
        }
    })?;
    Ok(read > 0 && matches!(answer.trim(), "y" | "Y" | "yes"))
}

pub(super) fn cmd_update(out: &Output, config: &Config, args: &UpdateArgs) -> Result<ExitCode> {
    use argosy::store::imports::PreparedUpdate;

    let global = args.global.unwrap_or(config.pull.default_global);
    let (store, scope) = scope(out, global)?;
    let prepared = argosy::store::imports::prepare_update(
        &store,
        &scope,
        &args.name,
        args.reference.as_deref(),
    )?;
    let plan = match &prepared {
        PreparedUpdate::UpToDate { plan, .. } => plan.clone(),
        PreparedUpdate::Ready(update) => update.plan().clone(),
    };

    // One JSON document per run: the plan when nothing is applied, the
    // result otherwise. Human mode shows the diff up front.
    let json_plan = |applied: bool, extra: serde_json::Value| {
        let mut document = serde_json::json!({
            "name": plan.name,
            "url": plan.url,
            "reference": plan.reference,
            "from_commit": plan.from_commit,
            "to_commit": plan.to_commit,
            "up_to_date": plan.up_to_date,
            "applied": applied,
            "counts": {
                "skill": plan.counts.skill,
                "styleguide": plan.counts.styleguide,
                "other": plan.counts.other,
            },
            "review_diff": plan.review_diff,
        });
        if let (serde_json::Value::Object(document), serde_json::Value::Object(extra)) =
            (&mut document, extra)
        {
            document.extend(extra);
        }
        document
    };

    if !out.json {
        if plan.up_to_date {
            out.note(&format!(
                "`{}` is already at {} (`{}` unchanged)",
                plan.name,
                short(&plan.to_commit),
                plan.reference
            ));
        } else {
            out.note(&format!("update {}", update_summary_line(&plan)));
            if !plan.review_diff.is_empty() {
                // The diff is the review artifact: stdout even under --quiet.
                print!("{}", plan.review_diff);
            }
        }
    }

    // An up-to-date import reconciles `argosy.lock`: one that lags behind
    // the manifest (a crash between the two writes, a hand edit) is written
    // back from it, so `sync` and `update` always converge.
    match prepared {
        PreparedUpdate::UpToDate {
            lockfile_rewritten, ..
        } => {
            if lockfile_rewritten {
                out.note(&format!(
                    "reconciled the pin for `{}` in `argosy.lock`",
                    args.name
                ));
            }
            if out.json {
                out.json(&json_plan(false, serde_json::json!({})))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        PreparedUpdate::Ready(_) => update_apply(out, config, args, prepared, json_plan),
    }
}

/// The applying half of `argosy update`, once there is a candidate.
fn update_apply(
    out: &Output,
    config: &Config,
    args: &UpdateArgs,
    prepared: argosy::store::imports::PreparedUpdate,
    json_plan: impl Fn(bool, serde_json::Value) -> serde_json::Value,
) -> Result<ExitCode> {
    let argosy::store::imports::PreparedUpdate::Ready(update) = prepared else {
        unreachable!("an up-to-date plan returned before this")
    };
    if args.dry_run {
        out.note("dry run: the pin was not moved");
        if out.json {
            out.json(&json_plan(false, serde_json::json!({})))?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    if !args.yes {
        if !std::io::stdin().is_terminal() {
            return Err(argosy::Error::Validation {
                reason: "refusing to move the pin without confirmation: pass `--yes`, \
                         or `--dry-run` to preview"
                    .to_string(),
            });
        }
        eprint!("move the pin? [y/N] ");
        std::io::stderr().flush().ok();
        if !confirm()? {
            out.note("left as-is; nothing was changed");
            return Ok(ExitCode::SUCCESS);
        }
    }

    let applied = update.apply(|store, slug| build(store, slug, config))?;
    for warning in &applied.warnings {
        out.warn(warning);
    }
    if out.json {
        out.json(&json_plan(
            true,
            serde_json::json!({ "pack": applied.pack, "warnings": applied.warnings, "index": applied.index }),
        ))?;
    } else {
        out.note(&format!(
            "moved the pin: {} now at {}",
            applied.plan.name,
            short(&applied.plan.to_commit)
        ));
    }
    Ok(ExitCode::SUCCESS)
}

pub(super) fn cmd_remove(out: &Output, config: &Config, args: &RemoveArgs) -> Result<ExitCode> {
    let global = args.global.unwrap_or(config.pull.default_global);
    let (store, scope) = scope(out, global)?;
    let removed =
        argosy::store::imports::remove(&store, &scope, &args.name, &wanted_specs(config)?)?;
    for warning in &removed.warnings {
        out.warn(warning);
    }
    if out.json {
        out.json(&serde_json::json!({
            "removed": args.name,
            "global": global,
            "commit": removed.pin.commit,
            "pack": removed.pack,
            "freed": removed.freed,
            "warnings": removed.warnings,
        }))?;
    } else {
        out.note(&format!(
            "removed `{}` from {} (was at {}; {} file(s) freed)",
            args.name,
            in_words(&scope),
            short(&removed.pin.commit),
            removed.freed
        ));
    }
    Ok(ExitCode::SUCCESS)
}

pub(super) fn cmd_sync(out: &Output, config: &Config, args: &SyncArgs) -> Result<ExitCode> {
    let global = args.global.unwrap_or(config.pull.default_global);
    let (store, scope) = scope(out, global)?;
    let report =
        argosy::store::imports::sync(&store, &scope, args.from.as_deref(), |store, slug| {
            build(store, slug, config)
        })?;
    if report.adopted > 0 {
        out.note(&format!(
            "adopted {} pin(s) from the carried lockfile",
            report.adopted
        ));
    }
    if out.json {
        out.json(&serde_json::json!({
            "results": report.outcomes,
            "adopted": report.adopted,
            "lockfile_rewritten": report.lockfile_rewritten,
            "pulled": count(&report.outcomes, SyncStatus::Pulled),
            "at_pin": count(&report.outcomes, SyncStatus::AtPin),
            "drifted": count(&report.outcomes, SyncStatus::Drifted),
            "failed": report.outcomes.iter().filter(|o| o.status.is_failure()).count(),
            "warnings": report.warnings,
            "index": report.index,
        }))?;
    } else {
        if report.outcomes.is_empty() {
            out.note("no pins recorded; `argosy pull` an import first");
        }
        for outcome in &report.outcomes {
            out.note(&format!(
                "{:<17} {}{}",
                outcome.status,
                outcome.name,
                outcome
                    .detail
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default()
            ));
        }
        let (pulled, at_pin, drifted) = (
            count(&report.outcomes, SyncStatus::Pulled),
            count(&report.outcomes, SyncStatus::AtPin),
            count(&report.outcomes, SyncStatus::Drifted),
        );
        let failed = report
            .outcomes
            .iter()
            .filter(|o| o.status.is_failure())
            .count();
        out.note(&format!(
            "sync: {pulled} pulled, {at_pin} at pin, {drifted} drifted, {failed} failed"
        ));
    }
    for warning in &report.warnings {
        out.warn(warning);
    }
    Ok(if report.outcomes.iter().any(|o| o.status.is_failure()) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn count(outcomes: &[argosy::store::imports::SyncOutcome], status: SyncStatus) -> usize {
    outcomes.iter().filter(|o| o.status == status).count()
}

pub(super) fn cmd_validate(out: &Output, args: &ValidateArgs) -> Result<ExitCode> {
    // A directory is validated as it stands, however broken. The project's
    // stored bundle has to open first: when it does not, the error names the
    // store and what to do.
    let (report, name_version) = match &args.path {
        Some(path) => {
            let report = match args.namespace {
                None => Argosy::validate(path),
                // The skill and styleguide scopes need an open bundle; the
                // document and memory scopes filter the unscoped report, so a
                // directory that will not open still reports its findings.
                Some(ns @ (Ns::Document | Ns::Memory)) => {
                    scoped(ns, None, || Argosy::validate(path))
                }
                Some(ns) => scoped(ns, Some(&Argosy::open(path)?), || Argosy::validate(path)),
            };
            (report, Argosy::open(path).ok().as_ref().map(named))
        }
        None => {
            let (_, local) = local(out)?;
            let argosy = local.argosy()?;
            let report = match args.namespace {
                None => argosy.validate_opened(),
                Some(ns) => scoped(ns, Some(&argosy), || argosy.validate_opened()),
            };
            (report, Some(named(&argosy)))
        }
    };

    let conformant = report.is_conformant();
    if out.json {
        out.json(&report)?;
    } else if !conformant {
        print!("{report}");
    } else if let Some((name, version)) = name_version {
        out.note(&format!("OK: {name} {version}"));
    } else {
        out.note("OK");
    }
    Ok(if conformant {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// An opened bundle's name and version, for the `OK` line.
fn named(argosy: &Argosy) -> (String, String) {
    (
        argosy.manifest().name().to_string(),
        argosy.manifest().argosy_version().to_string(),
    )
}

/// One namespace's checks. The skill and styleguide scopes need the open
/// bundle; the document and memory scopes filter `whole`, the unscoped
/// report: bundle-level findings (no path) always survive the filter, so a
/// bundle with no `argosy.md` never validates "OK" under any scope.
fn scoped(
    ns: Ns,
    argosy: Option<&Argosy>,
    whole: impl FnOnce() -> ValidationReport,
) -> ValidationReport {
    match ns {
        Ns::Skill => ValidationReport::from_findings(
            argosy
                .expect("the skill scope opens the bundle")
                .validate_skills(),
        ),
        Ns::Styleguide => ValidationReport::from_findings(
            argosy
                .expect("the styleguide scope opens the bundle")
                .validate_styleguide(),
        ),
        ns @ (Ns::Document | Ns::Memory) => {
            let dir = Namespace::from(ns).as_dir_name().to_string();
            let findings = whole()
                .findings()
                .iter()
                .filter(|f| {
                    f.path
                        .as_ref()
                        .is_none_or(|p| p.starts_with(Path::new(&dir)))
                })
                .cloned()
                .collect();
            ValidationReport::from_findings(findings)
        }
    }
}

pub(super) fn cmd_package(out: &Output, config: &Config, args: &PackageArgs) -> Result<ExitCode> {
    let source = match args.targets.as_slice() {
        [dest] => Source::Stored(dest),
        [source, dest] => Source::Directory(source, dest),
        _ => unreachable!("clap takes one or two paths"),
    };
    let dest = source.dest();
    // Gate packaging on validation: a broken bundle fails with its validation
    // errors on stderr.
    let report = match &source {
        Source::Directory(path, _) => Argosy::validate(path),
        Source::Stored(_) => local(out)?.1.argosy()?.validate_opened(),
    };
    if !report.is_conformant() {
        if out.json {
            out.json(&report)?;
        } else {
            eprint!("{report}");
        }
        return Ok(ExitCode::FAILURE);
    }
    let argosy = match &source {
        Source::Directory(path, _) => Argosy::open(path)?,
        Source::Stored(_) => local(out)?.1.argosy()?,
    };
    let include_index = args.include_index.unwrap_or(config.package.include_index);
    if include_index {
        out.warn(
            "`--include-index` has no effect any more: the index is kept in the store, outside \
             the bundle",
        );
    }
    let options = PackageOptions {
        include_index,
        format: args
            .format
            .unwrap_or_else(|| Format::from(config.package.format))
            .into(),
    };
    let report: PackageReport = argosy::package::package(&argosy, dest, &options)?;
    if out.json {
        out.json(&report)?;
    } else {
        out.note(&format!(
            "packaged {} {}: {} file(s)",
            report.name, report.argosy_version, report.files_copied
        ));
    }
    for warning in &report.warnings {
        out.warn(warning);
    }
    Ok(ExitCode::SUCCESS)
}

/// Where `argosy package` reads its bundle from.
enum Source<'a> {
    /// This project's local bundle in the store; the path is the destination.
    Stored(&'a Path),
    /// An authored bundle in a directory, then the destination.
    Directory(&'a Path, &'a Path),
}

impl Source<'_> {
    /// Where the artifact goes.
    fn dest(&self) -> &Path {
        match self {
            Self::Stored(dest) | Self::Directory(_, dest) => dest,
        }
    }
}

// `config` only feeds the index a write brings up to date.
#[cfg_attr(not(feature = "default-index"), allow(unused_variables))]
pub(super) fn cmd_convert(out: &Output, config: &Config, args: &ConvertArgs) -> Result<ExitCode> {
    match &args.format {
        ConvertFormat::Styleguide(imp) => {
            // An explicit directory is an authored bundle; without one the
            // rules go to this project's local bundle in the store, which
            // has to exist.
            let (report, project) = match &imp.argosy_path {
                Some(path) => {
                    let local = LocalArgosy::open(path)?;
                    (
                        argosy::package::import_styleguide_yaml(&local, &imp.yaml_dir)?,
                        None,
                    )
                }
                None => {
                    let (project, local) = local(out)?;
                    (
                        argosy::package::import_styleguide_yaml_stored(&local, &imp.yaml_dir)?,
                        Some(project),
                    )
                }
            };
            // An existing directory with no YAML files is almost always a
            // wrong path spelling; warn rather than a silent "written: 0".
            if report.yaml_files_seen == 0 && report.findings.is_empty() {
                out.warn(&format!(
                    "no .yaml or .yml files found in {} — nothing imported (check the path)",
                    imp.yaml_dir.display()
                ));
            }
            if out.json {
                out.json(&report)?;
            } else {
                out.note(&format!(
                    "written: {} rule(s); skipped (existing): {}",
                    report.written,
                    report.skipped_existing.len()
                ));
                for skipped in &report.skipped_existing {
                    out.note(&format!("skipped: {skipped}"));
                }
                if !report.findings.is_empty() {
                    print!(
                        "{}",
                        ValidationReport::from_findings(report.findings.clone())
                    );
                }
            }
            // Without this, imported rules stay invisible to search until
            // the next MCP session or `argosy index build`; a failed build
            // degrades retrieval without undoing the import.
            if report.written > 0
                && report.findings.is_empty()
                && let Some(project) = &project
            {
                #[cfg(feature = "default-index")]
                if let Some(reconciled) = index_if_built(out, config, project) {
                    out.note(&format!(
                        "index: {} bundle(s) built, {} already current",
                        reconciled.built.len(),
                        reconciled.unchanged
                    ));
                }
            }
            Ok(if report.findings.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
    }
}

/// Loads a bundle directory's files into this project's local bundle.
pub(super) fn cmd_import(out: &Output, config: &Config, args: &ImportArgs) -> Result<ExitCode> {
    let (project, local) = local(out)?;
    let name = local.name()?;
    let report = local.import(&args.dir, args.overwrite)?;
    let indexed = index_if_built(out, config, &project);
    if out.json {
        out.json(&serde_json::json!({
            "name": name,
            "added": report.added,
            "unchanged": report.unchanged,
            "replaced": report.replaced,
            "indexed": indexed.is_some(),
        }))?;
    } else {
        out.note(&format!(
            "imported into {name}: {} added, {} unchanged, {} replaced",
            report.added.len(),
            report.unchanged,
            report.replaced.len()
        ));
        out.note(&match indexed {
            Some(_) => "index brought up to date".to_string(),
            None => "not indexed yet — `argosy index build` does that".to_string(),
        });
    }
    Ok(ExitCode::SUCCESS)
}

/// Brings a project's index in line after `import` or `convert` wrote to
/// its local bundle, when the project already has one. Neither command
/// forces a model download where no index exists yet: a session indexes at
/// open, and `argosy index build` says so.
///
/// The write is committed before this runs, so nothing here fails the
/// command: a build that cannot run is a warning.
#[cfg(feature = "default-index")]
fn index_if_built(out: &Output, config: &Config, project: &Project) -> Option<EnsureReport> {
    if !project.store().has_index(project.slug()) {
        return None;
    }
    let warn = |out: &Output, error: &argosy::Error| -> Option<EnsureReport> {
        out.warn(&format!(
            "the files are in, but the index was not brought up to date ({error:#}); `argosy \
             index build` says why"
        ));
        None
    };
    let provider = match runtime_provider(config) {
        Ok(provider) => provider,
        Err(error) => return warn(out, &error),
    };
    note_model_load(out, &provider);
    let indexed = argosy::store::ProjectEngine::open(
        project.store(),
        project.slug(),
        provider,
        settings(config),
    )
    .and_then(|mut engine| engine.ensure_indexed(|_| {}));
    match indexed {
        Ok(report) => {
            for error in &report.errors {
                out.warn(&format!(
                    "`{}` could not be indexed: {}",
                    error.bundle, error.reason
                ));
            }
            Some(report)
        }
        Err(error) => warn(out, &error),
    }
}

#[cfg(not(feature = "default-index"))]
fn index_if_built(_out: &Output, _config: &Config, _project: &Project) -> Option<EnsureReport> {
    None
}

/// Writes an installed bundle out as files.
pub(super) fn cmd_export(out: &Output, args: &ExportArgs) -> Result<ExitCode> {
    let project = project(out)?;
    let version = args
        .version
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|_| argosy::Error::Validation {
            reason: format!(
                "--version must be a digest `argosy history` lists (64 hex digits), got `{}`",
                args.version.as_deref().unwrap_or_default()
            ),
        })?;
    let exported = project
        .store()
        .export(project.slug(), &args.name, version, &args.dest)?;
    if out.json {
        out.json(&exported)?;
    } else {
        out.note(&format!(
            "exported {} {} ({} file(s)) to {}",
            exported.name,
            exported
                .argosy_version
                .as_ref()
                .map_or("<unreadable manifest>".to_string(), ToString::to_string),
            exported.files,
            exported.path.display()
        ));
        if exported.origin == argosy::store::Origin::Local
            && exported.version != current_version(&project)?
        {
            out.note("this is a kept older version: import it back with `argosy import --overwrite` to make it current");
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The local bundle's current version, when it has one.
fn current_version(project: &Project) -> Result<argosy::store::Digest> {
    Ok(project
        .store()
        .manifest(&Scope::project(project.slug()))?
        .local
        .map_or_else(|| argosy::store::Digest::of(&[]), |local| local.pack))
}

/// Lists the kept versions of this project's local bundle.
pub(super) fn cmd_history(out: &Output, _args: &HistoryArgs) -> Result<ExitCode> {
    let project = project(out)?;
    let scope = Scope::project(project.slug());
    let current = project.store().manifest(&scope)?.local;
    let history = project.store().history(project.slug())?;
    let name = match &current {
        Some(_) => StoredArgosy::open(project.store(), project.slug())?.name()?,
        None => "<no local bundle>".to_string(),
    };
    let secs = |time: SystemTime| {
        time.duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    };
    if out.json {
        out.json(&serde_json::json!({
            "name": name,
            "current": current.map(|local| serde_json::json!({
                "version": local.pack,
                "since_secs": secs(local.since),
            })),
            "versions": history.iter().map(|kept| serde_json::json!({
                "version": kept.version.pack,
                "since_secs": secs(kept.version.since),
                "saved_secs": secs(kept.version.saved),
                "changed": kept.changed,
            })).collect::<Vec<_>>(),
        }))?;
    } else {
        out.note(&format!(
            "{name}: {} kept version(s) before the current one",
            history.len()
        ));
        if let Some(current) = &current {
            out.note(&format!("  current  {}", current.pack));
        }
        for kept in &history {
            out.note(&format!(
                "  {}  saved {}  changed: {}",
                kept.version.pack,
                ago(kept.version.saved),
                if kept.changed.is_empty() {
                    "<none listed>".to_string()
                } else {
                    kept.changed.join(", ")
                }
            ));
        }
        if let Some(kept) = history.first() {
            out.note(&format!(
                "export one with `argosy export {name} <dir> --version {}`",
                kept.version.pack
            ));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// How long ago a time was, in words.
fn ago(time: SystemTime) -> String {
    match time.elapsed() {
        Ok(passed) if passed.as_secs() < 60 => "just now".to_string(),
        Ok(passed) if passed.as_secs() < 3_600 => {
            format!("{} minute(s) ago", passed.as_secs() / 60)
        }
        Ok(passed) if passed.as_secs() < 86_400 => {
            format!("{} hour(s) ago", passed.as_secs() / 3_600)
        }
        Ok(passed) => format!("{} day(s) ago", passed.as_secs() / 86_400),
        Err(_) => "in the future".to_string(),
    }
}

/// Builds and prints (or writes) the global catalog; a read-only look at
/// the store's manifests, and only `--write` touches disk (the catalog file).
pub(super) fn cmd_catalog(out: &Output, config: &Config, args: &CatalogArgs) -> Result<ExitCode> {
    use argosy::catalog::{CatalogOptions, redact_home, render_markdown, write};

    let state_root = argosy::pull::state_dir()?;
    let mut catalog = argosy::catalog::build(&state_root, &CatalogOptions::from_config(config))?;
    let redact = args.redact_home.unwrap_or(config.catalog.redact_home);
    if redact && let Some(home) = argosy::config::home_dir() {
        redact_home(&mut catalog, &home);
    }

    let written = if args.write {
        Some(write(&state_root, &catalog)?)
    } else {
        None
    };

    if out.json {
        out.json(&catalog)?;
    } else if written.is_none() {
        print!("{}", render_markdown(&catalog));
    }
    if let Some(path) = written {
        out.note(&format!("wrote catalog to {}", path.display()));
    }
    Ok(ExitCode::SUCCESS)
}

/// `bytes` in the largest of B, KiB, MiB and GiB that keeps it under 1,024.
fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    if unit == "B" {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {unit}")
    }
}

/// Lists what earlier versions left under the state directory and deletes it
/// once the person at the terminal says so, or `--yes` says so for them.
/// Nothing is deleted that was not listed; with no terminal to ask and no
/// `--yes`, nothing is deleted at all.
pub(super) fn cmd_cleanup(out: &Output, args: &CleanupArgs) -> Result<ExitCode> {
    use argosy::store::cleanup::{Leftover, leftovers, remove};

    let state = argosy::pull::state_dir()?;
    let found = leftovers(&state)?;
    if !out.json {
        if found.is_empty() {
            out.note("nothing to clean up");
            return Ok(ExitCode::SUCCESS);
        }
        out.note(&format!("under {}:", state.display()));
        for leftover in &found {
            out.note(&format!(
                "  {:>9}  {}  ({}, project `{}`)",
                size(leftover.bytes),
                leftover.path.display(),
                leftover.kind.describe(),
                leftover.project
            ));
        }
        let total: u64 = found.iter().map(|leftover| leftover.bytes).sum();
        out.note(&format!(
            "{} thing(s), {} in total",
            found.len(),
            size(total)
        ));
    }

    // `(what happened, whether nobody could be asked)`.
    let (removal, unasked) = if args.yes {
        (Some(remove(&found)), false)
    } else if !std::io::stdin().is_terminal() {
        (None, true)
    } else {
        eprint!("delete these? [y/N] ");
        std::io::stderr().flush().ok();
        (confirm()?.then(|| remove(&found)), false)
    };
    let outcome = removal.clone().unwrap_or_default();
    for (_, why) in &outcome.failed {
        out.warn(&format!("could not delete {why}"));
    }
    if unasked && !found.is_empty() {
        out.info("nothing was deleted: run again with `--yes` to delete these");
    }
    if out.json {
        let listed = |leftovers: &[Leftover]| {
            leftovers
                .iter()
                .map(|leftover| {
                    serde_json::json!({
                        "kind": leftover.kind,
                        "path": leftover.path,
                        "project": leftover.project,
                        "bytes": leftover.bytes,
                    })
                })
                .collect::<Vec<_>>()
        };
        out.json(&serde_json::json!({
            "state_dir": state,
            "leftovers": listed(&found),
            "deleted": listed(&outcome.removed),
            "failed": outcome.failed.iter().map(|(leftover, why)| serde_json::json!({
                "path": leftover.path,
                "reason": why,
            })).collect::<Vec<_>>(),
            "freed_bytes": outcome.freed,
        }))?;
    } else {
        match (&removal, found.is_empty()) {
            (Some(_), _) => out.note(&format!(
                "deleted {} thing(s), {} freed",
                outcome.removed.len(),
                size(outcome.freed)
            )),
            (None, false) if !unasked => out.note("nothing was deleted"),
            (None, _) => {}
        }
    }
    Ok(if outcome.failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub(super) fn cmd_agent(out: &Output, args: &AgentArgs) -> Result<ExitCode> {
    match &args.verb {
        AgentVerb::Reviewer(reviewer) => {
            // Agent definitions are harness config, so no argosy needs to exist here.
            let root = current_dir()?;
            let report = argosy::setup_reviewer(reviewer.harness.into(), &root, reviewer.force)?;
            if out.json {
                out.json(&report)?;
            } else {
                let verb = if report.overwritten {
                    "replaced"
                } else {
                    "created"
                };
                out.note(&format!(
                    "{verb} reviewer agent for {} at {}",
                    report.harness,
                    report.path.display()
                ));
                // Without the MCP server the reviewer degrades to
                // ungrounded review — a hint, not a warning.
                out.note(
                    "note: the reviewer grounds findings in styleguide rules via the argosy \
                     MCP server (`argosy mcp` on stdio) — register it with the harness to \
                     enable rule grounding",
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Terminal-only build progress; never writes to stdout or to redirected
/// stderr. A trailing newline is emitted even if reconciliation fails.
#[cfg(feature = "default-index")]
struct IndexProgress {
    enabled: bool,
    displayed: bool,
}

#[cfg(feature = "default-index")]
impl IndexProgress {
    fn new(out: &Output) -> Self {
        use std::io::IsTerminal;
        Self {
            enabled: !out.quiet && std::io::stderr().is_terminal(),
            displayed: false,
        }
    }

    fn update(&mut self, completed: usize, total: usize) {
        if !self.enabled || total == 0 {
            return;
        }
        use std::io::Write;
        let width = total.to_string().len();
        let _ = write!(
            std::io::stderr(),
            "\rargosy: embedding {completed:width$}/{total} passages"
        );
        let _ = std::io::stderr().flush();
        self.displayed = true;
    }
}

#[cfg(feature = "default-index")]
impl Drop for IndexProgress {
    fn drop(&mut self) {
        if self.displayed {
            eprintln!();
        }
    }
}

#[cfg(feature = "default-index")]
pub(super) fn cmd_index(out: &Output, config: &Config, args: &IndexArgs) -> Result<ExitCode> {
    use argosy::index::Query;

    // The project must have a local bundle before any answer makes sense —
    // otherwise "no index" would mask "not a project".
    let (project, local) = local(out)?;
    let name = local.name()?;
    let provider = runtime_provider(config)?;
    let mut engine = argosy::store::ProjectEngine::open(
        project.store(),
        project.slug(),
        provider,
        settings(config),
    )?;

    match &args.verb {
        IndexVerb::Status => {
            // `status` reads what is on disk and builds nothing.
            let status = engine.status()?;
            if !status.any_indexed() {
                out.note(&format!(
                    "no index for `{name}` yet — run `argosy index build`"
                ));
                if out.json {
                    out.json(
                        &serde_json::json!({ "index": null, "store": project.store().root() }),
                    )?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            if out.json {
                out.json(&serde_json::json!({
                    "store": project.store().root(),
                    "model_id": status.model_id,
                    "complete": status.complete,
                    "bundles": status.bundles,
                    "excluded": status.excluded,
                }))?;
            } else {
                out.note(&format!("model: {}", status.model_id));
                for bundle in &status.bundles {
                    bundle_line(out, bundle);
                }
                for excluded in &status.excluded {
                    out.warn(&format!(
                        "`{}` is not served: {}",
                        excluded.name, excluded.reason
                    ));
                }
                if status.complete {
                    out.note("index: complete");
                } else {
                    out.note(
                        "index: incomplete — `argosy index build` brings every bundle up to date",
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        IndexVerb::Build => {
            // Announce the pause on stderr — never stdout, the
            // machine-readable channel — and not in lexical mode.
            note_model_load(out, &runtime_provider(config)?);
            note_remote_backend(out, &runtime_provider(config)?);
            let mut progress = IndexProgress::new(out);
            let report = engine.ensure_indexed(|step| progress.update(step.done, step.total))?;
            drop(progress);
            if out.json {
                out.json(&report)?;
            } else {
                out.note(&format!(
                    "index: {} bundle(s) built, {} already current, {} passage(s) indexed, {} \
                     text(s) embedded [{}]",
                    report.built.len(),
                    report.unchanged,
                    report.passages,
                    report.embedded,
                    report.model_id
                ));
            }
            // A bundle left without its segment is the build's failure;
            // one left without vectors is the model's. Both are loud.
            for error in &report.errors {
                out.warn(&format!(
                    "`{}` could not be indexed: {}",
                    error.bundle, error.reason
                ));
            }
            for left in &report.lexical_only {
                out.warn(&format!(
                    "`{left}` is searchable by BM25 only: the embedding model did not index it"
                ));
            }
            // Invisible-Unicode flags stripped from indexed text — loud by design.
            for warning in &report.warnings {
                out.warn(warning);
            }
            Ok(if report.errors.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        IndexVerb::Query(q) => {
            // Read-only: the query text embeds in-process, and nothing is built.
            if let Some(code) = no_index(out, &mut engine, &name)? {
                return Ok(code);
            }
            let query = Query {
                text: q.text.clone(),
                k: q.k.unwrap_or(config.index.default_k),
                filter: build_filter(q),
            };
            let hits = engine.search(&query)?;
            if out.json {
                out.json(&hits)?;
            } else {
                for hit in &hits {
                    let description = hit.meta.description.as_deref().unwrap_or("");
                    let section = if hit.heading_path.is_empty() {
                        format!("  [lines {}-{}]", hit.start_line, hit.end_line)
                    } else {
                        format!(
                            "  [{} · lines {}-{}]",
                            hit.heading_path, hit.start_line, hit.end_line
                        )
                    };
                    println!(
                        "{:.4}  {}  —  {}{section}",
                        hit.score,
                        hit.concept.to_uri(),
                        description
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        IndexVerb::Eval(args) => {
            // Read-only like `query`: the eval measures the index as it is.
            if let Some(code) = no_index(out, &mut engine, &name)? {
                return Ok(code);
            }
            let mut dataset = read_eval_dataset(&args.dataset)?;
            apply_floor_overrides(&mut dataset, args)?;
            let report = engine.eval(&dataset)?;

            if out.json {
                out.json(&report)?;
            } else {
                print_eval_report(out, &report);
            }
            // Warnings print even under `--report-only`: the floors are still
            // evaluated; the flag only rescues the exit code.
            if !report.passed {
                for check in report.checks.iter().filter(|check| !check.passed) {
                    out.warn(&format!(
                        "eval below threshold: {} observed {:.3} < required {:.3}",
                        check.metric, check.observed, check.required
                    ));
                }
                if args.report_only {
                    Ok(ExitCode::SUCCESS)
                } else {
                    Ok(ExitCode::FAILURE)
                }
            } else {
                Ok(ExitCode::SUCCESS)
            }
        }
    }
}

/// One bundle of `index status`, as a line.
#[cfg(feature = "default-index")]
fn bundle_line(out: &Output, bundle: &argosy::store::BundleStatus) {
    use argosy::store::Origin;

    let origin = match bundle.origin {
        Origin::Local => "local",
        Origin::Project => "project import",
        Origin::Global => "global import",
    };
    let state = match bundle.state {
        IndexState::Vectors => "vectors",
        IndexState::LexicalOnly => "lexical-only",
        IndexState::Missing => "not indexed",
    };
    out.note(&format!(
        "  {} ({}): {} concept(s), {} passage(s), {}",
        bundle.name, origin, bundle.concepts, bundle.passages, state
    ));
}

/// Whether a read-only verb has an index to answer from; when not, says so
/// and returns the code to exit with.
#[cfg(feature = "default-index")]
fn no_index(
    out: &Output,
    engine: &mut argosy::store::ProjectEngine<impl argosy::index::EmbeddingProvider>,
    name: &str,
) -> Result<Option<ExitCode>> {
    let status = engine.status()?;
    if status.any_indexed() {
        return Ok(None);
    }
    out.note(&format!(
        "no index for `{name}` yet — run `argosy index build`"
    ));
    if out.json {
        out.json(&serde_json::json!({ "hits": [], "index": null }))?;
    }
    Ok(Some(ExitCode::SUCCESS))
}

#[cfg(not(feature = "default-index"))]
pub(super) fn cmd_index(_out: &Output, _config: &Config, _args: &IndexArgs) -> Result<ExitCode> {
    eprintln!(
        "error: this `argosy` binary was built without the `default-index` feature; \
         rebuild with default features to use the index subcommand"
    );
    Ok(ExitCode::FAILURE)
}

/// Reads and parses the eval dataset; I/O and JSON failures both name the path.
#[cfg(feature = "default-index")]
fn read_eval_dataset(path: &Path) -> Result<EvalDataset> {
    let text = std::fs::read_to_string(path).map_err(|source| argosy::error::Error::Io {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_str(&text).map_err(|source| argosy::error::Error::Validation {
        reason: format!(
            "failed to parse eval dataset `{}`: {source}",
            path.display()
        ),
    })
}

/// Applies `--min-recall`/`--min-mrr` over the dataset's floors, replacing
/// per-`k` values the flags repeat.
#[cfg(feature = "default-index")]
fn apply_floor_overrides(dataset: &mut EvalDataset, args: &EvalArgs) -> Result<()> {
    let reject =
        |reason: String| -> Result<()> { Err(argosy::error::Error::Validation { reason }) };
    for pair in &args.min_recall {
        let Some((k, floor)) = pair.split_once('=') else {
            return reject(format!(
                "--min-recall expects <k>=<floor>, got `{pair}` (e.g. --min-recall 10=0.85)"
            ));
        };
        let k = k
            .trim()
            .parse::<usize>()
            .map_err(|_| argosy::error::Error::Validation {
                reason: format!("--min-recall: `{k}` is not an integer k"),
            })?;
        let floor = floor
            .trim()
            .parse::<f32>()
            .map_err(|_| argosy::error::Error::Validation {
                reason: format!("--min-recall: `{floor}` is not a number"),
            })?;
        dataset.min.with_recall(k, floor);
    }
    if let Some(mrr) = args.min_mrr {
        dataset.min.with_mrr(mrr);
    }
    Ok(())
}

/// Prints the human-readable eval report: per-query misses and violations,
/// aggregate recall per `k`, MRR, and the gate verdict.
#[cfg(feature = "default-index")]
fn print_eval_report(out: &Output, report: &argosy::index::EvalReport) {
    for (index, score) in report.queries.iter().enumerate() {
        out.note(&format!(
            "{:>3}. {:<48}  recall@max {:.2}  rr {:.2}",
            index + 1,
            truncate_at(&score.query, 48),
            score
                .recall_at_k
                .iter()
                .map(|(_, recall)| *recall)
                .next_back()
                .unwrap_or(0.0),
            score.reciprocal_rank
        ));
        for (uri, rank) in &score.ranks {
            if rank.is_none() {
                out.note(&format!("       miss  {uri}"));
            }
        }
        for (uri, rank) in &score.absent_violations {
            out.note(&format!("       drift  {uri} ranked {rank}"));
        }
    }
    for (k, recall) in &report.recall_at_k {
        out.note(&format!("recall@{k:<4} {recall:.3}"));
    }
    out.note(&format!("mrr      {:.3}", report.mrr));
    for check in &report.checks {
        let verdict = if check.passed { "ok" } else { "FAIL" };
        out.note(&format!(
            "floor    {} observed {:.3} required {:.3}  {verdict}",
            check.metric, check.observed, check.required
        ));
    }
    if report.checks.is_empty() {
        out.note("floor    none (report-only dataset)");
    }
}

/// Shortens `text` to `width` characters plus an ellipsis.
#[cfg(feature = "default-index")]
fn truncate_at(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        text.to_string()
    } else {
        let mut cut: String = text.chars().take(width - 1).collect();
        cut.push('…');
        cut
    }
}

/// What the MCP startup line names for the decision layer: the endpoint,
/// or the in-process tract model (`tract/<model>`).
#[cfg(all(feature = "mcp", feature = "default-index", feature = "decision"))]
fn decision_target(decision: &argosy::config::DecisionConfig) -> String {
    #[cfg(feature = "decision-tract")]
    if decision.provider == argosy::config::DecisionProviderConfig::Tract {
        return format!(
            "provider tract/{} (in-process)",
            decision.model.as_deref().unwrap_or("<none>")
        );
    }
    format!("endpoint {}", decision.endpoint().unwrap_or("<none>"))
}

#[cfg(all(feature = "mcp", feature = "default-index"))]
pub(super) fn cmd_mcp(_out: &Output, config: &Config, args: &McpArgs) -> Result<ExitCode> {
    use std::sync::Arc;

    use argosy::error::Error;
    use argosy::mcp::{ArgosyMcpServer, McpState, ProjectSession, SessionFactory, Toolsets};
    use argosy::store::{EngineSettings, Project, ProjectEngine};
    use rmcp::ServiceExt;

    // Toolset selection: the CLI flag wins over the `mcp.toolsets` config;
    // unset means every toolset this build compiled in.
    let toolsets = match args
        .toolsets
        .clone()
        .or_else(|| config.mcp.toolsets_names())
    {
        Some(names) => Toolsets::from_names(&names)?,
        None => Toolsets::all(),
    };
    eprintln!("argosy mcp: toolsets: {}", toolsets.names().join(", "));
    let default_k = config.index.mcp_default_k;
    let spec = provider_spec(config)?;
    let chunk = config.chunk_config();
    // Search mode is fixed for the process; hybrid loads lazily, lexical never.
    let search_mode = config.index.search_mode;
    // Trust tiers come from local configuration, never a book's self-claim (SEC-2).
    let trust = config.trust_policy();
    // Projects open lazily through this factory (each tool call names its
    // project via `cwd`); stdout is the stdio protocol channel: every
    // diagnostic is stderr.
    let factory: SessionFactory<RuntimeProvider> = Arc::new(move |root| {
        // The first open brings over whatever an earlier argosy installed
        // in the old layout; what it found is worth a line each.
        let project = Project::open(root)?;
        for note in project.migration().notes() {
            eprintln!("argosy mcp: {}: {note}", root.display());
        }
        let provider = match search_mode {
            argosy::config::SearchModeConfig::Hybrid => RuntimeProvider::Embedding(Box::new(
                argosy::index::animist::LazyAnimistProvider::new(spec.clone()),
            )),
            argosy::config::SearchModeConfig::Lexical => {
                RuntimeProvider::Lexical(argosy::index::LexicalOnlyProvider)
            }
        };
        let mut engine = ProjectEngine::open(
            project.store(),
            project.slug(),
            provider,
            EngineSettings {
                chunk,
                namespaces: None,
            },
        )?;
        // The session opens on a current index. A build that fails must not
        // fail the open: the segments on disk still serve, and every write
        // tries again.
        match engine.ensure_indexed(|_| {}) {
            Ok(report) => {
                let unbuilt = report
                    .errors
                    .iter()
                    .map(|error| error.bundle.clone())
                    .collect::<Vec<_>>();
                eprintln!(
                    "argosy mcp: {}: indexed ({} bundle(s) built, {} already current{})",
                    root.display(),
                    report.built.len(),
                    report.unchanged,
                    if unbuilt.is_empty() {
                        String::new()
                    } else {
                        format!("; not indexed: `{}`", unbuilt.join("`, `"))
                    }
                )
            }
            Err(err) => eprintln!(
                "argosy mcp: {}: warning: indexing failed ({err:#}); serving the segments on \
                 disk — `argosy index build` says why",
                root.display()
            ),
        }
        Ok(ProjectSession::new(engine)?
            .with_default_k(default_k)
            .with_trust_policy(trust.clone()))
    });
    // `mut` is only used when the decision feature is enabled (with_decision below).
    #[allow(unused_mut)]
    let mut state = McpState::new(factory)
        .with_session_limits(config.session.project_ttl(), config.session.project_max);
    // The decision provider is process-global and shared by every session;
    // disabled unless configured.
    #[cfg(feature = "decision")]
    {
        let provider = match argosy::decision::provider_from_config(&config.decision) {
            Ok(provider) => {
                if config.decision.enabled {
                    eprintln!(
                        "argosy mcp: decision {} enabled (advisory, fail-open)",
                        decision_target(&config.decision)
                    );
                }
                provider
            }
            // A preset that was never pulled must not take the server down:
            // decisions fail open to search, and each `ask` carries the pull
            // hint, until the model is fetched and the server restarted.
            #[cfg(feature = "decision-tract")]
            Err(Error::ModelNotDownloaded { model, cache }) => {
                let stand_in = argosy::decision::preset::NotDownloaded::new(model, cache);
                eprintln!(
                    "argosy mcp: decision {} not ready (advisory, fail-open): {}",
                    decision_target(&config.decision),
                    stand_in.reason()
                );
                Box::new(stand_in) as Box<dyn argosy::decision::DecisionProvider>
            }
            Err(err) => return Err(err),
        };
        state = state.with_decision(Arc::from(provider));
    }
    // Code tools are confined to the spawn workspace unless the user opts out.
    #[cfg(feature = "code-tools")]
    // `mut` because `code` is reassigned for review grounding in the server block below.
    #[allow(unused_mut)]
    let mut code = {
        // `mut` is only used when the decision feature is enabled (with_decision below).
        #[allow(unused_mut)]
        let mut tools = argosy::codetools::CodeTools::default()
            .with_external_paths(config.code_tools.allow_external_paths)
            .with_review_limits(config.session.review_ttl(), config.session.review_max);
        #[cfg(feature = "decision")]
        {
            tools = tools.with_decision(Arc::clone(state.decision()));
        }
        tools
    };
    let server = ArgosyMcpServer::new(state).with_toolsets(toolsets);
    #[cfg(feature = "code-tools")]
    let server = {
        // Review grounding: the deterministic pattern pre-pass and
        // rule-URI validation read the project's styleguide rules through
        // the shared session cache. Lock order is reviews → knowledge
        // sessions (the knowledge path never takes the reviews lock), so
        // the two dispatch paths cannot deadlock.
        let shared = Arc::clone(&server.state);
        code = code.with_review_grounding(Arc::new(move |root| {
            let state = &mut *shared.blocking_lock();
            let session = state.session(root)?;
            session.review_rules()
        }));
        server.with_code_tools(Arc::new(code))
    };

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|source| Error::TransportRuntime { source })?
        .block_on(async move {
            eprintln!("argosy mcp: serving on stdio");
            let service = server
                .serve(rmcp::transport::stdio())
                .await
                .map_err(|source| Error::TransportService {
                    operation: "MCP stdio handshake failed",
                    source: Box::new(source),
                })?;
            // `cancel()` would shut the server down immediately; wait for the natural end.
            service
                .waiting()
                .await
                .map_err(|source| Error::TransportService {
                    operation: "MCP server task failed",
                    source: Box::new(source),
                })?;
            Ok::<(), Error>(())
        })?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(all(feature = "mcp", feature = "default-index")))]
pub(super) fn cmd_mcp(_out: &Output, _config: &Config, _args: &McpArgs) -> Result<ExitCode> {
    eprintln!(
        "error: this `argosy` binary was built without the `mcp` feature; \
         rebuild with default features to use the mcp subcommand"
    );
    Ok(ExitCode::FAILURE)
}

/// Maps query flags 1:1 onto the library's [`Filter`].
#[cfg(feature = "default-index")]
pub(super) fn build_filter(q: &QueryArgs) -> Filter {
    Filter {
        namespaces: (!q.namespace.is_empty())
            .then(|| q.namespace.iter().map(|ns| (*ns).into()).collect()),
        argosies: (!q.argosy.is_empty()).then(|| q.argosy.clone()),
        concept_types: (!q.concept_type.is_empty()).then(|| q.concept_type.clone()),
        tags: (!q.tag.is_empty()).then(|| q.tag.clone()),
        language: q.language.clone(),
        category: q.category.clone(),
    }
}

/// Resolves the configured embedding backend (local or remote), erroring
/// with the known names on a typo.
#[cfg(feature = "default-index")]
fn provider_spec(config: &Config) -> Result<argosy::index::animist::ProviderSpec> {
    argosy::index::animist::ProviderSpec::from_config(config, embed_cache_override(config))
}

/// The configured search mode as one concrete provider type, so every
/// index construction site names a single `Index<RuntimeProvider, _>`.
///
/// Hybrid resolves the lazily loaded configured backend (boxed for size);
/// lexical resolves the zero-model embedder, which never downloads anything.
#[cfg(feature = "default-index")]
enum RuntimeProvider {
    Embedding(Box<argosy::index::animist::LazyAnimistProvider>),
    Lexical(argosy::index::LexicalOnlyProvider),
}

#[cfg(feature = "default-index")]
impl RuntimeProvider {
    /// True when the next reconcile/search may load the embedding model
    /// (a registry preset downloads ~90 MB on first run).
    fn loads_model(&self) -> bool {
        match self {
            Self::Embedding(provider) => provider.loads_model(),
            Self::Lexical(_) => false,
        }
    }
}

#[cfg(feature = "default-index")]
impl argosy::index::EmbeddingProvider for RuntimeProvider {
    fn model_id(&self) -> &str {
        match self {
            Self::Embedding(provider) => provider.model_id(),
            Self::Lexical(provider) => provider.model_id(),
        }
    }

    fn dimensions(&self) -> usize {
        match self {
            Self::Embedding(provider) => provider.dimensions(),
            Self::Lexical(provider) => provider.dimensions(),
        }
    }

    fn embed(&self, texts: &[String]) -> argosy::error::Result<Vec<Vec<f32>>> {
        match self {
            Self::Embedding(provider) => provider.embed(texts),
            Self::Lexical(provider) => provider.embed(texts),
        }
    }

    fn embed_query(&self, texts: &[String]) -> argosy::error::Result<Vec<Vec<f32>>> {
        match self {
            Self::Embedding(provider) => provider.embed_query(texts),
            Self::Lexical(provider) => provider.embed_query(texts),
        }
    }
}

/// Builds the configured provider for one invocation; hybrid stays lazy
/// (the ~90 MB model loads on first embed), lexical loads nothing.
#[cfg(feature = "default-index")]
fn runtime_provider(config: &Config) -> Result<RuntimeProvider> {
    Ok(match config.index.search_mode {
        argosy::config::SearchModeConfig::Hybrid => RuntimeProvider::Embedding(Box::new(
            argosy::index::animist::LazyAnimistProvider::from_config(
                config,
                embed_cache_override(config),
            )?,
        )),
        argosy::config::SearchModeConfig::Lexical => {
            RuntimeProvider::Lexical(argosy::index::LexicalOnlyProvider)
        }
    })
}

/// Announces the model-load pause on stderr so it never reads as a hang
/// (only local models load; remote servers are contacted per request).
#[cfg(feature = "default-index")]
fn note_model_load(out: &Output, provider: &RuntimeProvider) {
    if provider.loads_model() && !out.quiet {
        eprintln!("argosy: loading embedding model (first run downloads ~90 MB)…");
    }
}

/// Names a remote backend before a build on stderr: the wait that follows is
/// then network round trips, not a local model loading.
#[cfg(feature = "default-index")]
fn note_remote_backend(out: &Output, provider: &RuntimeProvider) {
    use argosy::index::animist::ProviderSpec;
    let RuntimeProvider::Embedding(lazy) = provider else {
        return;
    };
    let ProviderSpec::Remote(remote) = lazy.spec() else {
        return;
    };
    if !out.quiet && !out.json {
        eprintln!(
            "argosy: embedding via {} (remote, up to {} request(s) in flight)…",
            remote.remote().provider_name(),
            remote.concurrency()
        );
    }
}

/// The embedding backend `config` selects, for `argosy config` output.
#[cfg(feature = "default-index")]
fn embedding_backend(config: &Config) -> &'static str {
    config.embedding_backend()
}

/// Without the default index no embedding backend is compiled in.
#[cfg(not(feature = "default-index"))]
fn embedding_backend(_config: &Config) -> &'static str {
    "<unavailable: built without default-index>"
}

/// Prints the resolved configuration (defaults merged with the user's
/// BarkML files) and the search location it came from.
pub(super) fn cmd_config(out: &Output, _args: &ConfigArgs, config: &Config) -> Result<ExitCode> {
    let location = argosy::config::config_dir();
    if out.json {
        out.json(&serde_json::json!({
            "config_dir": location,
            "config": config,
        }))?;
    } else {
        out.note(&format!(
            "config location: {}",
            location
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<none>".to_string())
        ));
        out.note(&format!(
            "output: quiet={}, json={}",
            config.output.quiet, config.output.json
        ));
        out.note(&format!(
            "paths: embed_cache_dir={}",
            config
                .embed_cache_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<default>".to_string())
        ));
        out.note(&format!(
            "pull: default_global={}",
            config.pull.default_global
        ));
        out.note(&format!(
            "index: model={}, embedding={}, default_k={}, mcp_default_k={}",
            config.model_name(),
            embedding_backend(config),
            config.index.default_k,
            config.index.mcp_default_k
        ));
        out.note(&format!(
            "package: format={}, include_index={}",
            match config.package.format {
                argosy::config::PackageFormatConfig::Dir => "dir",
                argosy::config::PackageFormatConfig::TarGz => "tar.gz",
            },
            config.package.include_index
        ));
        out.note(&format!(
            "catalog: redact_home={}",
            config.catalog.redact_home
        ));
        out.note(&format!(
            "code_tools: allow_external_paths={}",
            config.code_tools.allow_external_paths
        ));
        out.note(&format!(
            "session: project_ttl_secs={}, project_max={}, review_ttl_secs={}, review_max={}",
            config.session.project_ttl_secs,
            config.session.project_max,
            config.session.review_ttl_secs,
            config.session.review_max
        ));
    }
    Ok(ExitCode::SUCCESS)
}

/// The built-in decision models: `argosy models list` and `models pull`.
#[cfg(feature = "decision-tract")]
pub(super) fn cmd_models(out: &Output, config: &Config, args: &ModelsArgs) -> Result<ExitCode> {
    match &args.verb {
        ModelsVerb::List => cmd_models_list(out),
        ModelsVerb::Pull(args) => cmd_models_pull(out, config, args),
    }
}

#[cfg(feature = "decision-tract")]
fn cmd_models_list(out: &Output) -> Result<ExitCode> {
    use argosy::decision::preset;

    let cache = preset::cache_dir()?;
    let models = preset::list(&cache);
    if out.json {
        out.json(&models)?;
    } else {
        out.note(&format!("decision model cache: {}", cache.display()));
        for model in &models {
            let status = model.path.as_deref().map_or_else(
                || "not downloaded".to_string(),
                |path| format!("downloaded {}", path.display()),
            );
            out.note(&format!(
                "{}  family {}  {}@{}  {}  {}",
                model.name,
                model.family,
                model.repo,
                preset::short_revision(model.revision),
                preset::approx_size(model.size_bytes),
                status
            ));
        }
        out.note("fetch one with `argosy models pull <name>`; select it with decision.model");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(feature = "decision-tract")]
fn cmd_models_pull(out: &Output, config: &Config, args: &ModelsPullArgs) -> Result<ExitCode> {
    use argosy::decision::preset::{self, Preset};

    let preset = Preset::from_name(&args.name)?;
    let cache = preset::cache_dir()?;
    // Progress is stderr, like every diagnostic; `-q` silences it.
    let quiet = out.quiet;
    let report = preset::pull(
        &cache,
        preset,
        config.decision.tract_runtime(),
        !args.no_verify,
        move |line| {
            if !quiet {
                eprintln!("{line}");
            }
        },
    )?;
    if out.json {
        out.json(&report)?;
    } else if report.already_downloaded {
        out.note(&format!(
            "already downloaded: {} at {}",
            preset.name(),
            report.path.display()
        ));
    } else {
        out.note(&format!(
            "pulled {} ({}@{}) to {}",
            preset.name(),
            preset.repo_id(),
            preset::short_revision(&report.revision),
            report.path.display()
        ));
        if let Some(sample) = &report.sample {
            out.note(&format!(
                "verified on {} in {:.1} s; sample decision: {} ({:.2})",
                preset::runtime_name(report.runtime),
                report.compile_ms as f64 / 1000.0,
                sample.choice,
                sample.confidence
            ));
            out.note(&format!(
                "select it with `decision {{ provider = \"tract\"  model = \"{}\" }}`",
                preset.name()
            ));
        } else {
            out.note("not verified (--no-verify); the first decision compiles the graph");
        }
    }
    Ok(ExitCode::SUCCESS)
}
