//! Query and index normalization. Precompute expensive transliteration once;
//! ASCII names share their raw and phonetic representations.

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SearchText {
    raw: String,
    phonetic: Option<String>,
    compact: Option<String>,
}

impl SearchText {
    pub(crate) fn new(text: &str) -> Self {
        let raw = text.to_lowercase();
        let phonetic = (!raw.is_ascii()).then(|| deunicode::deunicode(&raw).to_lowercase());
        let ascii = phonetic.as_deref().unwrap_or(&raw);
        let compact = (!ascii.bytes().all(|c| c.is_ascii_alphanumeric()))
            .then(|| ascii.chars().filter(char::is_ascii_alphanumeric).collect());
        Self {
            raw,
            phonetic,
            compact,
        }
    }

    pub(crate) fn normalized(&self) -> &str {
        &self.raw
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.raw.trim().is_empty()
    }

    fn ascii(&self) -> &str {
        self.phonetic.as_deref().unwrap_or(&self.raw)
    }

    fn compact(&self) -> &str {
        self.compact.as_deref().unwrap_or_else(|| self.ascii())
    }

    pub(crate) fn score(&self, candidate: &Self) -> Option<i64> {
        if self.is_empty() {
            return Some(0);
        }
        let mut best = match_score_normalized(&self.raw, &candidate.raw);
        if self.phonetic.is_some() || candidate.phonetic.is_some() {
            best =
                best.max(match_score_normalized(self.ascii(), candidate.ascii()).map(|s| s - 40));
        }
        if self.compact.is_some() || candidate.compact.is_some() {
            best = best
                .max(match_score_normalized(self.compact(), candidate.compact()).map(|s| s - 80));
        }
        best
    }
}

fn match_score_normalized(needle: &str, haystack: &str) -> Option<i64> {
    let needle = needle.trim();
    if needle.is_empty() {
        return None;
    }
    if haystack == needle {
        return Some(10_000);
    }
    if haystack.starts_with(needle) {
        return Some(8_000 - i64::try_from(haystack.len()).unwrap_or(i64::MAX));
    }
    if let Some(position) = haystack.find(needle) {
        return Some(6_000 - i64::try_from(position).unwrap_or(i64::MAX));
    }

    let mut matched = 0_i64;
    let mut gap_penalty = 0_i64;
    let mut search_from = 0_usize;
    let mut previous_end = None;
    for character in needle.chars() {
        let remaining = haystack.get(search_from..)?;
        let relative = remaining.find(character)?;
        let position = search_from + relative;
        if let Some(previous_end) = previous_end {
            gap_penalty +=
                i64::try_from(haystack[previous_end..position].chars().count()).unwrap_or(i64::MAX);
        }
        matched += 1;
        search_from = position + character.len_utf8();
        previous_end = Some(search_from);
    }
    Some(3_000 + matched * 20 - gap_penalty)
}

#[cfg(test)]
mod tests {
    use super::SearchText;

    #[test]
    fn punctuation_never_becomes_an_empty_wildcard() {
        let query = SearchText::new("--");
        assert_eq!(query.score(&SearchText::new("unrelated")), None);
        assert!(query.score(&SearchText::new("a--b")).is_some());
    }

    #[test]
    fn compact_and_phonetic_search_keep_the_original_priority() {
        let query = SearchText::new("uber");
        let literal = query.score(&SearchText::new("Uber")).unwrap();
        let accented = query.score(&SearchText::new("Über")).unwrap();
        let spaced = query.score(&SearchText::new("U ber")).unwrap();
        assert!(literal > accented && accented > spaced);
    }
}
