//! Opt-in clipboard history with optional encrypted local storage.
//!
//! Filter sensitive content before it enters either store. Desktop polling
//! never waits for the keyring or for the encrypted snapshot to be written.

mod archive;
mod cleanup;
mod compose;
mod excerpt;
mod filter;
mod labels;
mod link;
mod passage;
mod pinning;
mod restore;
mod search;
mod sensitive;
mod storage;
mod transform;
mod watcher;

pub(crate) use cleanup::ClearPreview;
pub(crate) use compose::{JOIN_SEPARATORS, JoinError, JoinedInfo};
pub(crate) use excerpt::{ExcerptStatus, excerpt_status};
pub(crate) use labels::{LabelError, MAX_LABEL_CHARS};
pub(crate) use passage::PassageUnit;
pub(crate) use sensitive::TemporaryCopy;
#[cfg(test)]
pub(crate) use tests::capture_text;
pub(crate) use transform::{TransformPreview, Transformation};
pub(crate) use watcher::ClipboardEvent;
use watcher::{ClipboardPoll, ReadError};
pub use watcher::{ClipboardWatcher, current_image};

use filter::looks_sensitive;
pub(crate) use pinning::UnpinRisk;
pub(crate) use storage::{StorageEvent, Writer as ClipboardStorage};

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use sha2::{Digest, Sha256};

use crate::i18n::ClipboardPolicy;

const MAX_ITEMS: usize = 100;
const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGE_EDGE: usize = 8_192;
const THUMBNAIL_EDGE: u32 = 160;
const POLL_INTERVAL: Duration = Duration::from_millis(900);

// A trailing separator still matters when pasting into a single-line field.
pub(crate) fn has_line_break(text: &str) -> bool {
    text.contains(['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'])
}

// Treat line breaks separately for multiline paste targets. Keep ZWJ and
// ZWNJ intact for emoji sequences and scripts that use joining controls.
pub(crate) fn has_hidden_controls(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(ch, '\u{061c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
            || (ch.is_control() && !matches!(ch, '\r' | '\n' | '\u{85}'))
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardKind {
    Text,
    Image,
}

#[derive(Clone, Debug)]
pub struct ClipboardItemSummary {
    pub id: u64,
    pub kind: ClipboardKind,
    pub label: String,
    pub title: String,
    pub subtitle: String,
    pub pinned: bool,
    /// Allowed in the encrypted archive, even if saving is still pending.
    pub can_save: bool,
    pub captured_at: u64,
}

#[derive(Clone, Eq, PartialEq)]
pub struct ClipboardImageData {
    pub width: usize,
    pub height: usize,
    pub bytes: Arc<[u8]>,
}

impl ClipboardImageData {
    fn from_rgba(width: usize, height: usize, bytes: &[u8]) -> Result<Self, ReadError> {
        if width > MAX_IMAGE_EDGE || height > MAX_IMAGE_EDGE || bytes.len() > MAX_IMAGE_BYTES {
            return Err(ReadError::TooLarge);
        }
        // Each edge is bounded above, so the pixel count fits in usize.
        if width == 0 || height == 0 || width * height * 4 != bytes.len() {
            return Err(ReadError::Empty);
        }
        Ok(Self {
            width,
            height,
            bytes: Arc::from(bytes),
        })
    }
}

#[derive(Clone)]
pub enum ClipboardPreview {
    Text(String),
    Image(ClipboardImageData),
}

#[derive(Clone, Eq, PartialEq)]
enum ClipboardContent {
    Text(Arc<str>),
    Image(ClipboardImageData),
}

impl ClipboardContent {
    fn from_text(text: &str) -> Result<Self, ReadError> {
        let text = text.trim_matches('\0');
        if text.is_empty() {
            return Err(ReadError::Empty);
        }
        if text.len() > MAX_TEXT_BYTES {
            return Err(ReadError::TooLarge);
        }
        if looks_sensitive(text) {
            return Err(ReadError::Protected);
        }
        Ok(Self::Text(Arc::from(text)))
    }

    fn byte_len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Image(image) => image.bytes.len(),
        }
    }

    fn text_fingerprint(text: &str) -> [u8; 32] {
        Sha256::new()
            .chain_update(b"text\0")
            .chain_update(text.as_bytes())
            .finalize()
            .into()
    }

    fn fingerprint(&self) -> [u8; 32] {
        match self {
            Self::Text(text) => Self::text_fingerprint(text),
            Self::Image(image) => Sha256::new()
                .chain_update(b"image\0")
                .chain_update(image.width.to_le_bytes())
                .chain_update(image.height.to_le_bytes())
                .chain_update(&image.bytes)
                .finalize()
                .into(),
        }
    }

    fn thumbnail(&self) -> Option<ClipboardImageData> {
        let Self::Image(image) = self else {
            return None;
        };
        let width = u32::try_from(image.width).ok()?;
        let height = u32::try_from(image.height).ok()?;
        let pixels = image::RgbaImage::from_raw(width, height, image.bytes.to_vec())?;
        let longest_edge = width.max(height);
        let (thumbnail_width, thumbnail_height) = if longest_edge <= THUMBNAIL_EDGE {
            (width, height)
        } else {
            let scaled = |edge: u32| {
                u32::try_from(
                    (u64::from(edge) * u64::from(THUMBNAIL_EDGE) + u64::from(longest_edge) / 2)
                        / u64::from(longest_edge),
                )
                .unwrap_or(1)
                .max(1)
            };
            (scaled(width), scaled(height))
        };
        let pixels = image::imageops::resize(
            &pixels,
            thumbnail_width,
            thumbnail_height,
            image::imageops::FilterType::Triangle,
        );
        Some(ClipboardImageData {
            width: usize::try_from(pixels.width()).ok()?,
            height: usize::try_from(pixels.height()).ok()?,
            bytes: Arc::from(pixels.into_raw()),
        })
    }
}

#[derive(Clone)]
struct ClipboardItem {
    id: u64,
    fingerprint: [u8; 32],
    content: ClipboardContent,
    search: Arc<search::SearchText>,
    thumbnail: Option<ClipboardImageData>,
    label: String,
    label_version: u64,
    pinned: bool,
    captured_at: u64,
    // Session-only consent. The archive only ever contains eligible items.
    archive_allowed: bool,
}

#[derive(Default, PartialEq, Eq)]
enum Capture {
    #[default]
    Active,
    Paused,
    // On opt-in or resume, remember only a digest of the current selection.
    Baseline,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InitialSelection {
    Empty,
    Fingerprint([u8; 32]),
}

#[derive(Default)]
pub struct ClipboardHistory {
    sensitive: sensitive::SensitiveClipboard,
    restoring_item: Mutex<()>,
    entries: RwLock<Entries>,
    #[cfg(test)]
    fingerprint_computations: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct Entries {
    enabled: bool,
    capture: Capture,
    policy: ClipboardPolicy,
    storage: storage::Storage,
    revision: u64,
    next_id: u64,
    items: VecDeque<ClipboardItem>,
    // Keep only a digest when a user clears or removes the current item.
    // Leaving the clipboard unchanged must not immediately add it back.
    last_fingerprint: Option<[u8; 32]>,
    // Don't re-import the initial desktop selection before we can compare
    // it with a previously cleared item. An empty observation also counts:
    // the first copy after that is new, even while the keyring is locked.
    initial_selection: Option<InitialSelection>,
    // A recognized authenticator image must not reappear on the next poll.
    excluded_images: VecDeque<[u8; 32]>,
}

impl ClipboardHistory {
    fn read(&self) -> RwLockReadGuard<'_, Entries> {
        self.entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Entries> {
        self.entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.read().enabled
    }

    pub fn set_enabled(&self, enabled: bool) {
        let policy = self.read().policy;
        self.configure(enabled, policy);
    }

    pub(crate) fn retention_seconds(&self) -> u64 {
        self.read().policy.retention_seconds()
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        let mut entries = self.write();
        if (entries.capture == Capture::Paused) == paused {
            return;
        }
        entries.revision = entries.revision.wrapping_add(1);
        entries.initial_selection = None;
        entries.last_fingerprint = None;
        entries.capture = if paused {
            Capture::Paused
        } else {
            Capture::Baseline
        };
    }

    pub fn clear(&self) {
        self.clear_recent(None, true, false);
    }

    #[cfg(test)]
    pub(crate) fn clear_unpinned(&self) {
        self.clear_recent(None, false, false);
    }

    pub(crate) fn count_pruned(&self, policy: ClipboardPolicy) -> usize {
        // Hard storage bounds already hold for live history. A settings
        // change only affects the per-policy expiry and count limits.
        let mut keep = policy_retention(policy, unix_timestamp());
        self.read().items.iter().filter(|item| !keep(item)).count()
    }

    pub(crate) fn prepare_image_removal(
        self: &Arc<Self>,
        image: &ClipboardImageData,
    ) -> impl FnOnce() + Send + 'static {
        let fingerprint = ClipboardContent::Image(image.clone()).fingerprint();
        let history = Arc::clone(self);
        move || history.remove_image(fingerprint)
    }

    fn remove_image(&self, fingerprint: [u8; 32]) {
        let mut entries = self.write();
        if !entries.enabled {
            return;
        }
        entries.revision = entries.revision.wrapping_add(1);
        entries.items.retain(|item| item.fingerprint != fingerprint);
        if entries.initial_selection == Some(InitialSelection::Fingerprint(fingerprint)) {
            entries.initial_selection = Some(InitialSelection::Empty);
        }
        if !entries.excluded_images.contains(&fingerprint) {
            entries.excluded_images.push_front(fingerprint);
            entries.excluded_images.truncate(MAX_ITEMS);
        }
        entries.edited(fingerprint, None);
    }

    /// Expanded previews are requested for the selected item only.
    pub(crate) fn text(&self, id: u64) -> Option<Arc<str>> {
        let entries = self.read();
        let item = entries.items.iter().find(|item| item.id == id)?;
        match &item.content {
            ClipboardContent::Text(text) => Some(Arc::clone(text)),
            ClipboardContent::Image(_) => None,
        }
    }

    #[must_use]
    pub fn thumbnail(&self, id: u64) -> Option<ClipboardImageData> {
        self.read()
            .items
            .iter()
            .find(|item| item.id == id)
            .and_then(|item| item.thumbnail.clone())
    }

    /// Copies an existing history entry back to the desktop clipboard.
    ///
    /// # Errors
    ///
    /// Returns an error when the entry disappeared or the clipboard rejects
    /// the content.
    pub fn copy(&self, id: u64) -> Result<()> {
        self.restore(id).map(drop)
    }

    pub fn remove(&self, id: u64) -> bool {
        let mut entries = self.write();
        let Some(index) = entries
            .items
            .iter()
            .position(|item| item.id == id && !item.pinned)
        else {
            return false;
        };
        entries.revision = entries.revision.wrapping_add(1);
        if let Some(item) = entries.items.remove(index) {
            entries.edited(item.fingerprint, None);
        }
        true
    }

    fn observation_revision(&self) -> Option<u64> {
        // The watcher must not wait on a desktop write. Release this gate
        // before the actual read; a subsequent restore invalidates its revision.
        let _gate = match self.restoring_item.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
        };
        let entries = self.read();
        (entries.enabled && entries.capture != Capture::Paused).then_some(entries.revision)
    }

    fn record(&self, revision: u64, content: ClipboardContent) -> ClipboardPoll {
        // Release the lock before comparing images, hashing or resampling.
        let (previous, baseline) = {
            let entries = self.read();
            if !entries.enabled
                || entries.revision != revision
                || entries.capture == Capture::Paused
            {
                return ClipboardPoll::Superseded;
            }
            if !entries.policy.record_images && matches!(content, ClipboardContent::Image(_)) {
                return ClipboardPoll::Empty;
            }
            let previous = entries
                .items
                .iter()
                .find(|item| Some(item.fingerprint) == entries.last_fingerprint)
                .map(|item| item.content.clone());
            (previous, entries.capture == Capture::Baseline)
        };
        if !baseline && previous.as_ref() == Some(&content) {
            return ClipboardPoll::Unchanged;
        }
        #[cfg(test)]
        self.fingerprint_computations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let fingerprint = content.fingerprint();
        if baseline || self.read().storage.restoring() {
            let mut entries = self.write();
            if entries.revision != revision {
                return ClipboardPoll::Superseded;
            }
            if baseline {
                entries.capture = Capture::Active;
                entries.last_fingerprint = Some(fingerprint);
                return ClipboardPoll::Unchanged;
            }
            if entries.storage.restoring() && entries.last_fingerprint.is_none() {
                if entries.excluded_images.contains(&fingerprint) {
                    entries.initial_selection = Some(InitialSelection::Empty);
                    return ClipboardPoll::Unchanged;
                }
                let observed = InitialSelection::Fingerprint(fingerprint);
                if *entries.initial_selection.get_or_insert(observed) == observed {
                    return ClipboardPoll::Unchanged;
                }
                entries.initial_selection = None;
            }
        }
        {
            let entries = self.read();
            if entries.last_fingerprint == Some(fingerprint)
                || entries.excluded_images.contains(&fingerprint)
            {
                return ClipboardPoll::Unchanged;
            }
        }
        let thumbnail = content.thumbnail();
        let mut entries = self.write();
        if !entries.enabled || entries.revision != revision {
            return ClipboardPoll::Superseded;
        }
        if entries.last_fingerprint == Some(fingerprint) {
            return ClipboardPoll::Unchanged;
        }
        entries.last_fingerprint = Some(fingerprint);
        let captured_at = unix_timestamp();
        if let Some(index) = entries
            .items
            .iter()
            .position(|item| item.fingerprint == fingerprint)
            && let Some(mut item) = entries.items.remove(index)
        {
            item.captured_at = captured_at;
            item.archive_allowed = true;
            entries.items.push_front(item);
            entries.changed();
            return ClipboardPoll::Captured;
        }
        let id = entries.next_id;
        entries.next_id = id.wrapping_add(1);
        entries.items.push_front(ClipboardItem {
            id,
            fingerprint,
            content,
            search: Arc::default(),
            thumbnail,
            label: String::new(),
            label_version: 0,
            pinned: false,
            captured_at,
            archive_allowed: true,
        });
        entries.prune(captured_at);
        entries.changed();
        ClipboardPoll::Captured
    }
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn policy_retention(policy: ClipboardPolicy, now: u64) -> impl FnMut(&ClipboardItem) -> bool {
    let mut remaining = policy.max_items();
    let lifetime = policy.retention_seconds();
    move |item| {
        if item.pinned {
            return true;
        }
        if remaining == 0 || now.saturating_sub(item.captured_at) >= lifetime {
            return false;
        }
        remaining -= 1;
        true
    }
}

impl Entries {
    fn prune(&mut self, now: u64) -> bool {
        let initial = self.items.len();
        self.items.retain(policy_retention(self.policy, now));
        while self.items.len() > MAX_ITEMS || total_bytes(&self.items) > MAX_TOTAL_BYTES {
            // If merging two histories, even the pinned items may exceed
            // the hard cap. Prefer the newest pinned entries in that case.
            if let Some(index) = self.items.iter().rposition(|item| !item.pinned) {
                self.items.remove(index);
            } else {
                self.items.pop_back();
            }
        }
        self.items.len() != initial
    }
}

fn total_bytes(items: &VecDeque<ClipboardItem>) -> usize {
    items
        .iter()
        .map(|item| item.content.byte_len())
        .fold(0, usize::saturating_add)
}

#[cfg(test)]
mod tests {
    use super::{
        ClipboardContent, ClipboardHistory, ClipboardImageData, ClipboardPoll, ClipboardPreview,
        looks_sensitive,
    };
    use std::sync::Arc;

    pub(crate) fn capture_text(history: &ClipboardHistory, text: &str) {
        let content = ClipboardContent::from_text(text).expect("test text should be accepted");
        let revision = history.observation_revision().unwrap();
        assert_eq!(history.record(revision, content), ClipboardPoll::Captured);
    }

    #[test]
    fn pruning_preview_counts_each_unpinned_item_once_without_mutation() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Protected pin");
        history.toggle_pin(history.summaries()[0].id);
        for n in 1..=22 {
            capture_text(&history, &format!("Note {n}"));
        }
        for item in history.write().items.iter_mut().skip(19) {
            item.captured_at -= 7_200;
        }
        let limited = super::ClipboardPolicy::default().with_limit(0).unwrap();
        let shorter = limited.with_retention(4).unwrap();
        assert_eq!(history.count_pruned(limited), 2);
        assert_eq!(history.count_pruned(shorter), 3);
        assert_eq!(history.summaries().len(), 23);
        history.configure(true, shorter);
        assert_eq!(history.summaries().len(), 20);
        assert!(history.summaries().last().unwrap().pinned);
    }

    #[test]
    fn single_remove_checks_current_pin_state_even_for_a_stale_selection() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Pin me");
        let id = history.summaries()[0].id;
        history.toggle_pin(id);
        assert!(!history.remove(id));
        assert_eq!(history.summaries()[0].id, id);
        history.toggle_pin(id);
        assert!(history.remove(id));
    }

    #[test]
    fn hourly_retention_keeps_running_while_capture_is_paused() {
        let history = ClipboardHistory::default();
        history.configure(
            true,
            super::ClipboardPolicy::default().with_retention(4).unwrap(),
        );
        capture_text(&history, "Pinned");
        history.toggle_pin(history.summaries()[0].id);
        capture_text(&history, "Expires");
        let now = history.summaries()[0].captured_at;
        history.set_paused(true);
        assert!(!history.expire(now + 3_599));
        assert!(history.expire(now + 3_600));
        assert_eq!(history.summaries().len(), 1);
        assert!(history.summaries()[0].pinned);
    }

    #[test]
    fn recognized_images_are_excluded_without_retaining_the_pixels() {
        let history = Arc::new(ClipboardHistory::default());
        history.set_enabled(true);
        let image = ClipboardImageData::from_rgba(1, 1, &[20, 30, 40, 255]).unwrap();
        let remove = history.prepare_image_removal(&image);
        assert_eq!(Arc::strong_count(&image.bytes), 1);
        let record = || {
            history.record(
                history.observation_revision().unwrap(),
                ClipboardContent::Image(image.clone()),
            )
        };
        assert_eq!(record(), ClipboardPoll::Captured);
        history.toggle_pin(history.summaries()[0].id);
        let stale = history.observation_revision().unwrap();
        remove();
        assert!(history.summaries().is_empty());
        assert_eq!(
            history.record(stale, ClipboardContent::Image(image.clone())),
            ClipboardPoll::Superseded
        );
        capture_text(&history, "Unrelated copy");
        assert_eq!(record(), ClipboardPoll::Unchanged);
        assert_eq!(Arc::strong_count(&image.bytes), 1);
        assert_eq!(history.summaries().len(), 1);
    }

    #[test]
    fn filters_common_credentials_before_capture() {
        for value in [
            "123456",
            "otpauth://totp/example",
            "Link: OTPAUTH://totp/example?secret=test",
            "otpauth-migration://offline?data=test",
            "Config:\n  token = value",
            "Headers:\n  Authorization: Bearer example",
            "Bearer example",
            "-----BEGIN ENCRYPTED PRIVATE KEY-----",
            "-----BEGIN EC PRIVATE KEY-----",
            "password=hunter2",
            "4111 1111 1111 1111",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature123",
        ] {
            assert!(looks_sensitive(value), "{value}");
            assert!(ClipboardContent::from_text(value).is_err());
        }
        assert!(!looks_sensitive("meeting notes for Tuesday"));
        assert!(!looks_sensitive("token_count = 25"));
    }

    #[test]
    fn history_is_memory_only_deduplicated_and_clearable() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "first");
        capture_text(&history, "second");
        capture_text(&history, "first");
        let summaries = history.summaries();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].title, "first");
        history.clear();
        assert!(history.summaries().is_empty());
    }

    #[test]
    fn stale_reads_cannot_repopulate_cleared_or_disabled_history() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let start = history.observation_revision().unwrap();
        let content = ClipboardContent::from_text("before clear").unwrap();
        history.clear();
        assert_eq!(
            history.record(start, content.clone()),
            ClipboardPoll::Superseded
        );
        let next = history.observation_revision().unwrap();
        history.set_enabled(false);
        assert!(history.observation_revision().is_none());
        history.set_enabled(true);
        assert_eq!(history.record(next, content), ClipboardPoll::Superseded);
        assert!(history.summaries().is_empty());
    }

    #[test]
    fn clear_forgets_the_payload_without_recapturing_unchanged_content() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let text: Arc<str> = "not kept by the watcher".into();
        let record = || {
            history.record(
                history.observation_revision().unwrap(),
                ClipboardContent::Text(Arc::clone(&text)),
            )
        };
        assert_eq!(record(), ClipboardPoll::Captured);
        history.clear();
        assert_eq!(Arc::strong_count(&text), 1);
        assert_eq!(record(), ClipboardPoll::Unchanged);
        assert!(history.summaries().is_empty());
        capture_text(&history, "new copy");
        assert_eq!(record(), ClipboardPoll::Captured);
    }

    #[test]
    fn image_validation_rejects_empty_overflowing_and_malformed_buffers() {
        for (width, height) in [(0, 1), (1, 0), (usize::MAX, 2), (usize::MAX / 2, 1)] {
            assert!(ClipboardImageData::from_rgba(width, height, &[]).is_err());
        }
        assert!(ClipboardImageData::from_rgba(1, 1, &[0; 3]).is_err());
        assert!(ClipboardImageData::from_rgba(1, 1, &[0; 5]).is_err());
        let width = super::MAX_IMAGE_EDGE + 1;
        assert!(ClipboardImageData::from_rgba(width, 1, &vec![0; width * 4]).is_err());
    }

    #[test]
    fn image_preview_is_full_resolution_and_thumbnail_is_bounded() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let pixels = vec![0x7f; 400 * 200 * 4];
        let image = ClipboardContent::Image(
            ClipboardImageData::from_rgba(400, 200, &pixels).expect("valid test image"),
        );
        assert_eq!(
            history.record(history.observation_revision().unwrap(), image),
            ClipboardPoll::Captured
        );
        let id = history.summaries()[0].id;

        for query in ["400 × 200", "400x200", "200 400"] {
            assert_eq!(history.search(query)[0].id, id);
        }
        let ClipboardPreview::Image(preview) = history.preview(id).expect("image preview") else {
            panic!("image history item returned a text preview");
        };
        assert_eq!((preview.width, preview.height), (400, 200));
        assert_eq!(preview.bytes.len(), 400 * 200 * 4);

        let thumbnail = history.thumbnail(id).expect("image thumbnail");
        assert_eq!((thumbnail.width, thumbnail.height), (160, 80));
        assert_eq!(thumbnail.bytes.len(), 160 * 80 * 4);
        assert!(history.remove(id));
        assert!(history.preview(id).is_none());
    }
}
