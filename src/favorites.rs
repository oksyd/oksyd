//! Persistent launcher favorites.
//!
//! Favorites contain only stable result identifiers. Providers remain the
//! authority for whether an identifier still resolves to an actionable item.

use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{Mutex, RwLock},
};

use anyhow::{Context, Result, anyhow};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

const FAVORITES_VERSION: u32 = 1;
const MAX_FAVORITES: usize = 100;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FavoritesFile {
    version: u32,
    ids: BTreeSet<String>,
}

pub struct FavoritesRepository {
    path: PathBuf,
    ids: RwLock<BTreeSet<String>>,
    transaction: Mutex<()>,
}

impl FavoritesRepository {
    /// Loads favorites and quarantines malformed data.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported state, I/O failures, or when malformed
    /// data cannot be preserved before recovery.
    pub fn load_resilient() -> Result<(Self, Option<anyhow::Error>)> {
        let project = ProjectDirs::from("io", "oksyd", "oksyd")
            .context("failed to determine the favorites configuration directory")?;
        let path = project.config_dir().join("favorites.json");
        crate::persistence::load_resilient(path, Self::load_from)
    }

    fn load_from(path: PathBuf) -> Result<Self> {
        let Some(file) =
            crate::persistence::read_state::<FavoritesFile>(&path, &[FAVORITES_VERSION])?
        else {
            return Ok(Self::empty(path));
        };
        validate_ids(&file.ids)?;
        Ok(Self {
            path,
            ids: RwLock::new(file.ids),
            transaction: Mutex::new(()),
        })
    }

    fn empty(path: PathBuf) -> Self {
        Self {
            path,
            ids: RwLock::new(BTreeSet::new()),
            transaction: Mutex::new(()),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_repository(path: PathBuf) -> Self {
        Self::empty(path)
    }

    #[must_use]
    pub fn snapshot(&self) -> BTreeSet<String> {
        self.ids
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn replace_all(&self, ids: BTreeSet<String>) -> Result<()> {
        validate_ids(&ids)?;
        let _transaction = self
            .transaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.persist(&ids)?;
        *self
            .ids
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ids;
        Ok(())
    }

    /// Toggles a favorite and atomically commits it.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid identifier, a full favorites list, or
    /// a persistence failure.
    pub fn toggle(&self, id: &str) -> Result<bool> {
        if id.is_empty() || id.len() > 512 || id.contains(['\n', '\r', '\0']) {
            return Err(anyhow!("the favorite result identifier is invalid"));
        }
        let _transaction = self
            .transaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut candidate = self.snapshot();
        let now_favorite = if candidate.remove(id) {
            false
        } else {
            if candidate.len() >= MAX_FAVORITES {
                return Err(anyhow!("the favorites limit has been reached"));
            }
            candidate.insert(id.to_owned());
            true
        };
        self.persist(&candidate)?;
        *self
            .ids
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = candidate;
        Ok(now_favorite)
    }

    fn persist(&self, ids: &BTreeSet<String>) -> Result<()> {
        crate::persistence::write_state(
            &self.path,
            &FavoritesFile {
                version: FAVORITES_VERSION,
                ids: ids.clone(),
            },
        )
    }
}

fn validate_ids(ids: &BTreeSet<String>) -> Result<()> {
    if ids.len() > MAX_FAVORITES
        || ids
            .iter()
            .any(|id| id.is_empty() || id.len() > 512 || id.contains(['\n', '\r', '\0']))
    {
        return Err(anyhow!("favorites contain invalid result identifiers"));
    }
    Ok(())
}

pub(crate) fn validate_backup_ids(ids: &BTreeSet<String>) -> Result<()> {
    validate_ids(ids)
}

#[cfg(test)]
mod tests {
    use super::FavoritesRepository;

    #[test]
    fn toggles_and_persists_stable_result_ids() {
        let path =
            std::env::temp_dir().join(format!("oksyd-favorites-{}.json", uuid::Uuid::new_v4()));
        let repository = FavoritesRepository::empty(path.clone());

        assert!(repository.toggle("desktop:firefox").unwrap());
        assert!(repository.snapshot().contains("desktop:firefox"));
        assert!(!repository.toggle("desktop:firefox").unwrap());
        assert!(!repository.snapshot().contains("desktop:firefox"));

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_unbounded_or_multiline_ids() {
        let path =
            std::env::temp_dir().join(format!("oksyd-favorites-{}.json", uuid::Uuid::new_v4()));
        let repository = FavoritesRepository::empty(path);
        assert!(repository.toggle("bad\nid").is_err());
        assert!(repository.toggle(&"x".repeat(513)).is_err());
    }
}
