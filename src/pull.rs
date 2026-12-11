//! Where argosy keeps its state, and the git helpers that pulling, updating
//! and syncing into the store share ([`crate::store::imports`]).
//!
//! Argosy data lives under the user's state dir ([`state_dir`]), never in
//! the project tree: agents working the tree would just read the markdown
//! directly, bypassing the argosy MCP tools.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use snafu::{IntoError, OptionExt, ResultExt, ensure};

use serde::Serialize;

use crate::error::{IoSnafu, Result, ValidationSnafu};

/// The checkout name of a project's local (writable) bundle: `<state>/projects/<slug>/default`.
pub const LOCAL_ARGOSY_NAME: &str = "default";

/// The sidecar in a project's state-dir slot recording its canonical project
/// root, so the catalog can map slots back to projects and flag stale ones.
pub const SLOT_ROOT_FILE: &str = ".project-root";

/// The user's argosy state root that every argosy path derives from:
/// `$XDG_STATE_HOME/argosy`, `~/.local/state/argosy`, or on Windows
/// `%USERPROFILE%\AppData\Local\argosy`.
pub fn state_dir() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| home_state_base(PathBuf::from(home)))
        })
        .with_context(|| ValidationSnafu {
            reason: "cannot locate the argosy state directory: set XDG_STATE_HOME or HOME"
                .to_string(),
        })?;
    Ok(base.join("argosy"))
}

/// The per-user state base under `home`: `~/.local/state` on Unix,
/// `<home>\AppData\Local` on Windows.
fn home_state_base(home: PathBuf) -> PathBuf {
    if cfg!(windows) {
        home.join("AppData").join("Local")
    } else {
        home.join(".local").join("state")
    }
}

/// The directory of user-installed argosies shared by every project: `<state>/global`.
pub fn global_argosy_dir() -> Result<PathBuf> {
    Ok(state_dir()?.join("global"))
}

/// The state-dir slug of a project root: its final directory component plus
/// the first 8 hex digits of the SHA-256 of its absolute path, so
/// same-named projects never share storage.
///
/// The root is canonicalized first, so different spellings map to one slug.
pub fn project_slug(project_root: impl AsRef<Path>) -> String {
    let root = project_root.as_ref();
    let canonical = root
        .canonicalize()
        .or_else(|_| std::path::absolute(root))
        .unwrap_or_else(|_| root.to_path_buf());
    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".to_string());
    let digest = crate::hash::sha256_hex(canonical.as_os_str().as_encoded_bytes());
    // The digest is lowercase ASCII hex, so slicing the first 8 bytes is safe.
    format!("{name}-{}", &digest[..8])
}

/// The directory holding a project's argosy state, never in the project tree:
/// today only its `.project-root` sidecar; before the store, its bundle and
/// checkouts, which [`crate::store::migrate`] brings over.
pub fn project_argosy_dir(project_root: impl AsRef<Path>) -> Result<PathBuf> {
    Ok(project_argosy_dir_at(&state_dir()?, project_root))
}

/// [`project_argosy_dir`] against an explicit state root (tests and hosts
/// inject a tempdir).
pub fn project_argosy_dir_at(state_root: &Path, project_root: impl AsRef<Path>) -> PathBuf {
    state_root.join("projects").join(project_slug(project_root))
}

/// The canonical spelling of `project_root`: its resolved path when the
/// directory exists, else its absolutized spelling.
///
/// The fallback keeps a deleted project's slot stable.
pub fn canonical_project_root(project_root: impl AsRef<Path>) -> PathBuf {
    let root = project_root.as_ref();
    root.canonicalize()
        .or_else(|_| std::path::absolute(root))
        .unwrap_or_else(|_| root.to_path_buf())
}

/// Records `project_root`'s canonical path in its state-dir slot, creating
/// the slot directory if needed, and returns the slot path.
pub fn record_project_root_at(
    state_root: &Path,
    project_root: impl AsRef<Path>,
) -> Result<PathBuf> {
    let slot = project_argosy_dir_at(state_root, project_root.as_ref());
    fs::create_dir_all(&slot).context(IoSnafu { path: slot.clone() })?;
    let sidecar = slot.join(SLOT_ROOT_FILE);
    let canonical = canonical_project_root(project_root);
    fs::write(&sidecar, canonical.to_string_lossy().as_bytes())
        .context(IoSnafu { path: sidecar })?;
    Ok(slot)
}

/// [`record_project_root_at`] against the resolved [`state_dir`].
pub fn record_project_root(project_root: impl AsRef<Path>) -> Result<PathBuf> {
    record_project_root_at(&state_dir()?, project_root)
}

/// The project root recorded for `slot` by [`record_project_root_at`], if any.
pub fn recorded_project_root(slot: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(slot.join(SLOT_ROOT_FILE)).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// Maps a failed `git` process spawn. A missing binary is a setup problem, not
/// an I/O problem on the destination.
fn git_spawn_error(dest: &Path, err: std::io::Error) -> crate::error::Error {
    if err.kind() == std::io::ErrorKind::NotFound {
        return ValidationSnafu {
            reason: "`git` was not found on PATH; `argosy pull` shells out to \
                     `git clone`, so install git (or fix PATH) and retry"
                .to_string(),
        }
        .build();
    }
    IoSnafu {
        path: dest.to_path_buf(),
    }
    .into_error(err)
}

/// True iff `commit` is a 40- or 64-hex-digit object id, so it can never be
/// parsed by git as an option or a path.
pub(crate) fn ensure_valid_commit_id(commit: &str) -> Result<()> {
    let well_formed =
        (commit.len() == 40 || commit.len() == 64) && commit.bytes().all(|b| b.is_ascii_hexdigit());
    ensure!(
        well_formed,
        ValidationSnafu {
            reason: format!(
                "invalid commit id `{commit}`: expected a 40- or 64-hex-digit object id"
            )
        }
    );
    Ok(())
}

/// Runs `git` inside `dir`, mapping a non-zero exit to a validation error
/// that carries git's stderr.
pub(crate) fn git_in_dir(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|err| git_spawn_error(dir, err))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return ValidationSnafu {
            reason: format!(
                "`git {}` failed ({}): {}",
                args.join(" "),
                output.status,
                stderr.trim()
            ),
        }
        .fail();
    }
    Ok(output)
}

/// Clones `url` into `dest`, removing `dest` on failure.
pub(crate) fn clone_url_to(url: &str, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest.parent().unwrap_or_else(|| Path::new("."))).context(IoSnafu {
        path: dest.to_path_buf(),
    })?;
    let output = Command::new("git")
        .args(["clone", "--quiet", url])
        .arg(dest)
        .output()
        .map_err(|err| git_spawn_error(dest, err))?;
    if !output.status.success() {
        let _ = fs::remove_dir_all(dest);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return ValidationSnafu {
            reason: format!(
                "`git clone {url}` failed ({status}): {stderr}",
                status = output.status,
                stderr = stderr.trim()
            ),
        }
        .fail();
    }
    Ok(())
}

/// The allowed `integrity` spellings in an import lockfile entry: whether an
/// import carried an integrity sidecar when it was pulled.
pub fn integrity_status_strings() -> &'static [&'static str] {
    &["verified", "no sidecar"]
}

/// The commit a checkout's git metadata resolves to, if any — the provenance
/// hits and reads report for imported content, and `None` is not an error.
///
/// Read from git files, not a subprocess, so opening imports stays cheap.
pub fn checkout_head_commit(checkout: &Path) -> Option<String> {
    fn is_commit_id(text: &str) -> bool {
        let text = text.trim();
        (text.len() == 40 || text.len() == 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
    }

    let git_dir = git_dir_of(checkout)?;
    let head = fs::read_to_string(git_dir.join("HEAD"))
        .ok()?
        .trim()
        .to_string();
    // Detached HEAD names the commit directly.
    if is_commit_id(&head) {
        return Some(head);
    }
    let ref_name = head.strip_prefix("ref: ")?.trim();
    if let Ok(loose) = fs::read_to_string(git_dir.join(ref_name))
        && is_commit_id(&loose)
    {
        return Some(loose.trim().to_string());
    }
    // `^`-prefixed peel lines fail the shape check and drop out.
    let packed = fs::read_to_string(git_dir.join("packed-refs")).ok()?;
    packed.lines().find_map(|line| {
        let (hash, name) = line.split_once(' ')?;
        (name.trim() == ref_name && is_commit_id(hash)).then(|| hash.to_string())
    })
}

/// The namespaces whose changes steer agents directly; a pin moves only
/// after the importer has reviewed the diff of these.
pub const REVIEW_NAMESPACES: [&str; 2] = ["skill", "styleguide"];

/// File changes by area: the two review namespaces, and everything else,
/// for the summary `update` prints before asking to move the pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct ChangeCounts {
    /// Files added, removed, or changed under `skill/`.
    pub skill: usize,
    /// Files added, removed, or changed under `styleguide/`.
    pub styleguide: usize,
    /// Files changed anywhere else (manifest, documents, sidecar).
    pub other: usize,
}

impl ChangeCounts {
    /// Changes across the whole book.
    pub fn total(&self) -> usize {
        self.skill + self.styleguide + self.other
    }
}

/// What preparing an update found: the change between the import's pinned
/// commit and what its tracked ref resolves to now, with the diff an
/// importer must review.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UpdatePlan {
    /// The import's name, as its scope lists it.
    pub name: String,
    /// The URL the candidate was cloned from.
    pub url: String,
    /// The ref the update followed to find `to_commit`.
    pub reference: String,
    /// The commit the import is pinned to (`None` for an import without a
    /// pin, which a store never lists).
    pub from_commit: Option<String>,
    /// The commit the tracked ref resolves to now.
    pub to_commit: String,
    /// Whether `from_commit` already is `to_commit` (nothing to apply).
    pub up_to_date: bool,
    /// Changed-file counts across the whole book.
    pub counts: ChangeCounts,
    /// Unified diff of `skill/` and `styleguide/` between the current tree
    /// and the candidate, with `## …` notes for namespaces that appear on
    /// only one side; empty when nothing changed.
    pub review_diff: String,
}

/// True iff `name` is a usable import name: a safe bundle name that
/// additionally never starts with `-`, since it reaches git as a path
/// argument while its content is fetched.
pub fn is_safe_checkout_name(name: &str) -> bool {
    crate::bundle::is_safe_bundle_name(name) && !name.starts_with('-')
}

/// Resolves `reference` at `url` to a commit id via `git ls-remote`,
/// preferring `refs/heads/<reference>` over `refs/tags/<reference>` when a
/// name exists as both, and never returning anything but a verified
/// hex object id.
pub fn resolve_remote_commit(url: &str, reference: &str) -> Result<String> {
    ensure!(
        !url.is_empty() && !url.starts_with('-'),
        ValidationSnafu {
            reason: format!("invalid url `{url}`: pass a git URL or remote name, not an option"),
        }
    );
    ensure!(
        !reference.is_empty() && !reference.starts_with('-'),
        ValidationSnafu {
            reason: format!(
                "invalid ref `{reference}`: pass a branch, tag, or `HEAD`, not an option"
            ),
        }
    );
    let output = Command::new("git")
        .args(["ls-remote", url, &format!("{reference}*")])
        .output()
        .map_err(|err| git_spawn_error(root_cwd(), err))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return ValidationSnafu {
            reason: format!(
                "`git ls-remote {url} {reference}` failed ({}): {}",
                output.status,
                stderr.trim()
            ),
        }
        .fail();
    }
    // Lines are `<sha>\t<refname>`; the trailing `*` in the pattern widens
    // the tail match so annotated tags also emit their peeled
    // `refs/tags/x^{}` line naming the commit — pins must record that, or
    // HEAD (a commit) never equals the tag pin. Resolution picks by exact
    // refname, so the glob's extra lines are filtered out.
    let lines = String::from_utf8_lossy(&output.stdout);
    let mut heads: Option<String> = None;
    let mut tags: Option<String> = None;
    let mut peeled_tags: Option<String> = None;
    let mut exact: Option<String> = None;
    let mut any: Option<String> = None;
    for line in lines.lines() {
        let Some((sha, refname)) = line.split_once('\t') else {
            continue;
        };
        let (sha, refname) = (sha.trim(), refname.trim());
        if !(sha.len() == 40 || sha.len() == 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if refname == format!("refs/heads/{reference}") {
            heads = Some(sha.to_string());
        } else if refname == format!("refs/tags/{reference}^{{}}") {
            peeled_tags = Some(sha.to_string());
        } else if refname == format!("refs/tags/{reference}") {
            tags = Some(sha.to_string());
        } else if refname == reference {
            exact = exact.or(Some(sha.to_string()));
        }
        any = any.or(Some(sha.to_string()));
    }
    heads
        .or(peeled_tags)
        .or(tags)
        .or(exact)
        .or(any)
        .ok_or_else(|| {
            ValidationSnafu {
                reason: format!("`{reference}` does not resolve to a commit at `{url}`"),
            }
            .build()
        })
}

/// The default branch `url`'s HEAD points at (`"main"`, `"master"`), or
/// `"HEAD"` when the remote does not say.
pub fn default_remote_branch(url: &str) -> Result<String> {
    ensure!(
        !url.is_empty() && !url.starts_with('-'),
        ValidationSnafu {
            reason: format!("invalid url `{url}`: pass a git URL or remote name, not an option"),
        }
    );
    let output = Command::new("git")
        .args(["ls-remote", "--symref", url, "HEAD"])
        .output()
        .map_err(|err| git_spawn_error(root_cwd(), err))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return ValidationSnafu {
            reason: format!(
                "`git ls-remote --symref {url} HEAD` failed ({}): {}",
                output.status,
                stderr.trim()
            ),
        }
        .fail();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    // First line: `ref: refs/heads/main\tHEAD`.
    for line in stdout.lines() {
        if let Some(target) = line.trim().strip_prefix("ref:") {
            let target = target.split('\t').next().unwrap_or(target).trim();
            if let Some(branch) = target.strip_prefix("refs/heads/") {
                return Ok(branch.to_string());
            }
        }
    }
    Ok("HEAD".to_string())
}

/// A placeholder cwd for git spawn errors that have no natural directory.
fn root_cwd() -> &'static Path {
    Path::new("/")
}

/// The `origin` URL and tracked branch of an existing checkout, read from
/// git's own files so a checkout pulled before lockfiles existed can be
/// adopted into one. `None` when the checkout has no git metadata or no
/// `origin` remote; the ref falls back to `HEAD` for detached checkouts.
pub fn checkout_remote(checkout: &Path) -> Option<(String, String)> {
    let git_dir = git_dir_of(checkout)?;
    let config = fs::read_to_string(git_dir.join("config")).ok()?;

    let mut url: Option<String> = None;
    let mut merge_of: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut section = (String::new(), String::new());
    for line in config.lines() {
        let line = line.trim();
        if let Some(header) = line.strip_prefix('[') {
            let header = header.split(']').next().unwrap_or(header);
            // `[remote "origin"]` / `[branch "main"]` / `[core]`
            let mut parts = header.split_whitespace();
            section = match (parts.next(), parts.next()) {
                (Some(kind), Some(labeled)) => {
                    let label = labeled.trim_matches('"');
                    (kind.to_string(), label.to_string())
                }
                (Some(kind), None) => (kind.to_string(), String::new()),
                _ => (String::new(), String::new()),
            };
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let (key, value) = (key.trim(), value.trim());
            // Strip trailing `;`/`#` comments the way git config allows.
            let value = value
                .split([';', '#'])
                .next()
                .unwrap_or(value)
                .trim()
                .trim_matches('"');
            match section {
                (ref kind, ref label) if kind == "remote" && label == "origin" => {
                    if key == "url" && url.is_none() {
                        url = Some(value.to_string());
                    }
                }
                (ref kind, _) if kind == "branch" && key == "merge" => {
                    let branch = section.1.clone();
                    merge_of.insert(branch, value.to_string());
                }
                _ => {}
            }
        }
    }
    let url = url?;
    // The ref to follow: the branch HEAD sits on, when it tracks one.
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(ref_name) = head.strip_prefix("ref: ") {
        let branch = ref_name.trim().strip_prefix("refs/heads/")?;
        let reference = merge_of
            .get(branch)
            .and_then(|merge| merge.strip_prefix("refs/heads/"))
            .unwrap_or(branch);
        return Some((url, reference.to_string()));
    }
    Some((url, "HEAD".to_string()))
}

/// The `.git` directory of `checkout` (following one `gitdir:` indirection),
/// or `None` when it has no git metadata.
fn git_dir_of(checkout: &Path) -> Option<PathBuf> {
    let git = checkout.join(".git");
    let metadata = fs::symlink_metadata(&git).ok()?;
    if metadata.file_type().is_dir() {
        Some(git)
    } else {
        let pointer = fs::read_to_string(&git).ok()?;
        let target = pointer.strip_prefix("gitdir:")?.trim();
        Some(checkout.join(target))
    }
}

impl ChangeCounts {
    /// Counts one changed file into its bucket, by first path component.
    pub(crate) fn bump(&mut self, rel: &Path) {
        match rel
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
        {
            Some(first) if first == REVIEW_NAMESPACES[0] => self.skill += 1,
            Some(first) if first == REVIEW_NAMESPACES[1] => self.styleguide += 1,
            _ => self.other += 1,
        }
    }
}

/// Rewrites the path spellings of a `git diff --no-index` run into
/// `a/<ns>/…` / `b/<ns>/…` headers, so the review diff names book paths,
/// not state-dir scratch directories. Only diff header line shapes are
/// touched; body lines pass through verbatim.
pub(crate) fn normalize_diff_paths(diff: &str, old_arg: &str, new_arg: &str, ns: &str) -> String {
    let header = |line: &str| {
        line.starts_with("diff --git")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("rename ")
            || line.starts_with("copy ")
            || line.starts_with("Binary files")
    };
    diff.lines()
        .map(|line| {
            if !header(line) {
                return line.to_string();
            }
            // Prefixed forms first; `new_arg` starts with `old_arg`'s name,
            // so bare forms are replaced newest-first.
            line.replace(&format!("a/{old_arg}"), &format!("a/{ns}"))
                .replace(&format!("b/{new_arg}"), &format!("b/{ns}"))
                .replace(new_arg, ns)
                .replace(old_arg, ns)
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use tempfile::TempDir;

    use super::*;

    /// Builds a minimal bundle at `dir` and commits it as a git repo.
    fn git_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("argosy.md"),
            "---\ntype: Argosy Manifest\nname: remote-rules\nargosy_version: \"1.2.0\"\n---\n# remote-rules\n",
        )
        .unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        git(&["init", "--quiet"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--quiet",
            "-m",
            "x",
        ]);
    }

    #[test]
    fn git_spawn_failure_reports_spawn_not_io() {
        let err = git_spawn_error(
            Path::new("/tmp/dest"),
            std::io::Error::from(std::io::ErrorKind::NotFound),
        );
        let msg = err.to_string();
        assert!(msg.contains("`git` was not found on PATH"), "got {msg}");
        assert!(!msg.contains("dest"), "no misleading path: {msg}");

        // Any other spawn failure stays an I/O error on the destination.
        let err = git_spawn_error(
            Path::new("/tmp/dest"),
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        );
        assert!(matches!(err, crate::error::Error::Io { .. }), "got {err:?}");
    }

    #[cfg(not(windows))]
    #[test]
    fn home_state_base_is_posix_local_state() {
        assert_eq!(
            home_state_base(PathBuf::from("/home/u")),
            PathBuf::from("/home/u/.local/state")
        );
    }

    #[test]
    fn project_slug_is_name_plus_a_short_hash_of_the_absolute_path() {
        let a = Path::new("/home/me/Projects/craft");
        let slug = project_slug(a);
        assert!(
            slug.starts_with("craft-") && slug.len() == "craft-".len() + 8,
            "got {slug}"
        );
        assert!(
            slug["craft-".len()..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "hash is lowercase hex: {slug}"
        );
        assert_ne!(slug, project_slug(Path::new("/home/you/Projects/craft")));
        assert_eq!(slug, project_slug(a));
    }

    #[cfg(unix)]
    #[test]
    fn project_slug_canonicalizes_so_symlinked_spellings_share_one_slug() {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real-project");
        fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("linked");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(project_slug(&real), project_slug(&link));
    }

    #[test]
    fn project_argosy_dir_at_nests_the_slug_under_projects() {
        let dir = project_argosy_dir_at(Path::new("/state/argosy"), "/home/me/Projects/craft");
        assert_eq!(
            dir.parent().unwrap(),
            Path::new("/state/argosy/projects"),
            "got {}",
            dir.display()
        );
        assert!(
            dir.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("craft-")),
            "got {}",
            dir.display()
        );
    }

    #[test]
    fn record_project_root_writes_and_reads_back_the_canonical_root() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state/argosy");
        let project = tmp.path().join("work/myproj");
        fs::create_dir_all(&project).unwrap();

        let slot = record_project_root_at(&state, &project).unwrap();
        assert_eq!(slot, project_argosy_dir_at(&state, &project));
        let recorded = recorded_project_root(&slot).unwrap();
        assert_eq!(recorded, canonical_project_root(&project));
        assert!(recorded.is_absolute());

        // A deleted project keeps its absolutized spelling so stale slots stay detectable.
        fs::remove_dir_all(&project).unwrap();
        assert_eq!(recorded_project_root(&slot), Some(recorded));
    }

    #[test]
    fn recorded_project_root_is_none_without_a_sidecar() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(recorded_project_root(tmp.path()), None);
    }

    #[test]
    fn a_clone_reports_its_head_commit() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        git_repo(&repo);
        let root = tmp.path().join("store");
        clone_url_to(repo.to_str().unwrap(), &root.join("shared")).unwrap();

        let commit = checkout_head_commit(&root.join("shared")).unwrap();
        assert_eq!(commit.len(), 40, "a sha1 object id: {commit}");
        assert!(
            commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "lowercase hex: {commit}"
        );
        // It is genuinely the remote's HEAD, not a ref spelling.
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert_eq!(commit, String::from_utf8_lossy(&out.stdout).trim());
    }

    #[test]
    fn head_commit_resolves_a_packed_ref() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        git_repo(&repo);
        let root = tmp.path().join("store");
        clone_url_to(repo.to_str().unwrap(), &root.join("shared")).unwrap();

        // After a server-side repack the branch lives only in packed-refs.
        let git_dir = root.join("shared/.git");
        let head = fs::read_to_string(git_dir.join("HEAD")).unwrap();
        let ref_name = head.trim().strip_prefix("ref: ").unwrap().to_string();
        let loose = fs::read_to_string(git_dir.join(&ref_name))
            .unwrap()
            .trim()
            .to_string();
        fs::remove_file(git_dir.join(&ref_name)).unwrap();
        fs::write(
            git_dir.join("packed-refs"),
            format!("# pack-refs-with: peeled fully-peeled sorted\n{loose} {ref_name}\n"),
        )
        .unwrap();

        assert_eq!(
            checkout_head_commit(&root.join("shared")).unwrap(),
            loose,
            "packed-refs answers when the loose ref is gone"
        );
    }

    #[test]
    fn a_detached_head_reports_the_commit_directly() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        git_repo(&repo);
        let root = tmp.path().join("store");
        clone_url_to(repo.to_str().unwrap(), &root.join("shared")).unwrap();
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(root.join("shared"))
            .output()
            .unwrap();
        let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
        fs::write(root.join("shared/.git/HEAD"), &commit).unwrap();

        assert_eq!(checkout_head_commit(&root.join("shared")).unwrap(), commit);
    }

    #[test]
    fn a_checkout_without_git_metadata_reports_no_commit() {
        let tmp = TempDir::new().unwrap();
        // A plain tree (hosts point imports at these) and garbage HEADs.
        fs::create_dir_all(tmp.path().join("plain/argosy.md").parent().unwrap()).unwrap();
        assert_eq!(checkout_head_commit(&tmp.path().join("plain")), None);

        let junk = tmp.path().join("junk");
        fs::create_dir_all(junk.join(".git")).unwrap();
        fs::write(junk.join(".git/HEAD"), "not a ref\n").unwrap();
        assert_eq!(checkout_head_commit(&junk), None);
    }

    /// Runs git in `dir`, panicking with git's stderr on failure.
    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit_all(dir: &Path, message: &str) {
        run_git(
            dir,
            &["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"],
        );
        run_git(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--quiet",
                "-m",
                message,
            ],
        );
    }

    fn head_sha(dir: &Path) -> String {
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A book repo on branch `main` with one commit and a skill file.
    fn book_repo(dir: &Path) -> String {
        fs::create_dir_all(dir.join("skill")).unwrap();
        fs::write(
            dir.join("argosy.md"),
            "---\ntype: Argosy Manifest\nname: remote-rules\nargosy_version: \"1.2.0\"\n---\n# remote-rules\n",
        )
        .unwrap();
        fs::write(dir.join("skill/one.md"), "old line\n").unwrap();
        run_git(dir, &["init", "--quiet", "-b", "main"]);
        commit_all(dir, "one");
        dir.to_string_lossy().into_owned()
    }

    #[test]
    fn checkout_remote_reads_origin_and_tracking_branch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let url = book_repo(&repo);
        let root = tmp.path().join("store");
        clone_url_to(&url, &root.join("shared")).unwrap();

        let (found_url, reference) = checkout_remote(&root.join("shared")).unwrap();

        assert_eq!(found_url, url);
        assert_eq!(reference, "main");
    }

    #[test]
    fn checkout_remote_of_a_plain_tree_is_none() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("plain")).unwrap();
        assert_eq!(checkout_remote(&tmp.path().join("plain")), None);
    }

    #[test]
    fn resolve_remote_commit_prefers_a_branch_over_a_same_named_tag() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let url = book_repo(&repo);
        let first = head_sha(&repo);
        run_git(&repo, &["tag", "main", &first]);
        fs::write(repo.join("skill/one.md"), "second\n").unwrap();
        commit_all(&repo, "two");
        let second = head_sha(&repo);

        assert_eq!(resolve_remote_commit(&url, "main").unwrap(), second);
        assert_eq!(resolve_remote_commit(&url, "HEAD").unwrap(), second);
        assert!(
            resolve_remote_commit(&url, "no-such-ref").is_err(),
            "an unresolvable ref is an error, not a guess"
        );
    }

    #[test]
    fn default_remote_branch_names_the_heads_branch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let url = book_repo(&repo);

        assert_eq!(default_remote_branch(&url).unwrap(), "main");
    }

    #[test]
    fn normalize_diff_paths_rewrites_only_headers() {
        let diff = "diff --git a/shared/skill/one.md b/shared.update-1/skill/one.md\n\
                    index 0906fba..86ba82a 100644\n\
                    --- a/shared/skill/one.md\n\
                    +++ b/shared.update-1/skill/one.md\n\
                    @@ -1 +1 @@\n\
                    -old\n\
                    +a/shared/skill/one.md stays in the body\n";

        let normalized =
            normalize_diff_paths(diff, "shared/skill", "shared.update-1/skill", "skill");

        assert!(normalized.contains("diff --git a/skill/one.md b/skill/one.md"));
        assert!(normalized.contains("--- a/skill/one.md"));
        assert!(normalized.contains("+++ b/skill/one.md"));
        assert!(
            normalized.contains("+a/shared/skill/one.md stays in the body"),
            "body lines pass through verbatim: {normalized}"
        );
    }

    #[test]
    fn a_checkout_name_never_reaches_git_as_an_option() {
        assert!(is_safe_checkout_name("company-rules"));
        assert!(is_safe_checkout_name("shared_2"));
        for bad in [
            "-shared",
            "",
            "bad name",
            "bad/name",
            "bad\\name",
            ".",
            "..",
        ] {
            assert!(!is_safe_checkout_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn an_annotated_tag_resolves_to_the_commit_it_points_at() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let url = book_repo(&repo);
        let first = head_sha(&repo);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "tag",
                "-a",
                "-m",
                "t",
                "v1",
            ],
        );
        fs::write(repo.join("skill/one.md"), "second\n").unwrap();
        commit_all(&repo, "two");

        // The tag object's sha differs from the commit it points at; a pin
        // must record the commit, or HEAD never equals it.
        assert_eq!(resolve_remote_commit(&url, "v1").unwrap(), first);
    }
}
