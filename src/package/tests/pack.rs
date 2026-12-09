//! A bundle as the store holds it: the parity sweep over every fixture, the
//! directory → pack conversion, and packaging from either form.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::bundle::{BundleFiles, Namespace};
use crate::skill::{Skill, SkillForm};
use crate::store::{PackFile, StoreError};
use crate::styleguide::StyleguideRule;
use crate::testutil::{pack_of, packed};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Every directory under `tests/fixtures/`, sorted.
fn fixtures() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(fixture_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn fixture(name: &str) -> PathBuf {
    fixture_dir().join(name)
}

/// One namespace's concepts as listed, or the error listing it failed with.
type Concepts = Result<Vec<(String, String)>, String>;

/// Everything a reader can see of an open bundle.
#[derive(Debug, PartialEq, Eq)]
struct Listing {
    manifest: (String, String, Option<String>, Option<String>),
    namespaces: Vec<Namespace>,
    concepts: Vec<(Namespace, Concepts)>,
    skills: Vec<(String, String, SkillForm, String)>,
    rules: Vec<(String, String)>,
}

fn listing(argosy: &Argosy) -> Listing {
    let manifest = argosy.manifest();
    let namespaces = argosy.namespaces_present();
    let mut concepts = Vec::new();
    let visited = Namespace::RESERVED
        .iter()
        .map(|name| Namespace::from_dir_name(name))
        .chain(namespaces.iter().filter(|ns| !ns.is_reserved()).cloned());
    for ns in visited {
        // Listing is a hard error on an unreadable or unparseable concept;
        // the error is part of what the forms must agree on.
        let listed = argosy
            .concepts(&ns)
            .map(|concepts| {
                concepts
                    .into_iter()
                    .map(|(id, concept)| (id.to_string(), concept.to_string()))
                    .collect()
            })
            .map_err(|error| error.to_string());
        concepts.push((ns, listed));
    }
    let skills = Skill::list(argosy)
        .unwrap()
        .into_iter()
        .map(|skill| {
            (
                skill.name,
                skill.entry_point.to_string(),
                skill.form,
                skill.description,
            )
        })
        .collect();
    let rules = StyleguideRule::list(argosy)
        .unwrap()
        .into_iter()
        .map(|rule| (rule.id().to_string(), rule.concept().to_string()))
        .collect();
    Listing {
        manifest: (
            manifest.name().to_string(),
            manifest.argosy_version().to_string(),
            manifest.okf_version().map(str::to_string),
            manifest.description().map(str::to_string),
        ),
        namespaces,
        concepts,
        skills,
        rules,
    }
}

fn not_an_argosy_reason(error: &Error) -> &str {
    match error {
        Error::NotAnArgosy { reason, .. } => reason,
        other => panic!("expected NotAnArgosy, got {other:?}"),
    }
}

#[test]
fn every_fixture_reads_the_same_from_a_directory_and_a_pack() {
    let fixtures = fixtures();
    assert!(fixtures.len() >= 20, "the sweep must cover the fixtures");

    for name in fixtures {
        let dir = fixture(&name);
        let (pack, _store) = pack_of(&dir);

        let from_directory = Argosy::validate(&dir);
        let from_pack = Argosy::validate_pack(&pack);
        assert_eq!(
            from_directory.findings(),
            from_pack.findings(),
            "{name}: validation findings differ between the forms"
        );
        assert_eq!(
            from_directory.is_conformant(),
            from_pack.is_conformant(),
            "{name}"
        );

        // Bundles that do not open are compared in the next test.
        let from_directory = match Argosy::open(&dir) {
            Ok(argosy) => argosy,
            Err(error) => {
                assert!(
                    matches!(&error, Error::NotAnArgosy { .. }),
                    "{name}: {error}"
                );
                continue;
            }
        };
        let listed = listing(&from_directory);
        let packed = packed(&dir);
        assert_eq!(
            listed,
            listing(&packed),
            "{name}: listings differ between the forms"
        );
        // Every directory lists the same entries in the same order: a pack's
        // paths sort differently from names (`-` and `.` before `/`), and
        // validation reports `skill/` entries in listing order.
        let directories: Vec<PathBuf> = std::iter::once(PathBuf::new())
            .chain(
                from_directory
                    .source()
                    .walk(Path::new(""))
                    .entries
                    .into_iter()
                    .filter(|e| e.is_dir)
                    .map(|e| e.rel),
            )
            .collect();
        for rel in &directories {
            assert_eq!(
                from_directory.source().read_dir(rel).unwrap(),
                packed.source().read_dir(rel).unwrap(),
                "{name}: `{}` lists differently between the forms",
                rel.display()
            );
        }
        assert!(packed.root().is_none(), "{name}: a pack has no root");
        assert!(
            from_directory.root().is_some(),
            "{name}: a directory has a root"
        );

        // Every concept reads back through `read`, byte for byte.
        for (ns, concepts) in &listed.concepts {
            for (id, text) in concepts.iter().flatten() {
                let rel = format!("{id}.md");
                let bytes = packed.read(&rel).unwrap().expect(id);
                assert_eq!(
                    Concept::from_bytes(&bytes, &rel).unwrap().to_string(),
                    *text,
                    "{name}: {id}"
                );
                assert!(packed.is_file(&rel), "{name}: {id}");
                assert!(packed.has_namespace(ns), "{name}: {ns:?}");
            }
        }
        assert!(
            !packed.is_file("memory"),
            "{name}: a directory is not a file"
        );
        assert_eq!(
            packed.read("nope/missing.md").unwrap(),
            None,
            "{name}: a missing file reads as absent"
        );
    }
}

#[test]
fn fixtures_that_do_not_open_fail_the_same_way_from_a_pack() {
    let mut refused = 0;
    for name in fixtures() {
        let dir = fixture(&name);
        let from_directory = Argosy::open(&dir);
        let (pack, _store) = pack_of(&dir);
        let pack_path = pack.path().to_path_buf();
        let from_pack = Argosy::from_pack(pack);
        match (from_directory, from_pack) {
            (Ok(_), Ok(_)) => {}
            (Err(a), Err(b)) => {
                refused += 1;
                assert_eq!(not_an_argosy_reason(&a), not_an_argosy_reason(&b), "{name}");
                // The error names the pack, since there is no directory to point at.
                assert!(
                    matches!(&b, Error::NotAnArgosy { path, .. } if *path == pack_path),
                    "{name}: {b}"
                );
            }
            (a, b) => panic!("{name}: one form opens and the other does not: {a:?} / {b:?}"),
        }
    }
    assert!(
        refused >= 5,
        "the sweep must cover bundles that do not open"
    );
}
#[test]
fn a_fresh_local_argosy_opens_and_lists_from_a_pack() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("fresh");
    LocalArgosy::init(&root, Some("fresh"), None).unwrap();

    let (pack, _store) = pack_of(&root);
    let report = Argosy::validate_pack(&pack);
    assert!(report.is_conformant(), "{report}");
    let argosy = Argosy::from_pack(pack).unwrap();
    assert_eq!(argosy.manifest().name(), "fresh");
    // Empty directories are not stored; nothing a reader can ask for is lost.
    assert!(argosy.namespaces_present().is_empty());
    for ns in [
        Namespace::Document,
        Namespace::Memory,
        Namespace::Skill,
        Namespace::Styleguide,
    ] {
        assert!(!argosy.has_namespace(&ns));
        assert!(argosy.concepts(&ns).unwrap().is_empty());
    }
    assert!(Skill::list(&argosy).unwrap().is_empty());
    assert!(StyleguideRule::list(&argosy).unwrap().is_empty());
    assert!(!argosy.has_namespace(&Namespace::Custom("..".into())));
}

#[test]
fn a_pack_without_a_manifest_is_not_an_argosy() {
    let dir = TempDir::new().unwrap();
    write(&dir.path().join("notes"), "readme.md", "not a bundle\n");
    let (pack, _store) = pack_of(&dir.path().join("notes"));
    let err = Argosy::from_pack(pack).unwrap_err();
    assert!(
        matches!(&err, Error::NotAnArgosy { reason, .. } if reason.contains("STR-2")),
        "{err}"
    );
}

fn by_path(root: &Path) -> BTreeMap<String, PackFile> {
    pack_files(root)
        .unwrap()
        .into_iter()
        .map(|file| (file.path.clone(), file))
        .collect()
}

#[test]
fn pack_files_keeps_memory_and_skips_derivative_directories() {
    let dir = TempDir::new().unwrap();
    let root = fixture_argosy(&dir);
    write(&root, ".git/HEAD", "ref: refs/heads/main\n");

    let files = by_path(&root);
    assert!(
        files.contains_key("memory/gotchas.md"),
        "the store keeps memory/"
    );
    assert!(files.contains_key("custom/product/faq.md"));
    assert!(
        !files
            .keys()
            .any(|path| path.starts_with(".argosy/") || path.starts_with(".git/")),
        "derivative directories stay out: {:?}",
        files.keys().collect::<Vec<_>>()
    );
    assert_eq!(files.len(), 5, "{:?}", files.keys().collect::<Vec<_>>());
    assert_eq!(
        files["argosy.md"].path, "argosy.md",
        "paths are `/`-separated"
    );
}

#[cfg(unix)]
#[test]
fn pack_files_materializes_inner_links_refuses_escapes_and_keeps_execute_bits() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = TempDir::new().unwrap();
    let root = dir.path().join("bundle");
    write(&root, "argosy.md", MANIFEST);
    let real = "---\ntype: Document\n---\nbody\n";
    write(&root, "document/real.md", real);
    write(&root, "skill/deploy/run.sh", "#!/bin/sh\n");
    let script = root.join("skill/deploy/run.sh");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    // A link into the derived index is refused, as packaging refuses aliases
    // into what it excludes.
    write(&root, ".argosy/index.db", "sqlite bytes");
    write(
        &root,
        ".git/config",
        "[remote \"origin\"]\nurl = https://token@host\n",
    );
    write(
        &root,
        "memory/gotchas.md",
        "---\ntype: Memory\n---\nprivate\n",
    );

    std::os::unix::fs::symlink("real.md", root.join("document/alias.md")).unwrap();
    let outside = dir.path().join("outside.md");
    fs::write(&outside, "secret\n").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("document/escape.md")).unwrap();
    let err = pack_files(&root).unwrap_err();
    assert!(matches!(&err, Error::SymlinkEscape { .. }), "{err}");
    fs::remove_file(root.join("document/escape.md")).unwrap();

    std::os::unix::fs::symlink("../.argosy/index.db", root.join("document/into-index.md")).unwrap();
    let err = pack_files(&root).unwrap_err();
    assert!(matches!(&err, Error::SymlinkEscape { .. }), "{err}");
    fs::remove_file(root.join("document/into-index.md")).unwrap();

    // `memory/` is kept, but an alias to it would ship private content from a
    // package made from the pack, where `package()` on the directory refuses.
    std::os::unix::fs::symlink("../memory/gotchas.md", root.join("document/into-memory.md"))
        .unwrap();
    let err = pack_files(&root).unwrap_err();
    assert!(
        matches!(&err, Error::SymlinkEscape { path, .. } if *path == root.join("document/into-memory.md")),
        "{err}"
    );
    fs::remove_file(root.join("document/into-memory.md")).unwrap();

    // `.git/` is skipped outright, and its config can carry credentialed URLs.
    std::os::unix::fs::symlink("../.git/config", root.join("document/cfg.md")).unwrap();
    let err = pack_files(&root).unwrap_err();
    assert!(matches!(&err, Error::SymlinkEscape { .. }), "{err}");
    fs::remove_file(root.join("document/cfg.md")).unwrap();

    let files = by_path(&root);
    assert_eq!(files["document/alias.md"].bytes, real.as_bytes());
    assert_eq!(files["document/real.md"].bytes, real.as_bytes());
    // A direct `memory/` file is not an alias and is still stored.
    assert!(files.contains_key("memory/gotchas.md"));
    assert!(files["skill/deploy/run.sh"].executable);
    assert!(!files["document/real.md"].executable);
    assert!(!files.contains_key(".argosy/index.db"));
    assert!(!files.keys().any(|path| path.starts_with(".git/")));
}

#[cfg(unix)]
#[test]
fn pack_files_skips_dangling_and_directory_links_like_the_readers_do() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("bundle");
    write(&root, "argosy.md", MANIFEST);
    write(
        &root,
        "document/real.md",
        "---\ntype: Document\ndescription: Real.\n---\nbody\n",
    );
    write(&root, "document/assets-real/logo.svg", "<svg/>\n");
    // A link to a directory inside the bundle: the walk never followed it, and
    // read the directory under its own name; readers never see the alias.
    std::os::unix::fs::symlink("assets-real", root.join("document/assets")).unwrap();
    // A link whose target does not exist.
    std::os::unix::fs::symlink("missing.md", root.join("document/dangling.md")).unwrap();

    // A directory link that escapes is still refused, as a file link is.
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("document/escape")).unwrap();
    let err = pack_files(&root).unwrap_err();
    assert!(matches!(&err, Error::SymlinkEscape { .. }), "{err}");
    fs::remove_file(root.join("document/escape")).unwrap();

    let files = by_path(&root);
    assert!(!files.contains_key("document/assets"), "{files:?}");
    assert!(!files.contains_key("document/dangling.md"), "{files:?}");
    assert!(files.contains_key("document/assets-real/logo.svg"));

    // The readers ignored those links too, so both forms list the same.
    let from_directory = Argosy::open(&root).unwrap();
    let packed = packed(&root);
    assert_eq!(listing(&from_directory), listing(&packed));
}

#[cfg(unix)]
#[test]
fn pack_files_refuses_names_a_pack_would_rename() {
    let dir = TempDir::new().unwrap();
    let root = fixture_argosy(&dir);
    // An ordinary byte in a Unix file name, which a pack reads as a separator.
    write(
        &root,
        "document/a\\b.md",
        "---\ntype: Document\n---\nbody\n",
    );
    let err = pack_files(&root).unwrap_err();
    assert!(
        matches!(&err, Error::Validation { reason } if reason.contains("a\\b.md") && reason.contains("backslash")),
        "{err}"
    );
}

#[cfg(unix)]
#[test]
fn pack_path_refuses_what_it_cannot_store_verbatim() {
    use std::os::unix::ffi::OsStrExt as _;

    assert_eq!(
        payload::pack_path(Path::new("document/a.md")).unwrap(),
        "document/a.md"
    );
    // A name that is not UTF-8 has no pack path at all. (APFS refuses to
    // create one, so the check is made in memory rather than on disk.)
    let bad = PathBuf::from(std::ffi::OsStr::from_bytes(b"document/bad\xff.md"));
    let err = payload::pack_path(&bad).unwrap_err();
    assert!(
        matches!(&err, Error::Validation { reason } if reason.contains("not UTF-8") && reason.contains("bad\u{FFFD}.md")),
        "{err}"
    );
    let err = payload::pack_path(Path::new("document/a\\b.md")).unwrap_err();
    assert!(
        matches!(&err, Error::Validation { reason } if reason.contains("backslash") && reason.contains("a\\b.md")),
        "{err}"
    );
}

#[cfg(windows)]
#[test]
fn pack_path_separates_with_slashes() {
    assert_eq!(
        payload::pack_path(Path::new("document\\a.md")).unwrap(),
        "document/a.md"
    );
}

#[test]
fn packaging_from_a_pack_warns_when_the_index_is_requested() {
    let dir = TempDir::new().unwrap();
    let root = fixture_argosy(&dir);
    let from_directory = Argosy::open(&root).unwrap();
    let from_pack = packed(&root);
    let options = PackageOptions {
        include_index: true,
        format: PackageFormat::Directory,
    };

    // A pack holds no `.argosy/`; the option cannot be honoured, and the report says so.
    let dest = dir.path().join("from-pack");
    let report = package(&from_pack, &dest, &options).unwrap();
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("include_index") && w.contains(".argosy/")),
        "{:?}",
        report.warnings
    );
    assert!(!dest.join(".argosy").exists());

    // The directory form ships the index and has nothing to warn about.
    let dest = dir.path().join("from-directory");
    let report = package(&from_directory, &dest, &options).unwrap();
    assert!(dest.join(".argosy/index.db").is_file());
    assert!(
        !report.warnings.iter().any(|w| w.contains("include_index")),
        "{:?}",
        report.warnings
    );
}

#[cfg(unix)]
#[test]
fn a_damaged_pack_reads_as_a_store_error_not_a_missing_file() {
    let dir = TempDir::new().unwrap();
    let root = fixture_argosy(&dir);
    let (pack, _store) = pack_of(&root);
    // The last file in the pack is `memory/gotchas.md`: flip its last byte.
    let path = pack.path().to_path_buf();
    let mut bytes = fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        pack.read("memory/gotchas.md"),
        Err(StoreError::Corrupt { .. })
    ));

    let argosy = Argosy::from_pack(pack).unwrap();
    let err = argosy.read("memory/gotchas.md").unwrap_err();
    assert!(matches!(&err, Error::Store { .. }), "{err}");
}

#[test]
fn a_packed_fixture_exports_byte_identical_files() {
    let dir = fixture("valid-acme-billing");
    let (pack, _store) = pack_of(&dir);
    let out = TempDir::new().unwrap();
    pack.export(&out.path().join("out")).unwrap();
    for file in pack_files(&dir).unwrap() {
        assert_eq!(
            fs::read(dir.join(&file.path)).unwrap(),
            file.bytes,
            "{}",
            file.path
        );
        assert_eq!(
            fs::read(out.path().join("out").join(&file.path)).unwrap(),
            file.bytes,
            "{}",
            file.path
        );
    }
}

/// Every file under `root`, read, by `/`-separated relative path.
fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, rel: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(root.join(rel)).unwrap() {
            let entry = entry.unwrap();
            let rel = rel.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                walk(root, &rel, out);
            } else {
                out.insert(
                    rel.to_string_lossy().replace('\\', "/"),
                    fs::read(root.join(&rel)).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, Path::new(""), &mut out);
    out
}

#[test]
fn packaging_from_a_pack_gives_what_packaging_the_directory_does() {
    let dir = TempDir::new().unwrap();
    let root = fixture_argosy(&dir);
    let from_directory = Argosy::open(&root).unwrap();
    let from_pack = packed(&root);

    for format in [PackageFormat::Directory, PackageFormat::TarGz] {
        let options = PackageOptions {
            include_index: false,
            format,
        };
        let stem = match format {
            PackageFormat::Directory => "dir",
            PackageFormat::TarGz => "tar",
        };
        let a = dir.path().join(format!("from-directory-{stem}"));
        let b = dir.path().join(format!("from-pack-{stem}"));
        let report_a = package(&from_directory, &a, &options).unwrap();
        let report_b = package(&from_pack, &b, &options).unwrap();
        assert_eq!(report_a.name, report_b.name);
        assert_eq!(report_a.files_copied, report_b.files_copied, "{format:?}");
        assert!(
            report_a.memory_excluded && report_b.memory_excluded,
            "{format:?}"
        );
        assert_eq!(report_a.warnings, report_b.warnings, "{format:?}");

        match format {
            PackageFormat::Directory => {
                let a = tree(&a);
                let b = tree(&b);
                assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
                for (rel, bytes) in &a {
                    assert_eq!(&b[rel], bytes, "{rel}");
                }
                assert!(a.contains_key(INTEGRITY_FILENAME));
                assert!(!a.contains_key("memory/gotchas.md"));
                assert!(!a.contains_key(".argosy/index.db"));
                assert_eq!(a.len(), 5, "{a:?}");
            }
            PackageFormat::TarGz => {
                assert_eq!(
                    fs::read(&a).unwrap(),
                    fs::read(&b).unwrap(),
                    "byte-identical archives"
                );
            }
        }
    }
}
