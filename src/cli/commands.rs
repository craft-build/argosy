//! Subcommand handlers: argument parsing + one library call + output
//! formatting. Any real logic here is a bug — it belongs in the library.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(feature = "default-index")]
use argosy::index::{EvalDataset, Filter, Query};
use argosy::package::{ImportReport, PackageOptions, PackageReport};
use argosy::{Argosy, LocalArgosy, Namespace, ValidationReport};

use crate::cli::args::*;
#[cfg(feature = "default-index")]
use crate::cli::embed_cache_override;
use crate::cli::{Output, current_dir};
use argosy::Config;
use argosy::Result;

pub(super) fn cmd_init(out: &Output, args: &InitArgs) -> Result<ExitCode> {
    let default_project_path = args.path.is_none();
    // With the implicit project target, the bundle is named after the
    // project directory, not the state-dir slug.
    let (path, dir_name) = if default_project_path {
        let cwd = current_dir()?;
        let name = cwd.file_name().map(|n| n.to_string_lossy().into_owned());
        // The catalog maps this root record back to the slot to flag stale ones.
        argosy::pull::record_project_root(&cwd)?;
        (
            argosy::pull::project_argosy_dir(&cwd)?.join(argosy::pull::LOCAL_ARGOSY_NAME),
            name,
        )
    } else {
        (
            args.path.clone().expect("checked default_project_path"),
            None,
        )
    };
    let name = args.name.clone().or(dir_name);
    let local = LocalArgosy::init(&path, name.as_deref(), args.description.as_deref())?;
    if out.json {
        let manifest = local.manifest();
        out.json(&serde_json::json!({
            "name": manifest.name(),
            "argosy_version": manifest.argosy_version(),
            "path": path,
        }))?;
    } else {
        let manifest = local.manifest();
        out.note(&format!(
            "created {} {} at {}",
            manifest.name(),
            manifest.argosy_version(),
            path.display()
        ));
    }
    Ok(ExitCode::SUCCESS)
}

/// The checkout store a pull/update/remove/sync operates on: the global
/// store, or this project's slot (recorded for the catalog on the way in).
fn store_root(global: bool) -> Result<PathBuf> {
    if global {
        argosy::pull::global_argosy_dir()
    } else {
        // A project-scoped store creates (or joins) the project's slot:
        // record its canonical root for the catalog.
        let cwd = current_dir()?;
        argosy::pull::record_project_root(&cwd)?;
        argosy::pull::project_argosy_dir(cwd)
    }
}

/// The pin for `name`, or (when none is recorded yet) one built from the
/// fresh clone: the branch it tracks (read from the clone's own git
/// config, no second network call) and the commit it landed on.
fn pin_after_pull(
    root: &Path,
    name: &str,
    url: &str,
    lock: &argosy::lockfile::Lockfile,
) -> Result<argosy::lockfile::LockEntry> {
    let dest = root.join(name);
    let commit =
        argosy::pull::checkout_head_commit(&dest).ok_or_else(|| argosy::Error::Validation {
            reason: format!(
                "the clone at `{}` carries no readable git commit; \
                 cannot pin it",
                dest.display()
            ),
        })?;
    let reference = match lock.entry(name) {
        Some(entry) => entry.reference.clone(),
        None => argosy::pull::checkout_remote(&dest)
            .map(|(_, reference)| reference)
            .or_else(|| argosy::pull::default_remote_branch(url).ok())
            .unwrap_or_else(|| "HEAD".to_string()),
    };
    Ok(argosy::lockfile::LockEntry {
        url: url.to_string(),
        reference,
        commit,
        integrity: argosy::pull::integrity_status(&dest).to_string(),
    })
}

pub(super) fn cmd_pull(out: &Output, config: &Config, args: &PullArgs) -> Result<ExitCode> {
    let global = args.global.unwrap_or(config.pull.default_global);
    let root = store_root(global)?;
    let mut lock = argosy::lockfile::Lockfile::load(&root)?;
    // A recorded pin wins: a pinned-but-missing checkout is re-cloned at
    // the pinned commit; a different URL is refused below.
    let argosy = if let Some(entry) = lock.entry(&args.name) {
        ensure_pinned_url(&args.name, &entry.url, &args.url)?;
        argosy::pull::clone_as_checkout_at(&entry.url, &root, &args.name, &entry.commit)?
    } else {
        argosy::pull::clone_as_checkout(&args.url, &root, &args.name)?
    };
    let pin = pin_after_pull(&root, &args.name, &args.url, &lock)?;
    lock.upsert(&args.name, pin);
    lock.save(&root)?;
    let dest = root.join(&args.name);
    let commit = argosy::pull::checkout_head_commit(&dest);
    if out.json {
        out.json(&serde_json::json!({
            "name": argosy.manifest().name(),
            "argosy_version": argosy.manifest().argosy_version(),
            "path": dest,
            "global": global,
            "integrity": argosy::pull::integrity_status(&dest),
            "commit": commit,
        }))?;
    } else {
        out.note(&format!(
            "pulled {} {} into {} (integrity: {}, commit: {})",
            argosy.manifest().name(),
            argosy.manifest().argosy_version(),
            dest.display(),
            argosy::pull::integrity_status(&dest),
            commit.as_deref().unwrap_or("unknown"),
        ));
    }
    Ok(ExitCode::SUCCESS)
}

/// Refuses a pull whose URL differs from the pinned one: cloning a pinned
/// name from elsewhere would launder content past the pin.
fn ensure_pinned_url(name: &str, pinned: &str, requested: &str) -> Result<()> {
    if pinned == requested {
        return Ok(());
    }
    Err(argosy::Error::Validation {
        reason: format!(
            "checkout `{name}` is pinned to `{pinned}`; refusing to pull it from \
             `{requested}` — remove it first (`argosy remove {name}`) if the pin \
             is really meant to change"
        ),
    })
}

/// One line of the change summary shared by update's human and JSON faces.
fn update_summary_line(plan: &argosy::pull::UpdatePlan) -> String {
    fn short(commit: &str) -> &str {
        &commit[..12.min(commit.len())]
    }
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

/// Asks on the terminal whether the pin should move; reads one line.
fn confirm_pin_move() -> Result<bool> {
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
    let global = args.global.unwrap_or(config.pull.default_global);
    let root = store_root(global)?;
    let mut lock = argosy::lockfile::Lockfile::load(&root)?;
    let checkout = root.join(&args.name);
    if !checkout.is_dir() {
        return Err(argosy::Error::Validation {
            reason: format!(
                "no checkout `{}` in `{}`; `argosy pull <url> {0}` reproduces its pin, \
                 or `argosy sync` materializes every pin",
                args.name,
                root.display()
            ),
        });
    }
    // URL and ref: the recorded pin, a `--reference` override, or adoption
    // from the checkout's own origin remote.
    let (url, reference) = match (lock.entry(&args.name), args.reference.as_deref()) {
        (Some(entry), reference) => (
            entry.url.clone(),
            reference.unwrap_or(&entry.reference).to_string(),
        ),
        (None, reference) => {
            let (url, tracked) = argosy::pull::checkout_remote(&checkout).ok_or_else(|| {
                argosy::Error::Validation {
                    reason: format!(
                        "no pin recorded for `{}` and its checkout has no origin remote \
                         to adopt one from; re-pull it with `argosy pull <url> {0}`",
                        args.name
                    ),
                }
            })?;
            (url, reference.unwrap_or(&tracked).to_string())
        }
    };

    let prepared = argosy::pull::prepare_update(&root, &args.name, &url, &reference)?;
    // Owned: `prepared` is consumed by `apply` below, and the plan (diff
    // included) is printed after that point too.
    let plan = match &prepared {
        argosy::pull::PreparedUpdate::UpToDate(plan) => plan.clone(),
        argosy::pull::PreparedUpdate::Ready(update) => update.plan().clone(),
    };

    // One JSON document per run: the plan when nothing is applied, the
    // result otherwise. Human mode shows the diff up front.
    let json_plan = |applied: bool| {
        serde_json::json!({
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
        })
    };

    if !out.json {
        if plan.up_to_date {
            out.note(&format!(
                "`{}` is already at {} (`{}` unchanged)",
                plan.name,
                &plan.to_commit[..12.min(plan.to_commit.len())],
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

    // An up-to-date checkout reconciles its pin: a recorded pin that
    // disagrees (a crash between apply and lock save, an adopted older
    // pin, a manual checkout) is rewritten, so `sync`'s drift hint and
    // `update` itself always converge.
    if plan.up_to_date {
        let correct = argosy::lockfile::LockEntry {
            url: plan.url.clone(),
            reference: plan.reference.clone(),
            commit: plan.to_commit.clone(),
            integrity: argosy::pull::integrity_status(&checkout).to_string(),
        };
        if lock.entry(&args.name) != Some(&correct) {
            lock.upsert(&args.name, correct);
            lock.save(&root)?;
            out.note(&format!("reconciled the pin for `{}`", args.name));
        }
        if out.json {
            out.json(&json_plan(false))?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    if args.dry_run {
        out.note("dry run: the pin was not moved");
        if out.json {
            out.json(&json_plan(false))?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    let argosy::pull::PreparedUpdate::Ready(update) = prepared else {
        unreachable!("an up-to-date plan returned above")
    };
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
        if !confirm_pin_move()? {
            out.note("left as-is; nothing was changed");
            return Ok(ExitCode::SUCCESS);
        }
    }

    let applied = update.apply()?;
    lock.upsert(
        &args.name,
        argosy::lockfile::LockEntry {
            url: applied.url.clone(),
            reference: applied.reference.clone(),
            commit: applied.to_commit.clone(),
            integrity: argosy::pull::integrity_status(&root.join(&args.name)).to_string(),
        },
    );
    lock.save(&root)?;
    if out.json {
        out.json(&json_plan(true))?;
    } else {
        out.note(&format!(
            "moved the pin: {} now at {}",
            applied.name,
            &applied.to_commit[..12.min(applied.to_commit.len())]
        ));
    }
    Ok(ExitCode::SUCCESS)
}

pub(super) fn cmd_remove(out: &Output, config: &Config, args: &RemoveArgs) -> Result<ExitCode> {
    let global = args.global.unwrap_or(config.pull.default_global);
    let root = store_root(global)?;
    let removed = argosy::pull::remove_checkout(&root, &args.name)?;
    let mut lock = argosy::lockfile::Lockfile::load(&root)?;
    let pin = lock.remove(&args.name);
    if pin.is_some() {
        lock.save(&root)?;
    }
    if out.json {
        out.json(&serde_json::json!({
            "removed": removed,
            "pin_dropped": pin.is_some(),
        }))?;
    } else {
        out.note(&format!(
            "removed {} (pin {})",
            removed.display(),
            if pin.is_some() {
                "dropped"
            } else {
                "was never recorded"
            }
        ));
    }
    Ok(ExitCode::SUCCESS)
}

/// One sync result line: which checkouts appeared, verified which pins,
/// which drifted, and which could not be reproduced.
struct SyncOutcome {
    name: String,
    status: &'static str,
    detail: Option<String>,
}

pub(super) fn cmd_sync(out: &Output, config: &Config, args: &SyncArgs) -> Result<ExitCode> {
    let global = args.global.unwrap_or(config.pull.default_global);
    let root = store_root(global)?;
    let mut lock = argosy::lockfile::Lockfile::load(&root)?;
    if let Some(from) = &args.from {
        let adopted = argosy::lockfile::Lockfile::load_from(from)?;
        if adopted.entries().is_empty() {
            return Err(argosy::Error::Validation {
                reason: format!("`{}` holds no pins; nothing to adopt", from.display()),
            });
        }
        for (name, entry) in adopted.entries() {
            lock.upsert(name.clone(), entry.clone());
        }
        lock.save(&root)?;
        out.note(&format!(
            "adopted {} pin{} from {}",
            adopted.entries().len(),
            if adopted.entries().len() == 1 {
                ""
            } else {
                "s"
            },
            from.display()
        ));
    }
    if lock.is_empty() {
        out.note("no pins recorded; `argosy pull` an import first");
        return Ok(ExitCode::SUCCESS);
    }

    let mut outcomes: Vec<SyncOutcome> = Vec::new();
    for (name, entry) in lock.entries() {
        let dest = root.join(name);
        if !dest.exists() {
            match argosy::pull::clone_as_checkout_at(&entry.url, &root, name, &entry.commit) {
                Ok(argosy) => outcomes.push(SyncOutcome {
                    name: name.clone(),
                    status: "pulled",
                    detail: Some(format!(
                        "{} at {}",
                        argosy.manifest().name(),
                        &entry.commit[..12.min(entry.commit.len())]
                    )),
                }),
                Err(error) => outcomes.push(SyncOutcome {
                    name: name.clone(),
                    status: "failed",
                    detail: Some(format!("{error:#}")),
                }),
            }
        } else {
            match argosy::pull::checkout_head_commit(&dest) {
                Some(head) if head == entry.commit => {
                    // HEAD equality alone says nothing about the worktree;
                    // the serving path re-verifies on every open, so sync
                    // does too.
                    match argosy::pull::verify_import_integrity(&dest) {
                        Ok(()) => outcomes.push(SyncOutcome {
                            name: name.clone(),
                            status: "at pin",
                            detail: None,
                        }),
                        Err(reason) => outcomes.push(SyncOutcome {
                            name: name.clone(),
                            status: "integrity failed",
                            detail: Some(reason),
                        }),
                    }
                }
                head => outcomes.push(SyncOutcome {
                    name: name.clone(),
                    status: "drifted",
                    detail: Some(format!(
                        "at {} but pinned {}; run `argosy update {name}` to review \
                         and move the pin, or `argosy remove {name}`",
                        head.as_deref().unwrap_or("no commit"),
                        &entry.commit[..12.min(entry.commit.len())],
                    )),
                }),
            }
        }
    }

    // "integrity failed" is a failure for the exit code, with its own line.
    let count = |status: &str| outcomes.iter().filter(|o| o.status == status).count();
    let failed = outcomes
        .iter()
        .filter(|o| o.status == "failed" || o.status == "integrity failed")
        .count();
    let (pulled, at_pin, drifted) = (count("pulled"), count("at pin"), count("drifted"));
    if out.json {
        out.json(&serde_json::json!({
            "results": outcomes.iter().map(|o| serde_json::json!({
                "name": o.name,
                "status": o.status,
                "detail": o.detail,
            })).collect::<Vec<_>>(),
            "pulled": pulled,
            "at_pin": at_pin,
            "drifted": drifted,
            "failed": failed,
        }))?;
    } else {
        for outcome in &outcomes {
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
        out.note(&format!(
            "sync: {pulled} pulled, {at_pin} at pin, {drifted} drifted, {failed} failed"
        ));
    }
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub(super) fn cmd_validate(out: &Output, args: &ValidateArgs) -> Result<ExitCode> {
    let report = match args.namespace {
        None => Argosy::validate(&args.path),
        Some(Ns::Skill) => {
            // Scoped validation needs an open argosy: a path that cannot
            // open fails here (the unscoped validator accepts broken
            // fixtures).
            let argosy = Argosy::open(&args.path)?;
            ValidationReport::from_findings(argosy.validate_skills())
        }
        Some(Ns::Styleguide) => {
            let argosy = Argosy::open(&args.path)?;
            ValidationReport::from_findings(argosy.validate_styleguide())
        }
        Some(ns @ (Ns::Document | Ns::Memory)) => {
            let full = Argosy::validate(&args.path);
            let dir = Namespace::from(ns).as_dir_name().to_string();
            // Bundle-level findings (no path) always survive the namespace
            // filter: a bundle with no `argosy.md` must never validate "OK"
            // under any scope.
            let findings = full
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
    };

    let conformant = report.is_conformant();
    if out.json {
        out.json(&report)?;
    } else if !conformant {
        print!("{report}");
    } else {
        // Conformant bundles always open; fall back to a bare OK should open ever disagree.
        match Argosy::open(&args.path) {
            Ok(argosy) => {
                let manifest = argosy.manifest();
                out.note(&format!(
                    "OK: {} {}",
                    manifest.name(),
                    manifest.argosy_version()
                ));
            }
            Err(_) => out.note("OK"),
        }
    }
    Ok(if conformant {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub(super) fn cmd_package(out: &Output, config: &Config, args: &PackageArgs) -> Result<ExitCode> {
    // Gate packaging on validation: a broken bundle fails with its validation errors on stderr.
    let report = Argosy::validate(&args.source);
    if !report.is_conformant() {
        if out.json {
            out.json(&report)?;
        } else {
            eprint!("{report}");
        }
        return Ok(ExitCode::FAILURE);
    }
    let source = Argosy::open(&args.source)?;
    let options = PackageOptions {
        include_index: args.include_index.unwrap_or(config.package.include_index),
        format: args
            .format
            .unwrap_or_else(|| Format::from(config.package.format))
            .into(),
    };
    let report: PackageReport = argosy::package::package(&source, &args.dest, &options)?;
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

// `config` only feeds the post-import index reconcile.
#[cfg_attr(not(feature = "default-index"), allow(unused_variables))]
pub(super) fn cmd_convert(out: &Output, config: &Config, args: &ConvertArgs) -> Result<ExitCode> {
    match &args.format {
        ConvertFormat::Styleguide(imp) => {
            // A missing implicit target is a setup problem worth naming, not a bare I/O error.
            let argosy_path = match &imp.argosy_path {
                Some(path) => path.clone(),
                None => {
                    let path = argosy::pull::project_argosy_dir(current_dir()?)?
                        .join(argosy::pull::LOCAL_ARGOSY_NAME);
                    if !path.join("argosy.md").is_file() {
                        return Err(argosy::error::Error::Validation {
                            reason: format!(
                                "no local `default` argosy for this project at {} — run \
                                 `argosy init` in the project root",
                                path.display()
                            ),
                        });
                    }
                    path
                }
            };
            let local = LocalArgosy::open(&argosy_path)?;
            let report: ImportReport =
                argosy::package::import_styleguide_yaml(&local, &imp.yaml_dir)?;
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
            // a manual `index build` or the next MCP start; a failed
            // reconcile degrades retrieval without undoing the import.
            if report.written > 0 && report.findings.is_empty() {
                #[cfg(feature = "default-index")]
                match reconcile_index_after_import(config) {
                    Ok(Some(reconciled)) => out.note(&format!(
                        "index reconciled: {} upserted, {} removed, {} unchanged",
                        reconciled.upserted, reconciled.removed, reconciled.unchanged
                    )),
                    Ok(None) => {}
                    Err(e) => out.warn(&format!(
                        "index reconcile failed ({e:#}) — run `argosy index build` to update it"
                    )),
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

/// Builds and prints (or writes) the global catalog; the scan is
/// read-only and only `--write` touches disk (the catalog file).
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

/// Reconciles the project's index after `convert styleguide` wrote rules.
///
/// `Ok(None)` when no index db exists yet, so the convert never forces a
/// ~90 MB model download; a later `index build` sees the imported rules.
#[cfg(feature = "default-index")]
fn reconcile_index_after_import(config: &Config) -> Result<Option<argosy::index::IndexReport>> {
    use argosy::context::ProjectContext;
    use argosy::index::Index;
    use argosy::index::sqlite::SqliteVecStore;

    let root = current_dir()?;
    let db = argosy::pull::project_argosy_dir(&root)?.join(config.index_db_name());
    if !db.is_file() {
        return Ok(None);
    }
    // Announce on stderr so the model-load pause never reads as a hang;
    // lexical mode loads nothing and says nothing.
    let provider = runtime_provider(config)?;
    if provider.loads_model() {
        eprintln!("argosy: loading embedding model (first run downloads ~90 MB)…");
    }
    let context = ProjectContext::open_project(&root)?;
    let store = SqliteVecStore::open(&db)?;
    let mut index = Index::new(provider, store).with_chunk_config(config.chunk_config());
    Ok(Some(index.reconcile(&context)?))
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
    use argosy::context::ProjectContext;
    use argosy::index::sqlite::SqliteVecStore;
    use argosy::index::{Index, VectorStore, staleness_report};

    // Discovery walks the project's argosy store under the user state dir
    // plus the global store, all keyed by the project root.
    let root = current_dir()?;
    let db = argosy::pull::project_argosy_dir(&root)?.join(config.index_db_name());

    match &args.verb {
        IndexVerb::Status => {
            // The path must be a project before any rest answer makes
            // sense — otherwise "no index" would mask "not a project".
            let context = ProjectContext::open_project(&root)?;
            if !db.is_file() {
                out.note(&format!(
                    "no index at {} — run `argosy index build`",
                    db.display()
                ));
                if out.json {
                    out.json(&serde_json::json!({"index": null, "db": db}))?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            // `status` must work on a read-only index and never write.
            let store = SqliteVecStore::open_read_only(&db)?;
            // The model identity the current mode's next build would
            // record; a mismatch is the usual full-rebuild signal, not a
            // silent half-mode index.
            let expected_model = match config.index.search_mode {
                argosy::config::SearchModeConfig::Hybrid => provider_spec(config)?.model_id(),
                argosy::config::SearchModeConfig::Lexical => {
                    argosy::index::LEXICAL_ONLY_MODEL_ID.to_string()
                }
            };
            let stale = staleness_report(&context, &store, &expected_model, config.chunk_config())?;

            // `unit_hashes` yields one key per concept (concepts hold
            // several passages; `index build`'s report counts those).
            let mut units: Vec<(&str, &str, usize)> = Vec::new();
            let hashes = store.unit_hashes()?;
            for qid in hashes.keys() {
                let key = (qid.argosy.as_str(), qid.namespace.as_dir_name());
                match units.iter_mut().find(|(a, n, _)| (*a, *n) == key) {
                    Some((_, _, count)) => *count += 1,
                    None => units.push((key.0, key.1, 1)),
                }
            }
            units.sort();
            let total: usize = units.iter().map(|(_, _, n)| n).sum();

            if out.json {
                let by: Vec<serde_json::Value> = units
                    .iter()
                    .map(|(argosy, namespace, count)| {
                        serde_json::json!({
                            "argosy": argosy,
                            "namespace": namespace,
                            "concepts": count,
                        })
                    })
                    .collect();
                out.json(&serde_json::json!({
                    "db": db,
                    "model_id": store.model_id(),
                    "expected_model_id": expected_model,
                    "concepts": total,
                    "by_argosy_namespace": by,
                    "staleness": stale,
                }))?;
            } else {
                out.note(&format!(
                    "model: {}",
                    store.model_id().unwrap_or("<unrecorded>")
                ));
                out.note(&format!(
                    "expected model (current default): {expected_model}"
                ));
                out.note(&format!("concepts: {total}"));
                for (argosy, namespace, count) in &units {
                    out.note(&format!("  {argosy}/{namespace}: {count}"));
                }
                if stale.model_mismatch {
                    out.note("stale: model identity changed — `build` performs a full rebuild");
                } else if stale.added + stale.changed + stale.removed == 0 {
                    out.note(&format!(
                        "stale: up to date ({} unchanged)",
                        stale.unchanged
                    ));
                } else {
                    out.note(&format!(
                        "stale: {} added, {} changed, {} removed ({} unchanged)",
                        stale.added, stale.changed, stale.removed, stale.unchanged
                    ));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        IndexVerb::Build => {
            let context = ProjectContext::open_project(&root)?;
            let store = SqliteVecStore::open(&db)?;
            // Announce the pause on stderr — never stdout, the
            // machine-readable channel — and not in lexical mode.
            let provider = runtime_provider(config)?;
            note_model_load(out, &provider);
            note_remote_backend(out, &provider);
            let mut index = Index::new(provider, store).with_chunk_config(config.chunk_config());
            let mut progress = IndexProgress::new(out);
            let report = index
                .reconcile_with_progress(&context, |done, total| progress.update(done, total))?;
            drop(progress);
            if out.json {
                out.json(&report)?;
            } else {
                let how = if report.rebuilt { "rebuilt" } else { "updated" };
                out.note(&format!(
                    "index {how}: {} concept(s) ({} passage(s)) upserted, {} removed, {} unchanged [{}]",
                    report.upserted,
                    report.passages,
                    report.removed,
                    report.unchanged,
                    report.model_id
                ));
            }
            // Invisible-Unicode flags stripped from indexed text — loud by design.
            for warning in &report.warnings {
                out.warn(warning);
            }
            Ok(ExitCode::SUCCESS)
        }
        IndexVerb::Query(q) => {
            let context = ProjectContext::open_project(&root)?;
            if !db.is_file() {
                out.note(&format!(
                    "no index at {} — run `argosy index build`",
                    db.display()
                ));
                if out.json {
                    out.json(&serde_json::json!({"hits": [], "db": db}))?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            // Read-only like `status`: the query text embeds in-process, never in the store.
            let store = SqliteVecStore::open_read_only(&db)?;
            let provider = runtime_provider(config)?;
            note_model_load(out, &provider);
            let index = Index::new(provider, store);
            let query = Query {
                text: q.text.clone(),
                k: q.k.unwrap_or(config.index.default_k),
                filter: build_filter(q),
            };
            let hits = index.search(&context, &query)?;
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
            let context = ProjectContext::open_project(&root)?;
            if !db.is_file() {
                out.note(&format!(
                    "no index at {} — run `argosy index build`",
                    db.display()
                ));
                if out.json {
                    out.json(&serde_json::json!({"report": null, "db": db}))?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            // Read-only like `query`: the eval measures the built index as-is.
            let store = SqliteVecStore::open_read_only(&db)?;
            let provider = runtime_provider(config)?;
            note_model_load(out, &provider);
            let index = Index::new(provider, store);

            let mut dataset = read_eval_dataset(&args.dataset)?;
            apply_floor_overrides(&mut dataset, args)?;
            let report = argosy::index::eval::run_eval(&index, &context, &dataset)?;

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

    use argosy::context::ProjectContext;
    use argosy::error::Error;
    use argosy::index::Index;
    use argosy::index::sqlite::SqliteVecStore;
    use argosy::mcp::{ArgosyMcpServer, McpState, ProjectSession, SessionFactory, Toolsets};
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
    let db_name = config.index_db_name().to_string();
    let spec = provider_spec(config)?;
    let chunk_config = config.chunk_config();
    // Search mode is fixed for the process; hybrid loads lazily, lexical never.
    let search_mode = config.index.search_mode;
    // Trust tiers come from local configuration, never a book's self-claim (SEC-2).
    let trust = config.trust_policy();
    // Projects open lazily through this factory (each tool call names its
    // project via `cwd`); stdout is the stdio protocol channel: every
    // diagnostic is stderr.
    let factory: SessionFactory<RuntimeProvider, SqliteVecStore> = Arc::new(move |root| {
        let context = ProjectContext::open_project(root)?;
        let store = SqliteVecStore::open(argosy::pull::project_argosy_dir(root)?.join(&db_name))?;
        // The lazy provider keeps the open instant: the model loads only
        // when something actually needs embedding.
        let provider = match search_mode {
            argosy::config::SearchModeConfig::Hybrid => RuntimeProvider::Embedding(Box::new(
                argosy::index::animist::LazyAnimistProvider::new(spec.clone()),
            )),
            argosy::config::SearchModeConfig::Lexical => {
                RuntimeProvider::Lexical(argosy::index::LexicalOnlyProvider)
            }
        };
        let mut index = Index::new(provider, store).with_chunk_config(chunk_config);
        // A failed reconcile must not fail the open — it degrades search
        // quality, never correctness; mutating tools re-attempt on every
        // write.
        match index.reconcile(&context) {
            Ok(report) => eprintln!(
                "argosy mcp: {}: index reconciled ({} upserted, {} removed, {} unchanged)",
                root.display(),
                report.upserted,
                report.removed,
                report.unchanged
            ),
            Err(err) => eprintln!(
                "argosy mcp: {}: warning: index reconcile failed ({err:#}); serving degraded — \
                 search may error or miss changes until `argosy index build` succeeds",
                root.display()
            ),
        }
        Ok(ProjectSession::new(context, index)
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
            argosy::codetools::review::ReviewRuleSet::from_context(&session.context, &session.trust)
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
            "paths: embed_cache_dir={}, index_db_name={}",
            config
                .embed_cache_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<default>".to_string()),
            config.index_db_name()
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
