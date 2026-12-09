//! The typed model and namespace contract for `skill/` concepts. A skill is
//! instructions a harness loads on demand; its materials stay plain concepts.
//! [`Skill::list`] is tolerant, and [`validate`] surfaces the breakage.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::bundle::{Argosy, BundleFiles, EntryKind, Finding, Namespace, Severity};
use crate::concept::{Concept, ConceptId};
use crate::error::Result;

/// The `type` every skill entry-point concept must carry.
const TYPE: &str = "Skill";

/// How a skill is laid out in the bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillForm {
    /// A single concept file directly under `skill/`.
    SingleFile,
    /// A directory under `skill/` holding the entry point plus materials;
    /// `root` is the bundle-relative skill directory.
    Directory { root: PathBuf },
}

/// A discovered skill: its name, entry-point concept id, and routing description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// The entry point's file stem, e.g. `deploy` for either form.
    pub name: String,
    /// The entry-point concept's id within the bundle.
    pub entry_point: ConceptId,
    /// The entry point's `description`: what the skill does and when to reach for it.
    pub description: String,
    /// File- or directory-form.
    pub form: SkillForm,
}

impl Skill {
    /// Lists every contract-satisfying skill under `skill/`, sorted by name;
    /// failing candidates are skipped silently — see [`Argosy::validate_skills`].
    pub fn list(argosy: &Argosy) -> Result<Vec<Skill>> {
        if !argosy.has_namespace(&Namespace::Skill) {
            return Ok(Vec::new());
        }
        let source = argosy.source();
        let mut skills = Vec::new();
        for candidate in candidates(source)? {
            if let Some(skill) = load(&candidate, source) {
                skills.push(skill);
            }
        }
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(skills)
    }
}

/// One top-level `skill/` entry that could be a skill.
struct Candidate {
    /// Bundle-relative path of the entry-point concept.
    entry_rel: PathBuf,
    form: SkillForm,
}

/// Enumerates top-level candidates, skipping OKF listing files and stray
/// non-markdown files (a validation question, not discovery).
fn candidates(files: &impl BundleFiles) -> Result<Vec<Candidate>> {
    let mut out = Vec::new();
    for (name, kind) in files.read_dir(Path::new("skill"))? {
        let Some(name) = name.to_str() else { continue };
        let base = PathBuf::from("skill").join(name);
        match kind {
            EntryKind::Dir => out.push(Candidate {
                entry_rel: base.join(format!("{name}.md")),
                form: SkillForm::Directory { root: base },
            }),
            EntryKind::File
                if !Namespace::is_listing_file(name)
                    && Path::new(name).extension() == Some(OsStr::new("md")) =>
            {
                out.push(Candidate {
                    entry_rel: base,
                    form: SkillForm::SingleFile,
                })
            }
            _ => {}
        }
    }
    Ok(out)
}

/// The concept at `rel`, or `None` if it cannot be read or parsed. A symlink
/// is never read, so a symlinked entry point is not a skill.
fn parse(files: &impl BundleFiles, rel: &Path) -> Option<Concept> {
    let bytes = files.read(rel).ok()?;
    Concept::from_bytes(&bytes?, rel).ok()
}

/// Builds the typed view of a candidate, or `None` if it violates the
/// entry-point contract.
fn load(candidate: &Candidate, files: &impl BundleFiles) -> Option<Skill> {
    let concept = parse(files, &candidate.entry_rel)?;
    if concept.concept_type().map(str::trim) != Some(TYPE) {
        return None;
    }
    let description = concept.description()?.trim();
    if description.is_empty() || concept.body().trim().is_empty() {
        return None;
    }
    Some(Skill {
        name: candidate
            .entry_rel
            .file_stem()
            .and_then(OsStr::to_str)?
            .to_string(),
        entry_point: ConceptId::try_from(candidate.entry_rel.as_path()).ok()?,
        description: description.to_string(),
        form: candidate.form.clone(),
    })
}

/// Validates the `skill/` namespace contract of the bundle in `files`;
/// structural failures are [`Argosy::validate`]'s job and are skipped here
/// rather than doubly reported.
pub(crate) fn validate(files: &impl BundleFiles) -> Vec<Finding> {
    let ns_dir = Path::new("skill");
    // A symlinked namespace reads as absent, as in listing, or validation
    // would report on files outside the bundle.
    if files.kind(ns_dir) != Some(EntryKind::Dir) {
        return Vec::new();
    }
    let mut findings = Vec::new();
    // An unreadable `skill/` is already the structural layer's finding.
    let entries = match files.read_dir(ns_dir) {
        Ok(entries) => entries,
        Err(_) => return findings,
    };

    for (name, kind) in entries {
        let name = name.to_string_lossy().into_owned();
        let rel = PathBuf::from("skill").join(&name);
        match kind {
            // A symlinked entry is the structural layer's finding; contract
            // checks would read through the link.
            EntryKind::Symlink => continue,
            EntryKind::File => {
                if Namespace::is_listing_file(&name) {
                    continue;
                }
                if Path::new(&name).extension() != Some(OsStr::new("md")) {
                    findings.push(Finding::new(
                        Severity::Warning,
                        Some("SKL-1"),
                        Some(rel),
                        "a skill is a markdown concept file or a directory; this stray file \
                         is neither (SKL-1)",
                    ));
                    continue;
                }
                if let Some(concept) = parse(files, &rel) {
                    entry_point_findings(&rel, &concept, &mut findings);
                }
            }
            EntryKind::Dir => {
                // An unreadable skill directory is the structural layer's
                // finding; the entry point's presence there would be a guess.
                let dir_entries = match files.read_dir(&rel) {
                    Ok(entries) => entries,
                    Err(_) => continue,
                };
                let entry_name = format!("{name}.md");
                let entry_rel = rel.join(&entry_name);
                // The entry point must exist as a file — a directory named
                // `deploy.md` does not count. A symlinked entry point is the
                // structural layer's, so treat it as seen.
                let entry_point = dir_entries
                    .iter()
                    .find(|(n, _)| n == OsStr::new(&entry_name));
                let entry_point_file = entry_point
                    .is_some_and(|(_, kind)| matches!(kind, EntryKind::File | EntryKind::Symlink));
                if !entry_point_file {
                    findings.push(Finding::new(
                        Severity::Error,
                        Some("SKL-2"),
                        Some(rel.clone()),
                        format!(
                            "directory-form skill `skill/{name}/` must contain its entry point \
                             `{entry_name}`"
                        ),
                    ));
                    continue;
                }
                if entry_point.is_some_and(|(_, kind)| *kind == EntryKind::Symlink) {
                    continue;
                }
                if let Some(concept) = parse(files, &entry_rel) {
                    entry_point_findings(&entry_rel, &concept, &mut findings);
                }
                // Info only: nothing enforceable — mandating `references/`
                // would penalize legitimate layouts.
                let stray = dir_entries.iter().any(|(n, _)| {
                    let s = n.to_str().unwrap_or("");
                    s != entry_name
                        && s != "references"
                        && s != ".argosy"
                        // OKF listing/history files are legitimate anywhere.
                        && !Namespace::is_listing_file(s)
                });
                if stray {
                    findings.push(Finding::new(
                        Severity::Info,
                        Some("SKL-6"),
                        Some(rel),
                        "supporting materials live outside `references/`; the `references/` \
                         convention keeps entry points uncluttered (SKL-6)",
                    ));
                }
            }
            EntryKind::Other => findings.push(Finding::new(
                Severity::Error,
                Some("SKL-1"),
                Some(rel),
                "a skill must be a markdown concept file or a directory; this entry is \
                 neither (SKL-1)",
            )),
        }
    }
    findings
}

/// The entry-point checks on a parsed concept; untyped concepts are the
/// structural layer's, so only a present-but-wrong `type` fires here.
pub(crate) fn entry_point_findings(rel: &Path, concept: &Concept, findings: &mut Vec<Finding>) {
    let Some(ty) = concept.concept_type() else {
        return;
    };
    // An empty `type` counts as untyped to `is_okf_conformant`; the generic
    // pass already reports it, so don't double-report.
    if ty.trim().is_empty() {
        return;
    }
    if ty.trim() != TYPE {
        findings.push(Finding::new(
            Severity::Error,
            Some("SKL-3"),
            Some(rel.to_path_buf()),
            format!("skill entry point has type `{ty}`, expected `{TYPE}`"),
        ));
    }
    if concept.description().is_none_or(|d| d.trim().is_empty()) {
        findings.push(Finding::new(
            Severity::Error,
            Some("SKL-4"),
            Some(rel.to_path_buf()),
            "skill entry point must set a non-empty `description`; harness routing depends \
             on it",
        ));
    }
    if concept.body().trim().is_empty() {
        findings.push(Finding::new(
            Severity::Error,
            Some("SKL-5"),
            Some(rel.to_path_buf()),
            "skill entry point body holds the skill's instructions and must not be empty",
        ));
    }
}

impl Argosy {
    /// Validates only the `skill/` namespace contract, rather than the full
    /// [`Argosy::validate`] report.
    pub fn validate_skills(&self) -> Vec<Finding> {
        validate(self.source())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::Source;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn error_ids(findings: &[Finding]) -> Vec<Option<&'static str>> {
        findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .map(|f| f.id)
            .collect()
    }

    #[test]
    fn list_returns_file_and_directory_form_skills() {
        let argosy = Argosy::open(fixture("valid-acme-billing")).unwrap();
        let skills = Skill::list(&argosy).unwrap();
        assert_eq!(skills.len(), 2);

        let ledger = &skills[0];
        assert_eq!(ledger.name, "reconcile-ledger");
        assert_eq!(ledger.entry_point.as_str(), "skill/reconcile-ledger");
        assert!(ledger.description.contains("payment processor"));
        assert_eq!(ledger.form, SkillForm::SingleFile);

        let keys = &skills[1];
        assert_eq!(keys.name, "rotate-api-keys");
        assert_eq!(
            keys.entry_point.as_str(),
            "skill/rotate-api-keys/rotate-api-keys"
        );
        assert_eq!(
            keys.form,
            SkillForm::Directory {
                root: PathBuf::from("skill/rotate-api-keys")
            }
        );
    }

    #[test]
    fn list_never_surfaces_supporting_materials_as_skills() {
        let argosy = Argosy::open(fixture("valid-acme-billing")).unwrap();
        let skills = Skill::list(&argosy).unwrap();
        let names: Vec<_> = skills.iter().map(|s| s.name.as_str()).collect();
        assert!(!names.contains(&"checklist"));
        // The checklist is still a raw concept of the namespace.
        let concepts = argosy.concepts(&Namespace::Skill).unwrap();
        assert!(
            concepts
                .iter()
                .any(|(id, _)| id.as_str() == "skill/rotate-api-keys/references/checklist")
        );
    }

    #[test]
    fn list_on_absent_namespace_is_empty() {
        let argosy = Argosy::open(fixture("untyped-concept")).unwrap();
        assert!(Skill::list(&argosy).unwrap().is_empty());
        assert!(argosy.validate_skills().is_empty());
    }

    #[test]
    fn skl1_stray_non_markdown_file_is_a_warning() {
        let findings = validate(&Source::directory(fixture("skill-stray-file")));
        assert_eq!(
            error_ids(&findings),
            vec![],
            "stray file must not be an error"
        );
        let warnings: Vec<_> = findings
            .iter()
            .filter(|f| f.severity == Severity::Warning && f.id == Some("SKL-1"))
            .collect();
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0].path.as_deref(),
            Some(Path::new("skill/notes.txt"))
        );
    }

    #[test]
    fn skl2_directory_skill_requires_entry_point() {
        let findings = validate(&Source::directory(fixture("skill-missing-entry-point")));
        assert_eq!(error_ids(&findings), vec![Some("SKL-2")]);
        assert_eq!(findings[0].path.as_deref(), Some(Path::new("skill/deploy")));
    }

    #[test]
    fn skl3_skill_entry_point_must_be_typed_skill() {
        let findings = validate(&Source::directory(fixture("skill-wrong-type")));
        assert_eq!(error_ids(&findings), vec![Some("SKL-3")]);
    }

    #[test]
    fn skl1_untyped_skill_is_the_generic_passes_job() {
        assert!(validate(&Source::directory(fixture("skill-untyped"))).is_empty());
        let report = Argosy::validate(fixture("skill-untyped"));
        let ids: Vec<_> = report.errors().map(|f| f.id).collect();
        // `skill/` has no conformance ID of its own, so the finding carries
        // none rather than a misleading bundle-level one.
        assert_eq!(ids, vec![None]);
    }

    #[test]
    fn skl4_skill_requires_description() {
        let findings = validate(&Source::directory(fixture("skill-missing-description")));
        assert_eq!(error_ids(&findings), vec![Some("SKL-4")]);
    }

    #[test]
    fn skl5_skill_requires_nonempty_body() {
        let findings = validate(&Source::directory(fixture("skill-empty-body")));
        assert_eq!(error_ids(&findings), vec![Some("SKL-5")]);
    }

    #[test]
    fn skl6_materials_outside_references_are_info_only() {
        let findings = validate(&Source::directory(fixture("skill-stray-materials")));
        assert!(error_ids(&findings).is_empty());
        let infos: Vec<_> = findings
            .iter()
            .filter(|f| f.severity == Severity::Info && f.id == Some("SKL-6"))
            .collect();
        assert_eq!(infos.len(), 1);
        // The valid fixture keeps materials under `references/` — no finding.
        assert!(validate(&Source::directory(fixture("valid-acme-billing"))).is_empty());
    }

    #[test]
    fn validate_skills_stays_silent_on_valid_fixture() {
        let argosy = Argosy::open(fixture("valid-acme-billing")).unwrap();
        assert!(argosy.validate_skills().is_empty());
    }

    const MANIFEST: &str = "---\ntype: Argosy Manifest\nname: t\nargosy_version: \"1.0.0\"\n\
                            okf_version: \"0.2\"\ndescription: t\n---\n# t\n";
    const VALID_SKILL: &str = "---\ntype: Skill\ndescription: does things\n---\ndo the things\n";

    /// Builds a minimal argosy in a temp dir: a valid manifest plus the given
    /// `(relative path, contents)` files.
    fn temp_bundle(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("argosy.md"), MANIFEST).unwrap();
        for (rel, contents) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        dir
    }

    #[test]
    fn dot_argosy_inside_skill_is_neither_skill_nor_finding() {
        let bundle = temp_bundle(&[
            ("skill/.argosy/index.db", "placeholder"),
            ("skill/deploy.md", VALID_SKILL),
        ]);
        assert_eq!(validate(&Source::directory(bundle.path())), vec![]);
        let argosy = Argosy::open(bundle.path()).unwrap();
        let skills = Skill::list(&argosy).unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "deploy");
    }

    #[test]
    fn skl3_empty_type_is_untyped_so_it_is_not_double_reported() {
        let bundle = temp_bundle(&[(
            "skill/deploy.md",
            "---\ntype: \"\"\ndescription: d\n---\nbody\n",
        )]);
        assert_eq!(validate(&Source::directory(bundle.path())), vec![]);
        let report = Argosy::validate(bundle.path());
        let errors: Vec<_> = report.errors().collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].path.as_deref(),
            Some(Path::new("skill/deploy.md"))
        );
        assert!(errors[0].message.contains("type"));
    }

    #[test]
    fn skl2_entry_point_must_be_a_file_not_a_directory() {
        let bundle = temp_bundle(&[]);
        std::fs::create_dir_all(bundle.path().join("skill/deploy/deploy.md")).unwrap();
        let findings = validate(&Source::directory(bundle.path()));
        assert_eq!(error_ids(&findings), vec![Some("SKL-2")]);
    }

    #[test]
    fn skl6_listing_files_inside_a_skill_dir_are_legitimate() {
        let bundle = temp_bundle(&[
            ("skill/deploy/deploy.md", VALID_SKILL),
            ("skill/deploy/index.md", "# skill index\n"),
        ]);
        assert_eq!(validate(&Source::directory(bundle.path())), vec![]);
    }

    /// Symlinked entry points are not skills: reads never follow symlinks.
    #[cfg(unix)]
    #[test]
    fn symlinked_entry_points_are_not_skills() {
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("skill.md");
        std::fs::write(&secret, VALID_SKILL).unwrap();

        let bundle = temp_bundle(&[("skill/real.md", VALID_SKILL)]);
        std::os::unix::fs::symlink(&secret, bundle.path().join("skill/leak.md")).unwrap();
        std::fs::create_dir_all(bundle.path().join("skill/deploy")).unwrap();
        std::os::unix::fs::symlink(&secret, bundle.path().join("skill/deploy/deploy.md")).unwrap();

        let argosy = Argosy::open(bundle.path()).unwrap();
        let skills = Skill::list(&argosy).unwrap();
        let names: Vec<_> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["real"]);
        // Validation stays silent: symlink reporting belongs to the structural layer.
        assert_eq!(validate(&Source::directory(bundle.path())), vec![]);
    }

    /// A symlinked `skill/` namespace reads as absent in validation.
    #[cfg(unix)]
    #[test]
    fn symlinked_skill_namespace_reads_as_absent_in_validation() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("notes")).unwrap();
        std::fs::write(outside.path().join("notes/stray.txt"), "x\n").unwrap();

        let bundle = temp_bundle(&[]);
        std::os::unix::fs::symlink(outside.path(), bundle.path().join("skill")).unwrap();

        assert!(validate(&Source::directory(bundle.path())).is_empty());
        // The structural layer owns the symlinked-namespace finding (STR-7).
        let report = Argosy::validate(bundle.path());
        let ids: Vec<_> = report.errors().map(|f| f.id).collect();
        assert_eq!(ids, vec![Some("STR-7")]);
    }
}
