//! A project root resolved against the store: its slug, its record for the
//! catalog, and whatever an earlier argosy left in the old layout.

use std::path::{Path, PathBuf};

use crate::error::Result;

use super::{Migration, Store};

/// A project opened against the store.
#[derive(Debug, Clone)]
pub struct Project {
    store: Store,
    slug: String,
    /// The project's root as it was given.
    root: PathBuf,
    migration: Migration,
}

impl Project {
    /// The project at `root`, in the user's store.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Self::open_at(&crate::pull::state_dir()?, root)
    }

    /// The project at `root`, in the store under `state_root`.
    ///
    /// Records `root` as its slot's project, which the catalog reads back,
    /// then brings over what an earlier argosy installed there: the global
    /// checkouts, then this project's `default` bundle and checkouts. What
    /// that found, and anything it had to report, is in
    /// [`Project::migration`].
    pub fn open_at(state_root: &Path, root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        crate::pull::record_project_root_at(state_root, root)?;
        let slug = crate::pull::project_slug(root);
        let store = Store::at(state_root)?;
        let mut migration = store.migrate_globals(state_root)?;
        migration.absorb(store.migrate_project(state_root, &slug)?);
        Ok(Self {
            store,
            slug,
            root: root.to_path_buf(),
            migration,
        })
    }

    /// The store the project is in.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The project's slug, as the store knows it.
    pub fn slug(&self) -> &str {
        &self.slug
    }

    /// The project's root as it was given.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// What opening brought over from before the store, and what it reported.
    pub fn migration(&self) -> &Migration {
        &self.migration
    }
}
