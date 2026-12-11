//! Writing a stored bundle back out as ordinary files: the backup path, and
//! what a person, git or a skill script reads.

use std::path::{Path, PathBuf};

use semver::Version;
use snafu::ensure;

use crate::bundle::Argosy;
use crate::error::{Result, UnknownArgosySnafu, ValidationSnafu};

use super::{Bundle, Digest, Origin, Pack, Store};

/// What [`Store::export`] wrote.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Exported {
    /// The bundle's manifest name; what was asked for when its manifest does
    /// not open.
    pub name: String,
    /// The bundle's `argosy_version`; `None` when its manifest does not open.
    pub argosy_version: Option<Version>,
    /// Which scope lists the bundle.
    pub origin: Origin,
    /// The pack written out: the current one, or the version asked for.
    pub version: Digest,
    /// Files written.
    pub files: usize,
    /// Where they went.
    pub path: PathBuf,
}

impl Store {
    /// Writes a bundle `slug` can see out as files in `dest`, which must not
    /// exist: a person gets real files back, byte for byte.
    ///
    /// `name` is the local bundle's manifest name, or the checkout name of a
    /// project or global import. `version` picks a kept version of the local
    /// bundle, as [`Store::history`] lists them ([`super::StoreError::VersionGone`]
    /// for one retention has dropped); it names nothing for an import.
    pub fn export(
        &self,
        slug: &str,
        name: &str,
        version: Option<Digest>,
        dest: &Path,
    ) -> Result<Exported> {
        ensure!(
            !dest.exists(),
            ValidationSnafu {
                reason: format!(
                    "`{}` already exists; export never overwrites — choose a new directory",
                    dest.display()
                )
            }
        );
        let snapshot = self.snapshot(slug)?;
        let local = snapshot
            .bundles
            .iter()
            .find(|bundle| bundle.origin == Origin::Local);
        let is_local = local.is_some_and(|bundle| named(&bundle.pack, name));
        let (pack, origin) = match (is_local, version) {
            (true, Some(version)) => (self.kept_pack(slug, version)?, Origin::Local),
            (true, None) => reopen(self, slug, local.expect("is_local"))?,
            (false, Some(_)) => {
                return ValidationSnafu {
                    reason: format!(
                        "`--version` picks a kept version of the local bundle; `{name}` is an \
                         import, which has one version"
                    ),
                }
                .fail();
            }
            (false, None) => match snapshot
                .bundles
                .iter()
                .find(|bundle| bundle.name.as_deref() == Some(name))
            {
                Some(bundle) => reopen(self, slug, bundle)?,
                None => return UnknownArgosySnafu { name }.fail(),
            },
        };
        let manifest = Argosy::read_manifest(&pack, pack.path()).ok();
        let files = pack.entries().len();
        pack.export(dest)?;
        Ok(Exported {
            name: manifest
                .as_ref()
                .map_or_else(|| name.to_string(), |m| m.name().to_string()),
            argosy_version: manifest.map(|m| m.argosy_version().clone()),
            origin,
            version: pack.id(),
            files,
            path: dest.to_path_buf(),
        })
    }
}

/// Whether `pack` holds a bundle whose manifest names it `name`.
fn named(pack: &Pack, name: &str) -> bool {
    Argosy::read_manifest(pack, pack.path()).is_ok_and(|manifest| manifest.name() == name)
}

/// A second handle on `bundle`'s pack, as an export reads it.
fn reopen(store: &Store, slug: &str, bundle: &Bundle) -> Result<(Pack, Origin)> {
    let area = store.area(slug, bundle.origin)?;
    Ok((
        Pack::open(&area.join("packs"), bundle.pack.id())?,
        bundle.origin,
    ))
}
