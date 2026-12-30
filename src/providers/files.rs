//! Opt-in local file and directory name index.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::matching::SearchText;
use anyhow::{Context, Result};

const MAX_INDEXED_ENTRIES: usize = 30_000;
const MAX_DEPTH: usize = 10;
const MAX_ROOTS: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileEntry {
    pub path: PathBuf,
    pub(crate) id: String,
    pub(crate) search: SearchText,
    pub name: String,
    pub is_directory: bool,
    pub size: Option<u64>,
    pub modified_at: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FileIndexHealth {
    #[default]
    Ready,
    Degraded,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileIndexRebuildReason {
    Configuration,
    FilesystemChange,
    WatcherRecovery,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FileIndexStatus {
    pub generation: u64,
    pub entry_count: usize,
    pub truncated: bool,
    pub health: FileIndexHealth,
    pub requested_root_count: usize,
    pub watched_root_count: usize,
    pub watch_failure_count: usize,
    pub scan_failure_count: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileIndexEvent {
    pub reason: FileIndexRebuildReason,
    pub status: FileIndexStatus,
}

#[derive(Clone, Default)]
pub(crate) struct FileSnapshot {
    pub entries: Arc<[FileEntry]>,
    // Keep the filter contiguous so skipping a row never touches its strings.
    masks: Arc<[u64]>,
    pub status: FileIndexStatus,
}

impl FileSnapshot {
    pub(crate) fn new(entries: Vec<FileEntry>, mut status: FileIndexStatus) -> Self {
        status.entry_count = entries.len();
        Self {
            masks: entries
                .iter()
                .map(|entry| entry.search.candidate_mask())
                .collect(),
            entries: entries.into(),
            status,
        }
    }

    pub(crate) fn candidates(
        &self,
        query: &SearchText,
    ) -> impl Iterator<Item = (usize, &FileEntry)> {
        let matches = query.candidate_filter();
        self.masks
            .iter()
            .copied()
            .enumerate()
            .filter(move |&(_, mask)| matches(mask))
            .map(|(index, _)| (index, &self.entries[index]))
    }
}

#[derive(Default)]
pub struct FileIndex {
    data: RwLock<FileSnapshot>,
    // Separate the permission/configuration epoch from the published snapshot
    // generation: many filesystem rebuilds can share one configuration.
    configuration: AtomicU64,
}

impl FileIndex {
    #[must_use]
    pub fn snapshot(&self) -> Arc<[FileEntry]> {
        self.read().entries
    }

    pub(crate) fn read(&self) -> FileSnapshot {
        self.data
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn status(&self) -> FileIndexStatus {
        self.data
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .status
    }

    fn current(&self, epoch: u64) -> bool {
        self.configuration.load(Ordering::Acquire) == epoch
    }

    fn invalidate_after(&self, enqueue: impl FnOnce(u64) -> Result<()>) -> Result<FileIndexStatus> {
        let mut data = self
            .data
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let epoch = self.configuration.load(Ordering::Relaxed).wrapping_add(1);
        self.configuration.store(epoch, Ordering::Release);
        if let Err(error) = enqueue(epoch) {
            self.configuration
                .store(epoch.wrapping_sub(1), Ordering::Release);
            return Err(error);
        }
        let status = FileIndexStatus {
            generation: data.status.generation.saturating_add(1),
            ..Default::default()
        };
        *data = FileSnapshot {
            status,
            ..Default::default()
        };
        Ok(status)
    }

    fn commit(
        &self,
        epoch: u64,
        scan: ScanOutcome,
        watches: WatchStatus,
    ) -> Option<FileIndexStatus> {
        let health = index_health(&scan, watches);
        let mut snapshot = FileSnapshot::new(
            scan.entries,
            FileIndexStatus {
                truncated: scan.truncated,
                health,
                requested_root_count: watches.requested,
                watched_root_count: watches.watched,
                watch_failure_count: watches.failures,
                scan_failure_count: scan.failures,
                ..Default::default()
            },
        );
        let mut data = self
            .data
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.current(epoch) {
            return None;
        }
        snapshot.status.generation = data.status.generation.saturating_add(1);
        *data = snapshot;
        Some(data.status)
    }
}

type FileIndexObserver = Arc<dyn Fn(FileIndexEvent) + Send + Sync>;

#[derive(Default)]
struct FileIndexEvents {
    state: Mutex<FileIndexEventState>,
}

#[derive(Default)]
struct FileIndexEventState {
    latest: Option<FileIndexEvent>,
    observer: Option<FileIndexObserver>,
}

impl FileIndexEvents {
    fn publish(&self, event: FileIndexEvent) {
        let observer = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state
                .latest
                .is_some_and(|old| old.status.generation >= event.status.generation)
            {
                return;
            }
            state.latest = Some(event);
            state.observer.clone()
        };
        if let Some(observer) = observer {
            observer(event);
        }
    }

    fn observe(&self, observer: &FileIndexObserver) {
        let latest = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.observer = Some(Arc::clone(observer));
            state.latest
        };
        if let Some(event) = latest {
            observer(event);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct WatchStatus {
    requested: usize,
    watched: usize,
    failures: usize,
}

struct ScanOutcome {
    entries: Vec<FileEntry>,
    truncated: bool,
    failures: usize,
}

fn index_health(scan: &ScanOutcome, watches: WatchStatus) -> FileIndexHealth {
    if watches.requested > 0
        && scan.entries.is_empty()
        && (watches.watched == 0 || scan.failures > 0)
    {
        FileIndexHealth::Error
    } else if watches.failures > 0 || scan.failures > 0 || scan.truncated {
        FileIndexHealth::Degraded
    } else {
        FileIndexHealth::Ready
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub struct FileIndexWatcher {
    index: Arc<FileIndex>,
    commands: std::sync::mpsc::Sender<WatcherCommand>,
    events: Arc<FileIndexEvents>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(all(unix, not(target_os = "macos")))]
#[derive(Debug)]
enum WatcherCommand {
    Configure { epoch: u64, roots: Vec<PathBuf> },
    FilesChanged,
    Stop,
}

#[cfg(all(unix, not(target_os = "macos")))]
#[derive(Default)]
struct ChangeSignal(std::sync::atomic::AtomicU8);

#[cfg(all(unix, not(target_os = "macos")))]
impl ChangeSignal {
    // A whole burst occupies one queue slot. A degraded watcher cannot be
    // masked by a later, ordinary change before the worker consumes it.
    fn mark(&self, degraded: bool) -> bool {
        self.0
            .fetch_or(if degraded { 3 } else { 1 }, Ordering::AcqRel)
            == 0
    }

    fn take_degraded(&self) -> bool {
        self.0.swap(0, Ordering::AcqRel) & 2 != 0
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
impl FileIndexWatcher {
    /// Starts the file index worker and configures the initial roots.
    ///
    /// # Errors
    ///
    /// Returns an error when the worker or filesystem watcher cannot start.
    pub fn start(index: Arc<FileIndex>, roots: Vec<PathBuf>) -> Result<Self> {
        use notify::{Config, RecommendedWatcher, Watcher};

        let (commands, receiver) = std::sync::mpsc::channel();
        let events = Arc::new(FileIndexEvents::default());
        let updates = Arc::new(ChangeSignal::default());
        let signal = updates.clone();
        let event_commands = commands.clone();
        let watcher = RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                let degraded = match event {
                    Ok(event) if event.need_rescan() => true,
                    Ok(event) if file_catalog_changed(&event) => false,
                    Ok(_) => return,
                    Err(_) => true,
                };
                if signal.mark(degraded) {
                    let _ = event_commands.send(WatcherCommand::FilesChanged);
                }
            },
            Config::default(),
        )
        .context("failed to initialize the file index watcher")?;
        let worker_events = Arc::clone(&events);
        let worker_index = index.clone();
        let worker = std::thread::Builder::new()
            .name("oksyd-file-index".into())
            .spawn(move || {
                file_index_worker(
                    worker_index,
                    watcher,
                    receiver,
                    roots,
                    worker_events,
                    updates,
                );
            })
            .context("failed to start the file index worker")?;
        Ok(Self {
            index,
            commands,
            events,
            worker: Some(worker),
        })
    }

    /// Queues a new set of roots for the index worker.
    ///
    /// # Errors
    ///
    /// Returns an error when the worker no longer accepts configuration.
    pub fn configure(&self, roots: Vec<PathBuf>) -> Result<()> {
        let status = self
            .index
            .invalidate_after(|epoch| send_configuration(&self.commands, epoch, roots))?;
        self.events.publish(FileIndexEvent {
            reason: FileIndexRebuildReason::Configuration,
            status,
        });
        Ok(())
    }

    /// Observes completed rebuilds. The latest rebuild is replayed immediately.
    pub fn observe(&self, observer: impl Fn(FileIndexEvent) + Send + Sync + 'static) {
        let observer: FileIndexObserver = Arc::new(observer);
        self.events.observe(&observer);
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn send_configuration(
    commands: &std::sync::mpsc::Sender<WatcherCommand>,
    epoch: u64,
    roots: Vec<PathBuf>,
) -> Result<()> {
    commands
        .send(WatcherCommand::Configure { epoch, roots })
        .context("the file index worker is unavailable")
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Drop for FileIndexWatcher {
    fn drop(&mut self) {
        self.index.configuration.fetch_add(1, Ordering::AcqRel);
        let _ = self.commands.send(WatcherCommand::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
#[allow(
    clippy::needless_pass_by_value,
    reason = "this is a thread entry point and must own every value for the worker lifetime"
)]
fn file_index_worker(
    index: Arc<FileIndex>,
    mut watcher: notify::RecommendedWatcher,
    receiver: std::sync::mpsc::Receiver<WatcherCommand>,
    initial_roots: Vec<PathBuf>,
    events: Arc<FileIndexEvents>,
    updates: Arc<ChangeSignal>,
) {
    use std::time::{Duration, Instant};

    let mut epoch = 0;
    let mut roots = Vec::new();
    let mut subscriptions = Vec::new();
    let mut health = WatchStatus::default();
    let mut pending = Some(WatcherCommand::Configure {
        epoch,
        roots: initial_roots,
    });
    while let Ok(command) = pending.take().map_or_else(|| receiver.recv(), Ok) {
        let reason = match command {
            WatcherCommand::Configure {
                epoch: next,
                roots: new_roots,
            } => {
                if !index.current(next) {
                    continue;
                }
                epoch = next;
                roots = bounded_roots(new_roots);
                health = configure_watcher(&mut watcher, &mut subscriptions, &roots);
                FileIndexRebuildReason::Configuration
            }
            WatcherCommand::FilesChanged => {
                let mut degraded = updates.take_degraded();
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match receiver.recv_timeout(remaining.min(Duration::from_millis(650))) {
                        Ok(WatcherCommand::FilesChanged) => degraded |= updates.take_degraded(),
                        Ok(command) => {
                            pending = Some(command);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if pending.is_some() || !index.current(epoch) {
                    continue;
                }
                if degraded || health.watched < health.requested {
                    health = configure_watcher(&mut watcher, &mut subscriptions, &roots);
                    FileIndexRebuildReason::WatcherRecovery
                } else {
                    FileIndexRebuildReason::FilesystemChange
                }
            }
            WatcherCommand::Stop => break,
        };
        rebuild_index(&index, &events, epoch, &roots, health, reason);
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn configure_watcher(
    watcher: &mut notify::RecommendedWatcher,
    watched_roots: &mut Vec<PathBuf>,
    configured_roots: &[PathBuf],
) -> WatchStatus {
    use notify::{RecursiveMode, Watcher};

    reconcile_watch_roots(
        watched_roots,
        configured_roots,
        |operation| match operation {
            WatchOperation::Watch(path) => watcher.watch(path, RecursiveMode::Recursive).is_ok(),
            WatchOperation::Unwatch(path) => watcher.unwatch(path).is_ok(),
        },
    )
}

#[cfg(all(unix, not(target_os = "macos")))]
enum WatchOperation<'a> {
    Watch(&'a Path),
    Unwatch(&'a Path),
}

#[cfg(all(unix, not(target_os = "macos")))]
fn reconcile_watch_roots(
    watched_roots: &mut Vec<PathBuf>,
    configured_roots: &[PathBuf],
    mut apply: impl FnMut(WatchOperation<'_>) -> bool,
) -> WatchStatus {
    let mut failures = 0;
    for root in watched_roots.drain(..) {
        if !apply(WatchOperation::Unwatch(&root)) {
            failures += 1;
        }
    }
    for root in configured_roots {
        if !root.is_dir() || !apply(WatchOperation::Watch(root)) {
            failures += 1;
        } else {
            watched_roots.push(root.clone());
        }
    }
    WatchStatus {
        requested: configured_roots.len(),
        watched: watched_roots.len(),
        failures,
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn file_catalog_changed(event: &notify::Event) -> bool {
    use notify::event::{EventKind, MetadataKind, ModifyKind};

    match event.kind {
        EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime))
        | EventKind::Access(_)
        | EventKind::Any
        | EventKind::Other => false,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(_) => true,
    }
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
pub struct FileIndexWatcher {
    index: Arc<FileIndex>,
    events: Arc<FileIndexEvents>,
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
impl FileIndexWatcher {
    pub fn start(index: Arc<FileIndex>, roots: Vec<PathBuf>) -> Result<Self> {
        let events = Arc::new(FileIndexEvents::default());
        let roots = bounded_roots(roots);
        rebuild_index(
            &index,
            &events,
            0,
            &roots,
            WatchStatus {
                requested: roots.len(),
                watched: roots.len(),
                failures: 0,
            },
            FileIndexRebuildReason::Configuration,
        );
        Ok(Self { index, events })
    }

    pub fn configure(&self, roots: Vec<PathBuf>) -> Result<()> {
        let roots = bounded_roots(roots);
        self.index.invalidate_after(|_| Ok(()))?;
        rebuild_index(
            &self.index,
            &self.events,
            self.index.configuration.load(Ordering::Acquire),
            &roots,
            WatchStatus {
                requested: roots.len(),
                watched: roots.len(),
                failures: 0,
            },
            FileIndexRebuildReason::Configuration,
        );
        Ok(())
    }

    pub fn observe(&self, observer: impl Fn(FileIndexEvent) + Send + Sync + 'static) {
        let observer: FileIndexObserver = Arc::new(observer);
        self.events.observe(&observer);
    }
}

fn bounded_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots.into_iter().take(MAX_ROOTS).collect()
}

fn rebuild_index(
    index: &FileIndex,
    events: &FileIndexEvents,
    epoch: u64,
    roots: &[PathBuf],
    watches: WatchStatus,
    reason: FileIndexRebuildReason,
) {
    if let Some(scan) = scan_current(roots, MAX_INDEXED_ENTRIES, || index.current(epoch))
        && let Some(status) = index.commit(epoch, scan, watches)
    {
        events.publish(FileIndexEvent { reason, status });
    }
}

#[cfg(test)]
fn scan(roots: &[PathBuf]) -> ScanOutcome {
    scan_with_limit(roots, MAX_INDEXED_ENTRIES)
}

#[cfg(test)]
fn scan_with_limit(roots: &[PathBuf], limit: usize) -> ScanOutcome {
    scan_current(roots, limit, || true).expect("uninterrupted scan")
}

fn scan_current(
    roots: &[PathBuf],
    limit: usize,
    current: impl Fn() -> bool,
) -> Option<ScanOutcome> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut failures = 0;
    let mut truncated = false;
    'roots: for root in roots.iter().take(MAX_ROOTS) {
        if !current() {
            return None;
        }
        let walker = walkdir::WalkDir::new(root)
            .follow_links(false)
            .follow_root_links(false)
            .max_depth(MAX_DEPTH)
            .into_iter()
            .filter_entry(|entry| should_descend(root, entry.path()));
        for entry in walker {
            if !current() {
                return None;
            }
            let Ok(entry) = entry else {
                failures += 1;
                continue;
            };
            if entry.path() == root {
                continue;
            }
            let file_type = entry.file_type();
            if file_type.is_symlink() || !(file_type.is_file() || file_type.is_dir()) {
                continue;
            }
            let Some(name) = entry.file_name().to_str() else {
                continue;
            };
            let path = entry.path().to_path_buf();
            if !seen.insert(path.clone()) {
                continue;
            }
            if entries.len() >= limit {
                truncated = true;
                break 'roots;
            }
            let metadata = entry.metadata().ok();
            entries.push(FileEntry {
                id: format!("file:{}", path.to_string_lossy()),
                search: SearchText::new(&format!("{name} {}", path.display())),
                path,
                name: name.to_owned(),
                is_directory: file_type.is_dir(),
                size: metadata
                    .as_ref()
                    .filter(|_| file_type.is_file())
                    .map(walkdir::Metadata::len),
                modified_at: metadata
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_secs()),
            });
        }
    }
    entries.sort_by_cached_key(|entry| (entry.name.to_lowercase(), entry.path.clone()));
    Some(ScanOutcome {
        entries,
        truncated,
        failures,
    })
}

fn should_descend(root: &Path, path: &Path) -> bool {
    if path == root {
        return true;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    !name.starts_with('.')
        && !matches!(
            name,
            "node_modules" | "target" | "__pycache__" | ".git" | ".cache"
        )
}

/// Validates and canonicalizes user-selected index roots.
///
/// # Errors
///
/// Returns an error for a missing, non-directory, root-level, or excessive
/// selection.
pub fn validate_roots(roots: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if roots.len() > MAX_ROOTS {
        anyhow::bail!("at most eight file search roots can be configured");
    }
    let mut validated = Vec::new();
    for root in roots {
        let canonical = root
            .canonicalize()
            .context("failed to resolve a file search root")?;
        if !canonical.is_dir() {
            anyhow::bail!("a file search root is not a directory");
        }
        if canonical.parent().is_none() {
            anyhow::bail!("the filesystem root cannot be indexed");
        }
        if !validated.contains(&canonical) {
            validated.push(canonical);
        }
    }
    Ok(validated)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::{
        FileIndex, FileIndexEvent, FileIndexEvents, FileIndexHealth, FileIndexRebuildReason,
        FileIndexStatus, ScanOutcome, WatchStatus, scan, scan_with_limit, validate_roots,
    };

    #[test]
    fn indexes_names_without_following_hidden_or_build_directories() {
        let root = std::env::temp_dir().join(format!("oksyd-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(root.join(".secret")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("docs/report.txt"), b"report").unwrap();
        std::fs::write(root.join(".secret/passwords.txt"), b"secret").unwrap();
        std::fs::write(root.join("target/artifact"), b"build").unwrap();

        let outcome = scan(std::slice::from_ref(&root));
        let report = outcome
            .entries
            .iter()
            .find(|entry| entry.name == "report.txt")
            .unwrap();
        assert_eq!(report.size, Some(6));
        assert!(report.modified_at.is_some());
        assert!(
            !outcome
                .entries
                .iter()
                .any(|entry| entry.name == "passwords.txt")
        );
        assert!(!outcome.entries.iter().any(|entry| entry.name == "artifact"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bounded_scan_reports_truncation() {
        let root = std::env::temp_dir().join(format!("oksyd-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("one.txt"), b"one").unwrap();
        std::fs::write(root.join("two.txt"), b"two").unwrap();

        let outcome = scan_with_limit(std::slice::from_ref(&root), 1);

        assert_eq!(outcome.entries.len(), 1);
        assert!(outcome.truncated);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_the_filesystem_root() {
        assert!(validate_roots(vec![std::path::PathBuf::from("/")]).is_err());
    }

    #[test]
    fn old_work_cannot_publish_after_the_user_revokes_a_root() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("private.txt"), b"local").unwrap();
        let roots = [root.path().to_owned()];
        let index = FileIndex::default();
        index
            .commit(0, scan(&roots), WatchStatus::default())
            .unwrap();
        let before = index.read();
        assert!(Arc::ptr_eq(&before.entries, &index.snapshot()));
        let late = scan(&roots);
        index.invalidate_after(|_| Ok(())).unwrap();
        assert!(index.snapshot().is_empty());
        assert!(!index.current(0));
        assert!(index.commit(0, late, WatchStatus::default()).is_none());
        assert!(index.snapshot().is_empty());
        assert!(super::scan_current(&roots, 100, || false).is_none());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn notification_bursts_consume_one_slot_and_preserve_errors() {
        let signal = super::ChangeSignal::default();
        assert!(signal.mark(false));
        for _ in 0..10_000 {
            assert!(!signal.mark(false));
        }
        assert!(!signal.mark(true));
        assert!(signal.take_degraded());
        assert!(signal.mark(false));
        assert!(!signal.take_degraded());
    }

    #[test]
    fn index_snapshot_is_independent() {
        let index = FileIndex::default();
        assert_eq!(index.snapshot().len(), 0);
    }

    #[test]
    fn commits_monotonic_generation_and_failure_state() {
        let index = FileIndex::default();
        let ready = index
            .commit(
                0,
                ScanOutcome {
                    entries: Vec::new(),
                    truncated: false,
                    failures: 0,
                },
                WatchStatus::default(),
            )
            .unwrap();
        let failed = index
            .commit(
                0,
                ScanOutcome {
                    entries: Vec::new(),
                    truncated: false,
                    failures: 0,
                },
                WatchStatus {
                    requested: 1,
                    watched: 0,
                    failures: 1,
                },
            )
            .unwrap();

        assert_eq!(ready.generation, 1);
        assert_eq!(failed.generation, 2);
        assert_eq!(failed.health, FileIndexHealth::Error);
        assert_eq!(index.status(), failed);
    }

    #[test]
    fn observer_receives_latest_completed_rebuild() {
        let events = FileIndexEvents::default();
        let event = FileIndexEvent {
            reason: FileIndexRebuildReason::FilesystemChange,
            status: FileIndexStatus {
                generation: 4,
                entry_count: 17,
                ..FileIndexStatus::default()
            },
        };
        events.publish(event);
        let received = Arc::new(Mutex::new(Vec::new()));
        let received_for_observer = Arc::clone(&received);

        let observer: super::FileIndexObserver = Arc::new(move |event| {
            received_for_observer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event);
        });
        events.observe(&observer);

        assert_eq!(
            *received
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [event]
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn watch_root_failure_is_reported_without_discarding_configuration() {
        use super::{WatchOperation, reconcile_watch_roots};

        let root = std::env::temp_dir().join(format!("oksyd-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("still-indexed.txt"), b"content").unwrap();
        let mut watched = Vec::new();

        let status =
            reconcile_watch_roots(&mut watched, std::slice::from_ref(&root), |operation| {
                match operation {
                    WatchOperation::Watch(_) | WatchOperation::Unwatch(_) => false,
                }
            });

        assert_eq!(
            status,
            WatchStatus {
                requested: 1,
                watched: 0,
                failures: 1,
            }
        );
        assert_eq!(watched.len(), 0);
        let index = FileIndex::default();
        let index_status = index
            .commit(0, scan(std::slice::from_ref(&root)), status)
            .unwrap();
        assert_eq!(index_status.health, FileIndexHealth::Degraded);
        assert_eq!(index.snapshot().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn closed_worker_rejects_configuration() {
        let (commands, receiver) = std::sync::mpsc::channel();
        drop(receiver);

        assert!(super::send_configuration(&commands, 1, Vec::new()).is_err());
    }
}
