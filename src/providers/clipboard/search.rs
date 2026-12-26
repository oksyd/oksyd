//! Clipboard results keep capture order. A search may reveal an excerpt from
//! a matching item, while masked lists are built from metadata alone.
use super::{
    ClipboardContent, ClipboardHistory, ClipboardImageData, ClipboardItem, ClipboardItemSummary,
    ClipboardKind, ClipboardPolicy, ClipboardPreview,
};

const TITLE_CHARS: usize = 96;
const PREVIEW_CHARS: usize = 720;

pub(crate) struct MatchPosition {
    // Half-open UTF-8 byte range in the original selection.
    pub(crate) start: i32,
    pub(crate) end: i32,
    pub(crate) index: i32,
    pub(crate) count: i32,
}

impl ClipboardItem {
    fn metadata(&self, policy: ClipboardPolicy) -> ClipboardItemSummary {
        ClipboardItemSummary {
            id: self.id,
            kind: match self.content {
                ClipboardContent::Text(_) => ClipboardKind::Text,
                ClipboardContent::Image(_) => ClipboardKind::Image,
            },
            label: String::new(),
            title: String::new(),
            subtitle: String::new(),
            pinned: self.pinned,
            can_save: self.can_save(policy),
            captured_at: self.captured_at,
        }
    }
}

impl ClipboardHistory {
    pub(crate) fn masked_summaries(&self) -> Vec<ClipboardItemSummary> {
        let entries = self.read();
        entries
            .items
            .iter()
            .map(|item| item.metadata(entries.policy))
            .collect()
    }

    #[must_use]
    pub fn summaries(&self) -> Vec<ClipboardItemSummary> {
        self.search("")
    }

    /// Each word must occur in the name or the original selection, in any order.
    #[must_use]
    pub fn search(&self, query: &str) -> Vec<ClipboardItemSummary> {
        let query = query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        // Drop the lock before folding or formatting any text. The bounded
        // snapshot holds names and shared handles, never thumbnails.
        let items: Vec<_> = {
            let entries = self.read();
            entries
                .items
                .iter()
                .map(|item| {
                    let mut summary = item.metadata(entries.policy);
                    summary.label.clone_from(&item.label);
                    (summary, item.content.clone())
                })
                .collect()
        };
        items
            .into_iter()
            .filter_map(|(mut summary, content)| {
                match content {
                    ClipboardContent::Image(image) => {
                        summary.title = image_title(&image, &summary.label, &words)?;
                    }
                    ClipboardContent::Text(text) => {
                        let hit = match_text(&text, &summary.label, &words)?;
                        summary.title = hit.title;
                        if let Some(deep) = hit.focus.filter(|hit| !hit.visible) {
                            let start = context_start(&text, deep.offset, 6, 0);
                            summary.subtitle = single_line_preview(&text[start..], TITLE_CHARS - 2);
                            if start > 0 {
                                summary.subtitle.insert(0, '…');
                            }
                        }
                    }
                }
                Some(summary)
            })
            .collect()
    }

    #[must_use]
    pub fn preview(&self, id: u64) -> Option<ClipboardPreview> {
        self.matching_preview(id, "")
    }

    fn search_item(&self, id: u64) -> Option<(ClipboardContent, String)> {
        let entries = self.read();
        let item = entries.items.iter().find(|item| item.id == id)?;
        Some((item.content.clone(), item.label.clone()))
    }

    // Steps are relative to the excerpt, but the displayed index is in
    // document order. No selection text crosses this boundary.
    pub(crate) fn match_position(&self, id: u64, query: &str, step: i32) -> Option<MatchPosition> {
        let (ClipboardContent::Text(text), label) = self.search_item(id)? else {
            return None;
        };
        let query = query.to_lowercase();
        let mut words = query.split_whitespace().collect::<Vec<_>>();
        if words.is_empty() {
            return None;
        }
        words.sort_unstable();
        words.dedup();
        let title = single_line_preview(&text, TITLE_CHARS);
        let folded = text.to_lowercase();
        // One slot per byte bounds space even for many overlapping words.
        let mut ends = vec![0; folded.len()];
        let preferred = find_words(title, &folded, &label, &words, Some(&mut ends))?
            .focus?
            .offset;
        let remap = !text.is_ascii() && text.as_ref() != folded;
        let mut occurrences = Vec::new();
        let mut base = 0;
        let mut offset = 0;
        for (start, ch) in text.char_indices() {
            let next = offset + if remap { folded_len(ch) } else { ch.len_utf8() };
            // Different terms can hit the same original character, including
            // separate parts of a lowercase expansion. Visit it only once.
            let end = *ends[offset..next].iter().max()?;
            if end != 0 {
                if (offset..next).contains(&preferred) {
                    base = occurrences.len();
                }
                occurrences.push((start, end));
            }
            offset = next;
        }
        let count = i32::try_from(occurrences.len()).ok()?;
        let index = (i32::try_from(base).ok()? + step.rem_euclid(count)) % count;
        let (start, mut end) = occurrences[usize::try_from(index).ok()?];
        if remap {
            let last = source_offset(&text, end - 1);
            end = last + text[last..].chars().next()?.len_utf8();
        }
        Some(MatchPosition {
            start: i32::try_from(start).ok()?,
            end: i32::try_from(end).ok()?,
            index: index + 1,
            count,
        })
    }

    pub(crate) fn matching_preview(&self, id: u64, query: &str) -> Option<ClipboardPreview> {
        let (content, label) = self.search_item(id)?;
        let query = query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        Some(match content {
            ClipboardContent::Image(image) => {
                if !words.is_empty() {
                    image_title(&image, &label, &words)?;
                }
                ClipboardPreview::Image(image)
            }
            ClipboardContent::Text(text) => {
                let snippet = if !words.is_empty()
                    && let Some(hit) = match_text(&text, &label, &words)?.focus
                {
                    let start = context_start(&text, hit.offset, 64, 1);
                    multiline_preview(&text, start, PREVIEW_CHARS - 2)
                } else {
                    multiline_preview(&text, 0, PREVIEW_CHARS)
                };
                ClipboardPreview::Text(snippet)
            }
        })
    }
}

fn image_title(image: &ClipboardImageData, label: &str, words: &[&str]) -> Option<String> {
    let title = format!("{} × {}", image.width, image.height);
    if !words.is_empty() {
        let compact = format!("{}x{}", image.width, image.height);
        let label = label.to_lowercase();
        if !words
            .iter()
            .all(|&word| title.contains(word) || compact.contains(word) || label.contains(word))
        {
            return None;
        }
    }
    Some(title)
}

struct TextMatch {
    title: String,
    // A name alone can qualify an item without providing a text location.
    focus: Option<Hit>,
}

// Prefer hits outside the visible heading, then document order.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Hit {
    visible: bool,
    offset: usize,
}

fn match_text(text: &str, label: &str, words: &[&str]) -> Option<TextMatch> {
    let title = single_line_preview(text, TITLE_CHARS);
    if words.is_empty() {
        return Some(TextMatch { title, focus: None });
    }
    let folded = text.to_lowercase();
    let mut result = find_words(title, &folded, label, words, None)?;
    if !text.is_ascii()
        && text != folded
        && let Some(hit) = &mut result.focus
    {
        hit.offset = source_offset(text, hit.offset);
    }
    Some(result)
}

fn find_words(
    title: String,
    folded: &str,
    label: &str,
    words: &[&str],
    mut ends: Option<&mut [usize]>,
) -> Option<TextMatch> {
    // Measure against the part likely to fit on a narrow row. A hit
    // farther along even a single line deserves its own excerpt.
    let heading = title.chars().take(18).collect::<String>().to_lowercase();
    let label = label.to_lowercase();
    let mut focus = None;
    for &word in words {
        let mut hits = folded.match_indices(word).peekable();
        let Some(&(offset, _)) = hits.peek() else {
            if !label.contains(word) {
                return None;
            }
            continue;
        };
        let hit = Hit {
            visible: heading.contains(word),
            offset,
        };
        focus = Some(focus.map_or(hit, |previous| hit.min(previous)));
        if let Some(ends) = ends.as_deref_mut() {
            for (at, _) in hits {
                ends[at] = ends[at].max(at + word.len());
            }
        }
    }
    Some(TextMatch { title, focus })
}

pub(super) fn folded_len(ch: char) -> usize {
    ch.to_lowercase().map(char::len_utf8).sum()
}

// Lowercasing may expand one character into several (e.g. İ). Map just the
// chosen hit back to the original UTF-8 boundary instead of indexing every byte.
pub(super) fn source_offset(text: &str, folded_offset: usize) -> usize {
    let mut bytes = 0;
    for (index, ch) in text.char_indices() {
        bytes += folded_len(ch);
        if bytes > folded_offset {
            return index;
        }
    }
    text.len()
}

fn context_start(text: &str, offset: usize, characters: usize, lines: usize) -> usize {
    let prefix = &text[..offset];
    let start = prefix
        .char_indices()
        .rev()
        .nth(characters - 1)
        .map_or(0, |(at, _)| at);
    prefix[start..]
        .rmatch_indices('\n')
        .nth(lines)
        .map_or(start, |(at, _)| start + at + 1)
}

fn multiline_preview(text: &str, start: usize, limit: usize) -> String {
    let tail = &text[start..];
    let end = tail
        .char_indices()
        .nth(limit)
        .map_or(tail.len(), |(at, _)| at);
    let mut preview = String::new();
    if start > 0 {
        preview.push('…');
    }
    preview.push_str(&tail[..end]);
    if end < tail.len() {
        preview.push('…');
    }
    preview
}

fn single_line_preview(text: &str, max_characters: usize) -> String {
    let mut output = String::new();
    let mut length = 0;
    for character in text.chars() {
        if length == max_characters {
            output.push('…');
            break;
        }
        if character.is_whitespace() {
            if output.ends_with(' ') {
                continue;
            }
            output.push(' ');
        } else if character.is_control() {
            continue;
        } else {
            output.push(character);
        }
        length += 1;
    }
    output.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::super::tests::capture_text;
    use super::*;

    fn byte_range(hit: &MatchPosition) -> std::ops::Range<usize> {
        usize::try_from(hit.start).unwrap()..usize::try_from(hit.end).unwrap()
    }

    #[test]
    fn search_matches_every_word_in_any_order_and_keeps_capture_order() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "文档\nÜberblick");
        capture_text(&history, "文档");
        capture_text(&history, "ÜBERBLICK — 新文档");
        let matches = history.search("  文档\t\n über  ");
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].title, "ÜBERBLICK — 新文档");
        assert_eq!(matches[1].title, "文档 Überblick");
        assert!(matches.iter().all(|item| item.subtitle.is_empty()));
        assert_eq!(history.search("　\t ").len(), 3);
        assert!(history.search("文档 none").is_empty());
    }

    #[test]
    fn deep_terms_show_the_same_unicode_context_in_both_surfaces() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let original = format!(
            "Header\n{}\n前一行\n项目 🐈 ÖFFNEN 这里\n后一行\n{}",
            "İ".repeat(900),
            "其他行\n".repeat(360)
        );
        capture_text(&history, &original);
        let summary = &history.search("header 这里 öffnen")[0];
        assert_eq!(summary.title, history.summaries()[0].title);
        assert!(summary.subtitle.starts_with("…项目 🐈 ÖFFNEN 这里"));
        assert!(!summary.subtitle.contains('\n'));
        assert!(summary.subtitle.chars().count() <= TITLE_CHARS);
        let ClipboardPreview::Text(preview) = history
            .matching_preview(summary.id, "这里 header öffnen")
            .unwrap()
        else {
            panic!("expected matching text");
        };
        assert!(preview.starts_with("…前一行\n项目 🐈 ÖFFNEN 这里\n后一行"));
        assert!(preview.ends_with('…'));
        assert!(preview.chars().count() <= PREVIEW_CHARS);
        assert!(
            history
                .matching_preview(summary.id, "header absent")
                .is_none()
        );
        let hit = history
            .match_position(summary.id, "这里 header öffnen", 0)
            .unwrap();
        let range = byte_range(&hit);
        assert_eq!(
            &original[..range.start],
            original.split_once("ÖFFNEN").unwrap().0
        );
        assert_eq!(&original[range], "ÖFFNEN");
        assert_eq!((hit.index, hit.count), (2, 3));
        assert_eq!(history.text(summary.id).unwrap().as_ref(), original);
    }

    #[test]
    fn a_name_can_complete_a_query_but_only_original_text_provides_positions() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let text = format!("Header\n{}\n项目 🐈 ÖFFNEN 这里", "İ".repeat(900));
        capture_text(&history, &text);
        let original = &history.summaries()[0];
        let id = original.id;
        history.rename(id, 0, "Pläne Header").unwrap();
        let named = &history.search("PLÄNE")[0];
        assert_eq!(named.title, original.title);
        assert_eq!(named.label, "Pläne Header");
        assert_eq!(named.subtitle, "");
        assert!(history.match_position(id, "PLÄNE", 0).is_none());
        let Some(ClipboardPreview::Text(preview)) = history.matching_preview(id, "PLÄNE") else {
            panic!("expected the original preview");
        };
        assert_eq!(preview, multiline_preview(&text, 0, PREVIEW_CHARS));
        let mixed = "öffnen PLÄNE header";
        let row = &history.search(mixed)[0];
        assert_eq!(row.title, original.title);
        assert!(row.subtitle.contains("ÖFFNEN"));
        let Some(ClipboardPreview::Text(preview)) = history.matching_preview(id, mixed) else {
            panic!("expected a deep match");
        };
        assert!(preview.ends_with("项目 🐈 ÖFFNEN 这里"));
        let hit = history.match_position(id, mixed, 0).unwrap();
        assert_eq!((hit.index, hit.count), (2, 2));
        assert_eq!(&text[byte_range(&hit)], "ÖFFNEN");
        let first = history.match_position(id, mixed, 1).unwrap();
        assert_eq!(&text[byte_range(&first)], "Header");
        history.rename(id, 1, "").unwrap();
        assert!(history.search(mixed).is_empty());
        assert!(history.match_position(id, mixed, 0).is_none());
        assert!(history.matching_preview(id, mixed).is_none());
        assert_eq!(history.text(id).as_deref(), Some(text.as_str()));
    }

    #[test]
    fn match_steps_wrap_from_the_excerpt_and_preserve_original_case() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let text = "Note from yesterday\nAlpha note ALPHA";
        capture_text(&history, text);
        let id = history.summaries()[0].id;
        for (step, index, expected) in [
            (0, 2, "Alpha"),
            (1, 3, "note"),
            (2, 4, "ALPHA"),
            (3, 1, "Note"),
            (-1, 1, "Note"),
            (-2, 4, "ALPHA"),
            (i32::MAX, 1, "Note"),
            (i32::MIN, 2, "Alpha"),
        ] {
            let hit = history
                .match_position(id, "NOTE alpha Note AL", step)
                .unwrap();
            assert_eq!((hit.index, hit.count), (index, 4));
            assert_eq!(&text[byte_range(&hit)], expected);
        }
        assert_eq!(history.text(id).unwrap().as_ref(), text);
    }

    #[test]
    fn hits_in_lowercase_expansions_share_one_source_character() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        let text = "🐈İ 一行\nİstanbul";
        capture_text(&history, text);
        let id = history.summaries()[0].id;
        let query = "i \u{307} İ";
        let first = history.match_position(id, query, 0).unwrap();
        assert_eq!((first.index, first.count), (1, 2));
        assert_eq!(&text[..byte_range(&first).start], "🐈");
        assert_eq!(&text[byte_range(&first)], "İ");
        let second = history.match_position(id, query, -1).unwrap();
        assert_eq!(&text[..byte_range(&second).start], "🐈İ 一行\n");
        assert_eq!(&text[byte_range(&second)], "İ");
        let expanded = history.match_position(id, "\u{307}stan", 0).unwrap();
        assert_eq!(&text[byte_range(&expanded)], "İstan");
    }

    #[test]
    fn match_navigation_requires_a_live_text_item_and_all_terms() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Known words");
        let id = history.summaries()[0].id;
        for query in ["", "　\n", "unknown", "known absent"] {
            assert!(history.match_position(id, query, 1).is_none());
        }
        history.remove(id);
        assert!(history.match_position(id, "words", 0).is_none());
    }

    #[test]
    fn narrow_rows_show_the_match_near_the_start_even_on_long_lines() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, &format!("{}搜索结果", "汉".repeat(1_000)));
        assert_eq!(history.search("搜索")[0].subtitle, "…汉汉汉汉汉汉搜索结果");
    }

    #[test]
    fn masked_rows_keep_only_metadata_for_both_kinds() {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "Private note");
        let id = history.summaries()[0].id;
        history.rename(id, 0, "Personal document").unwrap();
        history.toggle_pin(id);
        let image = ClipboardImageData::from_rgba(1, 1, &[1, 2, 3, 255]).unwrap();
        history.record(
            history.observation_revision().unwrap(),
            ClipboardContent::Image(image),
        );
        let image_id = history.summaries()[0].id;
        history.rename(image_id, 0, "Draft 图标").unwrap();
        for query in ["图标 1X1 draft", "1 × DRAFT"] {
            let images = history.search(query);
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].title, "1 × 1");
            assert_eq!(images[0].label, "Draft 图标");
            assert!(matches!(
                history.matching_preview(image_id, query),
                Some(ClipboardPreview::Image(_))
            ));
        }
        assert!(history.search("draft 2x2").is_empty());
        assert!(history.matching_preview(image_id, "draft 2x2").is_none());
        let rows = history.masked_summaries();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, ClipboardKind::Image);
        assert_eq!(rows[1].kind, ClipboardKind::Text);
        assert_eq!(rows[1].id, id);
        assert!(rows[1].pinned);
        assert!(rows.iter().all(|item| item.label.is_empty()
            && item.title.is_empty()
            && item.subtitle.is_empty()));
        assert!(history.matching_preview(rows[0].id, "missing").is_none());
        assert!(history.match_position(rows[0].id, "1x1", 0).is_none());
        assert!(matches!(
            history.matching_preview(rows[0].id, "1x1"),
            Some(ClipboardPreview::Image(_))
        ));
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
    fn previews_collapse_whitespace_and_bound_display() {
        assert_eq!(single_line_preview("hello\n  world", 20), "hello world");
        assert_eq!(single_line_preview("abcdef", 3), "abc…");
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
}
