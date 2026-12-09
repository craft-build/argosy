//! OKF concepts: markdown documents with optional YAML frontmatter.

use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use snafu::{IntoError, OptionExt, ResultExt, ensure};
use yaml_serde::{Mapping, Value};

use crate::error::{Error, IoSnafu, MissingFrontmatterSnafu, Result, ValidationSnafu, YamlSnafu};

/// Maximum frontmatter nesting depth; deeper YAML would panic `to_string`'s emitter.
const MAX_FRONTMATTER_DEPTH: usize = 100;

fn yaml_depth(value: &Value) -> usize {
    /// Recursion is capped so adversarially deep YAML cannot overflow the stack.
    fn go(value: &Value, remaining: usize) -> usize {
        if remaining == 0 {
            return MAX_FRONTMATTER_DEPTH + 1;
        }
        match value {
            Value::Mapping(m) => 1 + m.values().map(|v| go(v, remaining - 1)).max().unwrap_or(0),
            Value::Sequence(s) => 1 + s.iter().map(|v| go(v, remaining - 1)).max().unwrap_or(0),
            _ => 1,
        }
    }
    go(value, MAX_FRONTMATTER_DEPTH + 1)
}

/// One markdown-plus-frontmatter document.
///
/// Frontmatter stays an ordered [`Mapping`] so unknown keys survive round-trips.
#[derive(Debug, Clone)]
pub struct Concept {
    frontmatter: Mapping,
    body: String,
    /// Where `body` starts in the text this concept was parsed from; 0 for one
    /// built from parts. Provenance, not content: see [`PartialEq`].
    body_offset: usize,
}

/// Two concepts are equal when their frontmatter and body are, whatever text
/// each was parsed from: a concept re-read from its own serialization equals
/// the original even when YAML normalization moved the body.
impl PartialEq for Concept {
    fn eq(&self, other: &Self) -> bool {
        self.frontmatter == other.frontmatter && self.body == other.body
    }
}

impl Concept {
    /// Builds a concept directly from its parts.
    ///
    /// Rejects frontmatter the YAML emitter cannot handle, keeping `to_string` infallible.
    pub fn new(frontmatter: Mapping, body: String) -> Result<Self> {
        let depth = yaml_depth(&Value::Mapping(frontmatter.clone()));
        ensure!(
            depth <= MAX_FRONTMATTER_DEPTH,
            ValidationSnafu {
                reason: format!(
                    "frontmatter nesting depth {depth} exceeds limit {MAX_FRONTMATTER_DEPTH}"
                )
            }
        );
        Ok(Self {
            frontmatter,
            body,
            body_offset: 0,
        })
    }

    /// The raw frontmatter mapping, preserving unknown keys in order.
    pub fn frontmatter(&self) -> &Mapping {
        &self.frontmatter
    }

    /// The markdown body, verbatim.
    pub fn body(&self) -> &str {
        &self.body
    }

    /// Byte offset of [`Concept::body`] in the text this concept was parsed
    /// from (BOM and frontmatter ahead of it included); 0 for a concept built
    /// from [`Concept::new`], whose body is the whole text.
    pub fn body_offset(&self) -> usize {
        self.body_offset
    }

    /// Parses a concept from a string: a leading `---` line opens the frontmatter
    /// block; otherwise the whole input is the body.
    // Inherent companion to the `FromStr` impl — allows calling without importing the trait.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(input: &str) -> Result<Self> {
        Self::parse(input, None)
    }

    /// Reads and parses a concept from a file, attaching the path to errors.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).context(IoSnafu {
            path: path.to_path_buf(),
        })?;
        Self::from_bytes(&bytes, path)
    }

    /// Parses a concept from a file's bytes, attaching `path` to errors.
    ///
    /// `path` is only named in errors: a bundle read from a pack passes its
    /// bundle-relative path, since there is no file to point at.
    pub fn from_bytes(bytes: &[u8], path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = std::str::from_utf8(bytes).map_err(|source| {
            ValidationSnafu {
                reason: format!("`{}` is not UTF-8: {source}", path.display()),
            }
            .build()
        })?;
        Self::parse(text, Some(path.to_path_buf()))
    }

    fn parse(source: &str, path: Option<PathBuf>) -> Result<Self> {
        // Tolerate a UTF-8 BOM (Windows editors), which would otherwise hide the frontmatter.
        let input = source.strip_prefix('\u{feff}').unwrap_or(source);
        let first_line = input.lines().next().unwrap_or("");
        if first_line.trim_end_matches(['\r', '\n']) != "---" {
            return Self::at_offset(Mapping::new(), input.to_string(), source);
        }

        let fm_start = input.find('\n').map(|i| i + 1).unwrap_or(input.len());
        let rest = &input[fm_start..];

        let mut offset = 0;
        for line in rest.split_inclusive('\n') {
            if line.trim_end_matches(['\r', '\n']) == "---" {
                let yaml_text = &rest[..offset];
                let body = rest[offset + line.len()..].to_string();
                let frontmatter = if yaml_text.trim().is_empty() {
                    Mapping::new()
                } else {
                    let value: Value =
                        yaml_serde::from_str(yaml_text).map_err(|source| match &path {
                            Some(p) => YamlSnafu { path: p.clone() }.into_error(source),
                            None => ValidationSnafu {
                                reason: format!("failed to parse YAML frontmatter: {source}"),
                            }
                            .build(),
                        })?;
                    match value {
                        Value::Mapping(m) => m,
                        _ => return MissingFrontmatterSnafu { path }.fail(),
                    }
                };
                // Route through `new` for the depth guard that keeps `to_string` infallible.
                return Self::at_offset(frontmatter, body, source);
            }
            offset += line.len();
        }

        MissingFrontmatterSnafu { path }.fail()
    }

    /// [`Concept::new`] with the body's offset into the `source` it was cut
    /// from: the body is always a tail of the source, so the offset is the
    /// difference of their lengths, BOM and line endings included.
    fn at_offset(frontmatter: Mapping, body: String, source: &str) -> Result<Self> {
        let mut concept = Self::new(frontmatter, body)?;
        concept.body_offset = source.len() - concept.body.len();
        Ok(concept)
    }

    /// Serializes back to the markdown-plus-frontmatter form.
    ///
    /// Unknown keys and the body round-trip untouched; YAML formatting may normalize.
    // Inherent `to_string` is the serialization API; no `Display` impl is wanted.
    #[allow(clippy::inherent_to_string)]
    pub fn to_string(&self) -> String {
        if self.frontmatter.is_empty() {
            return self.body.clone();
        }
        // Cannot fail: every construction path depth-checks the frontmatter.
        let yaml = yaml_serde::to_string(&self.frontmatter)
            .expect("frontmatter depth is validated at construction");
        format!("---\n{yaml}---\n{}", self.body)
    }

    /// Writes the concept to a file, crash-atomically via a sibling temp file
    /// and rename.
    pub fn to_file(&self, path: impl AsRef<Path>) -> Result<()> {
        /// Per-call nonce so concurrent same-target writes stage to distinct files.
        static NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = path.as_ref();
        let file_name = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        let mut tmp_name = file_name.clone();
        tmp_name.push(format!(
            ".tmp-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let tmp = path.with_file_name(tmp_name);
        let write =
            std::fs::write(&tmp, self.to_string()).and_then(|()| std::fs::rename(&tmp, path));
        // Best-effort cleanup: a failed write must not litter the staging file.
        if write.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        write.context(IoSnafu {
            path: path.to_path_buf(),
        })
    }

    /// Looks up any frontmatter key, including unknown/custom ones.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.frontmatter.get(key)
    }

    /// Looks up a frontmatter key expected to hold a string.
    pub fn frontmatter_str(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }

    /// The frontmatter `type` field.
    pub fn concept_type(&self) -> Option<&str> {
        self.frontmatter_str("type")
    }

    /// The frontmatter `description` field.
    pub fn description(&self) -> Option<&str> {
        self.frontmatter_str("description")
    }

    /// The frontmatter `tags` field, from a sequence or a single string.
    ///
    /// Absent or ill-typed values yield an empty vec; non-string items are skipped.
    pub fn tags(&self) -> Vec<&str> {
        match self.get("tags") {
            Some(Value::Sequence(items)) => items.iter().filter_map(Value::as_str).collect(),
            Some(Value::String(s)) => vec![s.as_str()],
            _ => Vec::new(),
        }
    }

    /// True iff frontmatter has a non-empty `type`: argosy's only hard OKF requirement.
    pub fn is_okf_conformant(&self) -> bool {
        !self.frontmatter.is_empty() && self.concept_type().is_some_and(|t| !t.trim().is_empty())
    }
}

impl FromStr for Concept {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s, None)
    }
}

/// A concept's identity within one bundle: its forward-slash path from the
/// bundle root, `.md` stripped (e.g. `document/decisions/2026-05-caching`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConceptId(String);

impl serde::Serialize for ConceptId {
    /// Serializes as the slash-separated id string.
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl ConceptId {
    /// The slash-separated id.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Renders the id back to a relative path, restoring the `.md` extension.
    pub fn to_relative_path(&self) -> PathBuf {
        // Forward slashes are valid separators on all supported platforms.
        PathBuf::from(format!("{}.md", self.0))
    }
}

impl FromStr for ConceptId {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self> {
        let stripped = raw.strip_suffix(".md").unwrap_or(raw);
        let mut id = String::new();
        for segment in stripped.split('/') {
            match segment {
                "" => {
                    return ValidationSnafu {
                        reason: format!(
                            "invalid concept id `{raw}`: empty segment (absolute path or doubled separator?)"
                        ),
                    }
                    .fail();
                }
                "." => continue,
                ".." => {
                    return ValidationSnafu {
                        reason: format!("invalid concept id `{raw}`: `..` is not allowed"),
                    }
                    .fail();
                }
                s if s.contains(['\\', ':']) => {
                    // `:` would render as a drive-qualified absolute path on Windows.
                    return ValidationSnafu {
                        reason: format!("invalid concept id `{raw}`: `\\` and `:` are not allowed"),
                    }
                    .fail();
                }
                // The walk skips `.argosy/` at every depth; such an id would be unreadable.
                ".argosy" => {
                    return ValidationSnafu {
                        reason: format!(
                            "invalid concept id `{raw}`: `.argosy` is reserved for the \
                             bundle-local index"
                        ),
                    }
                    .fail();
                }
                s => {
                    if !id.is_empty() {
                        id.push('/');
                    }
                    id.push_str(s);
                }
            }
        }
        if id.is_empty() {
            return ValidationSnafu {
                reason: format!("invalid concept id `{raw}`: no segments"),
            }
            .fail();
        }
        Ok(Self(id))
    }
}

impl TryFrom<&Path> for ConceptId {
    type Error = Error;

    fn try_from(path: &Path) -> Result<Self> {
        let mut segments: Vec<&str> = Vec::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir | Component::ParentDir => {
                    return ValidationSnafu {
                        reason: format!(
                            "invalid concept path `{}`: must be relative with no `..`",
                            path.display()
                        ),
                    }
                    .fail();
                }
                Component::CurDir => continue,
                Component::Normal(segment) => {
                    segments.push(segment.to_str().with_context(|| ValidationSnafu {
                        reason: format!(
                            "invalid concept path `{}`: non-UTF-8 component",
                            path.display()
                        ),
                    })?)
                }
            }
        }
        if segments.is_empty() {
            return ValidationSnafu {
                reason: format!("invalid concept path `{}`: no segments", path.display()),
            }
            .fail();
        }
        ConceptId::from_str(&segments.join("/"))
    }
}

impl std::fmt::Display for ConceptId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_frontmatter() {
        let input = "---\ntype: Decision\ndescription: caching strategy\ntags:\n  - perf\n  - memory\n---\n# Body\n\nText here.\n";
        let concept = Concept::from_str(input).unwrap();
        assert_eq!(concept.concept_type(), Some("Decision"));
        assert_eq!(concept.description(), Some("caching strategy"));
        assert_eq!(concept.tags(), vec!["perf", "memory"]);
        assert_eq!(concept.body(), "# Body\n\nText here.\n");
        assert!(concept.is_okf_conformant());
    }

    #[test]
    fn tags_accept_single_string() {
        let concept = Concept::from_str("---\ntype: Note\ntags: solo\n---\nbody\n").unwrap();
        assert_eq!(concept.tags(), vec!["solo"]);
    }

    #[test]
    fn file_without_frontmatter_is_all_body_and_not_conformant() {
        let input = "# Just markdown\n\nNo frontmatter here.\n";
        let concept = Concept::from_str(input).unwrap();
        assert!(concept.frontmatter().is_empty());
        assert_eq!(concept.body(), input);
        assert!(!concept.is_okf_conformant());
    }

    #[test]
    fn empty_or_missing_type_is_not_conformant_but_unknown_type_is() {
        let no_type = Concept::from_str("---\ndescription: x\n---\nbody\n").unwrap();
        assert!(!no_type.is_okf_conformant());

        let empty_type = Concept::from_str("---\ntype: \"\"\n---\nbody\n").unwrap();
        assert!(!empty_type.is_okf_conformant());

        let unknown =
            Concept::from_str("---\ntype: Something Argosy Never Heard Of\n---\nbody\n").unwrap();
        assert!(unknown.is_okf_conformant());
    }

    #[test]
    fn unknown_keys_survive_round_trip() {
        let input = "---\ntype: Decision\ncustom_field: keepme\nnested:\n  deep: [1, 2]\n---\n# Body\nexact bytes\n";
        let concept = Concept::from_str(input).unwrap();

        let serialized = concept.to_string();
        let reparsed = Concept::from_str(&serialized).unwrap();
        assert_eq!(reparsed.frontmatter_str("custom_field"), Some("keepme"));
        assert_eq!(reparsed.get("nested"), concept.get("nested"));
        assert_eq!(reparsed.body(), concept.body());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concept.md");
        concept.to_file(&path).unwrap();
        let reloaded = Concept::from_file(&path).unwrap();
        assert_eq!(reloaded, concept);
    }

    /// A failed write or rename must not litter the staging file behind.
    #[test]
    fn to_file_cleans_up_the_staging_file_when_the_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("concept.md");
        // Renaming a file onto an existing directory fails.
        std::fs::create_dir(&target).unwrap();

        let concept = Concept::from_str("---\ntype: X\n---\nbody\n").unwrap();
        assert!(concept.to_file(&target).is_err());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "staging file must not linger");
    }

    /// Distinct staging files mean concurrent writes can never truncate each other.
    #[test]
    fn concurrent_to_file_on_one_target_never_tears() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("concept.md");
        let a = Concept::from_str("---\ntype: X\n---\na body\n").unwrap();
        let b = Concept::from_str("---\ntype: Y\n---\nb body\n").unwrap();

        let mut handles = Vec::new();
        for i in 0..32 {
            let concept = if i % 2 == 0 { a.clone() } else { b.clone() };
            let target = target.clone();
            handles.push(std::thread::spawn(move || concept.to_file(&target)));
        }
        for h in handles {
            assert!(h.join().unwrap().is_ok());
        }
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(
            text == a.to_string() || text == b.to_string(),
            "torn write: {text:?}"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn malformed_yaml_errors_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.md");
        std::fs::write(&path, "---\n: [unclosed\n---\nbody\n").unwrap();

        let err = Concept::from_file(&path).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("broken.md"),
            "error should name the file: {msg}"
        );
    }

    #[test]
    fn missing_file_io_error_names_the_path() {
        let err = Concept::from_file("/nonexistent-dir/nope.md").unwrap_err();
        assert!(err.to_string().contains("/nonexistent-dir/nope.md"));
    }

    #[test]
    fn from_bytes_parses_like_the_string_and_names_its_path_in_errors() {
        let text = "---\ntype: Decision\n---\n# Body\n";
        assert_eq!(
            Concept::from_bytes(text.as_bytes(), "document/x.md").unwrap(),
            Concept::from_str(text).unwrap()
        );

        let err =
            Concept::from_bytes(b"---\n: [unclosed\n---\nbody\n", "document/x.md").unwrap_err();
        assert!(
            matches!(&err, Error::Yaml { path, .. } if path == Path::new("document/x.md")),
            "{err}"
        );
    }

    #[test]
    fn from_bytes_refuses_non_utf8_in_both_forms() {
        let err = Concept::from_bytes(&[0xff, 0xfe, b'a'], "document/x.md").unwrap_err();
        assert!(matches!(&err, Error::Validation { .. }), "{err}");
        assert!(err.to_string().contains("not UTF-8"), "{err}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.md");
        std::fs::write(&path, [0xff, 0xfe, b'a']).unwrap();
        let err = Concept::from_file(&path).unwrap_err();
        assert!(matches!(err, Error::Validation { .. }), "{err}");
    }

    #[test]
    fn unclosed_frontmatter_is_an_error_not_a_panic() {
        let err = Concept::from_str("---\ntype: X\nbody with no closer\n").unwrap_err();
        assert!(matches!(err, Error::MissingFrontmatter { .. }));
    }

    #[test]
    fn concept_id_round_trips() {
        let id: ConceptId = "document/decisions/2026-05-caching".parse().unwrap();
        assert_eq!(id.to_string(), "document/decisions/2026-05-caching");
        assert_eq!(
            id.to_relative_path(),
            PathBuf::from("document/decisions/2026-05-caching.md")
        );

        let from_path =
            ConceptId::try_from(Path::new("document/decisions/2026-05-caching.md")).unwrap();
        assert_eq!(from_path, id);
    }

    #[test]
    fn concept_id_rejects_parent_and_absolute_paths() {
        assert!("../escape".parse::<ConceptId>().is_err());
        assert!("a/../b".parse::<ConceptId>().is_err());
        assert!("/absolute/path".parse::<ConceptId>().is_err());
        assert!("a\\b".parse::<ConceptId>().is_err());
        assert!(ConceptId::try_from(Path::new("../x.md")).is_err());
        assert!(ConceptId::try_from(Path::new("/abs/x.md")).is_err());
    }

    #[test]
    fn concept_id_rejects_colons() {
        assert!("C:/evil".parse::<ConceptId>().is_err());
        assert!("a:b".parse::<ConceptId>().is_err());
    }

    /// `.argosy` segments would write concepts the walk can never list.
    #[test]
    fn concept_id_rejects_argosy_segments() {
        assert!("document/.argosy/foo".parse::<ConceptId>().is_err());
        assert!(".argosy/foo".parse::<ConceptId>().is_err());
        // The string is only reserved as a whole segment.
        assert!("document/foo.argosy".parse::<ConceptId>().is_ok());
        assert!("document/argosy/foo".parse::<ConceptId>().is_ok());
    }

    #[test]
    fn utf8_bom_does_not_defeat_frontmatter_detection() {
        let concept = Concept::from_str("\u{feff}---\ntype: Decision\n---\nbody\n").unwrap();
        assert_eq!(concept.concept_type(), Some("Decision"));
        assert_eq!(concept.body(), "body\n");
        assert!(concept.is_okf_conformant());
    }

    #[test]
    fn body_offset_addresses_the_body_in_the_source() {
        for source in [
            "\u{feff}---\r\ntype: Decision\r\n---\r\n# Bodé 🦀\r\ntext\r\n",
            "---\ntype: Decision\n---\nbody\n",
            "# No frontmatter.\n",
            "\u{feff}# No frontmatter, behind a BOM.\n",
            "",
        ] {
            let concept = Concept::from_str(source).unwrap();
            assert_eq!(
                &source[concept.body_offset()..],
                concept.body(),
                "the offset addresses the body in {source:?}"
            );
        }
        // Built from parts, the body is the whole text.
        let built = Concept::new(Mapping::new(), "body".to_string()).unwrap();
        assert_eq!(built.body_offset(), 0);
        // The offset is provenance, not content: the same concept built from
        // parts (offset 0) equals the parsed one.
        let parsed = Concept::from_str("---\ntype: X\n---\nb\n").unwrap();
        assert_eq!(parsed.body_offset(), 16);
        let from_parts =
            Concept::new(parsed.frontmatter().clone(), parsed.body().to_string()).unwrap();
        assert_eq!(from_parts.body_offset(), 0);
        assert_eq!(from_parts, parsed);
    }

    #[test]
    fn non_mapping_frontmatter_is_malformed_frontmatter() {
        let err = Concept::from_str("---\n- one\n- two\n---\nbody\n").unwrap_err();
        assert!(matches!(err, Error::MissingFrontmatter { .. }));
    }

    #[test]
    fn tags_skips_non_string_sequence_items() {
        let concept =
            Concept::from_str("---\ntype: Note\ntags: [ok, 3, also-ok]\n---\nx\n").unwrap();
        assert_eq!(concept.tags(), vec!["ok", "also-ok"]);
    }

    #[test]
    fn new_rejects_infeasibly_deep_frontmatter_so_serialization_cannot_panic() {
        let mut inner = Value::Null;
        for i in 0..(MAX_FRONTMATTER_DEPTH + 10) {
            let mut m = Mapping::new();
            m.insert(Value::String(format!("k{i}")), inner);
            inner = Value::Mapping(m);
        }
        let deep = match inner {
            Value::Mapping(m) => m,
            _ => unreachable!(),
        };
        assert!(Concept::new(deep, String::new()).is_err());
    }

    #[test]
    fn parse_rejects_infeasibly_deep_frontmatter_so_serialization_cannot_panic() {
        // Parsed input gets the same depth guard, or `to_string` could panic.
        let mut yaml = "v".to_string();
        for _ in 0..(MAX_FRONTMATTER_DEPTH + 10) {
            yaml = format!("{{a: {yaml}}}");
        }
        let input = format!("---\nk: {yaml}\n---\nbody\n");
        let err = Concept::from_str(&input).unwrap_err();
        assert!(
            matches!(err, Error::Validation { .. }),
            "expected a validation error, got {err}"
        );

        // Just under the limit still parses and serializes fine.
        let mut yaml = "v".to_string();
        for _ in 0..50 {
            yaml = format!("{{a: {yaml}}}");
        }
        let concept = Concept::from_str(&format!("---\nk: {yaml}\n---\nbody\n")).unwrap();
        assert!(concept.to_string().contains("body"));
    }
}
