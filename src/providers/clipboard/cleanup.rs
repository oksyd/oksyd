//! Preview and commit a cleanup against the same loaded entries. Neither
//! clipboard payloads nor their fingerprints are exposed to the dialog.
use std::{fmt::Write, sync::RwLockWriteGuard};

use anyhow::Result;

use super::{
    ClipboardContent, ClipboardHistory, ClipboardItem, Entries, InitialSelection, policy_retention,
    unix_timestamp, watcher::clear_matching_selection,
};
use crate::i18n::ClipboardClear;

#[derive(Default)]
pub(crate) struct ClearPreview {
    pub(crate) texts: usize,
    pub(crate) images: usize,
    pub(crate) pins: usize,
    pub(crate) identity: String,
    pub(crate) captured_at: Option<u64>,
    pub(crate) awaiting_restore: bool,
}

impl ClearPreview {
    fn add(&mut self, item: &ClipboardItem, include_pins: bool) {
        let remove = !item.pinned || include_pins;
        let _ = write!(
            self.identity,
            "{}@{}-{}-{}{},",
            item.id,
            item.label_version,
            item.captured_at,
            u8::from(item.pinned),
            u8::from(remove)
        );
        self.pins += usize::from(item.pinned);
        if remove {
            match item.content {
                ClipboardContent::Text(_) => self.texts += 1,
                ClipboardContent::Image(_) => self.images += 1,
            }
        }
    }

    fn selected(entries: &Entries, ids: &[u64]) -> Self {
        if ids.is_empty() || ids.len() > entries.items.len() {
            return Self::default();
        }
        // Unlock can merge an unseen saved copy into a session item without
        // changing its ID. Require fresh consent even if its pin didn't change.
        let awaiting_restore = entries.storage.awaiting_restore();
        let mut result = Self {
            awaiting_restore,
            identity: if awaiting_restore {
                "session/"
            } else {
                "loaded/"
            }
            .into(),
            ..Self::default()
        };
        let mut keep = policy_retention(entries.policy, unix_timestamp());
        for item in &entries.items {
            if keep(item) && ids.contains(&item.id) {
                result.add(item, false);
                if ids.len() == 1 {
                    result.captured_at = Some(item.captured_at);
                }
            }
        }
        // Missing, duplicate or expired IDs invalidate the entire selection.
        if result.texts + result.images + result.pins != ids.len() {
            return Self::default();
        }
        result
    }
}

#[derive(Clone, Copy)]
struct Scope {
    since: u64,
    all: bool,
    pins: bool,
}

impl Scope {
    fn new(seconds: Option<u64>, pins: bool, now: u64) -> Self {
        Self {
            since: seconds.map_or(0, |n| now.saturating_sub(n)),
            all: seconds.is_none(),
            pins,
        }
    }

    fn preview(self, entries: &Entries) -> ClearPreview {
        let mut result = ClearPreview::default();
        for item in &entries.items {
            if item.captured_at >= self.since {
                result.add(item, self.pins);
            }
        }
        result
    }

    fn remove(
        self,
        mut entries: RwLockWriteGuard<'_, Entries>,
        clear_system: bool,
        pending: Option<ClipboardClear>,
    ) {
        entries.revision = entries.revision.wrapping_add(1);
        if let Some(InitialSelection::Fingerprint(held)) = entries.initial_selection {
            entries.initial_selection = None;
            entries.last_fingerprint = Some(held);
        }
        let mut removed = Vec::new();
        let mut removed_image = false;
        entries.items.retain(|item| {
            if item.captured_at >= self.since && (self.pins || !item.pinned) {
                if clear_system {
                    removed.push(item.fingerprint);
                    removed_image |= matches!(item.content, ClipboardContent::Image(_));
                }
                false
            } else {
                true
            }
        });
        if self.all && self.pins {
            entries.clear_storage();
        } else {
            entries.clear_recent_storage(self.since, self.pins, pending);
        }
        drop(entries);
        if !removed.is_empty() {
            clear_matching_selection(removed, removed_image);
        }
    }
}

impl ClipboardHistory {
    pub(crate) fn preview_removal(&self, ids: &[u64]) -> ClearPreview {
        ClearPreview::selected(&self.read(), ids)
    }

    /// Remove only loaded rows, never a time range or the desktop selection.
    pub(crate) fn remove_reviewed(&self, ids: &[u64], expected: &str) -> bool {
        let mut entries = self.write();
        let actual = ClearPreview::selected(&entries, ids);
        if actual.texts + actual.images == 0 || actual.identity != expected {
            return false;
        }
        entries.revision = entries.revision.wrapping_add(1);
        entries
            .items
            .retain(|item| item.pinned || !ids.contains(&item.id));
        // Do not journal by fingerprint. A matching unloaded item, including
        // a pin, was never part of the reviewed selection.
        entries.changed();
        true
    }

    pub(crate) fn preview_clear(&self, seconds: Option<u64>, pins: bool) -> ClearPreview {
        Scope::new(seconds, pins, unix_timestamp()).preview(&self.read())
    }

    /// Only journal a range after the final comparison succeeds. Use the
    /// same instant for the pending archive request and the in-memory pass.
    pub(crate) fn clear_reviewed(
        &self,
        seconds: Option<u64>,
        pins: bool,
        system: bool,
        expected: &str,
        persist: impl FnOnce(u64) -> Result<Option<ClipboardClear>>,
    ) -> Result<bool> {
        let entries = self.write();
        let now = unix_timestamp();
        let scope = Scope::new(seconds, pins, now);
        if scope.preview(&entries).identity != expected {
            return Ok(false);
        }
        let pending = persist(now)?;
        scope.remove(entries, system, pending);
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) fn count_recent(&self, seconds: Option<u64>, pins: bool) -> usize {
        let preview = self.preview_clear(seconds, pins);
        preview.texts + preview.images
    }

    pub(super) fn clear_recent(&self, seconds: Option<u64>, pins: bool, system: bool) {
        Scope::new(seconds, pins, unix_timestamp()).remove(self.write(), system, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::clipboard::{ClipboardImageData, ClipboardPoll, tests::capture_text};

    #[test]
    fn reviewed_rows_preserve_pins_other_items_and_the_current_selection() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Unrelated");
        capture_text(&history, "Protected");
        let pin = history.summaries()[0].id;
        history.toggle_pin(pin);
        history.record(
            history.observation_revision().unwrap(),
            ClipboardContent::Image(ClipboardImageData::from_rgba(1, 1, &[1, 2, 3, 255]).unwrap()),
        );
        capture_text(&history, "Selected");
        let rows = history.summaries();
        let ids = [pin, rows[0].id, rows[1].id];
        let review = history.preview_removal(&ids);
        assert_eq!((review.texts, review.images, review.pins), (1, 1, 1));
        assert!(!review.identity.contains("Selected"));
        assert!(!history.remove_reviewed(&[pin], &history.preview_removal(&[pin]).identity));
        let revision = history.observation_revision().unwrap();
        assert!(history.remove_reviewed(&ids, &review.identity));
        assert_ne!(history.observation_revision(), Some(revision));
        assert_eq!(
            history.record(
                history.observation_revision().unwrap(),
                ClipboardContent::from_text("Selected").unwrap(),
            ),
            ClipboardPoll::Unchanged
        );
        let remaining = history.summaries();
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].id, pin);
        assert_eq!(remaining[1].title, "Unrelated");
    }

    #[test]
    fn invalid_or_stale_removal_never_deletes_a_subset() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        for title in ["First", "Second", "Third"] {
            capture_text(&history, title);
        }
        let rows = history.summaries();
        let [a, b, c] = [rows[0].id, rows[1].id, rows[2].id];
        let ids = [a, b];
        for invalid in [&[][..], &[a, a], &[a, u64::MAX]] {
            assert_eq!(history.preview_removal(invalid).identity, "");
            assert!(!history.remove_reviewed(invalid, ""));
        }
        let review = history.preview_removal(&ids);
        history.rename(b, 0, "Meeting").unwrap();
        assert!(!history.remove_reviewed(&ids, &review.identity));
        let review = history.preview_removal(&ids);
        assert!(!review.identity.contains("Meeting"));
        assert!(!history.remove_reviewed(&[a, c], &review.identity));
        history.toggle_pin(a);
        assert!(!history.remove_reviewed(&ids, &review.identity));
        history.toggle_pin(a);
        history.write().items[0].captured_at -= 1;
        assert!(!history.remove_reviewed(&ids, &review.identity));
        let review = history.preview_removal(&ids);
        history.write().items[0].captured_at = 0;
        assert_eq!(history.preview_removal(&ids).identity, "");
        assert!(!history.remove_reviewed(&ids, &review.identity));
        assert_eq!(history.summaries().len(), 3);
    }

    #[test]
    fn review_excludes_protected_pins_and_never_returns_content() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Pinned note");
        history.toggle_pin(history.summaries()[0].id);
        capture_text(&history, "Sensitive meeting notes");
        history.record(
            history.observation_revision().unwrap(),
            ClipboardContent::Image(ClipboardImageData::from_rgba(1, 1, &[0, 0, 0, 255]).unwrap()),
        );
        let review = history.preview_clear(None, false);
        assert_eq!((review.texts, review.images, review.pins), (1, 1, 1));
        assert!(!review.identity.contains("notes"));
        assert_eq!(history.preview_clear(None, true).texts, 2);
        assert!(
            !history
                .clear_reviewed(None, true, false, &review.identity, |_| panic!("scope"))
                .unwrap()
        );
        assert!(
            history
                .clear_reviewed(None, false, false, &review.identity, |_| Ok(None))
                .unwrap()
        );
        assert_eq!(history.summaries().len(), 1);
        assert!(history.summaries()[0].pinned);
    }

    #[test]
    fn a_replacement_with_the_same_count_requires_new_consent_before_journaling() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "First");
        let first = history.preview_clear(Some(900), false);
        history.remove(history.summaries()[0].id);
        capture_text(&history, "Second");
        let next = history.preview_clear(Some(900), false);
        assert_eq!(first.texts, next.texts);
        assert!(
            !history
                .clear_reviewed(Some(900), false, true, &first.identity, |_| panic!("stale"))
                .unwrap()
        );
        assert!(
            history
                .clear_reviewed(Some(900), false, false, &next.identity, |_| anyhow::bail!(
                    "write failed"
                ))
                .is_err()
        );
        assert_eq!(history.summaries()[0].title, "Second");
    }
}
