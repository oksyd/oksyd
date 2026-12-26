//! A draft belongs to one visible window. Only ordered history IDs and a
//! separator leave the UI. The worker always resolves the original text again.
use std::{collections::HashMap, rc::Rc};

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::{
    ClipboardWindow, MainWindow, Panel,
    transfer::{Selection, Surface},
};
use crate::{
    providers::clipboard::{
        ClipboardHistory, ClipboardKind, JOIN_SEPARATORS, JoinError, JoinedInfo,
    },
    ui::{ClipboardComposer, ComposeStatus, ComposerEntry},
};

#[derive(Clone, Copy)]
enum Action {
    Toggle(u64),
    Move(i32, i32),
    Separator(i32),
    Refresh,
    Cancel,
    Copy(bool),
}

pub(super) fn wire(main: &MainWindow, ui: &ClipboardWindow, panel: &Rc<Panel>) {
    for (surface, editor) in [
        (Surface::Workspace, main.global::<ClipboardComposer>()),
        (Surface::Palette, ui.global::<ClipboardComposer>()),
    ] {
        let actions = Rc::clone(panel);
        let send = move |action| surface.dispatch(&actions, action);
        editor.on_index_of(|id, rows| {
            rows.iter()
                .position(|item| item.id == id)
                .and_then(|index| i32::try_from(index + 1).ok())
                .unwrap_or_default()
        });
        let toggle = send.clone();
        editor.on_toggle(move |id| {
            if let Ok(id) = id.parse() {
                toggle(Action::Toggle(id));
            }
        });
        let reorder = send.clone();
        editor.on_move_item(move |index, delta| reorder(Action::Move(index, delta)));
        let separate = send.clone();
        editor.on_change_separator(move |index| separate(Action::Separator(index)));
        let refresh = send.clone();
        editor.on_refresh(move || refresh(Action::Refresh));
        let cancel = send.clone();
        editor.on_cancel(move || cancel(Action::Cancel));
        editor.on_submit(move |timed| send(Action::Copy(timed)));
    }
}

#[derive(Default)]
struct Draft {
    ids: Vec<u64>,
    separator: i32,
}

impl Draft {
    fn read(editor: &ClipboardComposer<'_>) -> Option<Self> {
        Some(Self {
            ids: editor
                .get_entries()
                .iter()
                .map(|row| row.id.parse().ok())
                .collect::<Option<_>>()?,
            separator: editor.get_separator(),
        })
    }

    fn delimiter(&self) -> Option<&'static str> {
        JOIN_SEPARATORS
            .get(usize::try_from(self.separator).ok()?)
            .copied()
    }

    fn reorder(&mut self, index: i32, delta: i32) {
        if !matches!(delta, -1 | 1) {
            return;
        }
        if let Ok(from) = usize::try_from(index)
            && let Ok(to) = usize::try_from(index.saturating_add(delta))
            && from < self.ids.len()
            && to < self.ids.len()
        {
            self.ids.swap(from, to);
        }
    }

    fn present(&self, editor: &ClipboardComposer<'_>, history: &ClipboardHistory) {
        // Removing the last mark must not silently switch a click back to paste.
        let mut text: HashMap<_, _> = history
            .summaries()
            .into_iter()
            .filter(|item| item.kind == ClipboardKind::Text)
            .map(|item| {
                (
                    item.id,
                    if item.label.is_empty() {
                        item.title
                    } else {
                        item.label
                    },
                )
            })
            .collect();
        let mut entries: Vec<_> = self
            .ids
            .iter()
            .map(|id| {
                let title = text.remove(id);
                ComposerEntry {
                    id: id.to_string().into(),
                    missing: title.is_none(),
                    title: title.unwrap_or_default().into(),
                }
            })
            .collect();
        let result = if entries.iter().any(|item| item.missing) {
            Err(JoinError::Missing)
        } else {
            self.delimiter()
                .ok_or(JoinError::Invalid)
                .and_then(|delimiter| history.joined_info(&self.ids, delimiter))
        };
        let (status, preview, characters) = match result {
            Ok(JoinedInfo {
                preview,
                characters,
            }) => (
                ComposeStatus::Ready,
                preview.into(),
                i32::try_from(characters).unwrap_or(i32::MAX),
            ),
            Err(reason) => {
                if reason == JoinError::Protected {
                    for item in &mut entries {
                        item.title = slint::SharedString::default();
                    }
                }
                (status_for(reason), slint::SharedString::default(), 0)
            }
        };
        editor.set_status(status);
        editor.set_preview(preview);
        editor.set_characters(characters);
        editor.set_separator(self.separator);
        if !editor.get_entries().iter().eq(entries.iter().cloned()) {
            editor.set_entries(ModelRc::new(VecModel::from(entries)));
        }
        editor.set_active(true);
    }
}

fn status_for(reason: JoinError) -> ComposeStatus {
    match reason {
        JoinError::Invalid => ComposeStatus::Incomplete,
        JoinError::Missing => ComposeStatus::Missing,
        JoinError::TooLarge => ComposeStatus::TooLarge,
        JoinError::Protected => ComposeStatus::Protected,
    }
}

fn reset(editor: &ClipboardComposer<'_>) {
    editor.set_active(false);
    editor.set_entries(ModelRc::default());
    editor.set_preview(slint::SharedString::default());
    editor.set_status(ComposeStatus::Incomplete);
    editor.set_separator(0);
    editor.set_characters(0);
}

impl Surface {
    fn dispatch(self, panel: &Rc<Panel>, action: Action) {
        let (Some(main), Some(ui)) = (
            panel.windows.main.upgrade(),
            panel.windows.clipboard.upgrade(),
        ) else {
            return;
        };
        let (editor, visible, busy) = match self {
            Self::Workspace => (
                main.global::<ClipboardComposer>(),
                main.get_clipboard_visible(),
                main.get_busy(),
            ),
            Self::Palette => (
                ui.global::<ClipboardComposer>(),
                ui.window().is_visible(),
                ui.get_busy(),
            ),
        };
        if !editor.get_active() && !matches!(action, Action::Toggle(_)) {
            return;
        }
        if matches!(action, Action::Cancel)
            || !visible
            || panel.hidden()
            || !panel.history.is_enabled()
        {
            reset(&editor);
            return;
        }
        if busy && !matches!(action, Action::Refresh) {
            return;
        }
        let Some(mut draft) = Draft::read(&editor) else {
            reset(&editor);
            return;
        };
        match action {
            Action::Toggle(id) => {
                if let Some(index) = draft.ids.iter().position(|&item| item == id) {
                    draft.ids.remove(index);
                } else if panel.history.text(id).is_some() {
                    draft.ids.push(id);
                }
            }
            Action::Move(index, delta) => draft.reorder(index, delta),
            Action::Separator(index) => {
                draft.separator = index;
                if draft.delimiter().is_none() {
                    return;
                }
            }
            Action::Copy(timed) => {
                if !panel.blocked()
                    && matches!(
                        editor.get_status(),
                        ComposeStatus::Ready | ComposeStatus::Failed
                    )
                    && let Some(delimiter) = draft.delimiter()
                {
                    self.copy(panel, Selection::Joined(draft.ids, delimiter), timed);
                }
                return;
            }
            Action::Refresh => {
                // History IDs are immutable. Queries, pinning and unrelated new
                // copies don't require rebuilding a preview or resetting scroll.
                if editor
                    .get_entries()
                    .iter()
                    .zip(&draft.ids)
                    .all(|(entry, id)| entry.missing == panel.history.text(*id).is_none())
                {
                    return;
                }
            }
            Action::Cancel => return,
        }
        draft.present(&editor, &panel.history);
    }
}

pub(super) fn copy_failed(
    editor: &ClipboardComposer<'_>,
    history: &ClipboardHistory,
    error: &anyhow::Error,
) {
    if editor.get_active()
        && let Some(draft) = Draft::read(editor)
    {
        draft.present(editor, history);
        if editor.get_status() == ComposeStatus::Ready {
            editor.set_status(
                error
                    .downcast_ref::<JoinError>()
                    .copied()
                    .map_or(ComposeStatus::Failed, status_for),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::clipboard::capture_text;
    use std::sync::Arc;

    #[test]
    fn composition_survives_search_but_forgets_expired_and_concealed_content() -> anyhow::Result<()>
    {
        use crate::{
            application::{UiHandles, screenshots},
            i18n::{ClipboardPause, ClipboardPrivacy, Preferences},
            ui::LauncherWindow,
        };
        use std::sync::Mutex;

        let _runtime = slint_snapshot::SnapshotRuntime::new()?;
        let main = MainWindow::new()?;
        let launcher = LauncherWindow::new()?;
        let ui = ClipboardWindow::new()?;
        let windows = UiHandles {
            main: main.as_weak(),
            launcher: launcher.as_weak(),
            clipboard: ui.as_weak(),
            screenshot_editor: slint::Weak::default(),
        };
        // Populate the fixture before wiring the desktop reader. A manual
        // pause prevents any calls to the host clipboard throughout the test.
        let history = Arc::new(ClipboardHistory::default());
        history.set_enabled(true);
        capture_text(&history, "First");
        capture_text(&history, "Second");
        let dir = tempfile::tempdir()?;
        let mut preferences = Preferences::test_defaults(dir.path().join("settings.json"));
        preferences.save_clipboard_privacy(ClipboardPrivacy {
            pause: ClipboardPause::Manual,
            ..ClipboardPrivacy::default()
        })?;
        super::super::wire(
            &main,
            &ui,
            &windows,
            &history,
            &Arc::new(Mutex::new(preferences)),
            &Arc::new(screenshots::Session::default()),
        )?;
        ui.show()?;
        ui.invoke_prepare_for_show();
        ui.invoke_refresh();
        let editor = ui.global::<ClipboardComposer>();
        let items = history.summaries();
        editor.invoke_toggle(items[1].id.to_string().into());
        ui.set_query("Second".into());
        ui.invoke_filter("Second".into());
        assert_eq!(ui.get_items().row_count(), 1);
        editor.invoke_toggle(items[0].id.to_string().into());
        assert_eq!(editor.get_preview(), "First\nSecond");
        assert!(!main.global::<ClipboardComposer>().get_active());
        editor.invoke_change_separator(4);
        editor.invoke_move_item(1, -1);
        assert_eq!(editor.get_preview(), "Second, First");
        assert!(history.remove(items[0].id));
        ui.invoke_refresh();
        assert_eq!(editor.get_status(), ComposeStatus::Missing);
        assert!(editor.get_preview().is_empty());
        editor.invoke_toggle(items[0].id.to_string().into());
        assert_eq!(editor.get_status(), ComposeStatus::Incomplete);
        main.invoke_clipboard_session_changed(true, false);
        slint::platform::update_timers_and_animations();
        assert!(!editor.get_active());
        assert_eq!(editor.get_entries().row_count(), 0);
        ui.invoke_dismiss();
        Ok(())
    }

    #[test]
    fn draft_tracks_live_ids_and_discards_expired_text() -> anyhow::Result<()> {
        let _runtime = slint_snapshot::SnapshotRuntime::new()?;
        let ui = ClipboardWindow::new()?;
        let editor = ui.global::<ClipboardComposer>();
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "First");
        capture_text(&history, "二");
        let mut draft = Draft {
            ids: history.summaries().iter().map(|row| row.id).collect(),
            separator: 4,
        };
        draft.reorder(0, -1);
        draft.reorder(-1, 1);
        draft.reorder(1, 1);
        draft.present(&editor, &history);
        assert_eq!(editor.get_preview(), "二, First");
        assert_eq!(editor.get_characters(), 8);
        draft.reorder(1, -1);
        draft.present(&editor, &history);
        assert_eq!(editor.get_preview(), "First, 二");
        assert_eq!(Draft::read(&editor).unwrap().ids, draft.ids);
        assert!(history.remove(draft.ids[0]));
        draft.present(&editor, &history);
        assert_eq!(editor.get_status(), ComposeStatus::Missing);
        assert!(editor.get_preview().is_empty());
        let expired = editor.get_entries().row_data(0).unwrap();
        assert!(expired.missing && expired.title.is_empty());

        draft.ids.clear();
        draft.present(&editor, &history);
        assert!(editor.get_active());
        assert_eq!(editor.get_status(), ComposeStatus::Incomplete);
        reset(&editor);
        assert!(!editor.get_active());
        assert_eq!(editor.get_separator(), 0);
        Ok(())
    }

    #[test]
    fn a_sensitive_join_never_sets_visible_titles_or_preview() -> anyhow::Result<()> {
        let _runtime = slint_snapshot::SnapshotRuntime::new()?;
        let ui = ClipboardWindow::new()?;
        let editor = ui.global::<ClipboardComposer>();
        let history = ClipboardHistory::default();
        history.set_enabled(true);
        capture_text(&history, "456");
        capture_text(&history, "123");
        let draft = Draft {
            ids: history.summaries().iter().map(|row| row.id).collect(),
            separator: 3,
        };
        draft.present(&editor, &history);
        assert_eq!(editor.get_status(), ComposeStatus::Protected);
        assert!(editor.get_preview().is_empty());
        assert!(
            editor
                .get_entries()
                .iter()
                .all(|entry| entry.title.is_empty())
        );
        reset(&editor);
        assert_eq!(editor.get_entries().row_count(), 0);
        Ok(())
    }
}
