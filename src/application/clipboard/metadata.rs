//! Details for the selected clipboard entry. No content is retained here.
use jiff::{Timestamp, tz::TimeZone};

pub(super) fn local_time(epoch_seconds: u64) -> Option<String> {
    in_zone(epoch_seconds, &TimeZone::try_system().ok()?)
}

fn in_zone(epoch_seconds: u64, zone: &TimeZone) -> Option<String> {
    let instant = Timestamp::from_second(i64::try_from(epoch_seconds).ok()?).ok()?;
    Some(
        zone.to_datetime(instant)
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string(),
    )
}

/// Age cutoff for unpinned entries. Capacity limits can remove them sooner.
pub(super) fn expiry(captured_at: u64, retention_seconds: u64) -> Option<String> {
    // Add elapsed seconds before converting to the local calendar, including
    // when the UTC offset changes during the retention period.
    local_time(captured_at.checked_add(retention_seconds)?)
}

/// Count Unicode scalar values and logical lines, independent of wrapping.
pub(super) fn text_counts(text: &str) -> (i32, i32) {
    let count = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
    (count(text.chars().count()), count(text.lines().count()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_calendar_preserves_seconds_and_handles_out_of_range_dates() {
        let zone = TimeZone::fixed(jiff::tz::offset(-5));
        assert_eq!(in_zone(61, &zone).as_deref(), Some("1969-12-31 19:01:01"));
        assert_eq!(in_zone(i64::MAX.cast_unsigned(), &zone), None);
        assert_eq!(in_zone(u64::MAX, &zone), None);
    }

    #[test]
    fn expiry_uses_the_exact_age_cutoff_without_wrapping() {
        assert_eq!(expiry(86_399, 3_600), local_time(89_999));
        assert_eq!(expiry(u64::MAX, 1), None);
    }

    #[test]
    fn text_counts_include_newlines_and_ignore_visual_wrapping() {
        assert_eq!(text_counts(""), (0, 0));
        assert_eq!(text_counts("中文🙂"), (3, 1));
        assert_eq!(text_counts("a\r\n\nb\n"), (6, 3));
    }
}
