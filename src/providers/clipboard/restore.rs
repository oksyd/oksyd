//! Restoring an item changes the desktop selection without submitting a
//! new capture, modifying its retention clock or granting storage consent.
use std::{borrow::Cow, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};

use super::{Capture, ClipboardContent, ClipboardHistory, Entries};
use crate::worker::RecoverLock;

impl ClipboardHistory {
    pub(crate) fn restore(&self, id: u64) -> Result<Option<Arc<str>>> {
        self.restore_item(id, None)
    }

    pub(crate) fn restore_with_timeout(
        &self,
        id: u64,
        delay: Duration,
    ) -> Result<Option<Arc<str>>> {
        self.restore_item(id, Some(delay))
    }

    fn restore_item(&self, id: u64, delay: Option<Duration>) -> Result<Option<Arc<str>>> {
        self.restore_to(id, delay, |content| match content {
            ClipboardContent::Text(text) => self.write_text(text, delay),
            ClipboardContent::Image(image) => {
                let mut clipboard =
                    arboard::Clipboard::new().context("failed to access the system clipboard")?;
                self.sensitive.replace(|| {
                    clipboard
                        .set_image(arboard::ImageData {
                            width: image.width,
                            height: image.height,
                            bytes: Cow::Borrowed(&image.bytes),
                        })
                        .context("failed to restore clipboard image")
                })
            }
        })
    }

    fn restore_to(
        &self,
        id: u64,
        delay: Option<Duration>,
        send: impl FnOnce(&ClipboardContent) -> Result<()>,
    ) -> Result<Option<Arc<str>>> {
        let content = self.write_selection(
            |entries| {
                let item = entries
                    .items
                    .iter()
                    .find(|item| item.id == id)
                    .context("the clipboard history item no longer exists")?;
                ensure!(
                    delay.is_none() || matches!(item.content, ClipboardContent::Text(_)),
                    "only text can be copied temporarily"
                );
                Ok((item.content.clone(), item.fingerprint))
            },
            send,
        )?;
        Ok(match content {
            ClipboardContent::Text(text) => Some(text),
            ClipboardContent::Image(_) => None,
        })
    }

    pub(super) fn write_text(&self, text: &str, delay: Option<Duration>) -> Result<()> {
        let mut clipboard =
            arboard::Clipboard::new().context("failed to access the system clipboard")?;
        self.write_history_text(&mut clipboard, text, delay)
    }

    /// Derived text is checked before waiting on the desktop. Its immutable
    /// source may have expired or been removed by the time we get the lock.
    pub(super) fn write_derived_to(
        &self,
        id: u64,
        text: &str,
        send: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        let fingerprint = ClipboardContent::text_fingerprint(text);
        self.write_selection(
            |entries| {
                ensure!(
                    entries.items.iter().any(|item| item.id == id),
                    "clipboard text is no longer available"
                );
                Ok((text, fingerprint))
            },
            |&value| send(value),
        )?;
        Ok(())
    }

    pub(super) fn write_selection<T>(
        &self,
        select: impl FnOnce(&Entries) -> Result<(T, [u8; 32])>,
        send: impl FnOnce(&T) -> Result<()>,
    ) -> Result<T> {
        // Serialize desktop writes, but never hold the history lock across I/O.
        let _gate = self.restoring_item.lock_recover();
        let (content, fingerprint) = {
            let mut entries = self.write();
            let selected = select(&entries)?;
            // A read that started earlier might already see the new selection.
            entries.revision = entries.revision.wrapping_add(1);
            selected
        };
        send(&content)?;
        let mut entries = self.write();
        if entries.enabled && entries.capture == Capture::Active {
            entries.initial_selection = None;
            entries.last_fingerprint = Some(fingerprint);
        }
        Ok(content)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ClipboardImageData, ClipboardPolicy, ClipboardPoll, tests::capture_text};
    use super::*;
    use std::sync::atomic::Ordering;

    fn observe(history: &ClipboardHistory, content: ClipboardContent) -> ClipboardPoll {
        history.record(history.observation_revision().unwrap(), content)
    }

    #[test]
    fn restoring_an_old_note_never_reorders_renews_or_authorizes_it() {
        for delay in [None, Some(Duration::from_secs(30))] {
            let history = ClipboardHistory::default();
            history.set_enabled(true);
            capture_text(&history, "Session note");
            history.write().items[0].captured_at -= 120;
            let note = history.summaries()[0].clone();
            capture_text(&history, "Later");
            let mut policy = ClipboardPolicy::default();
            policy.persistent = true;
            history.configure_with_consent(true, policy, false);
            let stale = history.observation_revision().unwrap();
            let restored = history
                .restore_to(note.id, delay, |content| {
                    assert!(history.observation_revision().is_none());
                    assert_eq!(
                        history.record(stale, content.clone()),
                        ClipboardPoll::Superseded
                    );
                    Ok(())
                })
                .unwrap()
                .unwrap();
            assert_eq!(&*restored, "Session note");
            let content = ClipboardContent::Text(restored);
            assert_eq!(
                history.record(stale, content.clone()),
                ClipboardPoll::Superseded
            );
            for _ in 0..2 {
                assert_eq!(observe(&history, content.clone()), ClipboardPoll::Unchanged);
            }
            let rows = history.summaries();
            assert_eq!(rows[0].title, "Later");
            assert_eq!(rows[1].id, note.id);
            assert_eq!(rows[1].captured_at, note.captured_at);
            assert!(!rows[1].can_save);

            // A real change followed by a new copy is eligible again.
            capture_text(&history, "Later");
            assert_eq!(observe(&history, content), ClipboardPoll::Captured);
            let rows = history.summaries();
            assert_eq!(rows[0].id, note.id);
            assert!(rows[0].can_save);
        }
    }

    #[test]
    fn failed_restore_keeps_the_previous_duplicate_guard() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Requested");
        let id = history.summaries()[0].id;
        capture_text(&history, "Current");
        assert!(
            history
                .restore_to(id, None, |_| anyhow::bail!("busy"))
                .is_err()
        );
        assert_eq!(
            observe(&history, ClipboardContent::from_text("Current").unwrap()),
            ClipboardPoll::Unchanged
        );
        capture_text(&history, "Requested");
    }

    #[test]
    fn restored_images_keep_their_position_and_cannot_be_timed() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let image =
            ClipboardContent::Image(ClipboardImageData::from_rgba(1, 1, &[1, 2, 3, 255]).unwrap());
        assert_eq!(observe(&history, image.clone()), ClipboardPoll::Captured);
        let id = history.summaries()[0].id;
        capture_text(&history, "Later");
        assert!(
            history
                .restore_to(id, Some(Duration::from_secs(30)), |_| panic!(
                    "timed image write"
                ))
                .is_err()
        );
        assert!(
            history
                .restore_to(id, None, |content| {
                    assert!(*content == image);
                    Ok(())
                })
                .unwrap()
                .is_none()
        );
        let hashes = history.fingerprint_computations.load(Ordering::Relaxed);
        assert_eq!(observe(&history, image.clone()), ClipboardPoll::Unchanged);
        assert_eq!(
            history.fingerprint_computations.load(Ordering::Relaxed),
            hashes
        );
        assert_eq!(history.summaries()[1].id, id);
        history.remove(id);
        assert_eq!(observe(&history, image), ClipboardPoll::Unchanged);
        assert_eq!(history.summaries().len(), 1);
    }

    #[test]
    fn a_pause_during_a_restore_still_skips_the_resume_selection() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "First");
        let id = history.summaries()[0].id;
        history
            .restore_to(id, None, |_| {
                history.set_paused(true);
                Ok(())
            })
            .unwrap();
        assert!(history.observation_revision().is_none());
        assert!(history.read().last_fingerprint.is_none());
        history.set_paused(false);
        assert_eq!(
            observe(
                &history,
                ClipboardContent::from_text("During pause").unwrap()
            ),
            ClipboardPoll::Unchanged
        );
        capture_text(&history, "After resume");
        assert_eq!(history.summaries().len(), 2);
    }
}
