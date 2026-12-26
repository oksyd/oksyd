//! Preview and copy derive the same result from the original, never from
//! preview text sent back by the UI.
use std::time::Duration;

use anyhow::{Result, bail};
use zeroize::{Zeroize, Zeroizing};

use super::{ClipboardHistory, link::clean_link, looks_sensitive};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Transformation {
    Trim,
    SingleLine,
    Dedent,
    CleanLink,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum TransformPreview {
    Ready(String),
    Unchanged,
    Protected,
}

impl ClipboardHistory {
    pub(crate) fn transform_preview(
        &self,
        id: u64,
        method: Transformation,
    ) -> Option<TransformPreview> {
        Some(method.apply(&self.text(id)?))
    }

    pub(crate) fn copy_transformed(
        &self,
        id: u64,
        method: Transformation,
        delay: Option<Duration>,
    ) -> Result<()> {
        self.copy_transformed_to(id, method, |text| self.write_text(text, delay))
    }

    fn copy_transformed_to(
        &self,
        id: u64,
        method: Transformation,
        send: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        let Some(TransformPreview::Ready(text)) = self.transform_preview(id, method) else {
            bail!("transformed clipboard text is unavailable");
        };
        self.write_derived_to(id, &Zeroizing::new(text), send)
    }
}

impl Transformation {
    fn apply(self, source: &str) -> TransformPreview {
        let mut text = match self {
            Self::Trim => source.trim().to_owned(),
            Self::SingleLine => {
                let mut line = String::with_capacity(source.len());
                for word in source.split_whitespace() {
                    if !line.is_empty() {
                        line.push(' ');
                    }
                    line.push_str(word);
                }
                line
            }
            Self::Dedent => dedent(source),
            Self::CleanLink => clean_link(source).unwrap_or_default(),
        };
        if text == source || text.trim().is_empty() {
            TransformPreview::Unchanged
        } else if looks_sensitive(&text) {
            text.zeroize();
            TransformPreview::Protected
        } else {
            TransformPreview::Ready(text)
        }
    }
}

fn dedent(text: &str) -> String {
    // Spaces and tabs must agree byte for byte. Never assume a tab width.
    let prefix = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| &line[..line.len() - line.trim_start_matches([' ', '\t']).len()])
        .reduce(|left, right| {
            let common = left
                .bytes()
                .zip(right.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            &left[..common]
        })
        .unwrap_or_default();
    text.split_inclusive('\n')
        .map(|line| line.strip_prefix(prefix).unwrap_or(line))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{ClipboardContent, ClipboardPoll, capture_text};
    use super::{
        ClipboardHistory,
        TransformPreview::{Protected, Ready, Unchanged},
        Transformation::{CleanLink, Dedent, SingleLine, Trim},
    };

    #[test]
    fn trim_and_single_line_handle_unicode_whitespace_without_changing_words() {
        let note = "\t🐈　 甲\r\n  B/β\u{a0}";
        assert_eq!(Trim.apply(note), Ready("🐈　 甲\r\n  B/β".into()));
        assert_eq!(SingleLine.apply(note), Ready("🐈 甲 B/β".into()));
        for method in [Trim, SingleLine, Dedent, CleanLink] {
            assert_eq!(method.apply("ordinary text"), Unchanged);
            assert_eq!(method.apply(" \t　\r\n"), Unchanged);
        }
    }

    #[test]
    fn dedent_preserves_line_endings_relative_indentation_and_trailing_spaces() {
        assert_eq!(
            Dedent.apply("\r\n \t  if 甲:\r\n \n \t\t🐈  \r\n \t\n \tend\r\n"),
            Ready("\r\n  if 甲:\r\n \n\t🐈  \r\n\nend\r\n".into())
        );
        assert_eq!(Dedent.apply("\tA\n    B"), Unchanged);
        assert_eq!(Dedent.apply("　A\n　B"), Unchanged);
        assert_eq!(Dedent.apply("  A"), Ready("A".into()));
    }

    #[test]
    fn changed_sensitive_text_and_unavailable_results_never_reach_the_writer() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Bearer\nexample");
        let id = history.summaries()[0].id;
        let reject = |method, expected| {
            assert_eq!(history.transform_preview(id, method), expected);
            assert!(
                history
                    .copy_transformed_to(id, method, |_| panic!("unexpected write"))
                    .is_err()
            );
        };
        reject(SingleLine, Some(Protected));
        reject(Trim, Some(Unchanged));
        history.remove(id);
        reject(SingleLine, None);
    }

    #[test]
    fn copying_a_clean_link_does_not_replace_the_original_or_record_the_result() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let original = "https://example.org/?utm_source=news&page=2#top";
        let clean = "https://example.org/?page=2#top";
        capture_text(&history, original);
        let id = history.summaries()[0].id;
        assert_eq!(
            history.transform_preview(id, CleanLink),
            Some(Ready(clean.into()))
        );
        history
            .copy_transformed_to(id, CleanLink, |value| {
                assert_eq!(value, clean);
                Ok(())
            })
            .unwrap();
        let echo = ClipboardContent::from_text(clean).unwrap();
        assert_eq!(
            history.record(history.observation_revision().unwrap(), echo),
            ClipboardPoll::Unchanged
        );
        assert_eq!(history.summaries().len(), 1);
        assert_eq!(history.text(id).as_deref(), Some(original));
    }
}
