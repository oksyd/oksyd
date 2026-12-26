//! Labels belong to history entries. They never replace the copied content.
use super::{ClipboardHistory, has_hidden_controls, has_line_break, looks_sensitive};

pub(crate) const MAX_LABEL_CHARS: u8 = 48;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LabelError {
    TooLong,
    Invalid,
    Protected,
    Missing,
    Changed,
}

pub(super) fn normalize_label(input: &str) -> Result<String, LabelError> {
    // Reject controls at the edges too. A pasted newline must not silently
    // turn into a request to clear a name.
    if has_line_break(input) || has_hidden_controls(input) {
        return Err(LabelError::Invalid);
    }
    let label = input.trim();
    if label.chars().nth(MAX_LABEL_CHARS.into()).is_some() {
        return Err(LabelError::TooLong);
    }
    if looks_sensitive(label) {
        return Err(LabelError::Protected);
    }
    Ok(label.to_owned())
}

impl ClipboardHistory {
    pub(crate) fn label(&self, id: u64) -> Option<(String, u64)> {
        let entries = self.read();
        let item = entries.items.iter().find(|item| item.id == id)?;
        Some((item.label.clone(), item.label_version))
    }

    pub(crate) fn rename(&self, id: u64, expected: u64, input: &str) -> Result<(), LabelError> {
        let label = normalize_label(input)?;
        let mut entries = self.write();
        let policy = entries.policy;
        let item = entries
            .items
            .iter_mut()
            .find(|item| item.id == id)
            .ok_or(LabelError::Missing)?;
        if item.label_version != expected {
            return Err(LabelError::Changed);
        }
        if item.label != label {
            item.label_version = expected.checked_add(1).ok_or(LabelError::Changed)?;
            item.label = label;
            if item.can_save(policy) {
                entries.changed();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        ClipboardContent, ClipboardImageData, ClipboardPolicy, ClipboardPoll, capture_text,
    };
    use super::*;

    #[test]
    fn labels_preserve_interior_spaces_and_count_original_unicode_scalars() {
        let label = "文档  № 3 👩‍💻";
        assert_eq!(normalize_label(&format!("　{label}  ")).unwrap(), label);
        assert_eq!(normalize_label("　 ").unwrap(), "");
        let full = "📌".repeat(MAX_LABEL_CHARS.into());
        assert_eq!(normalize_label(&format!(" {full} ")).unwrap(), full);
        assert_eq!(
            normalize_label(&format!("{full}字")),
            Err(LabelError::TooLong)
        );
    }

    #[test]
    fn labels_reject_controls_at_any_position_and_filter_sensitive_names() {
        for input in [
            "\n",
            "a\r\nb",
            "a\u{85}",
            "\u{2028}x",
            "a\u{2029}b",
            "a\t",
            "\0a",
            "\u{1b}",
            "b\u{200b}",
            "\u{202e}txt",
            "a\u{2066}b",
            "a\u{feff}",
        ] {
            assert_eq!(normalize_label(input), Err(LabelError::Invalid));
        }
        for input in [" 123456 ", "ghp_abcdefghijklmnop"] {
            assert!(matches!(normalize_label(input), Err(LabelError::Protected)));
        }
    }

    #[test]
    fn stale_edits_cannot_overwrite_another_name_or_follow_a_replacement() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "First");
        let id = history.summaries()[0].id;
        assert_eq!(history.label(id), Some((String::new(), 0)));
        history.rename(id, 0, "Draft").unwrap();
        history.rename(id, 1, " Draft ").unwrap();
        assert_eq!(history.rename(id, 0, "Old"), Err(LabelError::Changed));
        assert_eq!(history.rename(id, 1, "123456"), Err(LabelError::Protected));
        assert_eq!(history.label(id), Some(("Draft".into(), 1)));
        history.rename(id, 1, "").unwrap();
        assert_eq!(history.label(id), Some((String::new(), 2)));
        assert_eq!(history.rename(id, 0, "Old"), Err(LabelError::Changed));
        assert!(history.remove(id));
        capture_text(&history, "Other");
        capture_text(&history, "First");
        assert_eq!(history.rename(id, 2, "New"), Err(LabelError::Missing));
        assert!(history.label(id).is_none());
        assert_eq!(
            history.label(history.summaries()[0].id),
            Some((String::new(), 0))
        );
    }

    #[test]
    fn renaming_text_and_images_preserves_order_age_content_pins_and_consent() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Note");
        history.write().items[0].captured_at -= 1_200;
        let image = ClipboardImageData::from_rgba(1, 1, &[1, 2, 3, 255]).unwrap();
        assert_eq!(
            history.record(
                history.observation_revision().unwrap(),
                ClipboardContent::Image(image)
            ),
            ClipboardPoll::Captured
        );
        let image_id = history.summaries()[0].id;
        history.toggle_pin(image_id);
        let mut policy = ClipboardPolicy::default();
        policy.persistent = true;
        history.configure_with_consent(true, policy, false);
        let before = history.read().items.clone();
        let last = history.read().last_fingerprint;
        history.rename(before[1].id, 0, "Notes").unwrap();
        history.rename(image_id, 0, "Screenshot").unwrap();
        assert_eq!(history.label(image_id), Some(("Screenshot".into(), 1)));
        let entries = history.read();
        assert_eq!(entries.last_fingerprint, last);
        assert_eq!(entries.items.len(), before.len());
        for (item, original) in entries.items.iter().zip(before) {
            assert_eq!(item.id, original.id);
            assert_eq!(item.captured_at, original.captured_at);
            assert_eq!(item.pinned, original.pinned);
            assert_eq!(item.fingerprint, original.fingerprint);
            assert!(item.content == original.content);
            assert!(item.thumbnail == original.thumbnail);
            assert!(!item.archive_allowed);
        }
    }
}
