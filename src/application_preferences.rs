//! User-owned application aliases, keywords and launcher visibility.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Mutex, RwLock},
};

use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::providers::apps::Application;

const VERSION: u32 = 1;
const MAX_ENTRIES: usize = 1_000;
const MAX_ALIAS_CHARS: usize = 80;
const MAX_KEYWORDS: usize = 16;
const MAX_KEYWORD_CHARS: usize = 48;
const MAX_ACTIONS: usize = 64;
const MAX_ACTION_ID_BYTES: usize = 256;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationPreference {
    #[serde(default)]
    alias: String,
    #[serde(default)]
    keywords: Vec<String>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    hidden_actions: Vec<String>,
    #[serde(default)]
    preferred_action: Option<String>,
}

impl ApplicationPreference {
    #[must_use]
    pub fn alias(&self) -> Option<&str> {
        (!self.alias.is_empty()).then_some(self.alias.as_str())
    }

    #[must_use]
    pub fn keywords(&self) -> &[String] {
        &self.keywords
    }

    #[must_use]
    pub const fn hidden(&self) -> bool {
        self.hidden
    }

    #[must_use]
    pub fn hidden_actions(&self) -> &[String] {
        &self.hidden_actions
    }

    #[must_use]
    pub fn preferred_action(&self) -> Option<&str> {
        self.preferred_action.as_deref()
    }

    fn is_default(&self) -> bool {
        self.alias.is_empty()
            && self.keywords.is_empty()
            && !self.hidden
            && self.hidden_actions.is_empty()
            && self.preferred_action.is_none()
    }
}

#[derive(Clone, Debug, Default)]
pub struct ApplicationPreferencesSnapshot {
    entries: BTreeMap<String, ApplicationPreference>,
}

impl ApplicationPreferencesSnapshot {
    pub fn apply(&self, application: &mut Application) {
        let preference = self
            .entries
            .get(&application.id)
            .cloned()
            .unwrap_or_default();
        application.apply_customization(
            preference.alias().map(ToOwned::to_owned),
            preference.keywords,
            preference.hidden,
            &preference.hidden_actions,
            preference.preferred_action.as_deref(),
        );
    }

    #[must_use]
    pub fn get(&self, id: &str) -> ApplicationPreference {
        self.entries.get(id).cloned().unwrap_or_default()
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PreferencesFile {
    version: u32,
    entries: BTreeMap<String, ApplicationPreference>,
}

pub struct ApplicationPreferencesRepository {
    path: PathBuf,
    entries: RwLock<BTreeMap<String, ApplicationPreference>>,
    transaction: Mutex<()>,
}

impl ApplicationPreferencesRepository {
    /// Loads application preferences and preserves malformed data beside the
    /// original file before returning safe defaults.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported state, I/O failures, or when malformed
    /// data cannot be preserved before recovery.
    pub fn load_resilient() -> Result<(Self, Option<anyhow::Error>)> {
        let project = ProjectDirs::from("io", "oksyd", "oksyd")
            .context("failed to determine the application preferences directory")?;
        let path = project.config_dir().join("applications.json");
        crate::persistence::load_resilient(path, Self::load_from)
    }

    fn load_from(path: PathBuf) -> Result<Self> {
        let Some(file) = crate::persistence::read_state::<PreferencesFile>(&path, &[VERSION])?
        else {
            return Ok(Self::empty(path));
        };
        validate_entries(&file.entries)?;
        Ok(Self {
            path,
            entries: RwLock::new(file.entries),
            transaction: Mutex::new(()),
        })
    }

    fn empty(path: PathBuf) -> Self {
        Self {
            path,
            entries: RwLock::new(BTreeMap::new()),
            transaction: Mutex::new(()),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_repository(path: PathBuf) -> Self {
        Self::empty(path)
    }

    #[must_use]
    pub fn snapshot(&self) -> ApplicationPreferencesSnapshot {
        ApplicationPreferencesSnapshot {
            entries: self
                .entries
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }

    pub(crate) fn export_entries(&self) -> BTreeMap<String, ApplicationPreference> {
        self.snapshot().entries
    }

    pub(crate) fn replace_all(
        &self,
        entries: BTreeMap<String, ApplicationPreference>,
    ) -> Result<ApplicationPreferencesSnapshot> {
        validate_entries(&entries)?;
        let _transaction = self
            .transaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.persist(&entries)?;
        *self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = entries.clone();
        Ok(ApplicationPreferencesSnapshot { entries })
    }

    /// Replaces one application's customization and atomically persists it.
    ///
    /// Comma-separated keywords are normalized into a bounded unique list.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid input, a full preference catalog or an
    /// unwritable configuration file.
    pub fn set(
        &self,
        id: &str,
        alias: &str,
        keywords: &str,
        hidden: bool,
        hidden_actions: &[String],
        preferred_action: Option<&str>,
    ) -> Result<()> {
        validate_id(id)?;
        let preference = ApplicationPreference {
            alias: normalize_alias(alias)?,
            keywords: normalize_keywords(keywords)?,
            hidden,
            hidden_actions: normalize_action_ids(hidden_actions)?,
            preferred_action: preferred_action
                .filter(|action| !action.is_empty())
                .map(validate_action_id)
                .transpose()?
                .map(ToOwned::to_owned),
        };
        if preference
            .preferred_action
            .as_ref()
            .is_some_and(|preferred| preference.hidden_actions.contains(preferred))
        {
            bail!("the preferred application action cannot be hidden");
        }
        let _transaction = self
            .transaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut candidate = self.snapshot().entries;
        if preference.is_default() {
            candidate.remove(id);
        } else {
            if candidate.len() >= MAX_ENTRIES && !candidate.contains_key(id) {
                bail!("the application preference limit has been reached");
            }
            candidate.insert(id.to_owned(), preference);
        }
        self.persist(&candidate)?;
        *self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = candidate;
        Ok(())
    }

    fn persist(&self, entries: &BTreeMap<String, ApplicationPreference>) -> Result<()> {
        crate::persistence::write_state(
            &self.path,
            &PreferencesFile {
                version: VERSION,
                entries: entries.clone(),
            },
        )
    }
}

fn validate_entries(entries: &BTreeMap<String, ApplicationPreference>) -> Result<()> {
    if entries.len() > MAX_ENTRIES {
        bail!("too many application preferences");
    }
    for (id, preference) in entries {
        validate_id(id)?;
        normalize_alias(&preference.alias)?;
        if preference.keywords.len() > MAX_KEYWORDS
            || preference
                .keywords
                .iter()
                .any(|keyword| invalid_text(keyword, MAX_KEYWORD_CHARS))
        {
            bail!("application preferences contain invalid keywords");
        }
        normalize_action_ids(&preference.hidden_actions)?;
        if let Some(preferred) = preference.preferred_action.as_deref() {
            validate_action_id(preferred)?;
            if preference
                .hidden_actions
                .iter()
                .any(|hidden| hidden == preferred)
            {
                bail!("application preferences hide their preferred action");
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_backup_entries(
    entries: &BTreeMap<String, ApplicationPreference>,
) -> Result<()> {
    validate_entries(entries)
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 512 || id.contains(['\n', '\r', '\0']) {
        bail!("the application identifier is invalid");
    }
    Ok(())
}

fn normalize_alias(alias: &str) -> Result<String> {
    let alias = alias.trim();
    if invalid_text(alias, MAX_ALIAS_CHARS) {
        bail!("the application alias is invalid");
    }
    Ok(alias.to_owned())
}

fn normalize_keywords(value: &str) -> Result<Vec<String>> {
    let mut keywords = Vec::new();
    for keyword in value.split([',', ';', '\n']).map(str::trim) {
        if keyword.is_empty() {
            continue;
        }
        if invalid_text(keyword, MAX_KEYWORD_CHARS) {
            bail!("an application keyword is invalid");
        }
        if !keywords
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(keyword))
        {
            keywords.push(keyword.to_owned());
        }
        if keywords.len() > MAX_KEYWORDS {
            bail!("too many application keywords");
        }
    }
    Ok(keywords)
}

fn normalize_action_ids(values: &[String]) -> Result<Vec<String>> {
    if values.len() > MAX_ACTIONS {
        bail!("too many application action preferences");
    }
    let mut actions = Vec::with_capacity(values.len());
    for value in values {
        let value = validate_action_id(value)?;
        if !actions.iter().any(|existing| existing == value) {
            actions.push(value.to_owned());
        }
    }
    Ok(actions)
}

fn validate_action_id(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty() || value.len() > MAX_ACTION_ID_BYTES || value.contains(['\n', '\r', '\0']) {
        bail!("the application action identifier is invalid");
    }
    Ok(value)
}

fn invalid_text(value: &str, max_chars: usize) -> bool {
    value.chars().count() > max_chars || value.contains(['\r', '\0'])
}

#[cfg(test)]
mod tests {
    use super::ApplicationPreferencesRepository;

    #[test]
    fn preferences_are_normalized_and_persisted() {
        let path = std::env::temp_dir().join(format!(
            "oksyd-app-preferences-{}.json",
            uuid::Uuid::new_v4()
        ));
        let repository = ApplicationPreferencesRepository::empty(path.clone());
        repository
            .set(
                "desktop:editor.desktop",
                "Work editor",
                "rust, code;Rust",
                true,
                &["private".to_owned()],
                Some("new-window"),
            )
            .unwrap();

        let preference = repository.snapshot().get("desktop:editor.desktop");
        assert_eq!(preference.alias(), Some("Work editor"));
        assert_eq!(preference.keywords(), ["rust", "code"]);
        assert!(preference.hidden());
        assert_eq!(preference.hidden_actions(), ["private"]);
        assert_eq!(preference.preferred_action(), Some("new-window"));

        let loaded = ApplicationPreferencesRepository::load_from(path.clone()).unwrap();
        assert_eq!(
            loaded.snapshot().get("desktop:editor.desktop").alias(),
            Some("Work editor")
        );
        std::fs::remove_file(path).unwrap();
    }
}
