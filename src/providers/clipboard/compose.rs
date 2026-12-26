//! Join live selections in the order chosen by the user. Both preview and
//! copy check the entire result, including text beyond the preview boundary.
use std::{collections::HashSet, fmt, time::Duration};

use anyhow::Result;
use zeroize::Zeroizing;

use super::{ClipboardContent, ClipboardHistory, MAX_ITEMS, MAX_TEXT_BYTES, looks_sensitive};

pub(crate) const JOIN_SEPARATORS: [&str; 5] = ["\n", "\n\n", " ", "", ", "];
const PREVIEW_CHARS: usize = 512;

pub(crate) struct JoinedInfo {
    pub(crate) characters: usize,
    pub(crate) preview: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum JoinError {
    Invalid,
    Missing,
    TooLarge,
    Protected,
}

impl fmt::Display for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid clipboard selection or separator",
            Self::Missing => "a selected clipboard item is no longer available",
            Self::TooLarge => "combined clipboard text exceeds the size limit",
            Self::Protected => "combined clipboard text was blocked by the privacy filter",
        })
    }
}

impl std::error::Error for JoinError {}

impl ClipboardHistory {
    pub(crate) fn joined_info(
        &self,
        ids: &[u64],
        separator: &str,
    ) -> Result<JoinedInfo, JoinError> {
        let text = self.compose(ids, separator)?;
        Ok(JoinedInfo {
            characters: text.chars().count(),
            preview: text.chars().take(PREVIEW_CHARS).collect(),
        })
    }

    pub(crate) fn copy_joined(
        &self,
        ids: &[u64],
        separator: &str,
        delay: Option<Duration>,
    ) -> Result<()> {
        self.copy_joined_to(ids, separator, |text| self.write_text(text, delay))
    }

    fn copy_joined_to(
        &self,
        ids: &[u64],
        separator: &str,
        send: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        let text = self.compose(ids, separator)?;
        let fingerprint = ClipboardContent::text_fingerprint(&text);
        self.write_selection(
            |entries| {
                // Contents are immutable for a given ID, but an item can be
                // deleted or expire while another desktop write is pending.
                if ids
                    .iter()
                    .any(|&id| !entries.items.iter().any(|item| item.id == id))
                {
                    return Err(JoinError::Missing.into());
                }
                Ok((text, fingerprint))
            },
            |text| send(text),
        )
        .map(drop)
    }

    fn compose(&self, ids: &[u64], separator: &str) -> Result<Zeroizing<String>, JoinError> {
        if !(2..=MAX_ITEMS).contains(&ids.len())
            || !JOIN_SEPARATORS.contains(&separator)
            || ids.iter().collect::<HashSet<_>>().len() != ids.len()
        {
            return Err(JoinError::Invalid);
        }
        let text = {
            let entries = self.read();
            let mut pieces = Vec::with_capacity(ids.len());
            let mut bytes = separator.len() * (ids.len() - 1);
            for &id in ids {
                let item = entries
                    .items
                    .iter()
                    .find(|item| item.id == id)
                    .ok_or(JoinError::Missing)?;
                let ClipboardContent::Text(text) = &item.content else {
                    return Err(JoinError::Invalid);
                };
                bytes += text.len();
                if bytes > MAX_TEXT_BYTES {
                    return Err(JoinError::TooLarge);
                }
                pieces.push(text.as_ref());
            }
            Zeroizing::new(pieces.join(separator))
        };
        if looks_sensitive(&text) {
            return Err(JoinError::Protected);
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ClipboardImageData, ClipboardPolicy, ClipboardPoll, tests::capture_text};
    use super::*;

    fn selection<const N: usize>(texts: [&str; N]) -> (ClipboardHistory, [u64; N]) {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let ids = texts.map(|text| {
            capture_text(&history, text);
            history.read().items[0].id
        });
        (history, ids)
    }

    fn rejected(history: &ClipboardHistory, ids: &[u64], separator: &str, reason: JoinError) {
        assert_eq!(history.joined_info(ids, separator).err(), Some(reason));
        let error = history
            .copy_joined_to(ids, separator, |_| {
                panic!("invalid selection reached the clipboard")
            })
            .unwrap_err();
        assert_eq!(error.downcast_ref::<JoinError>(), Some(&reason));
    }

    #[test]
    fn join_preserves_order_whitespace_and_all_supported_separators() {
        let (history, [first, second, third]) = selection(["  甲\n乙", "line\t", "🐈"]);
        let ids = [second, third, first];
        for separator in ["\n", "\n\n", " ", "", ", "] {
            let expected = format!("line\t{separator}🐈{separator}  甲\n乙");
            let info = history.joined_info(&ids, separator).unwrap();
            assert_eq!(info.characters, expected.chars().count());
            assert_eq!(info.preview, expected);
            history
                .copy_joined_to(&ids, separator, |text| {
                    assert_eq!(text, expected);
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn selection_must_still_contain_distinct_live_texts_when_copied() {
        let (history, ids) = selection(["First", "Second"]);
        for invalid in [&ids[..0], &ids[..1], &[ids[0], ids[0]]] {
            rejected(&history, invalid, " ", JoinError::Invalid);
        }
        for invalid in ["\t", ",", "\r\n", "\n\n\n"] {
            rejected(&history, &ids, invalid, JoinError::Invalid);
        }
        let image = ClipboardImageData::from_rgba(1, 1, &[1, 2, 3, 255]).unwrap();
        history.record(
            history.observation_revision().unwrap(),
            ClipboardContent::Image(image),
        );
        let image_id = history.read().items[0].id;
        rejected(&history, &[ids[0], image_id], " ", JoinError::Invalid);
        assert!(history.joined_info(&ids, " ").is_ok());
        history.remove(ids[1]);
        rejected(&history, &ids, " ", JoinError::Missing);
    }

    #[test]
    fn preview_is_character_bounded_but_the_write_limit_counts_utf8_bytes() {
        let text = "界".repeat((MAX_TEXT_BYTES - 1) / 3);
        let (history, ids) = selection([&text, "!"]);
        let info = history.joined_info(&ids, "").unwrap();
        assert_eq!(info.characters, text.chars().count() + 1);
        assert_eq!(info.preview, "界".repeat(PREVIEW_CHARS));
        history
            .copy_joined_to(&ids, "", |value| {
                assert_eq!(value.len(), MAX_TEXT_BYTES);
                assert!(value.ends_with('!'));
                Ok(())
            })
            .unwrap();
        rejected(&history, &ids, " ", JoinError::TooLarge);
    }

    #[test]
    fn a_secret_formed_by_joining_is_blocked_even_beyond_the_preview() {
        let (history, ids) = selection(["123", "456"]);
        rejected(&history, &ids, "", JoinError::Protected);
        let prefix = format!("{}\npass", "x".repeat(PREVIEW_CHARS));
        let (history, ids) = selection([&prefix, "word=example"]);
        rejected(&history, &ids, "", JoinError::Protected);
    }

    #[test]
    fn joining_does_not_capture_a_new_item_or_reauthorize_a_matching_old_one() {
        let (history, [a, b, _]) = selection(["One", "Two", "One, Two"]);
        let mut policy = ClipboardPolicy::default();
        policy.persistent = true;
        history.configure_with_consent(true, policy, false);
        let rows = || {
            history
                .summaries()
                .into_iter()
                .map(|item| (item.id, item.captured_at, item.can_save))
                .collect::<Vec<_>>()
        };
        let before = rows();
        for separator in ["\n", ", "] {
            let stale = history.observation_revision().unwrap();
            history
                .copy_joined_to(&[a, b], separator, |text| {
                    assert!(history.observation_revision().is_none());
                    assert_eq!(
                        history.record(stale, ClipboardContent::from_text(text).unwrap()),
                        ClipboardPoll::Superseded
                    );
                    Ok(())
                })
                .unwrap();
            let observed = ClipboardContent::from_text(&format!("One{separator}Two")).unwrap();
            assert_eq!(
                history.record(history.observation_revision().unwrap(), observed),
                ClipboardPoll::Unchanged
            );
            assert_eq!(rows(), before);
        }
    }

    #[test]
    fn failed_join_does_not_suppress_a_later_external_copy() {
        let (history, ids) = selection(["One", "Two"]);
        let previous = history.read().last_fingerprint;
        assert!(
            history
                .copy_joined_to(&ids, " ", |_| anyhow::bail!("busy"))
                .is_err()
        );
        assert_eq!(history.read().last_fingerprint, previous);
        capture_text(&history, "One Two");
    }
}
