//! A single writer owns the archive and its key. Wakeups coalesce; only the
//! latest snapshot is cloned and no filesystem or keyring I/O holds the lock.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, JoinHandle, Thread},
};

use anyhow::{Context, Result};
use directories::ProjectDirs;

use super::{
    ClipboardHistory, ClipboardObservation, ClipboardPolicy, Entries,
    archive::{Archive, Snapshot},
    unix_timestamp,
};

#[derive(Default, PartialEq, Eq)]
enum Restore {
    #[default]
    None,
    All,
    PinnedOnly,
}

#[derive(Default, PartialEq, Eq)]
enum Pending {
    #[default]
    Idle,
    Save,
    Erase,
}

enum SessionEdit {
    Removed,
    Pinned(bool),
}

#[derive(Default)]
pub(super) struct Storage {
    writer: Option<Thread>,
    restore: Restore,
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

    pub(super) fn restoring(&self) -> bool {
        self.restore != Restore::None && !self.failed
    }
}

impl ClipboardHistory {
    pub(crate) fn resume_erase(&self) {
        let mut entries = self.write();
        entries.storage.pending = Pending::Erase;
        entries.storage.wake();
    }

    pub(crate) fn configure(&self, enabled: bool, mut policy: ClipboardPolicy) {
        policy.persistent &= enabled;
        let mut entries = self.write();
        if entries.enabled == enabled && entries.policy == policy {
            return;
        }
        entries.revision = entries.revision.wrapping_add(1);
        let previous = entries.policy.persistent;
        entries.enabled = enabled;
        entries.policy = policy;
        if !enabled {
            entries.items.clear();
            entries.last_fingerprint = None;
        }
        if previous != policy.persistent {
            entries.initial_selection = None;
            let storage = &mut entries.storage;
            if previous {
                storage.pending = Pending::Erase;
                storage.restore = Restore::None;
                storage.edits.clear();
            } else {
                storage.restore = Restore::All;
            }
            storage.failed = false;
            storage.wake();
        }
        if entries.prune(unix_timestamp()) {
            entries.changed();
        }
    }

    pub(crate) fn retry_storage(&self) {
        let mut entries = self.write();
        if entries.storage.failed {
            entries.storage.failed = false;
            entries.revision = entries.revision.wrapping_add(1);
            entries.storage.wake();
        }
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

impl Entries {
    pub(super) fn changed(&mut self) {
        if self.policy.persistent && self.storage.pending != Pending::Erase {
            self.storage.pending = Pending::Save;
            self.storage.wake();
        }
    }

    pub(super) fn clear_storage(&mut self) {
        self.initial_selection = None;
        if self.policy.persistent {
            // Even when the key is missing, an explicit clear must work.
            self.storage.pending = Pending::Erase;
            self.storage.edits.clear();
            self.storage.failed = false;
            self.storage.wake();
        }
    }

    pub(super) fn edited(&mut self, fingerprint: [u8; 32], pin: Option<bool>) {
        if self.storage.restore != Restore::None {
            self.storage.edits.insert(
                fingerprint,
                pin.map_or(SessionEdit::Removed, SessionEdit::Pinned),
            );
        }
        self.changed();
    }

    pub(super) fn clear_unpinned_storage(&mut self) {
        if self.storage.restore != Restore::None {
            self.storage.restore = Restore::PinnedOnly;
        }
        self.changed();
    }

    fn restore(&mut self, snapshot: Snapshot) {
        let observed_empty = matches!(
            self.initial_selection.take(),
            Some(ClipboardObservation::Empty)
        );
        // On a retry the session may already contain new copies. Preserve
        // their IDs, order and timestamp; never demote a previously pinned copy.
        let pinned_only = self.storage.restore == Restore::PinnedOnly;
        let edits = std::mem::take(&mut self.storage.edits);
        let mut rewrite = !self.items.is_empty() || pinned_only || !edits.is_empty();
        if observed_empty {
            rewrite |= snapshot.last_fingerprint.is_some();
        } else if self.last_fingerprint.is_none() {
            self.last_fingerprint = snapshot.last_fingerprint;
        }
        for mut item in snapshot.items {
            match edits.get(&item.fingerprint) {
                Some(SessionEdit::Removed) => continue,
                Some(SessionEdit::Pinned(pinned)) => item.pinned = *pinned,
                None => {}
            }
            if pinned_only && !item.pinned {
                continue;
            }
            if let Some(copy) = self
                .items
                .iter_mut()
                .find(|copy| copy.fingerprint == item.fingerprint)
            {
                copy.pinned |= item.pinned;
                continue;
            }
            item.id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            self.items.push_back(item);
        }
        self.storage.restore = Restore::None;
        rewrite |= self.prune(unix_timestamp());
        if rewrite {
            self.storage.pending = Pending::Save;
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
                    items: self.items.clone(),
                    last_fingerprint: self.last_fingerprint,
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageEvent {
    WaitingForKeyring,
    Restored,
    Erased,
    Recovered,
    Failed,
}

impl Writer {
    pub(crate) fn start(
        history: Arc<ClipboardHistory>,
        acknowledge: impl Fn() -> Result<()> + Send + 'static,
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
        acknowledge: impl Fn() -> Result<()> + Send + 'static,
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
    acknowledge: impl Fn() -> Result<()>,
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
                    .and_then(|()| acknowledge())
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
                .map(|()| {
                    if recovering {
                        notify(StorageEvent::Recovered);
                    }
                }),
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
            || Ok(()),
            move |event| {
                let _ = tx.send(event == StorageEvent::Failed);
            },
        )
        .unwrap();
        assert!(!rx.recv_timeout(Duration::from_secs(5)).unwrap());
        (history, writer)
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
            || Ok(()),
            move |event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        let event = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(event() == StorageEvent::WaitingForKeyring);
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
        assert!(event() == StorageEvent::Restored);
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
            || Ok(()),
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
            move || {
                anyhow::ensure!(!fails.replace(false), "cannot acknowledge erase");
                Ok(())
            },
            move |event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap() == StorageEvent::Failed);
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
            || Ok(()),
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
