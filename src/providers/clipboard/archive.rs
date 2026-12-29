//! Device-local history. Only the dedicated system keyring entry holds the
//! key. A missing key for an existing archive must never create a new one.

use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chacha20poly1305::{AeadInOut, KeyInit, XChaCha20Poly1305};
use keyring::v1::{Entry, Error as KeyringError};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{
    ClipboardContent, ClipboardImageData, ClipboardItem, MAX_ITEMS, MAX_TEXT_BYTES,
    MAX_TOTAL_BYTES, labels::normalize_label, total_bytes,
};
use crate::persistence::{read_optional, write_private_atomically};

const SERVICE: &str = "io.oksyd.Oksyd.clipboard";
const PURPOSE: &[u8] = b"oksyd/clipboard/history/v1";
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const MAX_HEADER: usize = 64 * 1024;
const MAX_FILE: usize = MAX_HEADER + 1 + MAX_TOTAL_BYTES + TAG_LEN + NONCE_LEN;
const KEYRING_WARNING_DELAY: Duration = Duration::from_secs(30);

type HistoryKey = Zeroizing<Vec<u8>>;

#[derive(Clone, Default)]
pub(super) struct Snapshot {
    pub(super) items: VecDeque<ClipboardItem>,
    pub(super) last_fingerprint: Option<[u8; 32]>,
    // Prevent replay if the process exits between commit and acknowledgement.
    pub(super) applied_clear: Option<[u8; 16]>,
    // Decode-only signal to rewrite an archive made under older privacy rules.
    pub(super) filtered_text: bool,
}

pub(super) struct Archive {
    path: PathBuf,
    cipher: XChaCha20Poly1305,
}

impl Archive {
    pub(super) fn open(
        path: PathBuf,
        cancelled: impl Fn() -> bool,
        delayed: impl FnOnce(),
    ) -> Result<(Self, Snapshot)> {
        Self::open_with(path, |create| {
            let receive = request_key(create)?;
            wait_for_key(&receive, cancelled, delayed, KEYRING_WARNING_DELAY)
        })
    }

    fn open_with(
        path: PathBuf,
        load_key: impl FnOnce(bool) -> Result<HistoryKey>,
    ) -> Result<(Self, Snapshot)> {
        let encrypted = read_optional(&path, MAX_FILE as u64)?;
        let key = load_key(encrypted.is_none())?;
        let cipher = XChaCha20Poly1305::new_from_slice(&key)
            .map_err(|_| anyhow!("invalid clipboard history key"))?;
        let archive = Self { path, cipher };
        let snapshot = match encrypted {
            None => Snapshot::default(),
            Some(bytes) => archive.decrypt(Zeroizing::new(bytes))?,
        };
        Ok((archive, snapshot))
    }

    fn decrypt(&self, mut bytes: Zeroizing<Vec<u8>>) -> Result<Snapshot> {
        let (ciphertext, &nonce) = bytes
            .split_last_chunk::<NONCE_LEN>()
            .context("truncated clipboard archive")?;
        let length = ciphertext.len();
        bytes.truncate(length);
        self.cipher
            .decrypt_in_place((&nonce).into(), PURPOSE, &mut *bytes)
            .map_err(|_| anyhow!("failed to authenticate clipboard archive"))?;
        Snapshot::decode(&bytes)
    }

    pub(super) fn save(&self, snapshot: &Snapshot) -> Result<()> {
        let mut nonce = [0; NONCE_LEN];
        getrandom::fill(&mut nonce).context("failed to generate clipboard archive nonce")?;
        let mut bytes = snapshot.encode()?;
        self.cipher
            .encrypt_in_place((&nonce).into(), PURPOSE, &mut *bytes)
            .map_err(|_| anyhow!("failed to encrypt clipboard archive"))?;
        bytes.extend_from_slice(&nonce);
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).context("failed to create clipboard archive directory")?;
        }
        write_private_atomically(&self.path, &bytes)
    }

    pub(super) fn erase(path: &Path) -> Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("failed to remove clipboard archive"),
        }
    }
}

// Only the key lookup can outlive cancellation. It has no access to the file or history.
fn request_key(create: bool) -> Result<mpsc::Receiver<Result<HistoryKey>>> {
    static ACCESS: Mutex<()> = Mutex::new(());
    let (send, receive) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("oksyd-clipboard-keyring".into())
        .spawn(move || {
            let result = ACCESS
                .try_lock()
                .map_err(|_| anyhow!("clipboard keyring request already in progress"))
                .and_then(|_guard| system_key(create));
            let _ = send.send(result);
        })?;
    Ok(receive)
}

// A desktop unlock prompt may not be visible until the user returns to the
// local session. Warn once, but keep the single outstanding request alive.
fn wait_for_key(
    receive: &mpsc::Receiver<Result<HistoryKey>>,
    cancelled: impl Fn() -> bool,
    delayed: impl FnOnce(),
    warn_after: Duration,
) -> Result<HistoryKey> {
    let start = Instant::now();
    let mut delayed = Some(delayed);
    loop {
        match receive.recv_timeout(Duration::from_millis(200)) {
            Ok(key) => return key,
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("clipboard keyring request stopped"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                ensure!(!cancelled(), "clipboard keyring request cancelled");
                if start.elapsed() >= warn_after
                    && let Some(warn) = delayed.take()
                {
                    warn();
                }
            }
        }
    }
}

fn system_key(allow_creation: bool) -> Result<HistoryKey> {
    let entry =
        Entry::new(SERVICE, "history").context("the system credential service is unavailable")?;
    match entry.get_secret() {
        Ok(key) => Ok(Zeroizing::new(key)),
        Err(KeyringError::NoEntry) if allow_creation => {
            let mut key = Zeroizing::new(vec![0; KEY_LEN]);
            getrandom::fill(&mut key).context("failed to generate clipboard history key")?;
            entry
                .set_secret(&key)
                .context("failed to store clipboard history key")?;
            Ok(key)
        }
        Err(KeyringError::NoEntry) => bail!("missing key for existing clipboard archive"),
        Err(error) => Err(error).context("failed to read clipboard history key"),
    }
}

// A single JSON line indexes the raw UTF-8 and RGBA bytes that follow it.
// Encrypt in place so large images need neither Base64 nor a second buffer.
#[derive(Serialize, Deserialize)]
struct Header {
    last_fingerprint: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied_clear: Option<[u8; 16]>,
    items: Vec<Record>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    captured_at: u64,
    pinned: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    label: String,
    length: usize,
    dimensions: Option<(usize, usize)>,
}

impl Snapshot {
    fn encode(&self) -> Result<Zeroizing<Vec<u8>>> {
        let total = total_bytes(&self.items);
        ensure!(
            self.items.len() <= MAX_ITEMS && total <= MAX_TOTAL_BYTES,
            "clipboard history exceeds storage limits"
        );
        let header = Header {
            last_fingerprint: self.last_fingerprint,
            applied_clear: self.applied_clear,
            items: self
                .items
                .iter()
                .map(|item| Record {
                    captured_at: item.captured_at,
                    pinned: item.pinned,
                    label: item.label.clone(),
                    length: item.content.byte_len(),
                    dimensions: match &item.content {
                        ClipboardContent::Text(_) => None,
                        ClipboardContent::Image(image) => Some((image.width, image.height)),
                    },
                })
                .collect(),
        };
        let mut bytes = Zeroizing::new(Vec::with_capacity(
            total + MAX_HEADER + 1 + TAG_LEN + NONCE_LEN,
        ));
        serde_json::to_writer(&mut *bytes, &header)?;
        ensure!(
            bytes.len() <= MAX_HEADER,
            "clipboard archive header is too large"
        );
        bytes.push(b'\n');
        for item in &self.items {
            bytes.extend_from_slice(match &item.content {
                ClipboardContent::Text(text) => text.as_bytes(),
                ClipboardContent::Image(image) => &image.bytes,
            });
        }
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut parts = bytes.splitn(2, |&byte| byte == b'\n');
        let header = parts.next().context("missing clipboard archive header")?;
        let mut payload = parts.next().context("missing clipboard archive payload")?;
        ensure!(
            header.len() <= MAX_HEADER && payload.len() <= MAX_TOTAL_BYTES,
            "clipboard archive exceeds storage limits"
        );
        let header: Header = serde_json::from_slice(header)
            .map_err(|_| anyhow!("invalid clipboard archive header"))?;
        ensure!(
            header.items.len() <= MAX_ITEMS,
            "too many clipboard entries"
        );
        let mut items = VecDeque::<ClipboardItem>::with_capacity(header.items.len());
        let mut last_fingerprint = header.last_fingerprint;
        let mut filtered_text = false;
        for record in header.items {
            let data = payload
                .split_off(..record.length)
                .context("truncated clipboard entry")?;
            let content = if let Some((width, height)) = record.dimensions {
                ClipboardContent::Image(
                    ClipboardImageData::from_rgba(width, height, data)
                        .ok()
                        .context("invalid clipboard image")?,
                )
            } else {
                ensure!(
                    !data.is_empty() && data.len() <= MAX_TEXT_BYTES,
                    "invalid clipboard text length"
                );
                let text = std::str::from_utf8(data).context("invalid clipboard text")?;
                // Privacy filters can become stricter after an update.
                let Ok(content) = ClipboardContent::from_text(text) else {
                    filtered_text = true;
                    if last_fingerprint
                        .is_some_and(|last| last == ClipboardContent::text_fingerprint(text))
                    {
                        last_fingerprint = None;
                    }
                    continue;
                };
                content
            };
            let fingerprint = content.fingerprint();
            ensure!(
                !items.iter().any(|item| item.fingerprint == fingerprint),
                "duplicate clipboard entry"
            );
            // A rejected name must not discard an otherwise usable clip.
            // Rewrite normalized names under the same encrypted archive key.
            let label = normalize_label(&record.label).unwrap_or_default();
            filtered_text |= label != record.label;
            items.push_back(ClipboardItem {
                id: 0, // Session IDs are assigned by the repository at restore time.
                label,
                label_version: 0,
                fingerprint,
                thumbnail: content.thumbnail(),
                content,
                search: Arc::default(),
                pinned: record.pinned,
                captured_at: record.captured_at,
                archive_allowed: true,
            });
        }
        ensure!(
            payload.is_empty(),
            "unexpected data after clipboard entries"
        );
        Ok(Self {
            items,
            last_fingerprint,
            applied_clear: header.applied_clear,
            filtered_text,
        })
    }
}

#[cfg(test)]
pub(super) fn open_for_test(path: PathBuf) -> Result<(Archive, Snapshot)> {
    Archive::open_with(path, |_| Ok(Zeroizing::new(vec![42; KEY_LEN])))
}

#[cfg(test)]
mod tests {
    use super::super::labels::MAX_LABEL_CHARS;
    use super::*;

    fn item(content: ClipboardContent, pinned: bool) -> ClipboardItem {
        ClipboardItem {
            id: 1,
            label: String::new(),
            label_version: 0,
            fingerprint: content.fingerprint(),
            thumbnail: content.thumbnail(),
            content,
            search: Arc::default(),
            pinned,
            captured_at: 1_800_000_000,
            archive_allowed: true,
        }
    }

    #[test]
    fn archive_round_trips_text_images_and_the_last_observation() {
        verify_round_trip(open_for_test);
    }

    #[test]
    fn a_late_keyring_reply_is_still_accepted_after_the_warning() {
        let (send, receive) = mpsc::channel();
        let key = wait_for_key(
            &receive,
            || false,
            || send.send(Ok(Zeroizing::new(vec![42; KEY_LEN]))).unwrap(),
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(*key, [42; KEY_LEN]);
    }

    #[test]
    fn an_outstanding_keyring_prompt_can_still_be_cancelled_after_the_warning() {
        let (_send, receive) = mpsc::channel();
        let cancelled = std::cell::Cell::new(false);
        let result = wait_for_key(
            &receive,
            || cancelled.get(),
            || cancelled.set(true),
            Duration::ZERO,
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "clipboard keyring request cancelled"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires a disposable GNOME keyring and private D-Bus session"]
    fn restores_clipboard_with_secret_service() {
        assert_eq!(std::env::var("OKSYD_ISOLATED_KEYRING").as_deref(), Ok("1"));
        verify_round_trip(|path| Archive::open(path, || false, || {}));
    }

    fn verify_round_trip(open: fn(PathBuf) -> Result<(Archive, Snapshot)>) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("private/history");
        let (archive, first) = open(path.clone()).unwrap();
        assert!(first.items.is_empty());
        let text = "Clipboard notes\nSecond line 📝";
        let image = ClipboardImageData::from_rgba(2, 1, &[1, 2, 3, 255, 10, 20, 30, 0]).unwrap();
        let mut items = VecDeque::from([
            item(ClipboardContent::from_text(text).unwrap(), false),
            item(ClipboardContent::Image(image), true),
        ]);
        items[0].label = "Meeting \"notes\"".into();
        items[1].label = "界面草图 📌".into();
        items[1].label_version = 3;
        let snapshot = Snapshot {
            items,
            last_fingerprint: Some([9; 32]),
            applied_clear: Some([4; 16]),
            filtered_text: false,
        };
        archive.save(&snapshot).unwrap();
        let ciphertext = fs::read(&path).unwrap();
        for secret in [text, &snapshot.items[1].label] {
            assert!(
                !ciphertext
                    .windows(secret.len())
                    .any(|bytes| bytes == secret.as_bytes())
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        archive.save(&snapshot).unwrap();
        assert_ne!(fs::read(&path).unwrap(), ciphertext);
        drop(archive);
        let (_, restored) = open(path.clone()).unwrap();
        assert_eq!(restored.last_fingerprint, snapshot.last_fingerprint);
        assert_eq!(restored.applied_clear, snapshot.applied_clear);
        assert_eq!(restored.items.len(), snapshot.items.len());
        for (actual, expected) in restored.items.iter().zip(&snapshot.items) {
            assert!(actual.content == expected.content);
            assert!(actual.thumbnail == expected.thumbnail);
            assert_eq!(actual.fingerprint, expected.fingerprint);
            assert_eq!(actual.captured_at, expected.captured_at);
            assert_eq!(actual.pinned, expected.pinned);
            assert_eq!(actual.label, expected.label);
            assert_eq!(actual.label_version, 0);
        }
        Archive::erase(&path).unwrap();
        Archive::erase(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn old_records_and_full_length_names_fit_the_same_archive_format() {
        let mut snapshot = Snapshot::default();
        for index in 0..MAX_ITEMS {
            let content = ClipboardContent::from_text(&format!("Note {index}")).unwrap();
            snapshot.items.push_back(item(content, false));
        }
        let old = snapshot.encode().unwrap();
        assert!(!std::str::from_utf8(&old).unwrap().contains("label"));
        let unlabeled = Snapshot::decode(&old).unwrap();
        assert!(unlabeled.items.iter().all(|row| row.label.is_empty()));
        assert!(!unlabeled.filtered_text);

        let longest = "📌".repeat(MAX_LABEL_CHARS.into());
        for row in &mut snapshot.items {
            row.label.clone_from(&longest);
            row.label_version = u64::MAX;
        }
        let named = snapshot.encode().unwrap();
        assert!(named.len() - old.len() <= 25_400);
        assert!(
            !std::str::from_utf8(&named)
                .unwrap()
                .contains("label_version")
        );
        let loaded = Snapshot::decode(&named).unwrap();
        assert!(
            loaded
                .items
                .iter()
                .all(|row| row.label == longest && row.label_version == 0)
        );
        assert!(!loaded.filtered_text);
    }

    #[test]
    fn invalid_labels_are_removed_without_losing_content_pins_or_suppression() {
        let mut snapshot = Snapshot::default();
        let labels = [
            "123456",
            "Two\nlines",
            &"文".repeat(usize::from(MAX_LABEL_CHARS) + 1),
            " Name ",
        ];
        for (index, label) in labels.into_iter().enumerate() {
            let content = ClipboardContent::from_text(&format!("Note {index}")).unwrap();
            let mut row = item(content, true);
            row.label = label.into();
            snapshot.items.push_back(row);
        }
        snapshot.last_fingerprint = Some(snapshot.items[0].fingerprint);
        let restored = Snapshot::decode(&snapshot.encode().unwrap()).unwrap();
        assert!(restored.filtered_text);
        assert_eq!(restored.last_fingerprint, snapshot.last_fingerprint);
        assert_eq!(restored.items.len(), labels.len());
        for (row, original) in restored.items.iter().zip(&snapshot.items) {
            assert!(row.pinned && row.content == original.content);
        }
        let names: Vec<_> = restored
            .items
            .iter()
            .map(|row| row.label.as_str())
            .collect();
        assert_eq!(names, ["", "", "", "Name"]);
        let rewritten = Snapshot::decode(&restored.encode().unwrap()).unwrap();
        assert!(!rewritten.filtered_text);
    }

    #[test]
    fn unavailable_keys_and_authentication_failures_preserve_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history");
        let (archive, empty) = open_for_test(path.clone()).unwrap();
        archive.save(&empty).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        assert!(
            Archive::open_with(path.clone(), |allow_creation| {
                assert!(!allow_creation);
                bail!("key unavailable")
            })
            .is_err()
        );
        assert!(
            Archive::open_with(path.clone(), |_| Ok(Zeroizing::new(vec![1; KEY_LEN]))).is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        bytes[0] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert!(open_for_test(path.clone()).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::write(&path, b"short").unwrap();
        assert!(open_for_test(path.clone()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"short");
    }

    #[test]
    fn oversized_archive_is_rejected_before_touching_the_keyring() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history");
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_FILE as u64 + 1)
            .unwrap();
        assert!(Archive::open_with(path, |_| panic!("unexpected keyring access")).is_err());
    }

    #[test]
    fn restored_entries_obey_current_filters_and_content_limits() {
        let mut snapshot = Snapshot::default();
        snapshot
            .items
            .push_back(item(ClipboardContent::Text("123456".into()), true));
        let note = item(ClipboardContent::from_text("notes").unwrap(), false);
        snapshot.items.push_back(note.clone());
        snapshot.last_fingerprint = Some(note.fingerprint);
        let encoded = snapshot.encode().unwrap();
        let restored = Snapshot::decode(&encoded).unwrap();
        assert!(restored.filtered_text);
        assert_eq!(restored.last_fingerprint, snapshot.last_fingerprint);
        assert_eq!(restored.items.len(), 1);
        assert!(restored.items[0].content == note.content);
        assert!(Snapshot::decode(&encoded[..encoded.len() - 1]).is_err());
        snapshot.items.push_back(note);
        assert!(Snapshot::decode(&snapshot.encode().unwrap()).is_err());
        let bad_image = ClipboardImageData {
            width: 3,
            height: 1,
            bytes: [0; 4].into(),
        };
        snapshot.items.clear();
        snapshot
            .items
            .push_back(item(ClipboardContent::Image(bad_image), false));
        assert!(Snapshot::decode(&snapshot.encode().unwrap()).is_err());
    }
}
