//! The clipboard palette owns no history. Every action is resolved by a
//! stable history id, even when a new observation arrives during selection.
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::{UiHandles, launcher::clipboard_image, screenshots};
use crate::{
    i18n::Preferences,
    platform::paste::PasteTarget,
    providers::clipboard::{
        ClipboardHistory, ClipboardKind, ClipboardPreview, ClipboardStorage, ClipboardWatcher,
        StorageEvent,
    },
    ui::{
        ClipboardFilter, ClipboardItem, ClipboardStorageStatus, ClipboardWindow, I18n, MainWindow,
        OksydTheme, runtime,
    },
    worker::{self, RecoverLock},
};

struct Panel {
    windows: UiHandles,
    history: Arc<ClipboardHistory>,
    watcher: ClipboardWatcher,
    _storage: ClipboardStorage,
    target: RefCell<Option<PasteTarget>>,
    opening: Cell<bool>,
    generation: Cell<u64>,
}

pub(super) fn wire(
    main: &MainWindow,
    ui: &ClipboardWindow,
    windows: &UiHandles,
    history: &Arc<ClipboardHistory>,
    preferences: &Arc<Mutex<Preferences>>,
    session: &Arc<screenshots::Session>,
) -> Result<()> {
    let workspace = main.as_weak();
    let window = ui.as_weak();
    let preferences = Arc::clone(preferences);
    let storage = ClipboardStorage::start(
        Arc::clone(history),
        move || {
            preferences
                .lock_recover()
                .save_clipboard_erase_pending(false)
        },
        move |event| {
            let panel = window.clone();
            let _ = workspace.upgrade_in_event_loop(move |main| {
                update_storage_status(&main, event);
                if event == StorageEvent::Restored
                    && let Some(ui) = panel.upgrade()
                {
                    ui.invoke_refresh();
                }
            });
        },
    )?;
    let weak = ui.as_weak();
    let watcher = ClipboardWatcher::start(Arc::clone(history), move || {
        let _ = weak.upgrade_in_event_loop(|ui| ui.invoke_refresh());
    })
    .context("failed to initialize clipboard history")?;
    let panel = Rc::new(Panel {
        windows: windows.clone(),
        history: Arc::clone(history),
        watcher,
        _storage: storage,
        target: RefCell::default(),
        opening: Cell::default(),
        generation: Cell::default(),
    });
    wire_preview(main, ui, history);
    wire_actions(main, ui, &panel, session);
    let actions = Rc::clone(&panel);
    main.on_open_clipboard(move |external| actions.toggle(external));
    let actions = Rc::clone(&panel);
    ui.on_dismiss(move || actions.close());
    let actions = Rc::clone(&panel);
    ui.window().on_close_requested(move || {
        actions.close();
        slint::CloseRequestResponse::KeepWindowShown
    });
    let actions = Rc::clone(&panel);
    ui.on_refresh(move || actions.refresh_visible());
    let actions = Rc::clone(&panel);
    ui.on_filter(move |_| actions.refresh(false));
    let actions = Rc::clone(&panel);
    ui.on_enable_history(move || {
        if let Some(main) = actions.windows.main.upgrade() {
            main.invoke_set_clipboard_history(true);
            if actions.history.is_enabled() {
                actions.watcher.refresh();
            } else if let Some(ui) = actions.windows.clipboard.upgrade() {
                ui.set_error_message(ui.global::<I18n>().invoke_setting_save_failed());
            }
        }
    });
    ui.on_choose(move |id, paste| {
        if let Ok(id) = id.parse() {
            panel.restore(id, paste);
        }
    });
    Ok(())
}

fn update_storage_status(main: &MainWindow, event: StorageEvent) {
    let messages = main.global::<I18n>();
    let previous = main.get_clipboard_storage_status();
    let status = match event {
        StorageEvent::WaitingForKeyring => ClipboardStorageStatus::WaitingForKeyring,
        StorageEvent::Failed => ClipboardStorageStatus::Failed,
        StorageEvent::Restored | StorageEvent::Recovered | StorageEvent::Erased => {
            ClipboardStorageStatus::Ready
        }
    };
    main.set_clipboard_storage_status(status);
    if event == StorageEvent::Erased && main.get_clipboard_persistent() {
        main.invoke_present_status(messages.invoke_clipboard_history_cleared(), false);
    } else if previous != status {
        match status {
            ClipboardStorageStatus::WaitingForKeyring => {
                main.invoke_present_status(messages.invoke_clipboard_keyring_pending(), true);
            }
            ClipboardStorageStatus::Failed => {
                main.invoke_present_status(messages.invoke_clipboard_storage_failed(), true);
            }
            ClipboardStorageStatus::Ready => {
                let text = main.get_status_text();
                if text == messages.invoke_clipboard_keyring_pending()
                    || text == messages.invoke_clipboard_storage_failed()
                {
                    main.invoke_present_status("".into(), false);
                }
            }
        }
    }
}

fn wire_actions(
    main: &MainWindow,
    ui: &ClipboardWindow,
    panel: &Rc<Panel>,
    session: &Arc<screenshots::Session>,
) {
    let actions = Rc::clone(panel);
    main.on_refresh_clipboard(move |preserve| actions.refresh_workspace(preserve));
    let actions = Rc::clone(panel);
    main.on_copy_clipboard_item(move |id| {
        if let Ok(id) = id.parse() {
            actions.copy_in_workspace(id);
        }
    });

    let actions = Rc::clone(panel);
    let clear = move || {
        actions.history.clear_unpinned();
        actions.refresh_visible();
    };
    main.on_clear_unpinned(clear.clone());
    ui.on_clear_unpinned(clear);

    let actions = Rc::clone(panel);
    let pin = move |id: SharedString| {
        if let Ok(id) = id.parse() {
            actions.history.toggle_pin(id);
            actions.refresh_visible();
        }
    };
    main.on_pin_clipboard_item(pin.clone());
    ui.on_pin(pin);

    let actions = Rc::clone(panel);
    let remove = move |id: SharedString| {
        if let Ok(id) = id.parse() {
            actions.history.remove(id);
            actions.refresh_visible();
        }
    };
    main.on_remove_clipboard_item(remove.clone());
    ui.on_remove(remove);

    let actions = Rc::clone(panel);
    let session = Arc::clone(session);
    let edit = move |id: SharedString| {
        if let Ok(id) = id.parse()
            && let Some(ClipboardPreview::Image(image)) = actions.history.preview(id)
        {
            actions.close();
            screenshots::start_clipboard_image(&actions.windows, &session, image);
        }
    };
    main.on_edit_clipboard_item(edit.clone());
    ui.on_edit(edit);
}

fn wire_preview(main: &MainWindow, ui: &ClipboardWindow, history: &Arc<ClipboardHistory>) {
    let images = Arc::clone(history);
    let preview_image = move |id: SharedString| {
        if let Ok(id) = id.parse()
            && let Some(ClipboardPreview::Image(image)) = images.preview(id)
        {
            clipboard_image(&image).unwrap_or_default()
        } else {
            slint::Image::default()
        }
    };
    main.on_clipboard_preview_image(preview_image.clone());
    ui.on_preview_image(preview_image);
    let texts = Arc::clone(history);
    let preview_text = move |id: SharedString| {
        id.parse()
            .ok()
            .and_then(|id| texts.text(id))
            .map_or_else(SharedString::default, |text| text.as_ref().into())
    };
    main.on_clipboard_preview_text(preview_text.clone());
    ui.on_preview_text(preview_text);
}

struct Listing {
    items: Vec<ClipboardItem>,
    selection: i32,
    pinned: i32,
}

fn selected_index(
    items: &[ClipboardItem],
    previous: Option<&ClipboardItem>,
    selected: usize,
) -> usize {
    previous.map_or(0, |previous| {
        items
            .iter()
            .position(|item| item.id == previous.id)
            .unwrap_or_else(|| selected.min(items.len().saturating_sub(1)))
    })
}

fn matches_filter(item: &ClipboardItem, filter: ClipboardFilter) -> bool {
    match filter {
        ClipboardFilter::All => true,
        ClipboardFilter::Pinned => item.pinned,
        ClipboardFilter::Text => !item.is_image && !item.is_link && !item.is_command,
        ClipboardFilter::Images => item.is_image,
        ClipboardFilter::Links => item.is_link,
        ClipboardFilter::Commands => item.is_command,
    }
}

fn is_command(text: &str) -> bool {
    matches!(
        text.split_whitespace().next(),
        Some(
            "cargo"
                | "git"
                | "rustup"
                | "curl"
                | "sudo"
                | "apt"
                | "docker"
                | "npm"
                | "pnpm"
                | "kubectl"
                | "ssh"
                | "oksyd"
                | "$"
        )
    ) && text.contains(' ')
}

impl Panel {
    fn blocked(&self) -> bool {
        runtime::screenshot_editor_active()
            || self
                .windows
                .main
                .upgrade()
                .is_none_or(|main| main.get_close_blocked())
            || self
                .windows
                .launcher
                .upgrade()
                .is_none_or(|launcher| launcher.get_busy() || launcher.get_show_totp_form())
    }

    fn toggle(self: &Rc<Self>, external: bool) {
        let Some(ui) = self.windows.clipboard.upgrade() else {
            return;
        };
        if self.opening.get() || ui.window().is_visible() {
            self.close();
            return;
        }
        if self.blocked() {
            return;
        }
        self.watcher.refresh();
        if let Some(launcher) = self.windows.launcher.upgrade()
            && launcher.window().is_visible()
        {
            launcher.invoke_dismiss();
            self.show(None);
            return;
        }
        if !external || !self.history.is_enabled() {
            self.show(None);
            return;
        }
        // The original control has to be identified before our window takes
        // focus. This bounded lookup never runs on the UI thread.
        self.opening.set(true);
        let panel = Rc::clone(self);
        let generation = panel.generation.get();
        worker::run(
            "oksyd-clipboard-focus",
            || Ok(PasteTarget::focused()),
            move |target| {
                if panel.generation.get() != generation {
                    return;
                }
                panel.opening.set(false);
                if !panel.blocked()
                    && !panel
                        .windows
                        .launcher
                        .upgrade()
                        .is_some_and(|launcher| launcher.window().is_visible())
                {
                    // A failed focus lookup leaves the panel in copy-only mode.
                    panel.show(target.unwrap_or_default());
                }
            },
        );
    }

    fn show(&self, target: Option<PasteTarget>) {
        let Some(ui) = self.windows.clipboard.upgrade() else {
            return;
        };
        if let Some(main) = self.windows.main.upgrade() {
            ui.global::<OksydTheme>()
                .set_mode(main.get_theme_preference());
        }
        ui.set_can_paste(target.is_some());
        self.target.replace(target);
        self.refresh(false);
        if let Err(error) = ui.show() {
            crate::diagnostics::error("clipboard window", &error.to_string());
            self.close();
            return;
        }
        ui.invoke_prepare_for_show();
    }

    fn close(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.opening.set(false);
        self.target.take();
        if let Some(ui) = self.windows.clipboard.upgrade() {
            ui.invoke_prepare_for_hide();
            if let Err(error) = ui.hide() {
                crate::diagnostics::error("clipboard window hide", &error.to_string());
            }
            ui.set_query("".into());
            ui.set_error_message("".into());
            ui.set_selection(0);
            ui.set_pinned_count(0);
            ui.set_expanded(false);
            ui.set_confirming(false);
            ui.set_can_paste(false);
            ui.set_busy(false);
            ui.set_items(ModelRc::default());
        }
    }

    fn listing(
        &self,
        query: &str,
        filter: ClipboardFilter,
        messages: &I18n<'_>,
        old: &ModelRc<ClipboardItem>,
        index: i32,
        preserve: bool,
    ) -> Listing {
        let selected = usize::try_from(index).unwrap_or_default();
        let previous = preserve.then(|| old.row_data(selected)).flatten();
        let mut summaries = self.history.search(query);
        summaries.sort_by_key(|item| !item.pinned);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        let items = summaries
            .into_iter()
            .map(|item| {
                let is_image = item.kind == ClipboardKind::Image;
                let age = match now.saturating_sub(item.captured_at) {
                    0..120 => messages.invoke_search_captured_just_now(),
                    120..86400 => messages.invoke_search_captured_today(),
                    _ => messages.invoke_search_captured_older(),
                };
                ClipboardItem {
                    id: item.id.to_string().into(),
                    is_link: !is_image
                        && (item.title.starts_with("https://")
                            || item.title.starts_with("http://")),
                    is_command: !is_image && is_command(&item.title),
                    title: item.title.into(),
                    age,
                    is_image,
                    pinned: item.pinned,
                    thumbnail: self
                        .history
                        .thumbnail(item.id)
                        .as_ref()
                        .and_then(clipboard_image)
                        .unwrap_or_default(),
                }
            })
            .filter(|item| matches_filter(item, filter))
            .collect::<Vec<_>>();
        let pinned = items.partition_point(|item| item.pinned);
        let selected = selected_index(&items, previous.as_ref(), selected);
        Listing {
            items,
            selection: i32::try_from(selected).unwrap_or_default(),
            pinned: i32::try_from(pinned).unwrap_or_default(),
        }
    }

    fn refresh_visible(&self) {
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

    fn refresh(&self, preserve: bool) {
        let Some(ui) = self.windows.clipboard.upgrade() else {
            return;
        };
        ui.set_history_enabled(self.history.is_enabled());
        let Listing {
            items,
            selection,
            pinned,
        } = self.listing(
            &ui.get_query(),
            ClipboardFilter::All,
            &ui.global::<I18n>(),
            &ui.get_items(),
            ui.get_selection(),
            preserve,
        );
        if items.is_empty() {
            ui.set_expanded(false);
        }
        if usize::try_from(pinned).ok() == Some(items.len()) {
            ui.set_confirming(false);
        }
        ui.set_pinned_count(pinned);
        ui.set_items(ModelRc::new(VecModel::from(items)));
        ui.set_selection(selection);
        ui.invoke_reveal_selection();
    }

    fn refresh_workspace(&self, preserve: bool) {
        let Some(main) = self.windows.main.upgrade() else {
            return;
        };
        if !main.get_clipboard_visible() || !self.history.is_enabled() {
            main.set_clipboard_items(ModelRc::default());
            main.set_clipboard_pinned_count(0);
            main.set_clipboard_confirming(false);
            return;
        }
        let Listing {
            items,
            selection,
            pinned,
        } = self.listing(
            &main.get_clipboard_query(),
            main.get_clipboard_filter(),
            &main.global::<I18n>(),
            &main.get_clipboard_items(),
            main.get_clipboard_selection(),
            preserve,
        );
        if usize::try_from(pinned).ok() == Some(items.len()) {
            main.set_clipboard_confirming(false);
        }
        main.set_clipboard_pinned_count(pinned);
        main.set_clipboard_items(ModelRc::new(VecModel::from(items)));
        main.set_clipboard_selection(selection);
        main.invoke_reveal_clipboard_selection();
    }

    fn copy_in_workspace(&self, id: u64) {
        let Some(main) = self.windows.main.upgrade() else {
            return;
        };
        if !main.get_clipboard_visible() || self.blocked() {
            return;
        }
        main.set_busy(true);
        let history = Arc::clone(&self.history);
        let weak = main.as_weak();
        worker::run(
            "oksyd-clipboard-copy",
            move || history.copy(id),
            move |result| {
                if let Some(main) = weak.upgrade() {
                    main.set_busy(false);
                    let messages = main.global::<I18n>();
                    if let Err(error) = result {
                        crate::diagnostics::error("clipboard history copy", &format!("{error:#}"));
                        super::set_main_status(&main, messages.invoke_result_copy_failed(), true);
                        main.invoke_refresh_clipboard(true);
                    } else {
                        super::set_main_status(&main, messages.invoke_result_copied(), false);
                    }
                }
            },
        );
    }

    fn restore(self: &Rc<Self>, id: u64, paste: bool) {
        let Some(ui) = self.windows.clipboard.upgrade() else {
            return;
        };
        if ui.get_busy() || !ui.window().is_visible() || self.blocked() {
            return;
        }
        ui.set_busy(true);
        let panel = Rc::clone(self);
        let generation = panel.generation.get();
        let history = Arc::clone(&self.history);
        let window = ui.as_weak();
        worker::run(
            "oksyd-clipboard-restore",
            move || history.restore(id),
            move |result| {
                if panel.generation.get() != generation {
                    return;
                }
                let Some(ui) = window.upgrade() else {
                    return;
                };
                match result {
                    Ok(content) => {
                        let target = panel.target.take();
                        panel.close();
                        if paste && let (Some(text), Some(target)) = (content, target) {
                            // Contents are already copied. Never retry an uncertain paste.
                            worker::run(
                                "oksyd-clipboard-paste",
                                move || {
                                    target.paste(&text);
                                    Ok(())
                                },
                                drop,
                            );
                        }
                    }
                    Err(error) => {
                        crate::diagnostics::error(
                            "clipboard history restore",
                            &format!("{error:#}"),
                        );
                        ui.set_busy(false);
                        ui.set_error_message(ui.global::<I18n>().invoke_result_copy_failed());
                        panel.refresh(true);
                    }
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{ClipboardItem, selected_index};

    #[test]
    fn recovery_clears_only_clipboard_storage_feedback() -> Result<(), Box<dyn std::error::Error>> {
        use super::{ClipboardStorageStatus, MainWindow, StorageEvent, update_storage_status};

        let _runtime = slint_snapshot::SnapshotRuntime::new()?;
        let main = MainWindow::new()?;
        update_storage_status(&main, StorageEvent::WaitingForKeyring);
        assert_eq!(
            main.get_clipboard_storage_status(),
            ClipboardStorageStatus::WaitingForKeyring
        );
        assert!(main.get_status_visible());
        update_storage_status(&main, StorageEvent::Restored);
        assert_eq!(
            main.get_clipboard_storage_status(),
            ClipboardStorageStatus::Ready
        );
        assert!(!main.get_status_visible());
        assert!(!main.get_status_error());

        update_storage_status(&main, StorageEvent::WaitingForKeyring);
        update_storage_status(&main, StorageEvent::Failed);
        assert_eq!(
            main.get_clipboard_storage_status(),
            ClipboardStorageStatus::Failed
        );
        update_storage_status(&main, StorageEvent::Restored);
        assert!(!main.get_status_visible());

        update_storage_status(&main, StorageEvent::Failed);
        main.invoke_present_status("Other error".into(), true);
        update_storage_status(&main, StorageEvent::Recovered);
        assert_eq!(main.get_status_text(), "Other error");
        assert!(main.get_status_visible());
        Ok(())
    }

    #[test]
    fn clipboard_blur_only_closes_the_current_presentation()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{ClipboardHistory, ClipboardWindow, MainWindow, UiHandles, screenshots};
        use crate::ui::LauncherWindow;
        use slint::{ComponentHandle, platform::WindowEvent};
        use std::sync::Arc;

        let runtime = slint_snapshot::SnapshotRuntime::new()?;
        let main = MainWindow::new()?;
        let launcher = LauncherWindow::new()?;
        let panel = ClipboardWindow::new()?;
        let window = panel.window();
        runtime.set_size(window, (420, 554), 1.)?;
        let windows = UiHandles {
            main: main.as_weak(),
            launcher: launcher.as_weak(),
            clipboard: panel.as_weak(),
            screenshot_editor: slint::Weak::default(),
        };
        // Keep history disabled: exercise the real callbacks without opening
        // the system clipboard or probing another application's focus.
        super::wire(
            &main,
            &panel,
            &windows,
            &Arc::new(ClipboardHistory::default()),
            &Arc::new(std::sync::Mutex::new(
                crate::i18n::Preferences::test_defaults(
                    tempfile::tempdir()?.path().join("settings.json"),
                ),
            )),
            &Arc::new(screenshots::Session::default()),
        )?;
        let focus = |active| window.dispatch_event(WindowEvent::WindowActiveChanged(active));
        main.invoke_open_clipboard(false);
        focus(true);
        let _ = window.take_snapshot()?;
        focus(false);
        let _ = window.take_snapshot()?;
        focus(true);
        slint::platform::update_timers_and_animations();
        assert!(
            window.is_visible(),
            "a transient focus change must not dismiss the panel"
        );

        for _ in 0..3 {
            panel.set_query("filter".into());
            focus(false);
            let _ = window.take_snapshot()?;
            assert!(window.is_visible(), "drawing must not destroy the window");
            window.dispatch_event(WindowEvent::CloseRequested);
            assert!(!window.is_visible());
            assert!(panel.get_query().is_empty());
            main.invoke_open_clipboard(false);
            slint::platform::update_timers_and_animations();
            assert!(window.is_visible(), "stale blur after reopening");
            focus(true);
            let _ = window.take_snapshot()?;
        }

        focus(false);
        let _ = window.take_snapshot()?;
        assert!(window.is_visible());
        slint::platform::update_timers_and_animations();
        assert!(!window.is_visible());
        Ok(())
    }

    fn row(id: &str) -> ClipboardItem {
        ClipboardItem {
            id: id.into(),
            ..ClipboardItem::default()
        }
    }

    #[test]
    fn clipboard_categories_partition_content_while_pinned_is_independent() {
        use super::{ClipboardFilter, matches_filter};
        let items = [
            row("1"),
            ClipboardItem {
                is_image: true,
                pinned: true,
                ..row("2")
            },
            ClipboardItem {
                is_link: true,
                ..row("3")
            },
            ClipboardItem {
                is_command: true,
                ..row("4")
            },
        ];
        for (index, item) in items.iter().enumerate() {
            assert!(matches_filter(item, ClipboardFilter::All));
            assert_eq!(matches_filter(item, ClipboardFilter::Pinned), index == 1);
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
    fn workspace_selection_follows_the_entry_not_its_old_position() {
        let selected = row("2");
        let refreshed = [row("4"), row("3"), row("2"), row("1")];
        assert_eq!(selected_index(&refreshed, Some(&selected), 1), 2);
        let pinned = [row("2"), row("4"), row("3"), row("1")];
        assert_eq!(selected_index(&pinned, Some(&selected), 2), 0);
        // Removing the current item stays at the same row or its predecessor.
        assert_eq!(selected_index(&[row("4"), row("1")], Some(&selected), 1), 1);
        assert_eq!(selected_index(&[row("4")], Some(&selected), 1), 0);
        assert_eq!(selected_index(&[], Some(&selected), 1), 0);
        assert_eq!(selected_index(&refreshed, None, 2), 0);
    }
}
