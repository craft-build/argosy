//! The per-user cache root every model download derives from: an argosy
//! override variable, else `$XDG_CACHE_HOME`, else `~/.cache`
//! (`AppData\Local` on Windows).

use std::ffi::OsString;
use std::path::PathBuf;

use snafu::OptionExt;

use crate::error::{Result, ValidationSnafu};

/// [`base_from`] with the `XDG_CACHE_HOME` / `HOME` / `USERPROFILE` reads done
/// here; `override_dir` is the caller's own override variable, if set.
pub(crate) fn base(override_dir: Option<OsString>, missing_reason: &str) -> Result<PathBuf> {
    base_from(
        override_dir,
        std::env::var_os("XDG_CACHE_HOME"),
        std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")),
        missing_reason,
    )
}

/// The cache root for `override_dir` (set and non-empty), else
/// `xdg_cache_home`, else the per-user cache directory under `home`.
///
/// `missing_reason` is the message when nothing is set; it names the override
/// the caller's feature reads.
pub(crate) fn base_from(
    override_dir: Option<OsString>,
    xdg_cache_home: Option<OsString>,
    home: Option<OsString>,
    missing_reason: &str,
) -> Result<PathBuf> {
    if let Some(dir) = override_dir
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return Ok(dir);
    }
    let base = xdg_cache_home
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        // `~/.cache` on Unix; on Windows `home` arrives via USERPROFILE
        // (HOME is unset there) and the per-user cache is AppData\Local.
        .or_else(|| {
            home.map(|home| {
                let home = PathBuf::from(home);
                if cfg!(windows) {
                    home.join("AppData").join("Local")
                } else {
                    home.join(".cache")
                }
            })
        })
        .context(ValidationSnafu {
            reason: missing_reason.to_string(),
        })?;
    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_precedence_and_fallbacks() {
        assert_eq!(
            base_from(
                Some("/ec".into()),
                Some("/xdg".into()),
                Some("/home".into()),
                "missing"
            )
            .unwrap(),
            PathBuf::from("/ec")
        );
        assert_eq!(
            base_from(None, Some("/xdg".into()), Some("/home".into()), "missing").unwrap(),
            PathBuf::from("/xdg")
        );
        assert_eq!(
            base_from(None, None, Some("/home".into()), "missing").unwrap(),
            PathBuf::from(if cfg!(windows) {
                "/home/AppData/Local"
            } else {
                "/home/.cache"
            })
        );
        // Empty strings count as unset (mirrors `global_argosy_dir`).
        assert_eq!(
            base_from(None, Some("".into()), Some("/home".into()), "missing").unwrap(),
            PathBuf::from(if cfg!(windows) {
                "/home/AppData/Local"
            } else {
                "/home/.cache"
            })
        );
        assert_eq!(
            base_from(Some("".into()), None, Some("/home".into()), "missing").unwrap(),
            PathBuf::from(if cfg!(windows) {
                "/home/AppData/Local"
            } else {
                "/home/.cache"
            })
        );
        // Nothing to derive from: an actionable error, never a CWD-relative cache.
        let err = base_from(None, None, None, "set SOMETHING").unwrap_err();
        assert_eq!(err.to_string(), "set SOMETHING");
    }
}
