//! A substring can be sensitive even when the complete note passed the filter.
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

use super::{ClipboardHistory, looks_sensitive};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExcerptStatus {
    Ready,
    Empty,
    Protected,
}

pub(crate) fn excerpt_status(text: &str, start: i32, end: i32) -> ExcerptStatus {
    match checked_excerpt(text, start, end) {
        Ok(_) => ExcerptStatus::Ready,
        Err(status) => status,
    }
}

fn checked_excerpt(text: &str, start: i32, end: i32) -> Result<&str, ExcerptStatus> {
    let start = usize::try_from(start).map_err(|_| ExcerptStatus::Empty)?;
    let end = usize::try_from(end).map_err(|_| ExcerptStatus::Empty)?;
    let selected = text
        .get(start..end)
        .filter(|value| !value.trim().is_empty())
        .ok_or(ExcerptStatus::Empty)?;
    if looks_sensitive(selected) {
        return Err(ExcerptStatus::Protected);
    }
    Ok(selected)
}

impl ClipboardHistory {
    pub(crate) fn copy_excerpt(
        &self,
        id: u64,
        start: i32,
        end: i32,
        delay: Option<Duration>,
    ) -> Result<()> {
        self.copy_excerpt_to(id, start, end, |text| self.write_text(text, delay))
    }

    fn copy_excerpt_to(
        &self,
        id: u64,
        start: i32,
        end: i32,
        send: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        let source = self.text(id).context("clipboard text is unavailable")?;
        let selected = checked_excerpt(&source, start, end)
            .map_err(|status| anyhow!("cannot copy clipboard excerpt ({status:?})"))?;
        self.write_derived_to(id, selected, send)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        ClipboardContent, ClipboardImageData, ClipboardPolicy, ClipboardPoll, capture_text,
    };
    use super::*;

    #[test]
    fn validation_accepts_only_nonblank_utf8_ranges() {
        let text = "甲🐈\n　";
        assert_eq!(excerpt_status(text, 3, 7), ExcerptStatus::Ready);
        for (start, end) in [
            (-1, 7),
            (0, -1),
            (0, 0),
            (7, 3),
            (7, 11),
            (1, 7),
            (0, 5),
            (0, i32::MAX),
        ] {
            assert_eq!(excerpt_status(text, start, end), ExcerptStatus::Empty);
        }
        assert_eq!(excerpt_status("Short", 0, 5), ExcerptStatus::Ready);
        assert_eq!(
            excerpt_status("Code 123456", 5, 11),
            ExcerptStatus::Protected
        );
    }

    #[test]
    fn protected_invalid_missing_and_image_selections_never_reach_the_writer() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Code 123456");
        let id = history.summaries()[0].id;
        let reject = |id, start, end| {
            let previous = history.read().last_fingerprint;
            assert!(
                history
                    .copy_excerpt_to(id, start, end, |_| panic!("unexpected clipboard write"))
                    .is_err()
            );
            assert_eq!(history.read().last_fingerprint, previous);
        };
        reject(id, 5, 11);
        reject(id, 4, 5);
        reject(id, 0, 12);
        history.remove(id);
        reject(id, 0, 4);
        let image = ClipboardImageData::from_rgba(1, 1, &[1, 2, 3, 255]).unwrap();
        history.record(
            history.observation_revision().unwrap(),
            ClipboardContent::Image(image),
        );
        reject(history.summaries()[0].id, 0, 1);
    }

    #[test]
    fn copy_preserves_exact_bytes_and_does_not_capture_or_reauthorize_the_excerpt() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let selected = "\t🐈 第一行\n第二行  ";
        capture_text(&history, selected);
        let note = format!("标题{selected}结尾");
        capture_text(&history, &note);
        let id = history.summaries()[0].id;
        capture_text(&history, "Later");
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
        let stale = history.observation_revision().unwrap();
        let start = i32::try_from("标题".len()).unwrap();
        let end = start + i32::try_from(selected.len()).unwrap();
        history
            .copy_excerpt_to(id, start, end, |value| {
                assert_eq!(value, selected);
                assert!(history.observation_revision().is_none());
                assert_eq!(
                    history.record(stale, ClipboardContent::from_text(value).unwrap()),
                    ClipboardPoll::Superseded
                );
                Ok(())
            })
            .unwrap();
        let echoed = ClipboardContent::from_text(selected).unwrap();
        assert_eq!(
            history.record(history.observation_revision().unwrap(), echoed),
            ClipboardPoll::Unchanged
        );
        assert_eq!(rows(), before);
        assert_eq!(history.text(id).unwrap().as_ref(), note);
    }

    #[test]
    fn failed_excerpt_write_does_not_suppress_the_next_external_copy() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Sample note");
        let id = history.summaries()[0].id;
        assert!(
            history
                .copy_excerpt_to(id, 0, 6, |_| anyhow::bail!("busy"))
                .is_err()
        );
        capture_text(&history, "Sample");
    }
}
