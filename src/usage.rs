//! Local, non-sensitive usage ranking.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow};
use data_encoding::BASE64URL_NOPAD;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const USAGE_VERSION: u32 = 2;
const MAX_QUERY_CHOICES: usize = 256;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct UsageEntry {
    count: u64,
    last_used: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct QueryChoiceEntry {
    result_id: String,
    count: u64,
    last_used: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UsageFile {
    version: u32,
    entries: HashMap<String, UsageEntry>,
    #[serde(default)]
    query_choices: HashMap<String, QueryChoiceEntry>,
}

#[derive(Clone, Debug, Default)]
pub struct UsageSnapshot(Arc<UsageFile>);

impl UsageSnapshot {
    /// Returns a bounded ranking boost which cannot allow a weak fuzzy match
    /// to overtake an exact or prefix match.
    #[must_use]
    pub fn score_boost(&self, id: &str) -> i64 {
        let Some(entry) = self.0.entries.get(id) else {
            return 0;
        };
        let frequency = entry.count.min(100).cast_signed() * 3;
        let age = unix_timestamp().saturating_sub(entry.last_used);
        let recency = match age {
            0..=3_600 => 180,
            3_601..=86_400 => 120,
            86_401..=604_800 => 60,
            _ => 0,
        };
        frequency + recency
    }

    /// Returns a bounded boost when the user repeatedly selected the same
    /// result for an equivalent query. Only a one-way query digest is stored.
    #[must_use]
    pub fn query_choice_boost(&self, query: &str, result_id: &str) -> i64 {
        self.query_choice(query)
            .filter(|(id, _)| *id == result_id)
            .map_or(0, |(_, score)| score)
    }

    pub(crate) fn query_choice(&self, query: &str) -> Option<(&str, i64)> {
        let entry = self.0.query_choices.get(&query_key(query)?)?;
        Some((
            &entry.result_id,
            300 + i64::try_from(entry.count.min(20)).unwrap_or(20) * 20,
        ))
    }
}

struct Ranking {
    snapshot: UsageSnapshot,
    enabled: bool,
    epoch: u64,
}

pub struct UsageRepository {
    path: PathBuf,
    ranking: RwLock<Ranking>,
    transaction: Mutex<()>,
}

/// Issued when an action starts, committed only after it succeeds. Clearing
/// history or disabling ranking invalidates all outstanding actions.
pub(crate) struct UsageTicket {
    repository: Arc<UsageRepository>,
    epoch: u64,
    id: String,
    key: Option<String>,
}

impl UsageTicket {
    pub(crate) fn complete(self) {
        if let Err(error) = self
            .repository
            .record_success(self.epoch, self.id, self.key)
        {
            crate::diagnostics::warn("usage ranking update", &format!("{error:#}"));
        }
    }
}

impl UsageRepository {
    /// Loads local usage data and recovers to an empty snapshot when the file
    /// is malformed.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported state, I/O failures, or when malformed
    /// data cannot be preserved before recovery.
    pub fn load_resilient() -> Result<(Self, Option<anyhow::Error>)> {
        let project = ProjectDirs::from("io", "oksyd", "oksyd")
            .ok_or_else(|| anyhow!("failed to determine the user configuration directory"))?;
        let path = project.config_dir().join("usage.json");
        crate::persistence::load_resilient(path, Self::load_from)
    }

    fn load_from(path: PathBuf) -> Result<Self> {
        let Some(file) = crate::persistence::read_state::<UsageFile>(&path, &[1, USAGE_VERSION])?
        else {
            return Ok(Self::empty(path));
        };
        Ok(Self::new(path, file))
    }

    fn empty(path: PathBuf) -> Self {
        Self::new(
            path,
            UsageFile {
                version: USAGE_VERSION,
                ..Default::default()
            },
        )
    }

    fn new(path: PathBuf, mut file: UsageFile) -> Self {
        file.version = USAGE_VERSION;
        Self {
            path,
            ranking: RwLock::new(Ranking {
                snapshot: UsageSnapshot(Arc::new(file)),
                enabled: true,
                epoch: 0,
            }),
            transaction: Mutex::new(()),
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Ranking> {
        self.ranking
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Ranking> {
        self.ranking
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn snapshot(&self) -> UsageSnapshot {
        self.read().snapshot.clone()
    }

    pub(crate) fn active_snapshot(&self) -> Option<UsageSnapshot> {
        let ranking = self.read();
        ranking.enabled.then(|| ranking.snapshot.clone())
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        let _transaction = self
            .transaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ranking = self.write();
        if enabled != ranking.enabled {
            ranking.enabled = enabled;
            ranking.epoch = ranking.epoch.wrapping_add(1);
        }
    }

    pub(crate) fn begin(self: &Arc<Self>, id: &str, query: Option<&str>) -> Option<UsageTicket> {
        let ranking = self.read();
        if !ranking.enabled || id.is_empty() || id.len() > 512 {
            return None;
        }
        Some(UsageTicket {
            repository: self.clone(),
            epoch: ranking.epoch,
            id: id.to_owned(),
            key: query.and_then(query_key),
        })
    }

    fn record_success(&self, epoch: u64, id: String, key: Option<String>) -> Result<()> {
        let _transaction = self
            .transaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut candidate = {
            let ranking = self.read();
            if !ranking.enabled || ranking.epoch != epoch {
                return Ok(());
            }
            (*ranking.snapshot.0).clone()
        };
        let now = unix_timestamp();
        let entry = candidate.entries.entry(id.clone()).or_default();
        entry.count = entry.count.saturating_add(1);
        entry.last_used = now;
        if let Some(key) = key {
            let choices = &mut candidate.query_choices;
            let count = choices
                .get(&key)
                .filter(|choice| choice.result_id == id)
                .map_or(1, |choice| choice.count.saturating_add(1));
            choices.insert(
                key,
                QueryChoiceEntry {
                    result_id: id,
                    count,
                    last_used: now,
                },
            );
            if choices.len() > MAX_QUERY_CHOICES
                && let Some(oldest) = choices
                    .iter()
                    .min_by_key(|(_, choice)| choice.last_used)
                    .map(|(key, _)| key.clone())
            {
                choices.remove(&oldest);
            }
        }
        self.persist(&candidate)?;
        self.write().snapshot = UsageSnapshot(Arc::new(candidate));
        Ok(())
    }

    /// Clears the snapshot and invalidates in-flight operations.
    ///
    /// # Errors
    ///
    /// Fails without changing the in-memory ranking if the file cannot be committed.
    pub fn clear(&self) -> Result<()> {
        let _transaction = self
            .transaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let empty = UsageFile {
            version: USAGE_VERSION,
            ..Default::default()
        };
        self.persist(&empty)?;
        let mut ranking = self.write();
        ranking.epoch = ranking.epoch.wrapping_add(1);
        ranking.snapshot = UsageSnapshot(Arc::new(empty));
        Ok(())
    }

    fn persist(&self, file: &UsageFile) -> Result<()> {
        crate::persistence::write_state(&self.path, file)
    }
}

fn query_key(query: &str) -> Option<String> {
    let query = query.trim();
    if query.is_empty()
        || query.len() > 256
        || query.starts_with(['>', '=', ';', '/'])
        || query.contains(['\n', '\r', '\0'])
    {
        return None;
    }
    let normalized = query.to_lowercase();
    let digest = Sha256::digest(normalized.as_bytes());
    Some(BASE64URL_NOPAD.encode(&digest))
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::UsageRepository;
    use std::sync::Arc;

    #[test]
    fn successful_actions_increase_ranking_and_clear_atomically() {
        let path = std::env::temp_dir().join(format!("oksyd-usage-{}.json", uuid::Uuid::new_v4()));
        let repository = Arc::new(UsageRepository::empty(path.clone()));
        repository.begin("app:editor", None).unwrap().complete();
        repository
            .begin("app:editor", Some("editor"))
            .unwrap()
            .complete();
        assert!(super::query_key("> cat private.txt").is_none());
        let boost = repository.snapshot().score_boost("app:editor");
        assert!(boost > 0);
        assert!(
            repository
                .snapshot()
                .query_choice_boost("editor", "app:editor")
                > 0
        );
        assert_eq!(
            repository
                .snapshot()
                .query_choice_boost("> cat private.txt", "shell"),
            0
        );
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("\"editor\":")
        );

        let loaded = UsageRepository::load_from(path.clone()).unwrap();
        assert_eq!(loaded.snapshot().score_boost("app:editor"), boost);
        loaded.clear().unwrap();
        assert_eq!(loaded.snapshot().score_boost("app:editor"), 0);
        assert_eq!(
            loaded.snapshot().query_choice_boost("editor", "app:editor"),
            0
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn clear_and_disable_invalidate_inflight_successes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.json");
        let repository = Arc::new(UsageRepository::empty(path.clone()));
        let first = repository.begin("app:editor", Some("edit")).unwrap();
        repository.set_enabled(false);
        assert!(repository.begin("totp:example", None).is_none());
        assert!(repository.active_snapshot().is_none());
        repository.set_enabled(true);
        first.complete();
        assert!(!path.exists());
        let second = repository.begin("app:editor", Some("edit")).unwrap();
        repository.clear().unwrap();
        let cleared = std::fs::read(&path).unwrap();
        second.complete();
        assert_eq!(std::fs::read(&path).unwrap(), cleared);
        assert_eq!(repository.snapshot().score_boost("app:editor"), 0);
        assert_eq!(repository.snapshot().query_choice("edit"), None);
    }

    #[test]
    fn malformed_usage_data_can_be_recovered_without_losing_the_source() {
        let path =
            std::env::temp_dir().join(format!("oksyd-usage-invalid-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"not-json").unwrap();

        let result = UsageRepository::load_from(path.clone());
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"not-json");
        std::fs::remove_file(path).unwrap();
    }
}
