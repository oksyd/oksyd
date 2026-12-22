//! Opt-in clipboard history with optional encrypted local storage.
//!
//! Filter sensitive content before it enters either store. Desktop polling
//! never waits for the keyring or for the encrypted snapshot to be written.

mod archive;
mod sensitive;
mod storage;

pub(crate) use storage::{StorageEvent, Writer as ClipboardStorage};

use std::{
    borrow::Cow,
    collections::VecDeque,
    sync::{
        Arc, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};

use crate::i18n::ClipboardPolicy;

const MAX_ITEMS: usize = 100;
const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGE_EDGE: usize = 8_192;
const THUMBNAIL_EDGE: u32 = 160;
const POLL_INTERVAL: Duration = Duration::from_millis(900);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardKind {
    Text,
    Image,
}

#[derive(Clone, Debug)]
pub struct ClipboardItemSummary {
    pub id: u64,
    pub kind: ClipboardKind,
    pub title: String,
    pub subtitle: String,
    pub pinned: bool,
    pub captured_at: u64,
}

#[derive(Clone, Eq, PartialEq)]
pub struct ClipboardImageData {
    pub width: usize,
    pub height: usize,
    pub bytes: Arc<[u8]>,
}

impl ClipboardImageData {
    fn from_rgba(width: usize, height: usize, bytes: &[u8]) -> Option<Self> {
        let expected_len = width.checked_mul(height)?.checked_mul(4)?;
        if width == 0
            || height == 0
            || width > MAX_IMAGE_EDGE
            || height > MAX_IMAGE_EDGE
            || expected_len != bytes.len()
            || expected_len > MAX_IMAGE_BYTES
        {
            return None;
        }
        Some(Self {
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
    fn from_text(text: &str) -> Option<Self> {
        let text = text.trim_matches('\0');
        if text.is_empty() || text.len() > MAX_TEXT_BYTES || looks_sensitive(text) {
            return None;
        }
        Some(Self::Text(Arc::from(text)))
    }

    fn byte_len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Image(image) => image.bytes.len(),
        }
    }

    fn fingerprint(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        match self {
            Self::Text(text) => {
                digest.update(b"text\0");
                digest.update(text.as_bytes());
            }
            Self::Image(image) => {
                digest.update(b"image\0");
                digest.update(image.width.to_le_bytes());
                digest.update(image.height.to_le_bytes());
                digest.update(&image.bytes);
            }
        }
        digest.finalize().into()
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
    thumbnail: Option<ClipboardImageData>,
    pinned: bool,
    captured_at: u64,
}

#[derive(Default)]
pub struct ClipboardHistory {
    sensitive: sensitive::SensitiveClipboard,
    entries: RwLock<Entries>,
    #[cfg(test)]
    fingerprint_computations: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct Entries {
    enabled: bool,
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
    initial_selection: Option<ClipboardObservation>,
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

    pub fn clear(&self) {
        let mut entries = self.write();
        entries.revision = entries.revision.wrapping_add(1);
        entries.items.clear();
        entries.clear_storage();
    }

    pub(crate) fn clear_unpinned(&self) {
        let mut entries = self.write();
        entries.revision = entries.revision.wrapping_add(1);
        entries.items.retain(|item| item.pinned);
        entries.clear_unpinned_storage();
    }

    #[must_use]
    pub fn summaries(&self) -> Vec<ClipboardItemSummary> {
        self.search("")
    }

    /// Match the original text rather than truncating before search. Only a
    /// short display label crosses the UI boundary.
    #[must_use]
    pub fn search(&self, query: &str) -> Vec<ClipboardItemSummary> {
        let needle = query.trim().to_lowercase();
        self.read()
            .items
            .iter()
            .filter(|item| {
                needle.is_empty()
                    || match &item.content {
                        ClipboardContent::Text(text) => text.to_lowercase().contains(&needle),
                        ClipboardContent::Image(image) => {
                            format!("{} × {}", image.width, image.height).contains(&needle)
                        }
                    }
            })
            .map(|item| match &item.content {
                ClipboardContent::Text(text) => ClipboardItemSummary {
                    id: item.id,
                    kind: ClipboardKind::Text,
                    title: single_line_preview(text, 96),
                    subtitle: String::new(),
                    pinned: item.pinned,
                    captured_at: item.captured_at,
                },
                ClipboardContent::Image(image) => ClipboardItemSummary {
                    id: item.id,
                    kind: ClipboardKind::Image,
                    title: format!("{} × {}", image.width, image.height),
                    subtitle: String::new(),
                    pinned: item.pinned,
                    captured_at: item.captured_at,
                },
            })
            .collect()
    }

    #[must_use]
    pub fn preview(&self, id: u64) -> Option<ClipboardPreview> {
        self.read()
            .items
            .iter()
            .find(|item| item.id == id)
            .map(|item| match &item.content {
                ClipboardContent::Text(text) => {
                    ClipboardPreview::Text(multiline_preview(text, 720))
                }
                ClipboardContent::Image(image) => ClipboardPreview::Image(image.clone()),
            })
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

    pub(crate) fn restore(&self, id: u64) -> Result<Option<Arc<str>>> {
        let content = self
            .read()
            .items
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.content.clone())
            .ok_or_else(|| anyhow!("the clipboard history item no longer exists"))?;
        let mut clipboard =
            arboard::Clipboard::new().context("failed to access the system clipboard")?;
        match content {
            ClipboardContent::Text(text) => {
                clipboard
                    .set_text(text.to_string())
                    .context("failed to restore clipboard text")?;
                Ok(Some(text))
            }
            ClipboardContent::Image(image) => clipboard
                .set_image(arboard::ImageData {
                    width: image.width,
                    height: image.height,
                    bytes: Cow::Borrowed(&image.bytes),
                })
                .context("failed to restore clipboard image")
                .map(|()| None),
        }
    }

    pub fn remove(&self, id: u64) -> bool {
        let mut entries = self.write();
        let Some(index) = entries.items.iter().position(|item| item.id == id) else {
            return false;
        };
        entries.revision = entries.revision.wrapping_add(1);
        if let Some(item) = entries.items.remove(index) {
            entries.edited(item.fingerprint, None);
        }
        true
    }

    pub fn toggle_pin(&self, id: u64) -> Option<bool> {
        let mut entries = self.write();
        let item = entries.items.iter_mut().find(|item| item.id == id)?;
        item.pinned.toggle();
        let pinned = item.pinned;
        let fingerprint = item.fingerprint;
        entries.prune(unix_timestamp());
        entries.edited(fingerprint, Some(pinned));
        Some(pinned)
    }

    fn observation_revision(&self) -> Option<u64> {
        let entries = self.read();
        entries.enabled.then_some(entries.revision)
    }

    fn record(&self, revision: u64, content: ClipboardContent) -> ClipboardPoll {
        // Release the lock before comparing images, hashing or resampling.
        let previous = {
            let entries = self.read();
            if !entries.enabled || entries.revision != revision {
                return ClipboardPoll::Superseded;
            }
            entries
                .items
                .front()
                .filter(|item| Some(item.fingerprint) == entries.last_fingerprint)
                .map(|item| item.content.clone())
        };
        if previous.as_ref() == Some(&content) {
            return ClipboardPoll::Unchanged;
        }
        if self.read().storage.restoring() {
            let mut entries = self.write();
            if entries.revision != revision {
                return ClipboardPoll::Superseded;
            }
            if entries.storage.restoring() && entries.last_fingerprint.is_none() {
                let initial = entries
                    .initial_selection
                    .get_or_insert_with(|| ClipboardObservation::Content(content.clone()));
                if matches!(initial, ClipboardObservation::Content(held) if *held == content) {
                    return ClipboardPoll::Unchanged;
                }
                entries.initial_selection = None;
            }
        }
        #[cfg(test)]
        self.fingerprint_computations
            .fetch_add(1, Ordering::Relaxed);
        let fingerprint = content.fingerprint();
        if self.read().last_fingerprint == Some(fingerprint) {
            return ClipboardPoll::Unchanged;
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
            thumbnail,
            pinned: false,
            captured_at,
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
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("oksyd-clipboard-watch".into())
            .spawn(move || watch_clipboard(&history, &worker_stop, on_capture))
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

fn watch_clipboard(history: &ClipboardHistory, stop: &AtomicBool, on_capture: impl Fn()) {
    let mut clipboard = None;

    let mut create_clipboard = || arboard::Clipboard::new().ok();
    while !stop.load(Ordering::Acquire) {
        let expired = history.expire(unix_timestamp());
        let observed = poll_clipboard_once(history, &mut clipboard, &mut create_clipboard);
        if expired || observed == ClipboardPoll::Captured {
            on_capture();
        }
        thread::park_timeout(history.sensitive.poll());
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
        .context("the clipboard image is empty or too large")
}

enum ClipboardRead<T> {
    Available(T),
    Unavailable,
    Retry,
    Disconnected,
}

trait ClipboardBackend {
    fn read_text(&mut self) -> ClipboardRead<String>;
    fn read_image(&mut self) -> ClipboardRead<ClipboardImageData>;
}

impl ClipboardBackend for arboard::Clipboard {
    fn read_text(&mut self) -> ClipboardRead<String> {
        classify_clipboard_read(self.get_text())
    }

    fn read_image(&mut self) -> ClipboardRead<ClipboardImageData> {
        match classify_clipboard_read(self.get_image()) {
            ClipboardRead::Available(image) => {
                ClipboardImageData::from_rgba(image.width, image.height, &image.bytes)
                    .map_or(ClipboardRead::Unavailable, ClipboardRead::Available)
            }
            ClipboardRead::Unavailable => ClipboardRead::Unavailable,
            ClipboardRead::Retry => ClipboardRead::Retry,
            ClipboardRead::Disconnected => ClipboardRead::Disconnected,
        }
    }
}

fn classify_clipboard_read<T>(result: std::result::Result<T, arboard::Error>) -> ClipboardRead<T> {
    match result {
        Ok(value) => ClipboardRead::Available(value),
        Err(arboard::Error::ContentNotAvailable | arboard::Error::ConversionFailure) => {
            ClipboardRead::Unavailable
        }
        Err(arboard::Error::Unknown { .. }) => ClipboardRead::Disconnected,
        Err(arboard::Error::ClipboardOccupied | arboard::Error::ClipboardNotSupported) => {
            ClipboardRead::Retry
        }
        Err(_) => ClipboardRead::Retry,
    }
}

enum ClipboardObservation {
    Content(ClipboardContent),
    Empty,
    Retry,
    Disconnected,
}

fn read_clipboard(clipboard: &mut impl ClipboardBackend) -> ClipboardObservation {
    match clipboard.read_text() {
        ClipboardRead::Available(text) => ClipboardContent::from_text(&text)
            .map_or(ClipboardObservation::Empty, ClipboardObservation::Content),
        ClipboardRead::Retry => ClipboardObservation::Retry,
        ClipboardRead::Disconnected => ClipboardObservation::Disconnected,
        ClipboardRead::Unavailable => match clipboard.read_image() {
            ClipboardRead::Available(image) => {
                ClipboardObservation::Content(ClipboardContent::Image(image))
            }
            ClipboardRead::Unavailable => ClipboardObservation::Empty,
            ClipboardRead::Retry => ClipboardObservation::Retry,
            ClipboardRead::Disconnected => ClipboardObservation::Disconnected,
        },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClipboardPoll {
    Disabled,
    Superseded,
    BackendUnavailable,
    BackendDisconnected,
    Retry,
    Empty,
    Unchanged,
    Captured,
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
    let Some(active_clipboard) = clipboard.as_mut() else {
        return ClipboardPoll::BackendUnavailable;
    };

    match read_clipboard(active_clipboard) {
        ClipboardObservation::Content(content) => history.record(revision, content),
        ClipboardObservation::Empty => {
            let mut entries = history.write();
            if entries.revision == revision {
                if entries.storage.restoring() {
                    entries.initial_selection = Some(ClipboardObservation::Empty);
                }
                if entries.last_fingerprint.take().is_some() {
                    entries.changed();
                }
            }
            ClipboardPoll::Empty
        }
        ClipboardObservation::Retry => ClipboardPoll::Retry,
        ClipboardObservation::Disconnected => {
            clipboard.take();
            ClipboardPoll::BackendDisconnected
        }
    }
}

impl Entries {
    fn prune(&mut self, now: u64) -> bool {
        let initial = self.items.len();
        let mut remaining = self.policy.max_items();
        let lifetime = self.policy.retention_days() * 86_400;
        self.items.retain(|item| {
            if item.pinned {
                return true;
            }
            if remaining == 0 || now.saturating_sub(item.captured_at) >= lifetime {
                return false;
            }
            remaining -= 1;
            true
        });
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

fn multiline_preview(text: &str, max_chars: usize) -> String {
    let mut preview = text.chars().take(max_chars + 1).collect::<String>();
    if preview.chars().count() > max_chars {
        let end = preview
            .char_indices()
            .nth(max_chars)
            .map_or(preview.len(), |(index, _)| index);
        preview.truncate(end);
        preview.push('…');
    }
    preview
}

fn total_bytes(items: &VecDeque<ClipboardItem>) -> usize {
    items
        .iter()
        .map(|item| item.content.byte_len())
        .fold(0, usize::saturating_add)
}

fn single_line_preview(text: &str, max_characters: usize) -> String {
    let mut output = String::new();
    let mut previous_space = false;
    for character in text.chars() {
        if output.chars().count() >= max_characters {
            output.push('…');
            break;
        }
        if character.is_whitespace() {
            if !previous_space {
                output.push(' ');
                previous_space = true;
            }
        } else if !character.is_control() {
            output.push(character);
            previous_space = false;
        }
    }
    output.trim().to_owned()
}

fn looks_sensitive(text: &str) -> bool {
    let trimmed = text.trim();
    if (6..=8).contains(&trimmed.len()) && trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }
    let lower = zeroize::Zeroizing::new(trimmed.to_ascii_lowercase());
    if lower.contains("otpauth://")
        || lower.contains("otpauth-migration://")
        || lower.contains("private key-----")
        || lower.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("authorization:")
                || line.starts_with("bearer ")
                || line.split_once('=').is_some_and(|(name, _)| {
                    matches!(name.trim_end(), "password" | "passwd" | "secret" | "token")
                })
        })
    {
        return true;
    }
    if looks_like_jwt(trimmed) {
        return true;
    }
    let digits = trimmed
        .bytes()
        .filter(u8::is_ascii_digit)
        .collect::<Vec<_>>();
    (13..=19).contains(&digits.len()) && luhn_valid(&digits)
}

fn looks_like_jwt(text: &str) -> bool {
    let segments = text.split('.').collect::<Vec<_>>();
    segments.len() == 3
        && segments
            .iter()
            .all(|segment| segment.len() >= 8 && segment.bytes().all(is_base64url_byte))
}

fn is_base64url_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn luhn_valid(digits: &[u8]) -> bool {
    let sum = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(index, digit)| {
            let mut value = u32::from(*digit - b'0');
            if index % 2 == 1 {
                value *= 2;
                if value > 9 {
                    value -= 9;
                }
            }
            value
        })
        .sum::<u32>();
    sum % 10 == 0
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        collections::VecDeque,
        sync::{Arc, atomic::Ordering},
    };

    use super::{
        ClipboardBackend, ClipboardContent, ClipboardHistory, ClipboardImageData, ClipboardPoll,
        ClipboardPreview, ClipboardRead, looks_sensitive, poll_clipboard_once, single_line_preview,
    };

    #[derive(Default)]
    struct MockClipboard {
        text_reads: VecDeque<ClipboardRead<String>>,
        image_reads: VecDeque<ClipboardRead<ClipboardImageData>>,
    }

    impl ClipboardBackend for MockClipboard {
        fn read_text(&mut self) -> ClipboardRead<String> {
            self.text_reads
                .pop_front()
                .unwrap_or(ClipboardRead::Unavailable)
        }

        fn read_image(&mut self) -> ClipboardRead<ClipboardImageData> {
            self.image_reads
                .pop_front()
                .unwrap_or(ClipboardRead::Unavailable)
        }
    }

    fn capture_text(history: &ClipboardHistory, text: &str) {
        let content = ClipboardContent::from_text(text).expect("test text should be accepted");
        let revision = history.observation_revision().unwrap();
        assert_eq!(history.record(revision, content), ClipboardPoll::Captured);
    }

    #[test]
    fn empty_clipboard_during_unlock_does_not_defer_the_next_copy() {
        let history = ClipboardHistory::default();
        let mut policy = super::ClipboardPolicy::default();
        policy.persistent = true;
        history.configure(true, policy);
        let mut clipboard = Some(MockClipboard::default());
        assert_eq!(
            poll_clipboard_once(&history, &mut clipboard, &mut || None),
            ClipboardPoll::Empty
        );
        capture_text(&history, "First new copy");
        assert_eq!(history.summaries()[0].title, "First new copy");
    }

    #[test]
    fn search_matches_text_beyond_the_display_label_and_preserves_ids() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(
            &history,
            &format!("{}\nSecond section", "notes ".repeat(25)),
        );
        let original = history.summaries()[0].clone();
        assert!(!original.title.contains("Second"));
        capture_text(&history, "Newer item");
        let matches = history.search(" SECOND SECTION ");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, original.id);
        assert_eq!(history.toggle_pin(original.id), Some(true));
        history.clear_unpinned();
        let retained = history.summaries();
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].id, original.id);
        assert!(retained[0].pinned);
        history.set_enabled(false);
        assert!(history.search("notes").is_empty());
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
            assert!(ClipboardContent::from_text(value).is_none());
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
    fn previews_collapse_whitespace_and_bound_display() {
        assert_eq!(single_line_preview("hello\n  world", 20), "hello world");
        assert_eq!(single_line_preview("abcdef", 3), "abc…");
    }

    #[test]
    fn image_validation_rejects_empty_overflowing_and_malformed_buffers() {
        for (width, height) in [(0, 1), (1, 0), (usize::MAX, 2), (usize::MAX / 2, 1)] {
            assert!(ClipboardImageData::from_rgba(width, height, &[]).is_none());
        }
        assert!(ClipboardImageData::from_rgba(1, 1, &[0; 3]).is_none());
        assert!(ClipboardImageData::from_rgba(1, 1, &[0; 5]).is_none());
        let width = super::MAX_IMAGE_EDGE + 1;
        assert!(ClipboardImageData::from_rgba(width, 1, &vec![0; width * 4]).is_none());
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

    #[test]
    fn text_preview_preserves_lines_and_bounds_length() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, &format!("first line\n{}", "x".repeat(800)));
        let id = history.summaries()[0].id;
        let ClipboardPreview::Text(preview) = history.preview(id).expect("text preview") else {
            panic!("text history item returned an image preview");
        };
        assert!(preview.starts_with("first line\n"));
        assert_eq!(preview.chars().count(), 721);
        assert!(preview.ends_with('…'));
        assert_eq!(history.text(id).unwrap().len(), "first line\n".len() + 800);
        history.set_enabled(false);
        assert!(history.text(id).is_none());
    }

    #[test]
    fn unchanged_text_poll_preserves_original_capture() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let mut clipboard = Some(MockClipboard {
            text_reads: VecDeque::from([
                ClipboardRead::Available("first".to_owned()),
                ClipboardRead::Available("first".to_owned()),
                ClipboardRead::Available("second".to_owned()),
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
                ClipboardRead::Unavailable,
                ClipboardRead::Unavailable,
                ClipboardRead::Unavailable,
            ]),
            image_reads: VecDeque::from([
                ClipboardRead::Available(image.clone()),
                ClipboardRead::Available(image),
                ClipboardRead::Available(changed_image),
            ]),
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
                text_reads: VecDeque::from([ClipboardRead::Disconnected]),
                image_reads: VecDeque::new(),
            },
            MockClipboard {
                text_reads: VecDeque::from([ClipboardRead::Available(
                    "after reconnect".to_owned(),
                )]),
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
            ClipboardPoll::BackendDisconnected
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
