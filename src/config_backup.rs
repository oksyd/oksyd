//! Versioned migration of non-secret, user-owned oksyd configuration.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::{
    application_preferences::{ApplicationPreference, ApplicationPreferencesRepository},
    favorites::{FavoritesRepository, validate_backup_ids},
    i18n::{LanguagePreference, PortablePreferences, Preferences, ShortcutPreferences},
};

const BACKUP_VERSION: u32 = 2;
const MAX_BACKUP_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ConfigBackup {
    version: u32,
    preferences: PortablePreferences,
    favorites: BTreeSet<String>,
    application_preferences: BTreeMap<String, ApplicationPreference>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ConfigBackupPreview {
    pub favorites: usize,
    pub application_preferences: usize,
    pub local_paths: usize,
    pub unavailable_paths: usize,
}

pub(crate) struct PendingConfigBackup {
    backup: ConfigBackup,
}

impl PendingConfigBackup {
    #[must_use]
    pub fn preview(&self) -> ConfigBackupPreview {
        let local_paths = usize::from(self.backup.preferences.shell_executable.is_some())
            + self.backup.preferences.file_search_roots.len();
        let unavailable_paths = self
            .backup
            .preferences
            .shell_executable
            .iter()
            .filter(|path| !path.is_file())
            .count()
            + self
                .backup
                .preferences
                .file_search_roots
                .iter()
                .filter(|path| !path.is_dir())
                .count();
        ConfigBackupPreview {
            favorites: self.backup.favorites.len(),
            application_preferences: self.backup.application_preferences.len(),
            local_paths,
            unavailable_paths,
        }
    }

    #[must_use]
    pub fn shortcuts(&self) -> ShortcutPreferences {
        self.backup.preferences.shortcuts()
    }

    #[must_use]
    pub fn language_preference(&self) -> LanguagePreference {
        self.backup.preferences.language
    }

    #[must_use]
    pub fn active_file_search_roots(&self) -> Vec<PathBuf> {
        if self.backup.preferences.file_search_enabled {
            self.backup.preferences.file_search_roots.clone()
        } else {
            Vec::new()
        }
    }

    /// Applies all configuration groups, rolling back already-written groups
    /// if a later commit fails.
    ///
    /// # Errors
    ///
    /// Returns an error if validation, persistence, or rollback fails.
    pub fn apply(
        &self,
        preferences: &mut Preferences,
        favorites: &FavoritesRepository,
        applications: &ApplicationPreferencesRepository,
        active_shortcuts: ShortcutPreferences,
    ) -> Result<()> {
        let old_preferences = preferences.portable();
        let old_favorites = favorites.snapshot();
        let mut imported = self.backup.preferences.clone();
        imported.hotkey = active_shortcuts.launcher;
        imported.clipboard_hotkey = active_shortcuts.clipboard;
        imported.screenshot_hotkey = active_shortcuts.screenshot;
        preferences
            .replace_portable(imported)
            .context("failed to import preferences")?;
        if let Err(error) = favorites.replace_all(self.backup.favorites.clone()) {
            preferences
                .replace_portable(old_preferences)
                .context("failed to roll back preferences after favorites import failure")?;
            return Err(error).context("failed to import favorites");
        }
        if let Err(error) = applications.replace_all(self.backup.application_preferences.clone()) {
            let favorites_rollback = favorites.replace_all(old_favorites);
            let preferences_rollback = preferences.replace_portable(old_preferences);
            if let Err(rollback) = favorites_rollback {
                return Err(anyhow!(
                    "application preference import failed: {error:#}; favorites rollback failed: {rollback:#}"
                ));
            }
            if let Err(rollback) = preferences_rollback {
                return Err(anyhow!(
                    "application preference import failed: {error:#}; preferences rollback failed: {rollback:#}"
                ));
            }
            return Err(error).context("failed to import application preferences");
        }
        Ok(())
    }
}

pub(crate) fn export(
    path: &Path,
    preferences: &Preferences,
    favorites: &FavoritesRepository,
    applications: &ApplicationPreferencesRepository,
) -> Result<()> {
    let backup = ConfigBackup {
        version: BACKUP_VERSION,
        preferences: preferences.portable(),
        favorites: favorites.snapshot(),
        application_preferences: applications.export_entries(),
    };
    let bytes = serde_json::to_vec_pretty(&backup).context("failed to encode the config backup")?;
    if bytes.len() as u64 > MAX_BACKUP_BYTES {
        bail!("the config backup exceeds the supported file size");
    }
    crate::persistence::write_private_atomically(path, &bytes)
}

pub(crate) fn open(path: &Path) -> Result<PendingConfigBackup> {
    let bytes = crate::persistence::read_bounded(path, MAX_BACKUP_BYTES)
        .with_context(|| format!("failed to read config backup {}", path.display()))?;
    let mut backup: ConfigBackup =
        serde_json::from_slice(&bytes).context("invalid oksyd config backup")?;
    match backup.version {
        1 => {
            let preferences = &mut backup.preferences;
            preferences.screenshot_hotkey = ShortcutPreferences::suggested_screenshot(
                preferences.hotkey,
                preferences.clipboard_hotkey,
            );
        }
        BACKUP_VERSION => {}
        other => bail!("unsupported config backup version {other}"),
    }

    // Exercise the production validators before presenting a confirmation.
    Preferences::validate_portable(&backup.preferences)
        .context("invalid preferences in config backup")?;
    validate_backup_ids(&backup.favorites).context("invalid favorites in config backup")?;
    crate::application_preferences::validate_backup_entries(&backup.application_preferences)
        .context("invalid application preferences in config backup")?;
    Ok(PendingConfigBackup { backup })
}

#[cfg(test)]
mod tests {
    use crate::{
        application_preferences::ApplicationPreferencesRepository,
        favorites::FavoritesRepository,
        i18n::{HotkeyPreference, Preferences},
    };

    #[test]
    fn legacy_backups_gain_a_screenshot_binding_only_when_available() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.oksyd-config");
        let preferences = Preferences::test_defaults(dir.path().join("preferences.json"));
        let mut backup = serde_json::json!({
            "version": 1,
            "preferences": preferences.portable(),
            "favorites": [],
            "application_preferences": {}
        });
        backup["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("screenshot_hotkey");
        std::fs::write(&path, serde_json::to_vec(&backup).unwrap()).unwrap();
        assert_eq!(
            super::open(&path).unwrap().shortcuts(),
            preferences.shortcuts()
        );

        backup["preferences"]["hotkey"] =
            serde_json::to_value(HotkeyPreference::SCREENSHOT).unwrap();
        std::fs::write(&path, serde_json::to_vec(&backup).unwrap()).unwrap();
        let shortcuts = super::open(&path).unwrap().shortcuts();
        assert_eq!(shortcuts.launcher, HotkeyPreference::SCREENSHOT);
        assert_eq!(shortcuts.screenshot, None);
    }

    #[test]
    fn ordinary_configuration_round_trips_without_secret_stores() {
        let directory =
            std::env::temp_dir().join(format!("oksyd-config-backup-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut preferences = Preferences::test_defaults(directory.join("preferences.json"));
        let favorites = FavoritesRepository::test_repository(directory.join("favorites.json"));
        let applications =
            ApplicationPreferencesRepository::test_repository(directory.join("applications.json"));
        favorites.toggle("desktop:firefox.desktop").unwrap();
        applications
            .set(
                "desktop:firefox.desktop",
                "Browser",
                "web",
                false,
                &["profile-manager".to_owned()],
                Some("private-window"),
            )
            .unwrap();

        let backup_path = directory.join("configuration.oksyd-config");
        super::export(&backup_path, &preferences, &favorites, &applications).unwrap();
        let bytes = std::fs::read_to_string(&backup_path).unwrap();
        assert!(!bytes.contains("ciphertext"));
        assert!(!bytes.contains("credentials"));

        favorites.toggle("desktop:firefox.desktop").unwrap();
        applications
            .set("desktop:firefox.desktop", "", "", false, &[], None)
            .unwrap();
        let pending = super::open(&backup_path).unwrap();
        assert_eq!(pending.preview().favorites, 1);
        assert_eq!(pending.preview().application_preferences, 1);
        pending
            .apply(
                &mut preferences,
                &favorites,
                &applications,
                pending.shortcuts(),
            )
            .unwrap();
        assert!(favorites.snapshot().contains("desktop:firefox.desktop"));
        assert_eq!(
            applications
                .snapshot()
                .get("desktop:firefox.desktop")
                .preferred_action(),
            Some("private-window")
        );

        std::fs::remove_dir_all(directory).unwrap();
    }
}
