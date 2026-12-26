//! Only successful writes replace a cleanup request. Serialize clipboard I/O
//! separately so a slow desktop never blocks the UI countdown or cancellation.
use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use zeroize::Zeroizing;

use super::{
    ClipboardContent, ClipboardHistory, MAX_TEXT_BYTES, POLL_INTERVAL,
    watcher::{ClipboardRead, ReadError},
};
use crate::worker::RecoverLock;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Source {
    Code,
    History,
}

struct PendingClear {
    deadline: Instant,
    immediate: AtomicBool,
    source: Source,
    digest: Zeroizing<[u8; 32]>,
}

/// A countdown can be displayed after another copy has replaced it. A weak
/// reference identifies the displayed request without retaining its digest.
pub(crate) struct TemporaryCopy {
    request: Weak<PendingClear>,
    pub(crate) remaining: Duration,
}

impl PendingClear {
    fn matches(&self, text: &str) -> bool {
        text.len() <= MAX_TEXT_BYTES && ClipboardContent::text_fingerprint(text) == *self.digest
    }
}

#[derive(Default)]
pub(super) struct SensitiveClipboard {
    io: Mutex<()>,
    pending: Mutex<Option<Arc<PendingClear>>>,
}

impl ClipboardHistory {
    pub(crate) fn copy_code(
        &self,
        code: &str,
        clear_after: Option<Duration>,
        is_current: impl FnOnce() -> bool,
    ) -> Result<()> {
        let mut clipboard =
            arboard::Clipboard::new().context("failed to access the system clipboard")?;
        let plan = clear_after.map(|delay| (Source::Code, delay, code));
        self.sensitive.write(plan, || {
            if !is_current() {
                return Ok(false);
            }
            clipboard
                .set_text(code)
                .context("failed to write to the system clipboard")?;
            Ok(true)
        })
    }

    pub(crate) fn write_history_text(
        &self,
        clipboard: &mut arboard::Clipboard,
        text: &str,
        clear_after: Option<Duration>,
    ) -> Result<()> {
        ensure!(text.len() <= MAX_TEXT_BYTES, "clipboard text is too large");
        let plan = clear_after.map(|delay| (Source::History, delay, text));
        self.sensitive.write(plan, || {
            clipboard
                .set_text(text)
                .context("failed to restore clipboard text")?;
            Ok(true)
        })
    }

    pub(crate) fn temporary_copy(&self) -> Option<TemporaryCopy> {
        let request = self.sensitive.temporary()?;
        if request.immediate.load(Ordering::Relaxed) {
            return None;
        }
        Some(TemporaryCopy {
            request: Arc::downgrade(&request),
            remaining: request.deadline.saturating_duration_since(Instant::now()),
        })
    }

    pub(crate) fn cancel_temporary(&self, displayed: &TemporaryCopy) -> bool {
        let mut pending = self.sensitive.pending.lock_recover();
        pending
            .take_if(|request| {
                displayed.request.ptr_eq(&Arc::downgrade(request))
                    && !request.immediate.load(Ordering::Relaxed)
            })
            .is_some()
    }

    /// Only advance this deadline. The watcher still owns the read, exact
    /// text comparison and single clear attempt, including any error notice.
    pub(crate) fn clear_temporary_now(&self, displayed: &TemporaryCopy) -> bool {
        let pending = self.sensitive.pending.lock_recover();
        pending.as_ref().is_some_and(|request| {
            displayed.request.ptr_eq(&Arc::downgrade(request))
                && !request.immediate.swap(true, Ordering::Relaxed)
        })
    }
}

impl SensitiveClipboard {
    fn temporary(&self) -> Option<Arc<PendingClear>> {
        self.pending
            .lock_recover()
            .as_ref()
            .filter(|request| request.source == Source::History)
            .cloned()
    }

    fn take(&self, request: &Arc<PendingClear>) -> bool {
        self.pending
            .lock_recover()
            .take_if(|pending| Arc::ptr_eq(pending, request))
            .is_some()
    }

    pub(super) fn replace(&self, send: impl FnOnce() -> Result<()>) -> Result<()> {
        self.write(None, || send().map(|()| true))
    }

    fn write(
        &self,
        plan: Option<(Source, Duration, &str)>,
        send: impl FnOnce() -> Result<bool>,
    ) -> Result<()> {
        let _io = self.io.lock_recover();
        if send()? {
            let pending = plan.map(|(source, delay, text)| {
                Arc::new(PendingClear {
                    source,
                    immediate: AtomicBool::new(false),
                    deadline: Instant::now() + delay,
                    digest: Zeroizing::new(ClipboardContent::text_fingerprint(text)),
                })
            });
            *self.pending.lock_recover() = pending;
        }
        Ok(())
    }

    /// Use only a read the watcher would already make. A newer copy, even
    /// with identical text, owns a separate request and cannot be cancelled.
    pub(super) fn observe(&self) -> impl FnOnce(&ClipboardRead<ClipboardContent>) + '_ {
        let request = self.temporary();
        move |read| {
            let Some(request) = request else { return };
            match read {
                Ok(ClipboardContent::Text(text)) if request.matches(text) => return,
                Err(ReadError::Retry | ReadError::Disconnected) => return,
                _ => {}
            }
            self.take(&request);
        }
    }

    pub(super) fn poll(&self) -> Result<Duration> {
        self.expire(Instant::now(), || {
            let mut clipboard = arboard::Clipboard::new()?;
            let text = match clipboard.get_text() {
                Ok(text) => text,
                Err(arboard::Error::ContentNotAvailable) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            Ok(Some((text, move || Ok(clipboard.clear()?))))
        })
    }

    fn expire<C: FnOnce() -> Result<()>>(
        &self,
        now: Instant,
        read: impl FnOnce() -> Result<Option<(String, C)>>,
    ) -> Result<Duration> {
        let _io = self.io.lock_recover();
        let Some(request) = self.pending.lock_recover().clone() else {
            return Ok(POLL_INTERVAL);
        };
        if now < request.deadline && !request.immediate.load(Ordering::Relaxed) {
            return Ok(POLL_INTERVAL.min(request.deadline - now));
        }
        let matches = read().map(|selection| {
            selection
                .and_then(|(text, clear)| request.matches(&Zeroizing::new(text)).then_some(clear))
        });
        // Cancellation can arrive while the desktop is supplying the text.
        // Consume once even on read failure. Never retry against a later copy.
        if self.take(&request) {
            let result = matches.and_then(|clear| clear.map_or(Ok(()), |clear| clear()));
            if request.source == Source::History {
                result?;
            }
        }
        Ok(POLL_INTERVAL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn copy(clipboard: &SensitiveClipboard, source: Source, delay: Duration, text: &str) {
        clipboard
            .write(Some((source, delay, text)), || Ok(true))
            .unwrap();
    }

    fn expire(clipboard: &SensitiveClipboard, now: Instant, current: Option<&str>) -> bool {
        let cleared = Cell::new(false);
        clipboard
            .expire(now, || {
                Ok(current.map(|text| {
                    (text.to_owned(), || {
                        cleared.set(true);
                        Ok(())
                    })
                }))
            })
            .unwrap();
        cleared.get()
    }

    #[test]
    fn repeated_code_has_one_deadline_and_history_controls_do_not_touch_it() {
        let history = ClipboardHistory::default();
        let clipboard = &history.sensitive;
        copy(clipboard, Source::Code, Duration::ZERO, "123456");
        copy(clipboard, Source::Code, Duration::from_secs(60), "123456");
        assert!(history.temporary_copy().is_none());
        clipboard
            .expire::<fn() -> Result<()>>(Instant::now(), || panic!("early read"))
            .unwrap();
        let due = Instant::now() + Duration::from_secs(61);
        assert!(expire(clipboard, due, Some("123456")));
        assert!(!expire(clipboard, due, Some("123456")));
    }

    #[test]
    fn cancelled_or_failed_writes_keep_the_previous_request_until_a_successful_copy() {
        let clipboard = SensitiveClipboard::default();
        for source in [Source::Code, Source::History] {
            copy(&clipboard, source, Duration::ZERO, "note");
            clipboard.write(None, || Ok(false)).unwrap();
            assert!(clipboard.replace(|| anyhow::bail!("write failed")).is_err());
            assert!(expire(&clipboard, Instant::now(), Some("note")));
            copy(&clipboard, source, Duration::ZERO, "note");
            clipboard.replace(|| Ok(())).unwrap();
            assert!(!expire(&clipboard, Instant::now(), Some("note")));
        }
    }

    #[test]
    fn expiry_requires_the_exact_text_and_never_retries_a_failed_read() {
        let clipboard = SensitiveClipboard::default();
        let largest = "a".repeat(MAX_TEXT_BYTES);
        let oversized = format!("{largest}b");
        for current in [None, Some("different"), Some(oversized.as_str())] {
            copy(&clipboard, Source::History, Duration::ZERO, &largest);
            assert!(!expire(&clipboard, Instant::now(), current));
            assert!(!expire(&clipboard, Instant::now(), Some(&largest)));
        }
        copy(&clipboard, Source::History, Duration::ZERO, &largest);
        assert!(expire(&clipboard, Instant::now(), Some(&largest)));
    }

    #[test]
    fn observation_of_a_different_selection_invalidates_only_the_matching_request() {
        let history = ClipboardHistory::default();
        let clipboard = &history.sensitive;
        for changed in [
            Ok(ClipboardContent::Text("another note".into())),
            Err(ReadError::Protected),
            Err(ReadError::TooLarge),
            Err(ReadError::Empty),
        ] {
            copy(clipboard, Source::History, Duration::ZERO, "note");
            let stale = clipboard.observe();
            copy(clipboard, Source::History, Duration::ZERO, "note");
            stale(&changed);
            clipboard.observe()(&Err(ReadError::Retry));
            clipboard.observe()(&Ok(ClipboardContent::Text("note".into())));
            assert!(history.temporary_copy().is_some());
            clipboard.observe()(&changed);
            assert!(history.temporary_copy().is_none());
            assert!(!expire(clipboard, Instant::now(), Some("note")));
        }
    }

    #[test]
    fn immediate_clear_uses_one_matching_read_and_retires_all_countdown_actions() {
        let history = ClipboardHistory::default();
        let clipboard = &history.sensitive;
        let delay = Duration::from_secs(60);
        for current in [None, Some("other"), Some("note")] {
            copy(clipboard, Source::History, delay, "note");
            let displayed = history.temporary_copy().unwrap();
            assert!(history.clear_temporary_now(&displayed));
            assert!(history.temporary_copy().is_none());
            assert!(!history.clear_temporary_now(&displayed));
            assert!(!history.cancel_temporary(&displayed));
            assert_eq!(
                expire(clipboard, Instant::now(), current),
                current == Some("note")
            );
            assert!(!expire(clipboard, Instant::now() + delay, Some("note")));
        }
    }

    #[test]
    fn stale_countdown_actions_cannot_change_a_replacement_even_for_identical_text() {
        let history = ClipboardHistory::default();
        let clipboard = &history.sensitive;
        let delay = Duration::from_secs(60);
        for replacement in [Source::History, Source::Code] {
            copy(clipboard, Source::History, delay, "note");
            let displayed = history.temporary_copy().unwrap();
            let observing = clipboard.observe();
            copy(clipboard, replacement, delay, "note");
            assert!(!history.clear_temporary_now(&displayed));
            assert!(!history.cancel_temporary(&displayed));
            observing(&Err(ReadError::Empty));
            assert!(!expire(clipboard, Instant::now(), Some("note")));
            assert!(expire(clipboard, Instant::now() + delay, Some("note")));
        }
    }

    #[test]
    fn immediate_clear_is_superseded_by_a_copy_before_the_watcher_wakes() {
        let history = ClipboardHistory::default();
        let clipboard = &history.sensitive;
        let delay = Duration::from_secs(60);
        copy(clipboard, Source::History, delay, "note");
        let displayed = history.temporary_copy().unwrap();
        assert!(history.clear_temporary_now(&displayed));
        copy(clipboard, Source::History, delay, "note");
        assert!(!expire(clipboard, Instant::now(), Some("note")));
        assert!(history.cancel_temporary(&history.temporary_copy().unwrap()));
        assert!(!expire(clipboard, Instant::now() + delay, Some("note")));
    }

    #[test]
    fn failed_temporary_clear_reports_once_without_retrying_the_next_selection() {
        let history = ClipboardHistory::default();
        let clipboard = &history.sensitive;
        let delay = Duration::from_secs(60);
        for fail_read in [true, false] {
            copy(clipboard, Source::History, delay, "note");
            assert!(history.clear_temporary_now(&history.temporary_copy().unwrap()));
            let result = clipboard.expire(Instant::now(), || {
                ensure!(!fail_read, "unavailable");
                Ok(Some(("note".to_owned(), || {
                    anyhow::bail!("failed to clear")
                })))
            });
            assert!(result.is_err());
            assert!(!expire(clipboard, Instant::now() + delay, Some("note")));
        }
    }

    #[test]
    fn cancellation_remains_available_during_a_slow_read() {
        let history = ClipboardHistory::default();
        let clipboard = &history.sensitive;
        copy(clipboard, Source::History, Duration::from_secs(60), "note");
        let displayed = history.temporary_copy().unwrap();
        let due = Instant::now() + Duration::from_secs(61);
        clipboard
            .expire(due, || {
                assert!(history.temporary_copy().is_some());
                assert!(history.cancel_temporary(&displayed));
                Ok(Some(("note".to_owned(), || {
                    panic!("cancelled during read")
                })))
            })
            .unwrap();
        assert!(!history.cancel_temporary(&displayed));
    }
}
