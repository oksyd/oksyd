//! Both clipboard surfaces render the same rows and retain selection by id.
use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::{Panel, clipboard_image};
use crate::{
    providers::clipboard::{ClipboardItemSummary, ClipboardKind},
    search::ClipboardAgeLabels,
    ui::{ClipboardComposer, ClipboardFilter, ClipboardItem, I18n},
};

pub(crate) fn age_labels(messages: &I18n<'_>) -> ClipboardAgeLabels {
    ClipboardAgeLabels {
        just_now: messages.invoke_search_captured_just_now().to_string(),
        minutes: messages
            .invoke_search_captured_minutes("{}".into())
            .to_string(),
        hours: messages
            .invoke_search_captured_hours("{}".into())
            .to_string(),
        days: messages
            .invoke_search_captured_days("{}".into())
            .to_string(),
    }
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

pub(super) fn refresh_ages(rows: &ModelRc<ClipboardItem>, messages: &I18n<'_>) {
    let now = now_seconds();
    let ages = age_labels(messages);
    for (index, mut row) in rows.iter().enumerate() {
        if let Ok(timestamp) = row.captured_at.parse() {
            let next = ages.format(now, timestamp);
            if row.age != next {
                row.age = next.into();
                rows.set_row_data(index, row);
            }
        }
    }
}

struct Listing {
    items: ModelRc<ClipboardItem>,
    selection: i32,
    pinned: i32,
    scroll: Option<(i32, i32)>,
}

fn category(item: &ClipboardItemSummary) -> ClipboardFilter {
    let title = item.title.trim();
    if item.kind == ClipboardKind::Image {
        ClipboardFilter::Images
    } else if is_link(title) {
        ClipboardFilter::Links
    } else if is_command(title) {
        ClipboardFilter::Commands
    } else {
        ClipboardFilter::Text
    }
}

fn matches_filter(item: &ClipboardItemSummary, filter: ClipboardFilter) -> bool {
    match filter {
        ClipboardFilter::All => true,
        ClipboardFilter::Pinned => item.pinned,
        ClipboardFilter::Named => !item.label.is_empty(),
        _ => category(item) == filter,
    }
}

fn is_link(text: &str) -> bool {
    let Some((scheme, rest)) = text.split_once("://") else {
        return false;
    };
    (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        && !rest.starts_with(['/', '\\'])
        && !rest.contains(char::is_whitespace)
        && url::Url::parse(text).is_ok_and(|url| url.has_host())
}

fn is_command(text: &str) -> bool {
    let prompt = text.strip_prefix("$ ");
    let mut words = prompt.unwrap_or(text).split_whitespace();
    let Some(program) = words.next() else {
        return false;
    };
    let name = program
        .strip_prefix("/usr/bin/")
        .or_else(|| program.strip_prefix("/bin/"))
        .unwrap_or(program);
    let Some(arg) = words.next() else {
        return matches!(name, "ls" | "pwd" | "whoami" | "htop");
    };
    // Several command names are also common words. Look for shell syntax
    // or a known subcommand before classifying a sentence as a command.
    let shell =
        prompt.is_some() || arg.starts_with(['-', '.', '~', '$', '"', '\'']) || arg.contains('/');
    let script = |ext: &str| {
        std::path::Path::new(arg)
            .extension()
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(ext))
    };
    match name {
        "sudo" | "git" | "rustup" | "wget" | "ssh" | "scp" | "rsync" | "apt-get" | "systemctl"
        | "journalctl" | "docker" | "podman" | "kubectl" | "npm" | "pnpm" | "npx" | "pip3"
        | "python3" | "ls" | "cd" | "mkdir" | "chmod" | "grep" | "rg" | "oksyd" => true,
        "apt" | "snap" | "pip" => {
            shell
                || [
                    "install", "remove", "update", "upgrade", "search", "list", "show",
                ]
                .contains(&arg)
        }
        "cargo" => {
            shell
                || [
                    "build", "run", "test", "check", "add", "install", "fmt", "clippy", "new",
                    "doc", "clean",
                ]
                .contains(&arg)
        }
        "go" => shell || matches!(arg, "build" | "run" | "test" | "install" | "mod"),
        "make" => shell || matches!(arg, "build" | "test" | "install" | "clean" | "all"),
        "curl" => shell || arg.contains(['.', ':']) || arg == "localhost",
        "python" => shell || script("py"),
        "node" => shell || script("js"),
        "bash" | "sh" => shell || script("sh"),
        "cat" | "find" | "echo" | "rm" | "mv" | "cp" | "head" | "tail" | "df" | "du" | "tar" => {
            shell
        }
        _ => false,
    }
}

fn row_id(row: &ClipboardItem) -> Option<u64> {
    row.id.parse().ok()
}

// Follow the old order across removals, insertions and pin changes. Prefer
// a successor in the original section, then a predecessor, then another section.
// The launcher and both history windows must agree about the next item.
pub(in crate::application) fn neighbor(
    from: usize,
    old_len: usize,
    old_row: impl Fn(usize) -> Option<(u64, bool)>,
    positions: &HashMap<u64, usize>,
    pinned: usize,
) -> Option<(usize, usize)> {
    let from = from.min(old_len.checked_sub(1)?);
    let (_, group) = old_row(from)?;
    let mut other = None;
    let mut moved = None;
    for before in (from..old_len).chain((0..from).rev()) {
        let Some((id, was_pinned)) = old_row(before) else {
            continue;
        };
        let Some(&after) = positions.get(&id) else {
            continue;
        };
        if was_pinned != (after < pinned) {
            moved.get_or_insert((before, after));
        } else if was_pinned == group {
            return Some((before, after));
        } else {
            other.get_or_insert((before, after));
        }
    }
    other.or(moved)
}

// Compute both positions before mutating the model. A user can scroll well
// away from the selected row, and either row can expire independently.
fn retained_positions(
    old: &ModelRc<ClipboardItem>,
    positions: &HashMap<u64, usize>,
    pinned: usize,
    index: i32,
    anchor: Option<i32>,
) -> (i32, Option<(i32, i32)>) {
    let Some(first) = anchor.filter(|_| old.row_count() > 0 && !positions.is_empty()) else {
        return (0, None);
    };
    let old_row = |before| {
        let row = old.row_data(before)?;
        Some((row_id(&row)?, row.pinned))
    };
    let neighbor = |from| neighbor(from, old.row_count(), old_row, positions, pinned);
    let current = usize::try_from(index).unwrap_or_default();
    let to_index = |value| i32::try_from(value).unwrap_or_default();
    let selected = match old_row(current).and_then(|(id, was_pinned)| {
        let after = *positions.get(&id)?;
        Some((after, was_pinned != (after < pinned)))
    }) {
        // Reveal an explicit move across sections even if the old anchor
        // still exists far from the new position.
        Some((after, true)) => return (to_index(after), None),
        Some((after, false)) => after,
        None => {
            let Some((before, after)) = neighbor(current) else {
                return (0, None);
            };
            // If the top visible row was selected, its predecessor used
            // to be above the viewport. Place it in the vacated space.
            if first == index && before < current {
                return (to_index(after), Some((first, to_index(after))));
            }
            after
        }
    };
    let scroll = usize::try_from(first)
        .ok()
        .and_then(neighbor)
        .map_or((-1, -1), |(before, after)| {
            (to_index(before), to_index(after))
        });
    (to_index(selected), Some(scroll))
}

fn update_rows(
    old: &ModelRc<ClipboardItem>,
    summaries: Vec<ClipboardItemSummary>,
    index: i32,
    anchor: Option<i32>,
    build: impl Fn(ClipboardItemSummary, Option<&ClipboardItem>) -> ClipboardItem,
) -> Listing {
    let pin_count = summaries.partition_point(|item| item.pinned);
    let pinned = i32::try_from(pin_count).unwrap_or_default();
    let Some(rows) = old.as_any().downcast_ref::<VecModel<ClipboardItem>>() else {
        let items = summaries
            .into_iter()
            .map(|item| build(item, None))
            .collect::<Vec<_>>();
        return Listing {
            items: ModelRc::new(VecModel::from(items)),
            selection: 0,
            pinned,
            scroll: None,
        };
    };
    let positions: HashMap<_, _> = summaries
        .iter()
        .enumerate()
        .map(|(i, item)| (item.id, i))
        .collect();
    let (selection, scroll) = retained_positions(old, &positions, pin_count, index, anchor);

    // Drop stale rows first so an expiry or a new clip at the front doesn't
    // repaint every following row. Reorders reuse the matching row by id.
    for i in (0..rows.row_count()).rev() {
        if rows
            .row_data(i)
            .as_ref()
            .and_then(row_id)
            .is_none_or(|id| !positions.contains_key(&id))
        {
            rows.remove(i);
        }
    }
    for (i, summary) in summaries.into_iter().enumerate() {
        if let Some(previous) = rows
            .row_data(i)
            .filter(|row| row_id(row) == Some(summary.id))
        {
            let item = build(summary, Some(&previous));
            if previous != item {
                rows.set_row_data(i, item);
            }
        } else {
            let moved = (i + 1..rows.row_count())
                .find(|&j| rows.row_data(j).as_ref().and_then(row_id) == Some(summary.id))
                .map(|j| rows.remove(j));
            rows.insert(i, build(summary, moved.as_ref()));
        }
    }
    Listing {
        items: old.clone(),
        selection,
        pinned,
        scroll,
    }
}

// Provider ids refer to immutable clip contents. Never reuse an empty
// placeholder on reveal, or carry a visible image into a masked row.
fn thumbnail(
    visible_image: bool,
    previous: Option<&ClipboardItem>,
    load: impl FnOnce() -> slint::Image,
) -> slint::Image {
    if !visible_image {
        return slint::Image::default();
    }
    previous
        .filter(|item| item.is_image && item.thumbnail.size().width > 0)
        .map_or_else(load, |item| item.thumbnail.clone())
}

impl Panel {
    fn listing(
        &self,
        query: &str,
        filter: ClipboardFilter,
        messages: &I18n<'_>,
        old: &ModelRc<ClipboardItem>,
        index: i32,
        anchor: Option<i32>,
    ) -> Listing {
        let hidden = self.hidden();
        let mut summaries = if hidden {
            self.history.masked_summaries()
        } else {
            self.history.search(query)
        };
        let saved = self.history.saved_ids();
        let retention: slint::SharedString = self.history.retention_seconds().to_string().into();
        summaries.retain(|item| matches_filter(item, filter));
        summaries.sort_by_key(|item| !item.pinned);
        let now = now_seconds();
        let ages = age_labels(messages);
        update_rows(old, summaries, index, anchor, |item, previous| {
            let category = category(&item);
            let is_image = category == ClipboardFilter::Images;
            ClipboardItem {
                id: previous.map_or_else(|| item.id.to_string().into(), |row| row.id.clone()),
                is_link: category == ClipboardFilter::Links,
                is_command: category == ClipboardFilter::Commands,
                can_save: item.can_save,
                saved: saved.contains(&item.id),
                label: item.label.into(),
                snippet: item.subtitle.into(),
                title: if hidden {
                    if is_image {
                        messages.invoke_search_clipboard_image()
                    } else {
                        messages.invoke_search_clipboard_text()
                    }
                } else {
                    item.title.into()
                },
                age: ages.format(now, item.captured_at).into(),
                captured_at: item.captured_at.to_string().into(),
                retention: retention.clone(),
                is_image,
                pinned: item.pinned,
                thumbnail: thumbnail(is_image && !hidden, previous, || {
                    self.history
                        .thumbnail(item.id)
                        .as_ref()
                        .and_then(clipboard_image)
                        .unwrap_or_default()
                }),
            }
        })
    }

    pub(super) fn refresh_visible(&self) {
        if !self.history.is_enabled() {
            self.clear_notice();
        }
        if let Some(launcher) = self.windows.launcher.upgrade() {
            launcher.set_clipboard_history_enabled(self.history.is_enabled());
            if launcher.window().is_visible() {
                launcher.invoke_refresh_clipboard_results();
            }
        }
        self.refresh_lists();
    }

    pub(super) fn refresh_lists(&self) {
        if self
            .windows
            .clipboard
            .upgrade()
            .is_some_and(|ui| ui.window().is_visible())
        {
            self.refresh(true);
        }
        if self
            .windows
            .main
            .upgrade()
            .is_some_and(|main| main.get_clipboard_visible())
        {
            self.refresh_workspace(true);
        }
    }

    pub(super) fn refresh(&self, preserve: bool) {
        let Some(ui) = self.windows.clipboard.upgrade() else {
            return;
        };
        ui.set_history_enabled(self.history.is_enabled());
        let old = ui.get_items();
        let anchor = preserve.then(|| ui.invoke_save_list_scroll());
        let Listing {
            items,
            selection,
            pinned,
            scroll,
        } = self.listing(
            &ui.get_query(),
            ui.get_category(),
            &ui.global::<I18n>(),
            &old,
            ui.get_selection(),
            anchor,
        );
        if items.row_count() == 0 {
            ui.set_expanded(false);
        }
        ui.set_pinned_count(pinned);
        if items != old {
            ui.set_items(items);
        }
        ui.set_selection(selection);
        if let Some((before, after)) = scroll {
            ui.invoke_restore_list_scroll(before, after);
        } else {
            ui.invoke_reveal_selection();
        }
        ui.global::<ClipboardComposer>().invoke_refresh();
    }

    pub(super) fn refresh_workspace(&self, preserve: bool) {
        let Some(main) = self.windows.main.upgrade() else {
            return;
        };
        if !main.get_clipboard_visible() || !self.history.is_enabled() {
            main.set_clipboard_items(ModelRc::default());
            main.set_clipboard_pinned_count(0);
            main.global::<ClipboardComposer>().invoke_refresh();
            return;
        }
        let old = main.get_clipboard_items();
        let anchor = preserve.then(|| main.invoke_save_list_scroll());
        let Listing {
            items,
            selection,
            pinned,
            scroll,
        } = self.listing(
            &main.get_clipboard_query(),
            main.get_clipboard_filter(),
            &main.global::<I18n>(),
            &old,
            main.get_clipboard_selection(),
            anchor,
        );
        main.set_clipboard_pinned_count(pinned);
        if items != old {
            main.set_clipboard_items(items);
        }
        main.set_clipboard_selection(selection);
        if let Some((before, after)) = scroll {
            main.invoke_restore_list_scroll(before, after);
        } else {
            main.invoke_reveal_clipboard_selection();
        }
        main.global::<ClipboardComposer>().invoke_refresh();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use slint::{Image, Model, ModelRc, SharedPixelBuffer};

    use super::{
        ClipboardFilter, ClipboardItem, ClipboardItemSummary, ClipboardKind, category,
        matches_filter, retained_positions, thumbnail, update_rows,
    };

    fn summary(id: u64) -> ClipboardItemSummary {
        ClipboardItemSummary {
            id,
            kind: ClipboardKind::Text,
            label: String::new(),
            title: String::new(),
            subtitle: String::new(),
            pinned: false,
            can_save: true,
            captured_at: 0,
        }
    }

    fn row(id: u64) -> ClipboardItem {
        ClipboardItem {
            id: id.to_string().into(),
            ..ClipboardItem::default()
        }
    }

    #[test]
    fn clipboard_categories_partition_content_while_pinned_is_independent() {
        let items = [
            summary(1),
            ClipboardItemSummary {
                kind: ClipboardKind::Image,
                pinned: true,
                ..summary(2)
            },
            ClipboardItemSummary {
                label: "Homepage".into(),
                title: "https://example.org".into(),
                ..summary(3)
            },
            ClipboardItemSummary {
                title: "git status".into(),
                ..summary(4)
            },
        ];
        for (index, item) in items.iter().enumerate() {
            assert!(matches_filter(item, ClipboardFilter::All));
            assert_eq!(matches_filter(item, ClipboardFilter::Pinned), index == 1);
            assert_eq!(matches_filter(item, ClipboardFilter::Named), index == 2);
            for (kind, filter) in [
                ClipboardFilter::Text,
                ClipboardFilter::Images,
                ClipboardFilter::Links,
                ClipboardFilter::Commands,
            ]
            .into_iter()
            .enumerate()
            {
                assert_eq!(matches_filter(item, filter), index == kind);
            }
        }
    }

    #[test]
    fn categories_distinguish_links_and_shell_copies_from_prose() {
        for (expected, texts) in [
            (
                ClipboardFilter::Links,
                &[" HtTpS://example.org/a?q=x ", "HTTP://localhost:8080/"][..],
            ),
            (
                ClipboardFilter::Commands,
                &[
                    "$ git status",
                    "ls -la",
                    "pwd",
                    "sudo apt update",
                    "cargo test",
                    "/usr/bin/python3 -m venv .venv",
                    "journalctl -xe",
                    "cat /etc/os-release",
                    "$ echo hello",
                    "bash deploy.sh",
                    "curl https://example.org",
                    "npm run build",
                ],
            ),
            (
                ClipboardFilter::Text,
                &[
                    "https://",
                    "http:///missing",
                    "HTTPS://example.org see details",
                    "url https://example.org",
                    "$ 25",
                    "apt to fail",
                    "make lunch",
                    "go home",
                    "find my keys",
                    "cargo delivery",
                    "cat on a mat",
                    "curl your hair",
                ],
            ),
        ] {
            for &text in texts {
                let item = ClipboardItemSummary {
                    title: text.into(),
                    ..summary(1)
                };
                assert_eq!(category(&item), expected, "{text}");
            }
        }
    }

    #[test]
    fn background_changes_keep_selection_and_scroll_anchor_independent() {
        let model = ModelRc::from([row(4), row(3), row(2), row(1)]);
        let refresh = |ids: &[u64], selection, first| {
            let items = ids.iter().copied().map(summary).collect();
            update_rows(&model, items, selection, first, |item, _| row(item.id))
        };
        let added = refresh(&[5, 4, 3, 2, 1], 0, Some(2));
        assert_eq!(added.items, model);
        assert_eq!(added.selection, 1);
        assert_eq!(added.scroll, Some((2, 3)));
        // The anchor expired. Its following row stays put on screen.
        let expired = refresh(&[5, 4, 3, 1], 1, Some(3));
        assert_eq!(expired.selection, 1);
        assert_eq!(expired.scroll, Some((4, 3)));
        // At the top, newly captured entries remain in view.
        let at_top = refresh(&[6, 5, 4, 3, 1], 1, Some(-1));
        assert_eq!(at_top.selection, 2);
        assert_eq!(at_top.scroll, Some((-1, -1)));
        // An explicit search or category change starts from the first match.
        let filtered = refresh(&[4, 1], 2, None);
        assert_eq!(filtered.selection, 0);
        assert_eq!(filtered.scroll, None);
    }

    #[test]
    fn workspace_selection_follows_the_entry_not_its_old_position() {
        let model = ModelRc::from([row(4), row(3), row(2), row(1)]);
        let pinned = ClipboardItemSummary {
            pinned: true,
            ..summary(2)
        };
        let moved = update_rows(
            &model,
            vec![pinned, summary(4), summary(3), summary(1)],
            2,
            Some(1),
            |item, _| ClipboardItem {
                pinned: item.pinned,
                ..row(item.id)
            },
        );
        assert_eq!(moved.selection, 0);
        assert_eq!(moved.pinned, 1);
        assert_eq!(moved.scroll, None);
        assert!(model.row_data(0).unwrap().pinned);
        // Removing the current item stays at the same row or its predecessor.
        for (remaining, expected) in [(vec![4, 1], 1), (vec![4], 0), (vec![], 0)] {
            let model = ModelRc::from([row(4), row(2), row(1)]);
            let items = remaining.into_iter().map(summary).collect();
            let update = update_rows(&model, items, 1, Some(0), |item, _| row(item.id));
            assert_eq!(update.selection, expected);
        }
    }

    #[test]
    fn disappearing_rows_favor_old_neighbors_even_with_insertions_and_group_changes() {
        let pin = |id| ClipboardItem {
            pinned: true,
            ..row(id)
        };
        let model = ModelRc::from([pin(9), pin(8), row(7), row(6), row(5), row(4)]);
        let refresh = |ids: &[u64], pins, selected, first| {
            let positions = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
            retained_positions(&model, &positions, pins, selected, Some(first))
        };
        // Two insertions arrive while the selection and its successor expire.
        assert_eq!(refresh(&[9, 8, 11, 10, 7, 4], 2, 3, 4), (5, Some((5, 5))));
        // The last pin prefers its previous pin to the first recent clip.
        assert_eq!(refresh(&[9, 10, 7, 6, 5, 4], 1, 1, 1), (0, Some((1, 0))));
        // When the entire group goes away, prefer an old survivor to a new clip.
        assert_eq!(refresh(&[10, 7, 6, 5], 0, 1, -1), (1, Some((-1, -1))));
        assert_eq!(refresh(&[12, 11, 10], 0, 4, 2), (0, None));
        // An unrelated pin must not carry the viewport into its new section.
        assert_eq!(refresh(&[9, 8, 7, 6, 5, 4], 3, 5, 2), (5, Some((3, 3))));
        // A selected pin must remain visible after unpinning.
        assert_eq!(refresh(&[9, 7, 6, 5, 4, 8], 1, 1, -1), (5, None));
    }

    #[test]
    fn age_updates_and_reorders_reuse_only_the_matching_visible_thumbnail() {
        let loads = Cell::new(0);
        let refresh = |model: &ModelRc<ClipboardItem>, ids: [u64; 2], visible, age: &str| {
            let items = ids.into_iter().map(summary).collect();
            update_rows(model, items, 0, Some(1), |item, previous| ClipboardItem {
                age: age.into(),
                is_image: true,
                thumbnail: thumbnail(visible, previous, || {
                    loads.set(loads.get() + 1);
                    Image::from_rgba8(SharedPixelBuffer::new(1, 1))
                }),
                ..row(item.id)
            })
            .items
        };
        let model = refresh(&ModelRc::default(), [1, 2], true, "now");
        let first = model.row_data(0).unwrap().thumbnail;
        let second = model.row_data(1).unwrap().thumbnail;
        assert_eq!(loads.get(), 2);
        let aged = refresh(&model, [1, 2], true, "1m");
        assert_eq!(aged, model);
        assert_eq!(aged.row_data(0).unwrap().age, "1m");
        let moved = refresh(&model, [2, 1], true, "1m");
        assert_eq!(moved.row_data(0).unwrap().thumbnail, second);
        assert_eq!(moved.row_data(1).unwrap().thumbnail, first);
        assert_eq!(loads.get(), 2);

        let changed = refresh(&model, [3, 2], true, "1m");
        assert_eq!(loads.get(), 3);
        assert_ne!(changed.row_data(0).unwrap().thumbnail, first);
        let masked = refresh(&model, [3, 2], false, "1m");
        assert!(masked.iter().all(|item| item.thumbnail.size().width == 0));
        assert_eq!(loads.get(), 3);
        let revealed = refresh(&model, [3, 2], true, "1m");
        assert_eq!(loads.get(), 5);
        assert_ne!(revealed.row_data(1).unwrap().thumbnail, second);
    }
}
