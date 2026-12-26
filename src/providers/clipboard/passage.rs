//! Literal search inside a single note. Only source offsets and metadata
//! leave the provider, and only the chosen excerpt needs a sensitivity check.
use std::ops::Range;

use super::{
    ClipboardHistory, ExcerptStatus, excerpt_status,
    search::{folded_len, source_offset},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PassageUnit {
    Match,
    Line,
    Paragraph,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Passage {
    pub(crate) start: i32,
    pub(crate) end: i32,
    pub(crate) index: i32,
    pub(crate) count: i32,
    pub(crate) characters: i32,
    pub(crate) line: i32,
    pub(crate) status: ExcerptStatus,
}

impl ClipboardHistory {
    pub(crate) fn passage(
        &self,
        id: u64,
        query: &str,
        case_sensitive: bool,
        unit: PassageUnit,
        step: i32,
        anchor: i32,
    ) -> Option<Passage> {
        if query.is_empty() && unit == PassageUnit::Match {
            return None;
        }
        let text = self.text(id)?;
        let folded = (!query.is_empty() && !case_sensitive)
            .then(|| (text.to_lowercase(), query.to_lowercase()));
        let (body, needle) = folded
            .as_ref()
            .map_or((text.as_ref(), query), |(body, needle)| {
                (body.as_str(), needle.as_str())
            });
        let remap = !text.is_ascii() && body != text.as_ref();
        let mut anchor = usize::try_from(anchor).unwrap_or_default();
        if remap {
            anchor = text[..text.floor_char_boundary(anchor)]
                .chars()
                .map(folded_len)
                .sum();
        }

        // Two linear walks avoid allocating an offset table for frequent hits.
        // A half-open range ending exactly at the anchor precedes it.
        let mut spans = passages(body, needle, unit);
        let mut count = 0;
        let mut base = 0;
        for span in spans.clone() {
            count += 1;
            base += i32::from(span.end <= anchor);
        }
        if count == 0 {
            return None;
        }
        let index = (base + step.rem_euclid(count)) % count;
        let mut span = spans.nth(usize::try_from(index).ok()?)?;
        if remap {
            // A partial hit inside a lowercase expansion still selects the
            // entire original scalar, including the final character.
            span.start = source_offset(&text, span.start);
            let last = source_offset(&text, span.end - 1);
            span.end = last + text[last..].chars().next()?.len_utf8();
        }
        let start = i32::try_from(span.start).ok()?;
        let end = i32::try_from(span.end).ok()?;
        Some(Passage {
            start,
            end,
            index: index + 1,
            count,
            line: i32::try_from(text[..span.start].split('\n').count()).ok()?,
            characters: i32::try_from(text[span].chars().count()).ok()?,
            status: excerpt_status(&text, start, end),
        })
    }
}

fn passages<'a>(
    text: &'a str,
    query: &'a str,
    unit: PassageUnit,
) -> impl Iterator<Item = Range<usize>> + Clone + 'a {
    let mut lines = text.lines();
    let keep_spaces = unit == PassageUnit::Line && !query.is_empty();
    let mut groups = std::iter::from_fn(move || {
        let first =
            lines.find(|line| !line.is_empty() && (keep_spaces || !line.trim().is_empty()))?;
        let mut range = text.substr_range(first)?;
        if unit == PassageUnit::Paragraph {
            for line in lines.by_ref().take_while(|line| !line.trim().is_empty()) {
                range.end = text.substr_range(line)?.end;
            }
        }
        Some(range.start..range.end)
    })
    .peekable();

    let mut hits = text.match_indices(query);
    let mut previous = None;
    std::iter::from_fn(move || {
        if query.is_empty() {
            return groups.next();
        }
        for (start, hit) in &mut hits {
            let end = start + hit.len();
            if unit == PassageUnit::Match {
                return Some(start..end);
            }
            // Both cursors only advance, even for a long paragraph with a
            // hit at every character. Multiline literals span all touched groups.
            while groups.peek()?.end <= start {
                groups.next();
            }
            let mut span = groups.peek()?.clone();
            if span.start >= end {
                continue;
            }
            while span.end < end {
                groups.next();
                let Some(next) = groups.peek().filter(|next| next.start < end) else {
                    break;
                };
                span.end = next.end;
            }
            if previous.as_ref() != Some(&span) {
                previous = Some(span.clone());
                return Some(span);
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::super::{MAX_TEXT_BYTES, capture_text};
    use super::{
        ClipboardHistory, ExcerptStatus, Passage,
        PassageUnit::{Line, Match, Paragraph},
    };

    fn note(text: &str) -> (ClipboardHistory, u64) {
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, text);
        let id = history.masked_summaries()[0].id;
        (history, id)
    }

    fn selected(text: &str, hit: Passage) -> &str {
        &text[usize::try_from(hit.start).unwrap()..usize::try_from(hit.end).unwrap()]
    }

    #[test]
    fn expanded_lowercase_hits_select_the_original_scalar_and_keep_byte_anchors() {
        let text = "İİİİ\n🙂 İß İß";
        let (history, id) = note(text);
        let last = i32::try_from(text.rfind('İ').unwrap()).unwrap();
        for query in ["i", "\u{307}"] {
            let hit = history.passage(id, query, false, Match, 0, last).unwrap();
            assert_eq!((hit.index, hit.count, hit.start), (6, 6, last));
            assert_eq!((hit.characters, hit.line), (1, 2));
            assert_eq!(selected(text, hit), "İ");
        }
        let hit = history.passage(id, "İß", false, Match, -1, last).unwrap();
        assert_eq!(selected(text, hit), "İß");
        assert_eq!((hit.index, hit.count), (1, 2));
        assert!(history.passage(id, "i", true, Match, 0, 0).is_none());
    }

    #[test]
    fn literal_spaces_and_sensitive_substrings_get_their_own_status() {
        let text = "Order 123456   AA. aa.";
        let (history, id) = note(text);
        let find = |query| history.passage(id, query, false, Match, 0, 0).unwrap();
        assert_eq!(find("123456").status, ExcerptStatus::Protected);
        assert_eq!(find("   ").status, ExcerptStatus::Empty);
        let hit = find("  aa.");
        assert_eq!((hit.count, hit.status), (1, ExcerptStatus::Ready));
        assert_eq!(selected(text, hit), "  AA.");
        assert!(history.passage(id, "AA.*", false, Match, 0, 0).is_none());
        assert!(history.passage(id, "", false, Match, 0, 0).is_none());
        assert!(history.remove(id));
        assert!(history.passage(id, "AA.", false, Match, 0, 0).is_none());
    }

    #[test]
    fn whole_units_deduplicate_keep_indentation_and_skip_blank_lines_when_browsing() {
        let text = "\r\n  First A A   \r\nsecond a\r\n \t\r\n  B\n\n A3\n";
        let (history, id) = note(text);
        let find = |query, unit, step| history.passage(id, query, false, unit, step, 0).unwrap();
        let line = find("a", Line, 0);
        assert_eq!((line.count, line.line), (3, 2));
        assert_eq!(selected(text, line), "  First A A   ");
        let para = find("a", Paragraph, 0);
        assert_eq!((para.count, para.line), (2, 2));
        assert_eq!(selected(text, para), "  First A A   \r\nsecond a");
        let spanning = find("A   \r\nsecond", Line, 0);
        assert_eq!(selected(text, spanning), selected(text, para));
        assert_eq!(find("", Line, 0).count, 4);
        let middle = find("", Paragraph, 1);
        assert_eq!((middle.count, middle.line), (3, 5));
        assert_eq!(selected(text, middle), "  B");
        let last = find("a", Paragraph, -1);
        assert_eq!((last.index, last.line), (2, 7));
    }

    #[test]
    fn anchor_prefers_covering_then_following_hits_and_steps_wrap_in_document_order() {
        let (history, id) = note("abcd abcd abcd");
        let index = |anchor, step| {
            history
                .passage(id, "abcd", true, Match, step, anchor)
                .unwrap()
                .index
        };
        assert_eq!(index(3, 0), 1);
        assert_eq!(index(4, 0), 2);
        assert_eq!(index(7, -1), 1);
        assert_eq!(index(14, 0), 1);
        assert_eq!(index(i32::MAX, -1), 3);
        assert_eq!(index(0, i32::MIN), 2);
    }

    #[test]
    fn frequent_hits_in_a_maximum_size_note_collapse_into_one_paragraph() {
        let text = "İ".repeat(MAX_TEXT_BYTES / 2);
        let (history, id) = note(&text);
        let last = history.passage(id, "i", false, Match, -1, 0).unwrap();
        assert_eq!(usize::try_from(last.count).unwrap(), MAX_TEXT_BYTES / 2);
        assert_eq!(usize::try_from(last.end).unwrap(), MAX_TEXT_BYTES);
        assert_eq!(last.index, last.count);
        let para = history.passage(id, "i", false, Paragraph, 0, 0).unwrap();
        assert_eq!((para.count, para.characters), (1, last.count));
        assert_eq!(selected(&text, para), text);
    }
}
