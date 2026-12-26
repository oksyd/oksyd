//! A single writer owns the archive and its key. Wakeups coalesce; only the
//! latest snapshot is cloned and no filesystem or keyring I/O holds the lock.
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, JoinHandle, Thread},
};

use anyhow::{Context, Result};
use directories::ProjectDirs;

use super::{
    Capture, ClipboardContent, ClipboardHistory, ClipboardItem, ClipboardPolicy, Entries,
    InitialSelection,
    archive::{Archive, Snapshot},
    unix_timestamp,
};
use crate::i18n::ClipboardClear;

#[derive(Default, PartialEq, Eq)]
enum Pending {
    #[default]
    Idle,
    Save,
    Erase,
}

enum SessionEdit {
    Removed { include_pins: bool },
    Pinned(bool),
}

#[derive(Default)]
pub(super) struct Storage {
    writer: Option<Thread>,
    // Session ID -> label version in the last committed snapshot.
    saved_versions: HashMap<u64, u64>,
    restore: Option<ClipboardClear>,
    pending_clear: Option<ClipboardClear>,
    last_fingerprint: Option<[u8; 32]>,
    pending: Pending,
    edits: HashMap<[u8; 32], SessionEdit>,
    failed: bool,
    stopping: bool,
}

impl Storage {
    fn wake(&self) {
        if let Some(worker) = &self.writer {
            worker.unpark();
        }
    }

    pub(super) fn awaiting_restore(&self) -> bool {
        self.restore.is_some()
    }

    pub(super) fn restoring(&self) -> bool {
        self.awaiting_restore() && !self.failed
    }
}

impl ClipboardHistory {
    pub(crate) fn saved_ids(&self) -> HashSet<u64> {
        let entries = self.read();
        entries
            .items
            .iter()
            .filter_map(|item| {
                let version = entries.storage.saved_versions.get(&item.id)?;
                // A renamed item is pending until its version reaches disk.
                // When consent is withdrawn, even an older copy needs removal.
                (*version == item.label_version || !item.can_save(entries.policy))
                    .then_some(item.id)
            })
            .collect()
    }

    // Edits may have arrived while the writer was busy. Commit the IDs from
    // the snapshot that actually reached disk, never those currently visible.
    fn finish_save(
        &self,
        snapshot: &Snapshot,
        recovering: bool,
        acknowledge: impl Fn(Option<[u8; 16]>) -> Result<()>,
        notify: impl Fn(StorageEvent),
    ) -> Result<()> {
        let saved = snapshot
            .items
            .iter()
            .map(|item| (item.id, item.label_version))
            .collect::<HashMap<_, _>>();
        let mut entries = self.write();
        let changed = entries.storage.saved_versions != saved;
        entries.storage.saved_versions = saved;
        drop(entries);
        let cleaned = if let Some(id) = snapshot.applied_clear {
            acknowledge(Some(id))?;
            self.write().finish_clear(id)
        } else {
            false
        };
        if recovering {
            notify(StorageEvent::Recovered);
        }
        if cleaned {
            notify(StorageEvent::Cleaned);
        } else if changed && !recovering {
            notify(StorageEvent::Saved);
        }
        Ok(())
    }

    pub(crate) fn resume_erase(&self) {
        let mut entries = self.write();
        entries.storage.pending = Pending::Erase;
        entries.storage.wake();
    }

    // Called at startup, before the storage worker has opened the archive.
    pub(crate) fn resume_recent_clear(&self, pending: Option<ClipboardClear>) {
        let mut entries = self.write();
        if pending.is_some()
            && entries.policy.persistent
            && entries.storage.pending != Pending::Erase
        {
            entries.storage.pending_clear = pending;
            entries.changed();
        }
    }

    pub(crate) fn configure(&self, enabled: bool, policy: ClipboardPolicy) {
        self.apply_policy(enabled, policy, None);
    }

    pub(crate) fn configure_with_consent(
        &self,
        enabled: bool,
        policy: ClipboardPolicy,
        include_existing: bool,
    ) {
        self.apply_policy(enabled, policy, Some(include_existing));
    }

    fn apply_policy(&self, enabled: bool, mut policy: ClipboardPolicy, consent: Option<bool>) {
        policy.persistent &= enabled;
        let mut entries = self.write();
        if entries.enabled == enabled && entries.policy == policy {
            return;
        }
        entries.revision = entries.revision.wrapping_add(1);
        let previous = entries.policy;
        if consent.is_some()
            && enabled
            && entries.capture != Capture::Paused
            && (!entries.enabled || (!previous.record_images && policy.record_images))
        {
            entries.capture = Capture::Baseline;
        }
        entries.enabled = enabled;
        entries.policy = policy;
        if !enabled {
            entries.items.clear();
            entries.last_fingerprint = None;
            entries.initial_selection = None;
            entries.excluded_images.clear();
        }
        if policy.persistent
            && let Some(include) = consent
        {
            for item in &mut entries.items {
                if !previous.persistent
                    // Expanding to all can also authorize old pins which were
                    // explicitly left in memory when pin storage was enabled.
                    || (previous.pinned_only && !policy.pinned_only && (include || !item.pinned))
                    || (previous.images_in_memory && !policy.images_in_memory && item.is_image())
                {
                    item.archive_allowed = include;
                }
            }
        }
        if previous.persistent != policy.persistent {
            entries.initial_selection = None;
            let storage = &mut entries.storage;
            if previous.persistent {
                storage.pending = Pending::Erase;
                storage.restore = None;
                storage.last_fingerprint = None;
                storage.pending_clear = None;
                storage.edits.clear();
            } else {
                storage.restore = Some(ClipboardClear::default());
            }
            storage.failed = false;
            storage.wake();
        }
        if entries.prune(unix_timestamp())
            || (previous.persistent
                && policy.persistent
                && (previous.pinned_only != policy.pinned_only
                    || previous.images_in_memory != policy.images_in_memory))
        {
            entries.changed();
        }
    }

    pub(crate) fn retry_storage(&self) -> bool {
        let mut entries = self.write();
        if !entries.storage.failed {
            return false;
        }
        entries.storage.failed = false;
        entries.revision = entries.revision.wrapping_add(1);
        entries.storage.wake();
        true
    }

    pub(super) fn expire(&self, now: u64) -> bool {
        let mut entries = self.write();
        if entries.prune(now) {
            entries.changed();
            return true;
        }
        false
    }
}

impl ClipboardItem {
    fn is_image(&self) -> bool {
        matches!(self.content, ClipboardContent::Image(_))
    }

    pub(super) fn can_save(&self, policy: ClipboardPolicy) -> bool {
        policy.persistent
            && self.archive_allowed
            && (!policy.pinned_only || self.pinned)
            && !(policy.images_in_memory && self.is_image())
    }
}

impl Entries {
    // Keep deletion suppression for saved items, but never put a digest of a
    // memory-only copy or of the selection seen on resume into the archive.
    fn update_saved_fingerprint(&mut self) {
        let last = self.last_fingerprint;
        if let Some(item) = self
            .items
            .iter()
            .find(|item| Some(item.fingerprint) == last)
        {
            self.storage.last_fingerprint = last.filter(|_| item.can_save(self.policy));
        } else if self.storage.last_fingerprint != last {
            self.storage.last_fingerprint = None;
        }
    }

    pub(super) fn changed(&mut self) {
        if self.policy.persistent && self.storage.pending != Pending::Erase {
            self.update_saved_fingerprint();
            self.storage.pending = Pending::Save;
            self.storage.wake();
        }
    }

    pub(super) fn clear_storage(&mut self) {
        if self.policy.persistent {
            // Even when the key is missing, an explicit clear must work.
            self.storage.pending = Pending::Erase;
            self.storage.pending_clear = None;
            self.storage.edits.clear();
            self.storage.failed = false;
            self.storage.wake();
        }
    }

    fn finish_clear(&mut self, id: [u8; 16]) -> bool {
        self.storage
            .pending_clear
            .take_if(|clear| clear.id == id)
            .is_some()
    }

    pub(super) fn edited(&mut self, fingerprint: [u8; 32], pin: Option<bool>) {
        if self.storage.awaiting_restore() {
            // An ordinary removal never authorizes deleting an unseen pin.
            // Recognized authenticator images must stay excluded even if
            // their digest leaves the bounded polling cache before unlock.
            let edit = match pin {
                Some(pinned) => SessionEdit::Pinned(pinned),
                None => SessionEdit::Removed {
                    include_pins: self.excluded_images.contains(&fingerprint),
                },
            };
            self.storage.edits.insert(fingerprint, edit);
        }
        self.changed();
    }

    pub(super) fn clear_recent_storage(
        &mut self,
        since: u64,
        include_pinned: bool,
        pending: Option<ClipboardClear>,
    ) {
        if let Some(restore) = &mut self.storage.restore {
            restore.add(since, include_pinned);
        }
        if pending.is_some() && self.storage.pending != Pending::Erase {
            self.storage.pending_clear = pending;
        }
        self.changed();
    }

    fn restore(&mut self, snapshot: Snapshot) {
        let observed_empty = matches!(self.initial_selection.take(), Some(InitialSelection::Empty));
        // On a retry the session may already contain new copies. Preserve
        // their IDs, order and timestamp; never demote a previously pinned copy.
        let restore = self.storage.restore.take().unwrap_or_default();
        let replay = self
            .storage
            .pending_clear
            .filter(|clear| snapshot.applied_clear != Some(clear.id));
        let edits = std::mem::take(&mut self.storage.edits);
        let mut rewrite = snapshot.filtered_text || !self.items.is_empty() || !edits.is_empty();
        // A session copy may already have been removed while waiting for
        // unlock. Keep its suppression across restart if it could be saved.
        if self.storage.last_fingerprint.is_none() {
            self.storage.last_fingerprint = snapshot.last_fingerprint;
        }
        if observed_empty {
            rewrite |= snapshot.last_fingerprint.is_some();
        } else if self.last_fingerprint.is_none() {
            self.last_fingerprint = snapshot.last_fingerprint;
        }
        self.storage.saved_versions.clear();
        for mut item in snapshot.items {
            match edits.get(&item.fingerprint) {
                Some(SessionEdit::Removed { include_pins }) if *include_pins || !item.pinned => {
                    continue;
                }
                Some(SessionEdit::Pinned(pinned)) => item.pinned = *pinned,
                Some(SessionEdit::Removed { .. }) | None => {}
            }
            if restore.removes(item.captured_at, item.pinned)
                || replay.is_some_and(|clear| clear.removes(item.captured_at, item.pinned))
                || self.excluded_images.contains(&item.fingerprint)
            {
                rewrite = true;
                continue;
            }
            rewrite |= !item.can_save(self.policy);
            if let Some(copy) = self
                .items
                .iter_mut()
                .find(|copy| copy.fingerprint == item.fingerprint)
            {
                copy.pinned |= item.pinned;
                // A deliberate rename or blank wins. Adopting a different
                // name invalidates editors opened before the keyring unlocked.
                if copy.label_version == 0 && copy.label != item.label {
                    copy.label = item.label;
                    copy.label_version = 1;
                    item.label_version = copy.label_version;
                }
                self.storage
                    .saved_versions
                    .insert(copy.id, item.label_version);
                continue;
            }
            item.id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            self.storage
                .saved_versions
                .insert(item.id, item.label_version);
            self.items.push_back(item);
        }
        rewrite |= self.prune(unix_timestamp());
        if rewrite {
            self.changed();
        }
    }

    fn next_job(&mut self) -> Job {
        if !self.storage.failed {
            if self.storage.pending == Pending::Erase {
                return Job::Erase;
            }
            if self.storage.restoring() {
                return Job::Open;
            }
            if std::mem::take(&mut self.storage.pending) == Pending::Save {
                return Job::Save(Snapshot {
                    items: self
                        .items
                        .iter()
                        .filter(|item| item.can_save(self.policy))
                        .cloned()
                        .collect(),
                    last_fingerprint: self.storage.last_fingerprint,
                    applied_clear: self.storage.pending_clear.map(|clear| clear.id),
                    filtered_text: false,
                });
            }
        }
        if self.storage.stopping {
            Job::Stop
        } else {
            Job::Wait
        }
    }
}

enum Job {
    Open,
    Save(Snapshot),
    Erase,
    Wait,
    Stop,
}

pub(crate) struct Writer {
    history: Arc<ClipboardHistory>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StorageEvent {
    WaitingForKeyring,
    Restored,
    Saved,
    Erased,
    Cleaned,
    Recovered,
    Failed,
}

impl Writer {
    pub(crate) fn start(
        history: Arc<ClipboardHistory>,
        acknowledge: impl Fn(Option<[u8; 16]>) -> Result<()> + Send + 'static,
        notify: impl Fn(StorageEvent) + Send + 'static,
    ) -> Result<Self> {
        let path = ProjectDirs::from("io", "oksyd", "oksyd")
            .map(|dirs| dirs.data_local_dir().join("clipboard.vault"));
        let source = Arc::clone(&history);
        let open = move |path, delayed: &dyn Fn()| {
            Archive::open(
                path,
                || {
                    let entries = source.read();
                    entries.storage.stopping || entries.storage.pending == Pending::Erase
                },
                delayed,
            )
        };
        Self::spawn(history, path, open, acknowledge, notify)
    }

    fn spawn(
        history: Arc<ClipboardHistory>,
        path: Option<PathBuf>,
        open: impl Fn(PathBuf, &dyn Fn()) -> Result<(Archive, Snapshot)> + Send + 'static,
        acknowledge: impl Fn(Option<[u8; 16]>) -> Result<()> + Send + 'static,
        notify: impl Fn(StorageEvent) + Send + 'static,
    ) -> Result<Self> {
        let source = Arc::clone(&history);
        let worker = thread::Builder::new()
            .name("oksyd-clipboard-storage".into())
            .spawn(move || run(&source, path.as_deref(), open, acknowledge, notify))
            .context("failed to start clipboard storage")?;
        Ok(Self {
            history,
            worker: Some(worker),
        })
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.history.write().storage.stopping = true;
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn run(
    history: &ClipboardHistory,
    path: Option<&Path>,
    open: impl Fn(PathBuf, &dyn Fn()) -> Result<(Archive, Snapshot)>,
    acknowledge: impl Fn(Option<[u8; 16]>) -> Result<()>,
    notify: impl Fn(StorageEvent),
) {
    let path = || path.context("no local data directory for clipboard storage");
    let open = |file| {
        open(file, &|| {
            crate::diagnostics::warn("clipboard storage", "still waiting for the system keyring");
            notify(StorageEvent::WaitingForKeyring);
        })
    };
    history.write().storage.writer = Some(thread::current());
    let mut archive: Option<Archive> = None;
    let mut recovering = false;
    loop {
        let job = history.write().next_job();
        let result = match job {
            Job::Stop => break,
            Job::Wait => {
                thread::park();
                continue;
            }
            Job::Erase => {
                if !history.read().policy.persistent {
                    archive = None;
                }
                path()
                    .and_then(Archive::erase)
                    .and_then(|()| {
                        history.write().storage.saved_versions.clear();
                        acknowledge(None)
                    })
                    .map(|()| {
                        let mut entries = history.write();
                        entries.storage.pending = if entries.policy.persistent {
                            Pending::Save
                        } else {
                            Pending::Idle
                        };
                        drop(entries);
                        notify(StorageEvent::Erased);
                    })
            }
            Job::Open => path()
                .and_then(|file| open(file.to_owned()))
                .map(|(store, snapshot)| {
                    let mut entries = history.write();
                    if entries.storage.restoring() && entries.storage.pending != Pending::Erase {
                        entries.restore(snapshot);
                        archive = Some(store);
                        drop(entries);
                        notify(StorageEvent::Restored);
                    }
                }),
            Job::Save(ref snapshot) => archive
                .as_ref()
                .context("clipboard store is not available")
                .and_then(|store| store.save(snapshot))
                .and_then(|()| history.finish_save(snapshot, recovering, &acknowledge, &notify)),
        };
        if let Err(error) = result {
            let mut entries = history.write();
            if entries.storage.pending == Pending::Erase && !matches!(job, Job::Erase) {
                continue;
            }
            if entries.storage.stopping && matches!(job, Job::Open) {
                break;
            }
            entries.initial_selection = None;
            entries.storage.failed = true;
            if matches!(job, Job::Save(_)) {
                entries.storage.pending = Pending::Save;
            }
            drop(entries);
            crate::diagnostics::error("clipboard storage", &format!("{error:#}"));
            recovering = true;
            notify(StorageEvent::Failed);
        } else {
            recovering = false;
        }
    }
    history.write().storage.writer = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::clipboard::{ClipboardContent, ClipboardPoll, archive::open_for_test};
    use std::{sync::mpsc, time::Duration};

    fn saved_policy() -> ClipboardPolicy {
        let mut policy = ClipboardPolicy::default();
        policy.persistent = true;
        policy
    }

    fn record(history: &ClipboardHistory, text: &str) -> ClipboardPoll {
        history.record(
            history.observation_revision().unwrap(),
            ClipboardContent::from_text(text).unwrap(),
        )
    }

    fn session(path: &Path) -> (Arc<ClipboardHistory>, Writer) {
        let history = Arc::new(ClipboardHistory::default());
        history.configure(true, saved_policy());
        let (tx, rx) = mpsc::channel();
        let writer = Writer::spawn(
            Arc::clone(&history),
            Some(path.to_owned()),
            |path, _| open_for_test(path),
            |_| Ok(()),
            move |event| {
                let _ = tx.send(event == StorageEvent::Failed);
            },
        )
        .unwrap();
        assert!(!rx.recv_timeout(Duration::from_secs(5)).unwrap());
        (history, writer)
    }

    fn saved_snapshot(history: &ClipboardHistory) -> Snapshot {
        let Job::Save(snapshot) = history.write().next_job() else {
            panic!("expected an encrypted snapshot");
        };
        snapshot
    }

    #[test]
    fn a_late_write_reports_only_the_committed_ids_and_only_on_change() {
        let history = ClipboardHistory::default();
        history.configure(true, saved_policy());
        history.write().restore(Snapshot::default());
        record(&history, "Earlier");
        let earlier = history.summaries()[0].id;
        let first = saved_snapshot(&history);
        assert!(history.saved_ids().is_empty());
        let mut pins = saved_policy();
        pins.pinned_only = true;
        history.configure_with_consent(true, pins, false);
        record(&history, "Later");
        let later = history.summaries()[0].id;
        history.toggle_pin(later);
        let latest = saved_snapshot(&history);

        let (tx, rx) = mpsc::channel();
        let finish = |snapshot: &Snapshot| {
            history
                .finish_save(snapshot, false, |_| Ok(()), |event| tx.send(event).unwrap())
                .unwrap();
        };
        finish(&first);
        assert_eq!(history.saved_ids(), HashSet::from([earlier]));
        assert_eq!(rx.try_recv().unwrap(), StorageEvent::Saved);
        finish(&latest);
        assert_eq!(history.saved_ids(), HashSet::from([later]));
        assert_eq!(rx.try_recv().unwrap(), StorageEvent::Saved);
        finish(&latest);
        assert!(rx.try_recv().is_err());
        history.toggle_pin(later);
        assert_eq!(history.saved_ids(), HashSet::from([later]));
        finish(&saved_snapshot(&history));
        assert!(history.saved_ids().is_empty());
        assert_eq!(rx.try_recv().unwrap(), StorageEvent::Saved);
    }

    #[test]
    fn a_late_label_write_does_not_confirm_a_newer_edit() {
        let history = ClipboardHistory::default();
        history.configure(true, saved_policy());
        history.write().restore(Snapshot::default());
        record(&history, "Original");
        let id = history.summaries()[0].id;
        let commit = |snapshot: &Snapshot| {
            let sent = std::cell::Cell::new(None);
            history
                .finish_save(snapshot, false, |_| Ok(()), |event| sent.set(Some(event)))
                .unwrap();
            assert_eq!(sent.get(), Some(StorageEvent::Saved));
        };
        commit(&saved_snapshot(&history));
        assert!(history.saved_ids().contains(&id));
        history.rename(id, 0, "Draft").unwrap();
        let draft = saved_snapshot(&history);
        assert!(!history.saved_ids().contains(&id));
        history.rename(id, 1, "Final").unwrap();
        commit(&draft);
        assert!(!history.saved_ids().contains(&id));
        commit(&saved_snapshot(&history));
        assert!(history.saved_ids().contains(&id));

        // Revoking storage before the next label commit still leaves a
        // previous version on disk until the removal has been confirmed.
        history.rename(id, 2, "").unwrap();
        let mut policy = saved_policy();
        policy.pinned_only = true;
        history.configure_with_consent(true, policy, false);
        assert!(!history.summaries()[0].can_save);
        assert!(history.saved_ids().contains(&id));
        commit(&saved_snapshot(&history));
        assert!(history.saved_ids().is_empty());
        history.rename(id, 3, "Session only").unwrap();
        assert!(matches!(history.write().next_job(), Job::Wait));
    }

    #[test]
    fn delayed_restore_keeps_local_label_edits_and_never_expands_consent() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let capture = |text| {
            assert_eq!(record(&history, text), ClipboardPoll::Captured);
            history.summaries()[0].id
        };
        let memory = capture("Memory only");
        history.configure_with_consent(true, saved_policy(), false);
        let unchanged = capture("Use archive");
        let renamed = capture("Rename");
        let cleared = capture("Clear name");
        history.rename(renamed, 0, "Current").unwrap();
        history.rename(cleared, 0, "Draft").unwrap();
        history.rename(cleared, 1, "").unwrap();

        let mut prior = Snapshot {
            items: history.read().items.clone(),
            ..Snapshot::default()
        };
        for item in &mut prior.items {
            item.label = "Archived".into();
            item.label_version = 0;
            item.archive_allowed = true;
        }
        history.write().restore(prior);
        assert_eq!(history.label(unchanged), Some(("Archived".into(), 1)));
        assert_eq!(
            history.rename(unchanged, 0, "Stale"),
            Err(crate::providers::clipboard::labels::LabelError::Changed)
        );
        assert_eq!(history.label(renamed), Some(("Current".into(), 1)));
        assert_eq!(history.label(cleared), Some((String::new(), 2)));
        assert_eq!(history.label(memory), Some(("Archived".into(), 1)));
        assert_eq!(history.saved_ids(), HashSet::from([memory, unchanged]));
        let next = saved_snapshot(&history);
        assert_eq!(next.items.len(), 3);
        assert!(next.items.iter().all(|item| item.id != memory));
        assert_eq!(next.items[0].label, "");
        assert_eq!(next.items[1].label, "Current");
        assert_eq!(next.items[2].label, "Archived");
    }

    #[test]
    fn restore_reuses_the_live_id_of_a_copy_already_on_disk() {
        let old = ClipboardHistory::default();
        old.set_enabled(true);
        record(&old, "Shared");
        let history = ClipboardHistory::default();
        history.configure(true, saved_policy());
        record(&history, "Initial");
        record(&history, "New");
        record(&history, "Shared");
        let shared = history.summaries()[0].id;
        assert_ne!(shared, old.summaries()[0].id);
        history.write().restore(Snapshot {
            items: old.read().items.clone(),
            ..Snapshot::default()
        });
        assert_eq!(history.saved_ids(), HashSet::from([shared]));
        assert_eq!(history.summaries().len(), 2);
    }

    #[test]
    fn removing_loaded_rows_never_removes_matching_unloaded_copies() {
        let prior = ClipboardHistory::default();
        prior.set_enabled(true);
        record(&prior, "Archived pin");
        prior.toggle_pin(prior.summaries()[0].id);
        record(&prior, "Other archived copy");
        let history = ClipboardHistory::default();
        history.configure(true, saved_policy());
        history.write().storage.failed = true;
        record(&history, "Archived pin");
        record(&history, "Other archived copy");
        let ids: Vec<_> = history.summaries().iter().map(|row| row.id).collect();
        assert_eq!(ids.len(), 2);
        let review = history.preview_removal(&ids);
        assert!(history.remove_reviewed(&ids, &review.identity));
        assert!(history.summaries().is_empty());
        assert!(history.retry_storage());
        history.write().restore(Snapshot {
            items: prior.read().items.clone(),
            ..Snapshot::default()
        });
        let loaded = history.summaries();
        assert_eq!(loaded.len(), 2);
        assert!(loaded[1].pinned);
        assert!(loaded.iter().all(|item| !ids.contains(&item.id)));
        let ids = [loaded[0].id, loaded[1].id];
        let review = history.preview_removal(&ids);
        assert!(history.remove_reviewed(&ids, &review.identity));
        let saved = saved_snapshot(&history);
        assert_eq!(saved.items.len(), 1);
        assert!(saved.items[0].pinned);
    }

    #[test]
    fn merging_a_saved_copy_into_a_reviewed_row_requires_a_fresh_review() {
        let old = ClipboardHistory::default();
        old.set_enabled(true);
        record(&old, "Shared");
        let history = ClipboardHistory::default();
        history.configure(true, saved_policy());
        record(&history, "Initial");
        record(&history, "Shared");
        let ids = [history.summaries()[0].id];
        let review = history.preview_removal(&ids);
        assert!(review.awaiting_restore);
        assert_eq!(review.captured_at, Some(history.summaries()[0].captured_at));
        history.write().restore(Snapshot {
            items: old.read().items.clone(),
            ..Snapshot::default()
        });
        assert!(!history.remove_reviewed(&ids, &review.identity));
        let loaded = history.preview_removal(&ids);
        assert!(!loaded.awaiting_restore);
        assert!(history.remove_reviewed(&ids, &loaded.identity));
        assert!(saved_snapshot(&history).items.is_empty());
    }

    #[test]
    fn delayed_removal_protects_an_unseen_pin_but_still_excludes_authenticator_images() {
        use crate::providers::clipboard::ClipboardImageData;
        let old = ClipboardHistory::default();
        old.set_enabled(true);
        record(&old, "Saved pin");
        old.toggle_pin(old.summaries()[0].id);
        let image = ClipboardImageData::from_rgba(1, 1, &[0, 0, 0, 255]).unwrap();
        old.record(
            old.observation_revision().unwrap(),
            ClipboardContent::Image(image.clone()),
        );
        old.toggle_pin(old.summaries()[0].id);
        let history = Arc::new(ClipboardHistory::default());
        history.configure(true, saved_policy());
        record(&history, "Initial");
        record(&history, "Saved pin");
        assert!(history.remove(history.summaries()[0].id));
        history.prepare_image_removal(&image)();
        history.write().excluded_images.clear();
        history.write().restore(Snapshot {
            items: old.read().items.clone(),
            ..Snapshot::default()
        });
        let rows = history.summaries();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Saved pin");
        assert!(rows[0].pinned);
    }

    #[test]
    fn failed_writes_do_not_confirm_ids_and_erase_clears_them() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        let history = Arc::new(ClipboardHistory::default());
        history.configure(true, saved_policy());
        let (tx, rx) = mpsc::channel();
        let writer = Writer::spawn(
            Arc::clone(&history),
            Some(path.clone()),
            |file, _| open_for_test(file),
            |_| Ok(()),
            move |event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(next(), StorageEvent::Restored);
        // Replacing a directory with the encrypted snapshot must fail.
        std::fs::create_dir(&path).unwrap();
        record(&history, "Retry this copy");
        assert_eq!(next(), StorageEvent::Failed);
        assert!(history.saved_ids().is_empty());
        std::fs::remove_dir(&path).unwrap();
        history.retry_storage();
        assert_eq!(next(), StorageEvent::Recovered);
        assert_eq!(
            history.saved_ids(),
            HashSet::from([history.summaries()[0].id])
        );
        history.clear();
        assert_eq!(next(), StorageEvent::Erased);
        assert!(history.saved_ids().is_empty());
        drop(writer);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn opening_an_old_archive_rewrites_filtered_pins_without_waiting_for_a_copy() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        {
            let (old, _writer) = session(&path);
            record(&old, "Project notes");
            // Simulate an earlier version which accepted this synthetic token.
            let token = format!("ghp_{}", "A".repeat(36));
            old.record(
                old.observation_revision().unwrap(),
                ClipboardContent::Text(token.into()),
            );
            old.toggle_pin(old.summaries()[0].id);
        }
        assert!(open_for_test(path.clone()).unwrap().1.filtered_text);
        {
            let (history, _writer) = session(&path);
            let copies = history.summaries();
            assert_eq!(copies.len(), 1);
            assert_eq!(copies[0].title, "Project notes");
        }
        let (_, saved) = open_for_test(path).unwrap();
        assert!(!saved.filtered_text);
        assert!(saved.last_fingerprint.is_none());
        assert_eq!(saved.items.len(), 1);
        assert!(saved.items[0].content == ClipboardContent::from_text("Project notes").unwrap());
    }

    #[test]
    fn a_filtered_label_alone_triggers_an_archive_rewrite() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        let old = ClipboardHistory::default();
        old.set_enabled(true);
        record(&old, "Keep this note");
        let mut snapshot = Snapshot {
            items: old.read().items.clone(),
            ..Snapshot::default()
        };
        snapshot.items[0].label = "123456".into();
        open_for_test(path.clone())
            .unwrap()
            .0
            .save(&snapshot)
            .unwrap();
        assert!(open_for_test(path.clone()).unwrap().1.filtered_text);
        drop(session(&path));
        let (_, saved) = open_for_test(path).unwrap();
        assert!(!saved.filtered_text);
        assert_eq!(saved.items.len(), 1);
        assert_eq!(saved.items[0].label, "");
        assert!(saved.items[0].content == snapshot.items[0].content);
    }

    #[test]
    fn starting_encryption_does_not_backfill_without_consent() {
        for include_existing in [false, true] {
            let history = ClipboardHistory::default();
            history.set_enabled(true);
            record(&history, "Session only");
            history.toggle_pin(history.summaries()[0].id);
            history.configure_with_consent(true, saved_policy(), include_existing);
            history.write().restore(Snapshot::default());
            let first = saved_snapshot(&history);
            assert_eq!(first.items.len(), usize::from(include_existing));
            assert_eq!(first.last_fingerprint.is_some(), include_existing);
            assert_eq!(history.summaries()[0].can_save, include_existing);
            record(&history, "New copy");
            let second = saved_snapshot(&history);
            assert_eq!(second.items.len(), 1 + usize::from(include_existing));
            record(&history, "Session only");
            assert_eq!(saved_snapshot(&history).items.len(), 2);
        }
    }

    #[test]
    fn pinned_scope_and_image_policy_rewrite_the_archive_without_dropping_live_items() {
        use crate::providers::clipboard::ClipboardImageData;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        let (history, writer) = session(&path);
        record(&history, "Pin me");
        let note = history.summaries()[0].id;
        history.toggle_pin(note);
        record(&history, "Unpinned");
        let image = ClipboardImageData::from_rgba(1, 1, &[4, 5, 6, 255]).unwrap();
        history.record(
            history.observation_revision().unwrap(),
            ClipboardContent::Image(image),
        );
        history.toggle_pin(history.summaries()[0].id);
        drop(writer);
        let (history, writer) = session(&path);
        let mut restricted = saved_policy();
        restricted.pinned_only = true;
        restricted.images_in_memory = true;
        history.configure_with_consent(true, restricted, false);
        let items = history.summaries();
        assert_eq!(items.len(), 3);
        assert!(!items[0].can_save && !items[1].can_save && items[2].can_save);
        drop(writer);
        let saved = open_for_test(path.clone()).unwrap().1;
        assert_eq!(saved.items.len(), 1);
        assert!(saved.items[0].pinned && !saved.items[0].is_image());
        assert!(saved.last_fingerprint.is_none());
        let (history, writer) = session(&path);
        history.configure_with_consent(true, restricted, false);
        history.toggle_pin(history.summaries()[0].id);
        assert_eq!(history.summaries().len(), 1);
        drop(writer);
        assert!(open_for_test(path).unwrap().1.items.is_empty());
    }

    #[test]
    fn expanding_to_all_respects_prior_pin_consent_and_the_new_choice() {
        for (save_pins, include_all) in [(false, false), (true, false), (false, true)] {
            let history = ClipboardHistory::default();
            history.set_enabled(true);
            record(&history, "Existing pin");
            history.toggle_pin(history.summaries()[0].id);
            record(&history, "Existing note");
            let mut policy = saved_policy();
            policy.pinned_only = true;
            history.configure_with_consent(true, policy, save_pins);
            history.write().restore(Snapshot::default());
            history.configure_with_consent(true, saved_policy(), include_all);
            let saved = saved_snapshot(&history);
            assert_eq!(
                saved.items.len(),
                if include_all {
                    2
                } else {
                    usize::from(save_pins)
                }
            );
        }
    }

    #[test]
    fn only_pins_require_an_explicit_pin_or_consent_for_existing_copies() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        record(&history, "Old note");
        let id = history.summaries()[0].id;
        let mut policy = saved_policy();
        policy.pinned_only = true;
        history.configure_with_consent(true, policy, false);
        history.write().restore(Snapshot::default());
        assert!(saved_snapshot(&history).items.is_empty());
        history.toggle_pin(id);
        assert_eq!(saved_snapshot(&history).items.len(), 1);
        history.toggle_pin(id);
        assert!(saved_snapshot(&history).items.is_empty());
        history.configure_with_consent(true, saved_policy(), false);
        assert!(saved_snapshot(&history).items.is_empty());
    }

    #[test]
    fn removing_a_new_session_copy_during_unlock_suppresses_it_after_restart() {
        let history = ClipboardHistory::default();
        history.configure(true, saved_policy());
        assert_eq!(record(&history, "Initial"), ClipboardPoll::Unchanged);
        assert_eq!(record(&history, "Deleted"), ClipboardPoll::Captured);
        assert!(history.remove(history.summaries()[0].id));
        history.write().restore(Snapshot {
            last_fingerprint: Some([1; 32]),
            ..Snapshot::default()
        });
        let restarted = ClipboardHistory::default();
        restarted.configure(true, saved_policy());
        restarted.write().restore(saved_snapshot(&history));
        assert_eq!(record(&restarted, "Deleted"), ClipboardPoll::Unchanged);
        assert!(restarted.summaries().is_empty());
    }

    #[test]
    fn partial_clears_before_unlock_compose_without_affecting_new_copies() {
        let old = ClipboardHistory::default();
        old.set_enabled(true);
        for (text, pin, age) in [
            ("Prior day", false, 90_000),
            ("Prior pin", true, 5_000),
            ("Recent pin", true, 30),
            ("Recent copy", false, 5_000),
        ] {
            record(&old, text);
            let mut entries = old.write();
            entries.items[0].captured_at -= age;
            entries.items[0].pinned = pin;
        }
        assert_eq!(old.count_recent(Some(86_400), false), 1);
        assert_eq!(old.count_recent(Some(3_600), true), 1);
        let history = ClipboardHistory::default();
        history.configure(true, saved_policy());
        history.clear_recent(Some(86_400), false, false);
        history.clear_recent(Some(3_600), true, false);
        assert_eq!(record(&history, "Initial"), ClipboardPoll::Unchanged);
        record(&history, "After cleanup");
        history.write().restore(Snapshot {
            items: old.read().items.clone(),
            ..Snapshot::default()
        });
        let names = history
            .summaries()
            .into_iter()
            .map(|item| item.title)
            .collect::<Vec<_>>();
        assert_eq!(names, ["After cleanup", "Prior pin", "Prior day"]);
        assert_eq!(saved_snapshot(&history).items.len(), 3);
        history.clear_recent(None, false, false);
        assert_eq!(saved_snapshot(&history).items.len(), 1);
        assert_eq!(history.summaries()[0].title, "Prior pin");
    }

    #[test]
    fn restart_applies_a_pending_cutoff_only_to_the_original_archive() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        {
            let (old, _writer) = session(&path);
            record(&old, "Pinned");
            old.toggle_pin(old.summaries()[0].id);
            record(&old, "Removed");
        }
        let mut clear = ClipboardClear::default();
        clear.id = [9; 16];
        clear.add(0, false);
        let history = ClipboardHistory::default();
        history.configure(true, saved_policy());
        history.resume_recent_clear(Some(clear));
        let (archive, prior) = open_for_test(path.clone()).unwrap();
        history.write().restore(prior);
        assert_eq!(history.summaries().len(), 1);
        record(&history, "After cleanup");
        archive.save(&saved_snapshot(&history)).unwrap();
        // Exit before acknowledging the preference write. Replaying the same
        // request must not discard records saved after the clear.
        let restarted = ClipboardHistory::default();
        restarted.configure(true, saved_policy());
        restarted.resume_recent_clear(Some(clear));
        restarted.write().restore(open_for_test(path).unwrap().1);
        assert_eq!(restarted.summaries().len(), 2);
        assert_eq!(restarted.summaries()[0].title, "After cleanup");
    }

    #[test]
    fn recent_cleanup_waits_for_save_and_acknowledgement_and_signals_once() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        let history = Arc::new(ClipboardHistory::default());
        history.configure(true, saved_policy());
        let mut clear = ClipboardClear::default();
        clear.add(0, false);
        history.resume_recent_clear(Some(clear));
        let (tx, rx) = mpsc::channel();
        let fails = std::cell::Cell::new(true);
        let writer = Writer::spawn(
            Arc::clone(&history),
            Some(path.clone()),
            |path, delayed| {
                delayed();
                open_for_test(path)
            },
            move |id| {
                assert_eq!(id, Some(clear.id));
                anyhow::ensure!(!fails.replace(false), "cannot acknowledge cleanup");
                Ok(())
            },
            move |event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(next(), StorageEvent::WaitingForKeyring);
        assert_eq!(next(), StorageEvent::Restored);
        assert_eq!(next(), StorageEvent::Failed);
        record(&history, "After cleanup");
        history.retry_storage();
        assert_eq!(next(), StorageEvent::Recovered);
        assert_eq!(next(), StorageEvent::Cleaned);
        record(&history, "Later");
        drop(writer);
        assert_eq!(next(), StorageEvent::Saved);
        assert!(rx.try_recv().is_err());
        let snapshot = open_for_test(path).unwrap().1;
        assert_eq!(snapshot.items.len(), 2);
        assert!(snapshot.applied_clear.is_none());
    }

    #[test]
    fn restart_preserves_order_pins_and_deletions_and_drains_the_final_write() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        {
            let (history, _writer) = session(&path);
            record(&history, "Pinned note");
            let id = history.summaries()[0].id;
            history.toggle_pin(id);
            history.rename(id, 0, "Planning").unwrap();
            record(&history, "Second");
            record(&history, "Removed");
            history.remove(history.summaries()[0].id);
        }
        {
            let (history, _writer) = session(&path);
            let restored = history.summaries();
            assert_eq!(restored.len(), 2);
            assert_eq!(restored[0].title, "Second");
            assert_eq!(restored[1].title, "Pinned note");
            assert_eq!(history.search("planning note")[0].id, restored[1].id);
            assert!(restored[1].pinned);
            assert_eq!(record(&history, "Removed"), ClipboardPoll::Unchanged);
            history.clear_unpinned();
        }
        {
            let (history, _writer) = session(&path);
            assert_eq!(history.summaries().len(), 1);
            assert!(history.summaries()[0].pinned);
            history.clear();
        }
        let (history, _writer) = session(&path);
        assert!(history.summaries().is_empty());
        assert_eq!(record(&history, "Removed"), ClipboardPoll::Unchanged);
    }

    #[test]
    fn delayed_unlock_merges_session_edits_without_another_key_request() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        {
            let (history, _writer) = session(&path);
            record(&history, "Saved copy");
            record(&history, "Removed while waiting");
        }
        let original = std::fs::read(&path).unwrap();
        let history = Arc::new(ClipboardHistory::default());
        history.configure(true, saved_policy());
        let (tx, rx) = mpsc::channel();
        let (unlock, wait) = mpsc::channel();
        let writer = Writer::spawn(
            Arc::clone(&history),
            Some(path.clone()),
            move |path, delayed| {
                delayed();
                wait.recv_timeout(Duration::from_secs(5))?;
                open_for_test(path)
            },
            |_| Ok(()),
            move |event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        let event = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(event(), StorageEvent::WaitingForKeyring);
        assert_eq!(
            record(&history, "Initial selection"),
            ClipboardPoll::Unchanged
        );
        record(&history, "Removed while waiting");
        history.remove(history.summaries()[0].id);
        record(&history, "New copy");
        history.toggle_pin(history.summaries()[0].id);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        unlock.send(()).unwrap();
        assert_eq!(event(), StorageEvent::Restored);
        drop(writer);
        let (restarted, _writer) = session(&path);
        let copies = restarted.summaries();
        assert_eq!(copies.len(), 2);
        assert_eq!(copies[0].title, "New copy");
        assert!(copies[0].pinned);
        assert_eq!(copies[1].title, "Saved copy");
    }

    #[test]
    fn unavailable_keyring_keeps_the_archive_intact_and_retry_merges_new_copies() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        {
            let (history, _writer) = session(&path);
            record(&history, "Saved copy");
            record(&history, "Old pin");
            history.toggle_pin(history.summaries()[0].id);
            record(&history, "Removed before retry");
        }
        let original = std::fs::read(&path).unwrap();
        let history = Arc::new(ClipboardHistory::default());
        history.configure(true, saved_policy());
        let (tx, rx) = mpsc::channel();
        let locked = std::cell::Cell::new(true);
        let writer = Writer::spawn(
            Arc::clone(&history),
            Some(path.clone()),
            move |path, _| {
                anyhow::ensure!(!locked.replace(false), "keyring unavailable");
                open_for_test(path)
            },
            |_| Ok(()),
            move |event| {
                let _ = tx.send(event == StorageEvent::Failed);
            },
        )
        .unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        record(&history, "Removed before retry");
        history.remove(history.summaries()[0].id);
        record(&history, "Old pin");
        let id = history.summaries()[0].id;
        history.toggle_pin(id);
        history.toggle_pin(id);
        record(&history, "New copy");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        history.retry_storage();
        assert!(!rx.recv_timeout(Duration::from_secs(5)).unwrap());
        drop(writer);
        let (restarted, _writer) = session(&path);
        let copies = restarted.summaries();
        assert_eq!(copies.len(), 3);
        assert_eq!(copies[0].title, "New copy");
        assert_eq!(copies[1].title, "Old pin");
        assert!(!copies[1].pinned);
        assert_eq!(copies[2].title, "Saved copy");
    }

    #[test]
    fn an_interrupted_clear_runs_before_restore_and_blocks_writes_until_acknowledged() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        {
            let (history, _writer) = session(&path);
            record(&history, "Unwanted copy");
        }
        let history = Arc::new(ClipboardHistory::default());
        history.resume_erase();
        history.configure(true, saved_policy());
        let (tx, rx) = mpsc::channel();
        let fails = std::cell::Cell::new(true);
        let writer = Writer::spawn(
            Arc::clone(&history),
            Some(path.clone()),
            |path, _| open_for_test(path),
            move |_| {
                anyhow::ensure!(!fails.replace(false), "cannot acknowledge erase");
                Ok(())
            },
            move |event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            StorageEvent::Failed
        );
        assert!(history.summaries().is_empty());
        assert!(!path.exists());
        record(&history, "After the reset");
        history.retry_storage();
        drop(writer);
        let (restored, _writer) = session(&path);
        assert_eq!(restored.summaries().len(), 1);
        assert_eq!(restored.summaries()[0].title, "After the reset");
    }

    #[test]
    fn disabling_history_during_unlock_cannot_resurrect_old_records() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        {
            let (history, _writer) = session(&path);
            record(&history, "Before reset");
        }
        let history = Arc::new(ClipboardHistory::default());
        history.configure(true, saved_policy());
        let (ready, wait) = mpsc::channel();
        let (resume, blocked) = mpsc::channel();
        let locked = std::cell::Cell::new(true);
        let writer = Writer::spawn(
            Arc::clone(&history),
            Some(path.clone()),
            move |path, _| {
                let opened = open_for_test(path)?;
                if locked.replace(false) {
                    ready.send(())?;
                    blocked.recv_timeout(Duration::from_secs(5))?;
                }
                Ok(opened)
            },
            |_| Ok(()),
            |_| {},
        )
        .unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(record(&history, "Before reset"), ClipboardPoll::Unchanged);
        assert_eq!(record(&history, "During unlock"), ClipboardPoll::Captured);
        history.set_enabled(false);
        history.configure(true, saved_policy());
        resume.send(()).unwrap();
        drop(writer);
        assert!(history.summaries().is_empty());
        assert!(open_for_test(path).unwrap().1.items.is_empty());
    }

    #[test]
    fn disabling_storage_forgets_the_archive_but_keeps_the_session() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        let (history, writer) = session(&path);
        record(&history, "Original");
        drop(writer);
        assert!(path.exists());
        let (history, writer) = session(&path);
        history.configure(true, ClipboardPolicy::default());
        record(&history, "Memory only");
        drop(writer);
        assert_eq!(history.summaries().len(), 2);
        assert!(!path.exists());
    }

    #[test]
    fn lowering_limits_keeps_pins_and_prunes_expired_copies_on_restore() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        {
            let (history, _writer) = session(&path);
            record(&history, "Pinned");
            let pinned = history.summaries()[0].id;
            history.toggle_pin(pinned);
            for i in 0..27 {
                record(&history, &format!("Note {i}"));
            }
            history.configure(true, saved_policy().with_limit(0).unwrap());
            assert_eq!(history.summaries().len(), 21);
            let mut entries = history.write();
            for entry in &mut entries.items {
                entry.captured_at = 1;
            }
            entries.changed();
        }
        {
            let (history, _writer) = session(&path);
            assert_eq!(history.summaries().len(), 1);
            let pinned = history.summaries()[0].clone();
            assert!(pinned.pinned);
            history.toggle_pin(pinned.id);
            assert!(history.summaries().is_empty());
        }
        assert!(open_for_test(path).unwrap().1.items.is_empty());
    }
}
