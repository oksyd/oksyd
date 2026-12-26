//! The desktop reader notifies the UI of changes without passing it rejected
//! content, hashes or clipboard backend errors.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use anyhow::{Context, Result};
use zeroize::Zeroizing;

use super::{
    Capture, ClipboardContent, ClipboardHistory, ClipboardImageData, InitialSelection,
    unix_timestamp,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClipboardEvent {
    Changed,
    Protected,
    TooLarge,
    Unavailable,
    ClearUnconfirmed,
}

pub struct ClipboardWatcher {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl ClipboardWatcher {
    /// Starts the process-local clipboard watcher.
    ///
    /// # Errors
    ///
    /// Returns an error when the watcher thread cannot be created.
    pub fn start(
        history: Arc<ClipboardHistory>,
        on_capture: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        Self::spawn(history, move |poll, expired| {
            if expired || poll == ClipboardPoll::Captured {
                on_capture();
            }
        })
    }

    pub(crate) fn start_with_events(
        history: Arc<ClipboardHistory>,
        on_event: impl Fn(ClipboardEvent) + Send + 'static,
    ) -> Result<Self> {
        let mut notices = Notices::default();
        Self::spawn(history, move |poll, expired| {
            let event = notices.observe(poll);
            if expired && event != Some(ClipboardEvent::Changed) {
                on_event(ClipboardEvent::Changed);
            }
            if let Some(event) = event {
                on_event(event);
            }
        })
    }

    fn spawn(
        history: Arc<ClipboardHistory>,
        mut observed: impl FnMut(ClipboardPoll, bool) + Send + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("oksyd-clipboard-watch".into())
            .spawn(move || {
                let mut clipboard = None;
                let mut create = || arboard::Clipboard::new().ok();
                while !worker_stop.load(Ordering::Acquire) {
                    let expired = history.expire(unix_timestamp());
                    observed(
                        poll_clipboard_once(&history, &mut clipboard, &mut create),
                        expired,
                    );
                    let interval = history.sensitive.poll().unwrap_or_else(|_| {
                        observed(ClipboardPoll::ClearUnconfirmed, false);
                        super::POLL_INTERVAL
                    });
                    thread::park_timeout(interval);
                }
            })
            .context("failed to start the clipboard history watcher")?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }

    /// Wake the existing reader instead of performing clipboard I/O on the
    /// UI thread or waiting for the next regular poll.
    pub(crate) fn refresh(&self) {
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }
}

impl Drop for ClipboardWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

/// Reads the image currently owned by the desktop clipboard.
///
/// # Errors
///
/// Returns an error when the clipboard is unavailable or does not contain a
/// valid, reasonably bounded RGBA image.
pub fn current_image() -> Result<ClipboardImageData> {
    let mut clipboard =
        arboard::Clipboard::new().context("failed to access the system clipboard")?;
    let image = clipboard
        .get_image()
        .context("the clipboard does not contain an image")?;
    ClipboardImageData::from_rgba(image.width, image.height, &image.bytes)
        .ok()
        .context("the clipboard image is empty or too large")
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ReadError {
    Empty,
    Protected,
    TooLarge,
    Retry,
    Disconnected,
}

pub(super) type ClipboardRead<T> = Result<T, ReadError>;

trait ClipboardBackend {
    fn read_text(&mut self) -> ClipboardRead<String>;
    fn read_image(&mut self) -> ClipboardRead<ClipboardImageData>;
}

impl ClipboardBackend for arboard::Clipboard {
    fn read_text(&mut self) -> ClipboardRead<String> {
        self.get_text().map_err(|error| classify_error(&error))
    }

    fn read_image(&mut self) -> ClipboardRead<ClipboardImageData> {
        let image = self.get_image().map_err(|error| classify_error(&error))?;
        ClipboardImageData::from_rgba(image.width, image.height, &image.bytes)
    }
}

fn classify_error(error: &arboard::Error) -> ReadError {
    match error {
        arboard::Error::ContentNotAvailable | arboard::Error::ConversionFailure => ReadError::Empty,
        arboard::Error::Unknown { .. } => ReadError::Disconnected,
        _ => ReadError::Retry,
    }
}

fn read_clipboard(
    clipboard: &mut impl ClipboardBackend,
    record_images: bool,
) -> ClipboardRead<ClipboardContent> {
    match clipboard.read_text() {
        Ok(text) => ClipboardContent::from_text(&Zeroizing::new(text)),
        // Do not fetch pixels to distinguish a disabled image from an empty
        // selection. A rejected text selection must never fall back to pixels.
        Err(ReadError::Empty) if record_images => {
            clipboard.read_image().map(ClipboardContent::Image)
        }
        Err(error) => Err(error),
    }
}

fn selection_matches(
    clipboard: &mut impl ClipboardBackend,
    expected: &[[u8; 32]],
    removed_image: bool,
) -> bool {
    matches!(read_clipboard(clipboard, removed_image),
        Ok(content) if expected.contains(&content.fingerprint()))
}

pub(super) fn clear_matching_selection(expected: Vec<[u8; 32]>, removed_image: bool) {
    // Only the digest crosses the thread boundary. A delayed or failed read
    // must never turn into an unconditional clear of a newer selection.
    let result = thread::Builder::new()
        .name("oksyd-clipboard-clear".into())
        .spawn(move || {
            if let Ok(mut clipboard) = arboard::Clipboard::new()
                && selection_matches(&mut clipboard, &expected, removed_image)
                && clipboard.clear().is_err()
            {
                crate::diagnostics::warn("clipboard", "failed to clear matching selection");
            }
        });
    if result.is_err() {
        crate::diagnostics::warn("clipboard", "failed to start clipboard cleanup");
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ClipboardPoll {
    Disabled,
    Superseded,
    ClearUnconfirmed,
    Retry,
    Empty,
    Unchanged,
    Captured,
    Rejected {
        reason: ClipboardEvent,
        baseline: bool,
    },
}

fn poll_clipboard_once<B: ClipboardBackend>(
    history: &ClipboardHistory,
    clipboard: &mut Option<B>,
    create_clipboard: &mut impl FnMut() -> Option<B>,
) -> ClipboardPoll {
    let Some(revision) = history.observation_revision() else {
        return ClipboardPoll::Disabled;
    };
    if clipboard.is_none() {
        *clipboard = create_clipboard();
    }
    let images = history.read().policy.record_images;
    let check_temporary = history.sensitive.observe();
    let read = clipboard
        .as_mut()
        .ok_or(ReadError::Retry)
        .and_then(|backend| read_clipboard(backend, images));
    check_temporary(&read);
    let error = match read {
        Ok(content) => return history.record(revision, content),
        Err(error) => error,
    };
    if matches!(error, ReadError::Disconnected) {
        clipboard.take();
    }
    let mut entries = history.write();
    if entries.revision != revision {
        return ClipboardPoll::Superseded;
    }
    let baseline = entries.capture == Capture::Baseline;
    let observed = match error {
        ReadError::Retry | ReadError::Disconnected => {
            return if baseline {
                ClipboardPoll::Disabled
            } else {
                ClipboardPoll::Retry
            };
        }
        ReadError::Empty => ClipboardPoll::Empty,
        ReadError::Protected => ClipboardPoll::Rejected {
            reason: ClipboardEvent::Protected,
            baseline,
        },
        ReadError::TooLarge => ClipboardPoll::Rejected {
            reason: ClipboardEvent::TooLarge,
            baseline,
        },
    };
    entries.capture = Capture::Active;
    if entries.storage.restoring() {
        entries.initial_selection = Some(InitialSelection::Empty);
    }
    if entries.last_fingerprint.take().is_some() {
        entries.changed();
    }
    observed
}

// Remember only the category, never a value or fingerprint. Consecutive
// protected copies deliberately produce a single notice.
#[derive(Default)]
struct Notices {
    rejected: Option<ClipboardEvent>,
    failures: u8,
}

impl Notices {
    fn observe(&mut self, poll: ClipboardPoll) -> Option<ClipboardEvent> {
        const FAILURE_THRESHOLD: u8 = 3;
        match poll {
            ClipboardPoll::Disabled => {
                *self = Self::default();
                return None;
            }
            ClipboardPoll::Superseded => return None,
            ClipboardPoll::ClearUnconfirmed => return Some(ClipboardEvent::ClearUnconfirmed),
            ClipboardPoll::Retry => {
                self.failures = self.failures.saturating_add(1);
                return (self.failures == FAILURE_THRESHOLD).then_some(ClipboardEvent::Unavailable);
            }
            _ => {}
        }
        let recovered = std::mem::take(&mut self.failures) >= FAILURE_THRESHOLD;
        if let ClipboardPoll::Rejected { reason, baseline } = poll {
            if self.rejected.replace(reason) != Some(reason) && !baseline {
                return Some(reason);
            }
        } else if self.rejected.take().is_some() || poll == ClipboardPoll::Captured {
            return Some(ClipboardEvent::Changed);
        }
        recovered.then_some(ClipboardEvent::Changed)
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, collections::VecDeque};

    use super::super::{ClipboardPolicy, tests::capture_text};
    use super::*;

    #[derive(Default)]
    struct MockClipboard {
        text_reads: VecDeque<ClipboardRead<String>>,
        image_reads: VecDeque<ClipboardRead<ClipboardImageData>>,
    }

    impl ClipboardBackend for MockClipboard {
        fn read_text(&mut self) -> ClipboardRead<String> {
            self.text_reads.pop_front().unwrap_or(Err(ReadError::Empty))
        }

        fn read_image(&mut self) -> ClipboardRead<ClipboardImageData> {
            self.image_reads
                .pop_front()
                .unwrap_or(Err(ReadError::Empty))
        }
    }

    #[test]
    fn notices_suppress_baselines_and_repeated_categories_without_hashing() {
        let history = ClipboardHistory::default();
        history.configure_with_consent(true, ClipboardPolicy::default(), false);
        let mut notices = Notices::default();
        let mut backend = Some(MockClipboard {
            text_reads: [
                "123456".into(),
                "123456".into(),
                String::new(),
                "654321".into(),
                "654321".into(),
                "123456".into(),
                "a".repeat(super::super::MAX_TEXT_BYTES + 1),
                "a".repeat(super::super::MAX_TEXT_BYTES + 1),
                String::new(),
                "123456".into(),
                "123456".into(),
            ]
            .map(Ok)
            .into(),
            ..MockClipboard::default()
        });
        let mut next =
            || notices.observe(poll_clipboard_once(&history, &mut backend, &mut || None));
        assert_eq!(next(), None);
        assert_eq!(next(), None);
        assert_eq!(next(), Some(ClipboardEvent::Changed));
        assert_eq!(next(), Some(ClipboardEvent::Protected));
        assert_eq!(next(), None);
        assert_eq!(next(), None);
        assert_eq!(next(), Some(ClipboardEvent::TooLarge));
        assert_eq!(next(), None);
        assert_eq!(next(), Some(ClipboardEvent::Changed));
        history.set_paused(true);
        assert_eq!(next(), None);
        history.set_paused(false);
        assert_eq!(next(), None);
        assert_eq!(next(), None);
        assert!(history.summaries().is_empty());
        assert!(history.read().last_fingerprint.is_none());
        assert_eq!(history.fingerprint_computations.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn transient_errors_stay_quiet_and_recovery_clears_the_notice() {
        let mut notices = Notices::default();
        assert_eq!(notices.observe(ClipboardPoll::Empty), None);
        assert_eq!(notices.observe(ClipboardPoll::Retry), None);
        assert_eq!(notices.observe(ClipboardPoll::Unchanged), None);
        assert_eq!(notices.observe(ClipboardPoll::Retry), None);
        assert_eq!(notices.observe(ClipboardPoll::Retry), None);
        assert_eq!(
            notices.observe(ClipboardPoll::Retry),
            Some(ClipboardEvent::Unavailable)
        );
        assert_eq!(notices.observe(ClipboardPoll::Retry), None);
        assert_eq!(
            notices.observe(ClipboardPoll::Unchanged),
            Some(ClipboardEvent::Changed)
        );
        assert_eq!(notices.observe(ClipboardPoll::Unchanged), None);
    }

    #[test]
    fn opt_in_and_resume_skip_the_current_selection_but_keep_previous_items() {
        let history = ClipboardHistory::default();
        history.configure_with_consent(true, ClipboardPolicy::default(), false);
        let mut clipboard = Some(MockClipboard {
            text_reads: [
                "Before opting in",
                "Before opting in",
                "First",
                "During pause",
                "During pause",
                "Second",
            ]
            .map(|text| Ok(text.to_string()))
            .into(),
            ..MockClipboard::default()
        });
        let mut poll = || poll_clipboard_once(&history, &mut clipboard, &mut || None);
        assert_eq!(poll(), ClipboardPoll::Unchanged);
        assert_eq!(poll(), ClipboardPoll::Unchanged);
        assert_eq!(poll(), ClipboardPoll::Captured);
        let stale = history.observation_revision().unwrap();
        history.set_paused(true);
        assert_eq!(poll(), ClipboardPoll::Disabled);
        assert_eq!(history.summaries()[0].title, "First");
        history.set_paused(false);
        assert_eq!(
            history.record(stale, ClipboardContent::from_text("stale").unwrap()),
            ClipboardPoll::Superseded
        );
        assert_eq!(poll(), ClipboardPoll::Unchanged);
        history.set_paused(false);
        assert_eq!(poll(), ClipboardPoll::Unchanged);
        assert_eq!(poll(), ClipboardPoll::Captured);
        let items = history.summaries();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Second");
        assert_eq!(items[1].title, "First");
    }

    #[test]
    fn image_opt_out_does_not_read_pixels_and_reenable_skips_existing_image() {
        let history = ClipboardHistory::default();
        let mut policy = ClipboardPolicy::default();
        policy.record_images = false;
        history.configure(true, policy);
        let image = ClipboardImageData::from_rgba(1, 1, &[5, 6, 7, 255]).unwrap();
        let other = ClipboardImageData::from_rgba(1, 1, &[8, 9, 10, 255]).unwrap();
        let mut clipboard = Some(MockClipboard {
            image_reads: VecDeque::from([Ok(image), Ok(other)]),
            ..MockClipboard::default()
        });
        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut || None),
            ClipboardPoll::Empty
        );
        assert_eq!(clipboard.as_ref().unwrap().image_reads.len(), 2);
        policy.record_images = true;
        history.configure_with_consent(true, policy, false);
        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut || None),
            ClipboardPoll::Unchanged
        );
        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut || None),
            ClipboardPoll::Captured
        );
        assert_eq!(history.summaries().len(), 1);
    }

    #[test]
    fn optional_system_cleanup_matches_only_removed_content() {
        let text = ClipboardContent::from_text("Removed item").unwrap();
        let image = ClipboardImageData::from_rgba(1, 1, &[1, 2, 3, 255]).unwrap();
        let expected = [
            text.fingerprint(),
            ClipboardContent::Image(image.clone()).fingerprint(),
        ];
        let mut clipboard = MockClipboard {
            text_reads: VecDeque::from([
                Ok("Newer item".into()),
                Err(ReadError::Retry),
                Ok("Removed item".into()),
            ]),
            image_reads: VecDeque::from([Ok(image)]),
        };
        assert!(!super::selection_matches(&mut clipboard, &expected, true));
        assert!(!super::selection_matches(&mut clipboard, &expected, true));
        assert!(super::selection_matches(&mut clipboard, &expected, true));
        assert!(!super::selection_matches(
            &mut clipboard,
            &expected[..1],
            false
        ));
        assert!(super::selection_matches(&mut clipboard, &expected, true));
    }

    #[test]
    fn empty_clipboard_during_unlock_does_not_defer_the_next_copy() {
        let history = ClipboardHistory::default();
        let mut policy = ClipboardPolicy::default();
        policy.persistent = true;
        history.configure(true, policy);
        let mut clipboard = Some(MockClipboard::default());
        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut || None),
            ClipboardPoll::Empty
        );
        history.clear_recent(Some(3_600), false, false);
        capture_text(&history, "First new copy");
        assert_eq!(history.summaries()[0].title, "First new copy");
    }

    #[test]
    fn token_copy_skips_history_and_never_falls_back_to_an_image() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Prior note");
        let mut backend = Some(MockClipboard {
            text_reads: [
                format!(
                    "notes before\nhttps://user:ghp_{}@github.com/example/repo",
                    "A".repeat(36)
                ),
                format!("github_pat_{}_{}", "B".repeat(22), "C".repeat(59)),
                "Following note".to_owned(),
            ]
            .map(Ok)
            .into(),
            image_reads: VecDeque::from([Err(ReadError::Empty)]),
        });
        for _ in 0..2 {
            assert_eq!(
                poll_clipboard_once(&history, &mut backend, &mut || None),
                ClipboardPoll::Rejected {
                    reason: ClipboardEvent::Protected,
                    baseline: false
                }
            );
            assert_eq!(history.summaries().len(), 1);
            assert!(history.search("github").is_empty());
            assert!(history.read().last_fingerprint.is_none());
        }
        assert_eq!(backend.as_ref().unwrap().image_reads.len(), 1);
        assert_eq!(
            poll_clipboard_once(&history, &mut backend, &mut || None),
            ClipboardPoll::Captured
        );
        assert_eq!(history.summaries()[0].title, "Following note");
    }

    #[test]
    fn unchanged_text_poll_preserves_original_capture() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let mut clipboard = Some(MockClipboard {
            text_reads: VecDeque::from([
                Ok("first".to_owned()),
                Ok("first".to_owned()),
                Ok("second".to_owned()),
            ]),
            image_reads: VecDeque::new(),
        });

        let mut no_replacement = || None::<MockClipboard>;

        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut no_replacement,),
            ClipboardPoll::Captured
        );
        let original_id = history.summaries()[0].id;
        let captured_at = super::unix_timestamp().saturating_sub(60);
        history.write().items[0].captured_at = captured_at;
        let fingerprints = history.fingerprint_computations.load(Ordering::Relaxed);

        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut no_replacement,),
            ClipboardPoll::Unchanged
        );
        let summaries = history.summaries();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, original_id);
        assert_eq!(summaries[0].captured_at, captured_at);
        assert_eq!(
            history.fingerprint_computations.load(Ordering::Relaxed),
            fingerprints
        );

        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut no_replacement,),
            ClipboardPoll::Captured
        );
        let summaries = history.summaries();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].title, "second");
    }

    #[test]
    fn unchanged_image_poll_does_not_hash_pixels_again() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let bytes: Arc<[u8]> = Arc::from(vec![0x5a; 1024 * 1024 * 4]);
        let image = ClipboardImageData {
            width: 1024,
            height: 1024,
            bytes: Arc::clone(&bytes),
        };
        let mut changed_bytes = bytes.to_vec();
        let last_index = changed_bytes.len() - 1;
        changed_bytes[last_index] ^= 0xff;
        let changed_image = ClipboardImageData {
            width: 1024,
            height: 1024,
            bytes: Arc::from(changed_bytes),
        };
        let mut clipboard = Some(MockClipboard {
            text_reads: VecDeque::from([
                Err(ReadError::Empty),
                Err(ReadError::Empty),
                Err(ReadError::Empty),
            ]),
            image_reads: VecDeque::from([Ok(image.clone()), Ok(image), Ok(changed_image)]),
        });

        let mut no_replacement = || None::<MockClipboard>;

        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut no_replacement,),
            ClipboardPoll::Captured
        );
        assert_eq!(history.fingerprint_computations.load(Ordering::Relaxed), 1);
        let captured_at = super::unix_timestamp().saturating_sub(60);
        history.write().items[0].captured_at = captured_at;

        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut no_replacement,),
            ClipboardPoll::Unchanged
        );
        assert_eq!(history.fingerprint_computations.load(Ordering::Relaxed), 1);
        assert_eq!(history.summaries()[0].captured_at, captured_at);

        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut no_replacement,),
            ClipboardPoll::Captured
        );
        assert_eq!(history.fingerprint_computations.load(Ordering::Relaxed), 2);
        assert_eq!(history.summaries().len(), 2);
    }

    #[test]
    fn disconnected_backend_is_reinitialized_on_the_next_poll() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let mut available_backends = VecDeque::from([
            MockClipboard {
                text_reads: VecDeque::from([Err(ReadError::Disconnected)]),
                image_reads: VecDeque::new(),
            },
            MockClipboard {
                text_reads: VecDeque::from([Ok("after reconnect".to_owned())]),
                image_reads: VecDeque::new(),
            },
        ]);
        let creations = Cell::new(0_u8);
        let mut create_clipboard = || {
            creations.set(creations.get() + 1);
            available_backends.pop_front()
        };
        let mut clipboard = None;

        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut create_clipboard,),
            ClipboardPoll::Retry
        );
        assert!(clipboard.is_none());
        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut create_clipboard,),
            ClipboardPoll::Captured
        );
        assert_eq!(creations.get(), 2);
        assert_eq!(history.summaries()[0].title, "after reconnect");
    }
}
