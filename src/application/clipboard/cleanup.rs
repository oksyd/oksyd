//! Re-read the originating window's IDs, without searching again or keeping
//! clipboard contents alive in a confirmation. The launcher removes one item.
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc};

use super::{ClipboardWindow, MainWindow, Panel};
use crate::{
    application::{set_launcher_status, set_main_status},
    providers::clipboard::ClearPreview,
    ui::{
        ClipboardCleanup, ClipboardClearPreview, ClipboardClearResult, ClipboardFilter,
        ClipboardItem, I18n, RemovalScope,
    },
};

impl From<ClearPreview> for ClipboardClearPreview {
    fn from(value: ClearPreview) -> Self {
        let count = |n| i32::try_from(n).unwrap_or(i32::MAX);
        Self {
            text_count: count(value.texts),
            image_count: count(value.images),
            pins: count(value.pins),
            identity: value.identity.into(),
            copied_at: value
                .captured_at
                .and_then(super::metadata::local_time)
                .unwrap_or_default()
                .into(),
            awaiting_restore: value.awaiting_restore,
        }
    }
}

#[derive(Clone, Copy)]
enum Origin {
    Workspace,
    Palette,
    Launcher,
}

impl Origin {
    fn targets(self, panel: &Panel, scope: RemovalScope, id: &str) -> Option<Vec<u64>> {
        if panel.hidden() || panel.blocked() || !panel.history.is_enabled() {
            return None;
        }
        let (rows, query, category) = match self {
            Self::Launcher => {
                let launcher = panel.windows.launcher.upgrade()?;
                if scope != RemovalScope::Item || !launcher.window().is_visible() {
                    return None;
                }
                return Some(vec![id.parse().ok()?]);
            }
            Self::Workspace => {
                let ui = panel.windows.main.upgrade()?;
                if !ui.get_clipboard_visible() || ui.get_busy() {
                    return None;
                }
                (
                    ui.get_clipboard_items(),
                    ui.get_clipboard_query(),
                    ui.get_clipboard_filter(),
                )
            }
            Self::Palette => {
                let ui = panel.windows.clipboard.upgrade()?;
                if !ui.window().is_visible() || ui.get_busy() {
                    return None;
                }
                (ui.get_items(), ui.get_query(), ui.get_category())
            }
        };
        listed_ids(&rows, scope, id, &query, category)
    }

    fn wire(self, cleanup: &ClipboardCleanup<'_>, panel: &Rc<Panel>) {
        let actions = Rc::clone(panel);
        cleanup.on_blank(move |query| query.trim().is_empty());
        cleanup.on_preview(move |scope, id| {
            self.targets(&actions, scope, &id)
                .map_or_default(|ids| actions.history.preview_removal(&ids).into())
        });
        let actions = Rc::clone(panel);
        cleanup.on_remove(move |scope, id, identity| {
            let Some(ids) = self.targets(&actions, scope, &id) else {
                return ClipboardClearResult::Changed;
            };
            if !actions.history.remove_reviewed(&ids, &identity) {
                return ClipboardClearResult::Changed;
            }
            actions.refresh_visible();
            match self {
                Self::Workspace => {
                    if let Some(main) = actions.windows.main.upgrade() {
                        let messages = main.global::<I18n>();
                        let message = if scope == RemovalScope::Item {
                            messages.invoke_clipboard_item_removed()
                        } else {
                            messages.invoke_clipboard_range_cleared()
                        };
                        set_main_status(&main, message, false);
                    }
                }
                Self::Launcher => {
                    if let Some(launcher) = actions.windows.launcher.upgrade() {
                        let message = launcher.global::<I18n>().invoke_clipboard_item_removed();
                        set_launcher_status(&launcher, message, false);
                    }
                }
                Self::Palette => (),
            }
            ClipboardClearResult::Cleared
        });
    }
}

fn listed_ids(
    rows: &ModelRc<ClipboardItem>,
    scope: RemovalScope,
    id: &str,
    query: &str,
    category: ClipboardFilter,
) -> Option<Vec<u64>> {
    if scope == RemovalScope::Item {
        let id = rows.iter().find(|row| row.id == id)?.id;
        return Some(vec![id.parse().ok()?]);
    }
    let filtered = !query.trim().is_empty() || category != ClipboardFilter::All;
    if filtered != (scope == RemovalScope::Matches) || !id.is_empty() {
        return None;
    }
    rows.iter().map(|row| row.id.parse().ok()).collect()
}

pub(super) fn wire(main: &MainWindow, ui: &ClipboardWindow, panel: &Rc<Panel>) {
    Origin::Workspace.wire(&main.global::<ClipboardCleanup>(), panel);
    Origin::Palette.wire(&ui.global::<ClipboardCleanup>(), panel);
    if let Some(launcher) = panel.windows.launcher.upgrade() {
        Origin::Launcher.wire(&launcher.global::<ClipboardCleanup>(), panel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_review_cannot_expand_when_the_search_is_cleared_or_the_item_changes() {
        let rows = ModelRc::new(slint::VecModel::from(vec![
            ClipboardItem {
                id: "12".into(),
                pinned: true,
                ..Default::default()
            },
            ClipboardItem {
                id: "9".into(),
                ..Default::default()
            },
        ]));
        let single = |id| listed_ids(&rows, RemovalScope::Item, id, "abc", ClipboardFilter::All);
        assert_eq!(single("9"), Some(vec![9]));
        assert_eq!(single("3"), None);
        let matches = |query, filter| listed_ids(&rows, RemovalScope::Matches, "", query, filter);
        assert_eq!(matches("abc", ClipboardFilter::All), Some(vec![12, 9]));
        assert_eq!(matches("", ClipboardFilter::Images), Some(vec![12, 9]));
        assert_eq!(matches("", ClipboardFilter::All), None);
        assert_eq!(matches("\u{3000}", ClipboardFilter::All), None);
        assert_eq!(
            listed_ids(
                &rows,
                RemovalScope::Unpinned,
                "",
                "abc",
                ClipboardFilter::All
            ),
            None
        );
    }
}
